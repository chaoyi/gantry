mod error;
mod generator;
mod interrupt;

use std::path::PathBuf;
use std::process;

use clap::Parser;

/// Generate a Gantry stack's docker-compose.yml and gantry.yaml from a CUE setup.
///
/// Runs `cue export` in SETUP_DIR, whose package unifies with gantry.#Setup.
/// Paths in the setup resolve from the CUE module root, the nearest directory
/// at or above SETUP_DIR that contains cue.mod. The output goes to
/// <root>/output/<name>: the two files, each service's build context and
/// files under services/<service>/, and the shared files under shared/. It
/// replaces the previous output only when generation succeeds.
///
/// Start the stack from the output directory:
///   docker compose build
///   docker compose up --no-start && docker compose start gantry
#[derive(Parser)]
#[command(name = "gantry-cue", version, verbatim_doc_comment)]
struct Cli {
    /// Directory of the setup's CUE package, such as setups/demo
    setup_dir: PathBuf,
}

fn main() {
    let cli = Cli::parse();
    if let Err(e) = interrupt::install() {
        eprintln!("error: cannot catch signals: {e}");
        process::exit(1);
    }

    match generator::generate(&cli.setup_dir) {
        Ok(output_dir) => eprintln!("generated: {}", output_dir.display()),
        Err(e @ error::Error::Interrupted) => {
            eprintln!("{e}");
            process::exit(130);
        }
        Err(e) => {
            eprintln!("error: {e}");
            process::exit(1);
        }
    }
}
