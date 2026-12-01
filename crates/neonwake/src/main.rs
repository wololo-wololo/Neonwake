#![forbid(unsafe_code)]

use std::{env, ffi::OsStr, fs::File, io::Read, process::ExitCode};

use nw_replay::{Fixture, Injection, MAX_FILE_BYTES, Report, Verdict, replay};

fn read_input(path: &OsStr) -> std::io::Result<Vec<u8>> {
    let mut input = Vec::new();
    // One byte over the limit is enough for the parser to reject the input.
    File::open(path)?
        .take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut input)?;
    Ok(input)
}

fn run_replay(path: &OsStr, injection: Option<Injection>) -> ExitCode {
    // I/O errors are reduced to a reason code because their text may name a path.
    let report = match read_input(path).map(|input| Fixture::parse(&input)) {
        Ok(Ok(fixture)) => replay(fixture, injection),
        Ok(Err(diagnostic)) => Report::rejected(diagnostic),
        Err(_) => Report::unavailable(),
    };
    println!("{}", report.to_json());
    match report.verdict {
        Verdict::Pass => ExitCode::SUCCESS,
        Verdict::Fail => ExitCode::from(1),
        Verdict::Untested => ExitCode::from(3),
    }
}

fn unsupported_command() -> ExitCode {
    // Do not echo arguments: they may contain a private title name or local path.
    eprintln!("Unsupported command. Use --help. Guest execution is not implemented.");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let text: Vec<_> = args.iter().map(|arg| arg.to_str().unwrap_or("")).collect();
    match text[..] {
        [] | ["--help" | "-h"] => println!(
            "Neonwake Rust bootstrap\n\
             Usage: neonwake [--status | --version | --help]\n       \
             neonwake replay <fixture> [--inject missing-backing | skipped-work]\n\
             Replay exit codes: 0 pass, 1 fail, 2 usage error, 3 untested"
        ),
        ["--version"] => println!("neonwake {}", env!("CARGO_PKG_VERSION")),
        ["--status"] => println!(
            "Stage: Rust bootstrap\nSynthetic replay: implemented (CPU only)\nGuest execution: not implemented\nGraphics: not implemented\nTarget-title compatibility: unverified"
        ),
        ["replay", _] => return run_replay(&args[1], None),
        ["replay", _, "--inject", fault] => {
            return match Injection::parse(fault) {
                Some(injection) => run_replay(&args[1], Some(injection)),
                None => unsupported_command(),
            };
        }
        _ => return unsupported_command(),
    }
    ExitCode::SUCCESS
}
