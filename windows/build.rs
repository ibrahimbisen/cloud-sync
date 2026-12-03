// Embeds the app icon and version info into the .exe (Windows targets only).
//  - GNU target (cross-build from a Mac, or MinGW): x86_64-w64-mingw32-windres / windres
//  - MSVC target (normal Windows build): rc.exe from the Windows SDK, if found; otherwise skipped
fn main() {
    println!("cargo:rerun-if-changed=res/app.rc");
    println!("cargo:rerun-if-changed=res/app.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = std::env::var("OUT_DIR").unwrap();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let run = |cmd: &str, args: &[&str]| {
        std::process::Command::new(cmd).args(args).current_dir("res").status().map(|s| s.success()).unwrap_or(false)
    };
    if env == "gnu" {
        let o = format!("{out}/app.res.o");
        let ok = run("x86_64-w64-mingw32-windres", &["app.rc", "-O", "coff", "-o", &o])
            || run("windres", &["app.rc", "-O", "coff", "-o", &o]);
        if ok {
            println!("cargo:rustc-link-arg-bins={o}");
            return;
        }
    } else {
        let o = format!("{out}/app.res");
        if run("rc", &["/nologo", "/fo", &o, "app.rc"]) {
            println!("cargo:rustc-link-arg-bins={o}");
            return;
        }
    }
    println!("cargo:warning=app icon not embedded (no resource compiler found); the tray shows a default icon");
}
