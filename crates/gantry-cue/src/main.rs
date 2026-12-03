mod error;
mod generator;
mod interrupt;

use std::path::PathBuf;
use std::process;

use clap::Parser;

/// CUE-based configuration generator for Gantry.
///
/// Exports a CUE setup directory into docker-compose.yml + gantry.yaml,
/// ready for `docker compose up`. Paths in the setup resolve from the CUE
/// module root (the nearest directory containing cue.mod), and the output
/// goes to <root>/output/<name>.
#[derive(Parser)]
#[command(name = "gantry-cue", version)]
struct Cli {
    /// Path to the setup directory (e.g. setups/demo)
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
