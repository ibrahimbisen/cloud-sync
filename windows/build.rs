// Embeds the app icon and version info into the .exe (Windows targets only).
//  - GNU target (cross-build from a Mac, or MinGW): x86_64-w64-mingw32-windres / windres
//  - MSVC target (normal Windows build): rc.exe from the Windows SDK. It is not on the PATH outside of a Visual
//    Studio prompt (nor on GitHub's runners), so the installed SDKs are searched for it.
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=res/app.rc");
    println!("cargo:rerun-if-changed=res/app.ico");
    println!("cargo:rerun-if-env-changed=WindowsSdkVerBinPath");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = std::env::var("OUT_DIR").unwrap();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let run = |cmd: &Path, args: &[&str]| {
        std::process::Command::new(cmd).args(args).current_dir("res").status().map(|s| s.success()).unwrap_or(false)
    };
    // The version that Explorer shows is the one in Cargo.toml.
    let rc = format!("{out}/app.rc");
    std::fs::write(&rc, with_version(&std::fs::read_to_string("res/app.rc").unwrap(), &std::env::var("CARGO_PKG_VERSION").unwrap())).unwrap();
    if env == "gnu" {
        let o = format!("{out}/app.res.o");
        let args = ["-I", ".", &rc, "-O", "coff", "-o", &o];
        if run(Path::new("x86_64-w64-mingw32-windres"), &args) || run(Path::new("windres"), &args) {
            println!("cargo:rustc-link-arg-bins={o}");
            return;
        }
    } else {
        let o = format!("{out}/app.res");
        if resource_compilers().iter().any(|exe| run(exe, &["/nologo", "/i", ".", "/fo", &o, &rc])) {
            println!("cargo:rustc-link-arg-bins={o}");
            return;
        }
    }
    println!("cargo:warning=app icon not embedded (no resource compiler found); Explorer shows a default icon");
}

fn with_version(rc: &str, version: &str) -> String {
    let mut n: Vec<u16> = version.split('-').next().unwrap().split('.').map(|p| p.parse().unwrap_or(0)).collect();
    n.resize(4, 0);
    let commas = format!("{},{},{},{}", n[0], n[1], n[2], n[3]);
    let line = |l: &str| match l.trim_start() {
        t if t.starts_with("FILEVERSION") => format!("FILEVERSION {commas}"),
        t if t.starts_with("PRODUCTVERSION") => format!("PRODUCTVERSION {commas}"),
        t if t.starts_with("VALUE \"FileVersion\"") => format!("      VALUE \"FileVersion\", \"{version}\""),
        t if t.starts_with("VALUE \"ProductVersion\"") => format!("      VALUE \"ProductVersion\", \"{version}\""),
        _ => l.to_string(),
    };
    rc.lines().map(line).collect::<Vec<_>>().join("\r\n") + "\r\n"
}

/// rc.exe on the PATH, then that of the Visual Studio prompt, then those of the installed SDKs, newest first.
fn resource_compilers() -> Vec<PathBuf> {
    let arch = if std::env::var("HOST").unwrap_or_default().starts_with("aarch64") { "arm64" } else { "x64" };
    let mut all = vec![PathBuf::from("rc.exe")];
    if let Some(dir) = std::env::var_os("WindowsSdkVerBinPath") {
        all.push(Path::new(&dir).join(arch).join("rc.exe"));
    }
    let mut kits: Vec<PathBuf> = ["ProgramFiles(x86)", "ProgramFiles"].iter().filter_map(std::env::var_os).map(|p| Path::new(&p).join("Windows Kits\\10")).collect();
    kits.extend(kits_root());
    let mut found: Vec<(Vec<u32>, PathBuf)> = Vec::new();
    for bin in kits.iter().filter_map(|k| std::fs::read_dir(k.join("bin")).ok()).flatten().flatten() {
        let version: Vec<u32> = bin.file_name().to_string_lossy().split('.').filter_map(|p| p.parse().ok()).collect();
        for a in [arch, "x86"] {
            let exe = bin.path().join(a).join("rc.exe");
            if version.len() == 4 && exe.is_file() {
                found.push((version.clone(), exe));
            }
        }
    }
    found.sort_by(|a, b| b.0.cmp(&a.0)); // (stable: x64 stays before x86)
    all.extend(found.into_iter().map(|f| f.1));
    all
}

/// An SDK that was installed somewhere else.
fn kits_root() -> Option<PathBuf> {
    let key = r"HKLM\SOFTWARE\Microsoft\Windows Kits\Installed Roots";
    let out = std::process::Command::new("reg").args(["query", key, "/v", "KitsRoot10", "/reg:32"]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    Some(PathBuf::from(text.split("REG_SZ").nth(1)?.trim()))
}
