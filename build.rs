// SPDX-License-Identifier: GPL-3.0-or-later

//! Sets `cfg(neon)` for 32-bit ARM builds with NEON, which stable Rust
//! doesn't expose as `cfg(target_feature = "neon")`, and on Windows gives
//! the .exe its icon and version info.

use std::env;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(neon)");
    println!("cargo::rerun-if-env-changed=CARGO_ENCODED_RUSTFLAGS");
    let arm = env::var("CARGO_CFG_TARGET_ARCH").is_ok_and(|a| a == "arm");
    let target = env::var("TARGET").unwrap_or_default();
    let flags = env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default();
    // `-C target-feature=+neon`, as the ARMv7 release is built.
    let enabled = flags
        .split('\x1f')
        .any(|f| f.contains("target-feature=") && f.split(['=', ',']).any(|x| x == "+neon"));
    if arm && (target.contains("neon") || enabled) {
        println!("cargo::rustc-cfg=neon");
    }
    #[cfg(windows)]
    windows_resources();
}

/// Embeds the icon and version info (shown in Explorer's Properties) in
/// the .exe, from a resource script written with the crate's version.
#[cfg(windows)]
fn windows_resources() {
    println!("cargo::rerun-if-changed=assets/cdverify.ico");
    let var = |k: &str| env::var(k).unwrap_or_default();
    let icon = std::path::Path::new(&var("CARGO_MANIFEST_DIR")).join("assets/cdverify.ico");
    let icon = icon.display().to_string().replace('\\', "\\\\");
    let version = var("CARGO_PKG_VERSION");
    let numeric = ["MAJOR", "MINOR", "PATCH"]
        .map(|p| var(&format!("CARGO_PKG_VERSION_{p}")))
        .join(",");
    let description = var("CARGO_PKG_DESCRIPTION");
    let rc = format!(
        r#"#include <winver.h>
1 ICON "{icon}"
1 VERSIONINFO
FILEVERSION {numeric},0
PRODUCTVERSION {numeric},0
FILEOS VOS_NT_WINDOWS32
FILETYPE VFT_APP
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "CompanyName", "Rosen Penev"
      VALUE "Comments", "{description}"
      VALUE "FileDescription", "cdverify"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "cdverify"
      VALUE "LegalCopyright", "GPL-3.0-or-later"
      VALUE "OriginalFilename", "cdverify.exe"
      VALUE "ProductName", "cdverify"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    );
    let path = std::path::Path::new(&var("OUT_DIR")).join("cdverify.rc");
    if let Err(e) = std::fs::write(&path, rc) {
        panic!("writing {}: {e}", path.display());
    }
    // Required: a release without its icon should fail to build.
    if let Err(e) = embed_resource::compile(&path, embed_resource::NONE).manifest_required() {
        panic!("embedding the icon: {e}");
    }
}
