//! Build script: embeds the application icon into the executable.
//!
//! The mark is generated in code (see `src/icon_art.rs`) so there is no binary
//! asset to keep in sync, then compiled into a resource with the Windows SDK's
//! `rc.exe`. When the SDK is missing the build still succeeds, only the
//! executable has no embedded icon (the window and the tray icon are drawn at
//! runtime either way).

use std::path::{Path, PathBuf};
use std::process::Command;

include!("src/icon_art.rs");

fn main() {
    println!("cargo:rerun-if-changed=src/icon_art.rs");
    println!("cargo:rerun-if-changed=build.rs");

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR is set by cargo"));
    let ico_path = out_dir.join("winserialnotifier.ico");
    let ico = render_ico(&[16, 24, 32, 48, 64, 128, 256]);
    if std::fs::write(&ico_path, &ico).is_err() {
        println!("cargo:warning=could not write the icon, skipping the executable icon");
        return;
    }

    let Some(rc_exe) = find_rc() else {
        println!(
            "cargo:warning=rc.exe (Windows SDK) not found: the executable will have no icon"
        );
        return;
    };

    // The .rc quotes the path, so backslashes must be escaped for the compiler.
    let escaped = ico_path.display().to_string().replace('\\', "\\\\");
    let rc_path = out_dir.join("winserialnotifier.rc");
    let script = format!(
        "1 ICON \"{escaped}\"\n\
         1 VERSIONINFO\n\
         FILEVERSION 1,0,0,0\n\
         PRODUCTVERSION 1,0,0,0\n\
         FILEFLAGSMASK 0x3fL\n\
         FILEFLAGS 0x0L\n\
         FILEOS 0x40004L\n\
         FILETYPE 0x1L\n\
         FILESUBTYPE 0x0L\n\
         BEGIN\n\
           BLOCK \"StringFileInfo\"\n\
           BEGIN\n\
             BLOCK \"040904b0\"\n\
             BEGIN\n\
               VALUE \"FileDescription\", \"Serial port hot-plug notifier\"\n\
               VALUE \"FileVersion\", \"1.0.0.0\"\n\
               VALUE \"InternalName\", \"winserialnotifier\"\n\
               VALUE \"OriginalFilename\", \"winserialnotifier.exe\"\n\
               VALUE \"ProductName\", \"WinSerialNotifier\"\n\
             END\n\
           END\n\
           BLOCK \"VarFileInfo\"\n\
           BEGIN\n\
             VALUE \"Translation\", 0x409, 1200\n\
           END\n\
         END\n"
    );
    if std::fs::write(&rc_path, script).is_err() {
        println!("cargo:warning=could not write the resource script");
        return;
    }

    let res_path = out_dir.join("winserialnotifier.res");
    let status = Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_path)
        .arg(&rc_path)
        .status();
    match status {
        Ok(status) if status.success() => {
            // link.exe accepts a compiled resource file directly.
            println!("cargo:rustc-link-arg={}", res_path.display());
        }
        Ok(status) => println!(
            "cargo:warning=rc.exe failed with {status}: the executable will have no icon"
        ),
        Err(err) => println!("cargo:warning=could not run rc.exe ({err})"),
    }
}

/// Locate the newest `rc.exe` from the Windows SDK, or one on `PATH`.
fn find_rc() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(';') {
            let candidate = Path::new(dir).join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let kits = std::env::var("ProgramFiles(x86)")
        .or_else(|_| std::env::var("ProgramFiles"))
        .ok()?;
    let bin = Path::new(&kits).join("Windows Kits").join("10").join("bin");
    let mut versions: Vec<PathBuf> = std::fs::read_dir(&bin)
        .ok()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .collect();
    versions.sort();
    for version in versions.iter().rev() {
        let candidate = version.join("x64").join("rc.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
