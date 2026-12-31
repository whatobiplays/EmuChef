use tempfile::TempDir;

use super::reviewed::VerifiedConfigurationTerminal;
use super::safety_state::{
    OperationObligation, RemoteArtifactCleanup, RomOperationDescriptor, RomPhase, SafetyState,
    SafetyStateError, SettledOutcome, SettlementEvidence,
};

fn new_obligation(id: &str) -> OperationObligation {
    OperationObligation::new(id, "a".repeat(64), "b".repeat(64))
        .expect("valid operation obligation")
}

fn quiescence_evidence() -> SettlementEvidence {
    SettlementEvidence::RemoteQuiescent {
        outcome: SettledOutcome::Applied,
        source: "helper_terminal_ack".to_owned(),
        evidence_digest: "c".repeat(64),
        host_cleanup_complete: true,
    }
}

fn rom_source_root() -> String {
    std::env::temp_dir()
        .join("EmuChef-Roms")
        .to_string_lossy()
        .into_owned()
}

fn rom_obligation(id: &str) -> OperationObligation {
    let descriptor = RomOperationDescriptor::new(
        "update",
        "profile-main",
        rom_source_root(),
        "a".repeat(64),
        "/sdcard/EmuChef",
        "b".repeat(64),
        "c".repeat(64),
        11,
    )
    .expect("valid reviewed ROM operation");
    OperationObligation::new_rom(id, descriptor).expect("valid ROM obligation")
}

#[test]
fn reconciliation_identity_survives_destination_precondition_changes() {
    let descriptor = |device_digest: &str, stable_digest: &str| {
        RomOperationDescriptor::new(
            "update",
            "profile-main",
            rom_source_root(),
            "a".repeat(64),
            "/sdcard/EmuChef",
            device_digest.to_owned(),
            stable_digest.to_owned(),
            11,
        )
        .expect("valid ROM operation identity")
    };
    let reviewed = descriptor(&"b".repeat(64), &"c".repeat(64));
    let after_copy = descriptor(&"d".repeat(64), &"c".repeat(64));
    let another_device = descriptor(&"d".repeat(64), &"e".repeat(64));

    assert!(reviewed.matches_reconciliation_identity(&after_copy));
    assert!(!reviewed.matches_reconciliation_identity(&another_device));
}

#[test]
fn rom_inspection_reports_unresolved_phases_without_settling_the_obligation() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    let obligation = rom_obligation("rom-inspection-a");
    store
        .admit(obligation.clone())
        .expect("admit reviewed ROM operation");
    store
        .append_rom_phase(&obligation, RomPhase::BootstrapStarted, "c".repeat(64))
        .expect("append bootstrap phase");

    let inspection = store
        .inspect_rom_operation("rom-inspection-a")
        .expect("inspect unresolved ROM operation");

    assert_eq!(inspection["status"], "unresolved");
    assert_eq!(inspection["phases"].as_array().unwrap().len(), 1);
    assert!(inspection["receipt"].is_null());
    assert!(matches!(
        store.ensure_admission_clear(),
        Err(SafetyStateError::UnresolvedOperation(id)) if id == "rom-inspection-a"
    ));
}

#[test]
fn versioned_rom_obligation_loads_as_a_domain_obligation_for_reconciliation() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    let expected = rom_obligation("rom-reconcile-load");
    store
        .admit(expected.clone())
        .expect("publish versioned ROM obligation");

    assert_eq!(
        store
            .rom_obligation("rom-reconcile-load")
            .expect("load validated ROM domain obligation"),
        expected
    );
}

#[test]
fn settled_remote_journal_lookup_requires_a_validated_reconciliation_receipt() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    let reconciled = rom_obligation("rom-settled-reconciliation-owner");
    store
        .admit(reconciled.clone())
        .expect("publish reconciled ROM obligation");
    assert_eq!(
        store
            .settled_remote_journal_rom_obligation("rom-settled-reconciliation-owner")
            .expect("query unresolved operation"),
        None
    );
    for phase in [RomPhase::BootstrapStarted, RomPhase::RemoteQuiescent] {
        store
            .append_rom_phase(&reconciled, phase, "d".repeat(64))
            .expect("record reconciliation phase");
    }
    store
        .settle_rom_verified(
            super::reviewed::VerifiedRomTerminal::remote_journal_reconciliation(
                reconciled.clone(),
                SettledOutcome::NoChange,
                "d".repeat(64),
                RemoteArtifactCleanup::NotCreated,
                super::safety_state::RemoteWriterLockDisposition::NotCreated,
            ),
        )
        .expect("settle from remote journal reconciliation");
    assert_eq!(
        store
            .settled_remote_journal_rom_obligation("rom-settled-reconciliation-owner")
            .expect("query settled reconciliation"),
        Some(reconciled)
    );

    let helper_terminal = rom_obligation("rom-settled-helper-terminal");
    store
        .admit(helper_terminal.clone())
        .expect("publish helper-terminal ROM obligation");
    for phase in [
        RomPhase::BootstrapStarted,
        RomPhase::HelperReady,
        RomPhase::TransactionStarted,
        RomPhase::PayloadApplied,
        RomPhase::DestinationVerified,
        RomPhase::RemoteQuiescent,
    ] {
        store
            .append_rom_phase(&helper_terminal, phase, "e".repeat(64))
            .expect("record helper-terminal phase");
    }
    store
        .settle_rom_verified(super::reviewed::VerifiedRomTerminal::for_test(
            helper_terminal,
            quiescence_evidence(),
            RemoteArtifactCleanup::Pending,
        ))
        .expect("settle from helper terminal acknowledgement");
    assert_eq!(
        store
            .settled_remote_journal_rom_obligation("rom-settled-helper-terminal")
            .expect("query helper-terminal receipt"),
        None
    );
}

#[test]
fn rom_phases_are_append_only_and_receipts_bind_phase_chain_and_lock_disposition() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    let obligation = rom_obligation("rom-operation-a");
    store
        .admit(obligation.clone())
        .expect("admit reviewed ROM operation");
    for phase in [
        RomPhase::BootstrapStarted,
        RomPhase::HelperReady,
        RomPhase::TransactionStarted,
        RomPhase::PayloadApplied,
        RomPhase::DestinationVerified,
        RomPhase::RemoteQuiescent,
    ] {
        store
            .append_rom_phase(&obligation, phase, "c".repeat(64))
            .expect("append phase");
    }
    let proof = super::reviewed::VerifiedRomTerminal::for_test(
        obligation,
        quiescence_evidence(),
        RemoteArtifactCleanup::Pending,
    );
    store
        .settle_rom_verified(proof)
        .expect("publish ROM receipt");
    let receipt = std::fs::read_to_string(root.path().join("receipts/rom-operation-a.json"))
        .expect("read ROM receipt");
    assert!(receipt.contains("\"version\":6"));
    assert!(receipt.contains("\"remoteArtifactCleanup\":\"pending\""));
    assert!(receipt.contains("\"remoteWriterLockDisposition\":\"released\""));
    store
        .ensure_admission_clear()
        .expect("verified ROM receipt clears state");
    assert!(matches!(
    store.append_rom_phase(&rom_obligation("rom-operation-a"), RomPhase::RemoteArtifactsRemoved, "d".repeat(64)),
    Err(SafetyStateError::AlreadySettled(id)) if id == "rom-operation-a"
    ));
}

#[test]
fn bootstrap_quiescence_with_uncreated_writer_lock_round_trips() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    let obligation = rom_obligation("rom-bootstrap-not-created");
    store
        .admit(obligation.clone())
        .expect("admit reviewed ROM operation");
    store
        .append_rom_phase(&obligation, RomPhase::BootstrapStarted, "c".repeat(64))
        .expect("record bootstrap dispatch");
    store
        .append_rom_phase(&obligation, RomPhase::RemoteQuiescent, "d".repeat(64))
        .expect("record verified remote quiescence");

    let proof = super::reviewed::VerifiedRomTerminal::remote_journal_reconciliation(
        obligation,
        SettledOutcome::NoChange,
        "d".repeat(64),
        RemoteArtifactCleanup::NotCreated,
        super::safety_state::RemoteWriterLockDisposition::NotCreated,
    );
    store
        .settle_rom_verified(proof)
        .expect("settle bootstrap that created no helper artifacts");

    let receipt =
        std::fs::read_to_string(root.path().join("receipts/rom-bootstrap-not-created.json"))
            .expect("read settled bootstrap receipt");
    assert!(receipt.contains("\"remoteArtifactCleanup\":\"not_created\""));
    assert!(receipt.contains("\"remoteWriterLockDisposition\":\"not_created\""));
    store
        .ensure_admission_clear()
        .expect("settled bootstrap clears Engine admission");
}

#[test]
fn bootstrap_quiescence_rejects_a_mismatched_evidence_digest() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    let operation_id = "rom-bootstrap-mismatched-digest";
    let obligation = rom_obligation(operation_id);
    store
        .admit(obligation.clone())
        .expect("admit reviewed ROM operation");
    store
        .append_rom_phase(&obligation, RomPhase::BootstrapStarted, "c".repeat(64))
        .expect("record bootstrap dispatch");
    store
        .append_rom_phase(&obligation, RomPhase::RemoteQuiescent, "d".repeat(64))
        .expect("record verified remote quiescence");

    let proof = super::reviewed::VerifiedRomTerminal::remote_journal_reconciliation(
        obligation,
        SettledOutcome::NoChange,
        "e".repeat(64),
        RemoteArtifactCleanup::NotCreated,
        super::safety_state::RemoteWriterLockDisposition::NotCreated,
    );

    let receipt_path = root
        .path()
        .join("receipts")
        .join(format!("{operation_id}.json"));
    let settlement = store.settle_rom_verified(proof);
    assert!(
        matches!(
            &settlement,
            Err(SafetyStateError::InvalidEvidence(reason))
                if reason.contains("writer-lock disposition")
        ),
        "unexpected settlement result: {settlement:?}"
    );
    assert!(
        !receipt_path.exists(),
        "mismatched evidence is not persisted"
    );
    assert!(matches!(
        store.ensure_admission_clear(),
        Err(SafetyStateError::UnresolvedOperation(id)) if id == operation_id
    ));
}

#[test]
fn bootstrap_quiescence_retry_binds_receipt_to_refreshed_evidence() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    let obligation = rom_obligation("rom-bootstrap-quiescence-retry");
    store
        .admit(obligation.clone())
        .expect("admit reviewed ROM operation");
    store
        .append_rom_phase(&obligation, RomPhase::BootstrapStarted, "c".repeat(64))
        .expect("record bootstrap dispatch");
    store
        .append_rom_phase(&obligation, RomPhase::RemoteQuiescent, "d".repeat(64))
        .expect("record first quiescence observation");
    assert!(store
        .is_bootstrap_quiescence_chain("rom-bootstrap-quiescence-retry")
        .expect("inspect bootstrap-only phase history"));
    store
        .append_rom_phase(&obligation, RomPhase::RemoteQuiescent, "e".repeat(64))
        .expect("record refreshed quiescence observation after retry");

    let proof = super::reviewed::VerifiedRomTerminal::remote_journal_reconciliation(
        obligation,
        SettledOutcome::NoChange,
        "e".repeat(64),
        RemoteArtifactCleanup::NotCreated,
        super::safety_state::RemoteWriterLockDisposition::NotCreated,
    );
    store
        .settle_rom_verified(proof)
        .expect("settle using the latest durable quiescence evidence");

    store
        .ensure_admission_clear()
        .expect("settled retry clears Engine admission");
}

#[test]
fn alternating_bootstrap_quiescence_observations_reuse_prior_evidence() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    let obligation = rom_obligation("rom-bootstrap-quiescence-alternating");
    store
        .admit(obligation.clone())
        .expect("admit reviewed ROM operation");
    store
        .append_rom_phase(&obligation, RomPhase::BootstrapStarted, "c".repeat(64))
        .expect("record bootstrap dispatch");
    store
        .append_rom_phase(&obligation, RomPhase::RemoteQuiescent, "d".repeat(64))
        .expect("record first quiescence observation");
    store
        .append_rom_phase(&obligation, RomPhase::RemoteQuiescent, "e".repeat(64))
        .expect("record changed quiescence observation");
    for attempt in 0..33 {
        let digest = if attempt % 2 == 0 { "d" } else { "e" };
        store
            .append_rom_phase(&obligation, RomPhase::RemoteQuiescent, digest.repeat(64))
            .expect("reuse a previously recorded quiescence observation");
    }

    let inspection = store
        .inspect_rom_operation("rom-bootstrap-quiescence-alternating")
        .expect("inspect retry phase history");
    let phases = inspection["phases"].as_array().expect("ROM phase chain");
    assert_eq!(phases.len(), 3, "repeated evidence added a duplicate phase");
    assert_eq!(phases[1]["evidenceDigest"], "d".repeat(64));
    assert_eq!(phases[2]["evidenceDigest"], "e".repeat(64));

    store
        .settle_rom_verified(
            super::reviewed::VerifiedRomTerminal::remote_journal_reconciliation(
                obligation,
                SettledOutcome::NoChange,
                "d".repeat(64),
                RemoteArtifactCleanup::NotCreated,
                super::safety_state::RemoteWriterLockDisposition::NotCreated,
            ),
        )
        .expect("settle using the matching previously durable observation");
    store
        .ensure_admission_clear()
        .expect("settled retry clears Engine admission");
}

#[test]
fn identical_bootstrap_quiescence_observation_does_not_consume_phase_limit() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    let obligation = rom_obligation("rom-bootstrap-quiescence-idempotent");
    store
        .admit(obligation.clone())
        .expect("admit reviewed ROM operation");
    store
        .append_rom_phase(&obligation, RomPhase::BootstrapStarted, "c".repeat(64))
        .expect("record bootstrap dispatch");
    for _ in 0..32 {
        store
            .append_rom_phase(&obligation, RomPhase::RemoteQuiescent, "d".repeat(64))
            .expect("reuse identical quiescence evidence");
    }

    let inspection = store
        .inspect_rom_operation("rom-bootstrap-quiescence-idempotent")
        .expect("inspect retry phase history");
    let phases = inspection["phases"].as_array().expect("ROM phase chain");
    assert_eq!(phases.len(), 2, "identical evidence added duplicate phases");
}

#[test]
fn quiescence_evidence_refresh_is_rejected_after_helper_execution() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    let obligation = rom_obligation("rom-quiescence-refresh-after-helper");
    store
        .admit(obligation.clone())
        .expect("admit reviewed ROM operation");
    store
        .append_rom_phase(&obligation, RomPhase::BootstrapStarted, "c".repeat(64))
        .expect("record bootstrap dispatch");
    store
        .append_rom_phase(&obligation, RomPhase::HelperReady, "d".repeat(64))
        .expect("record verified helper readiness");
    store
        .append_rom_phase(&obligation, RomPhase::RemoteQuiescent, "e".repeat(64))
        .expect("record remote quiescence");

    assert!(!store
        .is_bootstrap_quiescence_chain("rom-quiescence-refresh-after-helper")
        .expect("inspect helper-backed phase history"));
    assert!(matches!(
        store.append_rom_phase(
            &obligation,
            RomPhase::RemoteQuiescent,
            "f".repeat(64)
        ),
        Err(SafetyStateError::InvalidEvidence(reason))
            if reason.contains("bootstrap-only")
    ));
    let receipt_path = root
        .path()
        .join("receipts")
        .join("rom-quiescence-refresh-after-helper.json");
    let settlement = store.settle_rom_verified(
        super::reviewed::VerifiedRomTerminal::remote_journal_reconciliation(
            obligation,
            SettledOutcome::NoChange,
            "e".repeat(64),
            RemoteArtifactCleanup::NotCreated,
            super::safety_state::RemoteWriterLockDisposition::NotCreated,
        ),
    );
    assert!(
        matches!(
            &settlement,
            Err(SafetyStateError::InvalidEvidence(reason))
                if reason.contains("writer-lock disposition")
        ),
        "helper-backed history settled as bootstrap-only: {settlement:?}"
    );
    assert!(
        !receipt_path.exists(),
        "rejected terminal evidence was persisted"
    );
    assert!(matches!(
        store.ensure_admission_clear(),
        Err(SafetyStateError::UnresolvedOperation(id))
            if id == "rom-quiescence-refresh-after-helper"
    ));
}

#[test]
fn stored_bootstrap_receipt_rejects_a_changed_quiescence_digest() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    let operation_id = "rom-bootstrap-tampered-digest";
    let obligation = rom_obligation(operation_id);
    store
        .admit(obligation.clone())
        .expect("admit reviewed ROM operation");
    store
        .append_rom_phase(&obligation, RomPhase::BootstrapStarted, "c".repeat(64))
        .expect("record bootstrap dispatch");
    store
        .append_rom_phase(&obligation, RomPhase::RemoteQuiescent, "d".repeat(64))
        .expect("record verified remote quiescence");
    store
        .append_rom_phase(&obligation, RomPhase::RemoteQuiescent, "e".repeat(64))
        .expect("record refreshed remote quiescence");
    let proof = super::reviewed::VerifiedRomTerminal::remote_journal_reconciliation(
        obligation,
        SettledOutcome::NoChange,
        "e".repeat(64),
        RemoteArtifactCleanup::NotCreated,
        super::safety_state::RemoteWriterLockDisposition::NotCreated,
    );
    store
        .settle_rom_verified(proof)
        .expect("persist matching bootstrap evidence");

    let receipt_path = root
        .path()
        .join("receipts")
        .join(format!("{operation_id}.json"));
    let original = std::fs::read_to_string(&receipt_path).expect("read settled receipt");
    let old_digest = format!("\"evidence_digest\":\"{}\"", "e".repeat(64));
    let new_digest = format!("\"evidence_digest\":\"{}\"", "f".repeat(64));
    let changed = original.replace(&old_digest, &new_digest);
    assert_ne!(
        original, changed,
        "test must alter the receipt evidence digest"
    );
    std::fs::write(&receipt_path, changed).expect("alter stored receipt evidence");

    assert!(matches!(
        store.ensure_admission_clear(),
        Err(SafetyStateError::InvalidState(reason))
            if reason.contains("writer-lock disposition")
    ));
}

#[test]
fn uncreated_writer_lock_cannot_settle_after_mutation_dispatch() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    let obligation = rom_obligation("rom-uncreated-lock-after-dispatch");
    store
        .admit(obligation.clone())
        .expect("admit reviewed ROM operation");
    for phase in [
        RomPhase::BootstrapStarted,
        RomPhase::HelperReady,
        RomPhase::TransactionStarted,
        RomPhase::PayloadApplied,
        RomPhase::DestinationVerified,
        RomPhase::RemoteQuiescent,
    ] {
        store
            .append_rom_phase(&obligation, phase, "c".repeat(64))
            .expect("append phase");
    }

    let proof = super::reviewed::VerifiedRomTerminal::remote_journal_reconciliation(
        obligation,
        SettledOutcome::Applied,
        "e".repeat(64),
        RemoteArtifactCleanup::NotCreated,
        super::safety_state::RemoteWriterLockDisposition::NotCreated,
    );
    assert!(matches!(
        store.settle_rom_verified(proof),
        Err(SafetyStateError::InvalidEvidence(_))
    ));
    assert!(!root
        .path()
        .join("receipts/rom-uncreated-lock-after-dispatch.json")
        .exists());
}

#[test]
fn corrupt_rom_phase_chain_blocks_admission_even_with_a_receipt() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    let obligation = rom_obligation("rom-operation-a");
    store
        .admit(obligation.clone())
        .expect("admit reviewed ROM operation");
    for phase in [
        RomPhase::BootstrapStarted,
        RomPhase::HelperReady,
        RomPhase::TransactionStarted,
        RomPhase::RemoteQuiescent,
    ] {
        store
            .append_rom_phase(&obligation, phase, "c".repeat(64))
            .expect("append phase");
    }
    let proof = super::reviewed::VerifiedRomTerminal::for_test(
        obligation,
        SettlementEvidence::RemoteQuiescent {
            outcome: SettledOutcome::Failed,
            source: "helper_terminal_ack".into(),
            evidence_digest: "e".repeat(64),
            host_cleanup_complete: true,
        },
        RemoteArtifactCleanup::Pending,
    );
    store
        .settle_rom_verified(proof)
        .expect("publish ROM receipt");
    std::fs::write(
        root.path().join("phases/rom-operation-a/000001.json"),
        b"truncated phase record",
    )
    .expect("corrupt phase record");
    assert!(matches!(
        store.ensure_admission_clear(),
        Err(SafetyStateError::InvalidState(_))
    ));
}

#[test]
fn structurally_valid_old_receipts_cannot_clear_an_obligation() {
    for evidence in [
        SettlementEvidence::NotDispatched {
            reason: "claimed no dispatch".into(),
        },
        quiescence_evidence(),
    ] {
        let root = TempDir::new().unwrap();
        let store = SafetyState::initialize(root.path()).unwrap();
        store.admit(new_obligation("operation-a")).unwrap();
        // Recreate a structurally valid receipt from the old writer, which
        // accepted arbitrary claims through its public settlement method.
        store.settle("operation-a", evidence).unwrap();
        let path = root.path().join("receipts/operation-a.json");
        let previous =
            std::fs::read_to_string(&path)
                .unwrap()
                .replacen("\"version\":2", "\"version\":1", 1);
        std::fs::write(path, previous).unwrap();
        assert!(matches!(
            store.admit(new_obligation("operation-b")),
            Err(SafetyStateError::InvalidState(reason)) if reason.contains("receipt version")
        ));
        assert!(!root.path().join("obligations/operation-b.json").exists());
    }
}

#[test]
fn an_unsettled_obligation_blocks_new_admission() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");

    store
        .admit(new_obligation("operation-a"))
        .expect("publish pre-dispatch obligation");

    assert!(matches!(
        store.ensure_admission_clear(),
        Err(SafetyStateError::UnresolvedOperation(id)) if id == "operation-a"
    ));
}

#[test]
fn an_oversized_obligation_blocks_admission() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    let record = root.path().join("obligations/operation-a.json");
    std::fs::write(&record, vec![b' '; 65 * 1024]).expect("write oversized obligation");

    assert!(matches!(
        store.admit(new_obligation("operation-b")),
        Err(SafetyStateError::InvalidState(message)) if message.contains("exceeds the size limit")
    ));
    assert!(!root.path().join("obligations/operation-b.json").exists());
}

#[test]
fn initialization_reopens_existing_state_without_clearing_unresolved_work() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    store
        .admit(new_obligation("operation-a"))
        .expect("publish pre-dispatch obligation");
    drop(store);

    let reopened = SafetyState::initialize(root.path()).expect("reopen existing safety state");
    assert!(matches!(
        reopened.ensure_admission_clear(),
        Err(SafetyStateError::UnresolvedOperation(id)) if id == "operation-a"
    ));
}

#[test]
fn initialization_resumes_when_safety_record_directories_already_exist() {
    let root = TempDir::new().expect("temporary safety-state root");
    std::fs::create_dir(root.path().join("obligations")).expect("precreate obligations");
    std::fs::create_dir(root.path().join("receipts")).expect("precreate receipts");

    let store = SafetyState::initialize(root.path()).expect("resume partial initialization");

    assert!(root.path().join("state-format.json").is_file());
    store
        .ensure_admission_clear()
        .expect("resumed state starts clear");
}

#[test]
fn initialization_preserves_a_non_directory_safety_record_path() {
    let root = TempDir::new().expect("temporary safety-state root");
    let obligations = root.path().join("obligations");
    std::fs::write(&obligations, b"keep existing data").expect("create conflicting path");

    assert!(matches!(
        SafetyState::initialize(root.path()),
        Err(SafetyStateError::InvalidState(_))
    ));
    assert_eq!(
        std::fs::read(obligations).expect("read preserved conflicting path"),
        b"keep existing data"
    );
}

#[test]
fn an_ambiguous_initial_persistence_failure_prevents_dispatch_admission() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    store.fail_next_obligation_directory_sync();

    assert!(matches!(
        store.admit(new_obligation("operation-a")),
        Err(SafetyStateError::Io(_))
    ));
    assert!(root.path().join("obligations/operation-a.json").is_file());
    assert!(matches!(
        store.ensure_admission_clear(),
        Err(SafetyStateError::UnresolvedOperation(id)) if id == "operation-a"
    ));
}

#[test]
fn a_reviewed_admission_rechecks_state_after_another_operation_becomes_unresolved() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");

    store
        .ensure_admission_clear()
        .expect("first review sees a clear state");
    store
        .admit(new_obligation("operation-b"))
        .expect("another operation publishes its obligation");

    assert!(matches!(
        store.admit(new_obligation("operation-a")),
        Err(SafetyStateError::UnresolvedOperation(id)) if id == "operation-b"
    ));
    assert!(!root.path().join("obligations/operation-a.json").exists());
}

#[test]
fn a_settlement_receipt_is_immutable_for_its_obligation() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    store
        .admit(new_obligation("operation-a"))
        .expect("publish pre-dispatch obligation");

    store
        .settle("operation-a", quiescence_evidence())
        .expect("publish settlement receipt");
    assert!(matches!(
        store.settle("operation-a", quiescence_evidence()),
        Err(SafetyStateError::AlreadySettled(id)) if id == "operation-a"
    ));
    store
        .ensure_admission_clear()
        .expect("valid immutable receipt clears admission");
}

#[test]
fn verified_configuration_readback_writes_an_immutable_v7_receipt() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    let obligation = new_obligation("configuration-operation-a");
    store
        .admit(obligation.clone())
        .expect("publish reviewed configuration obligation");
    let proof = VerifiedConfigurationTerminal::new(
        obligation.clone(),
        crate::executor::ConfigurationWriteReadback {
            operation: "replace".to_owned(),
            sha256: "d".repeat(64),
            byte_length: 48,
        },
    );

    store
        .settle_configuration_verified(proof)
        .expect("publish verified configuration receipt");
    let receipt =
        std::fs::read_to_string(root.path().join("receipts/configuration-operation-a.json"))
            .expect("read configuration receipt");
    assert!(receipt.contains("\"version\":7"));
    assert!(receipt.contains("configurationReadback"));
    assert!(receipt.contains("\"operation\":\"replace\""));
    assert!(matches!(
        store.settle_configuration_verified(VerifiedConfigurationTerminal::new(
            obligation,
            crate::executor::ConfigurationWriteReadback {
                operation: "replace".to_owned(),
                sha256: "d".repeat(64),
                byte_length: 48,
            },
        )),
        Err(SafetyStateError::AlreadySettled(id)) if id == "configuration-operation-a"
    ));
    store
        .ensure_admission_clear()
        .expect("verified configuration receipt clears admission");
}

#[test]
fn configuration_receipt_rejects_invalid_readback_evidence() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    let obligation = new_obligation("configuration-operation-invalid");
    store
        .admit(obligation.clone())
        .expect("publish reviewed configuration obligation");

    assert!(matches!(
        store.settle_configuration_verified(VerifiedConfigurationTerminal::new(
            obligation.clone(),
            crate::executor::ConfigurationWriteReadback {
                operation: "replace".to_owned(),
                sha256: "not-a-digest".to_owned(),
                byte_length: 48,
            },
        )),
        Err(SafetyStateError::InvalidEvidence(_))
    ));
    assert!(matches!(
        store.settle_configuration_verified(VerifiedConfigurationTerminal::new(
            obligation.clone(),
            crate::executor::ConfigurationWriteReadback {
                operation: "delete".to_owned(),
                sha256: "d".repeat(64),
                byte_length: 48,
            },
        )),
        Err(SafetyStateError::InvalidEvidence(_))
    ));
    let mismatched = OperationObligation::new(
        "configuration-operation-invalid",
        "e".repeat(64),
        "f".repeat(64),
    )
    .expect("valid alternate obligation identity");
    assert!(matches!(
        store.settle_configuration_verified(VerifiedConfigurationTerminal::new(
            mismatched,
            crate::executor::ConfigurationWriteReadback {
                operation: "replace".to_owned(),
                sha256: "d".repeat(64),
                byte_length: 48,
            },
        )),
        Err(SafetyStateError::InvalidEvidence(_))
    ));
    assert!(matches!(
        store.ensure_admission_clear(),
        Err(SafetyStateError::UnresolvedOperation(id)) if id == "configuration-operation-invalid"
    ));
}

#[test]
fn generic_v2_receipts_cannot_settle_configuration_readback() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    store
        .admit(new_obligation("configuration-operation-v2"))
        .expect("publish reviewed configuration obligation");
    store
        .settle(
            "configuration-operation-v2",
            SettlementEvidence::ConfigurationReadback {
                operation: "replace".to_owned(),
                sha256: "d".repeat(64),
                byte_length: 48,
            },
        )
        .expect("write generic receipt for validation control");

    assert!(matches!(
        store.ensure_admission_clear(),
        Err(SafetyStateError::InvalidState(reason)) if reason.contains("version 7")
    ));
}

#[test]
fn a_corrupt_settlement_receipt_cannot_clear_an_unresolved_obligation() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    store
        .admit(new_obligation("operation-a"))
        .expect("publish pre-dispatch obligation");
    store
        .settle("operation-a", quiescence_evidence())
        .expect("publish settlement receipt");
    std::fs::write(
        root.path().join("receipts/operation-a.json"),
        b"not a canonical receipt",
    )
    .expect("corrupt persisted receipt");

    assert!(matches!(
        store.ensure_admission_clear(),
        Err(SafetyStateError::InvalidState(_))
    ));
}

#[cfg(unix)]
#[test]
fn a_symlinked_settlement_receipt_cannot_clear_an_unresolved_obligation() {
    use std::os::unix::fs::symlink;

    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    store
        .admit(new_obligation("operation-a"))
        .expect("publish pre-dispatch obligation");
    store
        .settle("operation-a", quiescence_evidence())
        .expect("publish settlement receipt");
    let receipt = root.path().join("receipts/operation-a.json");
    let preserved_copy = root.path().join("receipt-evidence-copy.json");
    std::fs::copy(&receipt, &preserved_copy).expect("preserve receipt evidence");
    std::fs::remove_file(&receipt).expect("remove receipt directory entry");
    symlink(&preserved_copy, &receipt).expect("replace receipt with a symlink");

    assert!(matches!(
        store.ensure_admission_clear(),
        Err(SafetyStateError::InvalidState(_))
    ));
    assert!(
        preserved_copy.is_file(),
        "original receipt evidence remains"
    );
}

#[test]
fn admission_rejects_reuse_of_an_operation_identifier_after_settlement() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    store
        .admit(new_obligation("operation-a"))
        .expect("publish pre-dispatch obligation");
    store
        .settle("operation-a", quiescence_evidence())
        .expect("publish settlement receipt");

    assert!(matches!(
        store.admit(new_obligation("operation-a")),
        Err(SafetyStateError::InvalidState(message)) if message.contains("already has an obligation")
    ));
    store
        .ensure_admission_clear()
        .expect("rejected reuse leaves valid settlement evidence intact");
}

#[test]
fn a_receipt_for_changed_obligation_evidence_fails_closed() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    store
        .admit(new_obligation("operation-a"))
        .expect("publish pre-dispatch obligation");
    store
        .settle("operation-a", quiescence_evidence())
        .expect("publish settlement receipt");

    let obligation_path = root.path().join("obligations/operation-a.json");
    let original = std::fs::read_to_string(&obligation_path).expect("read obligation");
    let changed = original.replace(&"b".repeat(64), &"d".repeat(64));
    assert_ne!(original, changed, "test must change bound target identity");
    std::fs::write(obligation_path, changed).expect("alter persisted obligation");

    assert!(matches!(
        store.ensure_admission_clear(),
        Err(SafetyStateError::InvalidState(_))
    ));
}

#[test]
fn a_visible_receipt_is_resynchronized_by_a_fresh_store_after_ambiguous_sync_failure() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    store
        .admit(new_obligation("operation-a"))
        .expect("publish pre-dispatch obligation");
    store.fail_next_receipt_directory_sync();

    assert!(matches!(
        store.settle("operation-a", quiescence_evidence()),
        Err(SafetyStateError::Io(_))
    ));

    drop(store);
    let fresh_process = SafetyState::open_existing(root.path()).expect("reopen safety state");
    fresh_process
        .ensure_admission_clear()
        .expect("fresh store validates and synchronizes the visible receipt");
}

#[test]
fn a_local_process_exit_cannot_be_used_as_remote_quiescence_evidence() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    store
        .admit(new_obligation("operation-a"))
        .expect("publish pre-dispatch obligation");

    assert!(matches!(
        store.settle(
            "operation-a",
            SettlementEvidence::RemoteQuiescent {
                outcome: SettledOutcome::Applied,
                source: "local_process_exit".to_owned(),
                evidence_digest: "d".repeat(64),
                host_cleanup_complete: true,
            },
        ),
        Err(SafetyStateError::InvalidEvidence(_))
    ));
}

#[test]
fn remote_quiescence_requires_cleanup_and_a_valid_evidence_digest() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    store
        .admit(new_obligation("operation-a"))
        .expect("publish pre-dispatch obligation");

    assert!(matches!(
        store.settle(
            "operation-a",
            SettlementEvidence::RemoteQuiescent {
                outcome: SettledOutcome::Applied,
                source: "helper_terminal_ack".to_owned(),
                evidence_digest: "e".repeat(64),
                host_cleanup_complete: false,
            },
        ),
        Err(SafetyStateError::InvalidEvidence(message)) if message.contains("cleanup")
    ));

    assert!(matches!(
        store.settle(
            "operation-a",
            SettlementEvidence::RemoteQuiescent {
                outcome: SettledOutcome::Applied,
                source: "helper_terminal_ack".to_owned(),
                evidence_digest: "invalid".to_owned(),
                host_cleanup_complete: true,
            },
        ),
        Err(SafetyStateError::InvalidEvidence(message)) if message.contains("digest")
    ));
}

#[test]
fn safety_state_errors_format_their_context_and_preserve_io_sources() {
    let errors = [
        SafetyStateError::AlreadySettled("operation-a".to_owned()),
        SafetyStateError::InvalidEvidence("evidence is incomplete".to_owned()),
        SafetyStateError::InvalidState("state is malformed".to_owned()),
        SafetyStateError::from(std::io::Error::other("disk is unavailable")),
        SafetyStateError::UnresolvedOperation("operation-a".to_owned()),
    ];
    for error in &errors {
        assert!(!error.to_string().is_empty());
    }

    assert!(std::error::Error::source(&errors[3]).is_some());
    assert!(std::error::Error::source(&errors[2]).is_none());
}

#[test]
fn an_existing_store_with_an_unknown_format_version_fails_closed() {
    let root = TempDir::new().expect("temporary safety-state root");
    drop(SafetyState::initialize(root.path()).expect("initialize safety state"));
    let format_path = root.path().join("state-format.json");
    let format = std::fs::read_to_string(&format_path).expect("read state format");
    let unsupported = format.replace("\"version\":1", "\"version\":2");
    assert_ne!(format, unsupported);
    std::fs::write(&format_path, unsupported).expect("write unsupported state format");

    assert!(matches!(
        SafetyState::open_existing(root.path()),
        Err(SafetyStateError::InvalidState(_))
    ));
}

#[test]
fn initializing_a_missing_state_tree_creates_and_syncs_each_directory() {
    let root = TempDir::new().expect("temporary safety-state parent");
    let state_root = root.path().join("account/state/Engine");

    let store = SafetyState::initialize(&state_root).expect("initialize missing state tree");

    assert!(state_root.join("state-format.json").is_file());
    store
        .ensure_admission_clear()
        .expect("newly initialized state admits no unresolved work");
}

#[test]
fn settlement_rejects_an_operation_identifier_that_escapes_its_directory() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");

    assert!(matches!(
        store.settle(
            "../outside",
            SettlementEvidence::NotDispatched {
                reason: "operation was not dispatched".to_owned(),
            },
        ),
        Err(SafetyStateError::InvalidState(_))
    ));
}

#[test]
fn a_stored_obligation_cannot_change_its_operation_identifier() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    store
        .admit(new_obligation("operation-a"))
        .expect("publish pre-dispatch obligation");
    drop(store);

    let path = std::fs::read_dir(root.path().join("obligations"))
        .expect("read obligations")
        .next()
        .expect("one obligation")
        .expect("read obligation entry")
        .path();
    let bytes = std::fs::read(&path).expect("read obligation");
    let record = String::from_utf8(bytes).expect("obligation is utf-8");
    let tampered = record.replace(
        "\"operationId\":\"operation-a\"",
        "\"operationId\":\"operation-b\"",
    );
    assert_ne!(record, tampered);
    std::fs::write(path, tampered).expect("change stored operation identifier");

    let fresh_store = SafetyState::open_existing(root.path()).expect("open bound safety state");
    assert!(matches!(
        fresh_store.ensure_admission_clear(),
        Err(SafetyStateError::InvalidState(_))
    ));
}

#[test]
fn a_stored_receipt_cannot_change_its_operation_identifier() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    store
        .admit(new_obligation("operation-a"))
        .expect("publish pre-dispatch obligation");
    store
        .settle("operation-a", quiescence_evidence())
        .expect("publish terminal receipt");
    drop(store);

    let path = std::fs::read_dir(root.path().join("receipts"))
        .expect("read receipts")
        .next()
        .expect("one receipt")
        .expect("read receipt entry")
        .path();
    let bytes = std::fs::read(&path).expect("read receipt");
    let record = String::from_utf8(bytes).expect("receipt is utf-8");
    let tampered = record.replace(
        "\"operationId\":\"operation-a\"",
        "\"operationId\":\"operation-b\"",
    );
    assert_ne!(record, tampered);
    std::fs::write(path, tampered).expect("change stored operation identifier");

    let fresh_store = SafetyState::open_existing(root.path()).expect("open bound safety state");
    assert!(matches!(
        fresh_store.ensure_admission_clear(),
        Err(SafetyStateError::InvalidState(_))
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn an_obligation_filename_must_be_utf8() {
    use std::os::unix::ffi::OsStrExt;

    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    let invalid_name = std::ffi::OsStr::from_bytes(b"\xff");
    std::fs::write(
        root.path().join("obligations").join(invalid_name),
        b"unrecognized record",
    )
    .expect("create non-UTF-8 obligation filename");

    assert!(matches!(
        store.ensure_admission_clear(),
        Err(SafetyStateError::InvalidState(message)) if message.contains("UTF-8")
    ));
}

#[cfg(unix)]
#[test]
fn a_symlinked_state_format_is_not_read_as_engine_state() {
    use std::os::unix::fs::symlink;

    let root = TempDir::new().expect("temporary safety-state root");
    drop(SafetyState::initialize(root.path()).expect("initialize safety state"));
    let format_path = root.path().join("state-format.json");
    let external_format = root.path().join("external-format.json");
    let original = std::fs::read(&format_path).expect("read state format");
    std::fs::write(&external_format, &original).expect("write external state format");
    std::fs::remove_file(&format_path).expect("remove original state format");
    symlink(&external_format, &format_path).expect("replace format with symlink");

    assert!(matches!(
        SafetyState::open_existing(root.path()),
        Err(SafetyStateError::InvalidState(_))
    ));
    assert_eq!(
        std::fs::read(external_format).expect("external state format is preserved"),
        original
    );
}

#[test]
fn a_bound_store_missing_its_obligation_directory_fails_closed() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    drop(store);
    std::fs::remove_dir(root.path().join("obligations")).expect("remove obligations directory");

    assert!(matches!(
        SafetyState::open_existing(root.path()),
        Err(SafetyStateError::InvalidState(_))
    ));
}

#[test]
fn malformed_obligations_fail_closed() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    std::fs::write(
        root.path().join("obligations/operation-a.json"),
        br#"{"version":1,"operationId":"operation-a","reviewedInputDigest":"bad","targetIdentityDigest":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}"#,
    )
    .expect("write malformed obligation");

    assert!(matches!(
        store.ensure_admission_clear(),
        Err(SafetyStateError::InvalidState(_))
    ));
}

#[test]
fn an_orphan_receipt_is_not_ignored() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    std::fs::write(root.path().join("receipts/orphan.json"), br#"{}"#)
        .expect("write orphan receipt");

    assert!(matches!(
        store.ensure_admission_clear(),
        Err(SafetyStateError::InvalidState(_))
    ));
}

#[test]
fn a_confirmed_pre_dispatch_abort_can_settle_without_remote_evidence() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    store
        .admit(new_obligation("operation-a"))
        .expect("publish pre-dispatch obligation");

    store
        .settle(
            "operation-a",
            SettlementEvidence::NotDispatched {
                reason: "validation failed before dispatch".to_owned(),
            },
        )
        .expect("record known pre-dispatch result");
    store
        .ensure_admission_clear()
        .expect("pre-dispatch receipt clears admission");
}

#[test]
fn authenticated_pre_ready_exit_settles_bootstrap_phase_and_reopens_admission() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    let obligation = rom_obligation("rom-authenticated-pre-ready-exit");
    store
        .admit(obligation.clone())
        .expect("publish reviewed ROM obligation");
    store
        .append_rom_phase(&obligation, RomPhase::BootstrapStarted, "c".repeat(64))
        .expect("durably retain bootstrap phase before remote startup");

    store
        .settle_rom_verified(super::reviewed::VerifiedRomTerminal::not_dispatched(
            obligation,
            "authenticated service exit before READY",
        ))
        .expect("settle a proven pre-READY exit without discarding phase evidence");
    drop(store);

    let reopened = SafetyState::open_existing(root.path()).expect("reopen durable state");
    assert_eq!(
        reopened
            .last_rom_phase("rom-authenticated-pre-ready-exit")
            .expect("read the retained phase"),
        Some(RomPhase::BootstrapStarted)
    );
    let receipt_path = root
        .path()
        .join("receipts/rom-authenticated-pre-ready-exit.json");
    let receipt = std::fs::read_to_string(&receipt_path).expect("read durable settlement");
    assert!(receipt.contains("\"phaseChainDigest\":\""));

    reopened
        .ensure_admission_clear()
        .expect("validated receipt clears the prior obligation");
    reopened
        .admit(rom_obligation("rom-admission-after-pre-ready-exit"))
        .expect("subsequent reviewed operation can be admitted");
}

#[test]
fn not_dispatched_receipt_cannot_follow_helper_or_commit_phases() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    let obligation = rom_obligation("rom-late-not-dispatched");
    store
        .admit(obligation.clone())
        .expect("publish reviewed ROM obligation");
    for phase in [
        RomPhase::BootstrapStarted,
        RomPhase::HelperReady,
        RomPhase::TransactionStarted,
    ] {
        store
            .append_rom_phase(&obligation, phase, "d".repeat(64))
            .expect("record the dispatched phase chain");
    }

    let result = store.settle_rom_verified(super::reviewed::VerifiedRomTerminal::not_dispatched(
        obligation,
        "claimed pre-READY exit after dispatch",
    ));

    assert!(matches!(result, Err(SafetyStateError::InvalidEvidence(_))));
    assert!(!root
        .path()
        .join("receipts/rom-late-not-dispatched.json")
        .exists());
    assert!(store.ensure_admission_clear().is_err());
}

#[test]
fn an_empty_pre_dispatch_reason_cannot_settle_an_obligation() {
    let root = TempDir::new().expect("temporary safety-state root");
    let store = SafetyState::initialize(root.path()).expect("initialize safety state");
    store
        .admit(new_obligation("operation-a"))
        .expect("publish pre-dispatch obligation");

    assert!(matches!(
        store.settle(
            "operation-a",
            SettlementEvidence::NotDispatched {
                reason: "  ".to_owned(),
            },
        ),
        Err(SafetyStateError::InvalidEvidence(_))
    ));
}

#[test]
fn operation_identifiers_cannot_escape_the_obligation_directory() {
    let invalid = OperationObligation::new("../outside", "a".repeat(64), "b".repeat(64));
    assert!(matches!(invalid, Err(SafetyStateError::InvalidState(_))));
}
