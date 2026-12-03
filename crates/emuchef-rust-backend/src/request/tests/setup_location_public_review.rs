use super::{
    handle_sidecar_value, json, sanitize_copy_destination_review, setup_location_plan_and_targets,
    DocumentSessionManager,
};
use crate::execution_session::{SetupLocationReviewSource, SidecarRuntimeConfig};
use crate::planner::{ExecutionParamValue, ExecutionPlan};
use crate::storage_targets::StorageTargetBinding;
use serde_json::Value;
use std::path::Path;

fn public_dry_run(
    plan: &ExecutionPlan,
    bindings: &[StorageTargetBinding],
    runtime: &Path,
) -> Value {
    let mut sessions = DocumentSessionManager::with_runtime_config(SidecarRuntimeConfig {
        runtime_root: runtime.to_owned(),
        cache_root: runtime.join("cache"),
        adb_path: "unused-dry-run-adb".to_string(),
    });
    handle_sidecar_value(
        json!({
            "id": "review-libraries", "type": "prepareExecutionReview",
            "payload": { "plan": plan, "mode": "dry_run", "storageTargets": bindings }
        }),
        &mut sessions,
    )
}

fn prepared_plan(response: &Value) -> ExecutionPlan {
    assert_eq!(response["ok"], true, "{}", response["error"]);
    crate::cli::parse_execution_plan_json(&response["result"]["plan"]).unwrap()
}

fn assert_projection_error(response: &Value) {
    assert_eq!(response["ok"], false);
    assert_eq!(response["error"]["code"], "invalid_execution_plan");
    assert_eq!(response["error"]["details"]["field"], "review");
    assert!(response.get("result").is_none());
}

#[test]
fn dry_run_returns_logical_copy_actions_and_retains_native_anchors() {
    let temporary = tempfile::tempdir().unwrap();
    let (plan, bindings) = setup_location_plan_and_targets(&temporary);
    let runtime = temporary.path().join("review runtime");
    let sandbox = runtime.join("copy-review-preparation/simulated-device");
    let rom_anchor = sandbox.join("storage/emulated/0/roms");
    let save_anchor = sandbox.join("storage/ABCD-1234/saves/library");
    std::fs::create_dir_all(&rom_anchor).unwrap();
    std::fs::create_dir_all(&save_anchor).unwrap();
    let response = public_dry_run(&plan, &bindings, &runtime);
    let result = &response["result"];
    let checked = prepared_plan(&response);
    assert_eq!(
        result["planDigest"],
        crate::plan_digest::execution_plan_digest(&checked).unwrap()
    );
    let public = &result["review"];
    let public_json = serde_json::to_string(public).unwrap();
    for (index, (anchor, missing, addition, label)) in [
        (
            rom_anchor,
            vec!["library"],
            "game.rom",
            "ROM Library (Internal storage) /roms/library; create missing directories: library",
        ),
        (
            save_anchor,
            vec![],
            "profile.dat",
            "Save Library (SD card) /saves/library",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let snapshot = &checked.copy_commit_snapshots[index];
        let precondition = snapshot.setup_destination_precondition.as_ref().unwrap();
        let binding = &bindings[index];
        assert_eq!(
            Path::new(&precondition.existing_anchor_path),
            anchor.canonicalize().unwrap()
        );
        assert_eq!(precondition.missing_components, missing);
        let action = &public["features"][index]["sections"][0]["actions"][0];
        assert_eq!(action["copyChanges"]["selectedBoundary"], label);
        assert_eq!(action["copyChanges"]["additions"], json!([addition]));
        assert!(action.get("deviceLocation").is_none());
        for private in [
            snapshot.fake_device_root.to_str().unwrap(),
            &precondition.existing_anchor_path,
            &precondition.existing_anchor_binding,
            &precondition.canonical_scope,
            &binding.mount_root,
            &binding.id,
            &binding.volume_handle,
            &binding.volume_identity,
            &binding.volume_continuity,
            &binding.observation_token,
            "ABCD-1234",
        ] {
            let quoted = serde_json::to_string(private).unwrap();
            assert!(
                !public_json.contains(&quoted[1..quoted.len() - 1]),
                "public review exposed {private:?}"
            );
        }
    }
}

#[test]
fn dry_run_rejects_native_sandbox_details_in_public_text() {
    let temporary = tempfile::tempdir().unwrap();
    let (mut plan, bindings) = setup_location_plan_and_targets(&temporary);
    let runtime = temporary.path().join(if cfg!(windows) {
        "review runtime"
    } else {
        "review \"runtime\""
    });
    let sandbox = runtime.join("copy-review-preparation/simulated-device");
    std::fs::create_dir_all(&sandbox).unwrap();
    let root = sandbox.canonicalize().unwrap();
    let private = root.to_str().unwrap();
    plan.steps[0].note = format!("Copy from {private}");
    assert_projection_error(&public_dry_run(&plan, &bindings, &runtime));
    plan.steps[0].note.clear();
    plan.recipes[1].description = Some(format!("Copy from {private}"));
    assert_projection_error(&public_dry_run(&plan, &bindings, &runtime));
}

#[test]
fn dry_run_rejects_other_locations_private_evidence_in_public_text() {
    let temporary = tempfile::tempdir().unwrap();
    let (plan, bindings) = setup_location_plan_and_targets(&temporary);
    let runtime = temporary.path().join("runtime");

    for (binding, other_feature) in [(&bindings[1], 0), (&bindings[0], 1)] {
        for private in [
            &binding.volume_handle,
            &binding.volume_identity,
            &binding.volume_continuity,
            &binding.observation_token,
            &binding.mount_root,
        ] {
            let note = format!("Copy from {private}");
            let mut crossing = plan.clone();
            crossing.recipes[other_feature].description = Some(note.clone());
            let response = public_dry_run(&crossing, &bindings, &runtime);
            assert_ne!(
                response["result"]["review"]["features"][other_feature]["description"],
                note
            );
            assert_projection_error(&response);

            crossing.recipes[other_feature].description = None;
            crossing.steps[other_feature].note = note;
            assert_projection_error(&public_dry_run(&crossing, &bindings, &runtime));
        }
    }
}

#[test]
fn dry_run_rejects_bare_removable_volume_ids_in_step_notes() {
    let temporary = tempfile::tempdir().unwrap();
    let (mut plan, bindings) = setup_location_plan_and_targets(&temporary);
    let runtime = temporary.path().join("runtime");
    for (step, note) in [
        (1, "Use card ABCD-1234 for saves."),
        (0, "Use card abcd-1234 for saves."),
        (1, "Copy from /mnt/media_rw/aBcD-1234/saves."),
    ] {
        plan.steps[step].note = note.into();
        let response = public_dry_run(&plan, &bindings, &runtime);
        assert_ne!(
            response["result"]["review"]["features"][step]["sections"][0]["actions"][0]
                ["description"],
            note
        );
        assert_projection_error(&response);
        plan.steps[step].note.clear();
    }
}

#[test]
fn public_field_names_are_independent_of_storage_identifiers() {
    let temporary = tempfile::tempdir().unwrap();
    let (mut plan, mut bindings) = setup_location_plan_and_targets(&temporary);
    plan.source.device_plan_ref = "setup".into();
    plan.device_plan.as_mut().unwrap().id = "setup".into();
    for binding in &mut bindings {
        binding.device_plan = "setup".into();
    }
    bindings[1].mount_root = "/storage/WORK".into();
    let runtime = temporary.path().join("runtime");
    let response = public_dry_run(&plan, &bindings, &runtime);
    assert_eq!(response["ok"], true, "{}", response["error"]);
    let review = &response["result"]["review"];
    assert!(review["setup"].is_object() && review["work"].is_object());
    plan.steps[0].note = "Copy from WORK".into();
    assert_projection_error(&public_dry_run(&plan, &bindings, &runtime));
}

#[test]
fn dry_run_matches_short_removable_ids_as_complete_tokens() {
    let temporary = tempfile::tempdir().unwrap();
    let (mut plan, mut bindings) = setup_location_plan_and_targets(&temporary);
    let runtime = temporary.path().join("runtime");
    bindings[1].mount_root = "/storage/A".into();
    let note = "Save data and review actions for A2, 2A and Card-A.";
    plan.steps[0].note = note.into();
    let response = public_dry_run(&plan, &bindings, &runtime);
    assert_eq!(response["ok"], true, "{}", response["error"]);
    assert_eq!(
        response["result"]["review"]["features"][0]["sections"][0]["actions"][0]["description"],
        note
    );
    for private in ["Use card a for saves.", "Save under /library/A/Games."] {
        plan.steps[0].note = private.into();
        assert_projection_error(&public_dry_run(&plan, &bindings, &runtime));
    }
}

#[test]
fn dry_run_keeps_public_storage_text_and_unused_volume_ids() {
    let temporary = tempfile::tempdir().unwrap();
    let (mut plan, mut bindings) = setup_location_plan_and_targets(&temporary);
    let runtime = temporary.path().join("runtime");
    let mut unused = bindings[1].clone();
    unused.id = "location-unused".into();
    unused.mount_root = "/storage/EEEE-9876".into();
    bindings.push(unused);
    let note = "User 0 can find EEEE-9876 under /storage. The root is /.";
    plan.steps[0].note = note.into();
    plan.recipes[1].description = Some("0".into());
    let response = public_dry_run(&plan, &bindings, &runtime);
    let checked = prepared_plan(&response);
    assert_eq!(checked.copy_commit_snapshots.len(), 2);
    let features = &response["result"]["review"]["features"];
    assert_eq!(
        features[0]["sections"][0]["actions"][0]["description"],
        note
    );
    assert_eq!(features[1]["description"], "0");
}

#[test]
fn dry_run_rejects_tampered_native_anchors_and_snapshot_roots() {
    let temporary = tempfile::tempdir().unwrap();
    let (plan, bindings) = setup_location_plan_and_targets(&temporary);
    let runtime = temporary.path().join("runtime");
    let sandbox = runtime.join("copy-review-preparation/simulated-device");
    let save_anchor = sandbox.join("storage/ABCD-1234/saves/library");
    std::fs::create_dir_all(&save_anchor).unwrap();
    let response = public_dry_run(&plan, &bindings, &runtime);
    let plan = prepared_plan(&response);
    let observed = SetupLocationReviewSource::FakeDevice(sandbox.canonicalize().unwrap());
    let raw = serde_json::to_value(crate::review_projection::project_review(&plan, &[])).unwrap();
    assert!(sanitize_copy_destination_review(&plan, raw.clone(), Some(&observed)).is_ok());
    assert!(sanitize_copy_destination_review(
        &plan,
        raw.clone(),
        Some(&SetupLocationReviewSource::Android)
    )
    .is_err());
    for (index, binding) in bindings.iter().enumerate() {
        for (field, value) in [
            (
                "/setupDestinationPrecondition/existingAnchorPath",
                json!(binding.mount_root),
            ),
            (
                "/setupDestinationPrecondition/existingAnchorPath",
                json!(temporary.path().join("outside")),
            ),
            (
                "/setupDestinationPrecondition/existingAnchorBinding",
                json!("other-identity"),
            ),
            (
                "/setupDestinationPrecondition/canonicalScope",
                json!("/storage/another-volume/library"),
            ),
            (
                "/setupDestinationPrecondition/missingComponents",
                json!(["elsewhere"]),
            ),
            (
                "/fakeDeviceRoot",
                json!(temporary.path().join("other-device")),
            ),
        ] {
            let mut encoded = response["result"]["plan"].clone();
            *encoded["copy_commit_snapshots"][index]
                .pointer_mut(field)
                .unwrap() = value;
            let changed = crate::cli::parse_execution_plan_json(&encoded).unwrap();
            assert!(
                sanitize_copy_destination_review(&changed, raw.clone(), Some(&observed)).is_err(),
                "{index} {field}"
            );
        }
    }
    let previously_missing = sandbox.join("storage/emulated/0/roms");
    std::fs::create_dir(&previously_missing).unwrap();
    assert!(sanitize_copy_destination_review(&plan, raw.clone(), Some(&observed)).is_err());
    std::fs::remove_dir(previously_missing).unwrap();
    std::fs::remove_dir(save_anchor).unwrap();
    assert!(sanitize_copy_destination_review(&plan, raw, Some(&observed)).is_err());
}

#[test]
fn dry_run_requires_fresh_setup_snapshots_when_preparation_is_skipped() {
    let temporary = tempfile::tempdir().unwrap();
    let (plan, bindings) = setup_location_plan_and_targets(&temporary);
    let runtime = temporary.path().join("runtime");
    let mut old_plan = prepared_plan(&public_dry_run(&plan, &bindings, &runtime));
    for step in &mut old_plan.steps {
        for (key, value) in [
            (
                "source",
                json!({"type":"file_path","value":temporary.path().join("rom-source/game.rom"),"location":"host"}),
            ),
            ("dest", json!("/sdcard/Shared/Game.rom")),
            ("dest_kind", json!("file")),
        ] {
            step.params
                .insert(key.into(), ExecutionParamValue::Literal { value });
        }
    }
    assert!(!crate::executor::plan_requires_copy_commit_preparation(
        &old_plan
    ));
    assert_projection_error(&public_dry_run(&old_plan, &[], &runtime));
    old_plan.copy_commit_snapshots.clear();
    let ordinary = public_dry_run(&old_plan, &[], &runtime);
    assert_eq!(ordinary["ok"], true, "{}", ordinary["error"]);
    assert!(prepared_plan(&ordinary).copy_commit_snapshots.is_empty());
}
