use tempfile::TempDir;

use super::{check_paths_for_test, LegacyStateError};

#[test]
fn a_present_legacy_marker_blocks_admission_without_modifying_it() {
    let root = TempDir::new().expect("temporary legacy state");
    let marker = root.path().join("active-device-operation.marker");
    std::fs::write(&marker, b"unresolved legacy evidence").expect("write marker");

    let error = check_paths_for_test(std::slice::from_ref(&marker))
        .expect_err("a present marker blocks admission");
    assert!(matches!(
        &error,
        LegacyStateError::Unresolved(path) if path == &marker
    ));
    assert!(error.to_string().contains(&marker.display().to_string()));
    assert!(std::error::Error::source(&error).is_none());
    assert_eq!(
        std::fs::read(&marker).expect("legacy marker remains preserved"),
        b"unresolved legacy evidence"
    );
}

#[test]
fn a_marker_lookup_error_preserves_its_path_and_source() {
    let root = TempDir::new().expect("temporary legacy state");
    let parent = root.path().join("not-a-directory");
    std::fs::write(&parent, b"file").expect("create non-directory parent");
    let marker = parent.join("active-device-operation.marker");

    let error = check_paths_for_test(std::slice::from_ref(&marker))
        .expect_err("a failed marker lookup blocks admission");
    assert!(matches!(
        &error,
        LegacyStateError::Io { path, .. } if path == &marker
    ));
    assert!(error.to_string().contains(&marker.display().to_string()));
    assert!(std::error::Error::source(&error).is_some());
}

#[test]
fn missing_legacy_markers_do_not_block_admission() {
    let root = TempDir::new().expect("temporary legacy state");
    let marker = root.path().join("active-device-operation.marker");

    check_paths_for_test(std::slice::from_ref(&marker)).expect("no legacy marker exists");
}

#[test]
fn non_file_legacy_entries_also_block_admission() {
    let root = TempDir::new().expect("temporary legacy state");
    let marker = root.path().join("active-device-operation.marker");
    std::fs::create_dir(&marker).expect("create unexpected marker directory");

    assert!(matches!(
        check_paths_for_test(std::slice::from_ref(&marker)),
        Err(LegacyStateError::Unresolved(path)) if path == marker
    ));
}
