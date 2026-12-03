//! Authored process-supervisor fixtures. Each mode operates on generated data.
use nw_exec::Error;
use std::{
    ffi::OsString,
    io::{Write, stderr, stdout},
    os::windows::ffi::OsStrExt,
    process::{Command, Stdio},
};

pub(super) fn run(args: &[OsString]) -> Option<Result<(), Error>> {
    Some(match args.first()?.to_str()? {
        "worker-emit" => volume(args).and_then(|bytes| emit(Some(bytes))),
        "worker-flood" => emit(None),
        "worker-args" => print_arguments(&args[1..]),
        "worker-no-child" => verify_child_refused(),
        "worker-exit-259" => std::process::exit(259),
        _ => return None,
    })
}

fn volume(args: &[OsString]) -> Result<usize, Error> {
    args.get(1)
        .and_then(|n| n.to_str())
        .and_then(|n| n.parse::<usize>().ok())
        .filter(|&n| n <= 1024 * 1024)
        .ok_or(Error::Limit)
}

fn emit(mut remaining: Option<usize>) -> Result<(), Error> {
    let mut out = stdout().lock();
    let mut err = stderr().lock();
    let chunk = [b'o'; 4096];
    let error = [b'e'; 4096];
    loop {
        let n = chunk.len().min(remaining.unwrap_or(chunk.len()));
        if n == 0 {
            break;
        }
        out.write_all(&chunk[..n]).map_err(|_| Error::Host)?;
        err.write_all(&error[..n]).map_err(|_| Error::Host)?;
        remaining = remaining.map(|bytes| bytes - n);
    }
    out.flush().map_err(|_| Error::Host)?;
    err.flush().map_err(|_| Error::Host)
}

fn print_arguments(args: &[OsString]) -> Result<(), Error> {
    let mut out = stdout().lock();
    for arg in args {
        for unit in arg.encode_wide() {
            write!(out, "{unit:04x}").map_err(|_| Error::Host)?;
        }
        writeln!(out).map_err(|_| Error::Host)?;
    }
    out.flush().map_err(|_| Error::Host)
}

fn verify_child_refused() -> Result<(), Error> {
    let this_binary = std::env::current_exe().map_err(|_| Error::Host)?;
    let result = Command::new(this_binary)
        .arg("worker-args")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if result.is_ok() {
        return Err(Error::Host);
    }
    println!("child refused");
    Ok(())
}
