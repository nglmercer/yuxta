mod doctor;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "yuxta", version, about = "Your tablet, to one side: any device with a browser as an extended monitor")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create the virtual monitor, start streaming and show the URL and QR code
    Up,
    /// Stop streaming and remove the virtual monitor
    Down,
    /// Pair a new device with a PIN or QR code
    Pair,
    /// Check the environment, dependencies, GPU, compositor and network
    Doctor,
    /// Show the active session, connected devices and latency
    Status,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Doctor => doctor::run(),
        Command::Up | Command::Down | Command::Pair | Command::Status => {
            eprintln!("yuxta: this command is not implemented yet in {}; run `yuxta doctor` to check your system", env!("CARGO_PKG_VERSION"));
            ExitCode::from(2)
        }
    }
}
