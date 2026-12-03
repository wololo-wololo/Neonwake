// SPDX-License-Identifier: GPL-2.0-only

//! `spirv-val` for the integration tests that validate emitted modules.

use nw_shader::spirv::Module;
use std::path::PathBuf;
use std::process::Command;

/// The reviewed SPIRV-Tools builds (Vulkan SDK 1.4.363.0 and 1.4.363.1),
/// the first line of `spirv-val --version`. Moving these pins means
/// running every validation test with the new build and updating
/// docs/DEPENDENCIES.md.
const SPIRV_TOOLS: [&str; 2] = [
    "SPIRV-Tools v2026.4 v2026.4.rc2-0-gef96ed76",
    "SPIRV-Tools v2026.4 v2026.4-0-gef96ed76",
];

/// `spirv-val` from `PATH`, else from the Vulkan SDK's `Bin` directory,
/// checked to be the pinned [`SPIRV_TOOLS`] build.
fn spirv_val() -> PathBuf {
    static CHECKED: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    CHECKED
        .get_or_init(|| {
            let path = find_spirv_val();
            let output = Command::new(&path).arg("--version").output().unwrap();
            let version = String::from_utf8_lossy(&output.stdout);
            let first = version.lines().next().unwrap_or_default().trim();
            assert!(
                output.status.success() && SPIRV_TOOLS.contains(&first),
                "{} is not the pinned SPIRV-Tools build",
                path.display()
            );
            path
        })
        .clone()
}

fn find_spirv_val() -> PathBuf {
    let name = if cfg!(windows) {
        "spirv-val.exe"
    } else {
        "spirv-val"
    };
    let on_path = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|dir| dir.join(name))
        .find(|path| path.is_file());
    on_path
        .or_else(|| {
            let sdk = PathBuf::from(std::env::var_os("VULKAN_SDK")?);
            ["Bin", "bin"]
                .into_iter()
                .map(|dir| sdk.join(dir).join(name))
                .find(|path| path.is_file())
        })
        .expect("spirv-val was not found on PATH or in the Vulkan SDK")
}

pub fn validate(name: &str, module: &Module) {
    let path = std::env::temp_dir().join(format!("nw-spirv-{}-{name}.spv", std::process::id()));
    std::fs::write(&path, module.bytes()).unwrap();
    let output = Command::new(spirv_val())
        .args(["--target-env", "vulkan1.3"])
        .arg(&path)
        .output()
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    assert!(
        output.status.success(),
        "{name}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
