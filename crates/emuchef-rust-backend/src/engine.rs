//! Invocation-scoped native execution authority.

pub use adb_identity::AdbIdentity;
pub use cancellation::CancellationToken;
use root::{resolve_engine_root, ResolvedRoot, RootError};

/// Captures the running executable digest before CLI dispatch begins.
pub fn initialize_running_executable_identity() -> std::io::Result<()> {
    rom_approval::initialize_running_executable_identity()
}

/// Invocation state for review, consent, and cancellation. Inspection and
/// admission acquire mutation exclusion only while touching durable state.
///
/// A caller cannot clear an obligation by supplying a reason, digest, or cleanup flag.
///
/// ```compile_fail
/// use emuchef_rust_backend::engine::{Engine, SettlementEvidence};
/// let mut engine = Engine::open().unwrap();
/// engine.settle_operation("operation-a", SettlementEvidence::NotDispatched {
///     reason: "claimed terminal evidence".into(),
/// }).unwrap();
/// ```
///
/// ```compile_fail
/// use emuchef_rust_backend::engine::{Engine, SettledOutcome, SettlementEvidence};
/// let mut engine = Engine::open().unwrap();
/// engine.settle_operation("operation-a", SettlementEvidence::RemoteQuiescent {
///     outcome: SettledOutcome::Applied,
///     source: "helper_terminal_ack".into(),
///     evidence_digest: "a".repeat(64),
///     host_cleanup_complete: true,
/// }).unwrap();
/// ```
pub struct Engine {
    cancellation: CancellationToken,
    _signal_registration: Option<cancellation::SignalRegistration>,
    legacy_roots: Vec<std::path::PathBuf>,
    #[allow(dead_code)]
    reviews: reviewed::ReviewSession,
}

impl Engine {
    /// Starts an Engine invocation and connects CLI signals to its cancellation token.
    pub fn open() -> Result<Self, EngineError> {
        Self::open_with_legacy_roots(Vec::new())
    }

    /// Creates an Engine context for a read-only command with interactive prompts.
    ///
    /// It leaves Ctrl+C under the process default so an interrupted prompt cannot
    /// continue later and publish a description from the cancelled invocation.
    pub(crate) fn open_read_only() -> Self {
        Self::new()
    }

    /// Starts an Engine invocation and includes configured roots in its legacy-state gate.
    pub(crate) fn open_with_legacy_roots(
        legacy_roots: Vec<std::path::PathBuf>,
    ) -> Result<Self, EngineError> {
        let mut engine = Self::new();
        engine.legacy_roots = legacy_roots;
        engine._signal_registration = Some(
            cancellation::register_cli_signals(&engine.cancellation)
                .map_err(EngineError::signal_handler)?,
        );
        Ok(engine)
    }

    fn new() -> Self {
        Self {
            cancellation: CancellationToken::new(),
            _signal_registration: None,
            legacy_roots: Vec::new(),
            reviews: reviewed::ReviewSession::default(),
        }
    }

    fn lock_state(&self) -> Result<LockedState, EngineError> {
        let root = resolve_engine_root().map_err(EngineError::root)?;
        LockedState::open(root, self.legacy_roots.clone())
    }

    fn lock_existing_state(&self) -> Result<LockedState, EngineError> {
        let root = resolve_engine_root().map_err(EngineError::root)?;
        LockedState::open_existing(root, self.legacy_roots.clone())
    }

    /// Inspects current safety state under mutation exclusion and releases it on return.
    pub fn ensure_admission_clear(&self) -> Result<(), EngineError> {
        self.lock_state()?.ensure_admission_clear()
    }

    /// Checks existing Engine safety state without creating a new state store.
    pub(crate) fn ensure_existing_admission_clear(&self) -> Result<(), EngineError> {
        let root = root::resolve_existing_engine_root()
            .map_err(EngineError::root)?
            .ok_or_else(|| {
                EngineError::safety_state(safety_state::SafetyStateError::InvalidState(
                    "read-only setup description requires initialized Engine state".to_owned(),
                ))
            })?;
        LockedState::open_existing(root, self.legacy_roots.clone())?.ensure_admission_clear()
    }

    /// Observes one device through an operator-supplied ADB client and existing local server.
    pub fn observe_adb_identity(
        &self,
        explicit_path: Option<&std::path::Path>,
        serial: &str,
    ) -> Result<AdbIdentity, EngineError> {
        AdbIdentity::observe(explicit_path, serial).map_err(EngineError::device_identity)
    }

    /// Checks that the selected executable and transport still match the reviewed observation.
    pub fn revalidate_adb_identity(
        &self,
        explicit_path: Option<&std::path::Path>,
        identity: &AdbIdentity,
    ) -> Result<(), EngineError> {
        identity
            .revalidate(explicit_path)
            .map_err(EngineError::device_identity)
    }

    /// Runs an internal Engine command and keeps mutation authority inside the Engine.
    pub(crate) fn run_rom_cli(args: &[String]) -> crate::ProcessOutput {
        if args.first().map(String::as_str) == Some("config")
            && args.get(1).map(String::as_str) == Some("backup-preference")
        {
            return recovery_originals::run_preference_cli(&args[2..]);
        }
        if args.first().map(String::as_str) == Some("setup") {
            return setup_session::run_setup_cli(&args[1..]);
        }
        if args.first().map(String::as_str) == Some("config") {
            return setup_session::run_setup_cli(args);
        }
        rom::run_cli(args)
    }

    /// Reads the Engine-owned backup preference under the stable account lock.
    fn configuration_backup_preference(
        &self,
    ) -> Result<recovery_originals::BackupPreference, EngineError> {
        let Some(root) = root::resolve_existing_engine_root().map_err(EngineError::root)? else {
            return Ok(recovery_originals::BackupPreference {
                enabled: true,
                revision: 0,
            });
        };
        let locked = LockedState::open_existing(root, self.legacy_roots.clone())?;
        recovery_originals::read_preference(locked._root.state_root())
            .map_err(EngineError::recovery_original)
    }

    /// Changes the Engine preference only after outstanding mutation state is clear.
    fn set_configuration_backup_preference(
        &self,
        enabled: bool,
        confirmed_opt_out: bool,
    ) -> Result<recovery_originals::BackupPreference, EngineError> {
        let locked = self.lock_state()?;
        locked.ensure_admission_clear()?;
        recovery_originals::update_preference(locked._root.state_root(), enabled, confirmed_opt_out)
            .map_err(EngineError::recovery_original)
    }

    /// Reopens one Recovery Original after matching the current device and App Target.
    pub(super) fn read_configuration_backup_for_target(
        &self,
        operation_id: &str,
        target: &crate::configuration_backups::ConfigurationBackupTarget<'_>,
    ) -> Result<crate::configuration_backups::VerifiedConfigurationBackup, EngineError> {
        let locked = self.lock_existing_state()?;
        locked.ensure_admission_clear()?;
        recovery_originals::reopen_original_for_target(
            locked._root.state_root(),
            operation_id,
            target,
        )
        .map_err(EngineError::recovery_original)
    }

    /// Returns a token that execution code can poll while Engine-owned work is active.
    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancellation.clone()
    }

    /// Records graceful cancellation for this invocation.
    pub fn request_cancellation(&self) {
        self.cancellation.request();
    }
}

struct LockedState {
    // Drop the safety store before releasing exclusion.
    safety: safety_state::SafetyState,
    _root: ResolvedRoot,
    legacy_roots: Vec<std::path::PathBuf>,
}

impl LockedState {
    fn open_existing(
        root: ResolvedRoot,
        legacy_roots: Vec<std::path::PathBuf>,
    ) -> Result<Self, EngineError> {
        if root.needs_initialization() {
            return Err(EngineError::safety_state(
                safety_state::SafetyStateError::InvalidState(
                    "read-only ROM inspection requires initialized Engine state".to_owned(),
                ),
            ));
        }
        let safety = safety_state::SafetyState::open_existing(root.state_root())
            .map_err(EngineError::safety_state)?;
        Ok(Self {
            safety,
            _root: root,
            legacy_roots,
        })
    }

    fn open(
        mut root: ResolvedRoot,
        legacy_roots: Vec<std::path::PathBuf>,
    ) -> Result<Self, EngineError> {
        let safety = if root.needs_initialization() {
            let safety = safety_state::SafetyState::initialize(root.state_root())
                .map_err(EngineError::safety_state)?;
            root.mark_initialized().map_err(EngineError::root)?;
            safety
        } else {
            safety_state::SafetyState::open_existing(root.state_root())
                .map_err(EngineError::safety_state)?
        };
        Ok(Self {
            safety,
            _root: root,
            legacy_roots,
        })
    }

    fn ensure_admission_clear(&self) -> Result<(), EngineError> {
        legacy_state::check_known_legacy_obligations(&self.legacy_roots)
            .map_err(EngineError::legacy_state)?;
        self.safety
            .ensure_admission_clear()
            .map_err(EngineError::safety_state)
    }
}

/// Failure to establish a trusted Engine root or inspect its durable safety state.
pub struct EngineError {
    context: &'static str,
    source: Box<dyn std::error::Error>,
}

impl EngineError {
    fn device_identity(error: std::io::Error) -> Self {
        Self {
            context: "Engine device identity is unavailable",
            source: Box::new(error),
        }
    }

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

    fn recovery_original(error: std::io::Error) -> Self {
        Self {
            context: "Engine configuration recovery state is unavailable",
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

    #[test]
    fn setup_description_cli_dispatch_rejects_preselected_profile_flags() {
        let args = [
            "setup".to_string(),
            "describe".to_string(),
            "--catalog-root".to_string(),
            "/catalog".to_string(),
            "--saved".to_string(),
            "saved.alpha".to_string(),
            "--serial".to_string(),
            "device-1".to_string(),
            "--profile".to_string(),
            "profile.alpha".to_string(),
            "--plan".to_string(),
            "plan.alpha".to_string(),
        ];

        let result = Engine::run_rom_cli(&args);

        assert_eq!(result.exit_code, 2);
        assert!(result
            .stderr
            .contains("invalid or repeated option '--profile'"));
    }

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
        let locked = LockedState::open(
            root::ResolvedRoot::for_test(state_root.clone(), true),
            Vec::new(),
        )
        .expect("initialize Engine state");
        assert!(state_root.join("root.witness").is_file());
        locked._root.release_fixture_lock();

        let locked = LockedState::open(
            root::ResolvedRoot::for_test(state_root.clone(), false),
            Vec::new(),
        )
        .expect("open existing Engine state");
        drop(locked);
        fs::remove_dir_all(state_root).expect("remove temporary Engine root");
    }

    #[test]
    fn open_existing_rejects_an_uninitialized_root_without_a_safety_witness() {
        let state_root = temporary_state_root();
        let root = root::ResolvedRoot::for_test(state_root.clone(), true);

        assert!(LockedState::open_existing(root, Vec::new()).is_err());
        assert!(!state_root.join("root.witness").exists());
        let entries = fs::read_dir(&state_root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(entries, vec![std::ffi::OsString::from("mutation.lock")]);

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

mod account;
mod adb_identity;
mod adb_protocol;
mod adb_server;
mod cancellation;
mod configuration_apply;
pub(crate) mod configuration_document;
#[cfg(all(
    test,
    any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    )
))]
mod direct_copy;
#[cfg(all(test, target_os = "windows", target_arch = "x86_64"))]
mod direct_copy_windows_tests;
mod legacy_state;
#[cfg(windows)]
pub(crate) mod platform_sync;
mod recovery_originals;
mod reviewed;
mod rom;
mod rom_approval;
mod root;
mod safety_state;
mod setup_session;

#[cfg(test)]
#[path = "engine/safety_state_tests.rs"]
mod safety_state_tests;

#[cfg(test)]
#[path = "engine/cancellation_tests.rs"]
mod cancellation_tests;

#[cfg(test)]
mod admission_tests;

#[cfg(test)]
mod test_support;
