//! Print the README "Metric Value Reference" tables, or check/update README.md.
//!
//! ```text
//! cargo run --example metric_value_reference              # print Markdown to stdout
//! cargo run --example metric_value_reference -- --check   # exit 1 if README is stale
//! cargo run --example metric_value_reference -- --update  # rewrite README.md
//! ```

use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use monitord::metric_value_reference::{extract, render, replace};

fn readme_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("README.md")
}

fn main() -> ExitCode {
    let generated = render();
    match std::env::args().nth(1).as_deref() {
        None => {
            println!("{generated}");
            ExitCode::SUCCESS
        }
        Some("--check") => run_check(&generated),
        Some("--update") => run_update(&generated),
        Some("-h" | "--help") => {
            println!(
                "Usage: cargo run --example metric_value_reference -- [--check | --update]\n\n\
                 (no option)  print the Metric Value Reference Markdown tables\n\
                 --check      exit non-zero if README.md's generated block is stale\n\
                 --update     rewrite the generated block in README.md"
            );
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("Unknown option `{other}`; try --help");
            ExitCode::FAILURE
        }
    }
}

fn run_check(generated: &str) -> ExitCode {
    match fs::read_to_string(readme_path()) {
        Ok(readme) if extract(&readme).as_deref() == Some(generated) => {
            println!("README.md Metric Value Reference is up to date");
            ExitCode::SUCCESS
        }
        Ok(_) => {
            eprintln!(
                "README.md Metric Value Reference is out of date; run: \
                 cargo run --example metric_value_reference -- --update"
            );
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("Unable to read README.md: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_update(generated: &str) -> ExitCode {
    let path = readme_path();
    let readme = match fs::read_to_string(&path) {
        Ok(readme) => readme,
        Err(err) => {
            eprintln!("Unable to read README.md: {err}");
            return ExitCode::FAILURE;
        }
    };
    let Some(updated) = replace(&readme, generated) else {
        eprintln!("README.md is missing the generated-block markers");
        return ExitCode::FAILURE;
    };
    if updated == readme {
        println!("README.md Metric Value Reference is already up to date");
        return ExitCode::SUCCESS;
    }
    match fs::write(&path, updated) {
        Ok(()) => {
            println!("Updated README.md Metric Value Reference");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Unable to write README.md: {err}");
            ExitCode::FAILURE
        }
    }
}
