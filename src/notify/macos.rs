use std::{
    fs,
    io::{self, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

use tempfile::NamedTempFile;

macro_rules! resource {
    ($path:literal) => {
        (
            $path,
            include_bytes!(concat!(env!("OUT_DIR"), "/copy-sync.app/Contents/", $path)),
        )
    };
}

const FILES: &[(&str, &[u8])] = &[
    resource!("Info.plist"),
    resource!("Resources/copy-sync.icns"),
    resource!("_CodeSignature/CodeResources"),
    resource!("MacOS/copy-sync"),
];

// Keep the signed helper at a stable path even if the CLI is moved or updated.
fn install(directory: &Path) -> io::Result<(PathBuf, bool)> {
    let contents = directory.join("copy-sync.app/Contents");
    let mut updated = false;
    for &(name, bytes) in FILES {
        let path = contents.join(name);
        let mode = if name.starts_with("MacOS/") {
            0o755
        } else {
            0o644
        };
        if fs::read(&path).is_ok_and(|existing| existing == bytes)
            && path.metadata()?.permissions().mode() & 0o777 == mode
        {
            continue;
        }
        let parent = path.parent().unwrap();
        fs::create_dir_all(parent)?;
        // Replace the inode rather than rewriting a signed executable in place.
        let mut file = NamedTempFile::new_in(parent)?;
        file.write_all(bytes)?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
        file.persist(path).map_err(|error| error.error)?;
        updated = true;
    }
    Ok((contents.join("MacOS/copy-sync"), updated))
}

pub fn show(title: &str, message: &str) -> io::Result<()> {
    let directory = dirs::home_dir()
        .ok_or_else(|| io::Error::other("could not locate the home directory"))?
        .join("Applications");
    let (executable, updated) = install(&directory)?;
    let mut command = Command::new(executable);
    if updated {
        command.env("COPY_SYNC_REGISTER_APP", "1");
    }
    let output = command.args([title, message]).output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "notification helper ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

#[test]
fn installed_bundle_has_a_valid_signature() {
    let directory = tempfile::tempdir().unwrap();
    let (executable, updated) = install(directory.path()).unwrap();
    assert!(updated);
    assert!(!install(directory.path()).unwrap().1);
    assert_ne!(executable.metadata().unwrap().permissions().mode() & 0o100, 0);
    let app = directory.path().join("copy-sync.app");
    fs::write(app.join("Contents/Info.plist"), "outdated").unwrap();
    assert!(install(directory.path()).unwrap().1);
    assert!(Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict"])
        .arg(app)
        .status()
        .unwrap()
        .success());
}
