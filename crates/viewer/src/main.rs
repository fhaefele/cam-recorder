use clap::Parser;

/// Inspect and play camera recordings.
#[derive(Parser)]
#[command(version)]
struct Cli {}

fn main() {
    Cli::parse();
}
