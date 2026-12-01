use super::{
    reviewed::{ControlledRun, ExecutionResult},
    test_support::{
        controlled_effect, fixture_directory, make_child_command, wait_for_exit, CHILD_MODE,
        RESULT_PATH,
    },
    Engine,
};
use std::{fs, path::PathBuf};

#[test]
fn a_fresh_engine_process_revalidates_a_receipt_after_ambiguous_sync_failure() {
    let temp = tempfile::tempdir().expect("create temporary Engine account");
    let home = temp.path().join("home");
    let local_app_data = temp.path().join("local-app-data");
    let state_home = temp.path().join("state-home");
    for path in [&home, &local_app_data, &state_home] {
        fs::create_dir(path).expect("create temporary Engine account directory");
    }

    for mode in ["write-ambiguous-receipt", "revalidate-receipt"] {
        let mut child = make_child_command(&home, &local_app_data, &state_home)
            .env(CHILD_MODE, mode)
            .spawn()
            .expect("spawn fresh Engine process");
        wait_for_exit(&mut child);
    }
}

pub(super) fn run_ambiguous_receipt_child() {
    let root = fixture_directory();
    let mut engine = Engine::open().expect("open Engine before receipt sync failure");
    let effect = controlled_effect(&root, "receipt-operation", ControlledRun::Complete);
    let review = engine
        .review_effect(effect)
        .expect("review controlled operation");
    let mut consent = engine
        .consent_to(review)
        .expect("consent to reviewed operation");
    let locked = engine.lock_state().expect("lock safety state");
    locked.safety.fail_next_receipt_directory_sync();
    let error = engine
        .admit_under_exclusion(locked, &mut consent)
        .expect_err("receipt directory synchronization should fail after write");
    assert!(error
        .to_string()
        .contains("injected directory synchronization failure"));
}

#[test]
fn reviewed_admission_rechecks_state_identity_and_consent_before_dispatch() {
    let temp = tempfile::tempdir().unwrap();
    let (home, app_data, state) = (
        temp.path().join("home"),
        temp.path().join("app"),
        temp.path().join("state"),
    );
    for path in [&home, &app_data, &state] {
        fs::create_dir(path).unwrap();
    }
    let mut child = make_child_command(&home, &app_data, &state)
        .env(CHILD_MODE, "review-race")
        .spawn()
        .unwrap();
    wait_for_exit(&mut child);
}

pub(super) fn run_review_race_child() {
    let dir = fixture_directory();
    let mut engine = Engine::open().unwrap();
    let stale = engine
        .review_effect(controlled_effect(&dir, "stale", ControlledRun::Complete))
        .unwrap();
    let mut stale = engine.consent_to(stale).unwrap();
    let changed = engine
        .review_effect(controlled_effect(&dir, "changed", ControlledRun::Complete))
        .unwrap();
    let mut changed = engine.consent_to(changed).unwrap();
    assert!(engine
        .admit_reviewed(&mut stale)
        .unwrap_err()
        .to_string()
        .contains("stale"));
    fs::write(dir.join("changed.target"), b"different target").unwrap();
    assert!(engine
        .admit_reviewed(&mut changed)
        .unwrap_err()
        .to_string()
        .contains("changed"));
    assert!(!dir.join("changed.output").exists());

    let reused = engine
        .review_effect(controlled_effect(&dir, "reused", ControlledRun::Complete))
        .unwrap();
    let mut reused = engine.consent_to(reused).unwrap();
    assert_eq!(
        engine.admit_reviewed(&mut reused).unwrap().outcome(),
        ExecutionResult::Settled
    );
    assert!(engine.admit_reviewed(&mut reused).is_err());

    let blocked_output = dir.join("blocked-evidence");
    fs::create_dir(&blocked_output).unwrap();
    let export = engine
        .review_effect(controlled_effect(
            &dir,
            "export-failure",
            ControlledRun::Complete,
        ))
        .unwrap();
    let mut export = engine.consent_to(export).unwrap();
    let result = engine.admit_reviewed(&mut export).unwrap();
    assert_eq!(result.outcome(), ExecutionResult::Settled);
    assert!(engine
        .export_qualification_evidence(&result, &blocked_output)
        .is_err());
    engine
        .ensure_admission_clear()
        .expect("export failure must preserve the durable receipt");
    assert!(dir.join("export-failure.output").is_file());

    let a = engine
        .review_effect(controlled_effect(
            &dir,
            "operation-a",
            ControlledRun::Complete,
        ))
        .unwrap();
    assert_eq!(
        serde_json::to_value(a.operation()).unwrap()["operationId"],
        "operation-a"
    );
    let mut a = engine.consent_to(a).unwrap();
    assert!(
        Engine::new().admit_reviewed(&mut a).is_err(),
        "another invocation must reject consent"
    );
    let home = PathBuf::from(std::env::var_os("EMUCHEF_ENGINE_TEST_ACCOUNT_HOME").unwrap());
    let local = dir.join("changed-local");
    let state = dir.join("changed-state");
    fs::create_dir(&state).unwrap();
    let mut child = make_child_command(&home, &local, &state)
        .env("HOME", dir.join("changed-home"))
        .env("USERPROFILE", dir.join("changed-profile"))
        .env("APPDATA", dir.join("changed-roaming"))
        .env("XDG_DATA_HOME", dir.join("changed-xdg-data"))
        .env(CHILD_MODE, "race-contender")
        .spawn()
        .unwrap();
    wait_for_exit(&mut child);
    assert!(dir.join("operation-b.output").exists());
    assert!(engine
        .admit_reviewed(&mut a)
        .unwrap_err()
        .to_string()
        .contains("operation-b"));
    assert!(!dir.join("operation-a.output").exists());
}

#[test]
fn separate_processes_share_mutation_exclusion_and_legacy_markers_after_environment_changes() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let local = temp.path().join("local");
    let state = temp.path().join("state");
    for path in [&home, &local, &state] {
        fs::create_dir(path).unwrap();
    }
    let mut child = make_child_command(&home, &local, &state)
        .env(CHILD_MODE, "check-account-bound-state")
        .spawn()
        .unwrap();
    wait_for_exit(&mut child);
}

pub(super) fn run_account_bound_state_child() {
    let dir = fixture_directory();
    let home = dir.join("home");
    let engine = Engine::new();
    let locked = engine.lock_state().unwrap();
    let replay = |mode: &str| {
        let mut child = make_child_command(&home, &dir.join("other-local"), &dir.join("other-xdg"))
            .env("HOME", dir.join("other-home"))
            .env("USERPROFILE", dir.join("other-profile"))
            .env("APPDATA", dir.join("other-roaming"))
            .env("XDG_DATA_HOME", dir.join("other-xdg-data"))
            .env(CHILD_MODE, mode)
            .spawn()
            .unwrap();
        wait_for_exit(&mut child);
    };
    replay("expect-canonical-lock");
    locked._root.release_fixture_lock();

    #[cfg(target_os = "macos")]
    let legacy = home.join("Library/Application Support");
    #[cfg(windows)]
    let legacy = home.join("roaming-app-data");
    #[cfg(target_os = "linux")]
    let legacy = home.join(".local/share");
    let marker = legacy.join("com.emuchef.desktop/active-device-operation.marker");
    fs::create_dir_all(marker.parent().unwrap()).unwrap();
    fs::write(&marker, b"unresolved legacy operation").unwrap();
    replay("expect-legacy-marker");
    assert_eq!(fs::read(marker).unwrap(), b"unresolved legacy operation");
}

#[test]
fn mandatory_persistence_failure_prevents_dispatch_and_restart_does_not_restore_consent() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let local = temp.path().join("local");
    let state = temp.path().join("state");
    for path in [&home, &local, &state] {
        fs::create_dir(path).unwrap();
    }
    let mut child = make_child_command(&home, &local, &state)
        .env(CHILD_MODE, "mandatory-sync-failure")
        .spawn()
        .unwrap();
    wait_for_exit(&mut child);
    assert!(!temp.path().join("failed-write.output").exists());
    let mut child = make_child_command(&home, &local, &state)
        .env(CHILD_MODE, "restart")
        .env(RESULT_PATH, temp.path().join("restart-result"))
        .spawn()
        .unwrap();
    wait_for_exit(&mut child);
    assert_eq!(
        fs::read_to_string(temp.path().join("restart-result")).unwrap(),
        "blocked"
    );
}

pub(super) fn run_mandatory_sync_failure() {
    let directory = fixture_directory();
    let mut engine = Engine::open().unwrap();
    let review = engine
        .review_effect(controlled_effect(
            &directory,
            "failed-write",
            ControlledRun::Complete,
        ))
        .unwrap();
    let mut consent = engine.consent_to(review).unwrap();
    let locked = engine.lock_state().unwrap();
    locked.safety.fail_next_obligation_directory_sync();
    assert!(engine
        .admit_under_exclusion(locked, &mut consent)
        .unwrap_err()
        .to_string()
        .contains("injected directory synchronization failure"));
    assert!(!directory.join("failed-write.output").exists());
    assert!(Engine::new().admit_reviewed(&mut consent).is_err());
}

pub(super) fn run_race_contender() {
    let mut engine = Engine::open().unwrap();
    let review = engine
        .review_effect(controlled_effect(
            &fixture_directory(),
            "operation-b",
            ControlledRun::Unresolved,
        ))
        .unwrap();
    let mut consent = engine.consent_to(review).unwrap();
    assert_eq!(
        engine.admit_reviewed(&mut consent).unwrap().outcome(),
        ExecutionResult::Unresolved
    );
}
