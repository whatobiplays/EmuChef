use super::run;

#[test]
fn rom_add_request_rejects_unknown_fields_before_connecting_to_adb() {
    let directory = tempfile::tempdir().unwrap();
    let request_path = directory.path().join("request.json");
    std::fs::write(
        &request_path,
        r#"{"schemaVersion":1,"operation":"add","source":"/roms","serial":"EMU-1","profileId":"konkr.pocket_advance","setupLocation":{"id":"roms","name":"ROMs","volumeKind":"internalShared","relativePath":"Games/roms"},"unexpected":true}"#,
    )
    .unwrap();

    let output = run(&[
        "engine".to_owned(),
        "rom".to_owned(),
        "add".to_owned(),
        "--request".to_owned(),
        request_path.display().to_string(),
    ]);

    assert_eq!(output.exit_code, 2);
    assert!(
        output.stderr.contains("unknown field `unexpected`"),
        "{}",
        output.stderr
    );
    assert!(
        !output.stderr.contains("127.0.0.1:5037"),
        "{}",
        output.stderr
    );
}

#[test]
fn rom_add_rejects_a_missing_source_before_connecting_to_adb() {
    let directory = tempfile::tempdir().unwrap();
    let request_path = directory.path().join("request.json");
    let missing_source = directory.path().join("missing-roms");
    std::fs::write(
        &request_path,
        serde_json::json!({
            "schemaVersion": 1,
            "operation": "add",
            "source": missing_source,
            "serial": "EMU-1",
            "profileId": "konkr.pocket_advance",
            "setupLocation": {
                "id": "roms",
                "name": "ROMs",
                "volumeKind": "internalShared",
                "relativePath": "Games/roms"
            }
        })
        .to_string(),
    )
    .unwrap();

    let output = run(&[
        "engine".to_owned(),
        "rom".to_owned(),
        "add".to_owned(),
        "--request".to_owned(),
        request_path.display().to_string(),
    ]);

    assert_eq!(output.exit_code, 2);
    assert!(
        output.stderr.contains("inspect ROM source directory"),
        "{}",
        output.stderr
    );
}

#[test]
fn rom_add_stops_when_explicit_adb_identity_cannot_be_opened() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("roms");
    std::fs::create_dir(&source).unwrap();
    let request_path = directory.path().join("request.json");
    std::fs::write(
        &request_path,
        serde_json::json!({
            "schemaVersion": 1,
            "operation": "add",
            "source": source,
            "serial": "EMU-1",
            "profileId": "konkr.pocket_advance",
            "setupLocation": {
                "id": "roms",
                "name": "ROMs",
                "volumeKind": "internalShared",
                "relativePath": "Games/roms"
            },
            "adbPath": directory.path()
        })
        .to_string(),
    )
    .unwrap();

    let output = run(&[
        "engine".to_owned(),
        "rom".to_owned(),
        "add".to_owned(),
        "--request".to_owned(),
        request_path.display().to_string(),
    ]);

    assert_eq!(output.exit_code, 2);
    assert!(
        output.stderr.contains("cannot use pinned ADB server"),
        "{}",
        output.stderr
    );
    assert!(
        !output.stderr.contains("127.0.0.1:5037"),
        "{}",
        output.stderr
    );
}
