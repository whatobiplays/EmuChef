use std::{fs, path::Path, process::Command};

use super::{scan_tree, SourceTreeReader};

#[test]
fn source_traversal_rejects_directory_junctions() {
    let temp = tempfile::tempdir().expect("create test root");
    let source = temp.path().join("source");
    let outside = temp.path().join("outside");
    let junction = source.join("redirect");
    fs::create_dir_all(&source).expect("create source directory");
    fs::create_dir(&outside).expect("create outside directory");
    fs::write(outside.join("payload.rom"), b"outside ROM").expect("write outside fixture");
    create_junction(&junction, &outside);

    assert!(scan_tree(&source).is_err());
    let reader = SourceTreeReader::open(&source).expect("open retained source root");
    assert!(reader.open_file("redirect/payload.rom").is_err());
    assert!(SourceTreeReader::open(&junction).is_err());
}

fn create_junction(junction: &Path, target: &Path) {
    let result = Command::new("powershell.exe")
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "New-Item -ItemType Junction -Path $env:EMU_TEST_JUNCTION -Target $env:EMU_TEST_JUNCTION_TARGET -ErrorAction Stop | Out-Null",
        ])
        .env("EMU_TEST_JUNCTION", junction)
        .env("EMU_TEST_JUNCTION_TARGET", target)
        .output()
        .expect("create test junction with PowerShell");
    assert!(
        result.status.success(),
        "PowerShell failed to create test junction: {}",
        String::from_utf8_lossy(&result.stderr),
    );
}
