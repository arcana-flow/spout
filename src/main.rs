use std::process::ExitCode;

use clap::Parser;
use spout::cli::Cli;

fn main() -> ExitCode {
    let cli = Cli::parse();
    spout::runtime::run_cli(cli)
}
