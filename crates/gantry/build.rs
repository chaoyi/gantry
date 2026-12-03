use std::fs;
use std::path::Path;

use sha2::{Digest, Sha256};

/// elkjs 0.9.3's lib/elk.bundled.js, the file npm publishes in its tarball.
const ELK_URL: &str = "https://cdn.jsdelivr.net/npm/elkjs@0.9.3/lib/elk.bundled.js";
const ELK_SHA256: &str = "b0745abd7f23cd91690a1587e377edbe19fd7233c783300290936720546216d4";

fn main() {
    let elk_path = Path::new("ui/elk.bundled.js");
    if !elk_path.exists() {
        eprintln!("Downloading ELK.js...");
        // Download beside the file and move it into place only once verified.
        let part = Path::new("ui/elk.bundled.js.part");
        let output = std::process::Command::new("wget")
            .args(["-qO", "ui/elk.bundled.js.part", ELK_URL])
            .output()
            .expect("failed to download ELK.js — install wget or place ui/elk.bundled.js manually");
        if !output.status.success() {
            let _ = fs::remove_file(part);
            panic!(
                "failed to download ELK.js: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let digest = sha256(part);
        if digest != ELK_SHA256 {
            let _ = fs::remove_file(part);
            panic!("downloaded ELK.js has SHA-256 {digest}, expected {ELK_SHA256}");
        }
        fs::rename(part, elk_path).expect("move ELK.js into ui/");
    }
    let digest = sha256(elk_path);
    assert!(
        digest == ELK_SHA256,
        "ui/elk.bundled.js has SHA-256 {digest}, expected elkjs 0.9.3's {ELK_SHA256}; \
         remove it to download it again"
    );
    println!("cargo:rerun-if-changed=ui/elk.bundled.js");
}

fn sha256(path: &Path) -> String {
    let bytes = fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    format!("{:x}", Sha256::digest(bytes))
}
