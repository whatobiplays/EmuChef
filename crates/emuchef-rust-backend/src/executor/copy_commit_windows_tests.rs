use std::{fs, path::Path, process::Command};

use super::{scan_tree, SourceTreeReader};
use crate::user_configuration::{
    build_compatibility_baseline, compatibility_baseline_state, CompatibilityBaselineState,
};
use crate::user_configuration_document::UserConfigurationDocument;

#[test]
fn selected_template_v3_writer_and_comparison_capture_bounded_file() {
    let temp = tempfile::tempdir().expect("create test root");
    let authored_root = write_template_authored_root(temp.path());
    let destination = temp.path().join("selected-template.yaml");
    let document = UserConfigurationDocument::create(
        &destination,
        "test.default",
        "Test Default",
        "test.plan",
        vec!["feature.test".to_string()],
        Default::default(),
        Some(authored_root.to_str().unwrap()),
    )
    .expect("V3 writer should capture the selected template");

    let written = crate::user_configuration::load_user_configuration(&destination)
        .expect("writer output should be a valid V3 document");
    assert!(written.compatibility.is_some());
    let unchanged =
        build_compatibility_baseline(document.configuration(), &destination, &authored_root)
            .expect("the selected template should be captured for comparison");
    assert_eq!(
        compatibility_baseline_state(document.configuration(), &unchanged),
        CompatibilityBaselineState::Unchanged
    );

    fs::write(
        authored_root.join("apps/test.app/default.cfg"),
        "video_threaded=false\n",
    )
    .expect("selected template should be changed");
    let changed =
        build_compatibility_baseline(document.configuration(), &destination, &authored_root)
            .expect("the changed selected template should remain readable");
    assert_eq!(
        compatibility_baseline_state(document.configuration(), &changed),
        CompatibilityBaselineState::MateriallyChanged
    );
}

#[test]
fn selected_template_capture_rejects_reparse_component_for_writer_and_comparison() {
    let temp = tempfile::tempdir().expect("create test root");
    let authored_root = write_template_authored_root(temp.path());
    let destination = temp.path().join("selected-template.yaml");
    let document = UserConfigurationDocument::create(
        &destination,
        "test.default",
        "Test Default",
        "test.plan",
        vec!["feature.test".to_string()],
        Default::default(),
        Some(authored_root.to_str().unwrap()),
    )
    .expect("initial V3 writer should capture the selected template");

    let external_template = temp.path().join("external-template");
    fs::create_dir(&external_template).expect("create external template directory");
    fs::write(
        external_template.join("default.cfg"),
        "video_threaded={{emuchef:threaded}}\n",
    )
    .expect("write external template fixture");
    let selected_template_directory = authored_root.join("apps/test.app");
    fs::remove_dir_all(&selected_template_directory)
        .expect("remove selected template directory before junction creation");
    create_junction(&selected_template_directory, &external_template);

    let capture_error =
        crate::app_definition_persistence::capture_opened_app_definition_file_bounded_under_root(
            &authored_root,
            Path::new("apps/test.app/default.cfg"),
            1024,
        )
        .expect_err("bounded capture must reject a selected reparse-point component");
    assert_eq!(capture_error.code, "app_definition_path_invalid");

    let comparison_error =
        build_compatibility_baseline(document.configuration(), &destination, &authored_root)
            .expect_err("comparison must reject a selected reparse-point component");
    assert_eq!(
        comparison_error.code,
        "user_configuration_structural_invalid"
    );

    let rejected_destination = temp.path().join("rejected-template.yaml");
    assert!(
        UserConfigurationDocument::create(
            &rejected_destination,
            "test.rejected",
            "Rejected",
            "test.plan",
            vec!["feature.test".to_string()],
            Default::default(),
            Some(authored_root.to_str().unwrap()),
        )
        .is_err(),
        "V3 writer must reject a selected reparse-point component"
    );
    assert!(!rejected_destination.exists());
}

fn write_template_authored_root(root: &Path) -> std::path::PathBuf {
    for directory in [
        "recipes",
        "device_plans",
        "device_profiles",
        "apps/test.app",
    ] {
        fs::create_dir_all(root.join(directory)).expect("create authored directory");
    }
    fs::write(
        root.join("recipes/feature.test.yaml"),
        "schema_version: 1\nkind: recipe\nid: feature.test\nname: Feature test\nrecipe_dependencies: []\nprovides: {features: []}\ninputs:\n  threaded:\n    type: boolean\n    required: false\nartifacts: {}\nsteps: []\nconfig:\n  app_ref: test.app\n  configuration: main\n  target: config\n  base:\n    template: default\n  variables:\n    threaded: threaded\n",
    )
    .expect("write selected-template Recipe");
    fs::write(
        root.join("device_profiles/test.profile.yaml"),
        "schema_version: 1\nkind: device_profile\nid: test.profile\nname: Test profile\nmatch: {}\ncapability_defaults:\n  adb_available: true\n  apk_install: true\n  shared_storage_write: true\n  app_launch: true\n  shell_command: true\n  package_remove_for_user: false\n  root_shell: false\n  app_data_write: false\ndevice_tags: []\n",
    )
    .expect("write selected-template Device Profile");
    fs::write(
        root.join("device_plans/test.plan.yaml"),
        "schema_version: 1\nkind: device_plan\nid: test.plan\nname: Test plan\ndevice_profile_ref: test.profile\nrecipes:\n  - recipe_ref: feature.test\n    selected_by_default: true\ndefaults: {}\noverrides: {}\n",
    )
    .expect("write selected-template Device Plan");
    fs::write(
        root.join("apps/test.app.yaml"),
        "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\ncategory: emulator\npackage_id: com.example.test\ntargets:\n  config:\n    kind: file\n    location: external_app_data\n    path: files/test.cfg\nconfigurations:\n  main:\n    format: key_value/v1\n    target: config\n    templates:\n      default:\n        path: test.app/default.cfg\n        variables: {threaded: boolean}\n    managed_properties: {}\n",
    )
    .expect("write selected-template App Definition");
    fs::write(
        root.join("apps/test.app/default.cfg"),
        "video_threaded={{emuchef:threaded}}\n",
    )
    .expect("write selected template");
    root.to_path_buf()
}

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
