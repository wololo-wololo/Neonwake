#![forbid(unsafe_code)]

use std::{env, fs::File, io::Read, path::Path, process::ExitCode};

fn load(path: &Path) -> Result<Vec<u8>, &'static str> {
    // Bound the read itself, including files that grow after being opened.
    // Never print file contents, names, host I/O errors, or private paths.
    let file = File::open(path).map_err(|_| "Cannot open input.")?;
    let mut bytes = Vec::new();
    file.take(nw_shader::MAX_CODE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Cannot read input.")?;
    Ok(bytes)
}

fn inspect(path: &Path, shader: bool) -> Result<(), &'static str> {
    let bytes = load(path)?;
    let words = nw_shader::code_words(&bytes)
        .map_err(|_| "Input must contain 1 to 1048576 bytes of complete little-endian dwords.")?;
    if shader {
        let instructions =
            nw_shader::Instructions::new(&words).map_err(|_| "Invalid code size.")?;
        let mut count = 0;
        for result in instructions {
            match result {
                Ok(_) => count += 1,
                Err(error) => {
                    let pc = match error {
                        nw_shader::Error::Instruction { pc, .. }
                        | nw_shader::Error::UnsupportedOpcode { pc, .. } => pc,
                        _ => 0,
                    };
                    eprintln!("Shader inspection stopped at byte offset {pc}.");
                    return Err("Unsupported or truncated instruction.");
                }
            }
        }
        println!(
            "RDNA snapshot: {count} named instructions, {} dwords.\nLinear decoding only; this command does not compile or execute.",
            words.len()
        );
    } else {
        let packets = nw_gpu::Packets::new(&words).map_err(|_| "Invalid stream size.")?;
        let mut count = 0;
        for result in packets {
            match result {
                Ok(_) => count += 1,
                Err(error) => {
                    let offset = match error {
                        nw_gpu::Error::UnsupportedType { offset, .. }
                        | nw_gpu::Error::Truncated { offset, .. } => offset,
                        _ => 0,
                    };
                    eprintln!("PM4 inspection stopped at dword offset {offset}.");
                    return Err("Unsupported packet type or truncated packet.");
                }
            }
        }
        println!(
            "PM4 snapshot: {count} packets, {} dwords.\nFraming only; opcode payload semantics and execution are not validated.",
            words.len()
        );
    }
    Ok(())
}

fn compile_file(path: &Path) -> Result<(), &'static str> {
    let bytes = load(path)?;
    if bytes.is_empty()
        || !bytes.len().is_multiple_of(4)
        || bytes.len() / 4 > nw_shader::memory::MAX_COMPILE_INSTRUCTIONS
    {
        return Err("Compilation requires 1 to 65536 bytes of complete dwords.");
    }
    let memory = nw_memory::Memory::new(bytes.len());
    let backing = memory
        .allocate(bytes.len())
        .map_err(|_| "Cannot allocate code backing.")?;
    let range = nw_memory::ByteRange::new(nw_memory::GuestVa(0x1000), bytes.len() as u64)
        .map_err(|_| "Invalid code range.")?;
    let mapping = memory
        .map(range, backing, 0, nw_memory::Protection::ReadWrite)
        .map_err(|_| "Cannot map code backing.")?;
    memory
        .lease(mapping)
        .map_err(|_| "Cannot lease code backing.")?
        .write(range.start(), &bytes)
        .map_err(|_| "Cannot populate code backing.")?;
    let snapshot = nw_shader::memory::Snapshot::capture(&memory, mapping, range)
        .map_err(|_| "Cannot capture code.")?;
    let mut options = nw_shader::translate::TranslateOptions::compute(32, 0);
    options.strict_mode_writes = true;
    let shader = nw_shader::memory::compile(snapshot, &options)
        .map_err(|_| "Shader compilation refused: malformed, unsupported, or over budget.")?;
    println!(
        "Verified SSA: {} CFG blocks, {} IR instructions.\nSynthetic profile: compute, wave32, no user SGPRs, code base 0x1000.\nNo SPIR-V emission or GPU execution.",
        shader.compiled.stats.cfg_blocks, shader.compiled.stats.instructions
    );
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args.is_empty() || (args.len() == 1 && (args[0] == "--help" || args[0] == "-h")) {
        println!(
            "Neonwake Rust bootstrap\nUsage: neonwake [--status | --version | --help]\n       neonwake --inspect-shader FILE\n       neonwake --inspect-pm4 FILE\n       neonwake --compile-shader FILE\nInspection accepts raw little-endian dword snapshots up to 1 MiB; it does not execute them."
        );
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
    if args.len() == 2 && args[0] == "--compile-shader" {
        return match compile_file(Path::new(&args[1])) {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("{message}");
                ExitCode::from(2)
            }
        };
    }
    if args.len() == 2 && (args[0] == "--inspect-shader" || args[0] == "--inspect-pm4") {
        return match inspect(Path::new(&args[1]), args[0] == "--inspect-shader") {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("{message}");
                ExitCode::from(2)
            }
        };
    }
    // Do not echo arguments: they may contain a private title name or local path.
    eprintln!("Unsupported command. Use --help. Guest execution is not implemented.");
    ExitCode::from(2)
}
