use tempfile::TempDir;

use super::{
    check_paths_for_test, known_legacy_marker_paths, legacy_marker_paths, LegacyStateError,
};

#[test]
fn legacy_marker_inventory_includes_current_and_historical_platform_defaults() {
    let root = TempDir::new().expect("temporary account roots");
    let home = root.path().join("home");
    let local_app_data = root.path().join("local-app-data");
    let roaming_app_data = root.path().join("roaming-app-data");
    let account = super::super::account::AccountDirectories {
        home: home.clone(),
        local_app_data: Some(local_app_data.clone()),
        roaming_app_data: Some(roaming_app_data.clone()),
    };

    let paths = known_legacy_marker_paths(&account);
    let expected = [
        home.join("Library/Application Support/com.emuchef.desktop/active-device-operation.marker"),
        home.join(".local/share/com.emuchef.desktop/active-device-operation.marker"),
        home.join(".emuchef_runtime/active-device-operation.marker"),
        home.join(".emuchef_cache/artifacts/active-device-operation.marker"),
        local_app_data.join("com.emuchef.desktop/active-device-operation.marker"),
        roaming_app_data.join("com.emuchef.desktop/active-device-operation.marker"),
    ];

    for path in expected {
        assert!(
            paths.contains(&path),
            "missing legacy marker candidate: {path:?}"
        );
    }
}

#[test]
fn legacy_marker_inventory_includes_absolute_xdg_data_home() {
    let root = TempDir::new().expect("temporary account roots");
    let account = super::super::account::AccountDirectories {
        home: root.path().join("home"),
        local_app_data: None,
        roaming_app_data: None,
    };
    let xdg_data_home = root.path().join("configured-xdg-data");
    let marker = xdg_data_home.join("com.emuchef.desktop/active-device-operation.marker");

    let paths = legacy_marker_paths(&account, Some(&xdg_data_home), &[]);

    assert!(paths.contains(&marker));
    assert!(paths.contains(
        &account
            .home
            .join(".local/share/com.emuchef.desktop/active-device-operation.marker")
    ));
}

#[test]
fn legacy_marker_inventory_ignores_relative_xdg_data_home() {
    let root = TempDir::new().expect("temporary account roots");
    let account = super::super::account::AccountDirectories {
        home: root.path().join("home"),
        local_app_data: None,
        roaming_app_data: None,
    };

    let paths = legacy_marker_paths(&account, Some(std::path::Path::new("relative-data")), &[]);

    assert!(!paths.iter().any(|path| path.starts_with("relative-data")));
}

#[test]
fn legacy_marker_inventory_includes_configured_runtime_and_custom_roots() {
    let root = TempDir::new().expect("temporary legacy roots");
    let account = super::super::account::AccountDirectories {
        home: root.path().join("home"),
        local_app_data: None,
        roaming_app_data: None,
    };
    let runtime_root = root.path().join("runtime");
    let cache_root = root.path().join("cache");
    let historical_root = root.path().join("historical-custom-root");
    let configured_roots = [
        runtime_root.clone(),
        cache_root.clone(),
        historical_root.clone(),
    ];

    let paths = legacy_marker_paths(&account, None, &configured_roots);

    for configured_root in configured_roots {
        assert!(paths.contains(&configured_root.join("active-device-operation.marker")));
        assert!(paths
            .contains(&configured_root.join("com.emuchef.desktop/active-device-operation.marker")));
    }
}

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
