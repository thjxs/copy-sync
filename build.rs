use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=assets/macos");
    if env::var("CARGO_CFG_TARGET_OS").unwrap() != "macos" {
        return;
    }

    // UserNotifications requires a signed app bundle with its own identity.
    let app = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("copy-sync.app");
    let contents = app.join("Contents");
    fs::create_dir_all(contents.join("MacOS")).unwrap();
    fs::create_dir_all(contents.join("Resources")).unwrap();
    fs::copy("assets/macos/Info.plist", contents.join("Info.plist")).unwrap();
    fs::copy(
        "assets/macos/copy-sync.icns",
        contents.join("Resources/copy-sync.icns"),
    )
    .unwrap();
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").unwrap().as_str() {
        "aarch64" => "arm64",
        "x86_64" => "x86_64",
        other => panic!("unsupported macOS architecture: {other}"),
    };
    let status = Command::new("xcrun")
        .args(["clang", "-arch", arch])
        .args(["-mmacosx-version-min=11.0", "-fobjc-arc"])
        .args(["-framework", "AppKit", "-framework", "UserNotifications"])
        .args(["-framework", "CoreServices"])
        .args(["assets/macos/notify.m", "-o"])
        .arg(contents.join("MacOS/copy-sync"))
        .status()
        .expect("run clang to build the macOS notification helper");
    assert!(status.success(), "could not build the notification helper");

    let status = Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-"])
        .arg(app)
        .status()
        .expect("run codesign");
    assert!(status.success(), "could not sign the notification helper");
}
