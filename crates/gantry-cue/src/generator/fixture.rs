//! The setup shared by the generator tests, and a source tree for it.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::schema::SetupJson;

/// A prebuilt database, an app built from `app/` with a rendered config and
/// a target-only probe, two targets, one shared file and every default.
pub fn json() -> Value {
    json!({
        "name": "demo",
        "services": {
            "db": {
                "container_name": "demo-db",
                "image": "postgres:16",
                "env": {"POSTGRES_PASSWORD": "dev"},
                "probes": {
                    "port": {"probe": {"type": "tcp", "port": 5432}},
                    "accepting": {
                        "probe": {"type": "log", "success": "ready to accept connections"},
                        "depends_on": ["db.port"]
                    }
                }
            },
            "app": {
                "container_name": "demo-app",
                "image": {"build": {"context": "app", "dockerfile": "Dockerfile"}},
                "env": {"DATABASE_URL": "postgres://db:5432/app"},
                "ports": ["8080"],
                "files": [{
                    "src": "app/config.toml.tmpl",
                    "dst": "config-{{ env }}.toml",
                    "template": true,
                    "context": {"env": "dev", "port": 8080}
                }],
                "start_after": ["db.ready"],
                "probes": {
                    "http": {"probe": {"type": "tcp", "port": 8080}, "depends_on": ["db.ready"]},
                    "job": {
                        "probe": {"type": "log", "success": "job done"},
                        "readiness": false,
                        "depends_on": ["app.http"]
                    }
                }
            }
        },
        "targets": {
            "infra": {"probes": ["db.ready"]},
            "integration": {"probes": ["app.ready"], "depends_on": ["infra"]}
        },
        "files": [{
            "src": "shared/routes.conf.tmpl",
            "dst": "routes-{{ env }}.conf",
            "template": true,
            "context": {"env": "dev", "app_port": 8080}
        }],
        "defaults": {
            "tcp_probe_timeout": "10s",
            "log_probe_timeout": "30s",
            "probe_backoff": {"initial": "100ms", "max": "5s", "multiplier": 2}
        }
    })
}

/// A change to `json()` for one test case.
pub type Mutation = fn(&mut Value);

pub fn setup() -> SetupJson {
    serde_json::from_value(json()).unwrap()
}

/// A project directory holding every source file that `json()` names.
pub fn sources() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "app/Dockerfile", "FROM alpine\n");
    write(dir.path(), "app/config.toml.tmpl", "port = {{ port }}\n");
    write(
        dir.path(),
        "shared/routes.conf.tmpl",
        "upstream app {{ app_port }}\n",
    );
    dir
}

/// Write `content` to `base/rel`, creating parent directories.
pub fn write(base: &Path, rel: &str, content: &str) {
    let path = base.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// Every file and directory under `dir`, with file contents, in a stable
/// order: a snapshot to compare before and after an operation.
pub fn tree(dir: &Path) -> Vec<(PathBuf, Option<String>)> {
    let mut entries = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            let rel = path.strip_prefix(dir).unwrap().to_path_buf();
            if path.is_dir() {
                pending.push(path);
                entries.push((rel, None));
            } else {
                entries.push((rel, Some(fs::read_to_string(&path).unwrap())));
            }
        }
    }
    entries.sort();
    entries
}
