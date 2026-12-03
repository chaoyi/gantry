pub mod compose;
pub mod files;
pub mod gantry_yaml;
pub mod schema;
pub mod validate;

#[cfg(test)]
mod fixture;

use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{Error, IoContext, Result};

use schema::{ImageDef, SetupJson};

/// Generate output files from a setup directory containing CUE definitions
/// and return the output directory.
///
/// Pipeline: cue export → JSON → validate → generate files. Relative paths
/// in the setup resolve from the CUE module root, the nearest directory at
/// or above the setup that contains `cue.mod`; output goes to
/// `<root>/output/<name>`.
pub fn generate(setup_dir: &Path) -> Result<PathBuf> {
    let setup_dir = setup_dir.canonicalize().at(setup_dir)?;
    let base_dir = module_root(&setup_dir)?;
    let json = run_cue_export(&setup_dir)?;
    generate_from_json(&json, base_dir)
}

fn module_root(dir: &Path) -> Result<&Path> {
    dir.ancestors()
        .find(|ancestor| ancestor.join("cue.mod").is_dir())
        .ok_or_else(|| {
            Error::Config(format!(
                "no cue.mod directory at or above {}",
                dir.display()
            ))
        })
}

/// Generate output from pre-exported JSON, resolving paths from `base_dir`.
/// Testable without CUE.
pub fn generate_from_json(json_str: &str, base_dir: &Path) -> Result<PathBuf> {
    let setup: SetupJson = serde_json::from_str(json_str)
        .map_err(|e| Error::Config(format!("failed to parse CUE export: {e}")))?;

    validate::validate(&setup, base_dir)?;
    let documents = Documents {
        compose: compose::generate_compose(&setup)?,
        gantry: gantry_yaml::generate_gantry_yaml(&setup)?,
    };
    check_runtime_accepts(&documents.gantry)?;

    let output_dir = base_dir.join("output").join(&setup.name);
    write_output(&setup, &documents, base_dir, &output_dir)?;
    Ok(output_dir)
}

struct Documents {
    compose: String,
    gantry: String,
}

/// Refuse a gantry.yaml that the supervisor would refuse at startup, using
/// its own parser and dependency-graph checks: durations, backoff, probe
/// patterns, unknown keys, dangling references and cycles.
fn check_runtime_accepts(gantry_yaml: &str) -> Result<()> {
    let refused = |e: gantry::error::GantryError| {
        Error::Validation(format!(
            "gantry would refuse the generated gantry.yaml: {e}"
        ))
    };
    let config = gantry::config::GantryConfig::parse(gantry_yaml).map_err(refused)?;
    gantry::graph::DependencyGraph::build(&config).map_err(refused)?;
    Ok(())
}

/// Build the output in a staging directory beside `output_dir` and move it
/// into place only once everything has been written.
fn write_output(
    setup: &SetupJson,
    documents: &Documents,
    base_dir: &Path,
    output_dir: &Path,
) -> Result<()> {
    let output_root = output_dir.parent().expect("output_dir is output/<name>");
    fs::create_dir_all(output_root).at(output_root)?;
    // Removed on drop unless it has been moved into place.
    let staging = tempfile::Builder::new()
        .prefix(&format!(".{}.", setup.name))
        .tempdir_in(output_root)
        .at(output_root)?;
    let stage = staging.path();
    // tempfile creates the directory private; match its siblings.
    let permissions = fs::metadata(output_root).at(output_root)?.permissions();
    fs::set_permissions(stage, permissions).at(stage)?;

    let compose_path = stage.join("docker-compose.yml");
    fs::write(&compose_path, &documents.compose).at(&compose_path)?;
    let gantry_path = stage.join("gantry.yaml");
    fs::write(&gantry_path, &documents.gantry).at(&gantry_path)?;

    let all_files = setup
        .services
        .values()
        .flat_map(|svc| &svc.files)
        .chain(&setup.files);
    let templates = all_files
        .filter(|file| file.template)
        .map(|file| base_dir.join(&file.src));
    let exclude = files::Exclude::new(output_root, templates)?;

    for (svc_name, svc_def) in &setup.services {
        crate::interrupt::check()?;
        let svc_output_dir = stage.join("services").join(svc_name);
        fs::create_dir_all(&svc_output_dir).at(&svc_output_dir)?;
        if let ImageDef::Build { build } = &svc_def.image {
            files::copy_build_context(build, base_dir, &svc_output_dir, &exclude)?;
        }
        files::process_files(&svc_def.files, base_dir, &svc_output_dir, &exclude)?;
    }

    if !setup.files.is_empty() {
        let shared_dir = stage.join("shared");
        fs::create_dir_all(&shared_dir).at(&shared_dir)?;
        files::process_files(&setup.files, base_dir, &shared_dir, &exclude)?;
    }

    crate::interrupt::check()?;
    replace_dir(staging, output_dir)
}

/// Move a finished staging directory to `dst`, replacing what is there. The
/// previous output is set aside first and removed only after the move; a
/// `dst` that is not a directory is refused, not removed.
fn replace_dir(staging: tempfile::TempDir, dst: &Path) -> Result<()> {
    let root = dst.parent().expect("dst has a parent");
    let previous = match fs::symlink_metadata(dst) {
        Ok(_) => {
            // Renaming a directory onto an empty one replaces it.
            let holder = tempfile::Builder::new()
                .prefix(".previous.")
                .tempdir_in(root)
                .at(root)?;
            fs::rename(dst, holder.path()).at(dst)?;
            Some(holder)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).at(dst),
    };
    if let Err(e) = fs::rename(staging.path(), dst) {
        if let Some(previous) = &previous {
            let _ = fs::rename(previous.path(), dst);
        }
        return Err(e).at(dst);
    }
    // Moved into place: nothing left for the guard to remove.
    let _ = staging.keep();
    Ok(())
}

fn run_cue_export(setup_dir: &Path) -> Result<String> {
    let output = std::process::Command::new("cue")
        .args(["export", "."])
        .current_dir(setup_dir)
        .output()
        .map_err(|e| {
            Error::Config(format!(
                "failed to run cue export in {}: {e}",
                setup_dir.display()
            ))
        })?;
    // A terminal's Ctrl-C also ends cue; report the interruption, not cue.
    crate::interrupt::check()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::Config(format!(
            "cue export failed in {}:\n{stderr}",
            setup_dir.display()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn end_to_end_generate() {
        let base = fixture::sources();
        let input = fixture::json().to_string();
        generate_from_json(&input, base.path()).unwrap();

        let out = base.path().join("output/demo");
        let compose = fs::read_to_string(out.join("docker-compose.yml")).unwrap();
        assert!(compose.contains("postgres:16"));
        assert!(compose.contains("./services/app"));
        let gantry_yaml = fs::read_to_string(out.join("gantry.yaml")).unwrap();
        assert!(gantry_yaml.contains("container: demo-db"));

        assert_eq!(
            fs::read_to_string(out.join("services/app/Dockerfile")).unwrap(),
            "FROM alpine\n"
        );
        assert_eq!(
            fs::read_to_string(out.join("services/app/config-dev.toml")).unwrap(),
            "port = 8080\n"
        );
        assert_eq!(
            fs::read_to_string(out.join("shared/routes-dev.conf")).unwrap(),
            "upstream app 8080\n"
        );
        assert!(out.join("services/db").is_dir());
    }

    #[test]
    fn rejects_unsafe_names_and_paths() {
        let cases: [(&str, fixture::Mutation); 9] = [
            ("setup name ..", |v| v["name"] = "..".into()),
            ("setup name with /", |v| v["name"] = "../victim".into()),
            ("service name", |v| {
                let services = v["services"].as_object_mut().unwrap();
                let app = services.remove("app").unwrap();
                services.insert("../victim".into(), app);
            }),
            ("reserved service", |v| {
                v["services"]["gantry"] = v["services"]["db"].clone();
            }),
            ("dst with ..", |v| {
                v["services"]["app"]["files"][0]["dst"] = "../../victim/keep".into();
            }),
            ("absolute dst", |v| {
                v["services"]["app"]["files"][0]["dst"] = "/tmp/x".into();
            }),
            ("templated dst", |v| {
                let file = &mut v["services"]["app"]["files"][0];
                file["dst"] = "{{ up }}/{{ up }}/victim/keep".into();
                file["context"]["up"] = "..".into();
            }),
            ("shared dst", |v| {
                v["files"][0]["dst"] = "../victim/keep".into()
            }),
            ("dockerfile outside context", |v| {
                v["services"]["app"]["image"]["build"]["dockerfile"] = "../app/Dockerfile".into();
            }),
        ];
        for (case, mutate) in cases {
            let base = fixture::sources();
            fixture::write(base.path(), "output/demo/keep", "previous output");
            fixture::write(base.path(), "victim/keep", "not ours");
            let before = fixture::tree(base.path());

            let mut input = fixture::json();
            mutate(&mut input);
            let error = generate_from_json(&input.to_string(), base.path()).unwrap_err();
            assert!(matches!(error, Error::Validation(_)), "{case}: {error}");
            assert_eq!(fixture::tree(base.path()), before, "{case}");
        }
    }

    #[test]
    fn interrupted_generation_keeps_previous_output_and_removes_staging() {
        let base = fixture::sources();
        let input = fixture::json().to_string();
        generate_from_json(&input, base.path()).unwrap();
        let before = fixture::tree(base.path());

        // The signal arrives after staging has begun.
        crate::interrupt::test::request();
        let error = generate_from_json(&input, base.path()).unwrap_err();
        assert!(matches!(error, Error::Interrupted), "{error}");
        assert_eq!(fixture::tree(base.path()), before);
    }

    #[test]
    fn failed_generation_keeps_previous_output() {
        let base = fixture::sources();
        let input = fixture::json().to_string();
        generate_from_json(&input, base.path()).unwrap();
        let before = fixture::tree(base.path());

        // Validation passes; rendering fails after other files are written.
        fixture::write(base.path(), "shared/routes.conf.tmpl", "{{ missing }}");
        let error = generate_from_json(&input, base.path()).unwrap_err();
        assert!(error.to_string().contains("missing"), "{error}");

        fixture::write(
            base.path(),
            "shared/routes.conf.tmpl",
            "upstream app {{ app_port }}\n",
        );
        assert_eq!(fixture::tree(base.path()), before);
    }

    #[test]
    fn build_context_containing_output_terminates() {
        let base = fixture::sources();
        let mut input = fixture::json();
        input["services"]["app"]["image"]["build"] =
            serde_json::json!({"context": ".", "dockerfile": "app/Dockerfile"});
        fixture::write(base.path(), ".git/HEAD", "ref: refs/heads/main");
        fixture::write(base.path(), "target/app.jar", "build output");
        fixture::write(base.path(), "libs/common.txt", "shared code");
        std::os::unix::fs::symlink(".", base.path().join("loop")).unwrap();
        std::os::unix::fs::symlink("..", base.path().join("libs/up")).unwrap();
        std::os::unix::fs::symlink("libs", base.path().join("vendored")).unwrap();
        std::os::unix::fs::symlink("app/Dockerfile", base.path().join("linked")).unwrap();

        // The second run finds output/ inside the context.
        for _ in 0..2 {
            generate_from_json(&input.to_string(), base.path()).unwrap();
        }

        let app = base.path().join("output/demo/services/app");
        assert!(app.join("app/Dockerfile").is_file());
        assert!(app.join("linked").is_file());
        assert!(app.join("target/app.jar").is_file());
        // A linked directory is copied as its contents; links back up are not.
        assert!(app.join("vendored/common.txt").is_file());
        for skipped in ["output", ".git", "loop", "libs/up", "vendored/up"] {
            assert!(!app.join(skipped).exists(), "{skipped} was copied");
        }
        let output_entries: Vec<_> = fs::read_dir(base.path().join("output"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(output_entries, ["demo"], "staging left behind");
    }

    #[test]
    fn template_sources_and_cue_files_excluded_from_context() {
        let base = fixture::sources();
        let mut input = fixture::json();
        for (service, template) in [("app", "svc/app.tmpl"), ("worker", "svc/worker.tmpl")] {
            fixture::write(base.path(), template, &format!("{service} {{{{ port }}}}"));
            input["services"][service] = serde_json::json!({
                "container_name": format!("demo-{service}"),
                "image": {"build": {"context": "svc", "dockerfile": "Dockerfile"}},
                "files": [{"src": template, "dst": "rendered.conf", "template": true,
                           "context": {"port": 1}}],
                "probes": {"port": {"probe": {"type": "tcp", "port": 1}}}
            });
        }
        input["files"][0]["src"] = "svc/shared.tmpl".into();
        fixture::write(base.path(), "svc/shared.tmpl", "shared");
        fixture::write(base.path(), "svc/Dockerfile", "FROM alpine");
        fixture::write(base.path(), "svc/static.txt", "kept");
        fixture::write(base.path(), "svc/schema.cue", "package svc");

        generate_from_json(&input.to_string(), base.path()).unwrap();

        let out = base.path().join("output/demo");
        for service in ["app", "worker"] {
            let dir = out.join("services").join(service);
            let mut names: Vec<_> = fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            assert_eq!(
                names,
                ["Dockerfile", "rendered.conf", "static.txt"],
                "{service}"
            );
            assert_eq!(
                fs::read_to_string(dir.join("rendered.conf")).unwrap(),
                format!("{service} 1")
            );
        }
        assert_eq!(
            fs::read_to_string(out.join("shared/routes-dev.conf")).unwrap(),
            "shared"
        );
    }

    #[test]
    fn dockerfile_path_survives_to_compose() {
        let base = fixture::sources();
        fixture::write(base.path(), "app/docker/app.Dockerfile", "FROM scratch");
        let mut input = fixture::json();
        input["services"]["app"]["image"]["build"]["dockerfile"] = "docker/app.Dockerfile".into();

        generate_from_json(&input.to_string(), base.path()).unwrap();

        let out = base.path().join("output/demo");
        let compose: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(out.join("docker-compose.yml")).unwrap())
                .unwrap();
        let build = &compose["services"]["app"]["build"];
        assert_eq!(build["context"], "./services/app");
        assert_eq!(build["dockerfile"], "docker/app.Dockerfile");
        assert!(out.join("services/app/docker/app.Dockerfile").is_file());
    }

    #[test]
    fn generated_yaml_loads_and_builds_graph() {
        let base = fixture::sources();
        generate_from_json(&fixture::json().to_string(), base.path()).unwrap();

        let path = base.path().join("output/demo/gantry.yaml");
        let config = gantry::config::GantryConfig::load(&path).unwrap();
        gantry::graph::DependencyGraph::build(&config).unwrap();
        // The runtime adds ready from the probes that count toward readiness.
        let app = &config.services["app"].probes;
        assert_eq!(app["ready"].depends_on, ["app.http"]);
        assert_eq!(app["job"].depends_on, ["app.http"]);
    }

    #[test]
    fn shared_files_validated_and_rendered_with_templated_dst() {
        let base = fixture::sources();
        let mut input = fixture::json();
        input["files"] = serde_json::json!([
            {"src": "shared/routes.conf.tmpl", "dst": "{{ env }}/routes.conf",
             "template": true, "context": {"env": "dev", "app_port": 8080}},
            {"src": "shared/", "dst": "copy/"}
        ]);
        let out = generate_from_json(&input.to_string(), base.path()).unwrap();
        assert_eq!(
            fs::read_to_string(out.join("shared/dev/routes.conf")).unwrap(),
            "upstream app 8080\n"
        );
        // A directory copy leaves template sources out.
        assert!(out.join("shared/copy").is_dir());
        assert!(!out.join("shared/copy/routes.conf.tmpl").exists());

        fs::remove_file(base.path().join("shared/routes.conf.tmpl")).unwrap();
        let error = generate_from_json(&input.to_string(), base.path()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("shared files: template file not found"),
            "{error}"
        );
    }

    #[test]
    fn rejects_yaml_the_runtime_would_refuse() {
        let cases: [(&str, &str, fixture::Mutation); 8] = [
            ("bad duration", "invalid duration", |v| {
                v["defaults"]["tcp_probe_timeout"] = "10 seconds".into();
            }),
            ("bad probe timeout", "invalid duration", |v| {
                v["services"]["db"]["probes"]["port"]["probe"]["timeout"] = "soon".into();
            }),
            ("bad backoff", "probe_backoff", |v| {
                v["defaults"]["probe_backoff"]["initial"] = "10s".into();
            }),
            ("dangling start_after", "start_after", |v| {
                v["services"]["app"]["start_after"] = serde_json::json!(["nope.ready"]);
            }),
            ("dangling target probe", "app.nope", |v| {
                v["targets"]["infra"]["probes"] = serde_json::json!(["app.nope"]);
            }),
            ("cycle", "cycle", |v| {
                v["services"]["db"]["probes"]["port"]["depends_on"] =
                    serde_json::json!(["db.accepting"]);
            }),
            ("bad log pattern", "invalid success pattern", |v| {
                v["services"]["db"]["probes"]["accepting"]["probe"]["success"] = "[".into();
            }),
            ("target-only ready", "readiness must be true", |v| {
                v["services"]["db"]["probes"]["ready"] =
                    serde_json::json!({"probe": {"type": "meta"}, "readiness": false});
            }),
        ];
        for (case, reason, mutate) in cases {
            let base = fixture::sources();
            let before = fixture::tree(base.path());
            let mut input = fixture::json();
            mutate(&mut input);
            let error = generate_from_json(&input.to_string(), base.path()).unwrap_err();
            let message = error.to_string();
            assert!(matches!(error, Error::Validation(_)), "{case}: {message}");
            assert!(message.contains(reason), "{case}: {message}");
            assert_eq!(fixture::tree(base.path()), before, "{case}");
        }
    }

    #[test]
    fn module_root_is_the_nearest_cue_mod() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path();
        fs::create_dir_all(root.join("cue.mod")).unwrap();
        fs::create_dir_all(root.join("setups/demo")).unwrap();
        fs::create_dir_all(root.join("nested/cue.mod")).unwrap();

        assert_eq!(module_root(&root.join("setups/demo")).unwrap(), root);
        assert_eq!(module_root(root).unwrap(), root);
        assert_eq!(
            module_root(&root.join("nested")).unwrap(),
            root.join("nested")
        );
        let outside = tempfile::tempdir().unwrap();
        let error = module_root(outside.path()).unwrap_err();
        assert!(error.to_string().contains("no cue.mod"), "{error}");
    }

    /// The repository's cue/ directory when it and the cue binary are both
    /// available; the Docker build carries only the crates.
    fn cue_dir() -> Option<std::path::PathBuf> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../cue");
        let cue_runs = std::process::Command::new("cue")
            .arg("version")
            .output()
            .is_ok_and(|output| output.status.success());
        let found = cue_runs && dir.join("gantry.cue").is_file();
        if !found {
            eprintln!("skipped: needs the cue binary and the repository's cue/ directory");
        }
        found.then_some(dir)
    }

    fn yaml_as_json(path: &Path) -> serde_json::Value {
        serde_yaml::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn every_schema_field_reaches_output() {
        let Some(cue) = cue_dir() else { return };
        // A module that vendors the schema as samples/ does.
        let module = tempfile::tempdir().unwrap();
        let root = module.path();
        let schema = fs::read_to_string(cue.join("gantry.cue")).unwrap();
        let setup = fs::read_to_string(cue.join("tests/allfields/setup.cue")).unwrap();
        for (path, content) in [
            (
                "cue.mod/module.cue",
                "module: \"example.com/allfields\"\nlanguage: version: \"v0.16.0\"\n",
            ),
            ("cue.mod/pkg/github.com/chaoyi/gantry/gantry.cue", &schema),
            ("setups/allfields/setup.cue", &setup),
            ("app/docker/Dockerfile", "FROM scratch"),
            ("app/config.tmpl", "env = {{ env }}"),
            ("app/static/a.txt", "a"),
            ("app/motd.txt", "hello"),
            ("shared/hosts.tmpl", "{{ env }}"),
        ] {
            fixture::write(root, path, content);
        }
        let setup_dir = root.join("setups/allfields");

        let exported: serde_json::Value =
            serde_json::from_str(&run_cue_export(&setup_dir).unwrap()).unwrap();
        let out = generate(&setup_dir).unwrap();
        assert_eq!(out, root.canonicalize().unwrap().join("output/allfields"));
        let compose = yaml_as_json(&out.join("docker-compose.yml"));
        let gantry = yaml_as_json(&out.join("gantry.yaml"));

        let mut service_fields = std::collections::BTreeSet::new();
        let mut probe_fields = std::collections::BTreeSet::new();
        for (name, service) in exported["services"].as_object().unwrap() {
            let composed = &compose["services"][name];
            let supervised = &gantry["services"][name];
            for (field, value) in service.as_object().unwrap() {
                service_fields.insert(field.clone());
                match field.as_str() {
                    "image" if value.is_string() => assert_eq!(&composed["image"], value),
                    "image" => {
                        let build = &composed["build"];
                        assert_eq!(build["context"], format!("./services/{name}"));
                        assert_eq!(build["dockerfile"], value["build"]["dockerfile"]);
                    }
                    "container_name" => {
                        assert_eq!(&composed["container_name"], value);
                        assert_eq!(&supervised["container"], value);
                    }
                    "env" => assert_eq!(&composed["environment"], value),
                    "files" => {
                        for file in value.as_array().unwrap() {
                            let file = serde_json::from_value(file.clone()).unwrap();
                            let dst = files::dst_path(&file).unwrap();
                            let path = out.join("services").join(name).join(dst);
                            assert!(path.exists(), "{}", path.display());
                        }
                    }
                    "start_after" => assert_eq!(&supervised["start_after"], value),
                    "probes" => {
                        for (probe, entry) in value.as_object().unwrap() {
                            let emitted = &supervised["probes"][probe];
                            for (key, setting) in entry.as_object().unwrap() {
                                assert_eq!(&emitted[key], setting, "{name}.{probe}.{key}");
                                probe_fields.insert(key.clone());
                            }
                            for key in entry["probe"].as_object().unwrap().keys() {
                                probe_fields.insert(format!("probe.{key}"));
                            }
                        }
                    }
                    // Every other field is a compose pass-through.
                    _ => assert_eq!(&composed[field], value, "{name}.{field}"),
                }
            }
        }
        let every_service_field = [
            "cap_add",
            "cap_drop",
            "command",
            "container_name",
            "entrypoint",
            "env",
            "extra_hosts",
            "files",
            "hostname",
            "image",
            "init",
            "labels",
            "ports",
            "privileged",
            "probes",
            "start_after",
            "stop_grace_period",
            "user",
            "volumes",
            "working_dir",
        ];
        assert_eq!(service_fields, every_service_field.map(String::from).into());
        let every_probe_field = [
            "depends_on",
            "probe",
            "probe.failure",
            "probe.host",
            "probe.port",
            "probe.success",
            "probe.timeout",
            "probe.type",
            "readiness",
        ];
        assert_eq!(probe_fields, every_probe_field.map(String::from).into());

        assert_eq!(gantry["targets"], exported["targets"]);
        assert_eq!(gantry["defaults"], exported["defaults"]);
        assert_eq!(compose["volumes"], exported["volumes"]);
        assert_eq!(
            fs::read_to_string(out.join("shared/hosts-dev")).unwrap(),
            "dev"
        );
    }

    #[test]
    fn generate_invalid_json() {
        let base = tempfile::tempdir().unwrap();
        let error = generate_from_json("not json", base.path()).unwrap_err();
        assert!(error.to_string().contains("failed to parse"));
    }

    #[test]
    fn generate_missing_source_files() {
        let base = tempfile::tempdir().unwrap();
        let error = generate_from_json(&fixture::json().to_string(), base.path()).unwrap_err();
        assert!(error.to_string().contains("not found"));
        assert!(!base.path().join("output").exists());
    }
}
