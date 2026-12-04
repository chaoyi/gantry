pub mod compose;
pub mod cue;
pub mod files;
pub mod gantry_yaml;
pub mod output;
pub mod schema;
pub mod validate;

#[cfg(test)]
mod fixture;

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

use schema::SetupJson;

/// Generate output files from a setup directory containing CUE definitions
/// and return the output directory.
///
/// Pipeline: cue export → JSON → validate → generate files. Relative paths
/// in the setup resolve from the CUE module root, the nearest directory at
/// or above the setup that contains `cue.mod`; output goes to
/// `<root>/output/<name>`.
pub fn generate(setup_dir: &Path) -> Result<PathBuf> {
    let named = |problem: String| Error::Failed(format!("{}: {problem}", setup_dir.display()));
    let dir = setup_dir.canonicalize().map_err(|e| named(e.to_string()))?;
    if !dir.is_dir() {
        return Err(named(
            "not a directory; give the directory of the setup's CUE package, such as setups/demo"
                .into(),
        ));
    }
    let base_dir = cue::module_root(&dir)?;
    let json = cue::export(&dir)?;
    generate_from_json(&json, base_dir)
}

/// Generate output from pre-exported JSON, resolving paths from `base_dir`.
/// Testable without CUE.
pub fn generate_from_json(json_str: &str, base_dir: &Path) -> Result<PathBuf> {
    let setup: SetupJson = serde_json::from_str(json_str).map_err(|e| {
        Error::Failed(format!(
            "cue export did not produce a setup gantry-cue can read: {e}\n\
             The package must unify with gantry.#Setup, and its vendored \
             cue.mod/pkg/github.com/chaoyi/gantry/gantry.cue must come from \
             the same gantry version as gantry-cue."
        ))
    })?;

    validate::validate(&setup, base_dir)?;
    let documents = output::Documents {
        compose: compose::generate_compose(&setup)?,
        gantry: gantry_yaml::generate_gantry_yaml(&setup)?,
    };
    check_runtime_accepts(&setup.name, &documents.gantry)?;
    output::write(&setup, &documents, base_dir)
}

/// Refuse a gantry.yaml that the supervisor would refuse at startup, using
/// its own parser and dependency-graph checks: durations, backoff, probe
/// patterns, unknown keys, dangling references and cycles.
fn check_runtime_accepts(setup_name: &str, gantry_yaml: &str) -> Result<()> {
    let refused = |e: gantry::error::GantryError| {
        Error::Validation(format!(
            "setup {setup_name:?}: gantry would refuse its gantry.yaml: {e}"
        ))
    };
    let config = gantry::config::GantryConfig::parse(gantry_yaml).map_err(refused)?;
    gantry::graph::DependencyGraph::build(&config).map_err(refused)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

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
    fn generate_invalid_json() {
        let base = tempfile::tempdir().unwrap();
        let error = generate_from_json("not json", base.path()).unwrap_err();
        assert!(error.to_string().contains("gantry.#Setup"), "{error}");
    }

    #[test]
    fn generate_missing_source_files() {
        let base = tempfile::tempdir().unwrap();
        let error = generate_from_json(&fixture::json().to_string(), base.path()).unwrap_err();
        assert!(error.to_string().contains("not found"));
        assert!(!base.path().join("output").exists());
    }
}
