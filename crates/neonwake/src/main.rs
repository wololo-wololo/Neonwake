#![forbid(unsafe_code)]

use std::{env, process::ExitCode};

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args.is_empty() || (args.len() == 1 && (args[0] == "--help" || args[0] == "-h")) {
        println!("Neonwake Rust bootstrap\nUsage: neonwake [--status | --version | --help]");
        return ExitCode::SUCCESS;
    }
    if args.len() == 1 && args[0] == "--version" {
        println!("neonwake {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if args.len() == 1 && args[0] == "--status" {
        println!(
            "Stage: Rust bootstrap\nGuest execution: not implemented\nGraphics: not implemented\nTarget-title compatibility: unverified"
        );
        return ExitCode::SUCCESS;
    }
    // Do not echo arguments: they may contain a private title name or local path.
    eprintln!("Unsupported command. Use --help. Guest execution is not implemented.");
    ExitCode::from(2)
}
