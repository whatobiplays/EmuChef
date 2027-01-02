//! Retains reviewed work and settles it only from Engine-owned observations.
// No production effect is wired to this boundary until an operator workflow exists.
#![cfg_attr(not(test), allow(dead_code))]

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{io, path::Path, sync::Arc};

use super::{
    safety_state::{
        OperationObligation, RemoteArtifactCleanup, RemoteRecoveryArtifactCleanup,
        RemoteWriterLockDisposition, SafetyState, SettledOutcome, SettlementEvidence,
    },
    Engine, EngineError,
};

#[derive(Default)]
pub(super) struct ReviewSession {
    current: Option<ReviewedOperation>,
}

struct ReviewedOperation {
    key: Arc<()>,
    obligation: OperationObligation,
    effect: Effect,
}

pub(super) struct Review {
    key: Arc<()>,
    operation: OperationObligation,
    document: Value,
    digest: String,
}

impl Review {
    pub(super) fn operation(&self) -> &OperationObligation {
        &self.operation
    }

    pub(super) fn document(&self) -> &Value {
        &self.document
    }

    pub(super) fn digest(&self) -> &str {
        &self.digest
    }

    #[cfg(test)]
    pub(super) fn with_test_digest(digest: impl Into<String>) -> Self {
        Self {
            key: Arc::new(()),
            operation: OperationObligation::new("rom-review-test", "a".repeat(64), "b".repeat(64))
                .expect("create a valid test operation obligation"),
            document: serde_json::Value::Null,
            digest: digest.into(),
        }
    }
}

pub(super) struct Consent {
    key: Arc<()>,
    consumed: bool,
}

/// Proof issued by an Engine transition and bound to the exact admitted operation.
/// The on-disk receipt payload is a record of this proof and confers no authority.
pub(super) struct VerifiedTerminal {
    obligation: OperationObligation,
    observation: TerminalObservation,
}

pub(super) struct VerifiedRomTerminal {
    obligation: OperationObligation,
    evidence: SettlementEvidence,
    remote_artifact_cleanup: RemoteArtifactCleanup,
    remote_recovery_artifact_cleanup: RemoteRecoveryArtifactCleanup,
    remote_recovery_directory: Option<String>,
    remote_writer_lock_disposition: RemoteWriterLockDisposition,
}

pub(super) struct VerifiedConfigurationTerminal {
    obligation: OperationObligation,
    readback: crate::executor::ConfigurationWriteReadback,
}

impl VerifiedConfigurationTerminal {
    pub(super) fn new(
        obligation: OperationObligation,
        readback: crate::executor::ConfigurationWriteReadback,
    ) -> Self {
        Self {
            obligation,
            readback,
        }
    }

    fn readback(&self) -> &crate::executor::ConfigurationWriteReadback {
        &self.readback
    }

    pub(super) fn into_record(self) -> (OperationObligation, SettlementEvidence) {
        let evidence = SettlementEvidence::ConfigurationReadback {
            operation: self.readback.operation,
            sha256: self.readback.sha256,
            byte_length: self.readback.byte_length,
        };
        (self.obligation, evidence)
    }
}

impl VerifiedRomTerminal {
    pub(super) fn transfer_outcome(&self) -> Option<SettledOutcome> {
        match &self.evidence {
            SettlementEvidence::RemoteQuiescent { outcome, .. } => Some(*outcome),
            SettlementEvidence::NotDispatched { .. }
            | SettlementEvidence::ControlledTerminal { .. }
            | SettlementEvidence::ConfigurationReadback { .. } => None,
        }
    }

    pub(super) fn remote_artifact_cleanup(&self) -> RemoteArtifactCleanup {
        self.remote_artifact_cleanup
    }

    pub(super) fn remote_recovery_artifact_cleanup(&self) -> RemoteRecoveryArtifactCleanup {
        self.remote_recovery_artifact_cleanup
    }

    pub(super) fn remote_recovery_directory(&self) -> Option<&str> {
        self.remote_recovery_directory.as_deref()
    }

    pub(super) fn into_record(
        self,
    ) -> (
        OperationObligation,
        SettlementEvidence,
        RemoteArtifactCleanup,
        RemoteRecoveryArtifactCleanup,
        Option<String>,
        RemoteWriterLockDisposition,
    ) {
        (
            self.obligation,
            self.evidence,
            self.remote_artifact_cleanup,
            self.remote_recovery_artifact_cleanup,
            self.remote_recovery_directory,
            self.remote_writer_lock_disposition,
        )
    }

    pub(super) fn not_dispatched(
        obligation: OperationObligation,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            obligation,
            evidence: SettlementEvidence::NotDispatched {
                reason: reason.into(),
            },
            remote_artifact_cleanup: RemoteArtifactCleanup::NotCreated,
            remote_recovery_artifact_cleanup: RemoteRecoveryArtifactCleanup::NotCreated,
            remote_recovery_directory: None,
            remote_writer_lock_disposition: RemoteWriterLockDisposition::NotCreated,
        }
    }

    pub(super) fn remote_quiescent(
        obligation: OperationObligation,
        outcome: SettledOutcome,
        evidence_digest: String,
        remote_artifact_cleanup: RemoteArtifactCleanup,
        remote_recovery_artifact_cleanup: RemoteRecoveryArtifactCleanup,
        remote_recovery_directory: String,
        remote_writer_lock_disposition: RemoteWriterLockDisposition,
    ) -> Self {
        Self {
            obligation,
            evidence: SettlementEvidence::RemoteQuiescent {
                outcome,
                source: "helper_terminal_ack".to_owned(),
                evidence_digest,
                host_cleanup_complete: true,
            },
            remote_artifact_cleanup,
            remote_recovery_artifact_cleanup,
            remote_recovery_directory: Some(remote_recovery_directory),
            remote_writer_lock_disposition,
        }
    }

    /// Creates settlement evidence from a verified remote journal and destination state.
    pub(super) fn remote_journal_reconciliation(
        obligation: OperationObligation,
        outcome: SettledOutcome,
        evidence_digest: String,
        remote_artifact_cleanup: RemoteArtifactCleanup,
        remote_writer_lock_disposition: RemoteWriterLockDisposition,
    ) -> Self {
        Self::remote_journal_reconciliation_with_recovery(
            obligation,
            outcome,
            evidence_digest,
            remote_artifact_cleanup,
            RemoteRecoveryArtifactCleanup::NotCreated,
            None,
            remote_writer_lock_disposition,
        )
    }

    pub(super) fn remote_journal_reconciliation_with_recovery(
        obligation: OperationObligation,
        outcome: SettledOutcome,
        evidence_digest: String,
        remote_artifact_cleanup: RemoteArtifactCleanup,
        remote_recovery_artifact_cleanup: RemoteRecoveryArtifactCleanup,
        remote_recovery_directory: Option<String>,
        remote_writer_lock_disposition: RemoteWriterLockDisposition,
    ) -> Self {
        Self {
            obligation,
            evidence: SettlementEvidence::RemoteQuiescent {
                outcome,
                source: "remote_journal_reconciliation".to_owned(),
                evidence_digest,
                host_cleanup_complete: true,
            },
            remote_artifact_cleanup,
            remote_recovery_artifact_cleanup,
            remote_recovery_directory,
            remote_writer_lock_disposition,
        }
    }

    #[cfg(test)]
    pub(super) fn for_test(
        obligation: OperationObligation,
        evidence: SettlementEvidence,
        remote_artifact_cleanup: RemoteArtifactCleanup,
    ) -> Self {
        Self {
            obligation,
            evidence,
            remote_artifact_cleanup,
            remote_recovery_artifact_cleanup: RemoteRecoveryArtifactCleanup::NotCreated,
            remote_recovery_directory: None,
            remote_writer_lock_disposition: RemoteWriterLockDisposition::Released,
        }
    }
}

pub(super) enum TerminalObservation {
    CancelledBeforeDispatch,
    ConfigurationNotDispatched,
    ConfigurationTargetUnchanged,
    #[cfg(test)]
    ControlledWrite([u8; 32]),
}

pub(super) enum CompletionEvidence {
    Terminal(TerminalObservation),
    Rom(Box<VerifiedRomTerminal>),
    Configuration(Box<VerifiedConfigurationTerminal>),
}

impl VerifiedTerminal {
    pub(super) fn into_record(self) -> (OperationObligation, SettlementEvidence) {
        let record = match self.observation {
            TerminalObservation::CancelledBeforeDispatch => SettlementEvidence::NotDispatched {
                reason: "Engine cancellation before dispatch".into(),
            },
            TerminalObservation::ConfigurationNotDispatched => {
                SettlementEvidence::NotDispatched {
                    reason: "Configuration apply stopped before step dispatch".into(),
                }
            }
            TerminalObservation::ConfigurationTargetUnchanged => {
                SettlementEvidence::NotDispatched {
                    reason: "Configuration target write was refused after durable no-change verification".into(),
                }
            }
            #[cfg(test)]
            TerminalObservation::ControlledWrite(digest) => {
                SettlementEvidence::ControlledTerminal {
                    outcome: super::safety_state::SettledOutcome::Applied,
                    evidence_digest: hex::encode(digest),
                }
            }
        };
        (self.obligation, record)
    }
}

pub(super) enum Effect {
    Rom(Box<super::rom::RomEffect>),
    Configuration(Box<super::configuration_apply::ConfigurationApplyEffect>),
    #[cfg(test)]
    Controlled(ControlledEffect),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ExecutionResult {
    NotDispatched,
    Settled,
    Unresolved,
}

/// The outcome established by the Engine for one admitted operation.
#[derive(Debug)]
pub(super) struct FinishedOperation {
    operation: OperationObligation,
    outcome: ExecutionResult,
    execution_diagnostic: Option<String>,
    /// The outcome verified on the device, when ROM settlement reached a terminal state.
    transfer_outcome: Option<SettledOutcome>,
    /// The helper cleanup state recorded by ROM settlement.
    remote_artifact_cleanup: Option<RemoteArtifactCleanup>,
    /// The separately retained recovery directory state recorded by ROM settlement.
    remote_recovery_artifact_cleanup: Option<RemoteRecoveryArtifactCleanup>,
    remote_recovery_directory: Option<String>,
    configuration_readback: Option<crate::executor::ConfigurationWriteReadback>,
    backup_failure_evidence: Option<super::configuration_apply::ConfigurationBackupFailureEvidence>,
}

impl FinishedOperation {
    pub(super) fn outcome(&self) -> ExecutionResult {
        self.outcome
    }

    /// Returns the execution diagnostic captured while the operation ran, when available.
    pub(super) fn execution_diagnostic(&self) -> Option<&str> {
        self.execution_diagnostic.as_deref()
    }

    pub(super) fn operation(&self) -> &OperationObligation {
        &self.operation
    }

    pub(super) fn transfer_outcome(&self) -> Option<SettledOutcome> {
        self.transfer_outcome
    }

    pub(super) fn remote_artifact_cleanup(&self) -> Option<RemoteArtifactCleanup> {
        self.remote_artifact_cleanup
    }

    pub(super) fn remote_recovery_artifact_cleanup(&self) -> Option<RemoteRecoveryArtifactCleanup> {
        self.remote_recovery_artifact_cleanup
    }

    pub(super) fn remote_recovery_directory(&self) -> Option<&str> {
        self.remote_recovery_directory.as_deref()
    }

    pub(super) fn configuration_readback(
        &self,
    ) -> Option<&crate::executor::ConfigurationWriteReadback> {
        self.configuration_readback.as_ref()
    }

    /// Takes evidence for a backup failure that completed with the target unchanged.
    pub(super) fn take_backup_failure_evidence(
        &mut self,
    ) -> Option<super::configuration_apply::ConfigurationBackupFailureEvidence> {
        self.backup_failure_evidence.take()
    }

    /// Builds a no-change result for testing the backup-waiver review lifecycle.
    #[cfg(all(test, unix))]
    pub(super) fn test_backup_failure(
        operation_id: &str,
        evidence: super::configuration_apply::ConfigurationBackupFailureEvidence,
    ) -> Self {
        Self {
            operation: super::safety_state::OperationObligation::new(
                operation_id,
                "a".repeat(64),
                "b".repeat(64),
            )
            .expect("test operation identity is valid"),
            outcome: ExecutionResult::NotDispatched,
            execution_diagnostic: Some(
                "configuration_target_write_refused_without_change".to_owned(),
            ),
            transfer_outcome: None,
            remote_artifact_cleanup: None,
            remote_recovery_artifact_cleanup: None,
            remote_recovery_directory: None,
            configuration_readback: None,
            backup_failure_evidence: Some(evidence),
        }
    }
}

impl Engine {
    pub(super) fn inspect_rom_operation(&self, operation_id: &str) -> Result<Value, EngineError> {
        let locked = self.lock_existing_state()?;
        locked
            .safety
            .inspect_rom_operation(operation_id)
            .map_err(EngineError::safety_state)
    }

    /// Runs reconciliation while the Engine state lock remains held.
    pub(super) fn reconcile_rom_operation(
        &self,
        operation_id: &str,
        reconcile: impl FnOnce(
            &OperationObligation,
            &Value,
            &SafetyState,
            &super::CancellationToken,
        ) -> Result<Value, String>,
    ) -> Result<Value, EngineError> {
        let locked = self.lock_existing_state()?;
        let inspection = locked
            .safety
            .inspect_rom_operation(operation_id)
            .map_err(EngineError::safety_state)?;
        let obligation = locked
            .safety
            .rom_obligation(operation_id)
            .map_err(EngineError::safety_state)?;
        if obligation.operation_id() != operation_id {
            return Err(EngineError::review(
                "stored ROM obligation does not match the requested operation",
            ));
        }
        reconcile(&obligation, &inspection, &locked.safety, &self.cancellation)
            .map_err(EngineError::review)
    }

    pub(super) fn review_effect(&mut self, effect: Effect) -> Result<Review, EngineError> {
        let obligation = effect.observe_identity()?;
        let mut document = effect
            .review_document(&obligation)
            .map_err(EngineError::review)?;
        document["operationObligation"] = serde_json::to_value(&obligation)
            .map_err(|error| EngineError::review(error.to_string()))?;
        let digest = review_bounds_digest(&document).map_err(EngineError::review)?;
        document["reviewDigest"] = Value::String(digest.clone());
        let key = Arc::new(());
        self.reviews.current = Some(ReviewedOperation {
            key: key.clone(),
            obligation: obligation.clone(),
            effect,
        });
        Ok(Review {
            key,
            operation: obligation,
            document,
            digest,
        })
    }

    pub(super) fn consent_to(&self, review: Review) -> Result<Consent, EngineError> {
        let reviewed = self.reviews.current.as_ref().ok_or_else(stale_review)?;
        if !Arc::ptr_eq(&reviewed.key, &review.key) {
            return Err(stale_review());
        }
        Ok(Consent {
            key: review.key,
            consumed: false,
        })
    }

    pub(super) fn admit_reviewed(
        &mut self,
        consent: &mut Consent,
    ) -> Result<FinishedOperation, EngineError> {
        let locked = self.lock_state()?;
        self.admit_under_exclusion(locked, consent)
    }

    /// Exports an established outcome without modifying its durable records.
    pub(super) fn export_qualification_evidence(
        &self,
        finished: &FinishedOperation,
        path: &std::path::Path,
    ) -> io::Result<()> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        serde_json::to_writer(
            file,
            &serde_json::json!({
                "version": 1,
                "operation": finished.operation,
                "outcome": finished.outcome,
                "transferOutcome": finished.transfer_outcome,
                "remoteArtifactCleanup": finished.remote_artifact_cleanup,
                "remoteRecoveryArtifactCleanup": finished.remote_recovery_artifact_cleanup,
                "recoveryDirectory": finished.remote_recovery_directory,
                "configurationReadback": finished.configuration_readback,
            }),
        )
        .map_err(io::Error::other)
    }

    pub(super) fn admit_under_exclusion(
        &mut self,
        locked: super::LockedState,
        consent: &mut Consent,
    ) -> Result<FinishedOperation, EngineError> {
        locked.ensure_admission_clear()?;
        let reviewed = self.reviews.current.as_ref().ok_or_else(stale_review)?;
        if consent.consumed || !Arc::ptr_eq(&reviewed.key, &consent.key) {
            return Err(stale_review());
        }
        if let Some(reason) = reviewed.effect.mutation_ineligibility_reason() {
            return Err(EngineError::review(reason));
        }
        reviewed
            .effect
            .revalidate_under_exclusion(locked.safety.root_path())?;
        if reviewed.effect.observe_identity()? != reviewed.obligation {
            return Err(EngineError::review(
                "the reviewed operation changed during consent",
            ));
        }
        locked
            .safety
            .publish_obligation(reviewed.obligation.clone())
            .map_err(EngineError::safety_state)?;
        consent.consumed = true;
        let reviewed = self
            .reviews
            .current
            .take()
            .expect("the admitted operation is retained");
        let (result, settlement, execution_diagnostic, backup_failure_evidence) =
            if self.cancellation.is_requested() {
                reviewed.effect.not_dispatched(&reviewed.obligation)
            } else {
                reviewed
                    .effect
                    .execute(&reviewed.obligation, &self.cancellation, &locked.safety)
            };
        let backup_failure_evidence = if matches!(
            &settlement,
            Some(CompletionEvidence::Terminal(
                TerminalObservation::ConfigurationTargetUnchanged
            ))
        ) {
            backup_failure_evidence
        } else {
            None
        };
        let (
            transfer_outcome,
            remote_artifact_cleanup,
            remote_recovery_artifact_cleanup,
            remote_recovery_directory,
            configuration_readback,
        ) = match settlement {
            Some(CompletionEvidence::Terminal(observation)) => {
                locked
                    .safety
                    .settle_verified(VerifiedTerminal {
                        obligation: reviewed.obligation.clone(),
                        observation,
                    })
                    .map_err(EngineError::safety_state)?;
                (None, None, None, None, None)
            }
            Some(CompletionEvidence::Rom(proof)) => {
                let transfer_outcome = proof.transfer_outcome();
                let remote_artifact_cleanup = Some(proof.remote_artifact_cleanup());
                let remote_recovery_artifact_cleanup =
                    Some(proof.remote_recovery_artifact_cleanup());
                let remote_recovery_directory =
                    proof.remote_recovery_directory().map(str::to_owned);
                locked
                    .safety
                    .settle_rom_verified(*proof)
                    .map_err(EngineError::safety_state)?;
                (
                    transfer_outcome,
                    remote_artifact_cleanup,
                    remote_recovery_artifact_cleanup,
                    remote_recovery_directory,
                    None,
                )
            }
            Some(CompletionEvidence::Configuration(proof)) => {
                let configuration_readback = proof.readback().clone();
                locked
                    .safety
                    .settle_configuration_verified(*proof)
                    .map_err(EngineError::safety_state)?;
                (None, None, None, None, Some(configuration_readback))
            }
            None => (None, None, None, None, None),
        };
        Ok(FinishedOperation {
            operation: reviewed.obligation,
            outcome: result,
            execution_diagnostic,
            transfer_outcome,
            remote_artifact_cleanup,
            remote_recovery_artifact_cleanup,
            remote_recovery_directory,
            configuration_readback,
            backup_failure_evidence,
        })
    }
}

fn review_bounds_digest(document: &Value) -> Result<String, String> {
    let mut bounds = document.clone();
    remove_invocation_specific_review_fields(&mut bounds);
    let bytes = serde_json::to_vec(&bounds).map_err(|error| error.to_string())?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

/// Drops invocation IDs and derived digests while retaining the underlying review bounds.
pub(super) fn remove_invocation_specific_review_fields(value: &mut Value) {
    match value {
        Value::Object(object) => {
            let invocation_id = object
                .get("operationId")
                .or_else(|| object.get("operation_id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            if let Some(invocation_id) = invocation_id.as_deref() {
                for key in ["recoveryDirectory", "recovery_directory"] {
                    if let Some(Value::String(directory)) = object.get_mut(key) {
                        let normalized = Path::new(directory)
                            .file_name()
                            .and_then(|name| name.to_str())
                            .filter(|name| *name == invocation_id)
                            .and_then(|_| Path::new(directory).parent())
                            .map(|parent| {
                                parent.join("<operation-id>").to_string_lossy().into_owned()
                            });
                        if let Some(normalized) = normalized {
                            *directory = normalized;
                        }
                    }
                }
            }
            object.remove("operationId");
            object.remove("operation_id");
            object.remove("writerOwnerId");
            object.remove("writer_owner_id");
            object.remove("reviewedInputDigest");
            object.remove("targetIdentityDigest");
            object.remove("deviceIdentityDigest");
            object.remove("device_identity_digest");
            object.remove("target_authority_digest");
            for value in object.values_mut() {
                remove_invocation_specific_review_fields(value);
            }
        }
        Value::Array(values) => {
            for value in values {
                remove_invocation_specific_review_fields(value);
            }
        }
        _ => {}
    }
}

fn stale_review() -> EngineError {
    EngineError::review(
        "review or consent is stale, belongs to another invocation, or was consumed",
    )
}

impl EngineError {
    pub(super) fn review(reason: impl Into<String>) -> Self {
        Self {
            context: "Engine reviewed admission is blocked",
            source: Box::new(io::Error::other(reason.into())),
        }
    }
}

impl Effect {
    fn revalidate_under_exclusion(&self, state_root: &Path) -> Result<(), EngineError> {
        match self {
            Self::Rom(_) => Ok(()),
            Self::Configuration(effect) => effect.revalidate_backup_preference(state_root),
            #[cfg(test)]
            Self::Controlled(_) => Ok(()),
        }
    }

    fn mutation_ineligibility_reason(&self) -> Option<String> {
        match self {
            Self::Rom(effect) => effect.mutation_ineligibility_reason(),
            Self::Configuration(effect) => effect.mutation_ineligibility_reason(),
            #[cfg(test)]
            Self::Controlled(_) => None,
        }
    }

    fn observe_identity(&self) -> Result<OperationObligation, EngineError> {
        match *self {
            Self::Rom(ref effect) => effect.observe_identity(),
            Self::Configuration(ref effect) => effect.observe_identity(),
            #[cfg(test)]
            Self::Controlled(ref effect) => effect.observe_identity(),
        }
    }

    fn review_document(&self, obligation: &OperationObligation) -> Result<Value, String> {
        match self {
            Self::Rom(effect) => effect.review_document(obligation),
            Self::Configuration(effect) => effect.review_document(obligation),
            #[cfg(test)]
            Self::Controlled(_) => Ok(serde_json::json!({"operation": obligation})),
        }
    }

    fn execute(
        self,
        obligation: &OperationObligation,
        cancellation: &super::CancellationToken,
        safety: &super::safety_state::SafetyState,
    ) -> (
        ExecutionResult,
        Option<CompletionEvidence>,
        Option<String>,
        Option<super::configuration_apply::ConfigurationBackupFailureEvidence>,
    ) {
        match self {
            Self::Rom(effect) => {
                let (result, evidence, diagnostic) =
                    effect.execute(obligation, cancellation, safety);
                (result, evidence, diagnostic, None)
            }
            Self::Configuration(effect) => {
                let (result, readback, terminal, diagnostic, backup_failure) =
                    effect.execute(obligation, cancellation, safety);
                let evidence = readback
                    .map(|readback| {
                        CompletionEvidence::Configuration(Box::new(
                            VerifiedConfigurationTerminal::new(obligation.clone(), readback),
                        ))
                    })
                    .or_else(|| terminal.map(CompletionEvidence::Terminal));
                (result, evidence, diagnostic, backup_failure)
            }
            #[cfg(test)]
            Self::Controlled(effect) => {
                let (result, observation) = effect.execute(cancellation);
                (
                    result,
                    observation.map(CompletionEvidence::Terminal),
                    None,
                    None,
                )
            }
        }
    }

    fn not_dispatched(
        self,
        obligation: &OperationObligation,
    ) -> (
        ExecutionResult,
        Option<CompletionEvidence>,
        Option<String>,
        Option<super::configuration_apply::ConfigurationBackupFailureEvidence>,
    ) {
        match self {
            Self::Rom(effect) => {
                let (result, evidence, diagnostic) = effect.not_dispatched(obligation);
                (result, evidence, diagnostic, None)
            }
            Self::Configuration(effect) => effect.not_dispatched(obligation),
            #[cfg(test)]
            Self::Controlled(_) => (
                ExecutionResult::NotDispatched,
                Some(CompletionEvidence::Terminal(
                    TerminalObservation::CancelledBeforeDispatch,
                )),
                None,
                None,
            ),
        }
    }
}

#[cfg(test)]
pub(super) struct ControlledEffect {
    pub(super) operation_id: String,
    pub(super) input: std::path::PathBuf,
    pub(super) target: std::path::PathBuf,
    pub(super) output: std::path::PathBuf,
    pub(super) run: ControlledRun,
}

#[cfg(test)]
pub(super) enum ControlledRun {
    Complete,
    Unresolved,
    OwnedProcess { program: String, args: Vec<String> },
}

#[cfg(test)]
impl ControlledEffect {
    fn observe_identity(&self) -> Result<OperationObligation, EngineError> {
        let read = |path: &std::path::Path| {
            std::fs::read(path).map_err(|error| {
                EngineError::review(format!("cannot revalidate controlled operation: {error}"))
            })
        };
        let input = read(&self.input)?;
        let target = read(&self.target)?;
        OperationObligation::new(
            self.operation_id.clone(),
            hex::encode(Sha256::digest(input)),
            hex::encode(Sha256::digest(target)),
        )
        .map_err(EngineError::safety_state)
    }

    fn execute(
        self,
        cancellation: &super::CancellationToken,
    ) -> (ExecutionResult, Option<TerminalObservation>) {
        match self.run {
            ControlledRun::Complete => {
                let applied = b"controlled operation completed";
                if std::fs::write(&self.output, applied).is_err() {
                    return (ExecutionResult::Unresolved, None);
                }
                (
                    ExecutionResult::Settled,
                    Some(TerminalObservation::ControlledWrite(
                        Sha256::digest(applied).into(),
                    )),
                )
            }
            ControlledRun::Unresolved => {
                std::fs::write(self.output, b"dispatch without a terminal observation")
                    .expect("record controlled dispatch");
                (ExecutionResult::Unresolved, None)
            }
            ControlledRun::OwnedProcess { program, args } => {
                let result = crate::owned_process::run_owned_process_cancelable(
                    &program,
                    &args,
                    cancellation,
                );
                std::fs::write(self.output, format!("{result:?}"))
                    .expect("record process observation");
                // Host termination cannot settle device work without a remote observation.
                (ExecutionResult::Unresolved, None)
            }
        }
    }
}

#[cfg(test)]
mod configuration_terminal_tests {
    use super::{TerminalObservation, VerifiedTerminal};
    use crate::engine::safety_state::{OperationObligation, SafetyState};

    #[test]
    fn configuration_pre_runner_refusal_uses_existing_not_dispatched_receipt() {
        let temporary = tempfile::tempdir().expect("temporary Engine state root");
        let safety = SafetyState::initialize(temporary.path()).expect("initialize Engine state");
        let obligation = OperationObligation::new(
            "configuration-not-dispatched-test",
            "a".repeat(64),
            "b".repeat(64),
        )
        .expect("create valid configuration obligation");
        safety
            .publish_obligation(obligation.clone())
            .expect("publish configuration obligation");
        safety
            .settle_verified(VerifiedTerminal {
                obligation: obligation.clone(),
                observation: TerminalObservation::ConfigurationNotDispatched,
            })
            .expect("write existing version-two settlement");

        let receipt_path = temporary
            .path()
            .join("receipts")
            .join(format!("{}.json", obligation.operation_id()));
        let receipt: serde_json::Value =
            serde_json::from_slice(&std::fs::read(receipt_path).expect("read durable settlement"))
                .expect("parse settlement receipt");
        assert_eq!(receipt["version"], 2);
        assert_eq!(receipt["evidence"]["kind"], "notDispatched");
        assert_eq!(
            receipt["evidence"]["reason"],
            "Configuration apply stopped before step dispatch"
        );
        safety
            .ensure_admission_clear()
            .expect("terminal receipt clears the published obligation");
    }
}

#[cfg(test)]
mod review_bounds_tests {
    use super::review_bounds_digest;

    #[test]
    fn review_bounds_digest_ignores_invocation_identity_and_binds_declared_bounds() {
        let first = serde_json::json!({
            "operationId": "rom-1",
            "writerOwnerId": "writer-a",
            "operationObligation": {
                "operation_id": "rom-1",
                "writer_owner_id": "writer-a",
                "reviewedInputDigest": "digest-1",
                "targetIdentityDigest": "authority-a",
                "deviceIdentityDigest": "authority-a",
                "target": "device-a",
                "recoveryEvidence": {
                    "operationId": "rom-1",
                    "target_authority_digest": "authority-a",
                    "source": "catalog-a",
                    "snapshot": {
                        "operation_id": "rom-1",
                        "recovery_directory": "/storage/EmuChef/.emuchef-rom-recovery/rom-1"
                    }
                }
            },
            "recoveryDirectory": "/storage/EmuChef/.emuchef-rom-recovery/rom-1",
            "destination": "/storage/EmuChef"
        });
        let second = serde_json::json!({
            "operationId": "rom-2",
            "writerOwnerId": "writer-b",
            "operationObligation": {
                "operation_id": "rom-2",
                "writer_owner_id": "writer-b",
                "reviewedInputDigest": "digest-2",
                "targetIdentityDigest": "authority-b",
                "deviceIdentityDigest": "authority-b",
                "target": "device-a",
                "recoveryEvidence": {
                    "operationId": "rom-2",
                    "target_authority_digest": "authority-b",
                    "source": "catalog-a",
                    "snapshot": {
                        "operation_id": "rom-2",
                        "recovery_directory": "/storage/EmuChef/.emuchef-rom-recovery/rom-2"
                    }
                }
            },
            "recoveryDirectory": "/storage/EmuChef/.emuchef-rom-recovery/rom-2",
            "destination": "/storage/EmuChef"
        });
        let changed_bounds = serde_json::json!({
            "operationId": "rom-3",
            "operationObligation": {
                "operation_id": "rom-3",
                "reviewedInputDigest": "digest-3",
                "targetIdentityDigest": "authority-c",
                "deviceIdentityDigest": "authority-c",
                "target": "device-b",
                "recoveryEvidence": { "operationId": "rom-3", "source": "catalog-a" }
            },
            "recoveryDirectory": "/storage/EmuChef/.emuchef-rom-recovery/rom-3",
            "destination": "/storage/EmuChef"
        });
        let changed_recovery_evidence = serde_json::json!({
            "operationId": "rom-4",
            "operationObligation": {
                "operation_id": "rom-4",
                "reviewedInputDigest": "digest-4",
                "targetIdentityDigest": "authority-d",
                "deviceIdentityDigest": "authority-d",
                "target": "device-a",
                "recoveryEvidence": {
                    "operationId": "rom-4",
                    "target_authority_digest": "authority-d",
                    "source": "catalog-b"
                }
            },
            "recoveryDirectory": "/storage/EmuChef/.emuchef-rom-recovery/rom-4",
            "destination": "/storage/EmuChef"
        });
        let changed_recovery_location = serde_json::json!({
            "operationId": "rom-5",
            "recoveryDirectory": "/storage/Other/.emuchef-rom-recovery/rom-5",
            "destination": "/storage/EmuChef"
        });
        let mismatched_recovery_owner = serde_json::json!({
            "operationId": "rom-6",
            "recoveryDirectory": "/storage/EmuChef/.emuchef-rom-recovery/rom-other",
            "destination": "/storage/EmuChef"
        });

        assert_eq!(
            review_bounds_digest(&first).expect("first review digest"),
            review_bounds_digest(&second).expect("second review digest")
        );
        assert_ne!(
            review_bounds_digest(&first).expect("first review digest"),
            review_bounds_digest(&changed_bounds).expect("changed review digest")
        );
        assert_ne!(
            review_bounds_digest(&first).expect("first review digest"),
            review_bounds_digest(&changed_recovery_evidence)
                .expect("changed recovery evidence digest")
        );
        assert_ne!(
            review_bounds_digest(&first).expect("first review digest"),
            review_bounds_digest(&changed_recovery_location)
                .expect("changed recovery location digest")
        );
        assert_ne!(
            review_bounds_digest(&first).expect("first review digest"),
            review_bounds_digest(&mismatched_recovery_owner)
                .expect("mismatched recovery owner digest")
        );
    }
}
