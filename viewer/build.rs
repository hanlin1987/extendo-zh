//! Embeds the icon and version block into the Windows .exe.
//!
//! Same approach as the host's `build.rs`: `winresource` shells out to
//! `reg.exe` to find the SDK's `rc.exe`, and on a machine where that is on the
//! Windows Security Center program blacklist the build silently produces an exe
//! with no icon and no version info. Compiling the resource script ourselves
//! works from a plain path and needs nothing but `rc.exe`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=../assets/viewer.ico");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    match embed() {
        Ok(()) => {}
        Err(e) => println!("cargo:warning=could not embed Windows icon: {e}"),
    }
}

fn embed() -> Result<(), String> {
    let out = PathBuf::from(std::env::var("OUT_DIR").map_err(|e| e.to_string())?);

    let ico = Path::new(env!("CARGO_MANIFEST_DIR")).join("../assets/viewer.ico");
    let ico = std::fs::canonicalize(&ico).map_err(|e| format!("{}: {e}", ico.display()))?;
    // rc.exe does not understand the \\?\ verbatim prefix canonicalize adds.
    let ico = plain_path(&ico);

    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
    let mut nums = version.split('.').map(|p| p.parse::<u16>().unwrap_or(0));
    let (maj, min, patch) = (
        nums.next().unwrap_or(0),
        nums.next().unwrap_or(0),
        nums.next().unwrap_or(0),
    );

    let script = format!(
        r#"#pragma code_page(65001)
1 ICON "{icon}"
1 VERSIONINFO
FILEVERSION {maj},{min},{patch},0
PRODUCTVERSION {maj},{min},{patch},0
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "CompanyName", "Extendo"
      VALUE "FileDescription", "Extendo - 副屏客户端"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "extendo-viewer"
      VALUE "OriginalFilename", "extendo-viewer.exe"
      VALUE "ProductName", "Extendo 副屏客户端"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
        icon = ico.display().to_string().replace('\\', "\\\\"),
    );

    let rc_path = out.join("extendo-viewer.rc");
    std::fs::write(&rc_path, script).map_err(|e| e.to_string())?;

    // GNU (MinGW) target links with gcc, which cannot consume the MSVC .res
    // format rc.exe produces. Compile with windres into a COFF object instead.
    let target = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target == "gnu" {
        let obj_path = out.join("extendo-viewer-res.o");
        let windres = find_windres().ok_or("windres.exe not found (GNU target)")?;
        let output = Command::new(&windres)
            .arg("-J")
            .arg("rc")
            .arg("-O")
            .arg("coff")
            .arg(&rc_path)
            .arg(&obj_path)
            .output()
            .map_err(|e| format!("running {}: {e}", windres.display()))?;
        if !output.status.success() {
            return Err(format!(
                "windres failed: {}{}",
                String::from_utf8_lossy(&output.stdout).trim(),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        println!("cargo:rustc-link-arg={}", obj_path.display());
        return Ok(());
    }

    let rc = find_rc().ok_or("rc.exe not found (set SMON_RC to its path)")?;
    let res_path = out.join("extendo-viewer.res");
    let output = Command::new(&rc)
        .arg("/nologo")
        .arg(format!("/fo{}", res_path.display()))
        .arg(&rc_path)
        .output()
        .map_err(|e| format!("running {}: {e}", rc.display()))?;
    if !output.status.success() {
        return Err(format!(
            "rc.exe failed: {}{}",
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    println!("cargo:rustc-link-arg={}", res_path.display());
    Ok(())
}

/// `\\?\D:\dir\file` -> `D:\dir\file` (rc.exe rejects the verbatim prefix).
fn plain_path(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) => PathBuf::from(rest),
        None => p.to_path_buf(),
    }
}

fn find_rc() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("SMON_RC") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    // Newest Windows 10/11 SDK, x64 resource compiler.
    let bins = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut best: Option<(Vec<u32>, PathBuf)> = None;
    if let Ok(rd) = std::fs::read_dir(bins) {
        for entry in rd.flatten() {
            let candidate = entry.path().join("x64").join("rc.exe");
            if !candidate.is_file() {
                continue;
            }
            let key: Vec<u32> = entry
                .file_name()
                .to_string_lossy()
                .split('.')
                .map(|s| s.parse().unwrap_or(0))
                .collect();
            if best.as_ref().is_none_or(|(b, _)| key > *b) {
                best = Some((key, candidate));
            }
        }
    }
    best.map(|(_, p)| p)
}

/// Locates MinGW's resource compiler for the GNU target.
fn find_windres() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("SMON_WINDRES") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    let candidates = [
        Path::new(r"C:\ProgramData\mingw64\mingw64\bin\windres.exe").to_path_buf(),
        Path::new(r"C:\mingw64\bin\windres.exe").to_path_buf(),
    ];
    candidates.into_iter().find(|p| p.is_file())
}
