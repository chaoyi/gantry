use std::path::{Component, Path};

use crate::error::{Error, Result};

use super::compose::SUPERVISOR;
use super::files;
use super::schema::{FileDef, ImageDef, SetupJson};

/// Setup and service names become Compose project and service names and
/// output directories.
pub const NAME_PATTERN: &str = "^[a-z0-9][a-z0-9_-]*$";

pub fn is_name(name: &str) -> bool {
    let mut chars = name.chars();
    let inner = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    chars.next().is_some_and(inner) && chars.all(|c| inner(c) || c == '_' || c == '-')
}

/// A non-empty relative path with no `..`: joined to a directory, it stays
/// inside it.
pub fn is_inner_path(path: &str) -> bool {
    let mut named = false;
    for component in Path::new(path).components() {
        match component {
            Component::Normal(_) => named = true,
            Component::CurDir => {}
            _ => return false,
        }
    }
    named
}

/// Check names, destinations and source files before anything is written.
/// Collects all errors and reports them together. Probes, references and
/// defaults are left to the runtime's own checks on the generated YAML.
pub fn validate(setup: &SetupJson, base_dir: &Path) -> Result<()> {
    let mut errors = Vec::new();

    if !is_name(&setup.name) {
        errors.push(format!(
            "setup name {:?} must match {NAME_PATTERN}",
            setup.name
        ));
    }

    for (svc_name, svc) in &setup.services {
        let owner = format!("service {svc_name:?}");
        if svc_name == SUPERVISOR {
            errors.push(format!(
                "{owner}: the name is reserved for the gantry supervisor"
            ));
        } else if !is_name(svc_name) {
            errors.push(format!("{owner}: name must match {NAME_PATTERN}"));
        }

        if let ImageDef::Build { build } = &svc.image {
            let context = base_dir.join(&build.context);
            let dockerfile = context.join(&build.dockerfile);
            if !is_inner_path(&build.dockerfile) {
                errors.push(format!(
                    "{owner}: dockerfile {:?} must be a relative path inside the build context",
                    build.dockerfile
                ));
            } else if !context.is_dir() {
                errors.push(format!(
                    "{owner}: build context not found: {}",
                    context.display()
                ));
            } else if !dockerfile.is_file() {
                errors.push(format!(
                    "{owner}: Dockerfile not found: {}",
                    dockerfile.display()
                ));
            }
        }

        check_files(&owner, &svc.files, base_dir, &mut errors);
    }
    check_files("shared files", &setup.files, base_dir, &mut errors);

    if errors.is_empty() {
        Ok(())
    } else {
        Err(Error::Validation(format!(
            "setup {:?} is invalid:\n  {}",
            setup.name,
            errors.join("\n  ")
        )))
    }
}

fn check_files(owner: &str, files: &[FileDef], base_dir: &Path, errors: &mut Vec<String>) {
    for file in files {
        if let Err(e) = files::dst_path(file) {
            errors.push(format!("{owner}: {e}"));
        }
        let src = base_dir.join(&file.src);
        let path = src.display();
        // A trailing / asks for a directory copy; a template is one file.
        let problem = match (file.template, file.src.ends_with('/')) {
            (true, _) if src.is_dir() => {
                format!("template source is a directory, not a file: {path}")
            }
            (true, _) if !src.is_file() => format!("template file not found: {path}"),
            (false, true) if base_dir.join(file.src.trim_end_matches('/')).is_file() => {
                format!("{path} is a file; drop the trailing / to copy it")
            }
            (false, true) if !src.is_dir() => format!("directory not found: {path}"),
            (false, false) if src.is_dir() => {
                format!("{path} is a directory; end src with / to copy it")
            }
            (false, false) if !src.is_file() => format!("file not found: {path}"),
            _ => continue,
        };
        errors.push(format!("{owner}: {problem}"));
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::generator::fixture;

    fn check(input: serde_json::Value, base: &Path) -> Result<()> {
        validate(&serde_json::from_value(input).unwrap(), base)
    }

    #[test]
    fn accepts_the_fixture_with_its_sources() {
        let base = fixture::sources();
        check(fixture::json(), base.path()).unwrap();
        check(
            serde_json::json!({"name": "t", "services": {}}),
            base.path(),
        )
        .unwrap();
    }

    #[test]
    fn name_and_path_rules() {
        for name in ["demo", "db", "web-app", "a_1", "9"] {
            assert!(is_name(name), "{name}");
        }
        for name in ["", "..", ".", "a/b", "Web", "-a", "_a", "a.b", "a b"] {
            assert!(!is_name(name), "{name}");
        }
        for path in ["a", "a/b.toml", "./a", "dir/", ".hidden"] {
            assert!(is_inner_path(path), "{path}");
        }
        for path in ["", ".", "./", "..", "../a", "a/../b", "a/..", "/etc/passwd"] {
            assert!(!is_inner_path(path), "{path}");
        }
    }

    #[test]
    fn reserved_gantry_service_rejected() {
        let base = fixture::sources();
        let mut input = fixture::json();
        input["services"]["gantry"] = input["services"]["db"].clone();
        let error = check(input, base.path()).unwrap_err().to_string();
        assert!(
            error.contains("service \"gantry\": the name is reserved"),
            "{error}"
        );
    }

    #[test]
    fn a_source_ends_with_a_slash_exactly_when_it_is_a_directory() {
        let base = fixture::sources();
        fixture::write(base.path(), "conf/a.toml", "");
        for (file, problem) in [
            (
                serde_json::json!({"src": "conf/", "dst": "c/", "template": true}),
                "template source is a directory",
            ),
            (
                serde_json::json!({"src": "conf", "dst": "c"}),
                "conf is a directory; end src with / to copy it",
            ),
            (
                serde_json::json!({"src": "conf/a.toml/", "dst": "c/"}),
                "conf/a.toml/ is a file; drop the trailing / to copy it",
            ),
        ] {
            let mut input = fixture::json();
            input["services"]["app"]["files"] = serde_json::json!([file]);
            let error = check(input, base.path()).unwrap_err().to_string();
            assert!(error.contains(problem), "{error}");
        }
    }

    #[test]
    fn collects_every_missing_source() {
        let base = tempfile::tempdir().unwrap();
        fs::create_dir(base.path().join("app")).unwrap();
        let mut input = fixture::json();
        input["services"]["app"]["files"] = serde_json::json!([
            {"src": "missing1.txt", "dst": "a.txt"},
            {"src": "missing/", "dst": "b/"}
        ]);
        input["services"]["db"]["image"] = serde_json::json!({
            "build": {"context": "db", "dockerfile": "Dockerfile"}
        });
        let error = check(input, base.path()).unwrap_err().to_string();
        let problems = [
            "setup \"demo\" is invalid:",
            "  service \"app\": Dockerfile not found:",
            "  service \"app\": file not found:",
            "  service \"app\": directory not found:",
            "  service \"db\": build context not found:",
            "  shared files: template file not found:",
        ];
        let lines: Vec<_> = error.lines().collect();
        assert_eq!(lines.len(), problems.len(), "{error}");
        for (line, problem) in lines.iter().zip(problems) {
            assert!(line.starts_with(problem), "{error}");
        }
    }
}
