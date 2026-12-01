//! Invocation-scoped native execution authority.

pub use cancellation::CancellationToken;
use root::{resolve_engine_root, ResolvedRoot, RootError};
pub use safety_state::{OperationObligation, SafetyStateError, SettledOutcome, SettlementEvidence};

/// A single native Engine instance bound to the current user's durable state root.
///
/// The root binding owns the permanent cross-process mutation lock for the lifetime of this
/// invocation. A second process cannot admit work while this Engine is active.
pub struct Engine {
    _root: ResolvedRoot,
    safety_state: safety_state::SafetyState,
    cancellation: cancellation::CancellationToken,
    _signal_registration: Option<cancellation::SignalRegistration>,
}

impl Engine {
    /// Opens or initializes durable safety state and connects CLI signals to this Engine.
    pub fn open() -> Result<Self, EngineError> {
        let root = resolve_engine_root().map_err(EngineError::root)?;
        let mut engine = Self::open_with_root(root)?;
        engine._signal_registration = Some(
            cancellation::register_cli_signals(&engine.cancellation)
                .map_err(EngineError::signal_handler)?,
        );
        Ok(engine)
    }

    fn open_with_root(mut root: ResolvedRoot) -> Result<Self, EngineError> {
        let safety_state = if root.needs_initialization() {
            let safety_state = safety_state::SafetyState::initialize(root.state_root())
                .map_err(EngineError::safety_state)?;
            root.mark_initialized().map_err(EngineError::root)?;
            safety_state
        } else {
            safety_state::SafetyState::open_existing(root.state_root())
                .map_err(EngineError::safety_state)?
        };
        Ok(Self {
            _root: root,
            safety_state,
            cancellation: cancellation::CancellationToken::new(),
            _signal_registration: None,
        })
    }

    /// Rechecks durable obligations and receipts before an operation is considered admissible.
    pub fn ensure_admission_clear(&self) -> Result<(), EngineError> {
        legacy_state::check_known_legacy_obligations().map_err(EngineError::legacy_state)?;
        self.safety_state
            .ensure_admission_clear()
            .map_err(EngineError::safety_state)
    }

    /// Persists a pre-dispatch obligation while this Engine owns mutation exclusion.
    pub fn admit_operation(&mut self, obligation: OperationObligation) -> Result<(), EngineError> {
        self.ensure_admission_clear()?;
        self.safety_state
            .admit(obligation)
            .map_err(EngineError::safety_state)
    }

    /// Validates and persists terminal evidence for an operation admitted by this Engine.
    pub fn settle_operation(
        &mut self,
        operation_id: &str,
        evidence: SettlementEvidence,
    ) -> Result<(), EngineError> {
        self.safety_state
            .settle(operation_id, evidence)
            .map_err(EngineError::safety_state)
    }

    /// Returns a token that execution code can poll while Engine-owned work is active.
    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancellation.clone()
    }

    /// Records a graceful cancellation request for the active Engine invocation.
    pub fn request_cancellation(&self) {
        self.cancellation.request();
    }
}

/// Failure to establish a trusted Engine root or inspect its durable safety state.
pub struct EngineError {
    context: &'static str,
    source: Box<dyn std::error::Error>,
}

impl EngineError {
    fn root(error: RootError) -> Self {
        Self {
            context: "Engine root is unavailable",
            source: Box::new(error),
        }
    }

    fn safety_state(error: safety_state::SafetyStateError) -> Self {
        Self {
            context: "Engine admission is blocked",
            source: Box::new(error),
        }
    }

    fn legacy_state(error: legacy_state::LegacyStateError) -> Self {
        Self {
            context: "legacy execution state is unresolved",
            source: Box::new(error),
        }
    }

    fn signal_handler(error: String) -> Self {
        Self {
            context: "CLI signal handling is unavailable",
            source: Box::new(std::io::Error::other(error)),
        }
    }
}

impl std::fmt::Debug for EngineError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EngineError")
            .field("context", &self.context)
            .field("source", &self.source.to_string())
            .finish()
    }
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.context, self.source)
    }
}

impl std::error::Error for EngineError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ROOT_ID: AtomicU64 = AtomicU64::new(0);

    fn temporary_state_root() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "emuchef-engine-test-{}-{}",
            std::process::id(),
            NEXT_ROOT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).expect("create temporary Engine root");
        path
    }

    #[test]
    fn opens_new_and_existing_durable_state() {
        let state_root = temporary_state_root();
        let engine = Engine::open_with_root(root::ResolvedRoot::for_test(state_root.clone(), true))
            .expect("initialize Engine state");
        assert!(state_root.join("root.witness").is_file());
        engine._root.release_fixture_lock();

        let engine =
            Engine::open_with_root(root::ResolvedRoot::for_test(state_root.clone(), false))
                .expect("open existing Engine state");
        drop(engine);
        fs::remove_dir_all(state_root).expect("remove temporary Engine root");
    }

    #[test]
    fn engine_rechecks_unresolved_work_after_reacquiring_mutation_exclusion() {
        let state_root = temporary_state_root();
        let mut engine_b =
            Engine::open_with_root(root::ResolvedRoot::for_test(state_root.clone(), true))
                .expect("invocation B initializes Engine state");
        let operation_b =
            safety_state::OperationObligation::new("operation-b", "a".repeat(64), "b".repeat(64))
                .expect("valid operation B obligation");
        engine_b
            .admit_operation(operation_b)
            .expect("invocation B persists its pre-dispatch obligation");
        engine_b._root.release_fixture_lock();

        let mut engine_a =
            Engine::open_with_root(root::ResolvedRoot::for_test(state_root.clone(), false))
                .expect("invocation A reacquires mutation exclusion");
        let operation_a =
            safety_state::OperationObligation::new("operation-a", "c".repeat(64), "d".repeat(64))
                .expect("valid operation A obligation");

        assert!(matches!(
            engine_a.ensure_admission_clear(),
            Err(EngineError { .. })
        ));
        assert!(engine_a.admit_operation(operation_a).is_err());
        assert!(!state_root.join("obligations/operation-a.json").exists());

        engine_a
            .settle_operation(
                "operation-b",
                safety_state::SettlementEvidence::RemoteQuiescent {
                    outcome: safety_state::SettledOutcome::Applied,
                    source: "helper_terminal_ack".to_owned(),
                    evidence_digest: "e".repeat(64),
                    host_cleanup_complete: true,
                },
            )
            .expect("invocation A records validated terminal evidence");
        engine_a
            .ensure_admission_clear()
            .expect("settled obligation no longer blocks admission");
        drop(engine_a);
        fs::remove_dir_all(state_root).expect("remove temporary Engine root");
    }

    #[test]
    fn engine_cancellation_token_stops_a_controlled_effect() {
        use std::time::Duration;

        let state_root = temporary_state_root();
        let mut engine =
            Engine::open_with_root(root::ResolvedRoot::for_test(state_root.clone(), true))
                .expect("initialize Engine state");
        let cancellation = engine.cancellation_token();
        let effect = std::thread::spawn(move || {
            while !cancellation.is_requested() {
                std::thread::sleep(Duration::from_millis(1));
            }
            "cancelled"
        });

        engine.request_cancellation();

        assert_eq!(
            effect.join().expect("controlled effect should stop"),
            "cancelled"
        );
        drop(engine);
        fs::remove_dir_all(state_root).expect("remove temporary Engine root");
    }

    #[test]
    fn engine_errors_keep_context_and_source_details() {
        let errors = [
            (
                EngineError::root(RootError::Integrity {
                    path: PathBuf::from("engine-state"),
                    reason: "root changed".to_owned(),
                }),
                "Engine root is unavailable",
            ),
            (
                EngineError::safety_state(safety_state::SafetyStateError::InvalidState(
                    "invalid receipt".to_owned(),
                )),
                "Engine admission is blocked",
            ),
            (
                EngineError::legacy_state(legacy_state::LegacyStateError::Unresolved(
                    PathBuf::from("active-operation.marker"),
                )),
                "legacy execution state is unresolved",
            ),
            (
                EngineError::signal_handler("signal registration failed".to_owned()),
                "CLI signal handling is unavailable",
            ),
        ];

        for (error, expected_context) in errors {
            assert_eq!(error.context, expected_context);
            assert!(error.to_string().contains(expected_context));
            assert!(format!("{error:?}").contains(expected_context));
            assert!(std::error::Error::source(&error).is_some());
        }

        let root_errors = [
            RootError::Busy {
                path: PathBuf::from("engine-state/mutation.lock"),
            },
            RootError::Io {
                operation: "flush",
                path: PathBuf::from("engine-state"),
                source: std::io::Error::other("flush failed"),
            },
            RootError::Configuration {
                reason: "state path is not absolute".to_owned(),
            },
        ];
        for error in &root_errors {
            assert!(!error.to_string().is_empty());
        }
        assert!(std::error::Error::source(&root_errors[1]).is_some());
        assert!(std::error::Error::source(&root_errors[0]).is_none());
    }
}

mod cancellation;
mod legacy_state;
#[cfg(windows)]
mod platform_sync;
mod root;
mod safety_state;

#[cfg(test)]
#[path = "engine/safety_state_tests.rs"]
mod safety_state_tests;

#[cfg(test)]
#[path = "engine/cancellation_tests.rs"]
mod cancellation_tests;
