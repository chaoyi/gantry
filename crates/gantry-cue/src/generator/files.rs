use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::error::{Error, IoContext, Result};

use super::schema::FileDef;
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
    /// `write_files`, never copied raw.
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

/// Copy a directory tree, following symlinks: a linked file is copied as
/// its target and a linked directory as its contents. A link to a directory
/// that is already being copied is reported and skipped, so a link cycle
/// cannot recurse.
pub fn copy_tree(src_dir: &Path, dst_dir: &Path, exclude: &Exclude) -> Result<()> {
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
        if src.is_symlink() && !src.exists() {
            let target = fs::read_link(&src).at(&src)?;
            return Err(Error::Failed(format!(
                "{} is a broken symlink to {}; remove it or restore its target",
                src.display(),
                target.display()
            )));
        }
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
    fs::copy(src, dst)
        .map_err(|e| Error::Failed(format!("copy {} to {}: {e}", src.display(), dst.display())))?;
    Ok(())
}

/// Write file entries into `out_dir`, a service's directory or `shared/`:
/// copy files and directories, render templates. `owner` names the
/// service or the shared files in errors.
pub fn write_files(
    owner: &str,
    files: &[FileDef],
    base_dir: &Path,
    out_dir: &Path,
    exclude: &Exclude,
) -> Result<()> {
    for file in files {
        crate::interrupt::check()?;
        let src_path = base_dir.join(&file.src);
        let dst_path = out_dir.join(dst_path(file).map_err(Error::Validation)?);

        if let Some(parent) = dst_path.parent() {
            fs::create_dir_all(parent).at(parent)?;
        }

        if file.template {
            let template = fs::read_to_string(&src_path).at(&src_path)?;
            let rendered = render(&file.src, &template, file.context.as_ref())
                .map_err(|e| Error::Failed(format!("{owner}: {e}")))?;
            fs::write(&dst_path, rendered).at(&dst_path)?;
        } else if file.src.ends_with('/') {
            copy_tree(&src_path, &dst_path, exclude)?;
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
        render("dst", &file.dst, file.context.as_ref())
            .map_err(|e| format!("dst {:?}: {e}", file.dst))?
    } else {
        file.dst.clone()
    };
    if !is_inner_path(&dst) {
        return Err(format!("dst {dst:?} must be a relative path without '..'"));
    }
    Ok(PathBuf::from(dst))
}

/// Render a Tera template without escaping. Errors call the template
/// `name` and carry Tera's whole cause chain, which holds the line and the
/// missing variable.
fn render(
    name: &str,
    template: &str,
    context: Option<&Value>,
) -> std::result::Result<String, String> {
    let context = match context {
        Some(value) => tera::Context::from_value(value.clone()).map_err(|e| chain(&e))?,
        None => tera::Context::new(),
    };
    let mut tera = tera::Tera::default();
    tera.autoescape_on(Vec::new());
    tera.add_raw_template(name, template)
        .map_err(|e| chain(&e))?;
    tera.render(name, &context).map_err(|e| chain(&e))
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

    /// `write_files` with nothing excluded.
    fn write_all(files: &[FileDef], src: &Path, out: &Path) -> Result<()> {
        write_files("test", files, src, out, &Exclude::new(out, [])?)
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
    fn a_broken_symlink_in_a_copied_directory_is_named() {
        let src = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        write(src.path(), "conf/app.toml", "");
        std::os::unix::fs::symlink("gone.toml", src.path().join("conf/old.toml")).unwrap();

        let error = write_all(
            &[file("conf/", "conf/", false, None)],
            src.path(),
            out.path(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.ends_with(
                "conf/old.toml is a broken symlink to gone.toml; remove it or restore its target"
            ),
            "{error}"
        );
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

        write_all(&files, src.path(), out.path()).unwrap();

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

        write_all(&files, src.path(), out.path()).unwrap();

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
    fn template_errors_name_the_owner_source_and_cause() {
        let src = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        write(src.path(), "bad.tmpl", "{{ missing }}");
        let files = [file("bad.tmpl", "out.txt", true, None)];

        let error = write_all(&files, src.path(), out.path())
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("test: "), "{error}");
        assert!(error.contains("'bad.tmpl'"), "{error}");
        assert!(error.contains("missing"), "{error}");
    }

    #[test]
    fn io_errors_name_the_path() {
        let src = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let files = [file("absent.txt", "absent.txt", false, None)];
        let error = write_all(&files, src.path(), out.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains("absent.txt"), "{error}");
    }
}
