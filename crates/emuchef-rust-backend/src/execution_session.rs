//! In-memory product execution sessions for the additive Phase 0 sidecar API.
//!
//! The manager allows one active device attempt per sidecar process. Completed
//! attempts, ordered events, and step outputs remain inspectable until process
//! exit. Cancellation is cooperative between atomic steps and never rolls back
//! completed work. Retrying or repairing always creates a new execution id.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde_json::{json, Value};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::artifact_resolver::{ArtifactResolveRequest, ArtifactResolver};
use crate::device_probe::{AdbDeviceProbe, AdbProbeConfig, DeviceProbe, ProcessCommandRunner};
use crate::errors::{ApiError, ApiErrorCode};
#[cfg(test)]
use crate::executor::adb::FakeAdbCommandExecutor;
use crate::executor::adb::RealAdbDevice;
use crate::executor::{
    ExecutionProgressEvent, ExecutionResolvedArtifact, ExecutionResolvedRelease,
    ExecutionRunResult, ExecutorAdapters, ExecutorDevice, ExecutorRunner, FakeDryRunDevice,
    ProgressPhase, ProgressStatus, SandboxRoots, StepFailureKind, StepRunStatus,
};
use crate::model::OrderedMap;
use crate::planner::{ExecutionArtifactSource, ExecutionPlan, RuntimeValue, TargetDeviceBinding};
use crate::storage_targets::{
    SetupLocationExecutionLease, SetupLocationMutationLease, StorageTargetBinding,
};

/// Identifies the adapter that observed Setup Location anchors during this review.
pub(crate) enum SetupLocationReviewSource {
    Android,
    FakeDevice(PathBuf),
}

/// Filesystem and executable policy fixed when the sidecar starts.
#[derive(Clone, Debug)]
pub struct SidecarRuntimeConfig {
    pub runtime_root: PathBuf,
    pub cache_root: PathBuf,
    pub adb_path: String,
}

impl Default for SidecarRuntimeConfig {
    fn default() -> Self {
        let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self {
            runtime_root: root.join(".emuchef_runtime"),
            cache_root: root.join(".emuchef_cache").join("artifacts"),
            adb_path: "adb".to_string(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    Real,
    DryRun,
}

impl ExecutionMode {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "real" => Some(Self::Real),
            "dry_run" => Some(Self::DryRun),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStatus {
    Running,
    Succeeded,
    SucceededWithWarnings,
    Failed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecipeExecutionStatus {
    Pending,
    Running,
    Succeeded,
    SucceededWithWarnings,
    Failed,
    Blocked,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepExecutionStatus {
    Pending,
    Running,
    Succeeded,
    Skipped,
    Failed,
    Blocked,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionIssue {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipe_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionStepReport {
    pub step_id: String,
    pub recipe_id: String,
    pub name: String,
    pub note: String,
    pub status: StepExecutionStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub outputs: OrderedMap<RuntimeValue>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionRecipeReport {
    pub recipe_id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub status: RecipeExecutionStatus,
    pub steps: Vec<ExecutionStepReport>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionReport {
    pub execution_id: String,
    pub plan_id: String,
    pub plan_digest: String,
    /// Exact immutable plan accepted for execution and bound by `plan_digest`.
    /// It remains in the execution record but is not serialized to consumers,
    /// because direct artifact URLs may contain signed query credentials.
    #[serde(skip_serializing)]
    pub reviewed_plan: ExecutionPlan,
    /// Exact plan for consumers when no source URL or sensitive input value
    /// requires redaction.
    #[serde(rename = "reviewedPlan", skip_serializing_if = "Option::is_none")]
    pub public_reviewed_plan: Option<ExecutionPlan>,
    /// Redacted consumer-facing plan used when the exact plan contains direct
    /// artifact URL credentials, queries, or fragments, or sensitive input
    /// values.
    #[serde(
        rename = "redactedReviewedPlan",
        skip_serializing_if = "Option::is_none"
    )]
    pub redacted_reviewed_plan: Option<ExecutionPlan>,
    /// Present when direct artifact source URLs were redacted from the public
    /// projection. `plan_digest` identifies the exact retained plan above.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewed_plan_source_urls_redacted: Option<bool>,
    pub mode: ExecutionMode,
    /// True only for fake-device dry runs. Such reports are not proof that any
    /// operation or verification ran against a real device.
    pub simulated: bool,
    pub verification_scope: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_device: Option<TargetDeviceBinding>,
    pub status: ExecutionStatus,
    pub started_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    pub latest_sequence: u64,
    pub recipes: Vec<ExecutionRecipeReport>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resolved_releases: Vec<ExecutionResolvedRelease>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resolved_artifacts: Vec<ExecutionResolvedArtifact>,
    pub warnings: Vec<ExecutionIssue>,
    pub errors: Vec<ExecutionIssue>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionEvent {
    pub sequence: u64,
    pub timestamp: String,
    pub execution_id: String,
    pub event_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipe_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue: Option<ExecutionIssue>,
}

#[derive(Debug)]
struct ExecutionRecord {
    report: ExecutionReport,
    events: Vec<ExecutionEvent>,
    cancel_requested: Arc<AtomicBool>,
}

#[derive(Debug, Default)]
struct ExecutionState {
    next_execution_id: u64,
    active_execution_id: Option<String>,
    runtime_generation: Option<u64>,
    records: HashMap<String, ExecutionRecord>,
    pending_restricted_plan_authorities: HashMap<String, RestrictedPlanAuthority>,
    restricted_plan_authority_order: VecDeque<String>,
    pending_execution_review_authorities: HashMap<String, PreparedExecutionReviewAuthority>,
    execution_review_authority_order: VecDeque<String>,
}

/// Keeps a Rust-produced plan bound to its digest, target, and sidecar generation.
#[derive(Debug)]
struct RestrictedPlanAuthority {
    plan_digest: String,
    target: Option<TargetDeviceBinding>,
    runtime_generation: u64,
}

/// Keeps one reviewed execution bound to its plan, target, generation, and optional sandbox.
#[derive(Debug)]
struct PreparedExecutionReviewAuthority {
    plan_digest: String,
    mode: ExecutionMode,
    target: Option<TargetDeviceBinding>,
    sandbox_root: Option<PathBuf>,
    restricted_runtime_generation: Option<u64>,
}

/// Bounds plan and review authority state to the native review capacity.
const MAX_PENDING_RESTRICTED_PLAN_AUTHORITIES: usize = 16;
const MAX_PENDING_EXECUTION_REVIEW_AUTHORITIES: usize = 16;
static NEXT_EXECUTION_REVIEW_AUTHORITY_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static NEXT_RESTRICTED_PLAN_AUTHORITY_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn next_execution_review_authority_id(runtime_generation: Option<u64>) -> String {
    let sequence = NEXT_EXECUTION_REVIEW_AUTHORITY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let generation = runtime_generation
        .map(|generation| generation.to_string())
        .unwrap_or_else(|| "unbound".to_string());
    format!(
        "execution-review-{}-{generation}-{sequence}",
        std::process::id()
    )
}

fn next_restricted_plan_authority_id(runtime_generation: u64) -> String {
    let sequence = NEXT_RESTRICTED_PLAN_AUTHORITY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!(
        "execution-plan-{}-{runtime_generation}-{sequence}",
        std::process::id()
    )
}

#[derive(Debug, Default)]
struct SetupLocationLeaseRegistryState {
    runtime_generation: Option<u64>,
    revoked_session_epochs: HashMap<(String, u64), u64>,
    // A runtime-local high-water mark rejects replay without retaining every attempt.
    last_attempt_sequence: u64,
    // Active gates are removed when their worker terminates or revocation drains them.
    leases: HashMap<u64, Arc<SetupLocationMutationLease>>,
}

/// Mirrors Tauri-issued leases only to serialize destination mutation with
/// revocation. The backend never creates a session epoch or revalidates it.
#[derive(Clone, Debug, Default)]
pub(crate) struct SetupLocationLeaseRegistry {
    state: Arc<Mutex<SetupLocationLeaseRegistryState>>,
    registry_poisoned: Arc<AtomicBool>,
}

impl SetupLocationLeaseRegistry {
    fn with_runtime_generation(runtime_generation: u64) -> Self {
        Self {
            state: Arc::new(Mutex::new(SetupLocationLeaseRegistryState {
                runtime_generation: Some(runtime_generation),
                ..SetupLocationLeaseRegistryState::default()
            })),
            registry_poisoned: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn set_runtime_generation(&self, runtime_generation: u64) -> Result<(), ApiError> {
        if runtime_generation == 0 {
            return Err(setup_location_lease_error(
                "Tauri runtime generation is invalid.",
            ));
        }
        let mut state = self.state.lock().map_err(|_| {
            self.registry_poisoned.store(true, Ordering::Release);
            setup_location_lease_error("Setup Location authority is unavailable.")
        })?;
        if self.registry_poisoned.load(Ordering::Acquire) {
            return Err(setup_location_lease_error(
                "Setup Location authority is unavailable.",
            ));
        }
        match state.runtime_generation {
            None => state.runtime_generation = Some(runtime_generation),
            Some(current) if current == runtime_generation => {}
            Some(_) => {
                return Err(setup_location_lease_error(
                    "Tauri runtime generation changed within one sidecar session.",
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn activate(
        &self,
        context: SetupLocationExecutionLease,
    ) -> Result<Arc<SetupLocationMutationLease>, ApiError> {
        context.validate().map_err(|_| {
            setup_location_lease_error("Setup Location execution authority is invalid.")
        })?;
        let mut state = self.state.lock().map_err(|_| {
            self.registry_poisoned.store(true, Ordering::Release);
            setup_location_lease_error("Setup Location authority is unavailable.")
        })?;
        if self.registry_poisoned.load(Ordering::Acquire) {
            return Err(setup_location_lease_error(
                "Setup Location authority is unavailable.",
            ));
        }
        if state.runtime_generation != Some(context.runtime_generation) {
            return Err(setup_location_lease_error(
                "Setup Location runtime session has changed.",
            ));
        }
        let session_key = (context.device_handle.clone(), context.runtime_generation);
        if state
            .revoked_session_epochs
            .get(&session_key)
            .is_some_and(|revoked_epoch| context.session_epoch <= *revoked_epoch)
        {
            return Err(setup_location_lease_error(
                "Setup Location device session has expired.",
            ));
        }
        if context.attempt_sequence <= state.last_attempt_sequence {
            return Err(setup_location_lease_error(
                "Setup Location execution attempt has already been used.",
            ));
        }
        if state.leases.contains_key(&context.attempt_sequence) {
            return Err(setup_location_lease_error(
                "Setup Location execution attempt has already been used.",
            ));
        }
        let lease = Arc::new(SetupLocationMutationLease::new_with_registry_poison(
            context.clone(),
            Arc::clone(&self.registry_poisoned),
        ));
        state.last_attempt_sequence = context.attempt_sequence;
        state
            .leases
            .insert(context.attempt_sequence, Arc::clone(&lease));
        Ok(lease)
    }

    fn retire_attempt(&self, context: &SetupLocationExecutionLease) -> Result<(), ApiError> {
        context
            .validate()
            .map_err(|_| setup_location_lease_error("Setup Location retirement is invalid."))?;
        let mut state = self.state.lock().map_err(|_| {
            self.registry_poisoned.store(true, Ordering::Release);
            setup_location_lease_error("Setup Location authority unavailable.")
        })?;
        if self.registry_poisoned.load(Ordering::Acquire) {
            return Err(setup_location_lease_error(
                "Setup Location authority unavailable.",
            ));
        }
        if state.runtime_generation != Some(context.runtime_generation) {
            return Err(setup_location_lease_error(
                "Setup Location runtime session has changed.",
            ));
        }
        let attempt_key = context.attempt_sequence;
        let Some(lease) = state.leases.get(&attempt_key).cloned() else {
            state.last_attempt_sequence = state.last_attempt_sequence.max(attempt_key);
            return Ok(());
        };
        if lease.context() != context {
            return Err(setup_location_lease_error(
                "Setup Location execution authority does not match the active attempt.",
            ));
        }
        lease
            .revoke()
            .map_err(|_| setup_location_lease_error("Setup Location authority unavailable."))?;
        lease
            .wait_for_idle()
            .map_err(|_| setup_location_lease_error("Setup Location authority unavailable."))?;
        state.leases.remove(&attempt_key);
        Ok(())
    }

    pub(crate) fn revoke_session(
        &self,
        context: &SetupLocationExecutionLease,
    ) -> Result<(), ApiError> {
        context
            .validate()
            .map_err(|_| setup_location_lease_error("Setup Location revocation is invalid."))?;
        let (mut state, was_poisoned) = match self.state.lock() {
            Ok(state) => (state, false),
            Err(poisoned) => {
                self.registry_poisoned.store(true, Ordering::Release);
                (poisoned.into_inner(), true)
            }
        };
        if self.registry_poisoned.load(Ordering::Acquire) && !was_poisoned {
            return Err(setup_location_lease_error(
                "Setup Location authority is unavailable.",
            ));
        }
        if state.runtime_generation != Some(context.runtime_generation) {
            return Err(setup_location_lease_error(
                "Setup Location runtime session has changed.",
            ));
        }
        let session_key = (context.device_handle.clone(), context.runtime_generation);
        state
            .revoked_session_epochs
            .entry(session_key.clone())
            .and_modify(|epoch| *epoch = (*epoch).max(context.session_epoch))
            .or_insert(context.session_epoch);
        let revoked_through = state.revoked_session_epochs[&session_key];
        let leases = state
            .leases
            .values()
            .filter(|lease| {
                let lease_context = lease.context();
                lease_context.device_handle == context.device_handle
                    && lease_context.runtime_generation == context.runtime_generation
                    && lease_context.session_epoch <= revoked_through
            })
            .cloned()
            .collect::<Vec<_>>();

        // Close every matching gate before waiting on any active mutation.
        let mut revocation_failed = false;
        for lease in &leases {
            if lease.revoke().is_err() {
                revocation_failed = true;
            }
        }
        for lease in leases {
            if lease.wait_for_idle().is_err() {
                revocation_failed = true;
            }
        }
        if was_poisoned || revocation_failed {
            return Err(setup_location_lease_error(
                "Setup Location authority is unavailable.",
            ));
        }
        state.leases.retain(|_, lease| {
            let lease_context = lease.context();
            lease_context.device_handle != context.device_handle
                || lease_context.runtime_generation != context.runtime_generation
                || lease_context.session_epoch > revoked_through
        });
        Ok(())
    }
}

fn setup_location_lease_error(message: &str) -> ApiError {
    ApiError::new(ApiErrorCode::InvalidExecutionPlan, message, json!({}))
}

fn validate_setup_location_execution_lease(
    plan: &ExecutionPlan,
    mode: ExecutionMode,
    context: Option<&SetupLocationExecutionLease>,
    actual_digest: &str,
) -> Result<(), ApiError> {
    let setup_snapshots = plan
        .copy_commit_snapshots
        .iter()
        .filter(|snapshot| {
            snapshot.destination_kind
                == crate::executor::copy_commit::CopyCommitDestinationKind::SetupLocation
        })
        .collect::<Vec<_>>();

    for snapshot in &setup_snapshots {
        let binding = snapshot.setup_location_binding.as_ref().ok_or_else(|| {
            setup_location_lease_error("Setup Location copy has no trusted reviewed binding.")
        })?;
        if context.is_some_and(|lease| lease.session_epoch != binding.session_epoch) {
            return Err(setup_location_lease_error(
                "Setup Location review belongs to another device session.",
            ));
        }
    }

    match (mode, setup_snapshots.is_empty(), context) {
        (ExecutionMode::DryRun, _, None) => Ok(()),
        (ExecutionMode::DryRun, _, Some(_)) => Err(setup_location_lease_error(
            "Dry runs cannot carry real Setup Location execution authority.",
        )),
        (ExecutionMode::Real, true, None) => Ok(()),
        (ExecutionMode::Real, true, Some(_)) => Err(setup_location_lease_error(
            "An execution lease was supplied without a Setup Location writer.",
        )),
        (ExecutionMode::Real, false, None) => Err(setup_location_lease_error(
            "Real Setup Location writes require Tauri session authority.",
        )),
        (ExecutionMode::Real, false, Some(context)) => {
            context.validate().map_err(|_| {
                setup_location_lease_error("Setup Location execution authority is invalid.")
            })?;
            if context.plan_id != plan.id
                || context.plan_digest.to_lowercase() != actual_digest.to_lowercase()
            {
                return Err(setup_location_lease_error(
                    "Setup Location execution authority does not match the reviewed plan.",
                ));
            }
            Ok(())
        }
    }
}

/// Private qualification observation of the manager's real single-owner slot.
/// The public execution report and status DTOs do not expose this state.
#[cfg(test)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ExecutionSlotObservation {
    pub(crate) run_id: String,
    pub(crate) execution_id: String,
    pub(crate) acquired: bool,
    pub(crate) released: bool,
    pub(crate) acquired_at_unix: u64,
    pub(crate) terminal_cleanup_at_unix: Option<u64>,
    pub(crate) released_at_unix: Option<u64>,
}

/// RAII owner for the production `active_execution_id` slot.
///
/// Every production worker carries this guard until terminal report cleanup.
/// Tests may attach an observer, but the observer never owns or mutates a
/// second slot.
struct ExecutionSlotLease {
    state: Arc<Mutex<ExecutionState>>,
    execution_id: String,
    #[cfg(test)]
    observation: Option<Arc<Mutex<ExecutionSlotObservation>>>,
}

impl Drop for ExecutionSlotLease {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            if state.active_execution_id.as_deref() == Some(self.execution_id.as_str()) {
                state.active_execution_id = None;
                #[cfg(test)]
                if let Some(observation) = &self.observation {
                    if let Ok(mut observation) = observation.lock() {
                        let now = unix_timestamp();
                        observation.terminal_cleanup_at_unix = Some(now);
                        observation.released = true;
                        observation.released_at_unix = Some(now);
                    }
                }
            }
        }
    }
}

/// Acquire the single production slot while its state lock is held. Both the
/// production `start` path and the private qualification boundary use this
/// exact mutation; test observation is attached only after acquisition.
fn acquire_execution_slot_locked(
    state_owner: &Arc<Mutex<ExecutionState>>,
    state: &mut ExecutionState,
    execution_id: &str,
) -> ExecutionSlotLease {
    debug_assert!(state.active_execution_id.is_none());
    state.active_execution_id = Some(execution_id.to_string());
    ExecutionSlotLease {
        state: Arc::clone(state_owner),
        execution_id: execution_id.to_string(),
        #[cfg(test)]
        observation: None,
    }
}

#[derive(Clone, Debug)]
pub struct ExecutionSessionManager {
    config: SidecarRuntimeConfig,
    restricted_build_identity: Option<String>,
    state: Arc<Mutex<ExecutionState>>,
    setup_location_leases: SetupLocationLeaseRegistry,
}

impl Default for ExecutionSessionManager {
    fn default() -> Self {
        Self::new(SidecarRuntimeConfig::default())
    }
}

impl ExecutionSessionManager {
    pub fn new(config: SidecarRuntimeConfig) -> Self {
        Self::new_with_restriction(config, None)
    }

    pub(crate) fn new_with_restriction(
        config: SidecarRuntimeConfig,
        restricted_build_identity: Option<String>,
    ) -> Self {
        Self::new_with_startup_policy(config, restricted_build_identity, None)
    }

    pub(crate) fn new_with_startup_policy(
        config: SidecarRuntimeConfig,
        restricted_build_identity: Option<String>,
        runtime_generation: Option<u64>,
    ) -> Self {
        let setup_location_leases = runtime_generation.map_or_else(
            SetupLocationLeaseRegistry::default,
            SetupLocationLeaseRegistry::with_runtime_generation,
        );
        Self {
            config,
            restricted_build_identity,
            state: Arc::new(Mutex::new(ExecutionState {
                runtime_generation,
                ..ExecutionState::default()
            })),
            setup_location_leases,
        }
    }

    pub(crate) fn restrict_privileged_execution(&self) -> bool {
        self.restricted_build_identity.is_some()
    }

    pub(crate) fn restricted_build_identity(&self) -> Option<&str> {
        self.restricted_build_identity.as_deref()
    }

    pub(crate) fn runtime_generation(&self) -> Option<u64> {
        lock(&self.state).runtime_generation
    }

    pub(crate) fn set_runtime_generation(&self, runtime_generation: u64) -> Result<(), ApiError> {
        self.setup_location_leases
            .set_runtime_generation(runtime_generation)?;
        let mut state = lock(&self.state);
        match state.runtime_generation {
            None => state.runtime_generation = Some(runtime_generation),
            Some(current) if current == runtime_generation => {}
            Some(_) => return Err(restricted_plan_authority_error()),
        }
        Ok(())
    }

    pub(crate) fn retain_restricted_plan_authority(
        &self,
        plan: &ExecutionPlan,
    ) -> Result<String, ApiError> {
        if !self.restrict_privileged_execution() {
            return Err(restricted_plan_authority_error());
        }
        let plan_digest = crate::plan_digest::execution_plan_digest(plan).map_err(|_| {
            ApiError::new(
                ApiErrorCode::InvalidExecutionPlan,
                "Execution plan could not be canonically hashed.",
                json!({ "field": "plan" }),
            )
        })?;
        let mut state = lock(&self.state);
        let runtime_generation = state
            .runtime_generation
            .ok_or_else(restricted_plan_authority_error)?;
        let authority_id = next_restricted_plan_authority_id(runtime_generation);
        while state.pending_restricted_plan_authorities.len()
            >= MAX_PENDING_RESTRICTED_PLAN_AUTHORITIES
        {
            let Some(expired) = state.restricted_plan_authority_order.pop_front() else {
                break;
            };
            state.pending_restricted_plan_authorities.remove(&expired);
        }
        state.pending_restricted_plan_authorities.insert(
            authority_id.clone(),
            RestrictedPlanAuthority {
                plan_digest,
                target: plan.target_device.clone(),
                runtime_generation,
            },
        );
        state
            .restricted_plan_authority_order
            .push_back(authority_id.clone());
        Ok(authority_id)
    }

    pub(crate) fn consume_restricted_plan_authority(
        &self,
        authority_id: &str,
        plan: &ExecutionPlan,
        target: Option<&TargetDeviceBinding>,
    ) -> Result<(), ApiError> {
        if !self.restrict_privileged_execution() {
            return Err(restricted_plan_authority_error());
        }
        let plan_digest = crate::plan_digest::execution_plan_digest(plan).map_err(|_| {
            ApiError::new(
                ApiErrorCode::InvalidExecutionPlan,
                "Execution plan could not be canonically hashed.",
                json!({ "field": "plan" }),
            )
        })?;
        let mut state = lock(&self.state);
        let authority = state
            .pending_restricted_plan_authorities
            .remove(authority_id)
            .ok_or_else(restricted_plan_authority_error)?;
        state
            .restricted_plan_authority_order
            .retain(|queued| queued != authority_id);
        if authority.plan_digest != plan_digest
            || authority.target.as_ref() != target
            || authority.runtime_generation != state.runtime_generation.unwrap_or_default()
        {
            return Err(restricted_plan_authority_error());
        }
        Ok(())
    }

    pub(crate) fn revoke_setup_location_lease(
        &self,
        context: &SetupLocationExecutionLease,
    ) -> Result<Value, ApiError> {
        self.setup_location_leases.revoke_session(context)?;
        Ok(json!({ "revoked": true }))
    }

    pub(crate) fn retire_setup_location_lease_attempt(
        &self,
        context: &SetupLocationExecutionLease,
    ) -> Result<Value, ApiError> {
        self.setup_location_leases.retire_attempt(context)?;
        Ok(json!({ "retired": true }))
    }

    /// Run one qualification closure under the same RAII slot guard carried by
    /// production execution workers. The closure cannot release the slot; the
    /// guard records release only after the closure has returned or unwound.
    #[cfg(test)]
    pub(crate) fn test_run_under_observed_slot<T>(
        &self,
        run_id: &str,
        run: impl FnOnce() -> T,
    ) -> Result<(T, Arc<Mutex<ExecutionSlotObservation>>), String> {
        let observation = Arc::new(Mutex::new(ExecutionSlotObservation {
            run_id: run_id.to_string(),
            execution_id: run_id.to_string(),
            acquired: true,
            released: false,
            acquired_at_unix: unix_timestamp(),
            terminal_cleanup_at_unix: None,
            released_at_unix: None,
        }));
        let mut lease = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| "execution slot state was poisoned".to_string())?;
            if state.active_execution_id.is_some() {
                return Err("execution slot is already occupied".to_string());
            }
            acquire_execution_slot_locked(&self.state, &mut state, run_id)
        };
        lease.observation = Some(Arc::clone(&observation));
        let result = run();
        drop(lease);
        Ok((result, observation))
    }

    pub(crate) fn start(
        &self,
        plan: ExecutionPlan,
        required_digest: String,
        mode: ExecutionMode,
        supplied_target: Option<TargetDeviceBinding>,
    ) -> Result<Value, ApiError> {
        self.start_with_review_authority(plan, required_digest, mode, supplied_target, None, None)
    }

    pub(crate) fn start_with_setup_location_lease(
        &self,
        plan: ExecutionPlan,
        required_digest: String,
        mode: ExecutionMode,
        supplied_target: Option<TargetDeviceBinding>,
        setup_location_lease_context: Option<SetupLocationExecutionLease>,
    ) -> Result<Value, ApiError> {
        self.start_with_review_authority(
            plan,
            required_digest,
            mode,
            supplied_target,
            setup_location_lease_context,
            None,
        )
    }

    pub(crate) fn start_with_review_authority(
        &self,
        plan: ExecutionPlan,
        required_digest: String,
        mode: ExecutionMode,
        supplied_target: Option<TargetDeviceBinding>,
        setup_location_lease_context: Option<SetupLocationExecutionLease>,
        review_authority_id: Option<String>,
    ) -> Result<Value, ApiError> {
        self.start_with_operation_fence(
            plan,
            required_digest,
            mode,
            supplied_target,
            setup_location_lease_context,
            review_authority_id,
            None,
        )
    }

    pub(crate) fn start_with_operation_fence(
        &self,
        plan: ExecutionPlan,
        required_digest: String,
        mode: ExecutionMode,
        supplied_target: Option<TargetDeviceBinding>,
        setup_location_lease_context: Option<SetupLocationExecutionLease>,
        review_authority_id: Option<String>,
        operation_fence: Option<crate::operation_fence::OperationFenceBinding>,
    ) -> Result<Value, ApiError> {
        if self.restrict_privileged_execution() {
            crate::executor::validate_restricted_execution_plan(&plan).map_err(|message| {
                ApiError::new(
                    ApiErrorCode::InvalidExecutionPlan,
                    message,
                    json!({ "field": "plan" }),
                )
            })?;
        }
        crate::executor::validate_supported_copy_plan(&plan).map_err(|message| {
            ApiError::new(
                ApiErrorCode::InvalidExecutionPlan,
                message,
                json!({ "field": "plan" }),
            )
        })?;
        crate::executor::validate_copy_commit_snapshot_coverage(&plan).map_err(|message| {
            ApiError::new(
                ApiErrorCode::InvalidExecutionPlan,
                message,
                json!({ "field": "plan" }),
            )
        })?;
        let actual_digest = crate::plan_digest::execution_plan_digest(&plan).map_err(|_| {
            ApiError::new(
                ApiErrorCode::InvalidExecutionPlan,
                "Execution plan could not be canonically hashed.",
                json!({}),
            )
        })?;
        if actual_digest != required_digest.to_lowercase() {
            return Err(ApiError::new(
                ApiErrorCode::PlanDigestMismatch,
                "Execution plan changed after review.",
                json!({ "expectedPlanDigest": required_digest, "actualPlanDigest": actual_digest }),
            ));
        }
        let protected_real_write = mode == ExecutionMode::Real
            && crate::executor::plan_requires_retroarch_config_write(&plan);
        if protected_real_write != operation_fence.is_some() {
            return Err(ApiError::invalid_request_with_details(
                "Protected RetroArch configuration writes require an operation fence.",
                json!({ "field": "operationFence" }),
            ));
        }
        if let Some(binding) = operation_fence.as_ref() {
            let durable_record = crate::operation_fence::read(&binding.path).map_err(|_| {
                ApiError::invalid_request_with_details(
                    "The durable operation fence is unavailable.",
                    json!({ "field": "operationFence" }),
                )
            })?;
            if !binding.path.is_absolute()
                || binding.record.validate().is_err()
                || binding.record.phase != crate::operation_fence::OperationFencePhase::Dispatching
                || binding.record.plan_digest != actual_digest
                || durable_record != binding.record
            {
                return Err(ApiError::invalid_request_with_details(
                    "The durable operation fence does not match this reviewed attempt.",
                    json!({ "field": "operationFence" }),
                ));
            }
        }
        let target = preflight_target(&plan, mode, supplied_target, &self.config.adb_path)?;

        validate_setup_location_execution_lease(
            &plan,
            mode,
            setup_location_lease_context.as_ref(),
            &actual_digest,
        )?;

        let requires_copy_review_authority = mode == ExecutionMode::DryRun
            && crate::executor::plan_requires_retroarch_config_write(&plan);
        let requires_review_authority =
            self.restrict_privileged_execution() || requires_copy_review_authority;
        if requires_review_authority != review_authority_id.is_some() {
            return Err(execution_review_authority_error());
        }

        let (execution_id, report, cancel_requested, slot_lease, mutation_lease, attempt_root) = {
            let mut state = lock(&self.state);
            if let Some(active) = &state.active_execution_id {
                return Err(ApiError::new(
                    ApiErrorCode::ExecutionInProgress,
                    "Only one execution may be active in a sidecar process.",
                    json!({ "activeExecutionId": active }),
                ));
            }
            let reviewed_authority = match review_authority_id.as_deref() {
                Some(authority_id) => {
                    let prepared = state
                        .pending_execution_review_authorities
                        .remove(authority_id)
                        .ok_or_else(execution_review_authority_error)?;
                    state
                        .execution_review_authority_order
                        .retain(|queued| queued != authority_id);
                    let required_generation = if self.restrict_privileged_execution() {
                        Some(
                            state
                                .runtime_generation
                                .ok_or_else(execution_review_authority_error)?,
                        )
                    } else {
                        None
                    };
                    if prepared.plan_digest != actual_digest
                        || prepared.mode != mode
                        || prepared.target != target
                        || prepared.restricted_runtime_generation != required_generation
                        || (requires_copy_review_authority && prepared.sandbox_root.is_none())
                    {
                        return Err(execution_review_authority_error());
                    }
                    Some(prepared)
                }
                None => None,
            };
            let prospective_number = state.next_execution_id + 1;
            let execution_id = format!("execution-{prospective_number}");
            let attempt_root = reviewed_authority
                .and_then(|prepared| prepared.sandbox_root)
                .unwrap_or_else(|| {
                    self.config
                        .runtime_root
                        .join("executions")
                        .join(&execution_id)
                });
            admit_plan_artifacts(
                &plan,
                SandboxRoots {
                    runtime_root: attempt_root.clone(),
                    cache_root: self.config.cache_root.clone(),
                    fake_device_root: attempt_root.join("simulated-device"),
                    read_only_roots: read_only_roots(&plan),
                },
            )?;

            let mutation_lease = setup_location_lease_context
                .map(|context| self.setup_location_leases.activate(context))
                .transpose()?;

            let cancel_requested = Arc::new(AtomicBool::new(false));
            state.next_execution_id = prospective_number;
            let report = initial_report(&execution_id, &plan, &actual_digest, mode, target.clone());
            let mut record = ExecutionRecord {
                report: report.clone(),
                events: Vec::new(),
                cancel_requested: Arc::clone(&cancel_requested),
            };
            append_event(
                &mut record,
                "execution_started",
                None,
                None,
                None,
                Some("running".to_string()),
                None,
                Some(if mode == ExecutionMode::DryRun {
                    "Simulated dry run started; no real-device verification is performed."
                        .to_string()
                } else {
                    "Execution started.".to_string()
                }),
                None,
            );
            let report = record.report.clone();
            state.records.insert(execution_id.clone(), record);
            let slot_lease = acquire_execution_slot_locked(&self.state, &mut state, &execution_id);
            (
                execution_id,
                report,
                cancel_requested,
                slot_lease,
                mutation_lease,
                attempt_root,
            )
        };

        let lease_registry = self.setup_location_leases.clone();
        let lease_context = mutation_lease.as_ref().map(|lease| lease.context().clone());
        let state = Arc::clone(&self.state);
        let config = self.config.clone();
        let restricted_execution = self.restrict_privileged_execution();
        let worker_execution_id = execution_id.clone();
        std::thread::spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                execute_attempt(
                    &state,
                    &worker_execution_id,
                    &plan,
                    mode,
                    target,
                    config,
                    attempt_root,
                    cancel_requested,
                    mutation_lease,
                    restricted_execution,
                    operation_fence,
                )
            }));
            if let Some(context) = lease_context.as_ref() {
                // The execution has returned or unwound, so no copy operation can still hold a permit.
                // A poisoned registry remains fail-closed for subsequent lease admission and revocation.
                let _ = lease_registry.retire_attempt(context);
            }
            match outcome {
                Ok(result) => finish_attempt(&state, &worker_execution_id, result),
                Err(_) => finish_panicked(&state, &worker_execution_id),
            }
            drop(slot_lease);
        });

        Ok(json!({ "execution": report }))
    }

    pub(crate) fn get(&self, execution_id: &str) -> Result<Value, ApiError> {
        let state = lock(&self.state);
        let record = state
            .records
            .get(execution_id)
            .ok_or_else(|| unknown_execution(execution_id))?;
        Ok(json!({ "execution": record.report }))
    }

    pub(crate) fn events(
        &self,
        execution_id: &str,
        after_sequence: u64,
    ) -> Result<Value, ApiError> {
        let state = lock(&self.state);
        let record = state
            .records
            .get(execution_id)
            .ok_or_else(|| unknown_execution(execution_id))?;
        let events = record
            .events
            .iter()
            .filter(|event| event.sequence > after_sequence)
            .collect::<Vec<_>>();
        Ok(json!({
            "executionId": execution_id,
            "events": events,
            "latestSequence": record.report.latest_sequence,
            "terminal": record.report.status != ExecutionStatus::Running,
        }))
    }

    pub(crate) fn cancel(&self, execution_id: &str) -> Result<Value, ApiError> {
        let mut state = lock(&self.state);
        let record = state
            .records
            .get_mut(execution_id)
            .ok_or_else(|| unknown_execution(execution_id))?;
        if record.report.status != ExecutionStatus::Running {
            return Ok(json!({
                "executionId": execution_id,
                "accepted": false,
                "status": record.report.status,
            }));
        }
        record.cancel_requested.store(true, Ordering::Release);
        append_event(
            record,
            "cancel_requested",
            None,
            None,
            None,
            Some("running".to_string()),
            None,
            Some("Cancellation will be observed after the current atomic operation.".to_string()),
            None,
        );
        Ok(json!({
            "executionId": execution_id,
            "accepted": true,
            "status": "running",
        }))
    }

    /// Inspect and bind copy sources and selected destinations before producing
    /// the digest and review shown to a user. Execution later revalidates these
    /// same immutable snapshots before mutating the selected directory.
    pub(crate) fn prepare_review_plan(
        &self,
        plan: ExecutionPlan,
        mode: ExecutionMode,
        supplied_target: Option<TargetDeviceBinding>,
    ) -> Result<ExecutionPlan, ApiError> {
        self.prepare_review_plan_with_storage_targets(plan, mode, supplied_target, Vec::new())
    }

    /// Prepare a reviewed plan with trusted Setup Location bindings active in
    /// its typed Recipe destination inputs.
    pub(crate) fn prepare_review_plan_with_storage_targets(
        &self,
        plan: ExecutionPlan,
        mode: ExecutionMode,
        supplied_target: Option<TargetDeviceBinding>,
        storage_targets: Vec<StorageTargetBinding>,
    ) -> Result<ExecutionPlan, ApiError> {
        self.prepare_review_plan_with_device_factory(
            plan,
            mode,
            supplied_target,
            &storage_targets,
            crate::executor::adb::RealAdbDevice::new,
            false,
        )
        .map(|(plan, ..)| plan)
    }

    /// Prepare a copy review and retain its one-shot dry-run sandbox binding.
    pub(crate) fn prepare_review_plan_with_storage_targets_and_authority(
        &self,
        plan: ExecutionPlan,
        mode: ExecutionMode,
        supplied_target: Option<TargetDeviceBinding>,
        storage_targets: Vec<StorageTargetBinding>,
    ) -> Result<
        (
            ExecutionPlan,
            Option<String>,
            Option<SetupLocationReviewSource>,
        ),
        ApiError,
    > {
        self.prepare_review_plan_with_device_factory(
            plan,
            mode,
            supplied_target,
            &storage_targets,
            crate::executor::adb::RealAdbDevice::new,
            true,
        )
    }

    /// Run shared copy-review preparation with an explicitly selected real-device constructor.
    ///
    /// Both production and controlled-AVD review preparation use this path so source resolution,
    /// planning, snapshot capture, and root-authority checks stay identical.
    fn prepare_review_plan_with_device_factory<F>(
        &self,
        mut plan: ExecutionPlan,
        mode: ExecutionMode,
        supplied_target: Option<TargetDeviceBinding>,
        storage_targets: &[StorageTargetBinding],
        real_device_factory: F,
        retain_dry_run_authority: bool,
    ) -> Result<
        (
            ExecutionPlan,
            Option<String>,
            Option<SetupLocationReviewSource>,
        ),
        ApiError,
    >
    where
        F: FnOnce(String, Option<String>) -> crate::executor::adb::RealAdbDevice,
    {
        let restricted = self.restrict_privileged_execution();
        let requires_copy_preparation =
            crate::executor::plan_requires_copy_commit_preparation(&plan);
        if restricted {
            crate::executor::validate_restricted_execution_plan(&plan).map_err(|message| {
                ApiError::new(
                    ApiErrorCode::InvalidExecutionPlan,
                    format!("Restricted execution review failed: {message}"),
                    json!({ "field": "plan" }),
                )
            })?;
        }
        if !requires_copy_preparation && !restricted {
            return Ok((plan, None, None));
        }

        if requires_copy_preparation {
            crate::executor::validate_supported_copy_plan(&plan).map_err(|message| {
                ApiError::new(
                    ApiErrorCode::InvalidExecutionPlan,
                    format!("Copy review preparation failed: {message}"),
                    json!({ "field": "plan" }),
                )
            })?;
        }

        let target = preflight_target(&plan, mode, supplied_target, &self.config.adb_path)?;
        if mode == ExecutionMode::Real
            && target.is_none()
            && (requires_copy_preparation || restricted)
        {
            return Err(ApiError::new(
                ApiErrorCode::InvalidExecutionPlan,
                "A selected device is required to prepare this real execution review.",
                json!({ "field": "targetDevice" }),
            ));
        }

        let mut sandbox_root = None;
        let mut setup_review_source = None;
        if requires_copy_preparation {
            let requires_retroarch_config_create =
                crate::executor::plan_requires_retroarch_config_write(&plan);
            let (review_id, review_root, fake_device_root) = if mode == ExecutionMode::DryRun
                && requires_retroarch_config_create
            {
                let review_root_parent = self.config.runtime_root.join("copy-review-preparation");
                std::fs::create_dir_all(&review_root_parent).map_err(|error| {
                    ApiError::new(
                        ApiErrorCode::InvalidExecutionPlan,
                        format!("Copy review filesystem could not be prepared: {error}"),
                        json!({ "field": "plan" }),
                    )
                })?;
                let (review_id, review_root) = loop {
                    let review_id = next_execution_review_authority_id(None);
                    let review_root = review_root_parent.join(&review_id);
                    match std::fs::create_dir(&review_root) {
                        Ok(()) => break (review_id, review_root),
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                        Err(error) => {
                            return Err(ApiError::new(
                                ApiErrorCode::InvalidExecutionPlan,
                                format!("Copy review filesystem could not be prepared: {error}"),
                                json!({ "field": "plan" }),
                            ));
                        }
                    }
                };
                let fake_device_root = review_root.join("simulated-device");
                std::fs::create_dir(&fake_device_root).map_err(|error| {
                    ApiError::new(
                        ApiErrorCode::InvalidExecutionPlan,
                        format!("Copy review filesystem could not be prepared: {error}"),
                        json!({ "field": "plan" }),
                    )
                })?;
                (Some(review_id), review_root, fake_device_root)
            } else {
                let review_root = self.config.runtime_root.join("copy-review-preparation");
                let fake_device_root = review_root.join("simulated-device");
                std::fs::create_dir_all(&fake_device_root).map_err(|error| {
                    ApiError::new(
                        ApiErrorCode::InvalidExecutionPlan,
                        format!("Copy review filesystem could not be prepared: {error}"),
                        json!({ "field": "plan" }),
                    )
                })?;
                (None, review_root, fake_device_root)
            };
            let read_only_roots = read_only_roots(&plan);
            let preparation = match mode {
                ExecutionMode::DryRun => {
                    let adapters = ExecutorAdapters::<FakeDryRunDevice>::with_sandbox_roots(
                        review_root.clone(),
                        self.config.cache_root.clone(),
                        fake_device_root.clone(),
                        read_only_roots,
                    );
                    prepare_copy_commit_snapshots(&mut plan, adapters, storage_targets)
                }
                ExecutionMode::Real => {
                    let serial = target.as_ref().map(|binding| binding.serial.clone());
                    let mut device = real_device_factory(self.config.adb_path.clone(), serial);
                    device.configure_restricted_execution(restricted);
                    let adapters = ExecutorAdapters::with_device_and_sandbox_roots(
                        device,
                        review_root.clone(),
                        self.config.cache_root.clone(),
                        fake_device_root.clone(),
                        read_only_roots,
                        true,
                    );
                    prepare_copy_commit_snapshots(&mut plan, adapters, storage_targets)
                }
            };
            preparation.map_err(|message| {
                ApiError::new(
                    ApiErrorCode::InvalidExecutionPlan,
                    format!("Copy review preparation failed: {message}"),
                    json!({ "field": "plan" }),
                )
            })?;
            if plan.copy_commit_snapshots.iter().any(|snapshot| {
                snapshot.destination_kind
                    == crate::executor::copy_commit::CopyCommitDestinationKind::SetupLocation
            }) {
                setup_review_source = Some(match mode {
                    ExecutionMode::DryRun => SetupLocationReviewSource::FakeDevice(
                        std::fs::canonicalize(&fake_device_root).map_err(|_| {
                            ApiError::new(
                                ApiErrorCode::InvalidExecutionPlan,
                                "The dry-run review sandbox could not be resolved.",
                                json!({ "field": "review" }),
                            )
                        })?,
                    ),
                    ExecutionMode::Real => SetupLocationReviewSource::Android,
                });
            }
            if retain_dry_run_authority && mode == ExecutionMode::DryRun {
                sandbox_root = Some(review_root);
            }
            let _ = review_id;
        }

        let retain_review_authority = restricted
            || (retain_dry_run_authority
                && mode == ExecutionMode::DryRun
                && crate::executor::plan_requires_retroarch_config_write(&plan));
        let review_authority_id = if retain_review_authority {
            let plan_digest = crate::plan_digest::execution_plan_digest(&plan).map_err(|_| {
                ApiError::new(
                    ApiErrorCode::InvalidExecutionPlan,
                    "Prepared execution review could not be canonically hashed.",
                    json!({ "field": "plan" }),
                )
            })?;
            let mut state = lock(&self.state);
            let restricted_runtime_generation = if restricted {
                Some(
                    state
                        .runtime_generation
                        .ok_or_else(execution_review_authority_error)?,
                )
            } else {
                None
            };
            let authority_id = next_execution_review_authority_id(restricted_runtime_generation);
            while state.pending_execution_review_authorities.len()
                >= MAX_PENDING_EXECUTION_REVIEW_AUTHORITIES
            {
                let Some(expired) = state.execution_review_authority_order.pop_front() else {
                    break;
                };
                state.pending_execution_review_authorities.remove(&expired);
            }
            state.pending_execution_review_authorities.insert(
                authority_id.clone(),
                PreparedExecutionReviewAuthority {
                    plan_digest,
                    mode,
                    target,
                    sandbox_root,
                    restricted_runtime_generation,
                },
            );
            state
                .execution_review_authority_order
                .push_back(authority_id.clone());
            Some(authority_id)
        } else {
            None
        };
        Ok((plan, review_authority_id, setup_review_source))
    }

    /// Launch the single app proven eligible by a retained successful real execution.
    ///
    /// The execution remains reusable because one-shot authority belongs to the
    /// Tauri opaque-action store. This operation rederives eligibility on every
    /// invocation and never accepts package, activity, serial, path, or command
    /// input from its caller.
    pub(crate) fn launch_app(&self, execution_id: &str) -> Result<Value, ApiError> {
        let (plan, retained_target, package_name, activity) = {
            let state = lock(&self.state);
            let record = state
                .records
                .get(execution_id)
                .ok_or_else(|| unknown_execution(execution_id))?;
            let (package_name, activity) = eligible_launch_candidate(&record.report)?;
            (
                record.report.reviewed_plan.clone(),
                record.report.target_device.clone(),
                package_name,
                activity,
            )
        };

        let target = preflight_target(
            &plan,
            ExecutionMode::Real,
            retained_target,
            &self.config.adb_path,
        )?
        .ok_or_else(|| {
            ApiError::new(
                ApiErrorCode::LaunchUnavailable,
                "The retained execution no longer has an eligible launch target.",
                json!({}),
            )
        })?;
        let mut device = RealAdbDevice::new(&self.config.adb_path, Some(target.serial));
        launch_app_with_policy(
            &mut device,
            self.restrict_privileged_execution(),
            &package_name,
            activity.as_deref(),
        )
        .map_err(|_| {
            ApiError::new(
                ApiErrorCode::LaunchFailed,
                "The configured app could not be launched.",
                json!({}),
            )
        })?;
        Ok(json!({ "launched": true }))
    }
}

fn launch_app_with_policy<E: crate::executor::adb::AdbCommandExecutor>(
    device: &mut RealAdbDevice<E>,
    restricted_execution: bool,
    package_name: &str,
    activity: Option<&str>,
) -> Result<(), String> {
    device.configure_restricted_execution(restricted_execution);
    device.launch_app(package_name, activity)
}

fn eligible_launch_candidate(
    report: &ExecutionReport,
) -> Result<(String, Option<String>), ApiError> {
    if report.mode != ExecutionMode::Real
        || !matches!(
            report.status,
            ExecutionStatus::Succeeded | ExecutionStatus::SucceededWithWarnings
        )
    {
        return Err(ApiError::new(
            ApiErrorCode::LaunchUnavailable,
            "This execution is not eligible to launch an app.",
            json!({}),
        ));
    }

    let succeeded_steps = report
        .recipes
        .iter()
        .flat_map(|recipe| recipe.steps.iter())
        .filter(|step| step.status == StepExecutionStatus::Succeeded)
        .map(|step| step.step_id.as_str())
        .collect::<BTreeSet<_>>();
    let mut candidates = BTreeSet::new();
    for step in &report.reviewed_plan.steps {
        if step.type_name != "launch_app" || !succeeded_steps.contains(step.id.as_str()) {
            continue;
        }
        if step.app_id.is_none() {
            continue;
        }
        let candidate =
            crate::planner::validated_plan_lifecycle_target(&report.reviewed_plan, step).map_err(
                |reason| {
                    ApiError::new(
                        ApiErrorCode::LaunchUnavailable,
                        "The retained app launch does not match its reviewed App snapshot.",
                        json!({ "reason": reason }),
                    )
                },
            )?;
        candidates.insert(candidate);
    }

    if candidates.len() != 1 {
        return Err(ApiError::new(
            ApiErrorCode::LaunchUnavailable,
            "The retained execution does not establish exactly one safe launch candidate.",
            json!({}),
        ));
    }
    Ok(candidates.into_iter().next().expect("one candidate"))
}

/// Admit every retained artifact while the caller holds the execution-state
/// lock. This helper performs only bounded local metadata/readability checks,
/// direct-URL parsing, and static release-policy validation; it must never
/// acquire execution state or perform network or filesystem mutation.
fn admit_plan_artifacts(plan: &ExecutionPlan, sandbox: SandboxRoots) -> Result<(), ApiError> {
    if let Err(artifact_code) = crate::planner::validate_execution_plan_local_input_bindings(plan) {
        return Err(ApiError::new(
            ApiErrorCode::ExecutionStartFailed,
            "Execution artifacts are not ready.",
            json!({
                "code": "artifact_not_ready",
                "artifactCode": artifact_code,
            }),
        ));
    }
    let resolver = ArtifactResolver::new(&sandbox);
    for artifact in &plan.artifacts {
        if validate_artifact_provenance(plan, artifact).is_err() {
            return Err(ApiError::new(
                ApiErrorCode::ExecutionStartFailed,
                "Execution artifacts are not ready.",
                json!({
                    "code": "artifact_not_ready",
                    "artifactCode": "app_artifact_provenance_invalid",
                }),
            ));
        }
        let admission_error = match &artifact.source {
            ExecutionArtifactSource::RemoteFile { url } => resolver
                .admit(ArtifactResolveRequest {
                    artifact_id: &artifact.id,
                    type_name: &artifact.type_name,
                    url,
                    cache_mode: &artifact.cache,
                })
                .err()
                .map(|error| error.code()),
            ExecutionArtifactSource::DirectUrl { url, sha256 } => resolver
                .admit_direct_url(
                    ArtifactResolveRequest {
                        artifact_id: &artifact.id,
                        type_name: &artifact.type_name,
                        url,
                        cache_mode: &artifact.cache,
                    },
                    sha256.as_deref(),
                )
                .err()
                .map(|error| error.code()),
            ExecutionArtifactSource::LocalInput { input_id } => {
                match crate::planner::validated_local_input_path(plan, input_id) {
                    Ok(path) => resolver
                        .admit_local_input(&artifact.type_name, &artifact.cache, Path::new(path))
                        .err()
                        .map(|error| error.code()),
                    Err(_) => Some("app_artifact_input_binding_invalid"),
                }
            }
            ExecutionArtifactSource::RemoteRelease {
                provider,
                service_origin,
                repository,
                asset_pattern,
                invert_asset_pattern,
                ..
            } => {
                let provenance = artifact
                    .app_provenance
                    .as_ref()
                    .expect("release provenance was validated above");
                if crate::remote_release_resolver::validate_remote_release_policy(
                    provider,
                    service_origin,
                    repository,
                    &provenance.kind,
                    asset_pattern.as_deref(),
                    *invert_asset_pattern,
                )
                .is_err()
                {
                    Some("remote_release_policy_invalid")
                } else {
                    resolver
                        .admit_late_bound(&artifact.type_name, &artifact.cache)
                        .err()
                        .map(|error| error.code())
                }
            }
        };
        if let Some(artifact_code) = admission_error {
            return Err(ApiError::new(
                ApiErrorCode::ExecutionStartFailed,
                "Execution artifacts are not ready.",
                json!({
                    "code": "artifact_not_ready",
                    "artifactCode": artifact_code,
                }),
            ));
        }
    }
    Ok(())
}

fn validate_artifact_provenance(
    plan: &ExecutionPlan,
    artifact: &crate::planner::ExecutionArtifact,
) -> Result<(), ()> {
    match &artifact.source {
        ExecutionArtifactSource::RemoteFile { .. } => {
            if artifact.app_provenance.is_none() {
                Ok(())
            } else {
                Err(())
            }
        }
        ExecutionArtifactSource::DirectUrl { .. }
        | ExecutionArtifactSource::LocalInput { .. }
        | ExecutionArtifactSource::RemoteRelease { .. } => {
            let provenance = artifact.app_provenance.as_ref().ok_or(())?;
            if artifact.type_name != "remote_file"
                || !crate::authored_models::is_valid_identifier(&provenance.app_id)
                || !crate::authored_models::is_valid_identifier(&provenance.artifact_id)
                || !matches!(provenance.kind.as_str(), "apk" | "file")
                || plan
                    .apps
                    .iter()
                    .filter(|app| app.id == provenance.app_id)
                    .count()
                    != 1
            {
                return Err(());
            }
            if plan.artifacts.iter().any(|other| {
                other
                    .app_provenance
                    .as_ref()
                    .is_some_and(|other_provenance| {
                        other_provenance.app_id == provenance.app_id
                            && other_provenance.artifact_id == provenance.artifact_id
                            && other_provenance.kind != provenance.kind
                    })
            }) {
                return Err(());
            }
            Ok(())
        }
    }
}

fn preflight_target(
    plan: &ExecutionPlan,
    mode: ExecutionMode,
    supplied: Option<TargetDeviceBinding>,
    adb_path: &str,
) -> Result<Option<TargetDeviceBinding>, ApiError> {
    #[cfg(test)]
    if plan.id == "__test_execution_transport_failure__" && mode == ExecutionMode::Real {
        return Ok(supplied.or_else(|| plan.target_device.clone()));
    }
    let reviewed = plan.target_device.as_ref();
    if let (Some(reviewed), Some(supplied)) = (reviewed, supplied.as_ref()) {
        reject_target_mismatch(reviewed, supplied)?;
    }
    if mode == ExecutionMode::DryRun {
        return Ok(supplied.or_else(|| reviewed.cloned()));
    }
    let reviewed = reviewed.ok_or_else(|| {
        ApiError::new(
            ApiErrorCode::InvalidExecutionPlan,
            "Real execution requires reviewed target-device binding data.",
            json!({ "field": "plan.target_device" }),
        )
    })?;
    let serial = supplied
        .as_ref()
        .map(|target| target.serial.clone())
        .unwrap_or_else(|| reviewed.serial.clone());
    let facts = AdbDeviceProbe {
        config: AdbProbeConfig {
            adb_path: adb_path.to_string(),
            serial: Some(serial.clone()),
        },
        runner: ProcessCommandRunner,
    }
    .detect()
    .map_err(|_| {
        ApiError::new(
            ApiErrorCode::ExecutionStartFailed,
            "Target-device preflight could not read stable ADB facts.",
            json!({ "code": "target_device_probe_failed" }),
        )
    })?;
    let actual = TargetDeviceBinding {
        serial,
        manufacturer: facts.manufacturer,
        model: facts.model,
        android_api_level: facts.android_api_level,
    };
    reject_target_mismatch(reviewed, &actual)?;
    Ok(Some(actual))
}

fn reject_target_mismatch(
    reviewed: &TargetDeviceBinding,
    actual: &TargetDeviceBinding,
) -> Result<(), ApiError> {
    if let Some(field) = crate::planner::target_mismatch_field(reviewed, actual) {
        return Err(ApiError::new(
            ApiErrorCode::TargetDeviceMismatch,
            "Target device does not match the reviewed plan.",
            json!({ "field": field }),
        ));
    }
    Ok(())
}

fn initial_report(
    execution_id: &str,
    plan: &ExecutionPlan,
    digest: &str,
    mode: ExecutionMode,
    target: Option<TargetDeviceBinding>,
) -> ExecutionReport {
    let (redacted_plan, was_redacted, source_urls_redacted) = redacted_report_plan(plan);
    let mut recipes = plan
        .recipes
        .iter()
        .map(|recipe| ExecutionRecipeReport {
            recipe_id: recipe.id.clone(),
            name: recipe.name.clone(),
            description: recipe.description.clone(),
            status: RecipeExecutionStatus::Pending,
            steps: Vec::new(),
        })
        .collect::<Vec<_>>();
    for step in &plan.steps {
        let index = recipes
            .iter()
            .position(|recipe| recipe.recipe_id == step.recipe_ref)
            .unwrap_or_else(|| {
                recipes.push(ExecutionRecipeReport {
                    recipe_id: step.recipe_ref.clone(),
                    name: step.recipe_ref.clone(),
                    description: None,
                    status: RecipeExecutionStatus::Pending,
                    steps: Vec::new(),
                });
                recipes.len() - 1
            });
        recipes[index].steps.push(ExecutionStepReport {
            step_id: step.id.clone(),
            recipe_id: step.recipe_ref.clone(),
            name: step.name.clone(),
            note: crate::planner::normalized_plan_step_note(
                Some(&step.note),
                &step.name,
                &step.type_name,
                &step.id,
            ),
            status: StepExecutionStatus::Pending,
            message: None,
            outputs: OrderedMap::new(),
        });
    }
    ExecutionReport {
        execution_id: execution_id.to_string(),
        plan_id: plan.id.clone(),
        plan_digest: digest.to_string(),
        reviewed_plan: plan.clone(),
        public_reviewed_plan: (!was_redacted).then(|| plan.clone()),
        redacted_reviewed_plan: was_redacted.then_some(redacted_plan),
        reviewed_plan_source_urls_redacted: source_urls_redacted.then_some(true),
        mode,
        simulated: mode == ExecutionMode::DryRun,
        verification_scope: if mode == ExecutionMode::DryRun {
            "simulated_only"
        } else {
            "real_device"
        },
        target_device: target,
        status: ExecutionStatus::Running,
        started_at: now(),
        finished_at: None,
        latest_sequence: 0,
        recipes,
        resolved_releases: Vec::new(),
        resolved_artifacts: Vec::new(),
        warnings: Vec::new(),
        errors: Vec::new(),
    }
}

fn redacted_report_plan(plan: &ExecutionPlan) -> (ExecutionPlan, bool, bool) {
    let mut redacted_plan = plan.clone();
    let mut redacted = false;
    let mut source_urls_redacted = false;
    let resolved_input_keys = plan
        .resolved_inputs
        .iter()
        .map(|input| input.key.as_str())
        .collect::<HashSet<_>>();
    let sensitive_input_keys = plan
        .resolved_inputs
        .iter()
        .filter(|input| input.sensitive)
        .map(|input| input.key.as_str())
        .collect::<HashSet<_>>();
    for input in &mut redacted_plan.resolved_inputs {
        if let Some(value) = &mut input.value {
            redacted |= redact_consumer_input_value(
                value,
                input.sensitive,
                is_host_path_input_type(&input.type_name),
            );
        }
        if input.sensitive && input.selected_enum_label.take().is_some() {
            redacted = true;
        }
    }
    for input in &mut redacted_plan.inputs {
        let sensitivity_missing = !resolved_input_keys.contains(input.id.as_str());
        let sensitive = sensitivity_missing || sensitive_input_keys.contains(input.id.as_str());
        let host_path = input.value.location.as_deref() == Some("host")
            && is_host_path_input_type(&input.value.type_name);
        redacted |= redact_consumer_input_value(&mut input.value.value, sensitive, host_path);
        if sensitive && input.value.location.take().is_some() {
            redacted = true;
        }
    }
    for step in &mut redacted_plan.steps {
        if crate::executor::retroarch_config_write_artifact_for_review(step).is_none() {
            continue;
        }
        if let Some(crate::planner::ExecutionParamValue::Literal { value }) =
            step.params.get_mut("source")
        {
            *value = json!({
                "type": "configuration_artifact",
                "redacted": true,
            });
            redacted = true;
        }
        if let Some(crate::planner::ExecutionParamValue::Literal { value }) =
            step.params.get_mut("dest")
        {
            *value = json!("[redacted app target]");
            redacted = true;
        }
    }
    for artifact in &mut redacted_plan.artifacts {
        let crate::planner::ExecutionArtifactSource::DirectUrl { url, .. } = &mut artifact.source
        else {
            continue;
        };
        let Ok(mut parsed) = url::Url::parse(url) else {
            *url = "<redacted-invalid-url>".to_string();
            redacted = true;
            source_urls_redacted = true;
            continue;
        };
        let has_credentials = !parsed.username().is_empty() || parsed.password().is_some();
        if parsed.query().is_some() || parsed.fragment().is_some() || has_credentials {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.set_query(None);
            parsed.set_fragment(None);
            *url = parsed.to_string();
            redacted = true;
            source_urls_redacted = true;
        }
    }
    (redacted_plan, redacted, source_urls_redacted)
}

fn is_host_path_input_type(type_name: &str) -> bool {
    matches!(
        type_name,
        "file" | "directory" | "file_path" | "directory_path" | "path" | "path_list"
    )
}

fn redact_consumer_input_value(value: &mut Value, sensitive: bool, host_path: bool) -> bool {
    if sensitive {
        *value = json!("[redacted]");
        true
    } else if host_path {
        redact_host_path_value(value)
    } else {
        false
    }
}

fn redact_host_path_value(value: &mut Value) -> bool {
    match value {
        Value::String(path) if path != "[redacted]" => {
            *value = json!("[redacted]");
            true
        }
        Value::Array(values) => {
            let mut redacted = false;
            for value in values {
                redacted |= redact_host_path_value(value);
            }
            redacted
        }
        Value::Object(values) => {
            let mut redacted = false;
            for value in values.values_mut() {
                redacted |= redact_host_path_value(value);
            }
            redacted
        }
        Value::String(_) | Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

fn execute_attempt(
    state: &Arc<Mutex<ExecutionState>>,
    execution_id: &str,
    plan: &ExecutionPlan,
    mode: ExecutionMode,
    target: Option<TargetDeviceBinding>,
    config: SidecarRuntimeConfig,
    attempt_root: PathBuf,
    cancel_requested: Arc<AtomicBool>,
    mutation_lease: Option<Arc<SetupLocationMutationLease>>,
    restricted_execution: bool,
    operation_fence: Option<crate::operation_fence::OperationFenceBinding>,
) -> ExecutionRunResult {
    #[cfg(test)]
    if plan.id == "__test_execution_worker_panics__" {
        panic!("injected execution worker panic");
    }
    let fake_device_root = attempt_root.join("simulated-device");
    let read_only_roots = read_only_roots(plan);
    match mode {
        ExecutionMode::DryRun => {
            #[cfg(test)]
            if plan.id == "__test_execution_can_cancel__" {
                return run_with_device(
                    state,
                    execution_id,
                    plan,
                    ExecutorAdapters::with_device_and_sandbox_roots(
                        FakeDryRunDevice::default(),
                        attempt_root,
                        config.cache_root,
                        fake_device_root,
                        read_only_roots,
                        true,
                    ),
                    cancel_requested,
                    None,
                    None,
                );
            }
            run_with_device(
                state,
                execution_id,
                plan,
                ExecutorAdapters::<FakeDryRunDevice>::with_sandbox_roots(
                    attempt_root,
                    config.cache_root,
                    fake_device_root,
                    read_only_roots,
                ),
                cancel_requested,
                None,
                None,
            )
        }
        ExecutionMode::Real => {
            let serial = target.map(|target| target.serial);
            #[cfg(test)]
            if plan.id == "__test_execution_transport_failure__" {
                let mut command_executor = FakeAdbCommandExecutor::default();
                for _ in 0..2 {
                    push_test_identity_sample(&mut command_executor, "a1b2");
                }
                command_executor.push_completed(0, "", "");
                for _ in 0..2 {
                    push_test_identity_sample(&mut command_executor, "a1b2");
                }
                for _ in 0..2 {
                    push_test_identity_sample(&mut command_executor, "a1b2");
                }
                command_executor.push_completed(1, "", "error: device offline");
                let mut device = RealAdbDevice::with_executor(
                    config.adb_path.clone(),
                    serial.as_deref(),
                    command_executor,
                );
                device.configure_restricted_execution(restricted_execution);
                return run_with_device(
                    state,
                    execution_id,
                    plan,
                    ExecutorAdapters::with_device_and_sandbox_roots(
                        device,
                        attempt_root,
                        config.cache_root,
                        fake_device_root,
                        read_only_roots,
                        true,
                    ),
                    cancel_requested,
                    mutation_lease.clone(),
                    operation_fence.clone(),
                );
            }
            let mut device = RealAdbDevice::new(config.adb_path, serial);
            device.configure_restricted_execution(restricted_execution);
            run_with_device(
                state,
                execution_id,
                plan,
                ExecutorAdapters::with_device_and_sandbox_roots(
                    device,
                    attempt_root,
                    config.cache_root,
                    fake_device_root,
                    read_only_roots,
                    true,
                ),
                cancel_requested,
                mutation_lease,
                operation_fence,
            )
        }
    }
}

#[cfg(test)]
fn push_test_identity_sample(executor: &mut FakeAdbCommandExecutor, android_id: &str) {
    executor.push_completed(
        0,
        "[ro.product.manufacturer]: [Example]\n\
[ro.product.brand]: [Example]\n\
[ro.product.model]: [Example]\n\
[ro.product.name]: [example]\n\
[ro.product.device]: [example]\n\
[ro.product.board]: [board]\n\
[ro.hardware]: [hardware]\n\
[ro.build.version.sdk]: [35]\n\
[ro.product.cpu.abilist]: [arm64-v8a]\n\
[ro.build.fingerprint]: [example/example/example:13/TQ1A:user/release-keys]\n",
        "",
    );
    executor.push_completed(0, &format!("{android_id}\n"), "");
}

fn prepare_copy_commit_snapshots<D: ExecutorDevice>(
    plan: &mut ExecutionPlan,
    adapters: ExecutorAdapters<D>,
    storage_targets: &[StorageTargetBinding],
) -> Result<(), String> {
    ExecutorRunner::new(adapters)
        .prepare_copy_commit_snapshots_with_storage_targets(plan, storage_targets)
}

fn run_with_device<D: ExecutorDevice>(
    state: &Arc<Mutex<ExecutionState>>,
    execution_id: &str,
    plan: &ExecutionPlan,
    adapters: ExecutorAdapters<D>,
    cancel_requested: Arc<AtomicBool>,
    mutation_lease: Option<Arc<SetupLocationMutationLease>>,
    operation_fence: Option<crate::operation_fence::OperationFenceBinding>,
) -> ExecutionRunResult {
    let mut runner = ExecutorRunner::new_with_setup_location_lease(adapters, mutation_lease);
    runner.set_operation_fence(operation_fence);
    runner.run_with_progress_and_cancel(
        plan,
        |event| record_progress(state, execution_id, event),
        || cancel_requested.load(Ordering::Acquire),
    )
}

fn record_progress(
    state: &Arc<Mutex<ExecutionState>>,
    execution_id: &str,
    event: ExecutionProgressEvent,
) {
    let mut state = lock(state);
    let Some(record) = state.records.get_mut(execution_id) else {
        return;
    };
    let status = match (event.phase.clone(), event.status.clone()) {
        (ProgressPhase::Finished, Some(ProgressStatus::Succeeded)) => {
            StepExecutionStatus::Succeeded
        }
        (ProgressPhase::Finished, Some(ProgressStatus::Skipped)) => StepExecutionStatus::Skipped,
        (ProgressPhase::Finished, Some(ProgressStatus::Blocked)) => StepExecutionStatus::Blocked,
        (ProgressPhase::Finished, Some(ProgressStatus::Failed)) => StepExecutionStatus::Failed,
        (ProgressPhase::Finished, Some(ProgressStatus::Cancelled)) => {
            StepExecutionStatus::Cancelled
        }
        _ => StepExecutionStatus::Running,
    };
    if let Some(step) = find_step_mut(&mut record.report, &event.step_id) {
        step.status = status;
        step.message = event.message.clone();
    }
    refresh_recipe_statuses(&mut record.report);
    append_event(
        record,
        "step_progress",
        Some(event.recipe_ref),
        Some(event.step_id),
        Some(enum_json(&event.phase)),
        event.status.as_ref().map(enum_json),
        Some(event.note),
        event.message,
        None,
    );
}

fn copy_commit_report_confirms_quiescent_no_change(
    step_record: &crate::executor::StepRunRecord,
) -> bool {
    if step_record
        .failure_kind
        .is_some_and(|kind| kind.may_have_unconfirmed_remote_completion())
    {
        return false;
    }

    let Some(report) = step_record
        .outputs
        .get("copy_commit_report")
        .map(|output| &output.value)
    else {
        return false;
    };

    report.get("succeeded").and_then(Value::as_bool) == Some(false)
        && report.get("outcome").and_then(Value::as_str) == Some("noChange")
        && report
            .get("destinationMutationAttempted")
            .and_then(Value::as_bool)
            == Some(false)
        && report
            .get("stagingCleanupError")
            .map(Value::is_null)
            .unwrap_or(true)
}

fn finish_attempt(
    state: &Arc<Mutex<ExecutionState>>,
    execution_id: &str,
    result: ExecutionRunResult,
) {
    let mut state = lock(state);
    let Some(record) = state.records.get_mut(execution_id) else {
        return;
    };
    record.report.resolved_releases = result.resolved_releases.clone();
    record.report.resolved_artifacts = result.resolved_artifacts.clone();
    let uncertain_remote_failure = (record.report.mode == ExecutionMode::Real)
        .then(|| {
            result.steps.iter().find(|step_record| {
                step_record.status == StepRunStatus::Failed
                    && !copy_commit_report_confirms_quiescent_no_change(step_record)
                    && step_record
                        .failure_kind
                        .is_some_and(|kind| kind.may_have_unconfirmed_remote_completion())
            })
        })
        .flatten();
    for step_record in &result.steps {
        let recipe_id = record
            .report
            .recipes
            .iter()
            .flat_map(|recipe| recipe.steps.iter())
            .find(|step| step.step_id == step_record.step_id)
            .map(|step| step.recipe_id.clone());
        if let Some(step) = find_step_mut(&mut record.report, &step_record.step_id) {
            step.outputs = step_record.outputs.clone();
        }
        match step_record.status {
            StepRunStatus::Failed | StepRunStatus::Blocked => {
                record.report.errors.push(ExecutionIssue {
                    code: issue_code(
                        step_record.status.clone(),
                        step_record.message.as_deref(),
                        step_record.failure_kind,
                    ),
                    message: step_record
                        .message
                        .clone()
                        .unwrap_or_else(|| "Required execution work did not complete.".to_string()),
                    recipe_id,
                    step_id: Some(step_record.step_id.clone()),
                });
            }
            StepRunStatus::Executed => {
                collect_permission_warnings(
                    &mut record.report,
                    recipe_id.clone(),
                    &step_record.step_id,
                    &step_record.outputs,
                );
                collect_copy_staging_cleanup_warning(
                    &mut record.report,
                    recipe_id,
                    &step_record.step_id,
                    &step_record.outputs,
                );
            }
            StepRunStatus::Skipped | StepRunStatus::Cancelled => {}
        }
    }
    if let Some(step_record) = uncertain_remote_failure {
        let recipe_id = record
            .report
            .recipes
            .iter()
            .find(|recipe| {
                recipe
                    .steps
                    .iter()
                    .any(|step| step.step_id == step_record.step_id)
            })
            .map(|recipe| recipe.recipe_id.clone());
        record.report.errors.push(ExecutionIssue {
            code: "execution_operation_uncertain".to_string(),
            message: "EmuChef could not confirm that the remote device operation ended."
                .to_string(),
            recipe_id,
            step_id: Some(step_record.step_id.clone()),
        });
    }
    record.report.status = overall_status(&result, !record.report.warnings.is_empty());
    record.report.finished_at = Some(now());
    refresh_recipe_statuses(&mut record.report);
    apply_recipe_warning_statuses(&mut record.report);
    let status = enum_json(&record.report.status);
    append_event(
        record,
        "execution_completed",
        None,
        None,
        None,
        Some(status),
        None,
        Some(if record.report.simulated {
            "Simulated dry run completed; results do not establish real-device verification."
                .to_string()
        } else {
            "Execution completed.".to_string()
        }),
        None,
    );
}

fn finish_panicked(state: &Arc<Mutex<ExecutionState>>, execution_id: &str) {
    let mut state = lock(state);
    let Some(record) = state.records.get_mut(execution_id) else {
        return;
    };
    let issue = ExecutionIssue {
        code: "execution_worker_panicked".to_string(),
        message: "Execution worker terminated unexpectedly.".to_string(),
        recipe_id: None,
        step_id: None,
    };
    for step in record
        .report
        .recipes
        .iter_mut()
        .flat_map(|recipe| recipe.steps.iter_mut())
        .filter(|step| step.status == StepExecutionStatus::Running)
    {
        step.status = StepExecutionStatus::Failed;
        step.message = Some(
            "The execution worker stopped before this operation reported completion.".to_string(),
        );
    }
    record.report.status = ExecutionStatus::Failed;
    record.report.finished_at = Some(now());
    record.report.errors.push(issue.clone());
    if record.report.mode == ExecutionMode::Real {
        record.report.errors.push(ExecutionIssue {
            code: "execution_operation_uncertain".to_string(),
            message:
                "A real-device operation may still be active after the execution worker stopped."
                    .to_string(),
            recipe_id: None,
            step_id: None,
        });
    }
    refresh_recipe_statuses(&mut record.report);
    append_event(
        record,
        "execution_worker_panicked",
        None,
        None,
        None,
        Some("failed".to_string()),
        None,
        Some(issue.message.clone()),
        Some(issue),
    );
}

fn collect_permission_warnings(
    report: &mut ExecutionReport,
    recipe_id: Option<String>,
    step_id: &str,
    outputs: &OrderedMap<RuntimeValue>,
) {
    let actions = outputs
        .get("permission_results")
        .and_then(|value| value.value.get("actions"))
        .and_then(Value::as_array);
    for action in actions.into_iter().flatten() {
        if action.get("status").and_then(Value::as_str) == Some("failed") {
            let planned_action = action.get("permission_set").is_some();
            report.warnings.push(ExecutionIssue {
                code: if planned_action {
                    "permission_action_failed".to_string()
                } else {
                    "optional_permission_failed".to_string()
                },
                message: action
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or(if planned_action {
                        "A permission action failed under the warning policy."
                    } else {
                        "An optional permission action failed."
                    })
                    .to_string(),
                recipe_id: recipe_id.clone(),
                step_id: Some(step_id.to_string()),
            });
        }
    }
}

fn collect_copy_staging_cleanup_warning(
    report: &mut ExecutionReport,
    recipe_id: Option<String>,
    step_id: &str,
    outputs: &OrderedMap<RuntimeValue>,
) {
    let copy_report = outputs.get("copy_commit_report").map(|value| &value.value);
    let succeeded = copy_report
        .and_then(|value| value.get("succeeded"))
        .and_then(Value::as_bool)
        == Some(true);
    let cleanup_pending = copy_report
        .and_then(|value| value.get("stagingCleanupError"))
        .and_then(Value::as_str)
        .is_some_and(|message| !message.trim().is_empty());

    if succeeded && cleanup_pending {
        report.warnings.push(ExecutionIssue {
            code: "copy_staging_cleanup_pending".to_string(),
            message:
                "The copy completed successfully, but temporary staging cleanup is still pending."
                    .to_string(),
            recipe_id,
            step_id: Some(step_id.to_string()),
        });
    }
}

fn overall_status(result: &ExecutionRunResult, has_warnings: bool) -> ExecutionStatus {
    if result.cancelled {
        ExecutionStatus::Cancelled
    } else if !result.success {
        ExecutionStatus::Failed
    } else if has_warnings {
        ExecutionStatus::SucceededWithWarnings
    } else {
        ExecutionStatus::Succeeded
    }
}

fn issue_code(
    status: StepRunStatus,
    message: Option<&str>,
    failure_kind: Option<StepFailureKind>,
) -> String {
    if status == StepRunStatus::Blocked {
        return "dependency_blocked".to_string();
    }
    if failure_kind == Some(StepFailureKind::OperationTimedOut) {
        return "operation_timed_out".to_string();
    }
    match failure_kind {
        Some(StepFailureKind::DeviceOffline) => return "device_offline".to_string(),
        Some(StepFailureKind::DeviceUnauthorized) => return "device_unauthorized".to_string(),
        Some(StepFailureKind::DeviceDisconnected) => return "device_disconnected".to_string(),
        Some(StepFailureKind::AdbServerUnavailable) => return "adb_server_unavailable".to_string(),
        Some(StepFailureKind::DeviceIdentityChanged(_)) => {
            return "device_identity_changed".to_string()
        }
        Some(StepFailureKind::DeviceIdentityUnverified(_)) => {
            return "device_identity_unverified".to_string()
        }
        Some(StepFailureKind::RootAuthorityRevoked) => return "root_authority_revoked".to_string(),
        Some(StepFailureKind::RootAuthorityUnverified) => {
            return "root_authority_unverified".to_string()
        }
        Some(StepFailureKind::RestrictedExecutionDenied) => {
            return "restricted_execution_denied".to_string()
        }
        Some(StepFailureKind::DeviceStorageExhausted) => {
            return "device_storage_exhausted".to_string()
        }
        Some(StepFailureKind::TransportReset | StepFailureKind::TransportFailure) => {
            return "device_transport_lost".to_string()
        }
        _ => {}
    }
    let message = message.unwrap_or_default();
    for code in [
        "artifact_tls_verification_failed",
        "artifact_http_status",
        "artifact_transport_failed",
        "artifact_digest_mismatch",
        "artifact_size_mismatch",
        "unknown_artifact_ref",
    ] {
        if message.starts_with(code) {
            return code.to_string();
        }
    }
    if message.starts_with("verify failed") {
        "verification_failed".to_string()
    } else if message.starts_with("missing capabilities") {
        "missing_capability".to_string()
    } else if message.starts_with("conflicting steps") {
        "step_conflict".to_string()
    } else {
        "step_execution_failed".to_string()
    }
}

fn refresh_recipe_statuses(report: &mut ExecutionReport) {
    let execution_status = report.status;
    for recipe in &mut report.recipes {
        recipe.status = if recipe
            .steps
            .iter()
            .any(|step| step.status == StepExecutionStatus::Failed)
        {
            RecipeExecutionStatus::Failed
        } else if recipe
            .steps
            .iter()
            .any(|step| step.status == StepExecutionStatus::Blocked)
        {
            RecipeExecutionStatus::Blocked
        } else if recipe
            .steps
            .iter()
            .any(|step| step.status == StepExecutionStatus::Cancelled)
        {
            RecipeExecutionStatus::Cancelled
        } else if recipe
            .steps
            .iter()
            .any(|step| step.status == StepExecutionStatus::Running)
        {
            RecipeExecutionStatus::Running
        } else if recipe
            .steps
            .iter()
            .any(|step| step.status == StepExecutionStatus::Pending)
        {
            if recipe
                .steps
                .iter()
                .all(|step| step.status == StepExecutionStatus::Pending)
            {
                RecipeExecutionStatus::Pending
            } else {
                match execution_status {
                    ExecutionStatus::Cancelled => RecipeExecutionStatus::Cancelled,
                    ExecutionStatus::Failed => RecipeExecutionStatus::Failed,
                    ExecutionStatus::Running
                    | ExecutionStatus::Succeeded
                    | ExecutionStatus::SucceededWithWarnings => RecipeExecutionStatus::Running,
                }
            }
        } else {
            RecipeExecutionStatus::Succeeded
        };
    }
}

fn apply_recipe_warning_statuses(report: &mut ExecutionReport) {
    let recipe_ids = report
        .warnings
        .iter()
        .filter_map(|warning| warning.recipe_id.clone())
        .collect::<Vec<_>>();
    for recipe in &mut report.recipes {
        if recipe.status == RecipeExecutionStatus::Succeeded
            && recipe_ids.contains(&recipe.recipe_id)
        {
            recipe.status = RecipeExecutionStatus::SucceededWithWarnings;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn append_event(
    record: &mut ExecutionRecord,
    event_type: &str,
    recipe_id: Option<String>,
    step_id: Option<String>,
    phase: Option<String>,
    status: Option<String>,
    note: Option<String>,
    message: Option<String>,
    issue: Option<ExecutionIssue>,
) {
    let sequence = record.report.latest_sequence + 1;
    record.report.latest_sequence = sequence;
    record.events.push(ExecutionEvent {
        sequence,
        timestamp: now(),
        execution_id: record.report.execution_id.clone(),
        event_type: event_type.to_string(),
        recipe_id,
        step_id,
        phase,
        status,
        note,
        message,
        issue,
    });
}

fn find_step_mut<'a>(
    report: &'a mut ExecutionReport,
    step_id: &str,
) -> Option<&'a mut ExecutionStepReport> {
    report
        .recipes
        .iter_mut()
        .flat_map(|recipe| recipe.steps.iter_mut())
        .find(|step| step.step_id == step_id)
}

fn read_only_roots(plan: &ExecutionPlan) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }
    for input in &plan.inputs {
        if input.value.location.as_deref() != Some("host") {
            continue;
        }
        if let Some(path) = input.value.value.as_str() {
            roots.push(PathBuf::from(path));
        }
        if let Some(paths) = input.value.value.as_array() {
            roots.extend(paths.iter().filter_map(Value::as_str).map(PathBuf::from));
        }
    }
    roots.extend(plan.artifacts.iter().filter_map(|artifact| {
        match &artifact.source {
            ExecutionArtifactSource::RemoteFile { url } => url
                .strip_prefix("file://")
                .map(|path| Path::new(path).to_path_buf()),
            ExecutionArtifactSource::LocalInput { .. }
            | ExecutionArtifactSource::DirectUrl { .. }
            | ExecutionArtifactSource::RemoteRelease { .. } => None,
        }
    }));
    roots
}

fn enum_json<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(ToString::to_string))
        .unwrap_or_default()
}

fn now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .expect("RFC 3339 formatting for UTC time should succeed")
}

#[cfg(test)]
fn unix_timestamp() -> u64 {
    OffsetDateTime::now_utc().unix_timestamp().max(0) as u64
}

fn unknown_execution(execution_id: &str) -> ApiError {
    ApiError::new(
        ApiErrorCode::UnknownExecution,
        format!("Unknown execution id: {execution_id}"),
        json!({ "executionId": execution_id }),
    )
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn restricted_plan_authority_error() -> ApiError {
    ApiError::new(
        ApiErrorCode::StaleReview,
        "The planned execution authority is stale or belongs to another sidecar session.",
        json!({ "field": "executionRestrictionPlanAuthorityId" }),
    )
}

fn execution_review_authority_error() -> ApiError {
    ApiError::new(
        ApiErrorCode::StaleReview,
        "The reviewed execution authority is stale or belongs to another sidecar session.",
        json!({ "field": "reviewAuthorityId" }),
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::*;
    use crate::executor::StepRunRecord;
    use crate::planner::{
        DeviceContext, ExecutionAppSnapshot, ExecutionArtifact, ExecutionParamValue,
        ExecutionPlanSource, ExecutionRecipeSnapshot, ExecutionResolvedInputSnapshot,
        ExecutionStep, ExecutionStepConstraints, PermissionActionApplicability,
        PermissionFailurePolicy, PermissionPlan, PermissionPlanAction, PermissionSetKind,
        RuntimeCapabilities,
    };

    #[test]
    fn restricted_deferred_launch_denies_a_fake_root_device() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(0, "0\n", "");
        let mut device = RealAdbDevice::with_executor("adb", Some("serial"), executor);

        assert!(launch_app_with_policy(
            &mut device,
            true,
            "com.example.fixture",
            Some(".MainActivity"),
        )
        .is_err());

        assert_eq!(device.command_executor().calls().len(), 1);
        assert!(!device
            .command_executor()
            .operations()
            .contains(&crate::owned_process::ProcessOperation::Launch));
    }

    fn setup_location_lease_context(
        attempt_sequence: u64,
        session_epoch: u64,
        runtime_generation: u64,
    ) -> SetupLocationExecutionLease {
        SetupLocationExecutionLease {
            attempt_sequence,
            device_handle: "device-test".to_string(),
            session_epoch,
            runtime_generation,
            plan_id: "plan-test".to_string(),
            plan_digest: "a".repeat(64),
        }
    }

    fn setup_location_plan(id: &str) -> ExecutionPlan {
        let mut plan = test_plan(id);
        plan.copy_commit_snapshots.push(
            crate::executor::copy_commit::ExecutionCopyCommitSnapshot {
                step_id: "step-copy".to_string(),
                operation: crate::executor::copy_commit::CopyCommitOperation::AddUpdate,
                destination_kind:
                    crate::executor::copy_commit::CopyCommitDestinationKind::SetupLocation,
                source_path: std::path::PathBuf::from("/tmp/source"),
                source_root: std::path::PathBuf::from("/tmp/source"),
                source_manifest: Vec::new(),
                source_digest_sha256: "a".repeat(64),
                destination_identity: "/storage/volume/EmuChef".to_string(),
                fake_device_root: std::path::PathBuf::from("/tmp/device"),
                selected_root: std::path::PathBuf::from("/tmp/device/selected"),
                destination_binding: None,
                setup_location_binding: Some(StorageTargetBinding {
                    id: "location-test".to_string(),
                    device_plan: id.to_string(),
                    session_epoch: 4,
                    name: "Games".to_string(),
                    relative_path: "EmuChef".to_string(),
                    volume_handle: "1".repeat(32),
                    volume_kind: crate::storage_targets::StorageTargetVolumeKind::RemovableSd,
                    mount_root: "/storage/volume".to_string(),
                    volume_identity: "2".repeat(32),
                    volume_continuity: "3".repeat(32),
                    observation_token: "4".repeat(32),
                }),
                setup_destination_precondition: Some(
                    crate::storage_targets::SetupDestinationPrecondition {
                        canonical_scope: "/storage/volume/EmuChef".to_string(),
                        existing_anchor_path: "/storage/volume".to_string(),
                        existing_anchor_binding: "anchor".to_string(),
                        missing_components: vec!["EmuChef".to_string()],
                    },
                ),
                destination_before_manifest: Vec::new(),
                destination_before_digest_sha256: "b".repeat(64),
                destination_initial_manifest: Vec::new(),
                destination_initial_digest_sha256: None,
                ordered_predecessor_step_ids: Vec::new(),
                projected_destination_after_manifest: Vec::new(),
                projected_destination_after_digest_sha256: None,
                reviewed_deletion_set: Vec::new(),
            },
        );
        plan
    }

    #[test]
    fn setup_location_registry_rejects_replay_and_expired_session_contexts() {
        let registry = SetupLocationLeaseRegistry::default();
        registry.set_runtime_generation(7).unwrap();
        let context = setup_location_lease_context(1, 4, 7);
        let lease = registry.activate(context.clone()).unwrap();

        assert!(registry.activate(context.clone()).is_err());
        let mut wrong_device = context.clone();
        wrong_device.device_handle = "another-device".to_string();
        assert!(registry.activate(wrong_device).is_err());
        assert!(registry
            .activate(setup_location_lease_context(2, 5, 8))
            .is_err());

        registry.revoke_session(&context).unwrap();
        assert!(lease.acquire().is_err());
        assert!(registry
            .activate(setup_location_lease_context(1, 4, 7))
            .is_err());

        let next_session = setup_location_lease_context(2, 5, 7);
        assert!(registry.activate(next_session).is_ok());
    }

    #[test]
    fn poisoned_setup_location_registry_fails_closed_for_issued_lease() {
        let registry = SetupLocationLeaseRegistry::default();
        registry.set_runtime_generation(7).unwrap();
        let context = setup_location_lease_context(1, 4, 7);
        let lease = registry.activate(context.clone()).unwrap();
        let registry_state = Arc::clone(&registry.state);

        let poison = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _state = registry_state.lock().unwrap();
            panic!("inject registry poison before session revocation");
        }));
        assert!(poison.is_err());

        assert!(registry.revoke_session(&context).is_err());

        let mut selected_destination_mutations = 0;
        if lease.acquire().is_ok() {
            selected_destination_mutations += 1;
        }
        assert_eq!(
            selected_destination_mutations, 0,
            "an issued lease must not authorize destination mutation after registry failure"
        );
    }

    #[test]
    fn uncertain_remote_setup_location_attempt_remains_registered_after_retirement_and_revocation()
    {
        let registry = SetupLocationLeaseRegistry::default();
        registry.set_runtime_generation(7).unwrap();
        let context = setup_location_lease_context(1, 4, 7);
        let lease = registry.activate(context.clone()).unwrap();

        let mut permit = lease.acquire().unwrap();
        permit.mark_uncertain();
        drop(permit);

        assert!(registry.retire_attempt(&context).is_err());
        assert_eq!(registry.state.lock().unwrap().leases.len(), 1);
        assert!(registry.revoke_session(&context).is_err());
        assert_eq!(registry.state.lock().unwrap().leases.len(), 1);
        assert!(registry
            .activate(setup_location_lease_context(2, 4, 7))
            .is_err());
    }

    #[test]
    fn retiring_a_rejected_setup_location_start_allows_same_session_retry() {
        let manager = ExecutionSessionManager::default();
        manager.set_runtime_generation(7).unwrap();
        let rejected_attempt = setup_location_lease_context(1, 4, 7);

        manager
            .retire_setup_location_lease_attempt(&rejected_attempt)
            .expect("an unactivated rejected start can retire its attempt");

        assert!(manager
            .setup_location_leases
            .activate(setup_location_lease_context(1, 4, 7))
            .is_err());

        let retry = setup_location_lease_context(2, 4, 7);
        manager
            .setup_location_leases
            .activate(retry)
            .expect("retiring one attempt must not revoke the still-current session");
    }

    #[test]
    fn setup_location_registry_rejects_runtime_generation_changes() {
        let registry = SetupLocationLeaseRegistry::default();
        registry.set_runtime_generation(7).unwrap();

        assert!(registry.set_runtime_generation(8).is_err());
        assert!(registry
            .activate(setup_location_lease_context(1, 4, 8))
            .is_err());
    }

    #[test]
    fn setup_location_registry_keeps_replay_high_water_after_session_revocation() {
        let registry = SetupLocationLeaseRegistry::default();
        registry.set_runtime_generation(7).unwrap();
        let old_session = setup_location_lease_context(1, 4, 7);
        registry.activate(old_session.clone()).unwrap();

        registry.revoke_session(&old_session).unwrap();

        {
            let state = registry.state.lock().unwrap();
            assert!(state.leases.is_empty());
            assert_eq!(state.last_attempt_sequence, old_session.attempt_sequence);
        }
        assert!(registry.activate(old_session).is_err());

        let next_session = setup_location_lease_context(2, 5, 7);
        registry
            .activate(next_session)
            .expect("a later session epoch may use its next attempt sequence");
    }

    #[test]
    fn worker_uses_local_mutation_lease_while_tauri_start_transition_is_held() {
        let registry = SetupLocationLeaseRegistry::default();
        registry.set_runtime_generation(7).unwrap();
        let context = setup_location_lease_context(1, 4, 7);
        let lease = registry.activate(context).unwrap();
        let transition_gate = std::sync::Arc::new(std::sync::Mutex::new(()));
        let transition_guard = transition_gate.lock().unwrap();
        let (mutation_done_tx, mutation_done_rx) = std::sync::mpsc::sync_channel(0);
        let mutations = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let worker_lease = std::sync::Arc::clone(&lease);
        let worker_mutations = std::sync::Arc::clone(&mutations);
        let worker = std::thread::spawn(move || {
            let permit = worker_lease
                .acquire()
                .expect("the preissued backend lease authorizes this mutation");
            worker_mutations.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            drop(permit);
            mutation_done_tx
                .send(())
                .expect("the transition test is waiting for the worker");
        });

        mutation_done_rx
            .recv()
            .expect("worker permission must not round-trip through Tauri's held transition");
        assert!(transition_gate.try_lock().is_err());
        assert_eq!(mutations.load(std::sync::atomic::Ordering::SeqCst), 1);
        drop(transition_guard);
        worker.join().expect("worker should finish");
    }

    #[test]
    fn setup_location_registry_retires_terminal_gate_and_keeps_epoch_replay_guard() {
        let registry = SetupLocationLeaseRegistry::default();
        registry.set_runtime_generation(7).unwrap();
        let context = setup_location_lease_context(1, 4, 7);
        let lease = registry.activate(context.clone()).unwrap();

        registry.retire_attempt(&context).unwrap();

        assert!(lease.acquire().is_err());
        let state = registry.state.lock().unwrap();
        assert!(state.leases.is_empty());
        assert_eq!(state.last_attempt_sequence, context.attempt_sequence);
        drop(state);
        assert!(registry.activate(context).is_err());
    }

    #[test]
    fn setup_location_registry_bounds_replay_history_after_retired_attempts() {
        let registry = SetupLocationLeaseRegistry::default();
        registry.set_runtime_generation(7).unwrap();

        for attempt_sequence in 1..=1024 {
            let context = setup_location_lease_context(attempt_sequence, 4, 7);
            registry.activate(context.clone()).unwrap();
            registry.retire_attempt(&context).unwrap();
        }

        let state = registry.state.lock().unwrap();
        assert_eq!(state.last_attempt_sequence, 1024);
        drop(state);

        assert!(registry
            .activate(setup_location_lease_context(1024, 4, 7))
            .is_err());
        let next = setup_location_lease_context(1025, 4, 7);
        assert!(registry.activate(next).is_ok());
    }

    #[test]
    fn setup_location_execution_lease_must_match_reviewed_plan_identity_and_digest() {
        let plan = setup_location_plan("plan-test");
        let digest = crate::plan_digest::execution_plan_digest(&plan).unwrap();
        let mut context = setup_location_lease_context(1, 4, 7);
        context.plan_id = plan.id.clone();
        context.plan_digest = digest.clone();

        validate_setup_location_execution_lease(
            &plan,
            ExecutionMode::Real,
            Some(&context),
            &digest,
        )
        .expect("matching reviewed plan authority should be accepted");

        let mut wrong_session = context.clone();
        wrong_session.session_epoch += 1;
        assert!(validate_setup_location_execution_lease(
            &plan,
            ExecutionMode::Real,
            Some(&wrong_session),
            &digest,
        )
        .is_err());

        assert!(validate_setup_location_execution_lease(
            &plan,
            ExecutionMode::DryRun,
            None,
            &digest,
        )
        .is_ok());
        assert!(validate_setup_location_execution_lease(
            &plan,
            ExecutionMode::DryRun,
            Some(&context),
            &digest,
        )
        .is_err());

        let mut wrong_plan = context.clone();
        wrong_plan.plan_id = "another-plan".to_string();
        assert!(validate_setup_location_execution_lease(
            &plan,
            ExecutionMode::Real,
            Some(&wrong_plan),
            &digest,
        )
        .is_err());

        let mut wrong_digest = context;
        wrong_digest.plan_digest = "c".repeat(64);
        assert!(validate_setup_location_execution_lease(
            &plan,
            ExecutionMode::Real,
            Some(&wrong_digest),
            &digest,
        )
        .is_err());
    }

    #[test]
    fn setup_location_binding_changes_canonical_plan_digest() {
        let mut plan = setup_location_plan("plan-test");
        let original_digest = crate::plan_digest::execution_plan_digest(&plan).unwrap();
        plan.copy_commit_snapshots[0]
            .setup_location_binding
            .as_mut()
            .unwrap()
            .volume_identity = "5".repeat(32);

        let changed_digest = crate::plan_digest::execution_plan_digest(&plan).unwrap();

        assert_ne!(changed_digest, original_digest);
    }

    #[test]
    fn backend_default_cache_root_remains_working_directory_local() {
        let current = std::env::current_dir().unwrap();
        let config = SidecarRuntimeConfig::default();
        assert_eq!(config.cache_root, current.join(".emuchef_cache/artifacts"));
        assert_eq!(config.runtime_root, current.join(".emuchef_runtime"));
    }

    #[test]
    fn target_matching_normalizes_display_text_but_not_serial_or_api() {
        let reviewed = TargetDeviceBinding {
            serial: "SERIAL-1".to_string(),
            manufacturer: Some("AYANEO  Corp".to_string()),
            model: Some("Pocket S2".to_string()),
            android_api_level: Some(35),
        };
        let equivalent = TargetDeviceBinding {
            serial: "SERIAL-1".to_string(),
            manufacturer: Some(" ayaneo corp ".to_string()),
            model: Some("POCKET   S2".to_string()),
            android_api_level: Some(35),
        };
        assert!(reject_target_mismatch(&reviewed, &equivalent).is_ok());
        let different = TargetDeviceBinding {
            serial: "SERIAL-2".to_string(),
            ..equivalent.clone()
        };
        assert_eq!(
            reject_target_mismatch(&reviewed, &different)
                .unwrap_err()
                .code,
            ApiErrorCode::TargetDeviceMismatch
        );
        let mismatches = [
            (
                TargetDeviceBinding {
                    manufacturer: Some("Different".to_string()),
                    ..equivalent.clone()
                },
                "manufacturer",
            ),
            (
                TargetDeviceBinding {
                    model: None,
                    ..equivalent.clone()
                },
                "model",
            ),
            (
                TargetDeviceBinding {
                    android_api_level: Some(34),
                    ..equivalent
                },
                "android_api_level",
            ),
        ];
        for (actual, field) in mismatches {
            let error = reject_target_mismatch(&reviewed, &actual).unwrap_err();
            assert_eq!(error.details["field"], field);
        }
    }

    #[test]
    fn overall_status_distinguishes_warnings_failure_and_cancellation() {
        let mut result = ExecutionRunResult {
            success: true,
            cancelled: false,
            total_steps: 0,
            steps: Vec::new(),
            resolved_releases: Vec::new(),
            resolved_artifacts: Vec::new(),
        };
        assert_eq!(overall_status(&result, false), ExecutionStatus::Succeeded);
        assert_eq!(
            overall_status(&result, true),
            ExecutionStatus::SucceededWithWarnings
        );
        result.success = false;
        assert_eq!(overall_status(&result, false), ExecutionStatus::Failed);
        result.cancelled = true;
        assert_eq!(overall_status(&result, false), ExecutionStatus::Cancelled);
    }

    #[test]
    fn successful_copy_cleanup_pending_is_serialized_as_an_owner_visible_warning() {
        let execution_id = "execution-copy-cleanup".to_string();
        let plan = test_plan("plan.copy-cleanup");
        let digest = crate::plan_digest::execution_plan_digest(&plan).unwrap();
        let mut report = initial_report(&execution_id, &plan, &digest, ExecutionMode::Real, None);
        report.recipes[0].steps[0].status = StepExecutionStatus::Succeeded;
        let state = Arc::new(Mutex::new(ExecutionState::default()));
        lock(&state).records.insert(
            execution_id.clone(),
            ExecutionRecord {
                report,
                events: Vec::new(),
                cancel_requested: Arc::new(AtomicBool::new(false)),
            },
        );
        let mut outputs = OrderedMap::new();
        outputs.insert(
            "copy_commit_report".to_string(),
            RuntimeValue {
                type_name: "copy_commit_report".to_string(),
                value: json!({
                    "succeeded": true,
                    "outcome": "succeeded",
                    "stagingCleanupError": "cleanup pending staging path /private/tmp/emuchef-copy-stage: permission denied"
                }),
                location: None,
            },
        );

        finish_attempt(
            &state,
            &execution_id,
            ExecutionRunResult {
                success: true,
                cancelled: false,
                total_steps: 1,
                steps: vec![StepRunRecord {
                    step_id: plan.steps[0].id.clone(),
                    status: StepRunStatus::Executed,
                    message: None,
                    outputs,
                    failure_kind: None,
                    cleanup: None,
                }],
                resolved_releases: Vec::new(),
                resolved_artifacts: Vec::new(),
            },
        );

        let state = lock(&state);
        let serialized = serde_json::to_value(&state.records[&execution_id].report).unwrap();
        assert_eq!(serialized["status"], "succeeded_with_warnings");
        assert_eq!(serialized["recipes"][0]["steps"][0]["status"], "succeeded");
        assert_eq!(serialized["warnings"].as_array().unwrap().len(), 1);
        assert_eq!(
            serialized["warnings"][0]["code"],
            "copy_staging_cleanup_pending"
        );
        assert_eq!(serialized["warnings"][0]["stepId"], plan.steps[0].id);
        assert_eq!(serialized["warnings"][0]["recipeId"], "recipe.example");
        assert!(serialized["warnings"][0]["message"]
            .as_str()
            .unwrap()
            .contains("staging cleanup is still pending"));
        assert!(!serialized["warnings"][0]["message"]
            .as_str()
            .unwrap()
            .contains("/private/tmp/emuchef-copy-stage"));
    }

    #[test]
    fn planned_permission_warn_and_fail_policies_produce_truthful_terminal_reports() {
        for (policy, step_status, success, expected_status) in [
            (
                "warn",
                StepRunStatus::Executed,
                true,
                ExecutionStatus::SucceededWithWarnings,
            ),
            (
                "fail",
                StepRunStatus::Failed,
                false,
                ExecutionStatus::Failed,
            ),
        ] {
            let execution_id = format!("execution-permission-{policy}");
            let mut plan = test_plan(&format!("plan-permission-{policy}"));
            plan.apps.push(ExecutionAppSnapshot {
                id: "permission-app".to_string(),
                name: "Permission App".to_string(),
                description: None,
                category: None,
                package_id: "com.example.permission".to_string(),
            });
            let step = &mut plan.steps[0];
            step.type_name = "grant_permissions".to_string();
            step.app_id = Some("permission-app".to_string());
            step.params.clear();
            step.permission_plan = Some(PermissionPlan {
                permission_set: PermissionSetKind::Baseline,
                on_failure: if policy == "warn" {
                    PermissionFailurePolicy::Warn
                } else {
                    PermissionFailurePolicy::Fail
                },
                actions: vec![PermissionPlanAction::RuntimePermission {
                    package_name: "com.example.permission".to_string(),
                    permission: "android.permission.CAMERA".to_string(),
                    android_api_min: None,
                    android_api_max: None,
                    applicability: PermissionActionApplicability::Applicable,
                }],
            });
            let digest = crate::plan_digest::execution_plan_digest(&plan).unwrap();
            let mut report =
                initial_report(&execution_id, &plan, &digest, ExecutionMode::DryRun, None);
            report.recipes[0].steps[0].status = if success {
                StepExecutionStatus::Succeeded
            } else {
                StepExecutionStatus::Failed
            };
            let mut outputs = OrderedMap::new();
            outputs.insert(
                "permission_results".to_string(),
                RuntimeValue {
                    type_name: "permission_results".to_string(),
                    value: json!({
                        "actions": [{
                            "status": "failed",
                            "permission_set": "baseline",
                            "message": "permission denied"
                        }]
                    }),
                    location: None,
                },
            );
            let state = Arc::new(Mutex::new(ExecutionState::default()));
            lock(&state).records.insert(
                execution_id.clone(),
                ExecutionRecord {
                    report,
                    events: Vec::new(),
                    cancel_requested: Arc::new(AtomicBool::new(false)),
                },
            );

            finish_attempt(
                &state,
                &execution_id,
                ExecutionRunResult {
                    success,
                    cancelled: false,
                    total_steps: 1,
                    steps: vec![StepRunRecord {
                        step_id: plan.steps[0].id.clone(),
                        status: step_status,
                        message: (!success).then(|| "permission denied".to_string()),
                        outputs,
                        failure_kind: (!success).then_some(StepFailureKind::OperationCommandFailed),
                        cleanup: None,
                    }],
                    resolved_releases: Vec::new(),
                    resolved_artifacts: Vec::new(),
                },
            );

            let state = lock(&state);
            let finished = &state.records[&execution_id].report;
            assert_eq!(finished.status, expected_status);
            if policy == "warn" {
                assert_eq!(finished.warnings.len(), 1);
                assert_eq!(finished.warnings[0].code, "permission_action_failed");
                assert_eq!(finished.warnings[0].message, "permission denied");
                assert!(finished.errors.is_empty());
                assert_eq!(
                    finished.recipes[0].status,
                    RecipeExecutionStatus::SucceededWithWarnings
                );
            } else {
                assert!(finished.warnings.is_empty());
                assert_eq!(finished.errors.len(), 1);
                assert_eq!(finished.errors[0].message, "permission denied");
                assert_eq!(
                    finished.errors[0].step_id.as_deref(),
                    Some("recipe.example/wait")
                );
                assert_eq!(
                    finished.errors[0].recipe_id.as_deref(),
                    Some("recipe.example")
                );
            }
        }
    }

    #[test]
    fn terminal_report_records_the_selected_app_release_without_its_download_url() {
        let execution_id = "execution-release".to_string();
        let plan = test_plan("plan.release");
        let digest = crate::plan_digest::execution_plan_digest(&plan).unwrap();
        let report = initial_report(&execution_id, &plan, &digest, ExecutionMode::DryRun, None);
        let mut state = ExecutionState::default();
        state.records.insert(
            execution_id.clone(),
            ExecutionRecord {
                report,
                events: Vec::new(),
                cancel_requested: Arc::new(AtomicBool::new(false)),
            },
        );
        let state = Arc::new(Mutex::new(state));
        let result = ExecutionRunResult {
            success: true,
            cancelled: false,
            total_steps: 0,
            steps: Vec::new(),
            resolved_releases: vec![ExecutionResolvedRelease {
                recipe_artifact_id: "app.armsx1.install/armsx1_apk".to_string(),
                provider: "github".to_string(),
                app_id: "armsx1".to_string(),
                artifact_id: "apk".to_string(),
                kind: "apk".to_string(),
                release_tag: "v20261008".to_string(),
                asset_name: "ARMSX1-release-20261008-arm64-v8a.apk".to_string(),
                published_at: Some("2026-10-08T10:00:00Z".to_string()),
                created_at: None,
                timestamp_source: "published_at".to_string(),
                size: Some(42),
                calculated_sha256: "a".repeat(64),
                cache_hit: false,
                redacted_final_url: Some("https://github.com/ARMSX1/ARMSX1/releases/download/v20261008/ARMSX1-release.apk".to_string()),
            }],
            resolved_artifacts: Vec::new(),
        };

        finish_attempt(&state, &execution_id, result);

        let state_guard = lock(&state);
        let retained_report = &state_guard.records.get(&execution_id).unwrap().report;
        let report = serde_json::to_value(retained_report).unwrap();
        let selected = &report["resolvedReleases"][0];
        assert_eq!(selected["appId"], "armsx1");
        assert_eq!(selected["artifactId"], "apk");
        assert_eq!(selected["releaseTag"], "v20261008");
        assert_eq!(
            selected["assetName"],
            "ARMSX1-release-20261008-arm64-v8a.apk"
        );
        assert_eq!(selected["publishedAt"], "2026-10-08T10:00:00Z");
        assert_eq!(selected["size"], 42);
        assert!(selected.get("downloadUrl").is_none());
    }

    #[test]
    fn terminal_report_serializes_resolved_direct_url_artifact_provenance_safely() {
        let execution_id = "execution-direct-url".to_string();
        let mut plan = test_plan("plan.direct-url");
        plan.artifacts.push(crate::planner::ExecutionArtifact {
            id: "app.obtainium.install/obtainium_apk".to_string(),
            type_name: "remote_file".to_string(),
            source: ExecutionArtifactSource::DirectUrl {
                url: "https://cdn.example.com/obtainium/app-release.apk?token=private-signed-value"
                    .to_string(),
                sha256: None,
            },
            cache: "default".to_string(),
            app_provenance: Some(crate::planner::ExecutionArtifactAppProvenance {
                app_id: "obtainium".to_string(),
                artifact_id: "apk".to_string(),
                kind: "apk".to_string(),
            }),
        });
        let digest = crate::plan_digest::execution_plan_digest(&plan).unwrap();
        let report = initial_report(&execution_id, &plan, &digest, ExecutionMode::DryRun, None);
        let mut state = ExecutionState::default();
        state.records.insert(
            execution_id.clone(),
            ExecutionRecord {
                report,
                events: Vec::new(),
                cancel_requested: Arc::new(AtomicBool::new(false)),
            },
        );
        let state = Arc::new(Mutex::new(state));
        let result = ExecutionRunResult {
            success: true,
            cancelled: false,
            total_steps: 0,
            steps: Vec::new(),
            resolved_releases: Vec::new(),
            resolved_artifacts: vec![ExecutionResolvedArtifact {
                recipe_artifact_id: "app.obtainium.install/obtainium_apk".to_string(),
                app_id: "obtainium".to_string(),
                app_artifact_id: "apk".to_string(),
                filename: "app-release.apk".to_string(),
                calculated_sha256: "ab".repeat(32),
                cache_hit: false,
                redacted_final_url: Some(
                    "https://cdn.example.com/obtainium/app-release.apk".to_string(),
                ),
            }],
        };

        finish_attempt(&state, &execution_id, result);

        let state_guard = lock(&state);
        let retained_report = &state_guard.records.get(&execution_id).unwrap().report;
        assert_eq!(retained_report.reviewed_plan, plan);
        assert!(matches!(
            &retained_report.reviewed_plan.artifacts[0].source,
            ExecutionArtifactSource::DirectUrl { url, .. }
                if url == "https://cdn.example.com/obtainium/app-release.apk?token=private-signed-value"
        ));
        assert_eq!(
            crate::plan_digest::execution_plan_digest(&retained_report.reviewed_plan).unwrap(),
            retained_report.plan_digest
        );
        let report = serde_json::to_value(retained_report).unwrap();
        let artifact = &report["resolvedArtifacts"][0];
        assert_eq!(
            artifact["recipeArtifactId"],
            "app.obtainium.install/obtainium_apk"
        );
        assert_eq!(artifact["appId"], "obtainium");
        assert_eq!(artifact["appArtifactId"], "apk");
        assert_eq!(artifact["filename"], "app-release.apk");
        assert_eq!(artifact["calculatedSha256"], "ab".repeat(32));
        assert_eq!(artifact["cacheHit"], false);
        assert_eq!(
            artifact["redactedFinalUrl"],
            "https://cdn.example.com/obtainium/app-release.apk"
        );
        assert_eq!(report["reviewedPlanSourceUrlsRedacted"], true);
        assert_eq!(
            report["redactedReviewedPlan"]["artifacts"][0]["source"]["url"],
            "https://cdn.example.com/obtainium/app-release.apk"
        );
        assert!(report.get("reviewedPlan").is_none());
        assert!(report.get("resolvedReleases").is_none());
        let serialized = serde_json::to_string(&report).unwrap();
        assert!(!serialized.contains("token="));
        assert!(!serialized.contains("private-signed-value"));
    }

    #[test]
    fn legacy_plan_inputs_without_sensitivity_metadata_are_redacted_from_consumer_reports() {
        let secret = "legacy-private-input-value";
        let mut plan = test_plan("plan.legacy-input");
        plan.inputs.push(crate::planner::ExecutionInputValue {
            id: "recipe.setup/legacy_setting".to_string(),
            value: RuntimeValue {
                type_name: "string".to_string(),
                value: json!(secret),
                location: None,
            },
        });

        let report = initial_report(
            "execution.legacy-input",
            &plan,
            "legacy-digest",
            ExecutionMode::DryRun,
            None,
        );

        assert_eq!(report.reviewed_plan.inputs[0].value.value, json!(secret));
        assert!(report.public_reviewed_plan.is_none());
        assert_eq!(
            report.redacted_reviewed_plan.as_ref().unwrap().inputs[0]
                .value
                .value,
            json!("[redacted]")
        );
        assert_eq!(report.reviewed_plan_source_urls_redacted, None);
        assert!(!serde_json::to_string(&report).unwrap().contains(secret));

        let mut plan_with_url = plan;
        plan_with_url
            .artifacts
            .push(crate::planner::ExecutionArtifact {
                id: "recipe.setup/download".to_string(),
                type_name: "remote_file".to_string(),
                source: ExecutionArtifactSource::DirectUrl {
                    url: "https://cdn.example.com/download.apk?token=private-url-token".to_string(),
                    sha256: None,
                },
                cache: "default".to_string(),
                app_provenance: None,
            });
        let report_with_url = initial_report(
            "execution.legacy-input-with-url",
            &plan_with_url,
            "legacy-digest",
            ExecutionMode::DryRun,
            None,
        );

        assert_eq!(
            report_with_url.reviewed_plan.inputs[0].value.value,
            json!(secret)
        );
        assert!(report_with_url.public_reviewed_plan.is_none());
        assert_eq!(
            report_with_url.reviewed_plan_source_urls_redacted,
            Some(true)
        );
        assert_eq!(
            report_with_url
                .redacted_reviewed_plan
                .as_ref()
                .unwrap()
                .inputs[0]
                .value
                .value,
            json!("[redacted]")
        );
        let serialized = serde_json::to_string(&report_with_url).unwrap();
        assert!(!serialized.contains(secret));
        assert!(!serialized.contains("private-url-token"));
    }

    #[test]
    fn configuration_artifact_reports_keep_bytes_and_target_private() {
        let source_path = "/private/uploads/reviewed.cfg";
        let device_path =
            "/storage/emulated/0/Android/data/com.retroarch.aarch64/files/retroarch.cfg";
        let exact_bytes = b"private configuration bytes";
        let digest = crate::runtime_configuration::sha256_hex(exact_bytes);
        let artifact = json!({
            "type": "configuration_artifact",
            "schemaVersion": 1,
            "bytes": exact_bytes,
            "byteLength": exact_bytes.len(),
            "sha256": digest,
            "sourceIdentity": {
                "kind": "uploaded",
                "path": source_path,
                "sha256": digest,
                "byteLength": exact_bytes.len()
            },
            "targetIdentity": {
                "appId": "retroarch",
                "targetId": "config",
                "absolutePath": device_path
            },
            "absencePrecondition": {
                "status": "confirmed_absent",
                "targetPath": device_path,
                "parentBinding": "private-parent-identity"
            }
        });
        let mut plan = test_plan("plan.configuration-artifact");
        plan.steps[0].type_name = "copy_files".to_string();
        plan.steps[0].app_id = Some("retroarch".to_string());
        plan.steps[0].params.insert(
            "source".to_string(),
            ExecutionParamValue::Literal {
                value: artifact.clone(),
            },
        );
        plan.steps[0].params.insert(
            "dest".to_string(),
            ExecutionParamValue::Literal {
                value: json!(device_path),
            },
        );
        let reviewed_digest = "f".repeat(64);

        let report = initial_report(
            "execution.configuration-artifact",
            &plan,
            &reviewed_digest,
            ExecutionMode::DryRun,
            None,
        );

        assert_eq!(
            report.reviewed_plan.steps[0].params["source"],
            ExecutionParamValue::Literal { value: artifact }
        );
        assert_eq!(report.plan_digest, reviewed_digest);
        assert!(report.public_reviewed_plan.is_none());
        let consumer_plan = report.redacted_reviewed_plan.as_ref().unwrap();
        assert_eq!(
            consumer_plan.steps[0].params["source"],
            ExecutionParamValue::Literal {
                value: json!({"type": "configuration_artifact", "redacted": true})
            }
        );
        assert_eq!(
            consumer_plan.steps[0].params["dest"],
            ExecutionParamValue::Literal {
                value: json!("[redacted app target]")
            }
        );
        let serialized = serde_json::to_string(&report).unwrap();
        assert!(!serialized.contains("private configuration bytes"));
        assert!(!serialized.contains(source_path));
        assert!(!serialized.contains(device_path));
        assert!(!serialized.contains("private-parent-identity"));
    }

    #[test]
    fn input_only_report_redaction_does_not_mark_source_urls_redacted() {
        let enum_label_secret = "PRIVATE_ENUM_LABEL_SENTINEL";
        let mut plan = test_plan("plan.sensitive-input");
        plan.resolved_inputs
            .push(crate::planner::ExecutionResolvedInputSnapshot {
                key: "recipe.setup/token".to_string(),
                recipe_id: "recipe.setup".to_string(),
                input_id: "token".to_string(),
                type_name: "enum".to_string(),
                value: Some(json!("very-private-token")),
                source: Some(crate::planner::BindingSource::Explicit),
                label: "Access token".to_string(),
                description: None,
                required: true,
                sensitive: true,
                selected_enum_label: Some(enum_label_secret.to_string()),
            });
        plan.inputs.push(crate::planner::ExecutionInputValue {
            id: "recipe.setup/token".to_string(),
            value: crate::planner::RuntimeValue {
                type_name: "enum".to_string(),
                value: json!("very-private-token"),
                location: Some("/Users/private/token.txt".to_string()),
            },
        });

        let report = initial_report(
            "execution.sensitive-input",
            &plan,
            "reviewed-digest",
            ExecutionMode::DryRun,
            None,
        );

        assert_eq!(report.reviewed_plan, plan);
        assert_eq!(
            report.reviewed_plan.resolved_inputs[0]
                .selected_enum_label
                .as_deref(),
            Some(enum_label_secret)
        );
        assert!(report.public_reviewed_plan.is_none());
        assert_eq!(report.reviewed_plan_source_urls_redacted, None);
        let consumer_plan = report.redacted_reviewed_plan.as_ref().unwrap();
        assert_eq!(
            consumer_plan.resolved_inputs[0].value,
            Some(json!("[redacted]"))
        );
        assert_eq!(consumer_plan.resolved_inputs[0].selected_enum_label, None);
        assert_eq!(consumer_plan.inputs[0].value.value, json!("[redacted]"));
        assert_eq!(consumer_plan.inputs[0].value.location, None);

        let serialized = serde_json::to_string(&report).unwrap();
        assert!(!serialized.contains("very-private-token"));
        assert!(!serialized.contains("/Users/private/token.txt"));
        let consumer_json = serde_json::to_string(consumer_plan).unwrap();
        assert!(!consumer_json.contains(enum_label_secret));
        let value = serde_json::to_value(report).unwrap();
        assert!(value.get("reviewedPlanSourceUrlsRedacted").is_none());
    }

    #[test]
    fn non_sensitive_host_paths_are_redacted_from_consumer_plan() {
        let file_path = "/Users/private/selected-image.iso";
        let directory_path = "/Users/private/selected-roms";
        let path_list = ["/Users/private/disk-a.iso", "/Users/private/disk-b.iso"];
        let unselected_file_path = "/Users/private/unselected-image.iso";
        let mut plan = test_plan("plan.host-path-inputs");
        plan.resolved_inputs = vec![
            crate::planner::ExecutionResolvedInputSnapshot {
                key: "recipe.setup/image".to_string(),
                recipe_id: "recipe.setup".to_string(),
                input_id: "image".to_string(),
                type_name: "file".to_string(),
                value: Some(json!(file_path)),
                source: Some(crate::planner::BindingSource::Explicit),
                label: "Image file".to_string(),
                description: None,
                required: true,
                sensitive: false,
                selected_enum_label: None,
            },
            crate::planner::ExecutionResolvedInputSnapshot {
                key: "recipe.setup/roms".to_string(),
                recipe_id: "recipe.setup".to_string(),
                input_id: "roms".to_string(),
                type_name: "directory".to_string(),
                value: Some(json!(directory_path)),
                source: Some(crate::planner::BindingSource::Explicit),
                label: "ROM directory".to_string(),
                description: None,
                required: true,
                sensitive: false,
                selected_enum_label: None,
            },
            crate::planner::ExecutionResolvedInputSnapshot {
                key: "recipe.setup/disks".to_string(),
                recipe_id: "recipe.setup".to_string(),
                input_id: "disks".to_string(),
                type_name: "path_list".to_string(),
                value: Some(json!(path_list)),
                source: Some(crate::planner::BindingSource::Explicit),
                label: "Disk images".to_string(),
                description: None,
                required: true,
                sensitive: false,
                selected_enum_label: None,
            },
            crate::planner::ExecutionResolvedInputSnapshot {
                key: "recipe.optional/image".to_string(),
                recipe_id: "recipe.optional".to_string(),
                input_id: "image".to_string(),
                type_name: "file".to_string(),
                value: Some(json!(unselected_file_path)),
                source: Some(crate::planner::BindingSource::RecipeDefault),
                label: "Optional image file".to_string(),
                description: None,
                required: false,
                sensitive: false,
                selected_enum_label: None,
            },
        ];
        plan.inputs = vec![
            crate::planner::ExecutionInputValue {
                id: "recipe.setup/image".to_string(),
                value: crate::planner::RuntimeValue {
                    type_name: "file_path".to_string(),
                    value: json!(file_path),
                    location: Some("host".to_string()),
                },
            },
            crate::planner::ExecutionInputValue {
                id: "recipe.setup/disks".to_string(),
                value: crate::planner::RuntimeValue {
                    type_name: "path_list".to_string(),
                    value: json!(path_list),
                    location: Some("host".to_string()),
                },
            },
            crate::planner::ExecutionInputValue {
                id: "recipe.setup/roms".to_string(),
                value: crate::planner::RuntimeValue {
                    type_name: "directory_path".to_string(),
                    value: json!(directory_path),
                    location: Some("host".to_string()),
                },
            },
        ];

        let report = initial_report(
            "execution.host-path-inputs",
            &plan,
            "reviewed-digest",
            ExecutionMode::DryRun,
            None,
        );

        assert_eq!(report.reviewed_plan, plan);
        assert!(report.public_reviewed_plan.is_none());
        assert_eq!(report.reviewed_plan_source_urls_redacted, None);
        let consumer_plan = report.redacted_reviewed_plan.as_ref().unwrap();
        assert_eq!(consumer_plan.inputs[0].value.value, json!("[redacted]"));
        assert_eq!(consumer_plan.inputs[0].value.type_name, "file_path");
        assert_eq!(
            consumer_plan.inputs[1].value.value,
            json!(["[redacted]", "[redacted]"])
        );
        assert_eq!(consumer_plan.inputs[1].value.type_name, "path_list");
        assert_eq!(consumer_plan.inputs[2].value.value, json!("[redacted]"));
        assert_eq!(consumer_plan.inputs[2].value.type_name, "directory_path");
        assert_eq!(
            consumer_plan.resolved_inputs[0].value,
            Some(json!("[redacted]"))
        );
        assert_eq!(
            consumer_plan.resolved_inputs[1].value,
            Some(json!("[redacted]"))
        );
        assert_eq!(
            consumer_plan.resolved_inputs[2].value,
            Some(json!(["[redacted]", "[redacted]"]))
        );
        assert_eq!(
            consumer_plan.resolved_inputs[3].value,
            Some(json!("[redacted]"))
        );

        let serialized = serde_json::to_string(&report).unwrap();
        assert!(!serialized.contains(file_path));
        assert!(!serialized.contains(directory_path));
        assert!(!serialized.contains(path_list[0]));
        assert!(!serialized.contains(path_list[1]));
        assert!(!serialized.contains(unselected_file_path));
    }

    #[test]
    fn typed_timeout_failure_keeps_operation_timeout_issue_code() {
        assert_eq!(
            issue_code(
                StepRunStatus::Failed,
                Some("ordinary presentation text"),
                Some(StepFailureKind::OperationTimedOut),
            ),
            "operation_timed_out"
        );
        assert_eq!(
            issue_code(
                StepRunStatus::Failed,
                Some("ordinary presentation text"),
                Some(StepFailureKind::OperationFailed),
            ),
            "step_execution_failed"
        );
    }

    #[test]
    fn typed_transport_failures_keep_distinct_stable_issue_codes() {
        let cases = [
            (StepFailureKind::DeviceOffline, "device_offline"),
            (StepFailureKind::DeviceUnauthorized, "device_unauthorized"),
            (StepFailureKind::DeviceDisconnected, "device_disconnected"),
            (
                StepFailureKind::AdbServerUnavailable,
                "adb_server_unavailable",
            ),
            (StepFailureKind::TransportReset, "device_transport_lost"),
            (StepFailureKind::TransportFailure, "device_transport_lost"),
            (
                StepFailureKind::DeviceStorageExhausted,
                "device_storage_exhausted",
            ),
        ];
        for (kind, expected) in cases {
            assert_eq!(
                issue_code(StepRunStatus::Failed, Some("ignored"), Some(kind)),
                expected
            );
        }
    }

    #[test]
    fn identity_failures_keep_changed_and_unverified_issue_codes() {
        assert_eq!(
            issue_code(
                StepRunStatus::Failed,
                Some("The device identity could not be verified after the operation may have run."),
                Some(StepFailureKind::DeviceIdentityChanged(
                    crate::executor::identity::IdentityCheckPhase::PostOperation,
                )),
            ),
            "device_identity_changed"
        );
        assert_eq!(
            issue_code(
                StepRunStatus::Failed,
                Some("The reviewed device identity could not be confirmed."),
                Some(StepFailureKind::DeviceIdentityUnverified(
                    crate::executor::identity::IdentityCheckPhase::PreOperation,
                )),
            ),
            "device_identity_unverified"
        );
    }

    #[test]
    fn root_authority_failures_keep_distinct_stable_issue_codes() {
        assert_eq!(
            issue_code(
                StepRunStatus::Failed,
                Some("ignored"),
                Some(StepFailureKind::RootAuthorityRevoked),
            ),
            "root_authority_revoked"
        );
        assert_eq!(
            issue_code(
                StepRunStatus::Failed,
                Some("ignored"),
                Some(StepFailureKind::RootAuthorityUnverified),
            ),
            "root_authority_unverified"
        );
    }

    #[test]
    fn recipe_status_keeps_partially_processed_work_active_or_cancelled() {
        let mut plan = test_plan("plan.recipe-status");
        let mut second = plan.steps[0].clone();
        second.id = "recipe.example/second".to_string();
        plan.steps.push(second);
        let digest = crate::plan_digest::execution_plan_digest(&plan).unwrap();
        let mut report = initial_report(&plan.id, &plan, &digest, ExecutionMode::DryRun, None);
        report.recipes[0].steps[0].status = StepExecutionStatus::Succeeded;

        refresh_recipe_statuses(&mut report);
        assert_eq!(report.recipes[0].status, RecipeExecutionStatus::Running);

        report.status = ExecutionStatus::Cancelled;
        refresh_recipe_statuses(&mut report);
        assert_eq!(report.recipes[0].status, RecipeExecutionStatus::Cancelled);
    }

    #[test]
    fn dry_run_reports_are_grouped_simulated_and_emit_incremental_events() {
        let temp = tempfile::tempdir().unwrap();
        let manager = manager(temp.path());
        let plan = test_plan("plan.phase0");
        let digest = crate::plan_digest::execution_plan_digest(&plan).unwrap();
        let started = manager
            .start(plan, digest.clone(), ExecutionMode::DryRun, None)
            .unwrap();
        let execution_id = started["execution"]["executionId"]
            .as_str()
            .unwrap()
            .to_string();
        let report = wait_for_terminal(&manager, &execution_id);

        assert_eq!(report["status"], "succeeded");
        assert_eq!(report["planDigest"], digest);
        assert_eq!(report["reviewedPlan"]["id"], "plan.phase0");
        assert!(report.get("redactedReviewedPlan").is_none());
        assert_eq!(report["simulated"], true);
        assert_eq!(report["verificationScope"], "simulated_only");
        assert_eq!(report["recipes"][0]["name"], "Example Recipe");
        assert_eq!(report["recipes"][0]["description"], "Example description");
        assert_eq!(report["recipes"][0]["steps"][0]["note"], "Waiting briefly");
        assert!(report["startedAt"].as_str().unwrap().ends_with('Z'));
        assert!(report["finishedAt"].as_str().unwrap().ends_with('Z'));

        let all = manager.events(&execution_id, 0).unwrap();
        let events = all["events"].as_array().unwrap();
        assert!(events.len() >= 5);
        assert!(events
            .iter()
            .enumerate()
            .all(|(index, event)| event["sequence"] == json!(index + 1)));
        let after = manager.events(&execution_id, 1).unwrap();
        assert!(after["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|event| event["sequence"].as_u64().unwrap() > 1));
    }

    #[test]
    fn real_transport_failure_terminalizes_pending_work_and_releases_active_slot() {
        let temp = tempfile::tempdir().unwrap();
        let manager = manager(temp.path());
        let target = TargetDeviceBinding {
            serial: "reviewed-serial".to_string(),
            manufacturer: Some("Example".to_string()),
            model: Some("Example".to_string()),
            android_api_level: Some(35),
        };
        let mut plan = test_plan("__test_execution_transport_failure__");
        plan.target_device = Some(target.clone());
        plan.apps = vec![
            crate::planner::ExecutionAppSnapshot {
                id: "app.first".to_string(),
                name: "First".to_string(),
                description: None,
                category: None,
                package_id: "com.example.first".to_string(),
            },
            crate::planner::ExecutionAppSnapshot {
                id: "app.second".to_string(),
                name: "Second".to_string(),
                description: None,
                category: None,
                package_id: "com.example.second".to_string(),
            },
        ];
        let grant = |id: &str, name: &str, app_id: &str, package_name: &str| ExecutionStep {
            id: id.to_string(),
            recipe_ref: "recipe.example".to_string(),
            app_id: Some(app_id.to_string()),
            type_name: "grant_permissions".to_string(),
            name: name.to_string(),
            note: name.to_string(),
            dependencies: Vec::new(),
            constraints: ExecutionStepConstraints {
                capabilities: Vec::new(),
                conflicts_with: Vec::new(),
            },
            permission_plan: Some(crate::planner::PermissionPlan {
                permission_set: crate::planner::PermissionSetKind::Baseline,
                on_failure: crate::planner::PermissionFailurePolicy::Fail,
                actions: vec![crate::planner::PermissionPlanAction::RuntimePermission {
                    package_name: package_name.to_string(),
                    permission: "android.permission.CAMERA".to_string(),
                    android_api_min: None,
                    android_api_max: None,
                    applicability: crate::planner::PermissionActionApplicability::Applicable,
                }],
            }),
            params: OrderedMap::new(),
            skip_if: Vec::new(),
            verify: Vec::new(),
        };
        plan.steps = vec![
            grant(
                "recipe.example/first",
                "First",
                "app.first",
                "com.example.first",
            ),
            grant(
                "recipe.example/transport",
                "Transport",
                "app.second",
                "com.example.second",
            ),
            ExecutionStep {
                id: "recipe.example/unrelated".to_string(),
                recipe_ref: "recipe.example".to_string(),
                app_id: None,
                type_name: "wait".to_string(),
                name: "Unrelated".to_string(),
                note: "Unrelated".to_string(),
                dependencies: Vec::new(),
                constraints: ExecutionStepConstraints {
                    capabilities: Vec::new(),
                    conflicts_with: Vec::new(),
                },
                permission_plan: None,
                params: {
                    let mut params = OrderedMap::new();
                    params.insert(
                        "duration_ms".to_string(),
                        ExecutionParamValue::Literal { value: json!(1) },
                    );
                    params
                },
                skip_if: Vec::new(),
                verify: Vec::new(),
            },
        ];
        let digest = crate::plan_digest::execution_plan_digest(&plan).unwrap();

        let started = manager
            .start(
                plan.clone(),
                digest.clone(),
                ExecutionMode::Real,
                Some(target.clone()),
            )
            .unwrap();
        let execution_id = started["execution"]["executionId"]
            .as_str()
            .unwrap()
            .to_string();
        let report = wait_for_terminal(&manager, &execution_id);

        assert_eq!(report["status"], "failed");
        let steps = report["recipes"][0]["steps"].as_array().unwrap();
        assert_eq!(steps[0]["status"], "succeeded");
        assert_eq!(steps[1]["status"], "failed");
        assert_eq!(steps[2]["status"], "pending");
        assert_eq!(report["errors"][0]["code"], "device_offline");
        assert_eq!(
            report["errors"][0]["message"],
            "The reviewed device is offline."
        );

        let fresh = manager
            .start(plan, digest, ExecutionMode::Real, Some(target))
            .expect("terminal transport failure must release the active slot");
        let fresh_id = fresh["execution"]["executionId"].as_str().unwrap();
        assert_ne!(fresh_id, execution_id);
        assert_eq!(wait_for_terminal(&manager, fresh_id)["status"], "failed");
    }

    #[test]
    fn failed_artifact_admission_allocates_no_attempt_and_leaves_the_slot_reusable() {
        let temp = tempfile::tempdir().unwrap();
        let manager = manager(temp.path());
        let plan = plan_with_artifact(
            "plan.rejected",
            "ftp://user:password@example.com/archive.zip?token=secret#private",
            "default",
        );
        let digest = crate::plan_digest::execution_plan_digest(&plan).unwrap();
        let error = manager
            .start(plan, digest, ExecutionMode::DryRun, None)
            .unwrap_err();
        assert_eq!(error.code, ApiErrorCode::ExecutionStartFailed);
        assert_eq!(error.message, "Execution artifacts are not ready.");
        assert_eq!(error.details["code"], "artifact_not_ready");
        assert_eq!(error.details["artifactCode"], "artifact_scheme_unsupported");
        let serialized = error.to_value().to_string();
        for sensitive in ["user", "password", "secret", "private", "example.com"] {
            assert!(!serialized.contains(sensitive));
        }
        assert_eq!(
            manager.get("execution-1").unwrap_err().code,
            ApiErrorCode::UnknownExecution
        );
        assert_eq!(
            manager.events("execution-1", 0).unwrap_err().code,
            ApiErrorCode::UnknownExecution
        );
        assert!(!temp.path().join("runtime").exists());
        assert!(!temp.path().join("cache").exists());

        let valid = test_plan("plan.after-admission-failure");
        let digest = crate::plan_digest::execution_plan_digest(&valid).unwrap();
        let started = manager
            .start(valid, digest, ExecutionMode::DryRun, None)
            .unwrap();
        assert_eq!(started["execution"]["executionId"], "execution-1");
        let report = wait_for_terminal(&manager, "execution-1");
        assert_eq!(report["status"], "succeeded");
    }

    #[test]
    fn local_input_artifact_admission_rejects_cross_recipe_binding_before_execution() {
        let temp = tempfile::tempdir().unwrap();
        let source_path = temp.path().join("user-config.cfg");
        std::fs::write(&source_path, b"authorized user input").unwrap();
        let input_id = "recipe.other/user_config";
        let mut plan = test_plan("plan.cross-recipe-local-input");
        plan.apps.push(crate::planner::ExecutionAppSnapshot {
            id: "example".to_string(),
            name: "Example App".to_string(),
            description: None,
            category: None,
            package_id: "com.example.app".to_string(),
        });
        plan.inputs.push(crate::planner::ExecutionInputValue {
            id: input_id.to_string(),
            value: RuntimeValue {
                type_name: "file_path".to_string(),
                value: json!(source_path.to_string_lossy().to_string()),
                location: Some("host".to_string()),
            },
        });
        plan.artifacts.push(crate::planner::ExecutionArtifact {
            id: "recipe.example/config".to_string(),
            type_name: "remote_file".to_string(),
            source: ExecutionArtifactSource::LocalInput {
                input_id: input_id.to_string(),
            },
            cache: "default".to_string(),
            app_provenance: Some(crate::planner::ExecutionArtifactAppProvenance {
                app_id: "example".to_string(),
                artifact_id: "config".to_string(),
                kind: "file".to_string(),
            }),
        });

        let digest = crate::plan_digest::execution_plan_digest(&plan).unwrap();
        let manager = manager(temp.path());
        let error = manager
            .start(plan.clone(), digest, ExecutionMode::DryRun, None)
            .expect_err("cross-Recipe local input binding must fail during admission");
        assert_eq!(
            error.details["artifactCode"],
            "app_artifact_input_binding_invalid"
        );
        assert_eq!(
            manager.get("execution-1").unwrap_err().code,
            ApiErrorCode::UnknownExecution
        );
        assert!(!temp.path().join("runtime").exists());
        assert!(!temp.path().join("cache").exists());

        plan.inputs[0].id = "recipe.example/user_config".to_string();
        plan.artifacts[0].source = ExecutionArtifactSource::LocalInput {
            input_id: "recipe.example/user_config".to_string(),
        };
        let sandbox = SandboxRoots {
            runtime_root: temp.path().join("runtime"),
            cache_root: temp.path().join("cache"),
            fake_device_root: temp.path().join("fake-device"),
            read_only_roots: vec![temp.path().to_path_buf()],
        };
        assert!(admit_plan_artifacts(&plan, sandbox).is_ok());
    }

    #[test]
    fn cold_http_artifact_admission_starts_without_contacting_the_source() {
        use std::net::TcpListener;

        let temp = tempfile::tempdir().unwrap();
        let manager = manager(temp.path());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/artifact.bin", listener.local_addr().unwrap());
        let plan = plan_with_artifact("plan.cold-http", &url, "none");
        let digest = crate::plan_digest::execution_plan_digest(&plan).unwrap();
        let started = manager
            .start(plan, digest, ExecutionMode::DryRun, None)
            .unwrap();
        assert_eq!(started["execution"]["executionId"], "execution-1");
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        let report = wait_for_terminal(&manager, "execution-1");
        assert_eq!(report["status"], "succeeded");
    }

    #[test]
    fn late_bound_release_admission_checks_policy_without_network_or_filesystem_mutation() {
        let temp = tempfile::tempdir().unwrap();
        let mut plan = test_plan("plan.late-bound-release");
        plan.apps.push(crate::planner::ExecutionAppSnapshot {
            id: "example".to_string(),
            name: "Example App".to_string(),
            description: None,
            category: None,
            package_id: "com.example.app".to_string(),
        });
        plan.artifacts.push(crate::planner::ExecutionArtifact {
            id: "recipe.example/installer".to_string(),
            type_name: "remote_file".to_string(),
            source: ExecutionArtifactSource::RemoteRelease {
                provider: "github".to_string(),
                service_origin: "https://github.com".to_string(),
                repository: "ARMSX2/ARMSX1".to_string(),
                include_prereleases: false,
                asset_pattern: Some(r"^ARMSX1-release-[0-9]{8}-arm64-v8a\.apk$".to_string()),
                invert_asset_pattern: false,
            },
            cache: "default".to_string(),
            app_provenance: Some(crate::planner::ExecutionArtifactAppProvenance {
                app_id: "example".to_string(),
                artifact_id: "apk".to_string(),
                kind: "apk".to_string(),
            }),
        });
        let sandbox = SandboxRoots {
            runtime_root: temp.path().join("runtime"),
            cache_root: temp.path().join("cache"),
            fake_device_root: temp.path().join("fake-device"),
            read_only_roots: Vec::new(),
        };

        assert!(admit_plan_artifacts(&plan, sandbox.clone()).is_ok());
        assert!(!sandbox.runtime_root.exists());
        assert!(!sandbox.cache_root.exists());
        assert!(!sandbox.fake_device_root.exists());

        let mut inconsistent_kind = plan.artifacts[0].clone();
        inconsistent_kind.id = "recipe.example/second-installer".to_string();
        inconsistent_kind.app_provenance.as_mut().unwrap().kind = "file".to_string();
        plan.artifacts.push(inconsistent_kind);
        let error = admit_plan_artifacts(&plan, sandbox.clone()).unwrap_err();
        assert_eq!(
            error.details["artifactCode"],
            "app_artifact_provenance_invalid"
        );
        plan.artifacts.pop();

        plan.artifacts[0].app_provenance = None;
        let error = admit_plan_artifacts(&plan, sandbox.clone()).unwrap_err();
        assert_eq!(
            error.details["artifactCode"],
            "app_artifact_provenance_invalid"
        );
        plan.artifacts[0].app_provenance = Some(crate::planner::ExecutionArtifactAppProvenance {
            app_id: "example".to_string(),
            artifact_id: "apk".to_string(),
            kind: "executable".to_string(),
        });
        let error = admit_plan_artifacts(&plan, sandbox.clone()).unwrap_err();
        assert_eq!(
            error.details["artifactCode"],
            "app_artifact_provenance_invalid"
        );
        plan.artifacts[0].app_provenance.as_mut().unwrap().kind = "file".to_string();
        assert!(admit_plan_artifacts(&plan, sandbox.clone()).is_ok());
        plan.artifacts[0].app_provenance.as_mut().unwrap().kind = "apk".to_string();
        plan.artifacts[0].app_provenance.as_mut().unwrap().app_id = "unknown".to_string();
        let error = admit_plan_artifacts(&plan, sandbox.clone()).unwrap_err();
        assert_eq!(
            error.details["artifactCode"],
            "app_artifact_provenance_invalid"
        );
        plan.artifacts[0].app_provenance.as_mut().unwrap().app_id = "example".to_string();

        plan.artifacts[0].source = ExecutionArtifactSource::RemoteRelease {
            provider: "unsupported".to_string(),
            service_origin: "https://github.com".to_string(),
            repository: "ARMSX2/ARMSX1".to_string(),
            include_prereleases: false,
            asset_pattern: Some(r"^ARMSX1-release-[0-9]{8}-arm64-v8a\.apk$".to_string()),
            invert_asset_pattern: false,
        };
        let error = admit_plan_artifacts(&plan, sandbox.clone()).unwrap_err();
        assert_eq!(
            error.details["artifactCode"],
            "remote_release_policy_invalid"
        );
        assert!(!sandbox.runtime_root.exists());
        assert!(!sandbox.cache_root.exists());

        plan.artifacts[0].source = ExecutionArtifactSource::RemoteRelease {
            provider: "github".to_string(),
            service_origin: "https://github.com".to_string(),
            repository: "ARMSX2/ARMSX1".to_string(),
            include_prereleases: false,
            asset_pattern: None,
            invert_asset_pattern: true,
        };
        let error = admit_plan_artifacts(&plan, sandbox.clone()).unwrap_err();
        assert_eq!(
            error.details["artifactCode"],
            "remote_release_policy_invalid"
        );

        plan.artifacts[0].source = ExecutionArtifactSource::RemoteRelease {
            provider: "github".to_string(),
            service_origin: "https://github.com".to_string(),
            repository: "ARMSX2/ARMSX1".to_string(),
            include_prereleases: false,
            asset_pattern: Some(r"^ARMSX1-release-[0-9]{8}-arm64-v8a\.apk$".to_string()),
            invert_asset_pattern: false,
        };
        plan.artifacts[0].cache = "unknown".to_string();
        let error = admit_plan_artifacts(&plan, sandbox.clone()).unwrap_err();
        assert_eq!(
            error.details["artifactCode"],
            "artifact_cache_mode_unsupported"
        );
        assert!(!sandbox.runtime_root.exists());
        assert!(!sandbox.cache_root.exists());
    }

    #[cfg(unix)]
    #[test]
    fn real_mode_admission_runs_after_target_preflight_without_allocating_on_failure() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let fake_adb = temp.path().join("adb");
        fs::write(
            &fake_adb,
            "#!/bin/sh\nprintf '[ro.product.manufacturer]: [Example]\\n[ro.product.model]: [Example]\\n[ro.build.version.sdk]: [35]\\n'\n",
        )
        .unwrap();
        fs::set_permissions(&fake_adb, fs::Permissions::from_mode(0o755)).unwrap();
        let manager = ExecutionSessionManager::new(SidecarRuntimeConfig {
            runtime_root: temp.path().join("runtime"),
            cache_root: temp.path().join("cache"),
            adb_path: fake_adb.to_string_lossy().into_owned(),
        });
        let mut plan =
            plan_with_artifact("plan.real-rejected", "file:relative/artifact.bin", "none");
        plan.target_device = Some(TargetDeviceBinding {
            serial: "REAL-1".to_string(),
            manufacturer: Some("Example".to_string()),
            model: Some("Example".to_string()),
            android_api_level: Some(35),
        });
        let mut mismatched = plan.clone();
        mismatched.target_device.as_mut().unwrap().model = Some("Different".to_string());
        let mismatch_digest = crate::plan_digest::execution_plan_digest(&mismatched).unwrap();
        let mismatch = manager
            .start(mismatched, mismatch_digest, ExecutionMode::Real, None)
            .unwrap_err();
        assert_eq!(mismatch.code, ApiErrorCode::TargetDeviceMismatch);

        let digest = crate::plan_digest::execution_plan_digest(&plan).unwrap();
        let error = manager
            .start(plan, digest, ExecutionMode::Real, None)
            .unwrap_err();
        assert_eq!(error.details["code"], "artifact_not_ready");
        assert_eq!(error.details["artifactCode"], "artifact_url_invalid");
        assert_eq!(
            manager.get("execution-1").unwrap_err().code,
            ApiErrorCode::UnknownExecution
        );
        assert!(!temp.path().join("runtime").exists());
        assert!(!temp.path().join("cache").exists());

        let mut valid = test_plan("plan.real-after-admission-failure");
        valid.target_device = Some(TargetDeviceBinding {
            serial: "REAL-1".to_string(),
            manufacturer: Some("Example".to_string()),
            model: Some("Example".to_string()),
            android_api_level: Some(35),
        });
        let digest = crate::plan_digest::execution_plan_digest(&valid).unwrap();
        let started = manager
            .start(valid, digest, ExecutionMode::Real, None)
            .unwrap();
        assert_eq!(started["execution"]["executionId"], "execution-1");
        let report = wait_for_terminal(&manager, "execution-1");
        assert_eq!(report["status"], "succeeded");
    }

    #[test]
    fn worker_panic_leaves_terminal_report_and_releases_active_slot() {
        let temp = tempfile::tempdir().unwrap();
        let manager = manager(temp.path());
        let panic_plan = test_plan("__test_execution_worker_panics__");
        let digest = crate::plan_digest::execution_plan_digest(&panic_plan).unwrap();
        let started = manager
            .start(panic_plan, digest, ExecutionMode::DryRun, None)
            .unwrap();
        let execution_id = started["execution"]["executionId"].as_str().unwrap();
        let report = wait_for_terminal(&manager, execution_id);
        assert_eq!(report["status"], "failed");
        assert_eq!(report["errors"][0]["code"], "execution_worker_panicked");

        let next_plan = test_plan("plan.after-panic");
        let digest = crate::plan_digest::execution_plan_digest(&next_plan).unwrap();
        for attempt in 0..100 {
            if manager
                .start(
                    next_plan.clone(),
                    digest.clone(),
                    ExecutionMode::DryRun,
                    None,
                )
                .is_ok()
            {
                return;
            }
            assert!(attempt < 99, "active execution slot was not released");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn worker_panic_marks_only_in_progress_work_failed() {
        let mut plan = test_plan("plan.worker-panic-progress");
        let mut second = plan.steps[0].clone();
        second.id = "recipe.example/second".to_string();
        plan.steps.push(second);
        let digest = crate::plan_digest::execution_plan_digest(&plan).unwrap();
        let execution_id = "execution-panic-progress";
        let mut report = initial_report(execution_id, &plan, &digest, ExecutionMode::Real, None);
        report.recipes[0].steps[0].status = StepExecutionStatus::Running;
        let mut records = HashMap::new();
        records.insert(
            execution_id.to_string(),
            ExecutionRecord {
                report,
                events: Vec::new(),
                cancel_requested: Arc::new(AtomicBool::new(false)),
            },
        );
        let state = Arc::new(Mutex::new(ExecutionState {
            next_execution_id: 1,
            active_execution_id: Some(execution_id.to_string()),
            records,
            ..ExecutionState::default()
        }));

        finish_panicked(&state, execution_id);

        let state = lock(&state);
        let report = &state.records[execution_id].report;
        assert_eq!(
            report.recipes[0].steps[0].status,
            StepExecutionStatus::Failed
        );
        assert_eq!(
            report.recipes[0].steps[1].status,
            StepExecutionStatus::Pending
        );
        assert_eq!(report.recipes[0].status, RecipeExecutionStatus::Failed);
        assert!(report
            .errors
            .iter()
            .any(|issue| issue.code == "execution_operation_uncertain"));
    }

    #[test]
    fn session_cancellation_leaves_never_started_work_pending_for_terminal_projection() {
        let temp = tempfile::tempdir().unwrap();
        let manager = manager(temp.path());
        let mut plan = test_plan("__test_execution_can_cancel__");
        if let ExecutionParamValue::Literal { value } = plan.steps[0]
            .params
            .get_mut("duration_ms")
            .expect("wait duration")
        {
            *value = json!(50);
        }
        let mut second = plan.steps[0].clone();
        second.id = "recipe.example/second".to_string();
        second.name = "Second".to_string();
        plan.steps.push(second);
        let digest = crate::plan_digest::execution_plan_digest(&plan).unwrap();
        let started = manager
            .start(plan, digest, ExecutionMode::DryRun, None)
            .unwrap();
        let execution_id = started["execution"]["executionId"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(manager.cancel(&execution_id).unwrap()["accepted"], true);
        let report = wait_for_terminal(&manager, &execution_id);
        assert_eq!(report["status"], "cancelled");
        let steps = report["recipes"][0]["steps"].as_array().unwrap();
        assert!(steps.iter().any(|step| step["status"] == "pending"));
        assert!(steps.iter().all(|step| step["status"] != "cancelled"));
        let events = manager.events(&execution_id, 0).unwrap();
        assert!(events["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["eventType"] == "cancel_requested"));
    }

    fn eligible_report(status: ExecutionStatus) -> ExecutionReport {
        let mut plan = test_plan("plan.launch");
        plan.steps[0].id = "recipe.example/launch".to_string();
        plan.steps[0].type_name = "launch_app".to_string();
        plan.steps[0].params.clear();
        plan.steps[0].params.insert(
            "package_name".to_string(),
            ExecutionParamValue::Literal {
                value: json!("com.example.app"),
            },
        );
        plan.steps[0].params.insert(
            "activity".to_string(),
            ExecutionParamValue::Literal {
                value: json!(".MainActivity"),
            },
        );
        let mut report = initial_report(
            "execution-launch",
            &plan,
            "digest",
            ExecutionMode::Real,
            None,
        );
        report.status = status;
        report.recipes[0].status = RecipeExecutionStatus::Succeeded;
        report.recipes[0].steps[0].status = StepExecutionStatus::Succeeded;
        report
    }

    fn app_aware_eligible_report(status: ExecutionStatus) -> ExecutionReport {
        let mut report = eligible_report(status);
        report.reviewed_plan.steps[0].app_id = Some("example-app".to_string());
        report.reviewed_plan.steps[0].params.insert(
            "activity".to_string(),
            ExecutionParamValue::Literal {
                value: json!("com.example.app.MainActivity"),
            },
        );
        report
            .reviewed_plan
            .apps
            .push(crate::planner::ExecutionAppSnapshot {
                id: "example-app".to_string(),
                name: "Example App".to_string(),
                description: None,
                category: None,
                package_id: "com.example.app".to_string(),
            });
        report
    }

    #[test]
    fn app_less_reviewed_launch_does_not_establish_launch_candidate() {
        let report = eligible_report(ExecutionStatus::Succeeded);
        assert_eq!(
            eligible_launch_candidate(&report).unwrap_err().code,
            ApiErrorCode::LaunchUnavailable
        );
    }

    #[test]
    fn launch_candidate_is_rederived_without_sidecar_consumption() {
        let report = app_aware_eligible_report(ExecutionStatus::SucceededWithWarnings);
        let first = eligible_launch_candidate(&report).unwrap();
        let second = eligible_launch_candidate(&report).unwrap();
        assert_eq!(
            first,
            (
                "com.example.app".to_string(),
                Some("com.example.app.MainActivity".to_string())
            )
        );
        assert_eq!(first, second);
    }

    #[test]
    fn launch_candidate_rejects_non_success_dynamic_and_ambiguous_plans() {
        let mut failed = app_aware_eligible_report(ExecutionStatus::Failed);
        assert_eq!(
            eligible_launch_candidate(&failed).unwrap_err().code,
            ApiErrorCode::LaunchUnavailable
        );

        failed.status = ExecutionStatus::Succeeded;
        failed.reviewed_plan.steps[0].params.insert(
            "package_name".to_string(),
            ExecutionParamValue::Ref {
                ref_value: "steps.other.outputs.package".to_string(),
            },
        );
        assert!(eligible_launch_candidate(&failed).is_err());

        let mut ambiguous = app_aware_eligible_report(ExecutionStatus::Succeeded);
        let mut second = ambiguous.reviewed_plan.steps[0].clone();
        second.id = "recipe.example/launch-two".to_string();
        second.app_id = Some("other-app".to_string());
        second.params.insert(
            "package_name".to_string(),
            ExecutionParamValue::Literal {
                value: json!("com.example.other"),
            },
        );
        second.params.insert(
            "activity".to_string(),
            ExecutionParamValue::Literal {
                value: json!("com.example.other.MainActivity"),
            },
        );
        ambiguous
            .reviewed_plan
            .apps
            .push(crate::planner::ExecutionAppSnapshot {
                id: "other-app".to_string(),
                name: "Other App".to_string(),
                description: None,
                category: None,
                package_id: "com.example.other".to_string(),
            });
        ambiguous.reviewed_plan.steps.push(second);
        let mut second_report = ambiguous.recipes[0].steps[0].clone();
        second_report.step_id = "recipe.example/launch-two".to_string();
        ambiguous.recipes[0].steps.push(second_report);
        assert!(eligible_launch_candidate(&ambiguous).is_err());
    }

    #[test]
    fn app_aware_launch_candidate_requires_matching_reviewed_snapshot_and_concrete_activity() {
        let mut valid = eligible_report(ExecutionStatus::Succeeded);
        valid.reviewed_plan.steps[0].app_id = Some("example-app".to_string());
        valid.reviewed_plan.steps[0].params.insert(
            "activity".to_string(),
            ExecutionParamValue::Literal {
                value: json!("com.example.app.MainActivity"),
            },
        );
        valid
            .reviewed_plan
            .apps
            .push(crate::planner::ExecutionAppSnapshot {
                id: "example-app".to_string(),
                name: "Example App".to_string(),
                description: None,
                category: None,
                package_id: "com.example.app".to_string(),
            });
        assert_eq!(
            eligible_launch_candidate(&valid).unwrap(),
            (
                "com.example.app".to_string(),
                Some("com.example.app.MainActivity".to_string()),
            )
        );

        let mut invalid = valid.clone();
        invalid.reviewed_plan.apps.clear();
        assert!(eligible_launch_candidate(&invalid).is_err());
        invalid = valid.clone();
        invalid
            .reviewed_plan
            .apps
            .push(invalid.reviewed_plan.apps[0].clone());
        assert!(eligible_launch_candidate(&invalid).is_err());
        invalid = valid.clone();
        invalid.reviewed_plan.steps[0].params.insert(
            "package_name".to_string(),
            ExecutionParamValue::Literal {
                value: json!("com.example.other"),
            },
        );
        assert!(eligible_launch_candidate(&invalid).is_err());
        invalid = valid.clone();
        invalid.reviewed_plan.steps[0]
            .params
            .shift_remove("activity");
        assert!(eligible_launch_candidate(&invalid).is_err());
        invalid = valid.clone();
        invalid.reviewed_plan.steps[0].params.insert(
            "activity".to_string(),
            ExecutionParamValue::Literal {
                value: json!(".MainActivity"),
            },
        );
        assert!(eligible_launch_candidate(&invalid).is_err());
    }

    fn manager(root: &Path) -> ExecutionSessionManager {
        ExecutionSessionManager::new(SidecarRuntimeConfig {
            runtime_root: root.join("runtime"),
            cache_root: root.join("cache"),
            adb_path: "adb".to_string(),
        })
    }

    fn retroarch_config_write_plan(id: &str) -> ExecutionPlan {
        let recipe_id = "app.retroarch.provision";
        let package_id = "com.retroarch.aarch64";
        let artifact = json!({
            "type": "configuration_artifact",
            "schemaVersion": 1,
            "sourceIdentity": {
                "recipeId": recipe_id,
                "kind": "generated",
            },
            "targetIdentity": {
                "appId": "retroarch",
                "packageId": package_id,
                "targetId": "config",
                "target": {
                    "kind": "file",
                    "location": "external_app_data",
                    "path": "files/retroarch.cfg",
                },
            },
        });
        let mut params = OrderedMap::new();
        params.insert(
            "source".to_string(),
            ExecutionParamValue::Literal { value: artifact },
        );
        params.insert(
            "dest".to_string(),
            ExecutionParamValue::Literal {
                value: json!(format!(
                    "/storage/emulated/0/Android/data/{package_id}/files/retroarch.cfg"
                )),
            },
        );
        params.insert(
            "copy_policy".to_string(),
            ExecutionParamValue::Literal {
                value: json!("create_only"),
            },
        );

        let mut plan = test_plan(id);
        plan.source.device_profile_ref = "konkr.pocket_fit".to_string();
        plan.source.selected_recipe_refs = vec![recipe_id.to_string()];
        plan.source.expanded_recipe_refs = vec![recipe_id.to_string()];
        plan.resolved_inputs = vec![ExecutionResolvedInputSnapshot {
            key: format!("{recipe_id}/retroarch_cfg_source"),
            recipe_id: recipe_id.to_string(),
            input_id: "retroarch_cfg_source".to_string(),
            type_name: "string".to_string(),
            value: Some(json!("managed")),
            source: None,
            label: "RetroArch configuration source".to_string(),
            description: None,
            required: true,
            sensitive: false,
            selected_enum_label: None,
        }];
        plan.runtime_capabilities.root_shell = true;
        plan.runtime_capabilities.app_data_write = true;
        plan.recipes = vec![ExecutionRecipeSnapshot {
            id: recipe_id.to_string(),
            name: "RetroArch provisioning".to_string(),
            description: None,
        }];
        plan.apps = vec![ExecutionAppSnapshot {
            id: "retroarch".to_string(),
            name: "RetroArch".to_string(),
            description: None,
            category: None,
            package_id: package_id.to_string(),
        }];
        plan.steps = vec![ExecutionStep {
            id: format!("{recipe_id}/seed_retroarch_cfg"),
            recipe_ref: recipe_id.to_string(),
            app_id: Some("retroarch".to_string()),
            type_name: "copy_files".to_string(),
            name: "Create RetroArch configuration".to_string(),
            note: "Create the reviewed configuration file.".to_string(),
            dependencies: Vec::new(),
            constraints: ExecutionStepConstraints {
                capabilities: vec!["app_data_write".to_string()],
                conflicts_with: Vec::new(),
            },
            permission_plan: None,
            params,
            skip_if: Vec::new(),
            verify: Vec::new(),
        }];
        plan
    }

    #[test]
    fn real_config_create_rejects_invalid_artifact_and_pruned_plan_shapes() {
        let manager = ExecutionSessionManager::default();
        let plan = retroarch_config_write_plan("retroarch-config-create-real-legacy-write");
        assert!(plan.runtime_capabilities.root_shell);
        assert!(plan.runtime_capabilities.app_data_write);
        let digest = crate::plan_digest::execution_plan_digest(&plan).unwrap();

        let error = manager
            .start_with_review_authority(plan, digest, ExecutionMode::Real, None, None, None)
            .expect_err("an incomplete configuration artifact must not be admitted");

        assert_eq!(error.code, ApiErrorCode::InvalidExecutionPlan);
        assert!(error
            .message
            .contains("invalid reviewed RetroArch configuration operation"));
        assert_eq!(error.details["field"], "plan");
        assert!(manager.get("execution-1").is_err());

        let mut pruned_plan =
            retroarch_config_write_plan("retroarch-config-create-real-pruned-configuration");
        pruned_plan.steps.clear();
        let pruned_digest = crate::plan_digest::execution_plan_digest(&pruned_plan).unwrap();
        let pruned_error = manager
            .start_with_review_authority(
                pruned_plan,
                pruned_digest,
                ExecutionMode::Real,
                None,
                None,
                None,
            )
            .expect_err("a selected configuration source must not be pruned at real start");
        assert!(pruned_error.message.contains("operation fence"));
        assert_eq!(pruned_error.details["field"], "operationFence");
        assert!(manager.get("execution-1").is_err());

        let mut jointly_pruned_plan = retroarch_config_write_plan(
            "retroarch-config-create-real-jointly-pruned-configuration",
        );
        jointly_pruned_plan.steps.clear();
        jointly_pruned_plan.resolved_inputs.clear();
        let jointly_pruned_digest =
            crate::plan_digest::execution_plan_digest(&jointly_pruned_plan).unwrap();
        let jointly_pruned_error = manager
            .start_with_review_authority(
                jointly_pruned_plan,
                jointly_pruned_digest,
                ExecutionMode::Real,
                None,
                None,
                None,
            )
            .expect_err(
                "a selected RetroArch configuration recipe with both its input and step pruned must fail closed",
            );
        assert!(jointly_pruned_error.message.contains("operation fence"));
        assert_eq!(jointly_pruned_error.details["field"], "operationFence");
        assert!(manager.get("execution-1").is_err());
    }

    #[test]
    fn config_create_real_execution_gate_excludes_none_and_unrelated_provision_steps() {
        let mut plan =
            retroarch_config_write_plan("retroarch-config-create-real-optional-configuration");
        plan.resolved_inputs[0].value = Some(json!("none"));
        let step = &mut plan.steps[0];
        step.id = "app.retroarch.provision/copy_cores".to_string();
        step.type_name = "copy_files".to_string();
        step.constraints.capabilities = vec!["app_data_write".to_string()];
        step.params.insert(
            "source".to_string(),
            ExecutionParamValue::Literal {
                value: json!({ "type": "path_list", "value": [] }),
            },
        );
        step.params.insert(
            "copy_policy".to_string(),
            ExecutionParamValue::Literal {
                value: json!("merge"),
            },
        );
        step.params.insert(
            "dest".to_string(),
            ExecutionParamValue::Literal {
                value: json!("/data/user/0/com.retroarch.aarch64/cores"),
            },
        );

        assert!(!crate::executor::plan_requires_retroarch_config_write(
            &plan
        ));
    }

    #[test]
    fn renamed_copy_to_retroarch_config_cannot_bypass_real_execution_gate() {
        let manager = ExecutionSessionManager::default();
        let mut plan =
            retroarch_config_write_plan("retroarch-config-create-real-renamed-config-destination");
        plan.resolved_inputs[0].value = Some(json!("none"));
        let step = &mut plan.steps[0];
        step.id = "app.retroarch.provision/copy_cores".to_string();
        step.type_name = "copy_files".to_string();
        step.constraints.capabilities = vec!["app_data_write".to_string()];
        step.params.insert(
            "source".to_string(),
            ExecutionParamValue::Literal {
                value: json!({ "type": "path_list", "value": [] }),
            },
        );
        step.params.insert(
            "copy_policy".to_string(),
            ExecutionParamValue::Literal {
                value: json!("merge"),
            },
        );
        let digest = crate::plan_digest::execution_plan_digest(&plan).unwrap();

        let error = manager
            .start_with_review_authority(plan, digest, ExecutionMode::Real, None, None, None)
            .expect_err("a renamed copy to the config target still requires write evidence");

        assert_eq!(error.code, ApiErrorCode::InvalidExecutionPlan);
        assert!(error.message.contains("RetroArch configuration creation"));
        assert_eq!(error.details["field"], "plan");
        assert!(manager.get("execution-1").is_err());
    }

    #[test]
    fn missing_app_id_does_not_exempt_a_copy_to_the_retroarch_config_destination() {
        let manager = ExecutionSessionManager::default();
        let mut plan =
            retroarch_config_write_plan("retroarch-config-create-real-missing-app-id-destination");
        plan.resolved_inputs[0].value = Some(json!("none"));
        plan.runtime_capabilities.app_data_write = true;
        let step = &mut plan.steps[0];
        step.id = "app.retroarch.provision/copy_cores".to_string();
        step.app_id = None;
        step.type_name = "copy_files".to_string();
        step.constraints.capabilities = vec!["app_data_write".to_string()];
        step.params.insert(
            "source".to_string(),
            ExecutionParamValue::Literal {
                value: json!({ "type": "path_list", "value": [] }),
            },
        );
        step.params.insert(
            "copy_policy".to_string(),
            ExecutionParamValue::Literal {
                value: json!("merge"),
            },
        );
        let digest = crate::plan_digest::execution_plan_digest(&plan).unwrap();
        let error = manager
            .start_with_review_authority(plan, digest, ExecutionMode::Real, None, None, None)
            .expect_err("a missing app id must not bypass the config-target gate");
        assert_eq!(error.code, ApiErrorCode::InvalidExecutionPlan);
        assert!(error.message.contains("RetroArch configuration creation"));
    }

    #[test]
    fn dot_segment_alias_to_retroarch_config_cannot_bypass_real_execution_gate() {
        let manager = ExecutionSessionManager::default();
        let mut plan =
            retroarch_config_write_plan("retroarch-config-create-real-dot-segment-destination");
        plan.resolved_inputs[0].value = Some(json!("none"));
        plan.runtime_capabilities.app_data_write = true;
        let step = &mut plan.steps[0];
        step.id = "app.retroarch.provision/copy_cores".to_string();
        step.type_name = "copy_files".to_string();
        step.constraints.capabilities = vec!["app_data_write".to_string()];
        step.params.insert(
            "source".to_string(),
            ExecutionParamValue::Literal {
                value: json!({ "type": "path_list", "value": [] }),
            },
        );
        step.params.insert(
            "copy_policy".to_string(),
            ExecutionParamValue::Literal {
                value: json!("merge"),
            },
        );
        step.params.insert(
            "dest".to_string(),
            ExecutionParamValue::Literal {
                value: json!(
                    "/storage/emulated/0/Android/data/com.retroarch.aarch64/files/./retroarch.cfg"
                ),
            },
        );
        let digest = crate::plan_digest::execution_plan_digest(&plan).unwrap();
        let error = manager
            .start_with_review_authority(plan, digest, ExecutionMode::Real, None, None, None)
            .expect_err("a dot-segment config alias must not bypass the real-start gate");
        assert_eq!(error.code, ApiErrorCode::InvalidExecutionPlan);
        assert!(error.message.contains("RetroArch configuration creation"));
        assert_eq!(error.details["field"], "plan");
        assert!(manager.get("execution-1").is_err());
    }

    #[test]
    fn normalized_config_aliases_remain_gated_for_both_rooted_profiles() {
        let package_id = "com.retroarch.aarch64";
        let destinations = [
            format!("/storage/emulated/0/Android/data/{package_id}/files/cache/../retroarch.cfg"),
            format!("/storage//emulated/0/Android/data/{package_id}/files/./retroarch.cfg"),
            format!("/sdcard/Android/data/{package_id}/files/retroarch.cfg"),
            format!("/storage/self/primary/Android/data/{package_id}/files/retroarch.cfg"),
            format!("storage/emulated/0/Android/data/{package_id}/files/retroarch.cfg"),
            format!("storage/emulated/0/Android/data/{package_id}/files/cache/../retroarch.cfg"),
        ];

        for profile_ref in ["konkr.pocket_advance", "konkr.pocket_fit"] {
            for destination in &destinations {
                let manager = ExecutionSessionManager::default();
                let mut plan = retroarch_config_write_plan("retroarch-config-create-alias");
                plan.source.device_profile_ref = profile_ref.to_string();
                plan.resolved_inputs[0].value = Some(json!("none"));
                let step = &mut plan.steps[0];
                step.id = "app.retroarch.provision/copy_cores".to_string();
                step.app_id = None;
                step.type_name = "copy_files".to_string();
                step.params.insert(
                    "source".to_string(),
                    ExecutionParamValue::Literal {
                        value: json!({"type": "path_list", "value": []}),
                    },
                );
                step.params.insert(
                    "copy_policy".to_string(),
                    ExecutionParamValue::Literal {
                        value: json!("merge"),
                    },
                );
                step.params.insert(
                    "dest".to_string(),
                    ExecutionParamValue::Literal {
                        value: json!(destination),
                    },
                );

                let digest = crate::plan_digest::execution_plan_digest(&plan).unwrap();
                let error = manager
                    .start_with_review_authority(
                        plan,
                        digest,
                        ExecutionMode::Real,
                        None,
                        None,
                        None,
                    )
                    .expect_err("normalized RetroArch config aliases require write evidence");
                assert_eq!(error.code, ApiErrorCode::InvalidExecutionPlan);
                assert!(error.message.contains("RetroArch configuration creation"));
                assert_eq!(error.details["field"], "plan");
                assert!(manager.get("execution-1").is_err());
            }
        }
    }

    #[test]
    fn root_escaping_generic_copy_is_rejected_by_copy_plan_validation() {
        let package_id = "com.retroarch.aarch64";
        for destination in [
            format!("/../storage/emulated/0/Android/data/{package_id}/files/retroarch.cfg"),
            format!("/../../storage/emulated/0/Android/data/{package_id}/files/retroarch.cfg"),
            format!("../storage/emulated/0/Android/data/{package_id}/files/retroarch.cfg"),
        ] {
            let mut plan = retroarch_config_write_plan("retroarch-config-create-root-escape");
            plan.resolved_inputs[0].value = Some(json!("none"));
            let step = &mut plan.steps[0];
            step.id = "app.retroarch.provision/copy_cores".to_string();
            step.type_name = "copy_files".to_string();
            step.app_id = None;
            step.params.insert(
                "source".to_string(),
                ExecutionParamValue::Literal {
                    value: json!({"type": "path_list", "value": []}),
                },
            );
            step.params.insert(
                "copy_policy".to_string(),
                ExecutionParamValue::Literal {
                    value: json!("merge"),
                },
            );
            step.params.insert(
                "dest".to_string(),
                ExecutionParamValue::Literal {
                    value: json!(destination),
                },
            );

            let error = crate::executor::validate_supported_copy_plan(&plan)
                .expect_err("copy destinations that escape the device root must be rejected");
            assert!(error.contains("destination"), "{error}");
            assert!(error.contains("root"), "{error}");

            let manager = ExecutionSessionManager::default();
            let digest = crate::plan_digest::execution_plan_digest(&plan).unwrap();
            let admission_error = manager
                .start_with_review_authority(plan, digest, ExecutionMode::Real, None, None, None)
                .expect_err("real execution admission must reject before target preflight");
            assert_eq!(admission_error.code, ApiErrorCode::InvalidExecutionPlan);
            assert_eq!(admission_error.details["field"], "plan");
            assert!(manager.get("execution-1").is_err());
        }
    }

    #[test]
    fn observed_slot_is_run_specific_and_released_by_the_production_state_guard() {
        let manager = ExecutionSessionManager::default();
        let nested_manager = manager.clone();
        let (_, observation) = manager
            .test_run_under_observed_slot("run-one", move || {
                assert!(nested_manager
                    .test_run_under_observed_slot("run-two", || ())
                    .is_err());
            })
            .unwrap();
        let released = observation.lock().unwrap().clone();
        assert_eq!(released.run_id, "run-one");
        assert!(released.acquired);
        assert!(released.released);
        let (_, second_observation) = manager
            .test_run_under_observed_slot("run-two", || ())
            .unwrap();
        assert!(second_observation.lock().unwrap().released);
    }

    #[test]
    fn observed_production_slot_releases_after_early_return_and_panic() {
        let manager = ExecutionSessionManager::default();
        let (result, observation) = manager
            .test_run_under_observed_slot("early-return", || Err::<(), _>("expected"))
            .unwrap();
        assert_eq!(result, Err("expected"));
        let observation = observation.lock().unwrap().clone();
        assert!(observation.acquired);
        assert!(observation.released);
        assert!(observation.terminal_cleanup_at_unix.is_some());
        assert!(observation.released_at_unix >= observation.terminal_cleanup_at_unix);

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe({
            let manager = manager.clone();
            move || {
                let _ = manager.test_run_under_observed_slot("panicking-run", || {
                    panic!("intentional slot-guard regression panic")
                });
            }
        }));
        assert!(panicked.is_err());
        assert!(
            manager
                .test_run_under_observed_slot("after-panic", || ())
                .unwrap()
                .1
                .lock()
                .unwrap()
                .released
        );
    }

    #[test]
    fn parallel_run_cannot_satisfy_or_release_another_runs_slot() {
        let manager = ExecutionSessionManager::default();
        let worker_manager = manager.clone();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            worker_manager
                .test_run_under_observed_slot("parallel-one", || {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                })
                .unwrap()
                .1
        });
        entered_rx.recv().unwrap();
        assert!(manager
            .test_run_under_observed_slot("parallel-two", || ())
            .is_err());
        release_tx.send(()).unwrap();
        let first = worker.join().unwrap();
        let first = first.lock().unwrap().clone();
        assert_eq!(first.run_id, "parallel-one");
        assert!(first.released);
        let (_, second) = manager
            .test_run_under_observed_slot("parallel-two", || ())
            .unwrap();
        assert_eq!(second.lock().unwrap().run_id, "parallel-two");
    }

    fn wait_for_terminal(manager: &ExecutionSessionManager, execution_id: &str) -> Value {
        for _ in 0..100 {
            let report = manager.get(execution_id).unwrap()["execution"].clone();
            if report["status"] != "running" {
                return report;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("execution did not become terminal");
    }

    fn test_plan(id: &str) -> ExecutionPlan {
        let mut params = OrderedMap::new();
        params.insert(
            "duration_ms".to_string(),
            ExecutionParamValue::Literal { value: json!(1) },
        );
        ExecutionPlan {
            device_plan: None,
            resolved_inputs: Vec::new(),
            copy_commit_snapshots: Vec::new(),
            id: id.to_string(),
            source: ExecutionPlanSource {
                device_profile_ref: "profile.example".to_string(),
                device_plan_ref: "plan.example".to_string(),
                selected_recipe_refs: vec!["recipe.example".to_string()],
                expanded_recipe_refs: vec!["recipe.example".to_string()],
                catalog: None,
            },
            recipes: vec![ExecutionRecipeSnapshot {
                id: "recipe.example".to_string(),
                name: "Example Recipe".to_string(),
                description: Some("Example description".to_string()),
            }],
            apps: Vec::new(),
            target_device: None,
            device_context: DeviceContext {
                manufacturer: "Example".to_string(),
                model: "Example".to_string(),
                android_version: 14,
                android_api_level: Some(35),
                device_tags: Vec::new(),
                root_shell_mode: None,
            },
            runtime_capabilities: RuntimeCapabilities {
                adb_available: true,
                apk_install: true,
                shared_storage_write: true,
                app_launch: true,
                shell_command: true,
                package_remove_for_user: true,
                root_shell: false,
                app_data_write: false,
                root_shell_route: None,
            },
            inputs: Vec::new(),
            artifacts: Vec::new(),
            steps: vec![ExecutionStep {
                id: "recipe.example/wait".to_string(),
                recipe_ref: "recipe.example".to_string(),
                app_id: None,
                type_name: "wait".to_string(),
                name: "Wait".to_string(),
                note: "Waiting briefly".to_string(),
                dependencies: Vec::new(),
                constraints: ExecutionStepConstraints {
                    capabilities: Vec::new(),
                    conflicts_with: Vec::new(),
                },
                permission_plan: None,
                params,
                skip_if: Vec::new(),
                verify: Vec::new(),
            }],
            schema_version: 1,
            kind: "execution_plan",
        }
    }

    fn plan_with_artifact(id: &str, url: &str, cache: &str) -> ExecutionPlan {
        let mut plan = test_plan(id);
        plan.artifacts.push(ExecutionArtifact {
            id: "recipe.example/artifact".to_string(),
            type_name: "remote_file".to_string(),
            source: ExecutionArtifactSource::RemoteFile {
                url: url.to_string(),
            },
            cache: cache.to_string(),
            app_provenance: None,
        });
        plan
    }

    #[test]
    fn finish_attempt_marks_real_timeout_as_unconfirmed_remote_completion() {
        let plan = test_plan("finish-attempt-real-timeout");
        let report = initial_report(
            "execution-real-timeout",
            &plan,
            "review-digest",
            ExecutionMode::Real,
            None,
        );
        let state = Arc::new(Mutex::new(ExecutionState::default()));
        lock(&state).records.insert(
            "execution-real-timeout".to_string(),
            ExecutionRecord {
                report,
                events: Vec::new(),
                cancel_requested: Arc::new(AtomicBool::new(false)),
            },
        );
        let result = ExecutionRunResult {
            success: false,
            cancelled: false,
            total_steps: 1,
            steps: vec![crate::executor::StepRunRecord {
                step_id: "recipe.example/wait".to_string(),
                status: StepRunStatus::Failed,
                message: Some("ADB operation timed out".to_string()),
                outputs: OrderedMap::new(),
                failure_kind: Some(crate::executor::StepFailureKind::OperationTimedOut),
                cleanup: None,
            }],
            resolved_releases: Vec::new(),
            resolved_artifacts: Vec::new(),
        };

        finish_attempt(&state, "execution-real-timeout", result);

        let state = lock(&state);
        let errors = &state.records["execution-real-timeout"].report.errors;
        assert!(errors
            .iter()
            .any(|issue| issue.code == "operation_timed_out"));
        assert!(errors
            .iter()
            .any(|issue| issue.code == "execution_operation_uncertain"));
    }

    #[test]
    fn finish_attempt_does_not_mark_dry_run_timeout_as_remote_completion_uncertain() {
        let plan = test_plan("finish-attempt-dry-run-timeout");
        let report = initial_report(
            "execution-dry-run-timeout",
            &plan,
            "review-digest",
            ExecutionMode::DryRun,
            None,
        );
        let state = Arc::new(Mutex::new(ExecutionState::default()));
        lock(&state).records.insert(
            "execution-dry-run-timeout".to_string(),
            ExecutionRecord {
                report,
                events: Vec::new(),
                cancel_requested: Arc::new(AtomicBool::new(false)),
            },
        );
        let result = ExecutionRunResult {
            success: false,
            cancelled: false,
            total_steps: 1,
            steps: vec![crate::executor::StepRunRecord {
                step_id: "recipe.example/wait".to_string(),
                status: StepRunStatus::Failed,
                message: Some("simulated operation timed out".to_string()),
                outputs: OrderedMap::new(),
                failure_kind: Some(crate::executor::StepFailureKind::OperationTimedOut),
                cleanup: None,
            }],
            resolved_releases: Vec::new(),
            resolved_artifacts: Vec::new(),
        };

        finish_attempt(&state, "execution-dry-run-timeout", result);

        let state = lock(&state);
        let errors = &state.records["execution-dry-run-timeout"].report.errors;
        assert!(errors
            .iter()
            .any(|issue| issue.code == "operation_timed_out"));
        assert!(!errors
            .iter()
            .any(|issue| issue.code == "execution_operation_uncertain"));
    }

    #[test]
    fn finish_attempt_only_marks_uncertain_copy_when_mutation_or_cleanup_is_unresolved() {
        let cases = [
            (
                "confirmed pre-write failure",
                json!({
                    "succeeded": false,
                    "outcome": "noChange",
                    "destinationMutationAttempted": false,
                }),
                crate::executor::StepFailureKind::OperationFailed,
                false,
            ),
            (
                "pre-write timeout may still be running",
                json!({
                    "succeeded": false,
                    "outcome": "noChange",
                    "destinationMutationAttempted": false,
                }),
                crate::executor::StepFailureKind::OperationTimedOut,
                true,
            ),
            (
                "staging cleanup pending",
                json!({
                    "succeeded": false,
                    "outcome": "uncertain",
                    "destinationMutationAttempted": false,
                    "stagingCleanupError": "cleanup pending",
                }),
                crate::executor::StepFailureKind::OperationTimedOut,
                true,
            ),
            (
                "destination mutation may have started",
                json!({
                    "succeeded": false,
                    "outcome": "uncertain",
                    "destinationMutationAttempted": true,
                }),
                crate::executor::StepFailureKind::OperationTimedOut,
                true,
            ),
        ];

        for (case_name, copy_report, failure_kind, expects_uncertainty) in cases {
            let execution_id = format!("finish-attempt-copy-{case_name}");
            let report = initial_report(
                &execution_id,
                &test_plan(&execution_id),
                "review-digest",
                ExecutionMode::Real,
                None,
            );
            let state = Arc::new(Mutex::new(ExecutionState::default()));
            lock(&state).records.insert(
                execution_id.clone(),
                ExecutionRecord {
                    report,
                    events: Vec::new(),
                    cancel_requested: Arc::new(AtomicBool::new(false)),
                },
            );
            let mut outputs = OrderedMap::new();
            outputs.insert(
                "copy_commit_report".to_string(),
                RuntimeValue {
                    type_name: "copy_commit_report".to_string(),
                    value: copy_report,
                    location: Some("device".to_string()),
                },
            );
            let result = ExecutionRunResult {
                success: false,
                cancelled: false,
                total_steps: 1,
                steps: vec![StepRunRecord {
                    step_id: "recipe.example/wait".to_string(),
                    status: StepRunStatus::Failed,
                    message: Some("device operation timed out".to_string()),
                    outputs,
                    failure_kind: Some(failure_kind),
                    cleanup: None,
                }],
                resolved_releases: Vec::new(),
                resolved_artifacts: Vec::new(),
            };

            finish_attempt(&state, &execution_id, result);

            let state = lock(&state);
            let errors = &state.records[&execution_id].report.errors;
            assert_eq!(
                errors
                    .iter()
                    .any(|issue| issue.code == "operation_timed_out"),
                failure_kind == crate::executor::StepFailureKind::OperationTimedOut,
                "timeout issue did not match failure kind for {case_name}"
            );
            assert_eq!(
                errors
                    .iter()
                    .any(|issue| issue.code == "execution_operation_uncertain"),
                expects_uncertainty,
                "unexpected uncertainty classification for {case_name}"
            );
        }
    }

    #[test]
    fn restricted_plan_authority_is_one_use_and_binds_digest_and_target() {
        let manager = restricted_manager();
        manager.set_runtime_generation(7).unwrap();
        let mut plan = test_plan("restricted-plan");
        let target = target_binding("device-a");
        plan.target_device = Some(target.clone());

        let authority = manager
            .retain_restricted_plan_authority(&plan)
            .expect("the restricted planner should retain its exact result");
        manager
            .consume_restricted_plan_authority(&authority, &plan, Some(&target))
            .expect("the matching plan and target should consume the authority");
        assert!(manager
            .consume_restricted_plan_authority(&authority, &plan, Some(&target))
            .is_err());
    }

    #[test]
    fn restricted_plan_authority_rejects_changed_digest_or_target() {
        let manager = restricted_manager();
        manager.set_runtime_generation(7).unwrap();
        let mut plan = test_plan("restricted-plan");
        let target = target_binding("device-a");
        plan.target_device = Some(target.clone());
        let authority = manager.retain_restricted_plan_authority(&plan).unwrap();

        let mut changed_plan = plan.clone();
        changed_plan.id = "changed-plan".to_string();
        assert!(manager
            .consume_restricted_plan_authority(&authority, &changed_plan, Some(&target))
            .is_err());

        let second_authority = manager.retain_restricted_plan_authority(&plan).unwrap();
        let different_target = target_binding("device-b");
        assert!(manager
            .consume_restricted_plan_authority(&second_authority, &plan, Some(&different_target))
            .is_err());
    }

    #[test]
    fn restricted_plan_authority_cannot_be_replayed_after_sidecar_restart() {
        let first = restricted_manager();
        first.set_runtime_generation(7).unwrap();
        let mut plan = test_plan("restricted-plan");
        let target = target_binding("device-a");
        plan.target_device = Some(target.clone());
        let authority = first.retain_restricted_plan_authority(&plan).unwrap();

        let restarted = restricted_manager();
        restarted.set_runtime_generation(8).unwrap();
        assert!(restarted
            .consume_restricted_plan_authority(&authority, &plan, Some(&target))
            .is_err());
    }

    #[test]
    fn restricted_plan_authority_rejects_unknown_and_evicted_ids() {
        let manager = restricted_manager();
        manager.set_runtime_generation(7).unwrap();
        let mut plan = test_plan("restricted-plan");
        let target = target_binding("device-a");
        plan.target_device = Some(target.clone());

        let authorities = (0..=MAX_PENDING_RESTRICTED_PLAN_AUTHORITIES)
            .map(|_| {
                manager
                    .retain_restricted_plan_authority(&plan)
                    .expect("restricted manager should issue a fresh plan authority")
            })
            .collect::<Vec<_>>();

        assert!(manager
            .consume_restricted_plan_authority("unknown-plan-authority", &plan, Some(&target))
            .is_err());
        assert!(manager
            .consume_restricted_plan_authority(&authorities[0], &plan, Some(&target))
            .is_err());

        let newest = authorities
            .last()
            .expect("at least one authority was retained");
        manager
            .consume_restricted_plan_authority(newest, &plan, Some(&target))
            .expect("the newest retained authority should be usable once");
        assert!(manager
            .consume_restricted_plan_authority(newest, &plan, Some(&target))
            .is_err());
    }

    #[test]
    fn unrestricted_manager_cannot_issue_or_consume_restricted_plan_authority() {
        let manager = ExecutionSessionManager::new(SidecarRuntimeConfig::default());
        let mut plan = test_plan("restricted-plan");
        let target = target_binding("device-a");
        plan.target_device = Some(target.clone());

        assert!(manager.retain_restricted_plan_authority(&plan).is_err());
        assert!(manager
            .consume_restricted_plan_authority("forged-plan-authority", &plan, Some(&target))
            .is_err());
    }

    fn restricted_manager() -> ExecutionSessionManager {
        ExecutionSessionManager::new_with_restriction(
            SidecarRuntimeConfig::default(),
            Some("qualification-build-identity".to_string()),
        )
    }

    fn target_binding(serial: &str) -> TargetDeviceBinding {
        TargetDeviceBinding {
            serial: serial.to_string(),
            manufacturer: Some("Example".to_string()),
            model: Some("Example".to_string()),
            android_api_level: Some(35),
        }
    }
}
