//! Writing `output/<name>`: everything is staged in a sibling directory
//! and moved into place only once complete, so a failure or an interrupt
//! leaves the previous output as it was.

use std::fs;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

use crate::error::{Error, IoContext, Result};

use super::files;
use super::schema::{ImageDef, SetupJson};

/// The generated configuration files.
pub struct Documents {
    pub compose: String,
    pub gantry: String,
}

/// Write the setup's output under `<base_dir>/output/<name>`, replacing the
/// previous output, and return its path.
pub fn write(setup: &SetupJson, documents: &Documents, base_dir: &Path) -> Result<PathBuf> {
    let output_root = base_dir.join("output");
    fs::create_dir_all(&output_root).at(&output_root)?;
    // Removed on drop unless it has been moved into place.
    let staging = tempfile::Builder::new()
        .prefix(&format!(".{}.", setup.name))
        .tempdir_in(&output_root)
        .at(&output_root)?;
    let stage = staging.path();
    // tempfile creates the directory private; match its siblings.
    let permissions = fs::metadata(&output_root).at(&output_root)?.permissions();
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
    let exclude = files::Exclude::new(&output_root, templates)?;

    for (svc_name, svc_def) in &setup.services {
        crate::interrupt::check()?;
        let svc_output_dir = stage.join("services").join(svc_name);
        fs::create_dir_all(&svc_output_dir).at(&svc_output_dir)?;
        if let ImageDef::Build { build } = &svc_def.image {
            files::copy_tree(&base_dir.join(&build.context), &svc_output_dir, &exclude)?;
        }
        let owner = format!("service {svc_name:?}");
        files::write_files(&owner, &svc_def.files, base_dir, &svc_output_dir, &exclude)?;
    }

    if !setup.files.is_empty() {
        let shared_dir = stage.join("shared");
        fs::create_dir_all(&shared_dir).at(&shared_dir)?;
        files::write_files(
            "shared files",
            &setup.files,
            base_dir,
            &shared_dir,
            &exclude,
        )?;
    }

    crate::interrupt::check()?;
    let output_dir = output_root.join(&setup.name);
    replace_dir(staging, &output_dir)?;
    Ok(output_dir)
}

/// Move a finished staging directory to `dst`, replacing what is there. The
/// previous output is set aside first and removed only after the move; a
/// `dst` that is not a directory is refused, not removed.
fn replace_dir(staging: TempDir, dst: &Path) -> Result<()> {
    let root = dst.parent().expect("dst has a parent");
    let previous = match fs::symlink_metadata(dst) {
        Ok(found) if !found.is_dir() => {
            return Err(Error::Failed(format!(
                "{} is not a directory; move it away to let gantry-cue write the output there",
                dst.display()
            )));
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generator::{fixture, generate_from_json};

    #[test]
    fn an_output_path_that_is_not_a_directory_is_left_alone() {
        let base = fixture::sources();
        fixture::write(base.path(), "output/demo", "not ours");
        let before = fixture::tree(base.path());

        let error = generate_from_json(&fixture::json().to_string(), base.path()).unwrap_err();
        assert!(error.to_string().contains("is not a directory"), "{error}");
        assert_eq!(fixture::tree(base.path()), before);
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
}
