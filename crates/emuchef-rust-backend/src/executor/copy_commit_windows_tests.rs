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
    let command = format!(
        "mklink /J \"{}\" \"{}\"",
        junction.display(),
        target.display()
    );
    let result = Command::new("cmd.exe")
        .args(["/D", "/C", &command])
        .output()
        .expect("create test junction with cmd.exe");
    assert!(
        result.status.success(),
        "mklink /J failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}
