use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::error::{Error, IoContext, Result};

use super::schema::{BuildDef, FileDef};
use super::validate::is_inner_path;

/// Directory names never copied. A build output directory such as `target/`
/// is copied, since a Dockerfile may `COPY` an artifact from it.
const SKIPPED_DIRS: [&str; 1] = [".git"];

/// What directory copies leave out besides `SKIPPED_DIRS` and `.cue` files.
/// Paths are canonical.
pub struct Exclude {
    /// The generator's own output root, so that a build context of `.` does
    /// not copy the output into itself.
    output_root: PathBuf,
    /// Template sources of every service and shared file: rendered by
    /// `process_files`, never copied raw.
    templates: Vec<PathBuf>,
}

impl Exclude {
    pub fn new(output_root: &Path, templates: impl IntoIterator<Item = PathBuf>) -> Result<Self> {
        Ok(Self {
            output_root: canonical(output_root)?,
            templates: templates
                .into_iter()
                .map(|path| canonical(&path))
                .collect::<Result<_>>()?,
        })
    }
}

fn canonical(path: &Path) -> Result<PathBuf> {
    path.canonicalize().at(path)
}

/// Copy a service's build context into its output directory.
pub fn copy_build_context(
    build: &BuildDef,
    base_dir: &Path,
    output_svc_dir: &Path,
    exclude: &Exclude,
) -> Result<()> {
    copy_tree(
        &canonical(&base_dir.join(&build.context))?,
        output_svc_dir,
        exclude,
    )
}

/// Copy a directory tree, following symlinks: a linked file is copied as
/// its target and a linked directory as its contents. A link to a directory
/// that is already being copied is reported and skipped, so a link cycle
/// cannot recurse.
fn copy_tree(src_dir: &Path, dst_dir: &Path, exclude: &Exclude) -> Result<()> {
    copy_dir(&canonical(src_dir)?, dst_dir, exclude, &mut Vec::new())
}

/// `src_dir` is canonical; `ancestors` are the canonical directories being
/// copied above it.
fn copy_dir(
    src_dir: &Path,
    dst_dir: &Path,
    exclude: &Exclude,
    ancestors: &mut Vec<PathBuf>,
) -> Result<()> {
    ancestors.push(src_dir.to_path_buf());
    fs::create_dir_all(dst_dir).at(dst_dir)?;
    for entry in fs::read_dir(src_dir).at(src_dir)? {
        crate::interrupt::check()?;
        let entry = entry.at(src_dir)?;
        let name = entry.file_name();
        let src = entry.path();
        let dst = dst_dir.join(&name);
        let real = canonical(&src)?;
        if real.is_dir() {
            if SKIPPED_DIRS.iter().any(|skipped| name == *skipped) || real == exclude.output_root {
                continue;
            }
            if ancestors.contains(&real) {
                eprintln!(
                    "warning: not following {}: it links back to {}",
                    src.display(),
                    real.display()
                );
                continue;
            }
            copy_dir(&real, &dst, exclude, ancestors)?;
        } else if src.extension().is_none_or(|ext| ext != "cue")
            && !exclude.templates.contains(&real)
        {
            copy_file(&src, &dst)?;
        }
    }
    ancestors.pop();
    Ok(())
}

fn copy_file(src: &Path, dst: &Path) -> Result<()> {
    fs::copy(src, dst).map_err(|e| {
        Error::Operation(format!("copy {} to {}: {e}", src.display(), dst.display()))
    })?;
    Ok(())
}

/// Process file entries for a service: copy static files and directories,
/// render templates.
pub fn process_files(
    files: &[FileDef],
    base_dir: &Path,
    output_svc_dir: &Path,
    exclude: &Exclude,
) -> Result<()> {
    for file in files {
        crate::interrupt::check()?;
        let src_path = base_dir.join(&file.src);
        let dst_path = output_svc_dir.join(dst_path(file).map_err(Error::Validation)?);

        if let Some(parent) = dst_path.parent() {
            fs::create_dir_all(parent).at(parent)?;
        }

        if file.template {
            let template = fs::read_to_string(&src_path).at(&src_path)?;
            let rendered = render(&template, file.context.as_ref())
                .map_err(|e| Error::Config(format!("{}: {e}", src_path.display())))?;
            fs::write(&dst_path, rendered).at(&dst_path)?;
        } else if file.src.ends_with('/') {
            copy_tree(&canonical(&src_path)?, &dst_path, exclude)?;
        } else {
            copy_file(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

/// Where a file entry lands, relative to its output directory. Template
/// syntax in `dst` is rendered with the entry's context; the result must
/// stay inside the output directory.
pub fn dst_path(file: &FileDef) -> std::result::Result<PathBuf, String> {
    let dst = if file.dst.contains("{{") {
        render(&file.dst, file.context.as_ref()).map_err(|e| format!("dst {:?}: {e}", file.dst))?
    } else {
        file.dst.clone()
    };
    if !is_inner_path(&dst) {
        return Err(format!("dst {dst:?} must be a relative path without '..'"));
    }
    Ok(PathBuf::from(dst))
}

/// Render a Tera template. The message carries Tera's whole cause chain,
/// which holds the line and the missing variable.
fn render(template: &str, context: Option<&Value>) -> std::result::Result<String, String> {
    let context = match context {
        Some(value) => tera::Context::from_value(value.clone()).map_err(|e| chain(&e))?,
        None => tera::Context::new(),
    };
    tera::Tera::one_off(template, &context, false).map_err(|e| chain(&e))
}

fn chain(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message = format!("{message}: {cause}");
        source = cause.source();
    }
    format!("template error: {message}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generator::fixture::write;
    use serde_json::json;

    fn no_exclusions(out: &Path) -> Exclude {
        Exclude::new(out, []).unwrap()
    }

    fn file(src: &str, dst: &str, template: bool, context: Option<Value>) -> FileDef {
        FileDef {
            src: src.into(),
            dst: dst.into(),
            template,
            context,
        }
    }

    #[test]
    fn template_rendering() {
        let src = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        write(
            src.path(),
            "config.toml.tmpl",
            "port = {{ port }}\nlog_level = \"{{ log_level }}\"\n",
        );
        let context = json!({"port": 8080, "log_level": "info", "env": "dev"});
        let files = [file(
            "config.toml.tmpl",
            "config-{{ env }}.toml",
            true,
            Some(context),
        )];

        process_files(&files, src.path(), out.path(), &no_exclusions(out.path())).unwrap();

        let content = fs::read_to_string(out.path().join("config-dev.toml")).unwrap();
        assert_eq!(content, "port = 8080\nlog_level = \"info\"\n");
    }

    #[test]
    fn static_file_and_directory_copy() {
        let src = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        write(src.path(), "readme.txt", "hello");
        write(src.path(), "migrations/001.sql", "CREATE TABLE t;");
        write(src.path(), "migrations/sub/002.sql", "ALTER TABLE t;");
        let files = [
            file("readme.txt", "config/readme.txt", false, None),
            file("migrations/", "migrations/", false, None),
        ];

        process_files(&files, src.path(), out.path(), &no_exclusions(out.path())).unwrap();

        let out = out.path();
        assert_eq!(
            fs::read_to_string(out.join("config/readme.txt")).unwrap(),
            "hello"
        );
        assert_eq!(
            fs::read_to_string(out.join("migrations/001.sql")).unwrap(),
            "CREATE TABLE t;"
        );
        assert!(out.join("migrations/sub/002.sql").is_file());
    }

    #[test]
    fn template_errors_name_the_source_and_cause() {
        let src = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        write(src.path(), "bad.tmpl", "{{ missing }}");
        let files = [file("bad.tmpl", "out.txt", true, None)];

        let error = process_files(&files, src.path(), out.path(), &no_exclusions(out.path()))
            .unwrap_err()
            .to_string();
        assert!(error.contains("bad.tmpl"), "{error}");
        assert!(error.contains("missing"), "{error}");
    }

    #[test]
    fn io_errors_name_the_path() {
        let src = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let files = [file("absent.txt", "absent.txt", false, None)];
        let error = process_files(&files, src.path(), out.path(), &no_exclusions(out.path()))
            .unwrap_err()
            .to_string();
        assert!(error.contains("absent.txt"), "{error}");
    }

    #[test]
    fn build_context_copy() {
        let base = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        write(base.path(), "Dockerfile", "FROM alpine");
        let build = BuildDef {
            context: ".".into(),
            dockerfile: "Dockerfile".into(),
        };
        copy_build_context(&build, base.path(), out.path(), &no_exclusions(out.path())).unwrap();
        assert_eq!(
            fs::read_to_string(out.path().join("Dockerfile")).unwrap(),
            "FROM alpine"
        );
    }
}
