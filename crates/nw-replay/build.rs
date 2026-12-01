//! Records the source revision and compiler so reports can name what was tested.

use std::{env, fs, process::Command};

/// Everything that can change the built binary. Both the rebuild triggers and
/// the modified-tree check use this list, so the recorded state cannot go stale.
const BUILD_INPUTS: [&str; 4] = [
    "../../crates",
    "../../Cargo.toml",
    "../../Cargo.lock",
    "../../rust-toolchain.toml",
];

fn run(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    output.status.success().then(|| text.trim().to_owned())
}

/// Runs Git, but only if this workspace is the root of the repository. An
/// unpacked copy inside another repository must not report that one's state.
fn git(args: &[&str]) -> Option<String> {
    let root = run("git", &["rev-parse", "--show-toplevel"])?;
    let is_ours = fs::canonicalize(root).ok()? == fs::canonicalize("../..").ok()?;
    is_ours.then(|| run("git", args))?
}

fn main() {
    for input in BUILD_INPUTS {
        println!("cargo:rerun-if-changed={input}");
    }
    for name in ["HEAD", "logs/HEAD", "index"] {
        if let Some(path) = git(&["rev-parse", "--git-path", name]) {
            println!("cargo:rerun-if-changed={path}");
        }
    }

    // Without this flag, `git status` may rewrite the index watched above.
    let mut status = vec!["--no-optional-locks", "status", "--porcelain", "--"];
    status.extend(BUILD_INPUTS);
    let inputs = match git(&status).as_deref() {
        Some("") => "clean",
        Some(_) => "modified",
        None => "unknown",
    };
    let rustc = env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
    let recorded = |value: Option<String>| value.unwrap_or_else(|| "unknown".to_owned());
    let commit = recorded(git(&["rev-parse", "HEAD"]));
    let toolchain = recorded(run(&rustc, &["--version"]));
    println!("cargo:rustc-env=NW_COMMIT={commit}");
    println!("cargo:rustc-env=NW_BUILD_INPUTS={inputs}");
    println!("cargo:rustc-env=NW_TOOLCHAIN={toolchain}");
}
