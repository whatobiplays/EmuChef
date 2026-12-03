use std::{fs, io::Read};

use super::ReviewedSourceTree;

#[test]
fn reviewed_source_retains_manifest_and_opens_files_through_the_directory_handle() {
    let temp = tempfile::tempdir().expect("create test root");
    let source_root = temp.path().join("roms");
    fs::create_dir(&source_root).expect("create ROM source");
    fs::write(source_root.join("one.rom"), b"reviewed ROM bytes").expect("write ROM source");

    let reviewed = ReviewedSourceTree::open(&source_root).expect("review ROM source");
    assert_eq!(reviewed.entries().len(), 1);
    reviewed.revalidate().expect("unchanged source stays valid");

    let mut file = reviewed.open_file("one.rom").expect("open reviewed ROM");
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).expect("read reviewed ROM");
    assert_eq!(bytes, b"reviewed ROM bytes");
}

#[test]
fn reviewed_source_rejects_content_drift_and_root_replacement() {
    let temp = tempfile::tempdir().expect("create test root");
    let source_root = temp.path().join("roms");
    fs::create_dir(&source_root).expect("create ROM source");
    let rom = source_root.join("one.rom");
    fs::write(&rom, b"reviewed ROM bytes").expect("write ROM source");

    let reviewed = ReviewedSourceTree::open(&source_root).expect("review ROM source");
    fs::write(&rom, b"changed ROM bytes").expect("change ROM source");
    assert!(reviewed.revalidate().is_err());

    let reviewed = ReviewedSourceTree::open(&source_root).expect("review changed source");
    let moved = temp.path().join("moved");
    fs::rename(&source_root, &moved).expect("move reviewed source directory");
    fs::create_dir(&source_root).expect("replace reviewed source path");
    fs::write(source_root.join("one.rom"), b"changed ROM bytes").expect("write replacement source");
    assert!(reviewed.revalidate().is_err());
}

#[cfg(unix)]
#[test]
fn reviewed_source_rejects_symbolic_links() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().expect("create test root");
    let source_root = temp.path().join("roms");
    let outside = temp.path().join("outside.rom");
    fs::create_dir(&source_root).expect("create ROM source");
    fs::write(&outside, b"outside ROM bytes").expect("write outside ROM");
    symlink(&outside, source_root.join("linked.rom")).expect("link outside ROM");

    assert!(ReviewedSourceTree::open(&source_root).is_err());
}
