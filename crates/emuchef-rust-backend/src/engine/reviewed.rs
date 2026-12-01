//! Retains reviewed work and settles it only from Engine-owned observations.
// No production effect is wired to this boundary until an operator workflow exists.
#![cfg_attr(not(test), allow(dead_code))]

#[cfg(test)]
use sha2::{Digest, Sha256};
use std::{io, sync::Arc};

use super::{
    safety_state::{OperationObligation, SettlementEvidence},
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
}

impl Review {
    pub(super) fn operation(&self) -> &OperationObligation {
        &self.operation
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

enum TerminalObservation {
    CancelledBeforeDispatch,
    #[cfg(test)]
    ControlledWrite([u8; 32]),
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
}

impl Engine {
    pub(super) fn review_effect(&mut self, effect: Effect) -> Result<Review, EngineError> {
        let obligation = effect.observe_identity()?;
        let key = Arc::new(());
        self.reviews.current = Some(ReviewedOperation {
            key: key.clone(),
            obligation: obligation.clone(),
            effect,
        });
        Ok(Review {
            key,
            operation: obligation,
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
        let (result, observation) = if self.cancellation.is_requested() {
            (
                ExecutionResult::NotDispatched,
                Some(TerminalObservation::CancelledBeforeDispatch),
            )
        } else {
            reviewed.effect.execute(&self.cancellation)
        };
        if let Some(observation) = observation {
            locked
                .safety
                .settle_verified(VerifiedTerminal {
                    obligation: reviewed.obligation.clone(),
                    observation,
                })
                .map_err(EngineError::safety_state)?;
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
    fn review(reason: impl Into<String>) -> Self {
        Self {
            context: "Engine reviewed admission is blocked",
            source: Box::new(io::Error::other(reason.into())),
        }
    }
}

impl Effect {
    fn observe_identity(&self) -> Result<OperationObligation, EngineError> {
        match *self {
            #[cfg(test)]
            Self::Controlled(ref effect) => effect.observe_identity(),
        }
    }

    fn execute(
        self,
        _cancellation: &super::CancellationToken,
    ) -> (ExecutionResult, Option<TerminalObservation>) {
        match self {
            #[cfg(test)]
            Self::Controlled(effect) => effect.execute(_cancellation),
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
