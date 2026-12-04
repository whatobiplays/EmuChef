//! Retains reviewed work and settles it only from Engine-owned observations.
// No production effect is wired to this boundary until an operator workflow exists.
#![cfg_attr(not(test), allow(dead_code))]

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{io, sync::Arc};

use super::{
    safety_state::{
        OperationObligation, RemoteArtifactCleanup, SettledOutcome, SettlementEvidence,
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
}

impl VerifiedRomTerminal {
    pub(super) fn into_record(
        self,
    ) -> (
        OperationObligation,
        SettlementEvidence,
        RemoteArtifactCleanup,
    ) {
        (self.obligation, self.evidence, self.remote_artifact_cleanup)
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
        }
    }

    pub(super) fn remote_quiescent(
        obligation: OperationObligation,
        outcome: SettledOutcome,
        evidence_digest: String,
        remote_artifact_cleanup: RemoteArtifactCleanup,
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
        }
    }
}

enum TerminalObservation {
    CancelledBeforeDispatch,
    #[cfg(test)]
    ControlledWrite([u8; 32]),
}

pub(super) enum CompletionEvidence {
    Terminal(TerminalObservation),
    Rom(VerifiedRomTerminal),
}

impl VerifiedTerminal {
    pub(super) fn into_record(self) -> (OperationObligation, SettlementEvidence) {
        let record = match self.observation {
            TerminalObservation::CancelledBeforeDispatch => SettlementEvidence::NotDispatched {
                reason: "Engine cancellation before dispatch".into(),
            },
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
    Rom(super::rom::RomEffect),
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
}

impl FinishedOperation {
    pub(super) fn outcome(&self) -> ExecutionResult {
        self.outcome
    }

    pub(super) fn operation(&self) -> &OperationObligation {
        &self.operation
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

    pub(super) fn review_effect(&mut self, effect: Effect) -> Result<Review, EngineError> {
        let obligation = effect.observe_identity()?;
        let mut document = effect
            .review_document(&obligation)
            .map_err(EngineError::review)?;
        document["operationObligation"] = serde_json::to_value(&obligation)
            .map_err(|error| EngineError::review(error.to_string()))?;
        let digest = hex::encode(Sha256::digest(
            serde_json::to_vec(&document)
                .map_err(|error| EngineError::review(error.to_string()))?,
        ));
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
        let (result, settlement) = if self.cancellation.is_requested() {
            reviewed.effect.not_dispatched(&reviewed.obligation)
        } else {
            reviewed
                .effect
                .execute(&reviewed.obligation, &self.cancellation, &locked.safety)
        };
        match settlement {
            Some(CompletionEvidence::Terminal(observation)) => locked
                .safety
                .settle_verified(VerifiedTerminal {
                    obligation: reviewed.obligation.clone(),
                    observation,
                })
                .map_err(EngineError::safety_state)?,
            Some(CompletionEvidence::Rom(proof)) => locked
                .safety
                .settle_rom_verified(proof)
                .map_err(EngineError::safety_state)?,
            None => {}
        }
        Ok(FinishedOperation {
            operation: reviewed.obligation,
            outcome: result,
        })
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
    fn observe_identity(&self) -> Result<OperationObligation, EngineError> {
        match *self {
            Self::Rom(ref effect) => effect.observe_identity(),
            #[cfg(test)]
            Self::Controlled(ref effect) => effect.observe_identity(),
        }
    }

    fn review_document(&self, obligation: &OperationObligation) -> Result<Value, String> {
        match self {
            Self::Rom(effect) => effect.review_document(obligation),
            #[cfg(test)]
            Self::Controlled(_) => Ok(serde_json::json!({"operation": obligation})),
        }
    }

    fn execute(
        self,
        obligation: &OperationObligation,
        cancellation: &super::CancellationToken,
        safety: &super::safety_state::SafetyState,
    ) -> (ExecutionResult, Option<CompletionEvidence>) {
        match self {
            Self::Rom(effect) => effect.execute(obligation, cancellation, safety),
            #[cfg(test)]
            Self::Controlled(effect) => {
                let (result, observation) = effect.execute(cancellation);
                (result, observation.map(CompletionEvidence::Terminal))
            }
        }
    }

    fn not_dispatched(
        self,
        obligation: &OperationObligation,
    ) -> (ExecutionResult, Option<CompletionEvidence>) {
        match self {
            Self::Rom(effect) => effect.not_dispatched(obligation),
            #[cfg(test)]
            Self::Controlled(_) => (
                ExecutionResult::NotDispatched,
                Some(CompletionEvidence::Terminal(
                    TerminalObservation::CancelledBeforeDispatch,
                )),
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
