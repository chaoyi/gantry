//! The CUE side: finding the module a setup belongs to and exporting it.

use std::path::Path;
use std::process::Command;

use crate::error::{Error, Result};

/// The nearest directory at or above `dir` that contains `cue.mod`.
pub fn module_root(dir: &Path) -> Result<&Path> {
    dir.ancestors()
        .find(|ancestor| ancestor.join("cue.mod").is_dir())
        .ok_or_else(|| {
            Error::Failed(format!(
                "no cue.mod directory at or above {}: a setup must be inside a CUE \
                 module that vendors the schema to \
                 cue.mod/pkg/github.com/chaoyi/gantry/gantry.cue",
                dir.display()
            ))
        })
}

/// The JSON of `cue export` run in `setup_dir`.
pub fn export(setup_dir: &Path) -> Result<String> {
    let output = Command::new("cue")
        .args(["export", "."])
        .current_dir(setup_dir)
        .output()
        .map_err(|e| {
            Error::Failed(if e.kind() == std::io::ErrorKind::NotFound {
                "cannot run cue: it is not on PATH; install it with \
                 `go install cuelang.org/go/cmd/cue@v0.16.0`"
                    .to_string()
            } else {
                format!("cannot run cue in {}: {e}", setup_dir.display())
            })
        })?;
    // A terminal's Ctrl-C also ends cue; report the interruption, not cue.
    crate::interrupt::check()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::Failed(format!(
            "cue export failed in {}:\n{}",
            setup_dir.display(),
            stderr.trim_end()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::PathBuf;

    use super::*;
    use crate::generator::{files, fixture, generate};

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
    fn cue_dir() -> Option<PathBuf> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../cue");
        let cue_runs = Command::new("cue")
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
            serde_json::from_str(&export(&setup_dir).unwrap()).unwrap();
        let out = generate(&setup_dir).unwrap();
        assert_eq!(out, root.canonicalize().unwrap().join("output/allfields"));
        let compose = yaml_as_json(&out.join("docker-compose.yml"));
        let gantry = yaml_as_json(&out.join("gantry.yaml"));

        let mut service_fields = BTreeSet::new();
        let mut probe_fields = BTreeSet::new();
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
}
