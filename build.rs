//! Embed the multi-resolution CursorPop icon into the Windows executable as a
//! Win32 icon resource (`IDI_ICON1`, ID 1) so Explorer and the system tray can
//! load it via `LoadImageW` / `LoadIconW`.
//!
//! The build fails loudly if `assets/cursorpop.ico` is missing, empty, or does
//! not contain the required 16/32/48/256 px entries; there is no silent skip.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const REQUIRED_SIZES: [u16; 4] = [16, 32, 48, 256];

fn main() {
    println!("cargo:rerun-if-changed=assets/cursorpop.ico");
    println!("cargo:rerun-if-changed=resources/cursorpop.rc");
    println!("cargo:rerun-if-changed=resources/resource.h");
    println!("cargo:rerun-if-changed=resources/cursorpop.manifest");

    let manifest_dir =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set"));
    let icon = manifest_dir.join("assets").join("cursorpop.ico");
    let rc = manifest_dir.join("resources").join("cursorpop.rc");

    let meta = fs::metadata(&icon).unwrap_or_else(|err| {
        panic!(
            "CursorPop icon resource is required but {} is unreadable: {err}",
            icon.display()
        )
    });
    if !meta.is_file() || meta.len() == 0 {
        panic!(
            "CursorPop icon resource is required but {} is empty",
            icon.display()
        );
    }

    let bytes = fs::read(&icon)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", icon.display()));
    validate_ico(&bytes)
        .unwrap_or_else(|err| panic!("invalid icon {}: {err}", icon.display()));

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set"));
    let res = out_dir.join("cursorpop.res");
    let windres = env::var_os("WINDRES").unwrap_or_else(|| "windres".into());

    // Pass relative input/include paths: windres forwards include directories
    // to its preprocessor without quoting, so absolute paths with spaces fail.
    let status = Command::new(&windres)
        .current_dir(&manifest_dir)
        .arg("--input")
        .arg(Path::new("resources").join("cursorpop.rc"))
        .arg("--output")
        .arg(&res)
        .arg("--output-format")
        .arg("coff")
        .arg("--include-dir")
        .arg("resources")
        .arg("--include-dir")
        .arg(".")
        .status()
        .unwrap_or_else(|err| {
            panic!(
                "failed to launch windres (set WINDRES or install MinGW binutils): {err}"
            )
        });
    if !status.success() {
        panic!("windres failed to compile {} (status {status})", rc.display());
    }

    println!("cargo:rustc-link-arg-bins={}", res.display());
}

/// Validate the ICONDIR header and directory entries of a Windows `.ico`.
fn validate_ico(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() < 6 {
        return Err("file is shorter than the 6-byte ICONDIR header".into());
    }
    let reserved = u16::from_le_bytes([bytes[0], bytes[1]]);
    let kind = u16::from_le_bytes([bytes[2], bytes[3]]);
    let count = u16::from_le_bytes([bytes[4], bytes[5]]);
    if reserved != 0 || kind != 1 {
        return Err(format!(
            "bad ICONDIR header (reserved={reserved}, type={kind})"
        ));
    }
    if count == 0 {
        return Err("icon contains no entries".into());
    }
    let dir_end = 6usize
        .checked_add(16usize * count as usize)
        .ok_or("icon directory size overflow")?;
    if bytes.len() < dir_end {
        return Err("truncated icon directory".into());
    }

    let mut found = Vec::with_capacity(count as usize);
    for i in 0..count as usize {
        let e = &bytes[6 + i * 16..6 + (i + 1) * 16];
        let width = if e[0] == 0 { 256 } else { e[0] as u16 };
        let height = if e[1] == 0 { 256 } else { e[1] as u16 };
        let planes = u16::from_le_bytes([e[4], e[5]]);
        let bpp = u16::from_le_bytes([e[6], e[7]]);
        let size = u32::from_le_bytes([e[8], e[9], e[10], e[11]]) as usize;
        let offset = u32::from_le_bytes([e[12], e[13], e[14], e[15]]) as usize;
        if width != height || width == 0 {
            return Err(format!("entry {i} is not square: {width}x{height}"));
        }
        if planes != 1 || bpp == 0 {
            return Err(format!(
                "entry {i} has invalid format (planes={planes}, bpp={bpp})"
            ));
        }
        if size == 0 || offset < dir_end || offset.checked_add(size).map_or(true, |end| end > bytes.len())
        {
            return Err(format!(
                "entry {i} has out-of-bounds image data (offset={offset}, size={size})"
            ));
        }
        found.push((width, height));
    }

    for required in REQUIRED_SIZES {
        if !found.contains(&(required, required)) {
            return Err(format!("missing required {required} px entry"));
        }
    }
    Ok(())
}
