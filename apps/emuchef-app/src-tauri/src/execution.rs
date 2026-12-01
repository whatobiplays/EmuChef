//! Trusted adaptation of retained reviews to simulated and guarded real executions.
//!
//! React supplies only opaque, session-scoped handles. This module owns target
//! and digest revalidation, selects the execution mode inside Tauri, and projects
//! sidecar reports into serial-free, path-safe DTOs.

/// The sidecar owns typed backend execution, while this native boundary retains
/// serialized reviews. Compile the dependency-free classifier from the same
/// source so invalidation cannot reinterpret root requirements independently or
/// expand the public review contract.
#[path = "../../../../crates/emuchef-rust-backend/src/executor/root_requirements.rs"]
mod root_requirements;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager, State};
use tauri_plugin_dialog::{DialogExt, FilePath, MessageDialogButtons, MessageDialogKind};
use uuid::Uuid;

use crate::adb::{AdbRevalidationError, PlatformToolsReadiness};
use crate::commands::{redact_absolute_paths, redact_exact_serial, safe_error, AppState};
use crate::device_observation::{
    qualify_reconciled_current_with_runtime, CurrentQualification, DeviceQualificationState,
};
use crate::device_qualification::{
    RootQualificationKey, RootQualificationState, RootQualificationStore,
};
use crate::handles::{ConfigurationBackupWaiver, DeviceDto, ReviewedPlanSnapshot, SessionHandles};
use crate::sidecar::SidecarState;
use emuchef_rust_backend::operation_fence::{
    self as operation, OperationFenceBinding, OperationFenceOutcome, OperationFencePhase,
    OperationFenceRecord,
};
use emuchef_rust_backend::storage_targets::SetupLocationExecutionLease;

const ROOT_AUTHORITY_FAILURE_AFTER_MUTATION_MARKER: &str =
    "Root authority could not be confirmed after earlier device changes may have occurred.";
const CANCELLED_SAFE_BOUNDARY_TEXT: &str = "This action was cancelled at a safe boundary.";

/// One opaque app handle mapped to the sidecar execution that implements it.
#[derive(Clone, Debug)]
struct ExecutionMapping {
    kind: ExecutionKind,
    public_handle: String,
    sidecar_id: String,
    review_handle: String,
    review: ReviewedPlanSnapshot,
}

#[derive(Clone, Debug)]
struct LaunchActionRecord {
    action_handle: String,
    label: String,
    mapping: ExecutionMapping,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ExecutionKind {
    Simulated,
    Real,
}

/// Identifies one start reservation so a stale caller cannot release a later start.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ExecutionStartReservationToken(u64);

/// Records the reviewed backup preference and configuration operation admitted
/// by one real-execution reservation.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ReviewedBackupPreferenceAdmission {
    reservation_token: ExecutionStartReservationToken,
    review_handle: String,
    plan_digest: String,
    configuration_backup_enabled: bool,
    backup_mode: String,
    operation_binding_digest: String,
}

impl ReviewedBackupPreferenceAdmission {
    fn validate_review(
        &self,
        review_handle: &str,
        review: &ReviewedPlanSnapshot,
    ) -> Result<(), String> {
        let plan = review
            .response
            .get("plan")
            .ok_or_else(|| stale_review("The retained reviewed plan is unavailable."))?;
        let target =
            crate::retroarch_config_write_policy::resolve_retroarch_config_write_target(plan)
                .map_err(|_| {
                    stale_review("The reviewed RetroArch configuration target is invalid.")
                })?;
        if self.review_handle != review_handle
            || !self.plan_digest.eq_ignore_ascii_case(&review.plan_digest)
            || self.configuration_backup_enabled != review.configuration_backup_enabled
            || target.as_ref().map(|target| target.backup_mode.as_str())
                != Some(self.backup_mode.as_str())
        {
            return Err(stale_review(
                "The reviewed backup admission no longer matches this configuration operation.",
            ));
        }
        Ok(())
    }
}

/// Holds the execution and update-activity leases across native confirmation.
/// Dropping it releases only the reservation carrying this exact token.
struct ExecutionStartReservation<'a> {
    state: &'a AppState,
    token: ExecutionStartReservationToken,
    _activity: crate::updates::ActivityLease,
}

impl<'a> ExecutionStartReservation<'a> {
    fn reserve(state: &'a AppState) -> Result<Self, String> {
        let activity = state.update_activity.reserve_execution_start()?;
        let token = {
            let mut executions = state.executions.lock().map_err(|_| {
                safe_error(
                    "execution_state_unavailable",
                    "Real-device execution state is unavailable.",
                )
            })?;
            executions.reserve_start(ExecutionKind::Real).map_err(|()| {
                if executions.has_durable_operation_fence() {
                    safe_error(
                        "execution_quiescence_unconfirmed",
                        "A previous device operation may still be active. New device writes are blocked.",
                    )
                } else {
                    safe_error(
                        "execution_in_progress",
                        "Another execution is already starting or active.",
                    )
                }
            })?
        };
        Ok(Self {
            state,
            token,
            _activity: activity,
        })
    }

    fn token(&self) -> ExecutionStartReservationToken {
        self.token
    }

    fn admit_reviewed_backup_preference(
        &self,
        intent: &NativeConfigurationWriteIntent,
    ) -> Result<ReviewedBackupPreferenceAdmission, String> {
        let mut executions = self.state.executions.lock().map_err(|_| {
            safe_error(
                "execution_state_unavailable",
                "Real-device execution state is unavailable.",
            )
        })?;
        executions.admit_reviewed_backup_preference(self.token, intent)
    }
}

impl Drop for ExecutionStartReservation<'_> {
    fn drop(&mut self) {
        if let Ok(mut executions) = self.state.executions.lock() {
            executions.release_start_if_owned(&self.token);
        }
    }
}

#[derive(Clone, Debug)]
struct StoredExecutionReport {
    report: Value,
    runtime: Value,
    qualification: Option<Value>,
}

/// Sanitized projection of one retained launch action record.
fn retained_launch_action_value(action: &LaunchActionRecord) -> Value {
    json!({
        "handle": action.action_handle,
        "label": action.label,
    })
}

/// Minimal reviewed plan used only by tests that need an in-flight execution
/// store without running a real sidecar execution.
#[cfg(test)]
fn synthetic_in_flight_review() -> ReviewedPlanSnapshot {
    let plan = json!({
        "kind": "execution_plan",
        "id": "plan.test-in-flight",
        "recipes": [],
        "steps": [],
        "target_device": { "serial": "serial-test" },
    });
    ReviewedPlanSnapshot {
        response: json!({ "plan": plan.clone(), "review": { "canExecute": true } }),
        target: json!({ "serial": "serial-test" }),
        catalog_identity: json!({
            "sourceKind": "bundled",
            "sourceId": "catalog",
            "version": "1",
            "contentDigest": { "algorithm": "sha256", "value": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" }
        }),
        plan_digest: canonical_json_digest(&plan).unwrap_or_default(),
        device_handle: "device-test".to_string(),
        qualification_context: None,
        platform_tools_identity: None,
        restricted_execution: None,
        configuration_backup_waiver: None,
        configuration_backup_enabled: true,
        created: std::time::Instant::now(),
        last_access: std::time::Instant::now(),
    }
}

/// Bounded, restart-volatile execution handle state.
///
/// A start reservation prevents concurrent preflight races. At most one active
/// mapping and the latest terminal mapping are retained; terminal replacement
/// drops the older handle permanently.
#[derive(Clone, Debug, PartialEq, Eq)]
struct UnresolvedRealStart {
    runtime_generation: u64,
    attempt_sequence: u64,
    device_handle: String,
    plan_digest: String,
}

impl UnresolvedRealStart {
    fn operation_fence_record(&self) -> OperationFenceRecord {
        let digest_prefix = self.plan_digest.get(..16).unwrap_or("invalid-digest");
        OperationFenceRecord {
            version: 1,
            operation_id: format!(
                "g{}-a{}-{digest_prefix}",
                self.runtime_generation, self.attempt_sequence
            ),
            runtime_generation: self.runtime_generation,
            attempt_sequence: self.attempt_sequence,
            device_handle: self.device_handle.clone(),
            plan_digest: self.plan_digest.clone(),
            phase: OperationFencePhase::Dispatching,
            outcome: None,
            host_cleanup_complete: false,
            target: None,
            backup: None,
        }
    }
}

fn write_durable_operation_fence(
    path: &Path,
    record: &OperationFenceRecord,
) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "operation fence path has no parent directory",
        )
    })?;
    fs::create_dir_all(parent)?;
    operation::write_initial(path, record)
}

#[cfg(unix)]
fn clear_durable_operation_fence_file(
    path: &Path,
    expected_identity: &OperationFenceRecord,
    allow_dispatching: bool,
    requires_remote_quiescence: bool,
) -> Result<(), String> {
    let record = operation::read(path).map_err(|_| {
        safe_error(
            "execution_fence_unavailable",
            "The durable operation fence is malformed or unreadable.",
        )
    })?;
    let phase_is_clearable = if allow_dispatching {
        record.phase == OperationFencePhase::Dispatching
    } else if requires_remote_quiescence {
        record.can_acknowledge_quiescence()
    } else {
        record.phase != OperationFencePhase::CommitPending
    };
    if !record.has_same_identity(expected_identity) || !phase_is_clearable {
        return Err(safe_error(
            "execution_quiescence_unconfirmed",
            "The active device operation has not been reconciled.",
        ));
    }
    let parent = path.parent().ok_or_else(|| {
        safe_error(
            "execution_fence_unavailable",
            "Device-operation state is unavailable. Later device writes remain blocked.",
        )
    })?;
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(safe_error(
                "execution_fence_unavailable",
                "The app could not safely clear device-operation state. Later device writes remain blocked.",
            ));
        }
    }
    if File::open(parent)
        .and_then(|directory| directory.sync_all())
        .is_err()
    {
        let _ = operation::restore_removed(path, &record);
        return Err(safe_error(
            "execution_fence_unavailable",
            "The app could not safely clear device-operation state. Later device writes remain blocked.",
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn clear_durable_operation_fence_file(
    _path: &Path,
    _expected_identity: &OperationFenceRecord,
    _allow_dispatching: bool,
    _requires_remote_quiescence: bool,
) -> Result<(), String> {
    Err(safe_error(
        "execution_fence_unavailable",
        "This platform cannot safely clear device-operation state. Later device writes remain blocked.",
    ))
}

#[derive(Default)]
pub struct ExecutionHandleStore {
    next_setup_location_attempt_sequence: u64,
    next_start_reservation_sequence: u64,
    start_reserved: Option<ExecutionKind>,
    start_reservation_token: Option<ExecutionStartReservationToken>,
    reviewed_backup_preference_admission: Option<ReviewedBackupPreferenceAdmission>,
    // A lost or malformed real-start response leaves the old operation
    // unresolved. This fence grants no execution rights; it keeps restart and
    // later starts blocked until the same request receives terminal evidence.
    unresolved_real_start: Option<UnresolvedRealStart>,
    pending_setup_location_lease: Option<SetupLocationExecutionLease>,
    active: Option<ExecutionMapping>,
    latest_terminal: Option<ExecutionMapping>,
    latest_terminal_report: Option<StoredExecutionReport>,
    latest_lost: Option<(String, Option<ExecutionMapping>)>,
    launch_actions: HashMap<String, LaunchActionRecord>,
    launch_attempts_in_flight: HashSet<String>,
    successful_launches: HashSet<String>,
    consumed_configuration_backup_waivers: HashSet<String>,
    durable_operation_fence_path: Option<PathBuf>,
    durable_operation_fence_active: bool,
    durable_operation_fence_identity: Option<OperationFenceRecord>,
    durable_operation_fence_requires_remote_quiescence: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OperationFenceRecoveryInspection {
    pub record: OperationFenceRecord,
    pub status: &'static str,
    pub guidance: String,
    pub can_acknowledge: bool,
}

/// Path-free recovery details returned to the frontend.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationFenceRecoveryProjection {
    pub record: OperationFenceRecordProjection,
    pub status: &'static str,
    pub guidance: String,
    pub can_acknowledge: bool,
}

/// Reviewed target facts that are safe to show in the recovery view.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationFenceTargetProjection {
    pub operation: String,
    pub app_id: String,
    pub target_id: String,
    pub package_id: String,
    pub android_user_id: u32,
    pub source_sha256: String,
    pub original_file_precondition: OriginalFilePreconditionProjection,
    pub backup_mode: String,
}

/// A verified backup summary with local and device paths removed.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationFenceBackupProjection {
    pub operation: String,
    pub package_id: String,
    pub captured_at_unix_ms: u64,
    pub sha256: String,
    pub length: u64,
}

/// Durable recovery state safe for frontend presentation.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationFenceRecordProjection {
    pub version: u8,
    pub operation_id: String,
    pub runtime_generation: u64,
    pub attempt_sequence: u64,
    pub device_handle: String,
    pub plan_digest: String,
    pub phase: OperationFencePhase,
    pub outcome: Option<OperationFenceOutcome>,
    pub host_cleanup_complete: bool,
    pub target: Option<OperationFenceTargetProjection>,
    pub backup: Option<OperationFenceBackupProjection>,
}

/// Safe summary of the original-file check shown during recovery.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OriginalFilePreconditionProjection {
    pub status: Option<String>,
    pub sha256: Option<String>,
    pub byte_length: Option<u64>,
}

/// Gives one start flow brief access to execution state without keeping its
/// mutex locked while the flow waits on the runtime or the device.
enum ExecutionStoreAccess<'a> {
    Borrowed(&'a mut ExecutionHandleStore),
    Locked {
        store: &'a Mutex<ExecutionHandleStore>,
        token: ExecutionStartReservationToken,
        reviewed_backup_preference_admission: Option<ReviewedBackupPreferenceAdmission>,
    },
}

impl<'a> ExecutionStoreAccess<'a> {
    fn borrowed(store: &'a mut ExecutionHandleStore) -> Self {
        Self::Borrowed(store)
    }

    fn locked(
        store: &'a Mutex<ExecutionHandleStore>,
        token: ExecutionStartReservationToken,
        reviewed_backup_preference_admission: Option<ReviewedBackupPreferenceAdmission>,
    ) -> Self {
        Self::Locked {
            store,
            token,
            reviewed_backup_preference_admission,
        }
    }

    fn with_store<R>(
        &mut self,
        update: impl FnOnce(&mut ExecutionHandleStore) -> R,
    ) -> Result<R, String> {
        match self {
            Self::Borrowed(store) => Ok(update(store)),
            Self::Locked {
                store,
                token,
                reviewed_backup_preference_admission,
            } => {
                let mut store = store.lock().map_err(|_| {
                    safe_error(
                        "execution_state_unavailable",
                        "Real-device execution state is unavailable.",
                    )
                })?;
                if store.start_reservation_token != Some(*token) {
                    return Err(safe_error(
                        "execution_start_reservation_lost",
                        "The current execution start no longer owns its reservation.",
                    ));
                }
                if reviewed_backup_preference_admission
                    .as_ref()
                    .is_some_and(|admission| admission.reservation_token != *token)
                {
                    return Err(safe_error(
                        "execution_start_reservation_lost",
                        "The reviewed backup admission belongs to a different execution reservation.",
                    ));
                }
                if store.reviewed_backup_preference_admission
                    != *reviewed_backup_preference_admission
                {
                    return Err(safe_error(
                        "execution_start_reservation_lost",
                        "The current execution start no longer owns its reviewed backup admission.",
                    ));
                }
                Ok(update(&mut store))
            }
        }
    }

    fn persist_durable_operation_fence(
        &mut self,
        record: &OperationFenceRecord,
        requires_remote_quiescence: bool,
    ) -> Result<(), String> {
        let (path, active) = self.with_store(|store| {
            (
                store.durable_operation_fence_path.clone(),
                store.durable_operation_fence_active,
            )
        })?;
        if active {
            return Err(safe_error(
                "execution_quiescence_unconfirmed",
                "A previous device operation may still be active. New device writes remain blocked.",
            ));
        }
        let Some(path) = path else {
            return Ok(());
        };
        if write_durable_operation_fence(&path, record).is_err() {
            let active = match fs::symlink_metadata(&path) {
                Ok(_) => true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(_) => true,
            };
            let _ = self.with_store(|store| store.durable_operation_fence_active = active);
            return Err(safe_error(
                "execution_fence_unavailable",
                "The app could not safely retain device-operation state. No device operation was started.",
            ));
        }
        self.with_store(|store| store.durable_operation_fence_active = true)?;
        self.with_store(|store| {
            store.durable_operation_fence_identity = Some(record.clone());
            store.durable_operation_fence_requires_remote_quiescence = requires_remote_quiescence;
        })?;
        Ok(())
    }

    fn operation_fence_binding(
        &mut self,
        operation: &UnresolvedRealStart,
    ) -> Result<Option<OperationFenceBinding>, String> {
        let (path, active, identity) = self.with_store(|store| {
            (
                store.durable_operation_fence_path.clone(),
                store.durable_operation_fence_active,
                store.durable_operation_fence_identity.clone(),
            )
        })?;
        let Some(path) = path else {
            return Ok(None);
        };
        let expected = operation.operation_fence_record();
        if !active || identity.as_ref() != Some(&expected) {
            return Err(safe_error(
                "execution_fence_unavailable",
                "The active device operation identity is unavailable.",
            ));
        }
        let durable_record = operation::read(&path).map_err(|_| {
            safe_error(
                "execution_fence_unavailable",
                "The durable device operation record is unreadable.",
            )
        })?;
        if durable_record != expected {
            return Err(safe_error(
                "execution_fence_unavailable",
                "The durable device operation record does not match this attempt.",
            ));
        }
        Ok(Some(OperationFenceBinding {
            path,
            record: expected,
        }))
    }

    fn clear_durable_operation_fence(&mut self) -> Result<(), String> {
        let (path, active, expected_identity) = self.with_store(|store| {
            (
                store.durable_operation_fence_path.clone(),
                store.durable_operation_fence_active,
                store.durable_operation_fence_identity.clone(),
            )
        })?;
        if !active {
            return Ok(());
        }
        let Some(path) = path else {
            return Err(safe_error(
                "execution_fence_unavailable",
                "Device-operation state is unavailable. Later device writes remain blocked.",
            ));
        };
        let Some(expected_identity) = expected_identity else {
            return Err(safe_error(
                "execution_fence_unavailable",
                "The active device operation identity is unavailable.",
            ));
        };
        clear_durable_operation_fence_file(&path, &expected_identity, true, false)?;
        if let Err(error) = self.with_store(|store| {
            store.durable_operation_fence_active = false;
            store.durable_operation_fence_identity = None;
            store.durable_operation_fence_requires_remote_quiescence = false;
        }) {
            let _ = operation::restore_removed(&path, &expected_identity);
            return Err(error);
        }
        Ok(())
    }

    fn retain_unresolved_real_start(
        &mut self,
        operation: UnresolvedRealStart,
    ) -> Result<(), String> {
        self.retain_unresolved_real_start_with_policy(operation, false)
    }

    fn retain_unresolved_real_start_with_policy(
        &mut self,
        operation: UnresolvedRealStart,
        requires_remote_quiescence: bool,
    ) -> Result<(), String> {
        let already_unresolved = self.with_store(|store| store.unresolved_real_start.is_some())?;
        if already_unresolved {
            return Err(runtime_session_lost_error());
        }
        self.persist_durable_operation_fence(
            &operation.operation_fence_record(),
            requires_remote_quiescence,
        )?;
        self.with_store(|store| {
            if store.unresolved_real_start.is_some() {
                return Err(runtime_session_lost_error());
            }
            store.unresolved_real_start = Some(operation);
            Ok(())
        })??;
        Ok(())
    }

    fn release_unrequested_real_start(
        &mut self,
        operation: &UnresolvedRealStart,
    ) -> Result<bool, String> {
        let (eligible, path, active) = self.with_store(|store| {
            let eligible = store.start_reserved == Some(ExecutionKind::Real)
                && store.active.is_none()
                && store.pending_setup_location_lease.is_none()
                && store.unresolved_real_start.as_ref() == Some(operation);
            (
                eligible,
                store.durable_operation_fence_path.clone(),
                store.durable_operation_fence_active,
            )
        })?;
        if !eligible {
            return Ok(false);
        }
        if active {
            let Some(path) = path.as_deref() else {
                return Err(safe_error(
                    "execution_fence_unavailable",
                    "Device-operation state is unavailable. Later device writes remain blocked.",
                ));
            };
            let expected_identity = operation.operation_fence_record();
            clear_durable_operation_fence_file(path, &expected_identity, true, false)?;
        }
        match self.with_store(|store| {
            if store.start_reserved != Some(ExecutionKind::Real)
                || store.active.is_some()
                || store.pending_setup_location_lease.is_some()
                || store.unresolved_real_start.as_ref() != Some(operation)
            {
                return Err(runtime_session_lost_error());
            }
            store.unresolved_real_start = None;
            store.durable_operation_fence_active = false;
            store.durable_operation_fence_identity = None;
            store.release_start();
            Ok(true)
        }) {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(error)) | Err(error) => {
                if active {
                    if let Some(path) = path.as_deref() {
                        let expected_identity = operation.operation_fence_record();
                        let _ = write_durable_operation_fence(path, &expected_identity);
                        let _ = self.with_store(|store| {
                            store.durable_operation_fence_active = true;
                            store.durable_operation_fence_identity = Some(expected_identity);
                        });
                    }
                }
                Err(error)
            }
        }
    }

    fn set_pending_setup_location_lease(
        &mut self,
        lease: Option<SetupLocationExecutionLease>,
    ) -> Result<(), String> {
        self.with_store(|store| store.set_pending_setup_location_lease(lease))?
    }

    fn clear_setup_location_lease_after_revocation(
        &mut self,
        lease: &SetupLocationExecutionLease,
    ) -> Result<bool, String> {
        self.with_store(|store| store.clear_setup_location_lease_after_revocation(lease))
    }

    fn release_start(&mut self) -> Result<(), String> {
        self.with_store(ExecutionHandleStore::release_start)?;
        Ok(())
    }

    fn pending_setup_location_lease_is_none(&mut self) -> Result<bool, String> {
        self.with_store(|store| store.pending_setup_location_lease.is_none())
    }

    fn clear_unresolved_real_start(
        &mut self,
        operation: &UnresolvedRealStart,
    ) -> Result<bool, String> {
        self.with_store(|store| store.clear_unresolved_real_start(operation))
    }

    fn mapping(
        &mut self,
        kind: ExecutionKind,
        public_handle: &str,
        unavailable_message: &str,
    ) -> Result<ExecutionMapping, String> {
        self.with_store(|store| store.mapping(kind, public_handle, unavailable_message))?
    }

    fn consume_configuration_backup_waiver(&mut self, digest: &str) -> Result<(), String> {
        self.with_store(|store| store.consume_configuration_backup_waiver(digest))?
    }
}

impl ExecutionHandleStore {
    pub(crate) fn with_durable_operation_fence(path: PathBuf) -> Self {
        let durable_operation_fence_active = {
            #[cfg(unix)]
            {
                match fs::symlink_metadata(&path) {
                    Ok(_) => true,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                    Err(_) => true,
                }
            }
            #[cfg(not(unix))]
            {
                let _ = path.as_path();
                true
            }
        };
        Self {
            durable_operation_fence_path: Some(path),
            durable_operation_fence_active,
            durable_operation_fence_requires_remote_quiescence: durable_operation_fence_active,
            ..Self::default()
        }
    }

    pub(crate) fn has_durable_operation_fence(&self) -> bool {
        self.durable_operation_fence_active
    }

    /// Reads the retained operation identity and classifies its durable outcome.
    pub(crate) fn inspect_durable_operation_fence(
        &mut self,
    ) -> Result<Option<OperationFenceRecoveryInspection>, String> {
        let Some(path) = self.durable_operation_fence_path.as_deref() else {
            return Ok(None);
        };
        match fs::symlink_metadata(path) {
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && !self.durable_operation_fence_active =>
            {
                return Ok(None)
            }
            Ok(_) => {}
            Err(_) => {
                return Err(safe_error(
                    "execution_fence_unavailable",
                    "The durable operation fence could not be inspected safely.",
                ))
            }
        }
        let record = operation::read(path).map_err(|_| {
            safe_error(
                "execution_fence_unavailable",
                "The durable operation fence is unreadable. Later device writes remain blocked.",
            )
        })?;
        self.durable_operation_fence_active = true;
        self.durable_operation_fence_identity = Some(record.clone());
        self.durable_operation_fence_requires_remote_quiescence = true;
        let (status, guidance) = match (record.phase, record.outcome) {
            (OperationFencePhase::Dispatching, _) => (
                "dispatch_unresolved",
                "Dispatch may still be delayed. Keep device writes blocked until the original attempt reaches a terminal state.",
            ),
            (OperationFencePhase::CommitPending, _) => (
                "write_unresolved",
                "The helper outcome is unresolved. It may still be active or may have stopped without recording a result. Keep device writes blocked.",
            ),
            (OperationFencePhase::RemoteQuiescent, Some(OperationFenceOutcome::NotDispatched)) => (
                "not_dispatched",
                "The backend recorded that no remote helper was dispatched. Review the device before continuing.",
            ),
            (OperationFencePhase::RemoteQuiescent, Some(OperationFenceOutcome::VerifiedWrite)) => (
                "write_verified",
                "The helper verified the reviewed target bytes and reached a terminal state. Review the device before continuing.",
            ),
            (
                OperationFencePhase::RemoteQuiescent,
                Some(OperationFenceOutcome::AbortedBeforeWrite),
            ) => (
                "write_aborted",
                "The helper stopped before changing the target. Review the device before continuing.",
            ),
            (
                OperationFencePhase::RemoteQuiescent,
                Some(OperationFenceOutcome::PartialWriteTerminal),
            ) => (
                "partial_write_terminal",
                "The helper reported a terminal failure after changing the target. It is no longer writing. Use the verified private backup for manual recovery.",
            ),
            (OperationFencePhase::RemoteQuiescent, None) => (
                "quiescence_outcome_missing",
                "This fence does not record a verified terminal outcome. Keep device writes blocked.",
            ),
        };
        let guidance = if status == "partial_write_terminal" {
            record.backup.as_ref().map_or_else(
            || {
                "The helper reported terminal failure after changing the target. No verified private backup is recorded; keep the report and use manual recovery.".to_string()
            },
            |backup| {
                format!(
                    "The helper reported terminal failure after changing the target. It is no longer writing. For manual recovery, use the verified private backup at {} ({} bytes, SHA-256 {}) for {} at {}.",
                    backup.path,
                    backup.length,
                    backup.sha256,
                    backup.package_id,
                    backup.target_path,
                )
            },
        )
        } else {
            guidance.to_string()
        };
        Ok(Some(OperationFenceRecoveryInspection {
            can_acknowledge: record.can_acknowledge_quiescence(),
            record,
            status,
            guidance,
        }))
    }

    /// Clears a fence only when the exact inspected terminal outcome is unchanged.
    pub(crate) fn acknowledge_durable_operation_fence(
        &mut self,
        expected_record: &OperationFenceRecord,
    ) -> Result<(), String> {
        if !expected_record.can_acknowledge_quiescence() {
            return Err(safe_error(
                "execution_quiescence_unconfirmed",
                "The inspected operation has no confirmed quiescent outcome.",
            ));
        }
        let inspection = self.inspect_durable_operation_fence()?.ok_or_else(|| {
            safe_error(
                "execution_fence_unavailable",
                "No retained operation fence was found.",
            )
        })?;
        if !inspection.can_acknowledge || inspection.record != *expected_record {
            return Err(safe_error(
                "execution_quiescence_unconfirmed",
                "The operation fence changed after inspection. Review its current state before acknowledging it.",
            ));
        }
        let path = self
            .durable_operation_fence_path
            .as_deref()
            .ok_or_else(|| {
                safe_error(
                    "execution_fence_unavailable",
                    "Operation-fence storage is unavailable.",
                )
            })?;
        clear_durable_operation_fence_file(path, expected_record, false, true)?;
        self.durable_operation_fence_active = false;
        self.durable_operation_fence_identity = None;
        self.durable_operation_fence_requires_remote_quiescence = false;
        Ok(())
    }

    pub(crate) fn profile_change_allowed(&self) -> bool {
        !self.has_in_flight() && self.pending_setup_location_lease.is_none()
    }

    pub fn has_in_flight(&self) -> bool {
        self.start_reserved.is_some()
            || self.active.is_some()
            || self.unresolved_real_start.is_some()
            || self.durable_operation_fence_active
    }

    fn consume_configuration_backup_waiver(&mut self, digest: &str) -> Result<(), String> {
        if !is_lowercase_sha256(digest) {
            return Err(stale_review("The reviewed backup waiver is invalid."));
        }
        if !self
            .consumed_configuration_backup_waivers
            .insert(digest.to_string())
        {
            return Err(stale_review(
                "This one-time backup waiver has already been used. Prepare a fresh review.",
            ));
        }
        Ok(())
    }

    /// Whether the shared execution slot is currently owned by a real start
    /// reservation or an admitted real execution. Qualification checkpoints use
    /// this to keep prerequisite observations ordered before real execution
    /// admission. Simulated runs never mutate the device and do not block them.
    pub(crate) fn real_in_flight(&self) -> bool {
        self.start_reserved == Some(ExecutionKind::Real)
            || self.unresolved_real_start.is_some()
            || self.pending_setup_location_lease.is_some()
            || self.durable_operation_fence_active
            || self
                .active
                .as_ref()
                .is_some_and(|mapping| mapping.kind == ExecutionKind::Real)
    }

    pub fn reset(&mut self) {
        let next_setup_location_attempt_sequence = self.next_setup_location_attempt_sequence;
        let next_start_reservation_sequence = self.next_start_reservation_sequence;
        let unresolved_real_start = self.unresolved_real_start.clone();
        let pending_setup_location_lease = self.pending_setup_location_lease.clone();
        let durable_operation_fence_path = self.durable_operation_fence_path.clone();
        let durable_operation_fence_active = self.durable_operation_fence_active;
        let durable_operation_fence_identity = self.durable_operation_fence_identity.clone();
        let durable_operation_fence_requires_remote_quiescence =
            self.durable_operation_fence_requires_remote_quiescence;
        let consumed_configuration_backup_waivers =
            self.consumed_configuration_backup_waivers.clone();
        *self = Self::default();
        self.next_setup_location_attempt_sequence = next_setup_location_attempt_sequence;
        self.next_start_reservation_sequence = next_start_reservation_sequence;
        self.unresolved_real_start = unresolved_real_start;
        self.pending_setup_location_lease = pending_setup_location_lease;
        self.durable_operation_fence_path = durable_operation_fence_path;
        self.durable_operation_fence_active = durable_operation_fence_active;
        self.durable_operation_fence_identity = durable_operation_fence_identity;
        self.durable_operation_fence_requires_remote_quiescence =
            durable_operation_fence_requires_remote_quiescence;
        self.consumed_configuration_backup_waivers = consumed_configuration_backup_waivers;
    }

    fn retain_unresolved_real_start(
        &mut self,
        operation: UnresolvedRealStart,
    ) -> Result<(), String> {
        self.retain_unresolved_real_start_with_policy(operation, false)
    }

    fn retain_unresolved_real_start_with_policy(
        &mut self,
        operation: UnresolvedRealStart,
        requires_remote_quiescence: bool,
    ) -> Result<(), String> {
        if self.unresolved_real_start.is_some() {
            return Err(runtime_session_lost_error());
        }
        self.persist_durable_operation_fence(
            &operation.operation_fence_record(),
            requires_remote_quiescence,
        )?;
        self.unresolved_real_start = Some(operation);
        Ok(())
    }

    fn clear_unresolved_real_start(&mut self, operation: &UnresolvedRealStart) -> bool {
        if self.unresolved_real_start.as_ref() != Some(operation) {
            return false;
        }
        self.unresolved_real_start = None;
        true
    }

    /// Clears a matching start fence while the attempt is still reserved and no worker or lease exists.
    /// If the durable marker cannot be cleared, the reservation remains in place.
    fn release_unrequested_real_start(
        &mut self,
        operation: &UnresolvedRealStart,
    ) -> Result<bool, String> {
        if self.start_reserved != Some(ExecutionKind::Real)
            || self.active.is_some()
            || self.pending_setup_location_lease.is_some()
            || self.unresolved_real_start.as_ref() != Some(operation)
        {
            return Ok(false);
        }
        self.clear_unrequested_operation_fence()?;
        if !self.clear_unresolved_real_start(operation) {
            return Ok(false);
        }
        self.release_start();
        Ok(true)
    }

    fn persist_durable_operation_fence(
        &mut self,
        record: &OperationFenceRecord,
        requires_remote_quiescence: bool,
    ) -> Result<(), String> {
        let Some(path) = self.durable_operation_fence_path.as_deref() else {
            return Ok(());
        };
        if self.durable_operation_fence_active {
            return Err(safe_error(
                "execution_quiescence_unconfirmed",
                "A previous device operation may still be active. New device writes remain blocked.",
            ));
        }

        match write_durable_operation_fence(path, record) {
            Ok(()) => {
                self.durable_operation_fence_active = true;
                self.durable_operation_fence_identity = Some(record.clone());
                self.durable_operation_fence_requires_remote_quiescence =
                    requires_remote_quiescence;
                Ok(())
            }
            Err(_) => {
                self.durable_operation_fence_active = match fs::symlink_metadata(path) {
                    Ok(_) => true,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                    Err(_) => true,
                };
                Err(safe_error(
                    "execution_fence_unavailable",
                    "The app could not safely retain device-operation state. No device operation was started.",
                ))
            }
        }
    }

    fn clear_durable_operation_fence(&mut self) -> Result<(), String> {
        self.clear_durable_operation_fence_in_phase(false)
    }

    fn clear_unrequested_operation_fence(&mut self) -> Result<(), String> {
        self.clear_durable_operation_fence_in_phase(true)
    }

    fn clear_durable_operation_fence_in_phase(
        &mut self,
        allow_dispatching: bool,
    ) -> Result<(), String> {
        if !self.durable_operation_fence_active {
            return Ok(());
        }
        let Some(path) = self.durable_operation_fence_path.as_deref() else {
            return Err(safe_error(
                "execution_fence_unavailable",
                "Device-operation state is unavailable. Later device writes remain blocked.",
            ));
        };
        let expected_identity = self
            .durable_operation_fence_identity
            .as_ref()
            .ok_or_else(|| {
                safe_error(
                    "execution_fence_unavailable",
                    "The active device operation identity is unavailable.",
                )
            })?
            .clone();
        clear_durable_operation_fence_file(
            path,
            &expected_identity,
            allow_dispatching,
            self.durable_operation_fence_requires_remote_quiescence,
        )?;
        self.durable_operation_fence_active = false;
        self.durable_operation_fence_identity = None;
        self.durable_operation_fence_requires_remote_quiescence = false;
        Ok(())
    }

    fn issue_setup_location_attempt_sequence(&mut self) -> Result<u64, String> {
        self.next_setup_location_attempt_sequence = self
            .next_setup_location_attempt_sequence
            .checked_add(1)
            .ok_or_else(|| {
                safe_error(
                    "setup_location_session_unavailable",
                    "Current Setup Location execution authority is unavailable.",
                )
            })?;
        Ok(self.next_setup_location_attempt_sequence)
    }

    pub(crate) fn setup_location_lease(&self) -> Option<SetupLocationExecutionLease> {
        self.pending_setup_location_lease.clone()
    }

    pub(crate) fn clear_setup_location_lease_after_revocation(
        &mut self,
        lease: &SetupLocationExecutionLease,
    ) -> bool {
        if self.pending_setup_location_lease.as_ref() != Some(lease) {
            return false;
        }
        self.pending_setup_location_lease = None;
        true
    }

    #[cfg(test)]
    pub(crate) fn set_test_setup_location_lease(&mut self, lease: SetupLocationExecutionLease) {
        self.pending_setup_location_lease = Some(lease);
    }

    fn set_pending_setup_location_lease(
        &mut self,
        lease: Option<SetupLocationExecutionLease>,
    ) -> Result<(), String> {
        if self.start_reserved != Some(ExecutionKind::Real) {
            return Err(safe_error(
                "execution_state_unavailable",
                "Real-device execution state unavailable.",
            ));
        }
        self.pending_setup_location_lease = lease;
        Ok(())
    }

    /// Return aggregate-only execution retention state for support diagnostics.
    pub fn support_summary(&self, sidecar: &SidecarState) -> Value {
        let latest_terminal = self.latest_terminal.as_ref().and_then(|mapping| {
            let response = runtime_request(
                sidecar,
                "getExecution",
                json!({ "executionId": mapping.sidecar_id }),
            )
            .ok()?;
            let report = response.get("execution")?;
            Some(json!({
                "mode": match mapping.kind {
                    ExecutionKind::Simulated => "simulated",
                    ExecutionKind::Real => "real",
                },
                "status": allowlisted_real_string(
                    report.get("status"),
                    &["succeeded", "succeeded_with_warnings", "failed", "cancelled"],
                    "failed",
                ),
                "completion": if mapping.kind == ExecutionKind::Real {
                    let (
                        identity_failure_count,
                        post_identity_marker,
                        root_failure_count,
                        root_marker,
                    ) = real_projection_facts(report);
                    completion_summary_with_identity_state(
                        report,
                        true,
                        identity_failure_count,
                        post_identity_marker,
                        root_failure_count,
                        root_marker,
                    )
                } else {
                    completion_summary(report, false)
                },
            }))
        });
        json!({
            "startingOrActive": self.has_in_flight(),
            "retainedTerminalCount": usize::from(latest_terminal.is_some()),
            "latestTerminal": latest_terminal,
        })
    }

    fn reserve_start(&mut self, kind: ExecutionKind) -> Result<ExecutionStartReservationToken, ()> {
        if self.start_reserved.is_some()
            || self.active.is_some()
            || self.unresolved_real_start.is_some()
            || self.pending_setup_location_lease.is_some()
            || self.durable_operation_fence_active
        {
            return Err(());
        }
        self.next_start_reservation_sequence = self
            .next_start_reservation_sequence
            .checked_add(1)
            .ok_or(())?;
        let token = ExecutionStartReservationToken(self.next_start_reservation_sequence);
        self.start_reserved = Some(kind);
        self.start_reservation_token = Some(token);
        Ok(token)
    }

    fn admit_reviewed_backup_preference(
        &mut self,
        token: ExecutionStartReservationToken,
        intent: &NativeConfigurationWriteIntent,
    ) -> Result<ReviewedBackupPreferenceAdmission, String> {
        if self.start_reserved != Some(ExecutionKind::Real)
            || self.start_reservation_token != Some(token)
            || self.reviewed_backup_preference_admission.is_some()
        {
            return Err(safe_error(
                "execution_start_reservation_lost",
                "The current execution start no longer owns its reviewed backup admission.",
            ));
        }
        let admission = ReviewedBackupPreferenceAdmission {
            reservation_token: token,
            review_handle: intent.review_handle.clone(),
            plan_digest: intent.plan_digest.clone(),
            configuration_backup_enabled: intent.configuration_backup_enabled,
            backup_mode: intent.backup_mode.clone(),
            operation_binding_digest: intent.preference_admission_binding_digest()?,
        };
        self.reviewed_backup_preference_admission = Some(admission.clone());
        Ok(admission)
    }

    fn release_start_if_owned(&mut self, token: &ExecutionStartReservationToken) -> bool {
        if self.start_reservation_token.as_ref() != Some(token) {
            return false;
        }
        self.release_start();
        self.start_reservation_token.as_ref() != Some(token)
    }

    fn release_start(&mut self) {
        if self.active.is_none()
            && (self.pending_setup_location_lease.is_some()
                || self.unresolved_real_start.is_some()
                || self.durable_operation_fence_active)
        {
            return;
        }
        self.start_reserved = None;
        self.start_reservation_token = None;
        self.reviewed_backup_preference_admission = None;
        if self.active.is_none() {
            self.pending_setup_location_lease = None;
        }
    }

    /// Place the store directly into one of the two in-flight states so
    /// regression tests can prove that authoritative product mutations reject
    /// new work while a real execution is starting or active. Reproducing the
    /// states directly keeps the tests deterministic: a live start performs
    /// device work between its reservation and its terminal state.
    #[cfg(test)]
    pub(crate) fn force_in_flight_for_test(&mut self, active: bool) {
        let kind = ExecutionKind::Real;
        self.start_reserved = Some(kind);
        self.start_reservation_token = None;
        if active {
            self.start_reserved = None;
            self.active = Some(ExecutionMapping {
                kind,
                public_handle: "execution_test_active".to_string(),
                sidecar_id: "sidecar-test".to_string(),
                review_handle: "review-test".to_string(),
                review: synthetic_in_flight_review(),
            });
        }
    }

    fn bind_started(
        &mut self,
        kind: ExecutionKind,
        sidecar_id: String,
        review_handle: String,
        review: ReviewedPlanSnapshot,
    ) -> ExecutionMapping {
        debug_assert_eq!(self.start_reserved, Some(kind));
        let mapping = ExecutionMapping {
            kind,
            public_handle: format!("execution_{}", Uuid::new_v4().simple()),
            sidecar_id,
            review_handle,
            review,
        };
        self.start_reserved = None;
        self.start_reservation_token = None;
        self.reviewed_backup_preference_admission = None;
        self.active = Some(mapping.clone());
        mapping
    }

    fn mapping(
        &self,
        kind: ExecutionKind,
        public_handle: &str,
        unavailable_message: &str,
    ) -> Result<ExecutionMapping, String> {
        self.active
            .as_ref()
            .filter(|mapping| mapping.kind == kind && mapping.public_handle == public_handle)
            .or_else(|| {
                self.latest_terminal.as_ref().filter(|mapping| {
                    mapping.kind == kind && mapping.public_handle == public_handle
                })
            })
            .cloned()
            .ok_or_else(|| safe_error("execution_unavailable", unavailable_message))
    }

    fn mapping_any(&self, public_handle: &str) -> Result<ExecutionMapping, String> {
        self.active
            .as_ref()
            .filter(|mapping| mapping.public_handle == public_handle)
            .or_else(|| {
                self.latest_terminal
                    .as_ref()
                    .filter(|mapping| mapping.public_handle == public_handle)
            })
            .cloned()
            .ok_or_else(|| {
                safe_error(
                    "execution_unavailable",
                    "This execution report is no longer available in this app session.",
                )
            })
    }

    #[cfg(test)]
    fn mark_terminal(&mut self, kind: ExecutionKind, public_handle: &str) -> bool {
        self.promote_active_to_terminal(kind, public_handle, None)
    }

    fn mark_terminal_with_report(
        &mut self,
        kind: ExecutionKind,
        public_handle: &str,
        report: Value,
        runtime: Value,
    ) -> bool {
        self.mark_terminal_with_qualification_report(kind, public_handle, report, runtime, None)
    }

    fn mark_terminal_with_qualification_report(
        &mut self,
        kind: ExecutionKind,
        public_handle: &str,
        report: Value,
        runtime: Value,
        qualification: Option<Value>,
    ) -> bool {
        self.promote_active_to_terminal(
            kind,
            public_handle,
            Some(StoredExecutionReport {
                report,
                runtime,
                qualification,
            }),
        )
    }

    fn promote_active_to_terminal(
        &mut self,
        kind: ExecutionKind,
        public_handle: &str,
        report: Option<StoredExecutionReport>,
    ) -> bool {
        if self
            .active
            .as_ref()
            .is_some_and(|mapping| mapping.kind == kind && mapping.public_handle == public_handle)
        {
            let retain_setup_location_lease = report.as_ref().is_some_and(|stored| {
                !report_confirms_terminal_status(&stored.report)
                    || report_has_uncertain_device_operation(&stored.report)
            });
            if report.as_ref().is_some_and(|stored| {
                report_confirms_terminal_status(&stored.report)
                    && !report_has_uncertain_device_operation(&stored.report)
            }) {
                let _ = self.clear_durable_operation_fence();
            }
            if let Some(previous) = self.latest_terminal.as_ref() {
                let previous_handle = previous.public_handle.clone();
                self.discard_launch_actions_for_execution(&previous_handle);
                self.successful_launches.remove(&previous_handle);
            }
            self.latest_terminal = self.active.take();
            self.latest_terminal_report = report;
            if !retain_setup_location_lease {
                self.pending_setup_location_lease = None;
            }
            return true;
        }
        false
    }

    #[cfg(test)]
    fn set_terminal_report_runtime(
        &mut self,
        public_handle: &str,
        runtime: Value,
    ) -> Result<(), String> {
        let is_matching_terminal = self
            .latest_terminal
            .as_ref()
            .is_some_and(|mapping| mapping.public_handle == public_handle);
        if !is_matching_terminal {
            return Err(safe_error(
                "report_unavailable",
                "This execution report is no longer available in this app session.",
            ));
        }
        let Some(report) = self.latest_terminal_report.as_mut() else {
            return Err(safe_error(
                "report_unavailable",
                "This execution report could not be prepared.",
            ));
        };
        report.runtime = runtime;
        Ok(())
    }

    fn terminal_report(&self, public_handle: &str) -> Result<StoredExecutionReport, String> {
        let is_matching_terminal = self
            .latest_terminal
            .as_ref()
            .is_some_and(|mapping| mapping.public_handle == public_handle);
        if !is_matching_terminal {
            return Err(safe_error(
                "report_unavailable",
                "This execution report is no longer available in this app session.",
            ));
        }
        self.latest_terminal_report.clone().ok_or_else(|| {
            safe_error(
                "report_unavailable",
                "This execution report could not be prepared.",
            )
        })
    }

    fn launch_action(&mut self, mapping: &ExecutionMapping, report: &Value) -> Option<Value> {
        if self.successful_launches.contains(&mapping.public_handle)
            || self
                .launch_attempts_in_flight
                .contains(&mapping.public_handle)
        {
            return None;
        }
        if let Some(existing) = self
            .launch_actions
            .values()
            .find(|action| action.mapping.public_handle == mapping.public_handle)
        {
            return Some(retained_launch_action_value(existing));
        }
        let label = eligible_launch_label(mapping, report)?;
        let action_handle = format!("launch_{}", Uuid::new_v4().simple());
        self.launch_actions.insert(
            action_handle.clone(),
            LaunchActionRecord {
                action_handle: action_handle.clone(),
                label: label.clone(),
                mapping: mapping.clone(),
            },
        );
        Some(json!({ "handle": action_handle, "label": label }))
    }

    /// Read the retained launch action for one execution without minting a new
    /// one. UI reads are pure projections and never create product state.
    fn retained_launch_action(&self, public_handle: &str) -> Option<Value> {
        if self.successful_launches.contains(public_handle)
            || self.launch_attempts_in_flight.contains(public_handle)
        {
            return None;
        }
        self.launch_actions
            .values()
            .find(|action| action.mapping.public_handle == public_handle)
            .map(retained_launch_action_value)
    }

    /// Whether one terminal transition is already retained for this execution.
    fn terminal_retained(&self, kind: ExecutionKind, public_handle: &str) -> bool {
        self.is_lost(public_handle)
            || self.latest_terminal.as_ref().is_some_and(|mapping| {
                mapping.kind == kind
                    && mapping.public_handle == public_handle
                    && self.latest_terminal_report.is_some()
            })
    }

    /// Check whether the exact real mapping still owns the active execution
    /// slot. A captured mapping stops being authority as soon as it is removed
    /// or replaced, even if a delayed runtime response still names its handle.
    fn owns_active_mapping(&self, expected: &ExecutionMapping) -> bool {
        self.active.as_ref().is_some_and(|current| {
            current.kind == expected.kind
                && current.public_handle == expected.public_handle
                && current.sidecar_id == expected.sidecar_id
                && current.review_handle == expected.review_handle
                && current.review.device_handle == expected.review.device_handle
                && current.review.plan_digest == expected.review.plan_digest
        })
    }

    fn is_lost(&self, public_handle: &str) -> bool {
        self.latest_lost
            .as_ref()
            .is_some_and(|(handle, _)| handle == public_handle)
    }

    fn lost_mapping(&self, public_handle: &str) -> Option<ExecutionMapping> {
        self.latest_lost
            .as_ref()
            .filter(|(handle, _)| handle == public_handle)
            .and_then(|(_, mapping)| mapping.clone())
    }

    fn mark_lost(&mut self, public_handle: &str, mapping: Option<ExecutionMapping>) {
        self.forget_mapping(ExecutionKind::Real, public_handle);
        self.pending_setup_location_lease = None;
        self.latest_lost = Some((public_handle.to_string(), mapping));
    }

    /// Atomically remove one opaque action before any external revalidation or ADB work.
    fn consume_launch_action(&mut self, action_handle: &str) -> Result<LaunchActionRecord, String> {
        let action = self.launch_actions.remove(action_handle).ok_or_else(|| {
            safe_error(
                "launch_unavailable",
                "This launch action is unavailable. Refresh the completed execution before trying again.",
            )
        })?;
        if self
            .launch_attempts_in_flight
            .contains(&action.mapping.public_handle)
        {
            self.launch_actions
                .insert(action.action_handle.clone(), action);
            return Err(launch_unavailable());
        }
        self.launch_attempts_in_flight
            .insert(action.mapping.public_handle.clone());
        Ok(action)
    }

    /// Complete a consumed launch action after validation or launch failed.
    /// Reissue exactly one fresh opaque action only while the retained terminal
    /// execution and its product report still authorize the same launch.
    fn complete_failed_launch(&mut self, consumed: &LaunchActionRecord) -> Option<Value> {
        let public_handle = &consumed.mapping.public_handle;
        self.launch_attempts_in_flight.remove(public_handle);
        if self.successful_launches.contains(public_handle)
            || self.is_lost(public_handle)
            || !self.latest_terminal.as_ref().is_some_and(|mapping| {
                mapping.kind == consumed.mapping.kind && mapping.public_handle == *public_handle
            })
        {
            return None;
        }
        let report = self.latest_terminal_report.as_ref()?;
        if eligible_launch_label(&consumed.mapping, &report.report).as_deref()
            != Some(consumed.label.as_str())
        {
            return None;
        }
        if let Some(existing) = self
            .launch_actions
            .values()
            .find(|action| action.mapping.public_handle == *public_handle)
        {
            return Some(retained_launch_action_value(existing));
        }
        let action_handle = format!("launch_{}", Uuid::new_v4().simple());
        let replacement = LaunchActionRecord {
            action_handle: action_handle.clone(),
            label: consumed.label.clone(),
            mapping: consumed.mapping.clone(),
        };
        self.launch_actions
            .insert(action_handle.clone(), replacement);
        Some(json!({ "handle": action_handle, "label": consumed.label }))
    }

    fn mark_launch_succeeded(&mut self, public_handle: &str) {
        self.launch_attempts_in_flight.remove(public_handle);
        self.successful_launches.insert(public_handle.to_string());
        self.discard_launch_actions_for_execution(public_handle);
    }

    fn discard_launch_actions_for_execution(&mut self, public_handle: &str) {
        self.launch_actions
            .retain(|_, action| action.mapping.public_handle != public_handle);
        self.launch_attempts_in_flight.remove(public_handle);
    }

    fn forget_mapping(
        &mut self,
        kind: ExecutionKind,
        public_handle: &str,
    ) -> Option<ExecutionMapping> {
        if self
            .active
            .as_ref()
            .is_some_and(|mapping| mapping.kind == kind && mapping.public_handle == public_handle)
        {
            self.discard_launch_actions_for_execution(public_handle);
            self.successful_launches.remove(public_handle);
            let mapping = self.active.take();
            self.pending_setup_location_lease = None;
            return mapping;
        }
        if self
            .latest_terminal
            .as_ref()
            .is_some_and(|mapping| mapping.kind == kind && mapping.public_handle == public_handle)
        {
            self.discard_launch_actions_for_execution(public_handle);
            self.successful_launches.remove(public_handle);
            self.latest_terminal_report = None;
            return self.latest_terminal.take();
        }
        None
    }

    fn forget_active(&mut self, kind: ExecutionKind, public_handle: &str) {
        if self
            .active
            .as_ref()
            .is_some_and(|mapping| mapping.kind == kind && mapping.public_handle == public_handle)
        {
            self.discard_launch_actions_for_execution(public_handle);
            self.successful_launches.remove(public_handle);
            self.active = None;
        }
    }
}

pub(crate) trait RuntimeRequester {
    fn request(&self, request_type: &str, payload: Value) -> Result<Value, String>;

    fn request_with_trusted_claims(
        &self,
        request_type: &str,
        payload: Value,
        claims: Option<Value>,
    ) -> Result<Value, String> {
        if claims.is_some() {
            return Err("Native configuration authorization is unavailable.".to_string());
        }
        self.request(request_type, payload)
    }

    fn generation(&self) -> Option<u64> {
        None
    }
}

impl RuntimeRequester for SidecarState {
    fn request(&self, request_type: &str, payload: Value) -> Result<Value, String> {
        SidecarState::request(self, request_type, payload)
    }

    fn generation(&self) -> Option<u64> {
        self.try_generation().ok()
    }

    fn request_with_trusted_claims(
        &self,
        request_type: &str,
        payload: Value,
        claims: Option<Value>,
    ) -> Result<Value, String> {
        SidecarState::request_with_trusted_claims(self, request_type, payload, claims)
    }
}

fn runtime_request(
    runtime: &impl RuntimeRequester,
    request_type: &str,
    payload: Value,
) -> Result<Value, String> {
    runtime.request(request_type, payload)
}

#[derive(Debug)]
enum PreflightInventoryFailure {
    ProductUnavailable,
    Runtime(String),
}

struct PreflightInventorySnapshot {
    inventory: Value,
    runtime_generation: u64,
    platform_tools: crate::commands::AdbRuntimeSnapshot,
}

fn request_preflight_inventory<R: RuntimeRequester>(
    state: &AppState,
    runtime: &R,
    platform_tools: &crate::commands::AdbRuntimeSnapshot,
) -> Result<PreflightInventorySnapshot, PreflightInventoryFailure> {
    let runtime_generation = state
        .sidecar
        .try_generation()
        .map_err(|_| PreflightInventoryFailure::ProductUnavailable)?;
    let inventory = runtime_request(
        runtime,
        "listAdbDevices",
        json!({ "adbPath": platform_tools.adb_path }),
    )
    .map_err(PreflightInventoryFailure::Runtime)?;
    Ok(PreflightInventorySnapshot {
        inventory,
        runtime_generation,
        platform_tools: platform_tools.clone(),
    })
}

/// List devices outside the qualification transition gate, then retain the
/// resulting inventory through the product and qualification authority seam.
/// Callers that already hold the execution store preserve the documented
/// execution-store-before-transition-gate lock order.
fn list_and_reconcile_preflight_inventory<R>(
    state: &AppState,
    runtime: &R,
    platform_tools: &crate::commands::AdbRuntimeSnapshot,
    execution_store: Option<&mut ExecutionStoreAccess<'_>>,
) -> Result<Vec<DeviceDto>, PreflightInventoryFailure>
where
    R: RuntimeRequester,
{
    let snapshot = request_preflight_inventory(state, runtime, platform_tools)?;
    let result = match execution_store {
        Some(executions) => executions
            .with_store(|store| {
                crate::commands::reconcile_inventory_snapshot_with_execution_store_and_hook(
                    state,
                    &snapshot.inventory,
                    snapshot.runtime_generation,
                    snapshot.platform_tools.revision,
                    store,
                    || {},
                )
            })
            .map_err(|error| {
                if runtime_session_lost(state, &error) {
                    PreflightInventoryFailure::Runtime(error)
                } else {
                    PreflightInventoryFailure::ProductUnavailable
                }
            })?,
        None => crate::commands::reconcile_inventory_snapshot_with_state_and_hook(
            state,
            &snapshot.inventory,
            snapshot.runtime_generation,
            snapshot.platform_tools.revision,
            || {},
        ),
    };
    result.map_err(|error| {
        if runtime_session_lost(state, &error) {
            PreflightInventoryFailure::Runtime(error)
        } else {
            PreflightInventoryFailure::ProductUnavailable
        }
    })
}

/// Refresh the eligibility decision without adopting changed catalog or match
/// evidence. Start reservations exclude both explicit and automatic selection.
fn revalidate_profile_for_start<R: RuntimeRequester>(
    state: &AppState,
    runtime: &R,
    review: &ReviewedPlanSnapshot,
    facts: &Value,
) -> Result<(), String> {
    let handle = review
        .response
        .get("profileSelectionHandle")
        .and_then(Value::as_str)
        .ok_or_else(|| stale_review("Choose a Device Profile and create a fresh review."))?;
    crate::commands::verified_profile_catalog(state)?;
    let result = runtime_request(
        runtime,
        "matchDevice",
        json!({"catalog": crate::commands::catalog(state)?.internal_payload(), "facts": facts}),
    )?;
    let transition = crate::commands::qualification_transition_lock(state);
    {
        let mut handles = state.handles.lock().map_err(|_| session_error())?;
        let epoch = handles.device(&review.device_handle)?.session_epoch;
        handles.set_facts_for_epoch(&review.device_handle, epoch, facts.clone())?;
    }
    crate::commands::require_profile_selection(state, &review.device_handle, Some(handle), None)?;
    state
        .handles
        .lock()
        .map_err(|_| session_error())?
        .profile_selection
        .require_match_set(&result)?;
    transition.release_and_retry_best_effort();
    Ok(())
}

#[tauri::command]
pub fn start_simulated_execution(
    review_handle: String,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    start_simulated_execution_with_runtime(&review_handle, &state, &state.sidecar)
}

pub(crate) fn start_simulated_execution_with_runtime<R: RuntimeRequester>(
    review_handle: &str,
    state: &AppState,
    runtime: &R,
) -> Result<Value, String> {
    // ActivityGate is always acquired before the execution store. The short
    // lease closes the race with an already-reserved browser handoff.
    let _activity = state.update_activity.reserve_execution_start()?;
    let reservation_token = {
        let mut executions = state.executions.lock().map_err(|_| {
            safe_error(
                "execution_state_unavailable",
                "Simulated execution state is unavailable.",
            )
        })?;
        executions
            .reserve_start(ExecutionKind::Simulated)
            .map_err(|()| {
                safe_error(
                    "execution_in_progress",
                    "A simulated run is already starting or active.",
                )
            })?
    };

    let mut executions = ExecutionStoreAccess::locked(&state.executions, reservation_token, None);
    let outcome =
        start_simulated_execution_inner_with_access(review_handle, state, &mut executions, runtime);
    if outcome.is_err() {
        if let Ok(mut executions) = state.executions.lock() {
            executions.release_start_if_owned(&reservation_token);
        }
    }
    outcome
}

/// Simulated-start seam that lets tests substitute the runtime requester.
///
/// A simulated start issues several runtime requests while the execution start
/// reservation is held: the inventory preflight, the device probe, and the
/// dry-run start request. Any of them can be the first request to discover that
/// the shared runtime session is gone, so every failure is classified at this
/// seam before it is sanitized for the frontend.
pub(crate) fn start_simulated_execution_inner_with_runtime<R: RuntimeRequester>(
    review_handle: &str,
    state: &AppState,
    executions: &mut ExecutionHandleStore,
    runtime: &R,
) -> Result<Value, String> {
    let mut executions = ExecutionStoreAccess::borrowed(executions);
    start_simulated_execution_inner_with_access(review_handle, state, &mut executions, runtime)
}

fn start_simulated_execution_inner_with_access<R: RuntimeRequester>(
    review_handle: &str,
    state: &AppState,
    executions: &mut ExecutionStoreAccess<'_>,
    runtime: &R,
) -> Result<Value, String> {
    let review = state
        .handles
        .lock()
        .map_err(|_| session_error())?
        .review(review_handle)?
        .clone();

    validate_review_executable(&review, "dry_run")?;
    if review
        .restricted_execution
        .as_ref()
        .is_some_and(|authority| {
            state.sidecar.try_generation().ok() != Some(authority.runtime_generation)
        })
    {
        return Err(stale_review(
            "The execution runtime changed after this review was prepared.",
        ));
    }
    let platform_tools = crate::commands::current_adb_runtime_snapshot(state)?;
    let _devices = match list_and_reconcile_preflight_inventory(
        state,
        runtime,
        &platform_tools,
        Some(executions),
    ) {
        Ok(devices) => devices,
        Err(PreflightInventoryFailure::ProductUnavailable) => {
            return Err(stale_review("The reviewed device inventory changed."));
        }
        Err(PreflightInventoryFailure::Runtime(error)) => {
            return Err(executions.with_store(|store| {
                resolve_simulated_start_failure(state, store, &error, || {
                    stale_review("The reviewed device could not be found.")
                })
            })?);
        }
    };

    let (serial, refreshed_review) = {
        let mut handles = state.handles.lock().map_err(|_| session_error())?;
        let refreshed = handles.review(review_handle)?.clone();
        let device = handles
            .device(&refreshed.device_handle)
            .map_err(|_| stale_review("The reviewed device disconnected."))?;
        if device.state != "available" {
            return Err(stale_review(
                "The reviewed device is not currently available.",
            ));
        }
        (device.serial.clone(), refreshed)
    };

    let facts = match runtime_request(
        runtime,
        "probeDevice",
        json!({ "adbPath": platform_tools.adb_path, "serial": &serial }),
    ) {
        Ok(facts) => facts,
        Err(error) => {
            return Err(executions.with_store(|store| {
                resolve_simulated_start_failure(state, store, &error, || {
                    stale_review("The reviewed device facts could not be refreshed.")
                })
            })?);
        }
    };
    validate_target(&refreshed_review.target, &serial, &facts)?;
    validate_plan_digest(&refreshed_review)?;

    {
        let epoch = state
            .handles
            .lock()
            .map_err(|_| session_error())?
            .device(&refreshed_review.device_handle)?
            .session_epoch;
        state
            .handles
            .lock()
            .map_err(|_| session_error())?
            .set_facts_for_epoch(&refreshed_review.device_handle, epoch, facts.clone())?;
    }
    if let Err(error) = revalidate_profile_for_start(state, runtime, &refreshed_review, &facts) {
        return Err(executions.with_store(|store| {
            resolve_simulated_start_failure(state, store, &error, || error.clone())
        })?);
    }
    let transition = crate::commands::qualification_transition_lock(state);
    let selected = refreshed_review.response["profileSelectionHandle"]
        .as_str()
        .ok_or_else(|| stale_review("Choose a Device Profile and review again."))?;
    crate::commands::require_profile_selection(
        state,
        &refreshed_review.device_handle,
        Some(selected),
        None,
    )?;
    transition.release_and_retry_best_effort();
    let start_result = match request_dry_run_start(runtime, &refreshed_review) {
        Ok(result) => result,
        Err(error) => {
            return Err(executions.with_store(|store| {
                resolve_simulated_start_failure(state, store, &error, || {
                    execution_start_error(&error)
                })
            })?);
        }
    };
    executions.with_store(|store| {
        bind_start_result(store, review_handle, refreshed_review, &start_result)
    })?
}

/// Resolve one failed simulated-start runtime request.
///
/// A lost runtime session means the shared sidecar process may already have
/// accepted the request before the response was lost, so the product clears
/// every piece of authority derived from that process generation, including
/// the active qualification attempt, through the ordered runtime-loss
/// transition. The caller already owns the execution store, so the loss runs
/// through the same already-locked helper as the real-start seam and the
/// frontend receives the sanitized runtime-loss error. Ordinary start
/// rejections keep their existing product error.
fn resolve_simulated_start_failure(
    state: &AppState,
    executions: &mut ExecutionHandleStore,
    error: &str,
    ordinary: impl FnOnce() -> String,
) -> String {
    resolve_runtime_request_failure(Some(state), executions, error, ordinary)
}

pub(crate) fn request_dry_run_start(
    runtime: &impl RuntimeRequester,
    review: &ReviewedPlanSnapshot,
) -> Result<Value, String> {
    // The raw runtime error is preserved so the simulated-start seam can
    // classify a lost runtime session before the error is sanitized for the
    // frontend.
    let mut payload = json!({
        "plan": review.response.get("plan"),
        "planDigest": review.plan_digest,
        "mode": "dry_run",
        "targetDevice": review.target,
    });
    if let Some(authority) = review.restricted_execution.as_ref() {
        if runtime.generation() != Some(authority.runtime_generation) {
            return Err(stale_review(
                "The execution runtime changed after this review was prepared.",
            ));
        }
        payload["reviewAuthorityId"] = json!(authority.review_authority_id);
    } else if let Some(review_authority_id) = review
        .response
        .get("reviewAuthorityId")
        .and_then(Value::as_str)
    {
        payload["reviewAuthorityId"] = json!(review_authority_id);
    }
    runtime_request(runtime, "startExecution", payload)
}

fn bind_start_result(
    executions: &mut ExecutionHandleStore,
    review_handle: &str,
    review: ReviewedPlanSnapshot,
    start_result: &Value,
) -> Result<Value, String> {
    let report = start_result.get("execution").ok_or_else(|| {
        safe_error(
            "simulation_start_failed",
            "The simulated run returned an invalid initial report.",
        )
    })?;
    let sidecar_id = report
        .get("executionId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            safe_error(
                "simulation_start_failed",
                "The simulated run did not provide an execution identifier.",
            )
        })?
        .to_string();
    let mapping = executions.bind_started(
        ExecutionKind::Simulated,
        sidecar_id,
        review_handle.to_string(),
        review,
    );
    Ok(project_snapshot(&mapping, report))
}

#[tauri::command]
pub fn get_simulated_execution(
    execution_handle: String,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    get_simulated_execution_with_runtime(&state, &state.sidecar, &execution_handle)
}

pub(crate) fn get_simulated_execution_with_runtime(
    state: &AppState,
    runtime: &impl RuntimeRequester,
    execution_handle: &str,
) -> Result<Value, String> {
    let mapping = state
        .executions
        .lock()
        .map_err(|_| execution_state_error())?
        .mapping(
            ExecutionKind::Simulated,
            execution_handle,
            "This simulated run is unavailable. Return to Review or generate a new review.",
        )?;
    let response = match runtime_request(
        runtime,
        "getExecution",
        json!({ "executionId": mapping.sidecar_id }),
    ) {
        Ok(response) => response,
        Err(error) => {
            return match execution_session_loss(&error) {
                Some(ExecutionSessionLoss::UnknownExecution) => {
                    state
                        .executions
                        .lock()
                        .map_err(|_| execution_state_error())?
                        .forget_active(ExecutionKind::Simulated, execution_handle);
                    // The mapping disappeared, but the shared runtime session
                    // answered, so only this simulated run is unavailable.
                    Err(safe_error(
                        "execution_unavailable",
                        "The in-memory simulated run was lost. Return to Review or generate a new review.",
                    ))
                }
                Some(ExecutionSessionLoss::RuntimeSessionLost) => {
                    // Process-wide runtime loss clears every piece of
                    // runtime-derived authority before the caller learns the
                    // session is gone, so the frontend must run its
                    // centralized runtime-loss recovery instead of the
                    // mapping-local unavailable transition.
                    invalidate_lost_runtime_authority(state)?;
                    Err(runtime_session_lost_error())
                }
                None => Err(safe_error(
                    "execution_status_failed",
                    "The simulated run status could not be refreshed.",
                )),
            };
        }
    };
    let report = response.get("execution").ok_or_else(|| {
        safe_error(
            "execution_status_failed",
            "The simulated run returned an invalid status report.",
        )
    })?;
    let public = project_snapshot(&mapping, report);
    if is_terminal_status(report.get("status").and_then(Value::as_str)) {
        let runtime = serde_json::to_value(state.sidecar.status()).map_err(|_| {
            safe_error(
                "report_serialization_failed",
                "Runtime metadata could not be prepared for the report.",
            )
        })?;
        state
            .executions
            .lock()
            .map_err(|_| execution_state_error())?
            .mark_terminal_with_report(
                ExecutionKind::Simulated,
                execution_handle,
                report.clone(),
                runtime,
            );
    }
    Ok(public)
}

#[tauri::command]
pub fn get_simulated_execution_events(
    execution_handle: String,
    after_sequence: u64,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    get_simulated_execution_events_with_runtime(
        &state,
        &state.sidecar,
        &execution_handle,
        after_sequence,
        || state.sidecar.runtime_session_was_lost(),
        || {},
    )
}

fn get_simulated_execution_events_with_runtime(
    state: &AppState,
    runtime: &impl RuntimeRequester,
    execution_handle: &str,
    after_sequence: u64,
    runtime_session_was_lost: impl FnOnce() -> bool,
    after_store_reset: impl FnOnce(),
) -> Result<Value, String> {
    let mut executions = state
        .executions
        .lock()
        .map_err(|_| execution_state_error())?;
    let result = request_simulated_execution_events(
        runtime,
        &mut executions,
        execution_handle,
        after_sequence,
    );
    if result.is_err()
        && (runtime_session_was_lost()
            || result.as_ref().err().is_some_and(|error| {
                execution_session_loss(error) == Some(ExecutionSessionLoss::RuntimeSessionLost)
            }))
    {
        invalidate_lost_runtime_authority_with_execution_guard(
            state,
            executions,
            after_store_reset,
        )?;
        // The reconciled loss is process-wide, so the frontend receives the
        // runtime-session classification its centralized recovery handles.
        return Err(runtime_session_lost_error());
    } else {
        drop(executions);
    }
    result
}

fn request_simulated_execution_events(
    runtime: &impl RuntimeRequester,
    executions: &mut ExecutionHandleStore,
    execution_handle: &str,
    after_sequence: u64,
) -> Result<Value, String> {
    let mapping = executions.mapping(
        ExecutionKind::Simulated,
        execution_handle,
        "This simulated run is unavailable. Return to Review or generate a new review.",
    )?;
    let response = runtime_request(
        runtime,
        "getExecutionEvents",
        json!({
            "executionId": mapping.sidecar_id,
            "afterSequence": after_sequence,
        }),
    );
    let response = match response {
        Ok(response) => response,
        Err(error) if execution_session_loss(&error).is_some() => {
            match execution_session_loss(&error) {
                Some(ExecutionSessionLoss::RuntimeSessionLost) => {
                    return Err(runtime_session_lost_error());
                }
                Some(ExecutionSessionLoss::UnknownExecution) => {
                    executions.forget_active(ExecutionKind::Simulated, execution_handle);
                    return Err(safe_error(
                        "execution_unavailable",
                        "The in-memory simulated run was lost. Return to Review or generate a new review.",
                    ));
                }
                None => unreachable!("guard requires a recognized execution session loss"),
            }
        }
        Err(_) => {
            return Err(safe_error(
                "execution_status_failed",
                "Incremental simulated progress could not be refreshed.",
            ));
        }
    };
    Ok(project_event_batch(&mapping, &response))
}

#[tauri::command]
pub fn cancel_simulated_execution(
    execution_handle: String,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    let mapping = state
        .executions
        .lock()
        .map_err(|_| execution_state_error())?
        .mapping(
            ExecutionKind::Simulated,
            &execution_handle,
            "This simulated run is unavailable. Return to Review or generate a new review.",
        )?;
    let response = runtime_request(
        &state.sidecar,
        "cancelExecution",
        json!({ "executionId": mapping.sidecar_id }),
    );
    let response = match response {
        Ok(response) => response,
        Err(error) if execution_session_loss(&error).is_some() => {
            match execution_session_loss(&error) {
                Some(ExecutionSessionLoss::RuntimeSessionLost) => {
                    invalidate_lost_runtime_authority(&state)?;
                }
                Some(ExecutionSessionLoss::UnknownExecution) => {
                    state
                        .executions
                        .lock()
                        .map_err(|_| execution_state_error())?
                        .forget_active(ExecutionKind::Simulated, &execution_handle);
                }
                None => unreachable!("guard requires a recognized execution session loss"),
            }
            return Err(safe_error(
                "execution_unavailable",
                "The in-memory simulated run was lost. Return to Review or generate a new review.",
            ));
        }
        Err(_) => {
            return Err(safe_error(
                "execution_cancel_failed",
                "Cancellation could not be requested for this simulated run.",
            ));
        }
    };
    Ok(json!({
        "executionHandle": execution_handle,
        "accepted": response.get("accepted").and_then(Value::as_bool).unwrap_or(false),
        "status": allowlisted_real_string(
            response.get("status"),
            &[
                "queued",
                "running",
                "succeeded",
                "succeeded_with_warnings",
                "failed",
                "cancelled",
            ],
            "running",
        ),
    }))
}

const REAL_EXECUTION_UNAVAILABLE: &str = "This real-device execution is unavailable. Its outcome is unknown and the device may have been partially changed. Reconnect and generate a new review.";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RealExecutionStartRequest {
    review_handle: String,
    confirmation: RealExecutionConfirmation,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RealExecutionConfirmation {
    phrase: String,
    irreversible_changes_acknowledged: bool,
    no_rollback_acknowledged: bool,
    keep_device_connected_acknowledged: bool,
}

/// Immutable operation details shown by the native confirmation before a
/// RetroArch configuration write can be authorized.
#[derive(Clone, Debug, PartialEq)]
struct NativeConfigurationWriteIntent {
    review_handle: String,
    plan_digest: String,
    device_handle: String,
    device_serial: String,
    session_epoch: u64,
    runtime_generation: u64,
    qualification_context_digest: String,
    profile_id: String,
    target_identity: Value,
    destination: String,
    operation: crate::retroarch_config_write_policy::RetroArchConfigurationOperation,
    source_sha256: String,
    original_file_precondition: Value,
    backup_mode: String,
    configuration_backup_enabled: bool,
    backup_waiver_digest: Option<String>,
    backup_failure_operation_id: Option<String>,
    backup_failure_report_digest: Option<String>,
}

impl NativeConfigurationWriteIntent {
    fn preference_admission_binding_digest(&self) -> Result<String, String> {
        canonical_json_digest(&json!({
            "reviewHandle": &self.review_handle,
            "planDigest": &self.plan_digest,
            "deviceHandle": &self.device_handle,
            "deviceSerial": &self.device_serial,
            "sessionEpoch": self.session_epoch,
            "runtimeGeneration": self.runtime_generation,
            "qualificationContextDigest": &self.qualification_context_digest,
            "profileId": &self.profile_id,
            "targetIdentity": &self.target_identity,
            "destination": &self.destination,
            "operation": self.operation.as_str(),
            "sourceSha256": &self.source_sha256,
            "originalFilePrecondition": &self.original_file_precondition,
            "backupMode": &self.backup_mode,
            "configurationBackupEnabled": self.configuration_backup_enabled,
            "backupWaiverDigest": &self.backup_waiver_digest,
            "backupFailureOperationId": &self.backup_failure_operation_id,
            "backupFailureReportDigest": &self.backup_failure_report_digest,
        }))
        .map_err(|_| stale_review("The reviewed configuration operation could not be bound."))
    }

    fn authorize(self) -> NativeConfigurationWriteAuthorization {
        let operation_binding_digest = self
            .preference_admission_binding_digest()
            .expect("native configuration write intent is serializable");
        NativeConfigurationWriteAuthorization {
            claim: emuchef_rust_backend::trusted_control::NativeConfigurationWriteClaim {
                version: 1,
                purpose: "retroarch_configuration_write".to_string(),
                runtime_generation: self.runtime_generation,
                nonce: Uuid::new_v4().simple().to_string(),
                review_handle: self.review_handle,
                plan_digest: self.plan_digest,
                device_handle: self.device_handle,
                device_serial: self.device_serial,
                session_epoch: self.session_epoch,
                qualification_context_digest: self.qualification_context_digest,
                profile_id: self.profile_id,
                target_identity: self.target_identity,
                destination: self.destination,
                operation: self.operation.as_str().to_string(),
                source_sha256: self.source_sha256,
                original_file_precondition: self.original_file_precondition,
                backup_mode: self.backup_mode,
                backup_waiver_digest: self.backup_waiver_digest,
            },
            operation_binding_digest,
        }
    }

    fn confirmation_message(&self) -> String {
        let operation = match self.operation {
            crate::retroarch_config_write_policy::RetroArchConfigurationOperation::Create => {
                "Create"
            }
            crate::retroarch_config_write_policy::RetroArchConfigurationOperation::Replace => {
                "Replace"
            }
        };
        let original = serde_json::to_string(&self.original_file_precondition)
            .unwrap_or_else(|_| "unavailable".to_string());
        let waiver = self
            .backup_waiver_digest
            .as_deref()
            .map(|digest| format!("\nBackup waiver SHA-256: {digest}"))
            .unwrap_or_default();
        let failure = match (
            self.backup_failure_operation_id.as_deref(),
            self.backup_failure_report_digest.as_deref(),
        ) {
            (Some(operation_id), Some(report_digest)) => format!(
                "\nBackup failure operation: {operation_id}\nBackup failure report SHA-256: {report_digest}"
            ),
            _ => String::new(),
        };
        let consequences = match self.operation {
            crate::retroarch_config_write_policy::RetroArchConfigurationOperation::Create => {
                "\nRetroArch may be stopped if it is running. Stopping it may discard unsaved application state. Create writes the new configuration after checking that the target is absent."
            }
            crate::retroarch_config_write_policy::RetroArchConfigurationOperation::Replace => {
                "\nRetroArch may be stopped if it is running. Stopping it may discard unsaved application state. Replace overwrites the entire configuration, including custom settings and comments. The replacement is non-atomic; interruption may leave partial contents."
            }
        };
        let backup_consequence = if self.operation
            == crate::retroarch_config_write_policy::RetroArchConfigurationOperation::Replace
            && (self.backup_mode == "waived" || !self.configuration_backup_enabled)
        {
            "\nNo verified private backup will be available for this replacement; recovery may not be possible."
        } else if self.operation
            == crate::retroarch_config_write_policy::RetroArchConfigurationOperation::Replace
        {
            "\nA verified private backup is created before replacement and remains available for manual recovery."
        } else {
            "\nCreate has no original configuration file to back up."
        };
        format!(
            "{operation} the reviewed RetroArch config?\n\nDevice: {}\nDevice session: {}\nProfile: {}\nApp Target: RetroArch / config\nDestination: {}\nSource SHA-256: {}\nOriginal-file precondition: {original}\nBackup mode: {}{failure}{waiver}{consequences}{backup_consequence}\n\nThis approval applies once to this exact reviewed operation.",
            self.device_serial,
            self.session_epoch,
            self.profile_id,
            self.destination,
            self.source_sha256,
            self.backup_mode,
        )
    }
}

/// A confirmed configuration write claim is consumed by one sidecar request.
struct NativeConfigurationWriteAuthorization {
    claim: emuchef_rust_backend::trusted_control::NativeConfigurationWriteClaim,
    operation_binding_digest: String,
}

impl NativeConfigurationWriteAuthorization {
    fn runtime_generation(&self) -> u64 {
        self.claim.runtime_generation
    }

    fn into_claim(self) -> Value {
        serde_json::to_value(self.claim)
            .expect("trusted configuration authorization always serializes")
    }
}

fn native_configuration_write_intent(
    review_handle: &str,
    review: &ReviewedPlanSnapshot,
    runtime_generation: u64,
    session_epoch: u64,
) -> Result<Option<NativeConfigurationWriteIntent>, String> {
    validate_plan_digest(review)?;
    let plan = review
        .response
        .get("plan")
        .ok_or_else(|| stale_review("The retained reviewed plan is unavailable."))?;
    let Some(target) =
        crate::retroarch_config_write_policy::resolve_retroarch_config_write_target(plan)
            .map_err(|_| stale_review("The reviewed RetroArch configuration target is invalid."))?
    else {
        if review.configuration_backup_waiver.is_some() {
            return Err(stale_review(
                "The one-time backup waiver no longer matches a RetroArch config target.",
            ));
        }
        return Ok(None);
    };
    let qualification = review.qualification_context.as_ref().ok_or_else(|| {
        safe_error(
            "configuration_write_session_unavailable",
            "Current device-session authority is unavailable for this configuration write.",
        )
    })?;
    if qualification.device_handle != review.device_handle
        || qualification.session_epoch != session_epoch
        || qualification.runtime_generation != runtime_generation
    {
        return Err(stale_review(
            "The reviewed device session or qualification context changed.",
        ));
    }
    let device_serial = review
        .target
        .get("serial")
        .and_then(Value::as_str)
        .filter(|serial| !serial.trim().is_empty())
        .ok_or_else(|| stale_review("The reviewed device identity is unavailable."))?
        .to_string();
    let profile_id = plan
        .pointer("/source/device_profile_ref")
        .and_then(Value::as_str)
        .filter(|profile| !profile.trim().is_empty())
        .ok_or_else(|| stale_review("The reviewed device profile is unavailable."))?
        .to_string();
    let context_value = json!({
        "deviceHandle": qualification.device_handle,
        "sessionEpoch": qualification.session_epoch,
        "runtimeGeneration": qualification.runtime_generation,
        "platformToolsRevision": qualification.platform_tools_revision,
        "qualificationRevision": qualification.qualification_revision,
        "capabilityFingerprint": qualification.capability_fingerprint,
    });
    let qualification_context_digest = canonical_json_digest(&context_value)
        .map_err(|_| stale_review("The reviewed qualification context could not be verified."))?;

    let (backup_failure_operation_id, backup_failure_report_digest) = if target.backup_mode
        == "waived"
    {
        let waiver = review
            .configuration_backup_waiver
            .as_ref()
            .ok_or_else(|| stale_review("The one-time backup waiver is unavailable."))?;
        if waiver.created.elapsed() > Duration::from_secs(15 * 60)
            || !is_lowercase_sha256(&waiver.digest)
            || !is_lowercase_sha256(&waiver.failure_report_digest)
            || !is_lowercase_sha256(&waiver.original_plan_digest)
            || waiver.waiver_nonce.is_empty()
            || waiver.failure_execution_handle.is_empty()
            || waiver.failure_operation_id.is_empty()
            || waiver.original_review_handle.is_empty()
            || target.operation
                != crate::retroarch_config_write_policy::RetroArchConfigurationOperation::Replace
            || target.backup_waiver_digest.as_deref() != Some(waiver.digest.as_str())
            || waiver.device_handle != review.device_handle
            || waiver.device_serial != device_serial
            || waiver.session_epoch != session_epoch
            || waiver.runtime_generation != runtime_generation
            || waiver.qualification_context_digest != qualification_context_digest
            || waiver.profile_id != profile_id
            || waiver.target_identity != target.target_identity
            || waiver.destination != target.destination
            || waiver.source_sha256 != target.source_sha256
            || waiver.original_file_precondition != target.original_file_precondition
        {
            return Err(stale_review(
                "The one-time backup waiver is stale or no longer matches this reviewed operation.",
            ));
        }
        (
            Some(waiver.failure_operation_id.clone()),
            Some(waiver.failure_report_digest.clone()),
        )
    } else {
        if review.configuration_backup_waiver.is_some() || target.backup_waiver_digest.is_some() {
            return Err(stale_review(
                "The reviewed backup waiver no longer matches this operation.",
            ));
        }
        (None, None)
    };

    Ok(Some(NativeConfigurationWriteIntent {
        review_handle: review_handle.to_string(),
        plan_digest: review.plan_digest.to_lowercase(),
        device_handle: review.device_handle.clone(),
        device_serial,
        session_epoch,
        runtime_generation,
        qualification_context_digest,
        profile_id,
        target_identity: target.target_identity,
        destination: target.destination,
        operation: target.operation,
        source_sha256: target.source_sha256,
        original_file_precondition: target.original_file_precondition,
        backup_mode: target.backup_mode,
        configuration_backup_enabled: review.configuration_backup_enabled,
        backup_waiver_digest: target.backup_waiver_digest,
        backup_failure_operation_id,
        backup_failure_report_digest,
    }))
}

async fn show_native_configuration_write_confirmation(
    app: &AppHandle,
    state: &AppState,
    intent: &NativeConfigurationWriteIntent,
) -> Result<bool, String> {
    let _dialog_activity = state.update_activity.reserve_native_dialog()?;
    let (sender, receiver) = std::sync::mpsc::channel();
    app.dialog()
        .message(intent.confirmation_message())
        .title("Confirm RetroArch configuration write")
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancel)
        .show(move |confirmed| {
            let _ = sender.send(confirmed);
        });
    tauri::async_runtime::spawn_blocking(move || receiver.recv())
        .await
        .map_err(|_| {
            safe_error(
                "native_confirmation_unavailable",
                "Native confirmation failed.",
            )
        })?
        .map_err(|_| {
            safe_error(
                "native_confirmation_unavailable",
                "Native confirmation failed.",
            )
        })
}

/// Sanitized Platform-Tools readiness authored by the trusted backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PlatformToolsStatus {
    NotApplicable,
    Ready,
    NotFound,
    Invalid,
    CheckFailed,
}

/// Informational host-side readiness for attempting guarded real execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ExecutorReadiness {
    NotCompiled,
    Ready,
    Blocked,
    Unknown,
}

/// Immutable, session-local execution capabilities authored by Rust.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionCapabilities {
    pub real_execution_compiled: bool,
    pub platform_tools_status: PlatformToolsStatus,
    pub executor_readiness: ExecutorReadiness,
}

impl ExecutionCapabilities {
    fn from_readiness(real_execution_compiled: bool, readiness: PlatformToolsReadiness) -> Self {
        if !real_execution_compiled {
            return Self {
                real_execution_compiled: false,
                platform_tools_status: PlatformToolsStatus::NotApplicable,
                executor_readiness: ExecutorReadiness::NotCompiled,
            };
        }
        let (platform_tools_status, executor_readiness) = match readiness {
            PlatformToolsReadiness::Ready => (PlatformToolsStatus::Ready, ExecutorReadiness::Ready),
            PlatformToolsReadiness::NotFound => {
                (PlatformToolsStatus::NotFound, ExecutorReadiness::Blocked)
            }
            PlatformToolsReadiness::Invalid => {
                (PlatformToolsStatus::Invalid, ExecutorReadiness::Blocked)
            }
            PlatformToolsReadiness::CheckFailed => {
                (PlatformToolsStatus::CheckFailed, ExecutorReadiness::Unknown)
            }
        };
        Self {
            real_execution_compiled: true,
            platform_tools_status,
            executor_readiness,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ReadinessGenerations {
    adb_revision: u64,
    runtime_generation: u64,
}

impl ReadinessGenerations {
    fn matches(self, adb_revision: u64, runtime_generation: u64) -> bool {
        self.adb_revision == adb_revision && self.runtime_generation == runtime_generation
    }
}

#[tauri::command]
pub async fn get_execution_capabilities(
    state: State<'_, AppState>,
) -> Result<ExecutionCapabilities, String> {
    if !cfg!(feature = "real-execution") {
        return Ok(ExecutionCapabilities::from_readiness(
            false,
            PlatformToolsReadiness::NotFound,
        ));
    }
    let runtime_generation = state
        .sidecar
        .try_generation()
        .map_err(|_| execution_capabilities_unavailable())?;
    let snapshot = state
        .adb
        .lock()
        .map_err(|_| execution_capabilities_unavailable())?
        .readiness_snapshot();
    let generations = ReadinessGenerations {
        adb_revision: snapshot.adb_revision(),
        runtime_generation,
    };
    let readiness = tauri::async_runtime::spawn_blocking(move || snapshot.evaluate())
        .await
        .map_err(|_| execution_capabilities_unavailable())?;
    let current_runtime_generation = state
        .sidecar
        .try_generation()
        .map_err(|_| execution_capabilities_unavailable())?;
    let current_adb_revision = state
        .adb
        .lock()
        .map_err(|_| execution_capabilities_unavailable())?
        .revision();
    if !generations.matches(current_adb_revision, current_runtime_generation) {
        return Err(execution_capabilities_unavailable());
    }
    Ok(ExecutionCapabilities::from_readiness(true, readiness))
}

fn execution_capabilities_unavailable() -> String {
    safe_error(
        "execution_capabilities_unavailable",
        "Execution capability status is temporarily unavailable.",
    )
}

#[tauri::command]
pub fn inspect_operation_fence(
    state: State<'_, AppState>,
) -> Result<Option<OperationFenceRecoveryProjection>, String> {
    let mut executions = state.executions.lock().map_err(|_| {
        safe_error(
            "execution_state_unavailable",
            "Device-operation recovery state is unavailable.",
        )
    })?;
    Ok(executions
        .inspect_durable_operation_fence()?
        .as_ref()
        .map(project_operation_fence_inspection))
}

#[tauri::command]
pub async fn acknowledge_operation_fence(
    app: AppHandle,
    operation_id: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let inspection = {
        let mut executions = state.executions.lock().map_err(|_| {
            safe_error(
                "execution_state_unavailable",
                "Device-operation recovery state is unavailable.",
            )
        })?;
        executions
            .inspect_durable_operation_fence()?
            .ok_or_else(|| {
                safe_error(
                    "execution_fence_unavailable",
                    "No retained operation fence was found.",
                )
            })?
    };
    if !inspection.can_acknowledge || inspection.record.operation_id != operation_id {
        return Err(safe_error(
            "execution_quiescence_unconfirmed",
            "The operation fence changed after inspection. Review its current state before acknowledging it.",
        ));
    }
    if !show_native_operation_fence_confirmation(&app, &state, &inspection).await? {
        return Err(safe_error(
            "operation_fence_acknowledgment_cancelled",
            "The operation fence remains in place because native acknowledgment was cancelled.",
        ));
    }
    let mut executions = state.executions.lock().map_err(|_| {
        safe_error(
            "execution_state_unavailable",
            "Device-operation recovery state is unavailable.",
        )
    })?;
    executions.acknowledge_durable_operation_fence(&inspection.record)
}

fn project_operation_fence_inspection(
    inspection: &OperationFenceRecoveryInspection,
) -> OperationFenceRecoveryProjection {
    let guidance = match inspection.status {
        "dispatch_unresolved" => {
            "Dispatch may still be delayed. Keep device writes blocked until the original attempt reaches a terminal state."
        }
        "write_unresolved" => {
            "The helper outcome is unresolved. Keep device writes blocked."
        }
        "not_dispatched" => {
            "The backend recorded that no remote helper was dispatched. Review the device before continuing."
        }
        "write_verified" => {
            "The helper verified the reviewed target bytes and reached a terminal state. Review the device before continuing."
        }
        "write_aborted" => {
            "The helper stopped before changing the target. Review the device before continuing."
        }
        "partial_write_terminal" if inspection.record.backup.is_some() => {
            "The helper reported a terminal failure after changing the target. It is no longer writing. Use the verified private backup for manual recovery; its location is shown only in native confirmation."
        }
        "partial_write_terminal" => {
            "The helper reported terminal failure after changing the target. No verified private backup is recorded; keep the report and use manual recovery."
        }
        _ => "This fence does not record a verified terminal outcome. Keep device writes blocked.",
    }
    .to_string();
    let record = &inspection.record;
    OperationFenceRecoveryProjection {
        record: OperationFenceRecordProjection {
            version: record.version,
            operation_id: record.operation_id.clone(),
            runtime_generation: record.runtime_generation,
            attempt_sequence: record.attempt_sequence,
            device_handle: record.device_handle.clone(),
            plan_digest: record.plan_digest.clone(),
            phase: record.phase,
            outcome: record.outcome,
            host_cleanup_complete: record.host_cleanup_complete,
            target: record
                .target
                .as_ref()
                .map(|target| OperationFenceTargetProjection {
                    operation: target.operation.clone(),
                    app_id: target.app_id.clone(),
                    target_id: target.target_id.clone(),
                    package_id: target.package_id.clone(),
                    android_user_id: target.android_user_id,
                    source_sha256: target.source_sha256.clone(),
                    original_file_precondition: project_original_file_precondition(
                        &target.original_file_precondition,
                    ),
                    backup_mode: target.backup_mode.clone(),
                }),
            backup: record
                .backup
                .as_ref()
                .map(|backup| OperationFenceBackupProjection {
                    operation: backup.operation.clone(),
                    package_id: backup.package_id.clone(),
                    captured_at_unix_ms: backup.captured_at_unix_ms,
                    sha256: backup.sha256.clone(),
                    length: backup.length,
                }),
        },
        status: inspection.status,
        guidance,
        can_acknowledge: inspection.can_acknowledge,
    }
}

pub(crate) fn project_original_file_precondition(
    value: &Value,
) -> OriginalFilePreconditionProjection {
    OriginalFilePreconditionProjection {
        status: value
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_owned),
        sha256: value
            .get("sha256")
            .and_then(Value::as_str)
            .map(str::to_owned),
        byte_length: value.get("byteLength").and_then(Value::as_u64),
    }
}

async fn show_native_operation_fence_confirmation(
    app: &AppHandle,
    state: &AppState,
    inspection: &OperationFenceRecoveryInspection,
) -> Result<bool, String> {
    let _dialog_activity = state.update_activity.reserve_native_dialog()?;
    let message = operation_fence_confirmation_message(inspection);
    let (sender, receiver) = std::sync::mpsc::channel();
    app.dialog()
        .message(message)
        .title("Confirm device-operation recovery")
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancel)
        .show(move |confirmed| {
            let _ = sender.send(confirmed);
        });
    tauri::async_runtime::spawn_blocking(move || receiver.recv())
        .await
        .map_err(|_| {
            safe_error(
                "native_confirmation_unavailable",
                "Native recovery confirmation failed.",
            )
        })?
        .map_err(|_| {
            safe_error(
                "native_confirmation_unavailable",
                "Native recovery confirmation was unavailable.",
            )
        })
}

fn operation_fence_confirmation_message(inspection: &OperationFenceRecoveryInspection) -> String {
    let record = &inspection.record;
    let outcome = record
        .outcome
        .map(|outcome| format!("{outcome:?}"))
        .unwrap_or_else(|| "Unresolved".to_string());
    let target = record.target.as_ref().map_or_else(
        || "\n\nNo reviewed RetroArch configuration target is recorded.".to_string(),
        |target| {
            let precondition = serde_json::to_string(&target.original_file_precondition)
                .unwrap_or_else(|_| "unavailable".to_string());
            format!(
                "\n\nReviewed operation: {}\nApp Target: {}/{}\nPackage: {}\nAndroid user: {}\nDestination: {}\nSource SHA-256: {}\nOriginal-file precondition: {}\nBackup mode: {}",
                target.operation,
                target.app_id,
                target.target_id,
                target.package_id,
                target.android_user_id,
                target.target_path,
                target.source_sha256,
                precondition,
                target.backup_mode,
            )
        },
    );
    let backup = record.backup.as_ref().map_or_else(
        || "\n\nNo verified private backup is recorded for this operation.".to_string(),
        |backup| {
            format!(
                "\n\nVerified private backup: {}\nOriginal: {} bytes, SHA-256 {}\nTarget: {} · {}\nCaptured at (UTC): {}",
                backup.path,
                backup.length,
                backup.sha256,
                backup.package_id,
                backup.target_path,
                backup.captured_at_unix_ms,
            )
        },
    );
    format!(
        "Clear EmuChef's local device-write block for the inspected operation?\n\nStatus: {}\n{}\n\nOperation ID: {}\nDevice handle: {}\nRuntime generation: {}\nAttempt sequence: {}\nPlan SHA-256: {}\nFence phase: {:?}\nRecorded outcome: {}{}{}\n\nThis clears only EmuChef's local block. It does not restore configuration or mark the write successful.",
        inspection.status,
        inspection.guidance,
        record.operation_id,
        record.device_handle,
        record.runtime_generation,
        record.attempt_sequence,
        record.plan_digest,
        record.phase,
        outcome,
        target,
        backup,
    )
}

#[tauri::command]
pub async fn start_real_execution(
    app: AppHandle,
    request: Value,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    let monitor_app = app.clone();
    start_real_execution_with_confirmation(&app, request, &state, move |execution_handle| {
        spawn_real_execution_terminal_monitor(monitor_app, execution_handle);
    })
    .await
}

async fn start_real_execution_with_confirmation<F>(
    app: &AppHandle,
    request: Value,
    state: &AppState,
    spawn_monitor: F,
) -> Result<Value, String>
where
    F: FnOnce(String),
{
    if !cfg!(feature = "real-execution") {
        return Err(safe_error(
            "real_execution_disabled",
            "Real-device execution is not enabled for this build.",
        ));
    }
    let request = parse_real_start_request(request)?;
    let reservation = ExecutionStartReservation::reserve(state)?;
    let initial_intent =
        native_configuration_write_intent_for_current_session(state, &request.review_handle)?;
    if let Some(intent) = initial_intent {
        crate::qualification_session::capture_execution_admission_fence(
            state,
            &request.review_handle,
        )?;
        let confirmed = show_native_configuration_write_confirmation(app, state, &intent).await?;
        return continue_after_native_configuration_confirmation(confirmed, || {
            let refreshed_intent = native_configuration_write_intent_for_current_session(
                state,
                &request.review_handle,
            )?;
            if refreshed_intent.as_ref() != Some(&intent) {
                return Err(stale_review(
                    "The reviewed configuration operation or device session changed during confirmation.",
                ));
            }
            let authorization = intent.clone().authorize();
            let admission_fence = crate::qualification_session::capture_execution_admission_fence(
                state,
                &request.review_handle,
            )?;
            let app_data_root = app
                .path()
                .app_data_dir()
                .map_err(|_| stale_review("Application backup settings are unavailable."))?;
            let reviewed_backup_preference_admission =
                crate::configuration_backup_preferences::with_reviewed_preference(
                    &app_data_root,
                    intent.configuration_backup_enabled,
                    || reservation.admit_reviewed_backup_preference(&intent),
                )
                .map_err(reviewed_backup_preference_start_error)?;
            start_real_execution_reserved(
                request,
                state,
                reservation.token(),
                admission_fence,
                Some(authorization),
                Some(reviewed_backup_preference_admission),
                spawn_monitor,
            )
        });
    }
    let admission_fence = crate::qualification_session::capture_execution_admission_fence(
        state,
        &request.review_handle,
    )?;
    start_real_execution_reserved(
        request,
        state,
        reservation.token(),
        admission_fence,
        None,
        None,
        spawn_monitor,
    )
}

fn continue_after_native_configuration_confirmation<T>(
    confirmed: bool,
    dispatch: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    if confirmed {
        dispatch()
    } else {
        Err(safe_error(
            "native_configuration_write_cancelled",
            "No RetroArch configuration write started because native confirmation was cancelled.",
        ))
    }
}

#[cfg(test)]
mod native_configuration_confirmation_tests {
    use super::continue_after_native_configuration_confirmation;

    #[test]
    fn cancelling_native_confirmation_produces_no_device_dispatch() {
        let mut dispatch_count = 0;
        let error = continue_after_native_configuration_confirmation(false, || {
            dispatch_count += 1;
            Ok(())
        })
        .unwrap_err();

        assert!(error.contains("native_configuration_write_cancelled"));
        assert_eq!(dispatch_count, 0);
    }

    #[test]
    fn dispatch_uncertainty_keeps_its_error_after_native_confirmation() {
        let dispatch_error = r#"{"code":"real_execution_dispatch_uncertain"}"#.to_string();
        let result: Result<(), String> =
            continue_after_native_configuration_confirmation(true, || Err(dispatch_error.clone()));

        assert_eq!(result, Err(dispatch_error));
    }
}

/// Preserve start failures and map only preference-check failures to stale review.
fn reviewed_backup_preference_start_error(
    error: crate::configuration_backup_preferences::ReviewedPreferenceError<String>,
) -> String {
    match error {
        crate::configuration_backup_preferences::ReviewedPreferenceError::ExecutionStart(error) => {
            error
        }
        crate::configuration_backup_preferences::ReviewedPreferenceError::PreferenceUnavailableOrStale => {
            stale_review(
                "The persistent backup preference changed or became unavailable. Prepare a new review.",
            )
        }
    }
}

#[cfg(test)]
mod reviewed_backup_preference_error_tests {
    use super::reviewed_backup_preference_start_error;
    use crate::configuration_backup_preferences::ReviewedPreferenceError;

    #[test]
    fn execution_start_failures_keep_their_original_classification() {
        for start_error in [
            r#"{"code":"real_execution_dispatch_uncertain"}"#,
            r#"{"code":"device_session_lost"}"#,
            r#"{"code":"operation_fence_unresolved"}"#,
        ] {
            let start_error = start_error.to_string();
            assert_eq!(
                reviewed_backup_preference_start_error(ReviewedPreferenceError::ExecutionStart(
                    start_error.clone()
                )),
                start_error
            );
        }
    }
}

fn native_configuration_write_intent_for_current_session(
    state: &AppState,
    review_handle: &str,
) -> Result<Option<NativeConfigurationWriteIntent>, String> {
    let (review, session_epoch) = {
        let mut handles = state.handles.lock().map_err(|_| session_error())?;
        let review = handles.review(review_handle)?.clone();
        let plan = review
            .response
            .get("plan")
            .ok_or_else(|| stale_review("The retained reviewed plan is unavailable."))?;
        if crate::retroarch_config_write_policy::resolve_retroarch_config_write_target(plan)
            .map_err(|_| stale_review("The reviewed RetroArch configuration target is invalid."))?
            .is_none()
        {
            return Ok(None);
        }
        let session_epoch = handles
            .device_session_epoch(&review.device_handle)
            .ok_or_else(|| stale_review("The reviewed device session is no longer available."))?;
        let current_context = handles
            .qualification_context(&review.device_handle)
            .ok_or_else(|| {
                stale_review("The reviewed qualification context is no longer current.")
            })?;
        if review.qualification_context.as_ref() != Some(&current_context) {
            return Err(stale_review(
                "The reviewed qualification context is no longer current.",
            ));
        }
        (review, session_epoch)
    };
    let runtime_generation = state.sidecar.try_generation().map_err(|_| {
        safe_error(
            "runtime_generation_unavailable",
            "Device qualification state is temporarily unavailable.",
        )
    })?;
    native_configuration_write_intent(review_handle, &review, runtime_generation, session_epoch)
}

pub(crate) fn configuration_backup_waiver_for_failed_execution(
    state: &AppState,
    execution_handle: &str,
    operation_id: &str,
) -> Result<ConfigurationBackupWaiver, String> {
    let (mapping, stored) = {
        let executions = state.executions.lock().map_err(|_| {
            safe_error(
                "execution_state_unavailable",
                "The failed configuration operation is unavailable for review.",
            )
        })?;
        let mapping = executions.mapping(
            ExecutionKind::Real,
            execution_handle,
            REAL_EXECUTION_UNAVAILABLE,
        )?;
        let stored = executions.terminal_report(execution_handle)?;
        (mapping, stored)
    };
    let report = &stored.report;
    if report.get("status").and_then(Value::as_str) != Some("failed")
        || report.get("simulated").and_then(Value::as_bool) != Some(false)
        || report.get("planDigest").and_then(Value::as_str)
            != Some(mapping.review.plan_digest.as_str())
    {
        return Err(stale_review(
            "A backup waiver requires the matching failed real-device report.",
        ));
    }

    let mut matching_reports = Vec::new();
    for step in report
        .get("recipes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|recipe| {
            recipe
                .get("steps")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
    {
        let Some(output) = step
            .get("outputs")
            .and_then(|outputs| outputs.get("configuration_create_report"))
        else {
            continue;
        };
        let configuration_report = output.get("value").unwrap_or(output);
        if configuration_report
            .get("operationId")
            .and_then(Value::as_str)
            == Some(operation_id)
        {
            matching_reports.push((step, configuration_report));
        }
    }
    if matching_reports.len() != 1 {
        return Err(stale_review(
            "The requested backup failure is not uniquely present in the retained report.",
        ));
    }
    let (step, failed_operation) = matching_reports[0];
    let outcome = failed_operation
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let is_backup_failure = matches!(
        outcome,
        "backup_storage_unavailable" | "backup_failed" | "backup_verification_failed"
    );
    if step.get("status").and_then(Value::as_str) != Some("failed")
        || !is_backup_failure
        || failed_operation.get("backupStatus").and_then(Value::as_str) != Some("failed")
        || failed_operation.get("operation").and_then(Value::as_str) != Some("replace")
        || failed_operation.get("backupMode").and_then(Value::as_str) != Some("verified")
        || failed_operation
            .pointer("/target/appId")
            .and_then(Value::as_str)
            != Some("retroarch")
        || failed_operation
            .pointer("/target/targetId")
            .and_then(Value::as_str)
            != Some("config")
        || failed_operation
            .get("verificationScope")
            .and_then(Value::as_str)
            != Some("device")
        || failed_operation
            .get("mayHaveChanged")
            .and_then(Value::as_bool)
            != Some(false)
        || failed_operation.get("verified").and_then(Value::as_bool) != Some(false)
        || failed_operation
            .get("appliedToDevice")
            .and_then(Value::as_bool)
            != Some(false)
        || failed_operation.get("simulated").and_then(Value::as_bool) != Some(false)
    {
        return Err(stale_review(
            "The retained operation does not prove a verified-backup failure before replacement.",
        ));
    }

    let intent =
        native_configuration_write_intent_for_current_session(state, &mapping.review_handle)?
            .ok_or_else(|| {
                stale_review("The failed review has no trusted RetroArch config target.")
            })?;
    if intent.operation
        != crate::retroarch_config_write_policy::RetroArchConfigurationOperation::Replace
        || intent.backup_mode != "verified"
        || intent.backup_waiver_digest.is_some()
        || failed_operation.get("sha256").and_then(Value::as_str)
            != Some(intent.source_sha256.as_str())
    {
        return Err(stale_review(
            "The failed backup operation no longer matches its original reviewed Replace.",
        ));
    }

    let failure_report_digest = canonical_json_digest(report)
        .map_err(|_| stale_review("The retained failure report could not be verified."))?;
    let waiver_nonce = Uuid::new_v4().simple().to_string();
    let binding = json!({
        "version": 1,
        "waiverNonce": waiver_nonce,
        "failureExecutionHandle": execution_handle,
        "failureOperationId": operation_id,
        "failureReportDigest": failure_report_digest,
        "originalReviewHandle": mapping.review_handle,
        "originalPlanDigest": mapping.review.plan_digest,
        "deviceHandle": intent.device_handle,
        "deviceSerial": intent.device_serial,
        "sessionEpoch": intent.session_epoch,
        "runtimeGeneration": intent.runtime_generation,
        "qualificationContextDigest": intent.qualification_context_digest,
        "profileId": intent.profile_id,
        "targetIdentity": intent.target_identity,
        "destination": intent.destination,
        "operation": "replace",
        "sourceSha256": intent.source_sha256,
        "originalFilePrecondition": intent.original_file_precondition,
        "originalBackupMode": "verified",
        "backupMode": "waived",
    });
    let digest = canonical_json_digest(&binding)
        .map_err(|_| stale_review("The one-time backup waiver could not be bound."))?;

    Ok(ConfigurationBackupWaiver {
        digest,
        waiver_nonce,
        failure_execution_handle: execution_handle.to_string(),
        failure_operation_id: operation_id.to_string(),
        failure_report_digest,
        original_review_handle: mapping.review_handle,
        original_plan_digest: mapping.review.plan_digest,
        device_handle: intent.device_handle,
        device_serial: intent.device_serial,
        session_epoch: intent.session_epoch,
        runtime_generation: intent.runtime_generation,
        qualification_context_digest: intent.qualification_context_digest,
        profile_id: intent.profile_id,
        target_identity: intent.target_identity,
        destination: intent.destination,
        source_sha256: intent.source_sha256,
        original_file_precondition: intent.original_file_precondition,
        created: Instant::now(),
    })
}

pub(crate) fn validate_configuration_backup_waiver_plan(
    waiver: &ConfigurationBackupWaiver,
    plan: &Value,
    device_handle: &str,
    device_serial: &str,
    qualification: &crate::device_observation::QualificationContextKey,
    runtime_generation: u64,
) -> Result<(), String> {
    let target = crate::retroarch_config_write_policy::resolve_retroarch_config_write_target(plan)
        .map_err(|_| stale_review("The backup-waiver plan target is invalid."))?
        .ok_or_else(|| stale_review("The backup-waiver plan has no RetroArch config target."))?;
    let qualification_context_digest = canonical_json_digest(&json!({
        "deviceHandle": &qualification.device_handle,
        "sessionEpoch": qualification.session_epoch,
        "runtimeGeneration": qualification.runtime_generation,
        "platformToolsRevision": qualification.platform_tools_revision,
        "qualificationRevision": qualification.qualification_revision,
        "capabilityFingerprint": &qualification.capability_fingerprint,
    }))
    .map_err(|_| stale_review("The current qualification context could not be verified."))?;
    if waiver.created.elapsed() > Duration::from_secs(15 * 60)
        || !is_lowercase_sha256(&waiver.digest)
        || !is_lowercase_sha256(&waiver.failure_report_digest)
        || !is_lowercase_sha256(&waiver.original_plan_digest)
        || waiver.device_handle != device_handle
        || waiver.device_serial != device_serial
        || qualification.device_handle != device_handle
        || qualification.session_epoch != waiver.session_epoch
        || qualification.runtime_generation != runtime_generation
        || qualification.runtime_generation != waiver.runtime_generation
        || qualification_context_digest != waiver.qualification_context_digest
        || plan
            .pointer("/source/device_profile_ref")
            .and_then(Value::as_str)
            != Some(waiver.profile_id.as_str())
        || target.operation
            != crate::retroarch_config_write_policy::RetroArchConfigurationOperation::Replace
        || target.backup_mode != "waived"
        || target.backup_waiver_digest.as_deref() != Some(waiver.digest.as_str())
        || target.target_identity != waiver.target_identity
        || target.destination != waiver.destination
        || target.source_sha256 != waiver.source_sha256
        || target.original_file_precondition != waiver.original_file_precondition
    {
        return Err(stale_review(
            "The one-time backup waiver is stale or does not match this new review.",
        ));
    }
    Ok(())
}

/// Synchronous start seam used by headless tests that do not open native UI.
#[cfg(test)]
pub(crate) fn start_real_execution_with_monitor<F>(
    request: Value,
    state: &AppState,
    spawn_monitor: F,
) -> Result<Value, String>
where
    F: FnOnce(String),
{
    if !cfg!(feature = "real-execution") {
        return Err(safe_error(
            "real_execution_disabled",
            "Real-device execution is not enabled for this build.",
        ));
    }
    let request = parse_real_start_request(request)?;
    let reservation = ExecutionStartReservation::reserve(state)?;
    let admission_fence = crate::qualification_session::capture_execution_admission_fence(
        state,
        &request.review_handle,
    )?;
    start_real_execution_reserved(
        request,
        state,
        reservation.token(),
        admission_fence,
        None,
        None,
        spawn_monitor,
    )
}

fn start_real_execution_reserved<F>(
    request: RealExecutionStartRequest,
    state: &AppState,
    reservation_token: ExecutionStartReservationToken,
    admission_fence: Option<crate::qualification_session::QualificationAdmissionFence>,
    authorization: Option<NativeConfigurationWriteAuthorization>,
    reviewed_backup_preference_admission: Option<ReviewedBackupPreferenceAdmission>,
    spawn_monitor: F,
) -> Result<Value, String>
where
    F: FnOnce(String),
{
    if authorization
        .as_ref()
        .map(|authorization| authorization.operation_binding_digest.as_str())
        != reviewed_backup_preference_admission
            .as_ref()
            .map(|admission| admission.operation_binding_digest.as_str())
    {
        return Err(stale_review(
            "Native confirmation and backup admission do not match the same reviewed operation.",
        ));
    }
    match start_real_execution_inner(
        &request.review_handle,
        state,
        reservation_token,
        admission_fence,
        authorization,
        reviewed_backup_preference_admission,
    ) {
        Ok(public) => {
            // The product owns terminal retention for every real execution, so
            // the monitor starts before the start result reaches React.
            if let Some(execution_handle) = public
                .get("executionHandle")
                .and_then(Value::as_str)
                .map(str::to_string)
            {
                spawn_monitor(execution_handle);
            }
            Ok(public)
        }
        Err(error) => Err(error),
    }
}

fn parse_real_start_request(request: Value) -> Result<RealExecutionStartRequest, String> {
    let request: RealExecutionStartRequest = serde_json::from_value(request).map_err(|_| {
        safe_error(
            "real_execution_confirmation_invalid",
            "Confirm irreversible changes, no rollback, and a stable device connection before continuing.",
        )
    })?;
    let valid = request.confirmation.phrase.trim() == "APPLY TO DEVICE"
        && request.confirmation.irreversible_changes_acknowledged
        && request.confirmation.no_rollback_acknowledged
        && request.confirmation.keep_device_connected_acknowledged;
    if !valid {
        return Err(safe_error(
            "real_execution_confirmation_invalid",
            "Confirm irreversible changes, no rollback, and a stable device connection before continuing.",
        ));
    }
    Ok(request)
}

fn start_real_execution_inner(
    review_handle: &str,
    state: &AppState,
    reservation_token: ExecutionStartReservationToken,
    admission_fence: Option<crate::qualification_session::QualificationAdmissionFence>,
    authorization: Option<NativeConfigurationWriteAuthorization>,
    reviewed_backup_preference_admission: Option<ReviewedBackupPreferenceAdmission>,
) -> Result<Value, String> {
    let mut executions = ExecutionStoreAccess::locked(
        &state.executions,
        reservation_token,
        reviewed_backup_preference_admission.clone(),
    );
    executions.with_store(|_| ())?;
    let review = state
        .handles
        .lock()
        .map_err(|_| session_error())?
        .review(review_handle)?
        .clone();
    validate_review_executable(&review, "real")?;
    if let Some(admission) = &reviewed_backup_preference_admission {
        admission.validate_review(review_handle, &review)?;
    }

    let expected_adb = review.platform_tools_identity.as_ref().ok_or_else(|| {
        stale_review(
            "The reviewed Platform-Tools installation is no longer associated with this review.",
        )
    })?;
    let platform_tools = crate::commands::revalidated_adb_runtime_snapshot(state, expected_adb)
        .map_err(|error| match error {
            AdbRevalidationError::Unavailable => safe_error(
                "platform_tools_unavailable",
                "The reviewed Platform-Tools installation is unavailable. Repair it and generate a new review.",
            ),
            AdbRevalidationError::Changed => {
                stale_review("The Platform-Tools installation changed after review.")
            }
    })?;

    // The shared final helper requests "listAdbDevices" only after this
    // reviewed Platform-Tools identity has been revalidated.
    let runtime_generation = state.sidecar.try_generation().map_err(|_| {
        safe_error(
            "runtime_generation_unavailable",
            "Device qualification state is temporarily unavailable.",
        )
    })?;
    let platform_tools = PlatformToolsSnapshot {
        adb_path: &platform_tools.adb_path,
        runtime_generation,
        platform_tools_revision: platform_tools.revision,
    };
    start_real_execution_inner_with_admission_fence(
        review_handle,
        Some(state),
        &state.handles,
        &state.root_qualification,
        &mut executions,
        &state.sidecar,
        &platform_tools,
        admission_fence,
        authorization,
    )
}

/// Immutable snapshot of the revalidated Platform-Tools state consumed by the
/// integrated final execution seam. The adb path remains a borrowed reference
/// owned by the caller, so no copy or ownership transfer is introduced.
struct PlatformToolsSnapshot<'a> {
    adb_path: &'a str,
    runtime_generation: u64,
    platform_tools_revision: u64,
}

/// Integrated final execution seam. Inventory reconciliation, target probes,
/// qualification, root evidence, and the one start request all share one
/// runtime requester so request-count tests exercise the actual authority
/// boundary instead of testing the validator in isolation.
#[cfg(test)]
// The test seam exposes each independently injected authority source.
#[allow(clippy::too_many_arguments)]
fn start_real_execution_inner_with_runtime<R: RuntimeRequester>(
    review_handle: &str,
    qualification_state: Option<&AppState>,
    handles: &Mutex<SessionHandles>,
    root_qualification: &Mutex<RootQualificationStore>,
    executions: &mut ExecutionHandleStore,
    runtime: &R,
    platform_tools: &PlatformToolsSnapshot<'_>,
) -> Result<Value, String> {
    let mut executions = ExecutionStoreAccess::borrowed(executions);
    let admission_fence = match qualification_state {
        Some(state) => {
            crate::qualification_session::capture_execution_admission_fence(state, review_handle)?
        }
        None => None,
    };
    start_real_execution_inner_with_admission_fence(
        review_handle,
        qualification_state,
        handles,
        root_qualification,
        &mut executions,
        runtime,
        platform_tools,
        admission_fence,
        None,
    )
}

// Keep runtime, product state, and qualification authority as separate inputs.
#[allow(clippy::too_many_arguments)]
fn start_real_execution_inner_with_admission_fence<R: RuntimeRequester>(
    review_handle: &str,
    qualification_state: Option<&AppState>,
    handles: &Mutex<SessionHandles>,
    root_qualification: &Mutex<RootQualificationStore>,
    executions: &mut ExecutionStoreAccess<'_>,
    runtime: &R,
    platform_tools: &PlatformToolsSnapshot<'_>,
    admission_fence: Option<crate::qualification_session::QualificationAdmissionFence>,
    authorization: Option<NativeConfigurationWriteAuthorization>,
) -> Result<Value, String> {
    let review = handles
        .lock()
        .map_err(|_| session_error())?
        .review(review_handle)?
        .clone();
    validate_review_executable(&review, "real")?;

    if review
        .restricted_execution
        .as_ref()
        .is_some_and(|authority| authority.runtime_generation != platform_tools.runtime_generation)
    {
        return Err(stale_review(
            "The execution runtime changed after this review was prepared.",
        ));
    }

    let inventory_request =
        |request_type: &str, payload: Value| runtime_request(runtime, request_type, payload);
    let inventory = match inventory_request(
        "listAdbDevices",
        json!({ "adbPath": platform_tools.adb_path }),
    ) {
        Ok(inventory) => inventory,
        Err(error) => {
            // The final-gate inventory request can be the first request to
            // discover that the shared runtime session is gone, so it takes
            // the ordered runtime-loss transition instead of a plain
            // disconnected-device error.
            return Err(executions.with_store(|store| {
                resolve_runtime_request_failure(
                    qualification_state,
                    store,
                    &error,
                    device_disconnected,
                )
            })?);
        }
    };
    if let Some(state) = qualification_state {
        let reconciliation = executions.with_store(|store| {
            crate::commands::reconcile_inventory_snapshot_with_execution_store_and_hook(
                state,
                &inventory,
                platform_tools.runtime_generation,
                platform_tools.platform_tools_revision,
                store,
                || {},
            )
        })?;
        if let Err(error) = reconciliation {
            let resolved = if runtime_session_lost(state, &error) {
                executions.with_store(|store| resolve_proven_runtime_session_loss(state, store))?
            } else {
                device_disconnected()
            };
            return Err(resolved);
        }
    } else {
        crate::device_qualification::reconcile_inventory_with_context(
            handles,
            root_qualification,
            &inventory,
            platform_tools.runtime_generation,
            platform_tools.platform_tools_revision,
        )
        .map_err(|_| device_disconnected())?;
    }

    // Resolve the retained handle only after fresh reconciliation. A changed
    // transport, cardinality transition, or disappeared record therefore
    // produces a stable stale/disconnected error before any start request.
    let (serial, session_epoch, refreshed_review) = {
        let mut handles = handles.lock().map_err(|_| session_error())?;
        let refreshed = handles.review(review_handle)?.clone();
        let device = handles
            .device(&refreshed.device_handle)
            .map_err(|_| device_disconnected())?;
        if device.state != "available" {
            return Err(device_disconnected());
        }
        (device.serial.clone(), device.session_epoch, refreshed)
    };
    // Keep the active session's immutable product intent available for the
    // remaining final-gate projections. The authoritative probe below may
    // invalidate and close the session before catalog profile matching runs.
    let qualification_device_plan =
        qualification_state.and_then(crate::qualification_session::active_device_plan);
    let observation_failure_target = qualification_state.and_then(|state| {
        crate::qualification_session::capture_device_observation_failure_target(
            state,
            &refreshed_review.device_handle,
            session_epoch,
        )
    });
    let facts = match runtime_request(
        runtime,
        "probeDevice",
        json!({ "adbPath": platform_tools.adb_path, "serial": &serial }),
    ) {
        Ok(facts) => facts,
        Err(error) => {
            // A lost runtime session may already have accepted the probe
            // before the response was lost, so the whole process generation
            // fails closed instead of reporting only a failed probe for the
            // retained device.
            if qualification_state.is_some_and(|state| runtime_session_lost(state, &error)) {
                return Err(executions.with_store(|store| {
                    resolve_runtime_request_failure(
                        qualification_state,
                        store,
                        &error,
                        device_disconnected,
                    )
                })?);
            }
            if let Some(state) = qualification_state {
                let transition = crate::commands::qualification_transition_lock(state);
                let current = state
                    .handles
                    .lock()
                    .map_err(|_| session_error())?
                    .device(&refreshed_review.device_handle)
                    .is_ok_and(|device| {
                        device.state == "available"
                            && device.serial == serial
                            && device.session_epoch == session_epoch
                    });
                if current {
                    crate::qualification_session::observe_device_observation_failure_in_transition(
                        state,
                        observation_failure_target.clone(),
                    );
                }
                transition.release_and_retry_best_effort();
            }
            return Err(device_disconnected());
        }
    };
    let typed_probe_facts = crate::device_observation::DeviceProbeFacts::decode(&facts);
    let mut final_probe_observation = typed_probe_facts.as_ref().map(|probe_facts| {
        crate::device_observation::SelectedDeviceObservation::new(&refreshed_review.device_handle)
            .with_probe_facts(probe_facts)
            .with_session_epoch(session_epoch)
    });
    {
        let transition = qualification_state.map(crate::commands::qualification_transition_lock);
        let mut handles = handles.lock().map_err(|_| session_error())?;
        let current = handles
            .device(&refreshed_review.device_handle)
            .is_ok_and(|device| {
                device.state == "available"
                    && device.serial == serial
                    && device.session_epoch == session_epoch
            });
        if !current {
            return Err(device_disconnected());
        }
        handles
            .set_facts_for_epoch(
                &refreshed_review.device_handle,
                session_epoch,
                facts.clone(),
            )
            .map_err(|_| device_disconnected())?;
        drop(handles);
        let mut qualification_result = Ok(());
        if let Some(state) = qualification_state {
            match final_probe_observation.as_ref() {
                Some(observation) => {
                    qualification_result =
                        crate::device_observation::commit_selected_observation_in_transition(
                            state,
                            observation.clone(),
                        );
                }
                None => {
                    crate::qualification_session::observe_device_observation_failure_in_transition(
                        state,
                        observation_failure_target.clone(),
                    )
                }
            }
        }
        if let Some(transition) = transition {
            transition.release_and_retry_best_effort();
        }
        qualification_result?;
    }
    validate_target(&refreshed_review.target, &serial, &facts)?;
    validate_plan_digest(&refreshed_review)?;
    validate_retained_byo_inputs(&refreshed_review, &SystemInputReadability)?;

    // The passive qualification observation issues its own `qualifyDevice`
    // request, so it can be the first request to discover that the shared
    // runtime session is gone. That nested path sanitizes request failures, so
    // the proven loss is recorded here and resolved through the ordered
    // runtime-loss transition once the observation has returned and released
    // its own locks.
    let mut lost_runtime_session = false;
    let mut qualification_request = |request_type: &str, payload: Value| match runtime_request(
        runtime,
        request_type,
        payload,
    ) {
        Ok(value) => Ok(value),
        Err(error) => {
            if qualification_state.is_some_and(|state| runtime_session_lost(state, &error)) {
                lost_runtime_session = true;
            }
            Err(error)
        }
    };
    let observation = match qualification_state {
        Some(state) => crate::device_observation::qualify_reconciled_current_for_state(
            state,
            platform_tools.adb_path,
            platform_tools.runtime_generation,
            platform_tools.platform_tools_revision,
            Some(&refreshed_review.device_handle),
            observation_failure_target.clone(),
            &mut qualification_request,
        ),
        None => qualify_reconciled_current_with_runtime(
            handles,
            root_qualification,
            platform_tools.adb_path,
            platform_tools.runtime_generation,
            platform_tools.platform_tools_revision,
            Some(&refreshed_review.device_handle),
            &mut qualification_request,
        ),
    };
    if lost_runtime_session {
        if let Some(state) = qualification_state {
            return Err(
                executions.with_store(|store| resolve_proven_runtime_session_loss(state, store))?
            );
        }
    }
    let current = observation?;
    if current
        .context
        .as_ref()
        .is_none_or(|context| context.session_epoch != session_epoch)
    {
        return Err(device_disconnected());
    }
    let root_granted = if review_requires_root(&refreshed_review) {
        let current_context = current.context.as_ref().ok_or_else(|| {
            safe_error(
                "device_qualification_incomplete",
                "The current device qualification context is incomplete.",
            )
        })?;
        let root_key = RootQualificationKey::from_context(current_context);
        root_qualification
            .lock()
            .map_err(|_| {
                safe_error(
                    "qualification_state_unavailable",
                    "Device qualification state is unavailable.",
                )
            })?
            .get(&root_key)
            .is_some_and(|result| result == RootQualificationState::Granted)
    } else {
        false
    };
    validate_final_qualification(&refreshed_review, &current, root_granted)?;

    let current_profile_id = qualification_device_plan.as_ref().and_then(|device_plan| {
        let state = qualification_state?;
        let catalog = crate::commands::catalog(state).ok()?.internal_payload();
        let match_result = runtime_request(
            runtime,
            "matchDevice",
            json!({ "catalog": catalog, "facts": facts }),
        )
        .inspect_err(|error| {
            // The catalog match is qualification-only, so an ordinary failure
            // still only reports a device observation failure below. A proven
            // runtime-session loss is not an ordinary failure: it is resolved
            // through the ordered runtime-loss transition instead of being
            // presented as an observation of a dead device session.
            if qualification_state.is_some_and(|state| runtime_session_lost(state, error)) {
                lost_runtime_session = true;
            }
        })
        .ok()?;
        let public = crate::commands::public_match(&match_result, Some(&serial));
        let projection = crate::device_observation::DeviceMatchProjection::decode(&public)?;
        crate::device_observation::matched_profile_id(&projection, device_plan)
    });
    if lost_runtime_session {
        if let Some(state) = qualification_state {
            return Err(
                executions.with_store(|store| resolve_proven_runtime_session_loss(state, store))?
            );
        }
    }

    {
        let transition = qualification_state.map(crate::commands::qualification_transition_lock);
        let handles = handles.lock().map_err(|_| session_error())?;
        let device = handles
            .device(&refreshed_review.device_handle)
            .map_err(|_| device_disconnected())?;
        if device.state != "available"
            || device.serial != serial
            || device.session_epoch != session_epoch
            || device.facts_session_epoch != Some(session_epoch)
        {
            return Err(device_disconnected());
        }
        drop(handles);

        let mut qualification_result = Ok(());
        if let (Some(state), Some(observation)) =
            (qualification_state, final_probe_observation.take())
        {
            let mut observation = observation.with_snapshot(&current.snapshot);
            if qualification_device_plan.is_some() {
                if let Some(profile_id) = current_profile_id {
                    observation = observation.with_profile_id(profile_id);
                    qualification_result =
                        crate::device_observation::commit_selected_observation_in_transition(
                            state,
                            observation,
                        );
                } else {
                    // Catalog matching is qualification-only at this point. Its
                    // failure invalidates the attempt but never changes the
                    // already validated product execution decision.
                    crate::qualification_session::observe_device_observation_failure_in_transition(
                        state,
                        observation_failure_target,
                    );
                }
            } else {
                qualification_result =
                    crate::device_observation::commit_selected_observation_in_transition(
                        state,
                        observation,
                    );
            }
        }
        if let Some(transition) = transition {
            transition.release_and_retry_best_effort();
        }
        qualification_result?;
    }

    if let Some(state) = qualification_state {
        if let Err(error) = revalidate_profile_for_start(state, runtime, &refreshed_review, &facts)
        {
            return Err(executions.with_store(|store| {
                resolve_runtime_request_failure(Some(state), store, &error, || error.clone())
            })?);
        }
    }
    let setup_location_attempt_sequence =
        executions.with_store(ExecutionHandleStore::issue_setup_location_attempt_sequence)??;
    let setup_location_lease = setup_location_lease_for_review(
        &refreshed_review,
        session_epoch,
        platform_tools.runtime_generation,
        setup_location_attempt_sequence,
    )?;
    let unresolved_real_start = UnresolvedRealStart {
        runtime_generation: platform_tools.runtime_generation,
        attempt_sequence: setup_location_attempt_sequence,
        device_handle: refreshed_review.device_handle.clone(),
        plan_digest: refreshed_review.plan_digest.clone(),
    };
    executions.retain_unresolved_real_start_with_policy(
        unresolved_real_start.clone(),
        authorization.is_some(),
    )?;
    let operation_fence = if authorization.is_some() {
        executions.operation_fence_binding(&unresolved_real_start)?
    } else {
        None
    };
    let start_response = if let Some(lease) = setup_location_lease.as_ref() {
        let transition = qualification_state.map(crate::commands::qualification_transition_lock);
        let current = handles
            .lock()
            .map_err(|_| session_error())?
            .device(&refreshed_review.device_handle)
            .is_ok_and(|device| {
                device.state == "available"
                    && device.serial == serial
                    && device.session_epoch == session_epoch
                    && device.facts_session_epoch == Some(session_epoch)
            });
        let profile_current = qualification_state.is_none_or(|state| {
            refreshed_review.response["profileSelectionHandle"]
                .as_str()
                .is_some_and(|selected| {
                    crate::commands::require_profile_selection(
                        state,
                        &refreshed_review.device_handle,
                        Some(selected),
                        None,
                    )
                    .is_ok()
                })
        });
        if !current || !profile_current {
            let release_result = executions.release_unrequested_real_start(&unresolved_real_start);
            if let Some(transition) = transition {
                transition.release_and_retry_best_effort();
            }
            if !release_result? {
                return Err(runtime_session_lost_error());
            }
            return Err(device_disconnected());
        }
        if let Some(waiver) = &refreshed_review.configuration_backup_waiver {
            if let Err(error) = executions.consume_configuration_backup_waiver(&waiver.digest) {
                executions.release_unrequested_real_start(&unresolved_real_start)?;
                return Err(error);
            }
        }
        executions.set_pending_setup_location_lease(Some(lease.clone()))?;
        let mut response = request_real_start_authorized(
            runtime,
            &refreshed_review,
            Some(lease),
            operation_fence.as_ref(),
            authorization,
        );
        if response.is_err() {
            let revocation = qualification_state
                .map(|state| retire_setup_location_lease_attempt(state, &lease))
                .unwrap_or_else(|| Err(runtime_session_lost_error()));
            if let Err(error) = revocation {
                // The start response may have been lost after the worker began.
                // Keep both the lease and start reservation until revocation is
                // acknowledged, so later work cannot replace its authority.
                response = Err(error);
            } else {
                if executions.clear_setup_location_lease_after_revocation(&lease)? {
                    executions.release_start()?;
                } else {
                    response = Err(runtime_session_lost_error());
                }
            }
        }
        if let Some(transition) = transition {
            transition.release_and_retry_best_effort();
        }
        response
    } else {
        let transition = qualification_state.map(crate::commands::qualification_transition_lock);
        let admission = qualification_state
            .map(|state| {
                let selected = refreshed_review.response["profileSelectionHandle"]
                    .as_str()
                    .ok_or_else(|| stale_review("Choose a Device Profile and review again."))?;
                crate::commands::require_profile_selection(
                    state,
                    &refreshed_review.device_handle,
                    Some(selected),
                    None,
                )
                .map(|_| ())
            })
            .transpose();
        if let Err(error) = admission {
            executions.release_unrequested_real_start(&unresolved_real_start)?;
            return Err(error);
        }
        if let Some(waiver) = &refreshed_review.configuration_backup_waiver {
            if let Err(error) = executions.consume_configuration_backup_waiver(&waiver.digest) {
                executions.release_unrequested_real_start(&unresolved_real_start)?;
                return Err(error);
            }
        }
        let response = request_real_start_authorized(
            runtime,
            &refreshed_review,
            None,
            operation_fence.as_ref(),
            authorization,
        );
        if let Some(transition) = transition {
            transition.release_and_retry_best_effort();
        }
        response
    };
    let start_result = match start_response {
        Ok(public) => public,
        Err(error) => {
            let rejection_proven =
                execution_start_error_proves_rejection(qualification_state, &error);
            if rejection_proven && executions.pending_setup_location_lease_is_none()? {
                executions.clear_durable_operation_fence()?;
            }
            return Err(executions.with_store(|store| {
                if rejection_proven && store.pending_setup_location_lease.is_none() {
                    store.clear_unresolved_real_start(&unresolved_real_start);
                    store.release_start();
                }
                resolve_runtime_request_failure(qualification_state, store, &error, || {
                    real_start_error(&error)
                })
            })?);
        }
    };
    // The runtime accepted the start request, so an execution now exists
    // outside this process. A success response that cannot establish the
    // local execution identity is a fatal runtime ownership failure, not an
    // ordinary start failure: the unknown worker could keep mutating behind
    // the app's ownership model. Fail the runtime session when this seam owns
    // one, then resolve the loss through the ordered authority transition
    // while the execution store is still held. The identity rule is not
    // qualification-specific, so it holds for every caller.
    if real_start_execution_identity(&start_result).is_none() {
        let Some(state) = qualification_state else {
            return Err(runtime_session_lost_error());
        };
        state.sidecar.invalidate_runtime_session();
        return Err(
            executions.with_store(|store| resolve_proven_runtime_session_loss(state, store))?
        );
    }
    if let Some(state) = qualification_state {
        // The sidecar start request is complete. Retain product admission and
        // notify qualification as one ordered transition so inventory or a
        // terminal report cannot cross the commit-to-observation boundary.
        let transition = crate::commands::qualification_transition_lock(state);
        let result = (|| {
            let (public, mapping) = executions.with_store(|store| {
                let public =
                    bind_real_start_result(store, review_handle, refreshed_review, &start_result)?;
                if !store.clear_unresolved_real_start(&unresolved_real_start) {
                    return Err(runtime_session_lost_error());
                }
                let mapping = public
                    .get("executionHandle")
                    .and_then(Value::as_str)
                    .map(|execution_handle| {
                        store.mapping(
                            ExecutionKind::Real,
                            execution_handle,
                            REAL_EXECUTION_UNAVAILABLE,
                        )
                    })
                    .transpose()?;
                Ok((public, mapping))
            })??;
            if let Some(mapping) = mapping {
                observe_real_admission(state, admission_fence.as_ref(), &mapping, &mapping.review);
            }
            Ok(public)
        })();
        transition.release_and_retry_best_effort();
        result
    } else {
        executions.with_store(|store| {
            let public =
                bind_real_start_result(store, review_handle, refreshed_review, &start_result)?;
            if !store.clear_unresolved_real_start(&unresolved_real_start) {
                return Err(runtime_session_lost_error());
            }
            Ok(public)
        })?
    }
}

/// Resolve one failed runtime request in a real-execution start seam.
///
/// A lost runtime session means the sidecar may already have accepted the
/// request and begun device mutations before the response was lost, so the
/// product clears every piece of authority derived from that process
/// generation and publishes the loss to qualification through the ordered
/// runtime-loss transition while the caller already owns the execution store.
/// The caller then receives the sanitized runtime-loss failure. `ordinary`
/// produces the error every other failure already had at that request, so a
/// seam without qualification state keeps its previous behavior.
fn resolve_runtime_request_failure(
    qualification_state: Option<&AppState>,
    executions: &mut ExecutionHandleStore,
    error: &str,
    ordinary: impl FnOnce() -> String,
) -> String {
    let Some(state) = qualification_state else {
        return ordinary();
    };
    if !runtime_session_lost(state, error) {
        return ordinary();
    }
    resolve_proven_runtime_session_loss(state, executions)
}

fn execution_start_error_proves_rejection(
    qualification_state: Option<&AppState>,
    error: &str,
) -> bool {
    execution_session_loss(error).is_none()
        && !qualification_state.is_some_and(|state| runtime_session_lost(state, error))
}

/// Clear every piece of authority derived from a runtime session that is
/// already proven lost and return the sanitized public failure.
///
/// A nested observation request can prove the loss without surfacing the raw
/// request error, so the seam records that proof and resolves it here. The
/// caller already owns the execution store.
fn resolve_proven_runtime_session_loss(
    state: &AppState,
    executions: &mut ExecutionHandleStore,
) -> String {
    // A preflight reservation is not evidence that startExecution reached the
    // runtime. release_start keeps any unresolved-start fence or Setup Location
    // lease that was installed before a potentially accepted start request.
    executions.release_start();
    invalidate_lost_runtime_authority_with_store(state, executions);
    runtime_session_lost_error()
}

fn request_real_start(
    runtime: &impl RuntimeRequester,
    review: &ReviewedPlanSnapshot,
    setup_location_lease: Option<&SetupLocationExecutionLease>,
) -> Result<Value, String> {
    request_real_start_authorized(runtime, review, setup_location_lease, None, None)
}

fn request_real_start_authorized(
    runtime: &impl RuntimeRequester,
    review: &ReviewedPlanSnapshot,
    setup_location_lease: Option<&SetupLocationExecutionLease>,
    operation_fence: Option<&OperationFenceBinding>,
    authorization: Option<NativeConfigurationWriteAuthorization>,
) -> Result<Value, String> {
    // The raw runtime error is preserved so the start seam can distinguish a
    // lost runtime session from an ordinary start rejection before the error is
    // sanitized for the frontend.
    let mut payload = json!({
        "plan": review.response.get("plan"),
        "planDigest": review.plan_digest,
        "mode": "real",
        "targetDevice": review.target,
    });
    if let Some(authority) = review.restricted_execution.as_ref() {
        if runtime.generation() != Some(authority.runtime_generation) {
            return Err(stale_review(
                "The execution runtime changed after this review was prepared.",
            ));
        }
        payload["reviewAuthorityId"] = json!(authority.review_authority_id);
    }
    if authorization
        .as_ref()
        .is_some_and(|authority| runtime.generation() != Some(authority.runtime_generation()))
    {
        return Err(stale_review(
            "The execution runtime changed during native configuration confirmation.",
        ));
    }
    if let Some(lease) = setup_location_lease {
        payload["setupLocationLease"] =
            serde_json::to_value(lease).map_err(|_| runtime_session_lost_error())?;
    }
    if let Some(operation_fence) = operation_fence {
        payload["operationFence"] =
            serde_json::to_value(operation_fence).map_err(|_| runtime_session_lost_error())?;
    }
    runtime.request_with_trusted_claims(
        "startExecution",
        payload,
        authorization.map(NativeConfigurationWriteAuthorization::into_claim),
    )
}

fn setup_location_lease_for_review(
    review: &ReviewedPlanSnapshot,
    session_epoch: u64,
    runtime_generation: u64,
    attempt_sequence: u64,
) -> Result<Option<SetupLocationExecutionLease>, String> {
    let plan = review
        .response
        .get("plan")
        .ok_or_else(|| stale_review("The retained reviewed plan is no longer available."))?;
    let native_snapshots = plan.get("copy_commit_snapshots");
    let camel_case_snapshots = plan.get("copyCommitSnapshots");
    if native_snapshots.is_some() && camel_case_snapshots.is_some() {
        return Err(stale_review(
            "The retained reviewed plan has ambiguous copy snapshot fields.",
        ));
    }
    let snapshots_value = native_snapshots.or(camel_case_snapshots);
    let snapshots = match snapshots_value {
        Some(Value::Array(snapshots)) => snapshots.as_slice(),
        Some(_) => {
            return Err(stale_review(
                "The retained reviewed plan has invalid copy snapshots.",
            ));
        }
        None => &[],
    };
    let bindings = snapshots
        .iter()
        .filter_map(|snapshot| snapshot.get("setupLocationBinding"))
        .collect::<Vec<_>>();
    if bindings.is_empty() {
        return Ok(None);
    }
    if bindings
        .iter()
        .any(|binding| binding.get("sessionEpoch").and_then(Value::as_u64) != Some(session_epoch))
    {
        return Err(safe_error(
            "setup_location_session_stale",
            "The reviewed Setup Location belongs to an earlier device session. Review the plan again.",
        ));
    }
    let qualification = review.qualification_context.as_ref().ok_or_else(|| {
        safe_error(
            "setup_location_session_unavailable",
            "Current device-session authority is unavailable for this Setup Location.",
        )
    })?;
    if qualification.device_handle != review.device_handle
        || qualification.session_epoch != session_epoch
        || qualification.runtime_generation != runtime_generation
    {
        return Err(safe_error(
            "setup_location_session_stale",
            "The reviewed Setup Location belongs to an earlier device session. Review the plan again.",
        ));
    }
    let plan_id = plan
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| stale_review("The retained reviewed plan identity is invalid."))?;
    let lease = SetupLocationExecutionLease {
        attempt_sequence,
        device_handle: review.device_handle.clone(),
        session_epoch,
        runtime_generation,
        plan_id: plan_id.to_string(),
        plan_digest: review.plan_digest.to_lowercase(),
    };
    lease.validate().map_err(|_| {
        safe_error(
            "setup_location_session_unavailable",
            "Current device-session authority is unavailable for this Setup Location.",
        )
    })?;
    Ok(Some(lease))
}

fn bind_real_start_result(
    executions: &mut ExecutionHandleStore,
    review_handle: &str,
    review: ReviewedPlanSnapshot,
    start_result: &Value,
) -> Result<Value, String> {
    let Some((report, sidecar_id)) = real_start_execution_identity(start_result) else {
        return Err(real_start_failed());
    };
    let mapping = executions.bind_started(
        ExecutionKind::Real,
        sidecar_id,
        review_handle.to_string(),
        review,
    );
    Ok(project_real_snapshot(&mapping, report))
}

/// Execution identity required to own an accepted real execution locally.
///
/// A successful `startExecution` response always carries a non-empty
/// execution id. A structurally complete response that omits it proves the
/// runtime accepted work the app cannot identify, poll, cancel, or bind to
/// qualification, so the caller must treat it as fatal runtime-session loss
/// instead of a bounded start failure.
fn real_start_execution_identity(start_result: &Value) -> Option<(&Value, String)> {
    let report = start_result.get("execution")?;
    let sidecar_id = report
        .get("executionId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())?
        .to_string();
    Some((report, sidecar_id))
}

/// Feed one committed real-execution admission to the active attempt.
///
/// The admission is observed after the product mapping exists and before the
/// start result is published, so a qualification attempt can never bind an
/// execution the product has not started.
fn observe_real_admission(
    state: &AppState,
    admission_fence: Option<&crate::qualification_session::QualificationAdmissionFence>,
    mapping: &ExecutionMapping,
    review: &ReviewedPlanSnapshot,
) {
    if !cfg!(feature = "real-execution") {
        return;
    }
    crate::qualification_session::observe_reserved_real_execution_admission_in_transition(
        state,
        admission_fence,
        crate::qualification_session::ExecutionAdmissionObservation {
            execution_handle: mapping.public_handle.clone(),
            review: crate::qualification_session::review_observation(
                &mapping.review_handle,
                review,
            ),
            device_handle: review.device_handle.clone(),
        },
    );
}

/// One authoritative resolution produced by the product terminal monitor.
#[derive(Clone, Debug)]
enum RealExecutionMonitorEvent {
    /// The monitor retained one terminal execution transition.
    Terminal {
        observation: crate::qualification_session::TerminalExecutionObservation,
    },
    /// The runtime session that owned the execution is gone, so the execution
    /// was resolved through the existing authoritative loss semantics.
    Lost { execution_handle: String },
}

/// Operator-facing description of one monitor resolution. It never contains a
/// device serial, filesystem path, or report content.
fn monitor_resolution_message(event: &RealExecutionMonitorEvent) -> String {
    match event {
        RealExecutionMonitorEvent::Terminal { observation } => format!(
            "real execution {} retained an authoritative terminal transition",
            observation.execution_handle
        ),
        RealExecutionMonitorEvent::Lost { execution_handle } => format!(
            "real execution {execution_handle} was resolved through its runtime session loss"
        ),
    }
}

/// Interval between authoritative status polls while an execution runs.
const REAL_EXECUTION_MONITOR_INTERVAL: Duration = Duration::from_millis(1_000);
/// Longest backoff applied after repeated transient status failures.
const REAL_EXECUTION_MONITOR_MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Start the product-owned terminal monitor for one real execution.
///
/// Every guarded real execution gets exactly one monitor, whether or not a
/// qualification attempt is active or qualification mode is enabled: the
/// product must retain its own terminal transition (report bytes, device and
/// root authority invalidation, launch action) before an execution can be
/// considered finished. The monitor never abandons an execution after a
/// transient failure. When the runtime session that owned the execution is
/// gone it resolves the execution through the same authoritative loss
/// semantics every other execution path uses, so an execution is never left
/// active merely because observation stopped.
fn spawn_real_execution_terminal_monitor(app: AppHandle, execution_handle: String) {
    if !cfg!(feature = "real-execution") {
        return;
    }
    std::thread::spawn(move || {
        let state = app.state::<AppState>();
        let resolution =
            monitor_real_terminal(&execution_handle, &state, &state.sidecar, &mut |interval| {
                std::thread::sleep(interval)
            })
            .map(|event| monitor_resolution_message(&event));
        #[cfg(debug_assertions)]
        if let Some(message) = resolution {
            eprintln!("{message}");
        }
        #[cfg(not(debug_assertions))]
        let _ = resolution;
    });
}

/// Run one terminal monitor until the execution is resolved.
///
/// Returns the authoritative resolution, or `None` when the execution was
/// already terminal or its mapping was dropped, so the monitor only ever
/// reports a transition it actually committed. Transient runtime failures back
/// off and retry forever: giving up would leave the execution store active
/// without any authority tracking it.
fn monitor_real_terminal<R, W>(
    execution_handle: &str,
    state: &AppState,
    runtime: &R,
    wait: &mut W,
) -> Option<RealExecutionMonitorEvent>
where
    R: RuntimeRequester,
    W: FnMut(Duration),
{
    monitor_real_terminal_with_loss_recovery(
        execution_handle,
        state,
        runtime,
        wait,
        &mut recover_from_real_execution_loss,
    )
}

/// Injectable loss-recovery boundary so retry behavior remains deterministic
/// under test. Production always supplies the authoritative product recovery.
fn monitor_real_terminal_with_loss_recovery<R, W, F>(
    execution_handle: &str,
    state: &AppState,
    runtime: &R,
    wait: &mut W,
    recover_loss: &mut F,
) -> Option<RealExecutionMonitorEvent>
where
    R: RuntimeRequester,
    W: FnMut(Duration),
    F: FnMut(&AppState, &str, &str) -> Result<(), String>,
{
    let mut interval = REAL_EXECUTION_MONITOR_INTERVAL;
    let mut pending_loss: Option<String> = None;
    let mut pending_terminal: Option<(ExecutionMapping, Value, String, String)> = None;
    loop {
        if let Some(error) = pending_loss.as_deref() {
            match recover_loss(state, execution_handle, error) {
                Ok(()) => {
                    return Some(RealExecutionMonitorEvent::Lost {
                        execution_handle: execution_handle.to_string(),
                    });
                }
                Err(_) => {
                    interval = (interval * 2).min(REAL_EXECUTION_MONITOR_MAX_BACKOFF);
                    wait(interval);
                    continue;
                }
            }
        }
        if let Some((mapping, report, observed_status, observed_at)) = pending_terminal.as_ref() {
            match retain_terminal_real_execution(
                state,
                mapping,
                report,
                observed_status,
                observed_at,
            ) {
                Ok(Some(event)) => return Some(event),
                Ok(None) => return None,
                Err(_) if state.executions.is_poisoned() => {
                    pending_terminal = None;
                    pending_loss = Some(runtime_session_lost_error());
                    continue;
                }
                Err(_) => {
                    interval = (interval * 2).min(REAL_EXECUTION_MONITOR_MAX_BACKOFF);
                    wait(interval);
                    continue;
                }
            }
        }
        let mapping = match state.executions.lock() {
            Ok(store) => {
                if store.terminal_retained(ExecutionKind::Real, execution_handle) {
                    return None;
                }
                match store.mapping(
                    ExecutionKind::Real,
                    execution_handle,
                    REAL_EXECUTION_UNAVAILABLE,
                ) {
                    Ok(mapping) => mapping,
                    Err(_) => {
                        pending_loss = Some(unknown_execution_error());
                        continue;
                    }
                }
            }
            Err(_) => {
                pending_loss = Some(runtime_session_lost_error());
                continue;
            }
        };
        match runtime_request(
            runtime,
            "getExecution",
            json!({ "executionId": mapping.sidecar_id }),
        ) {
            Ok(response) => {
                let report = response.get("execution").cloned().unwrap_or(Value::Null);
                if is_terminal_status(report.get("status").and_then(Value::as_str)) {
                    let Some(observed_status) = report
                        .get("status")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                    else {
                        continue;
                    };
                    match crate::qualification_session::current_timestamp() {
                        Ok(observed_at) => {
                            pending_terminal =
                                Some((mapping, report, observed_status, observed_at));
                            interval = REAL_EXECUTION_MONITOR_INTERVAL;
                            continue;
                        }
                        Err(_) => {
                            interval = (interval * 2).min(REAL_EXECUTION_MONITOR_MAX_BACKOFF);
                        }
                    }
                } else {
                    interval = REAL_EXECUTION_MONITOR_INTERVAL;
                }
            }
            Err(error) if execution_session_loss(&error).is_some() => {
                pending_loss = Some(error);
            }
            Err(_) => {
                interval = (interval * 2).min(REAL_EXECUTION_MONITOR_MAX_BACKOFF);
            }
        }
        wait(interval);
    }
}

/// Retain one authoritative terminal transition exactly once, then feed the
/// committed typed result to the active qualification attempt.
///
/// The qualification attempt receives the transition only after the product
/// terminal state, authority invalidation, launch action, and report bytes are
/// retained, so it can never observe a terminal state the product has not
/// committed.
fn retain_terminal_real_execution(
    state: &AppState,
    mapping: &ExecutionMapping,
    report: &Value,
    observed_status: &str,
    observed_at: &str,
) -> Result<Option<RealExecutionMonitorEvent>, String> {
    retain_terminal_real_execution_with_lease_revoker(
        state,
        mapping,
        report,
        observed_status,
        observed_at,
        |lease| revoke_setup_location_lease(state, lease),
    )
}

fn retain_terminal_real_execution_with_lease_revoker(
    state: &AppState,
    mapping: &ExecutionMapping,
    report: &Value,
    observed_status: &str,
    observed_at: &str,
    revoke_lease: impl FnOnce(&SetupLocationExecutionLease) -> Result<(), String>,
) -> Result<Option<RealExecutionMonitorEvent>, String> {
    retain_terminal_real_execution_with_claim_builder(
        state,
        mapping,
        report,
        observed_status,
        observed_at,
        revoke_lease,
        |report_runtime| {
            crate::qualification_session::restricted_qualification_report_for_terminal_in_transition(
                state,
                &mapping.public_handle,
                &mapping.review_handle,
                &mapping.review.device_handle,
                mapping.review.response.get("plan").unwrap_or(&Value::Null),
                mapping
                    .review
                    .restricted_execution
                    .as_ref()
                    .map(|authority| &authority.step_requirements),
                report,
                report_runtime,
                mapping
                    .review
                    .restricted_execution
                    .as_ref()
                    .map(|authority| authority.runtime_generation),
                observed_status,
            )
        },
    )
}

fn retain_terminal_real_execution_with_claim_builder(
    state: &AppState,
    mapping: &ExecutionMapping,
    report: &Value,
    observed_status: &str,
    observed_at: &str,
    revoke_lease: impl FnOnce(&SetupLocationExecutionLease) -> Result<(), String>,
    build_claim: impl FnOnce(
        &Value,
    ) -> Result<
        crate::qualification_session::RestrictedQualificationReport,
        String,
    >,
) -> Result<Option<RealExecutionMonitorEvent>, String> {
    // Reject a response whose captured mapping no longer owns the product
    // execution before consulting report metadata or touching device/root
    // authority. Recheck below after report construction because ownership can
    // change while the report bytes are being prepared.
    {
        let executions = state.executions.lock().map_err(|_| {
            safe_error(
                "execution_state_unavailable",
                "Real-device execution state is unavailable.",
            )
        })?;
        if executions.terminal_retained(ExecutionKind::Real, &mapping.public_handle)
            || !executions.owns_active_mapping(mapping)
        {
            return Ok(None);
        }
    }
    let report_runtime = state.sidecar.execution_report_runtime().map_err(|_| {
        safe_error(
            "report_serialization_failed",
            "The sanitized execution runtime metadata could not be serialized.",
        )
    })?;
    let identity_failed = report_has_identity_failure(report);
    let root_failed = !identity_failed && report_has_root_authority_failure(report);
    // Execution state precedes the transition gate everywhere it is needed.
    // The status/report sidecar work above is complete, so the gate covers
    // only product retention and the matching qualification notification.
    let mut executions = state.executions.lock().map_err(|_| {
        safe_error(
            "execution_state_unavailable",
            "Real-device execution state is unavailable.",
        )
    })?;
    let transition = crate::commands::qualification_transition_lock(state);
    if executions.terminal_retained(ExecutionKind::Real, &mapping.public_handle) {
        return Ok(None);
    }
    if !executions.owns_active_mapping(mapping) {
        return Ok(None);
    }
    let (restricted_qualification, claim_invalidated) = match build_claim(&report_runtime)? {
        crate::qualification_session::RestrictedQualificationReport::NotApplicable => (None, false),
        crate::qualification_session::RestrictedQualificationReport::Available(claim) => {
            (Some(claim), false)
        }
        crate::qualification_session::RestrictedQualificationReport::Invalid => (None, true),
    };
    let serialized_report = production_execution_report_bytes_for_with_qualification(
        mapping,
        report,
        report_runtime.clone(),
        restricted_qualification.clone(),
    )?;
    let qualification_claim_invalidated =
        claim_invalidated || serialized_report.qualification_claim_invalidated;
    let restricted_qualification = if qualification_claim_invalidated {
        None
    } else {
        restricted_qualification
    };
    if identity_failed {
        if let Some(lease) = executions.setup_location_lease() {
            revoke_lease(&lease)?;
            if !executions.clear_setup_location_lease_after_revocation(&lease) {
                return Err(runtime_session_lost_error());
            }
        }
        invalidate_identity_terminal_authority(&state.handles, &state.root_qualification, mapping)?;
    } else if root_failed {
        invalidate_root_terminal_authority(&state.handles, &state.root_qualification, mapping)?;
    }
    let launch_expected = eligible_launch_label(mapping, report).is_some();
    let launch_action = executions.launch_action(mapping, report);
    if launch_expected && launch_action.is_none() {
        return Err(safe_error(
            "launch_action_retention_failed",
            "The completed execution action could not be retained.",
        ));
    }
    if !executions.mark_terminal_with_qualification_report(
        ExecutionKind::Real,
        &mapping.public_handle,
        report.clone(),
        report_runtime,
        restricted_qualification,
    ) {
        return Err(safe_error(
            "execution_state_unavailable",
            "Real-device execution state is unavailable.",
        ));
    }
    let observation = crate::qualification_session::TerminalExecutionObservation {
        execution_handle: mapping.public_handle.clone(),
        status: Some(observed_status.to_string()),
        observed_at: observed_at.to_string(),
        report_available: true,
        report_bytes: Some(serialized_report.bytes),
        authority_invalidated: identity_failed || root_failed,
    };
    let lifecycle_observation = if qualification_claim_invalidated {
        crate::qualification_session::QualificationLifecycleObservation::
            RealExecutionTerminalWithInvalidClaim(Box::new(observation.clone()))
    } else {
        crate::qualification_session::QualificationLifecycleObservation::RealExecutionTerminal(
            Box::new(observation.clone()),
        )
    };
    crate::qualification_session::observe_in_transition(state, lifecycle_observation);
    drop(executions);
    if transition.release_and_retry().is_err() {
        eprintln!(
            "The retained execution terminal is safe; qualification candidate materialization remains pending for status recovery."
        );
    }
    Ok(Some(RealExecutionMonitorEvent::Terminal { observation }))
}

/// Project one real execution for the client.
///
/// Terminal retention, device and root authority invalidation, launch-action
/// creation, report retention, and qualification notification are owned by the
/// product terminal monitor. This command only publishes retained product
/// state, so polling it can never advance product or qualification lifecycle
/// state. A runtime session that is already gone is reported as unavailable
/// and is resolved by the monitor through the authoritative loss semantics.
#[tauri::command]
pub fn get_real_execution(
    execution_handle: String,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    get_real_execution_inner_with_runtime(&execution_handle, &state.executions, &state.sidecar)
}

/// Retrieve one real execution report as a pure projection. The runtime
/// requester is injectable so deterministic tests exercise the same mapping and
/// projection path as the Tauri command without starting a native process.
fn get_real_execution_inner_with_runtime<R>(
    execution_handle: &str,
    executions: &Mutex<ExecutionHandleStore>,
    runtime: &R,
) -> Result<Value, String>
where
    R: RuntimeRequester,
{
    let mapping = {
        let executions = executions
            .lock()
            .map_err(|_| real_execution_state_error())?;
        if executions.is_lost(execution_handle) {
            return Ok(lost_real_execution_snapshot(
                execution_handle,
                executions.lost_mapping(execution_handle).as_ref(),
            ));
        }
        if let Some(snapshot) = retained_real_execution_snapshot(&executions, execution_handle) {
            return Ok(snapshot);
        }
        executions.mapping(
            ExecutionKind::Real,
            execution_handle,
            REAL_EXECUTION_UNAVAILABLE,
        )?
    };
    let response = match runtime_request(
        runtime,
        "getExecution",
        json!({ "executionId": mapping.sidecar_id }),
    ) {
        Ok(response) => response,
        Err(error) if execution_session_loss(&error).is_some() => {
            return Err(safe_error(
                "execution_unavailable",
                REAL_EXECUTION_UNAVAILABLE,
            ));
        }
        Err(_) => {
            return Err(safe_error(
                "execution_status_failed",
                "Real-device execution status could not be refreshed.",
            ));
        }
    };
    let report = response.get("execution").ok_or_else(|| {
        safe_error(
            "execution_status_failed",
            "Real-device execution returned an invalid status report.",
        )
    })?;
    let executions = executions
        .lock()
        .map_err(|_| real_execution_state_error())?;
    if executions.is_lost(execution_handle) {
        return Ok(lost_real_execution_snapshot(
            execution_handle,
            executions.lost_mapping(execution_handle).as_ref(),
        ));
    }
    if let Some(snapshot) = retained_real_execution_snapshot(&executions, execution_handle) {
        return Ok(snapshot);
    }
    let mut visible_report = report.clone();
    if is_terminal_status(report.get("status").and_then(Value::as_str)) {
        visible_report["status"] = Value::String("running".to_string());
        visible_report["finishedAt"] = Value::Null;
    }
    let mut public = project_real_snapshot(&mapping, &visible_report);
    public["launchAction"] = executions
        .retained_launch_action(execution_handle)
        .unwrap_or(Value::Null);
    let launch_action_present = public
        .get("launchAction")
        .and_then(Value::as_object)
        .is_some();
    attach_terminal_policy(&mut public, launch_action_present);
    Ok(public)
}

fn retained_real_execution_snapshot(
    executions: &ExecutionHandleStore,
    execution_handle: &str,
) -> Option<Value> {
    if !executions.terminal_retained(ExecutionKind::Real, execution_handle) {
        return None;
    }
    let mapping = executions
        .mapping(
            ExecutionKind::Real,
            execution_handle,
            REAL_EXECUTION_UNAVAILABLE,
        )
        .ok()?;
    let stored = executions.terminal_report(execution_handle).ok()?;
    let mut public = project_real_snapshot(&mapping, &stored.report);
    public["launchAction"] = executions
        .retained_launch_action(execution_handle)
        .unwrap_or(Value::Null);
    let launch_action_present = public
        .get("launchAction")
        .and_then(Value::as_object)
        .is_some();
    attach_terminal_policy(&mut public, launch_action_present);
    Some(public)
}

fn lost_real_execution_snapshot(
    execution_handle: &str,
    mapping: Option<&ExecutionMapping>,
) -> Value {
    let report = json!({
        "status": "failed",
        "errors": [{
            "code": "execution_unavailable",
            "message": REAL_EXECUTION_UNAVAILABLE,
        }],
        "warnings": [],
        "recipes": [],
    });
    if let Some(mapping) = mapping {
        let mut public = project_real_snapshot(mapping, &report);
        public["executionHandle"] = Value::String(execution_handle.to_string());
        public["launchAction"] = Value::Null;
        public["terminalPolicy"]["terminalResolution"] = Value::String("runtime_lost".to_string());
        public["terminalPolicy"]["availableControls"] = json!(["fresh_workflow"]);
        return public;
    }
    json!({
        "executionHandle": execution_handle,
        "reviewHandle": "",
        "simulated": false,
        "verificationScope": "real_device",
        "target": { "label": "Connected Android device" },
        "status": "failed",
        "startedAt": null,
        "finishedAt": null,
        "latestSequence": 0,
        "terminal": true,
        "recipes": [],
        "warnings": [],
        "errors": [{
            "message": REAL_EXECUTION_UNAVAILABLE,
            "remediation": {
                "kind": "reconnect_device",
                "title": "Reconnect the device",
                "message": "Reconnect the device, then create and review a fresh plan before another execution.",
            },
        }],
        "completion": {
            "classification": "failed",
            "counts": { "total": 0, "completed": 0, "skipped": 0, "blocked": 0, "failed": 0, "cancelled": 0, "pending": 0 },
            "warningCount": 0,
            "partialChangesPossible": true,
            "features": [],
        },
        "progress": { "currentFeature": null, "currentAction": null },
        "launchAction": null,
        "terminalPolicy": {
            "authorityInvalidated": true,
            "recoveryState": "fresh_review_required",
            "partialChangePresentation": "indeterminate",
            "terminalResolution": "runtime_lost",
        "availableControls": ["fresh_workflow"],
        },
    })
}

#[tauri::command]
pub fn get_real_execution_events(
    execution_handle: String,
    after_sequence: u64,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    get_real_execution_events_inner_with_runtime(
        &execution_handle,
        after_sequence,
        &state.executions,
        &state.sidecar,
    )
}

/// Poll one real execution's events, using terminal state already retained by
/// the product monitor as authoritative fallback. If the runtime remains
/// available, unread events are still projected before that terminal state is
/// applied to the batch.
fn get_real_execution_events_inner_with_runtime<R>(
    execution_handle: &str,
    after_sequence: u64,
    executions: &Mutex<ExecutionHandleStore>,
    runtime: &R,
) -> Result<Value, String>
where
    R: RuntimeRequester,
{
    let retained_before_request = retained_real_event_batch(executions, execution_handle)?;
    let mapping = match executions
        .lock()
        .map_err(|_| real_execution_state_error())
        .and_then(|executions| {
            executions.mapping(
                ExecutionKind::Real,
                execution_handle,
                REAL_EXECUTION_UNAVAILABLE,
            )
        }) {
        Ok(mapping) => mapping,
        Err(_) if retained_before_request.is_some() => {
            return Ok(retained_before_request.expect("retained state was checked above"));
        }
        Err(error) => return Err(error),
    };
    let response = runtime_request(
        runtime,
        "getExecutionEvents",
        json!({
            "executionId": mapping.sidecar_id,
            "afterSequence": after_sequence,
        }),
    );
    let retained_after_request = match retained_real_event_batch(executions, execution_handle) {
        Ok(Some(batch)) => Some(batch),
        Ok(None) => retained_before_request,
        Err(_) if retained_before_request.is_some() => retained_before_request,
        Err(error) => return Err(error),
    };
    if let Some(retained_batch) = retained_after_request {
        return match response {
            Ok(response) => Ok(retained_terminal_event_batch_with_runtime_events(
                &mapping,
                &response,
                &retained_batch,
            )),
            Err(_) => Ok(retained_batch),
        };
    }
    match response {
        Ok(response) => Ok(project_real_event_batch(&mapping, &response)),
        Err(error) if execution_session_loss(&error).is_some() => Err(safe_error(
            "execution_unavailable",
            REAL_EXECUTION_UNAVAILABLE,
        )),
        Err(_) => Err(safe_error(
            "execution_status_failed",
            "Incremental real-device progress could not be refreshed.",
        )),
    }
}

fn retained_real_event_batch(
    executions: &Mutex<ExecutionHandleStore>,
    execution_handle: &str,
) -> Result<Option<Value>, String> {
    let executions = executions
        .lock()
        .map_err(|_| real_execution_state_error())?;
    if executions.is_lost(execution_handle) {
        let response = json!({
            "events": [],
            "latestSequence": 0,
            "terminal": true,
        });
        let batch = executions
            .lost_mapping(execution_handle)
            .map(|mapping| project_real_event_batch(&mapping, &response))
            .unwrap_or_else(|| {
                json!({
                    "executionHandle": execution_handle,
                    "events": [],
                    "latestSequence": 0,
                    "terminal": true,
                })
            });
        return Ok(Some(batch));
    }
    if !executions.terminal_retained(ExecutionKind::Real, execution_handle) {
        return Ok(None);
    }
    let mapping = executions.mapping(
        ExecutionKind::Real,
        execution_handle,
        REAL_EXECUTION_UNAVAILABLE,
    )?;
    let stored = executions.terminal_report(execution_handle)?;
    let response = json!({
        "events": [],
        "latestSequence": stored.report.get("latestSequence").and_then(Value::as_u64).unwrap_or(0),
        "terminal": true,
    });
    Ok(Some(project_real_event_batch(&mapping, &response)))
}

fn retained_terminal_event_batch_with_runtime_events(
    mapping: &ExecutionMapping,
    response: &Value,
    retained_batch: &Value,
) -> Value {
    let mut batch = project_real_event_batch(mapping, response);
    batch["terminal"] = Value::Bool(true);
    let latest_sequence = batch["latestSequence"].as_u64().unwrap_or_default().max(
        retained_batch["latestSequence"]
            .as_u64()
            .unwrap_or_default(),
    );
    batch["latestSequence"] = json!(latest_sequence);
    batch
}

#[tauri::command]
pub fn cancel_real_execution(
    execution_handle: String,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    let mapping = state
        .executions
        .lock()
        .map_err(|_| real_execution_state_error())?
        .mapping(
            ExecutionKind::Real,
            &execution_handle,
            REAL_EXECUTION_UNAVAILABLE,
        )?;
    let response = match runtime_request(
        &state.sidecar,
        "cancelExecution",
        json!({ "executionId": mapping.sidecar_id }),
    ) {
        Ok(response) => response,
        Err(error) if execution_session_loss(&error).is_some() => {
            recover_from_real_execution_loss(&state, &execution_handle, &error)?;
            return Err(safe_error(
                "execution_unavailable",
                REAL_EXECUTION_UNAVAILABLE,
            ));
        }
        Err(_) => {
            return Err(safe_error(
                "execution_cancel_failed",
                "Cancellation could not be requested. The current operation may still be running.",
            ));
        }
    };
    Ok(json!({
        "executionHandle": execution_handle,
        "accepted": response.get("accepted").and_then(Value::as_bool).unwrap_or(false),
        "status": response.get("status").and_then(Value::as_str).unwrap_or("running"),
    }))
}

/// Consume one opaque launch action before revalidating any external state.
/// A retryable failure retains a replacement before the command returns; the
/// consumed handle itself is never restored or reusable.
#[tauri::command]
pub fn launch_configured_app(
    launch_action_handle: String,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    if !cfg!(feature = "real-execution") {
        return Err(launch_unavailable());
    }
    let app_state = state.inner();
    run_launch_action_attempt(app_state, &launch_action_handle, |action| {
        launch_configured_app_after_consumption(app_state, action)
    })
}

/// Keep launch-action consumption one-shot while ensuring every retryable
/// failure retains one fresh action before the command returns.
fn run_launch_action_attempt<T>(
    state: &AppState,
    launch_action_handle: &str,
    operation: impl FnOnce(&LaunchActionRecord) -> Result<T, String>,
) -> Result<T, String> {
    let mut attempt = LaunchActionAttemptGuard::consume(state, launch_action_handle)?;
    match operation(attempt.action()) {
        Ok(value) => {
            attempt.finish_success();
            Ok(value)
        }
        Err(error) => {
            let retry_available = attempt.finish_failure();
            if execution_session_loss(&error) == Some(ExecutionSessionLoss::RuntimeSessionLost)
                || retry_available
            {
                Err(error)
            } else {
                Err(launch_unavailable())
            }
        }
    }
}

/// Owns a consumed launch action until the command either records success or
/// restores one fresh action after failure. Dropping during unwinding also
/// clears the in-flight state and attempts the same bounded reissue.
struct LaunchActionAttemptGuard<'a> {
    state: &'a AppState,
    action: LaunchActionRecord,
    armed: bool,
}

impl<'a> LaunchActionAttemptGuard<'a> {
    fn consume(state: &'a AppState, action_handle: &str) -> Result<Self, String> {
        let action =
            recover_poisoned_lock(&state.executions).consume_launch_action(action_handle)?;
        Ok(Self {
            state,
            action,
            armed: true,
        })
    }

    fn action(&self) -> &LaunchActionRecord {
        &self.action
    }

    fn finish_success(&mut self) {
        recover_poisoned_lock(&self.state.executions)
            .mark_launch_succeeded(&self.action.mapping.public_handle);
        self.armed = false;
    }

    fn finish_failure(&mut self) -> bool {
        if !self.armed {
            return false;
        }
        let replacement =
            recover_poisoned_lock(&self.state.executions).complete_failed_launch(&self.action);
        self.armed = false;
        replacement.is_some()
    }
}

impl Drop for LaunchActionAttemptGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ =
                recover_poisoned_lock(&self.state.executions).complete_failed_launch(&self.action);
            self.armed = false;
        }
    }
}

fn launch_configured_app_after_consumption(
    state: &AppState,
    action: &LaunchActionRecord,
) -> Result<Value, String> {
    launch_configured_app_after_consumption_with_runtime(state, action, &state.sidecar)
}

/// Classify one raw runtime failure from the configured-app launch path and run
/// the shared ordered runtime-loss recovery before the launch surface replaces
/// the failure with a launch-local error.
///
/// A proven `RuntimeSessionLost` already cleared the process-wide execution,
/// review, device, and root authority, so the frontend must receive the same
/// sanitized runtime-loss classification its centralized recovery handles.
/// `UnknownExecution` and ordinary failures from an otherwise-live runtime keep
/// the caller's bounded launch-local classification. Returns `None` when the
/// caller must keep that local error.
fn recover_launch_runtime_failure(
    state: &AppState,
    public_handle: &str,
    error: &str,
) -> Result<Option<String>, String> {
    let process_loss =
        execution_session_loss(error) == Some(ExecutionSessionLoss::RuntimeSessionLost);
    recover_from_real_execution_loss(state, public_handle, error)?;
    Ok(process_loss.then(runtime_session_lost_error))
}

/// Resolve the trusted Platform-Tools runtime a configured-app launch must use
/// from the installation identity the reviewed plan retained. A replaced or
/// removed installation is refused before any runtime request.
fn resolve_launch_platform_tools(
    state: &AppState,
    review: &ReviewedPlanSnapshot,
) -> Result<crate::commands::AdbRuntimeSnapshot, String> {
    let expected_adb = review
        .platform_tools_identity
        .as_ref()
        .ok_or_else(platform_tools_unavailable)?;
    crate::commands::revalidated_adb_runtime_snapshot(state, expected_adb).map_err(|error| {
        match error {
            AdbRevalidationError::Unavailable => platform_tools_unavailable(),
            AdbRevalidationError::Changed => launch_stale_target(),
        }
    })
}

/// Consume one already-validated launch action against one runtime requester.
///
/// The requester parameter lets tests drive every runtime request of the launch
/// path with scripted responses. Production always passes the process sidecar.
fn launch_configured_app_after_consumption_with_runtime<R: RuntimeRequester>(
    state: &AppState,
    action: &LaunchActionRecord,
    runtime: &R,
) -> Result<Value, String> {
    launch_configured_app_after_consumption_with_platform_tools(
        state,
        action,
        runtime,
        resolve_launch_platform_tools,
    )
}

/// Consume one already-validated launch action after re-reading and validating
/// the reviewed plan.
///
/// The platform-tools resolver is injectable so tests can drive every runtime
/// request with scripted responses without a physically signed Platform-Tools
/// installation. Production always revalidates the reviewed installation
/// identity through the live manager.
fn launch_configured_app_after_consumption_with_platform_tools<R, F>(
    state: &AppState,
    action: &LaunchActionRecord,
    runtime: &R,
    resolve_platform_tools: F,
) -> Result<Value, String>
where
    R: RuntimeRequester,
    F: FnOnce(
        &AppState,
        &ReviewedPlanSnapshot,
    ) -> Result<crate::commands::AdbRuntimeSnapshot, String>,
{
    let mapping = &action.mapping;

    let review = state
        .handles
        .lock()
        .map_err(|_| session_error())?
        .review(&mapping.review_handle)
        .map_err(|_| launch_stale_target())?
        .clone();
    let platform_tools = resolve_platform_tools(state, &review)?;

    let _devices =
        match list_and_reconcile_preflight_inventory(state, runtime, &platform_tools, None) {
            Ok(devices) => devices,
            Err(PreflightInventoryFailure::ProductUnavailable) => {
                return Err(device_disconnected());
            }
            Err(PreflightInventoryFailure::Runtime(error)) => {
                if let Some(lost) =
                    recover_launch_runtime_failure(state, &mapping.public_handle, &error)?
                {
                    return Err(lost);
                }
                return Err(device_disconnected());
            }
        };
    let (serial, refreshed_review) = {
        let mut handles = state.handles.lock().map_err(|_| session_error())?;
        let refreshed = handles
            .review(&mapping.review_handle)
            .map_err(|_| launch_stale_target())?
            .clone();
        let device = handles
            .device(&refreshed.device_handle)
            .map_err(|_| device_disconnected())?;
        if device.state != "available" {
            return Err(device_disconnected());
        }
        (device.serial.clone(), refreshed)
    };
    let facts = match runtime_request(
        runtime,
        "probeDevice",
        json!({ "adbPath": platform_tools.adb_path, "serial": &serial }),
    ) {
        Ok(facts) => facts,
        Err(error) => {
            if let Some(lost) =
                recover_launch_runtime_failure(state, &mapping.public_handle, &error)?
            {
                return Err(lost);
            }
            return Err(device_disconnected());
        }
    };
    validate_target(&refreshed_review.target, &serial, &facts)
        .map_err(|_| launch_stale_target())?;
    validate_plan_digest(&refreshed_review).map_err(|_| launch_stale_target())?;

    revalidate_profile_for_start(state, runtime, &refreshed_review, &facts)?;
    let report_response = match runtime_request(
        runtime,
        "getExecution",
        json!({ "executionId": mapping.sidecar_id }),
    ) {
        Ok(response) => response,
        Err(error) => {
            if let Some(lost) =
                recover_launch_runtime_failure(state, &mapping.public_handle, &error)?
            {
                return Err(lost);
            }
            return Err(launch_unavailable());
        }
    };
    let report = report_response
        .get("execution")
        .ok_or_else(launch_unavailable)?;
    eligible_launch_label(mapping, report).ok_or_else(launch_unavailable)?;

    let transition = crate::commands::qualification_transition_lock(state);
    let handle = refreshed_review.response["profileSelectionHandle"]
        .as_str()
        .ok_or_else(launch_stale_target)?;
    crate::commands::require_profile_selection(
        state,
        &refreshed_review.device_handle,
        Some(handle),
        None,
    )?;
    let launch_response = runtime_request(
        runtime,
        "launchExecutionApp",
        json!({ "executionId": mapping.sidecar_id }),
    );
    transition.release_and_retry_best_effort();
    match launch_response {
        Ok(_) => {}
        Err(error) => {
            if let Some(lost) =
                recover_launch_runtime_failure(state, &mapping.public_handle, &error)?
            {
                return Err(lost);
            }
            return Err(safe_error(
            "launch_failed",
            "The configured app could not be launched. Refresh the completed execution to create a new launch action.",
            ));
        }
    }
    Ok(json!({
        "launched": true,
        "message": "The configured app was launched.",
    }))
}

/// Serialize the exact sanitized report retained for one terminal production
/// execution. Normal export and qualification capture call this helper so the
/// report projection, redaction, and byte formatting remain one authority.
pub(crate) fn production_execution_report_bytes(
    store: &ExecutionHandleStore,
    execution_handle: &str,
) -> Result<Vec<u8>, String> {
    let mapping = store.mapping_any(execution_handle)?;
    let stored = store.terminal_report(execution_handle)?;
    production_execution_report_bytes_for_with_qualification(
        &mapping,
        &stored.report,
        stored.runtime,
        stored.qualification,
    )
    .map(|report| report.bytes)
}

struct SerializedExecutionReport {
    bytes: Vec<u8>,
    qualification_claim_invalidated: bool,
}

fn production_execution_report_bytes_for_with_qualification(
    mapping: &ExecutionMapping,
    report: &Value,
    runtime: Value,
    qualification: Option<Value>,
) -> Result<SerializedExecutionReport, String> {
    if !is_terminal_status(report.get("status").and_then(Value::as_str)) {
        return Err(safe_error(
            "report_not_terminal",
            "Wait for execution to finish before exporting its report.",
        ));
    }
    let mut public = match mapping.kind {
        ExecutionKind::Simulated => project_snapshot(mapping, report),
        ExecutionKind::Real => project_real_snapshot(mapping, report),
    };
    strip_ui_only_configuration_backup_fields(&mut public);
    let (document, qualification_claim_invalidated) = execution_report_document_with_qualification(
        mapping,
        report,
        &public,
        runtime,
        qualification,
    )?;
    let mut serialized = serde_json::to_string_pretty(&document).map_err(|_| {
        safe_error(
            "report_serialization_failed",
            "The sanitized execution report could not be serialized.",
        )
    })?;
    serialized.push('\n');
    Ok(SerializedExecutionReport {
        bytes: serialized.into_bytes(),
        qualification_claim_invalidated,
    })
}

/// Keeps native backup controls out of the stable execution-report schema.
fn strip_ui_only_configuration_backup_fields(public: &mut Value) {
    let Some(recipes) = public.get_mut("recipes").and_then(Value::as_array_mut) else {
        return;
    };
    for recipe in recipes {
        let Some(steps) = recipe.get_mut("steps").and_then(Value::as_array_mut) else {
            continue;
        };
        for step in steps {
            if let Some(step) = step.as_object_mut() {
                step.remove("configurationBackupOperationId");
                step.remove("configurationBackupFailureOperationId");
            }
        }
    }
}

#[tauri::command]
pub async fn export_execution_report(
    app: AppHandle,
    execution_handle: String,
) -> Result<Value, String> {
    let state = app.state::<AppState>();
    let serialized = {
        let executions = state
            .executions
            .lock()
            .map_err(|_| real_execution_state_error())?;
        production_execution_report_bytes(&executions, &execution_handle)?
    };

    let _dialog_activity = app
        .state::<AppState>()
        .update_activity
        .reserve_native_dialog()?;
    let picker = app
        .dialog()
        .file()
        .set_file_name("emuchef-execution-report.json")
        .add_filter("EmuChef execution report", &["json"]);
    let (sender, mut receiver) = tauri::async_runtime::channel(1);
    picker.save_file(move |selection| {
        let _ = sender.try_send(selection);
    });
    let selected: Option<FilePath> = receiver.recv().await.ok_or_else(|| {
        safe_error(
            "report_picker_failed",
            "The report save dialog could not be opened.",
        )
    })?;
    let Some(selected) = selected else {
        return Ok(json!({ "outcome": "cancelled" }));
    };
    let path = selected.into_path().map_err(|_| {
        safe_error(
            "report_destination_unavailable",
            "The selected report destination is unavailable.",
        )
    })?;
    tauri::async_runtime::spawn_blocking(move || fs::write(path, serialized))
        .await
        .map_err(|_| {
            safe_error(
                "report_write_failed",
                "The execution report could not be written.",
            )
        })?
        .map_err(|_| {
            safe_error(
                "report_write_failed",
                "The execution report could not be written.",
            )
        })?;
    Ok(json!({ "outcome": "saved" }))
}

fn execution_report_document(
    mapping: &ExecutionMapping,
    report: &Value,
    public: &Value,
    runtime: Value,
) -> Value {
    execution_report_document_with_qualification(mapping, report, public, runtime, None)
        .map(|(document, _)| document)
        .expect("ordinary report projection should be serializable")
}

fn execution_report_document_with_qualification(
    mapping: &ExecutionMapping,
    report: &Value,
    public: &Value,
    runtime: Value,
    qualification: Option<Value>,
) -> Result<(Value, bool), String> {
    let mut document = json!({
        "schema": "emuchef.execution-report",
        "schemaVersion": 2,
        "app": {
            "name": "EmuChef",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "runtime": runtime,
        "catalog": execution_report_catalog_identity(&mapping.review.catalog_identity),
        "plan": {
            "planId": mapping
                .review
                .response
                .pointer("/plan/id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty()),
            "planDigest": mapping.review.plan_digest,
        },
        "execution": {
            "simulated": public.get("simulated"),
            "verificationScope": public.get("verificationScope"),
            "status": public.get("status"),
            "startedAt": public.get("startedAt"),
            "finishedAt": public.get("finishedAt"),
            "completion": public.get("completion"),
            "recipes": public.get("recipes"),
            "warnings": public.get("warnings"),
            "errors": public.get("errors"),
            "target": public.get("target"),
            "resolvedReleases": project_resolved_releases(report.get("resolvedReleases")),
        },
    });
    let mut qualification_claim_invalidated = false;
    if let Some(qualification) = qualification {
        if attach_restricted_report_identifiers(
            mapping,
            report,
            &mut document["execution"]["recipes"],
        )
        .is_ok()
        {
            document["qualification"] = qualification;
        } else {
            // A failed identity join invalidates only the qualification claim.
            // The sanitized execution remains useful as an ordinary audit
            // report and must not hold product terminal retention open.
            qualification_claim_invalidated = true;
        }
    }
    let exact_serial = mapping
        .review
        .target
        .get("serial")
        .and_then(Value::as_str)
        .unwrap_or_default();
    sanitize_real_projection(&mut document, exact_serial);
    Ok((document, qualification_claim_invalidated))
}

/// Add report-specific cache metadata without changing the catalog DTO used by
/// product and UI projections.
fn execution_report_catalog_identity(identity: &Value) -> Value {
    let Value::Object(identity) = identity else {
        return identity.clone();
    };
    let mut report_identity = identity.clone();
    report_identity
        .entry("cacheKey".to_string())
        .or_insert(Value::Null);
    Value::Object(report_identity)
}

/// Add report-only IDs only after joining projected results back to the exact
/// reviewed plan and Rust execution results. The live UI DTO remains ID-free.
fn attach_restricted_report_identifiers(
    mapping: &ExecutionMapping,
    report: &Value,
    projected_recipes: &mut Value,
) -> Result<(), String> {
    let plan = mapping
        .review
        .response
        .pointer("/plan")
        .ok_or_else(report_serialization_error)?;
    let planned_recipes = plan
        .get("recipes")
        .and_then(Value::as_array)
        .ok_or_else(report_serialization_error)?;
    let planned_steps = plan
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(report_serialization_error)?;
    let report_recipes = report
        .get("recipes")
        .and_then(Value::as_array)
        .ok_or_else(report_serialization_error)?;
    let mut identified_recipes = projected_recipes.clone();
    let identified_recipes_array = identified_recipes
        .as_array_mut()
        .ok_or_else(report_serialization_error)?;
    if identified_recipes_array.len() != planned_recipes.len() {
        return Err(report_serialization_error());
    }

    for (planned_recipe, projected_recipe) in planned_recipes
        .iter()
        .zip(identified_recipes_array.iter_mut())
    {
        let recipe_id = planned_recipe
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(report_serialization_error)?;
        let matching_recipes = report_recipes
            .iter()
            .filter(|candidate| {
                candidate.get("recipeId").and_then(Value::as_str) == Some(recipe_id)
            })
            .collect::<Vec<_>>();
        let [report_recipe] = matching_recipes.as_slice() else {
            return Err(report_serialization_error());
        };
        projected_recipe["recipeId"] = Value::String(recipe_id.to_string());

        let result_steps = report_recipe
            .get("steps")
            .and_then(Value::as_array)
            .ok_or_else(report_serialization_error)?;
        let projected_steps = projected_recipe
            .get_mut("steps")
            .and_then(Value::as_array_mut)
            .ok_or_else(report_serialization_error)?;
        if projected_steps.len() != result_steps.len() {
            return Err(report_serialization_error());
        }
        for (result_step, projected_step) in result_steps.iter().zip(projected_steps.iter_mut()) {
            let step_id = result_step
                .get("stepId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(report_serialization_error)?;
            let belongs_to_recipe =
                result_step.get("recipeId").and_then(Value::as_str) == Some(recipe_id);
            let is_reviewed_step = planned_steps.iter().any(|step| {
                step.get("id").and_then(Value::as_str) == Some(step_id)
                    && step.get("recipe_ref").and_then(Value::as_str) == Some(recipe_id)
            });
            if !belongs_to_recipe || !is_reviewed_step {
                return Err(report_serialization_error());
            }
            projected_step["recipeId"] = Value::String(recipe_id.to_string());
            projected_step["stepId"] = Value::String(step_id.to_string());
        }
    }
    *projected_recipes = identified_recipes;
    Ok(())
}

fn report_serialization_error() -> String {
    safe_error(
        "report_serialization_failed",
        "The sanitized execution report could not be serialized.",
    )
}

fn launch_unavailable() -> String {
    safe_error(
        "launch_unavailable",
        "This launch action is unavailable. Refresh the completed execution before trying again.",
    )
}

fn launch_stale_target() -> String {
    safe_error(
        "launch_stale_target",
        "The reviewed device or configuration changed. Generate and review a fresh plan.",
    )
}

fn platform_tools_unavailable() -> String {
    safe_error(
        "platform_tools_unavailable",
        "The reviewed Platform-Tools installation is unavailable. Repair it before trying again.",
    )
}

fn recover_from_real_execution_loss(
    state: &AppState,
    public_handle: &str,
    error: &str,
) -> Result<(), String> {
    let Some(loss) = execution_session_loss(error) else {
        return Ok(());
    };
    let mut executions = recover_poisoned_lock(&state.executions);
    let transition = crate::commands::qualification_transition_lock(state);
    let mapping = executions
        .mapping(
            ExecutionKind::Real,
            public_handle,
            REAL_EXECUTION_UNAVAILABLE,
        )
        .ok();
    let retained_mapping = mapping.clone();
    match loss {
        ExecutionSessionLoss::RuntimeSessionLost => {
            let process_cleanup_confirmed = state.sidecar.runtime_process_cleanup_confirmed();
            if !runtime_loss_allows_execution_reset(process_cleanup_confirmed, &executions) {
                if !process_cleanup_confirmed {
                    drop(executions);
                    transition.release_and_retry_best_effort();
                    return Err(runtime_session_lost_error());
                }
                // Keep the execution mapping, lease, and unresolved-start
                // fence that prevent later writes. Other native observations
                // belong to the lost runtime and must be invalidated now.
                invalidate_lost_runtime_authority_in_transition(state);
                drop(executions);
                crate::qualification_session::observe_in_transition(
                    state,
                    crate::qualification_session::QualificationLifecycleObservation::RealExecutionLost {
                        execution_handle: public_handle.to_string(),
                    },
                );
                transition.release_and_retry_best_effort();
                return Err(runtime_session_lost_error());
            }
            executions.reset();
            recover_poisoned_lock(&state.handles)
                .invalidate_runtime_authority_preserving_identities();
            recover_poisoned_lock(&state.root_qualification).invalidate();
        }
        ExecutionSessionLoss::UnknownExecution => {
            if let Some(lease) = executions.setup_location_lease() {
                // An unknown execution mapping does not prove its destination
                // worker has stopped. Revoke its lease before discarding it.
                revoke_setup_location_lease(state, &lease)?;
            }
            let removed = executions.forget_mapping(ExecutionKind::Real, public_handle);
            if let Some(mapping) = removed {
                recover_poisoned_lock(&state.handles)
                    .invalidate_review(&mapping.review_handle, "review_stale");
            }
        }
    }
    executions.mark_lost(public_handle, retained_mapping);
    drop(executions);
    // The product no longer holds any authority for this execution, so an
    // active attempt fails closed instead of waiting for evidence that can
    // never arrive.
    crate::qualification_session::observe_in_transition(
        state,
        crate::qualification_session::QualificationLifecycleObservation::RealExecutionLost {
            execution_handle: public_handle.to_string(),
        },
    );
    transition.release_and_retry_best_effort();
    Ok(())
}

/// Discard native authority after runtime cleanup is confirmed. Acquire the
/// execution store before the transition gate, then publish the qualification
/// consequence before release.
pub(crate) fn invalidate_lost_runtime_authority(state: &AppState) -> Result<(), String> {
    let executions = recover_poisoned_lock(&state.executions);
    invalidate_lost_runtime_authority_with_execution_guard(state, executions, || {})
}

/// Revoke one Tauri-issued Setup Location lease through the existing sidecar
/// request stream. Any unavailable or malformed acknowledgement terminates
/// the runtime so a worker cannot continue without confirmed revocation.
pub(crate) fn revoke_setup_location_lease(
    state: &AppState,
    lease: &SetupLocationExecutionLease,
) -> Result<(), String> {
    let payload = serde_json::to_value(lease).map_err(|_| runtime_session_lost_error())?;
    match state.sidecar.request("revokeSetupLocationLease", payload) {
        Ok(result) if result.get("revoked").and_then(Value::as_bool) == Some(true) => Ok(()),
        _ => {
            state.sidecar.invalidate_runtime_session();
            Err(runtime_session_lost_error())
        }
    }
}

fn retire_setup_location_lease_attempt_with_runtime(
    runtime: &impl RuntimeRequester,
    lease: &SetupLocationExecutionLease,
) -> Result<(), String> {
    let payload = serde_json::to_value(lease).map_err(|_| runtime_session_lost_error())?;
    match runtime_request(runtime, "retireSetupLocationLeaseAttempt", payload) {
        Ok(result) if result.get("retired").and_then(Value::as_bool) == Some(true) => Ok(()),
        _ => Err(runtime_session_lost_error()),
    }
}

fn retire_setup_location_lease_attempt(
    state: &AppState,
    lease: &SetupLocationExecutionLease,
) -> Result<(), String> {
    match retire_setup_location_lease_attempt_with_runtime(&state.sidecar, lease) {
        Ok(()) => Ok(()),
        Err(error) => {
            state.sidecar.invalidate_runtime_session();
            Err(error)
        }
    }
}

fn invalidate_lost_runtime_authority_with_execution_guard(
    state: &AppState,
    mut executions: std::sync::MutexGuard<'_, ExecutionHandleStore>,
    after_store_reset: impl FnOnce(),
) -> Result<(), String> {
    // A stopped sidecar does not prove that every destination child has
    // stopped. Keep native session and execution authority while a T05 lease
    // remains unrevoked.
    let transition = crate::commands::qualification_transition_lock(state);
    let process_cleanup_confirmed = state.sidecar.runtime_process_cleanup_confirmed();
    if !runtime_loss_allows_execution_reset(process_cleanup_confirmed, &executions) {
        if !process_cleanup_confirmed {
            drop(executions);
            transition.release_and_retry_best_effort();
            return Err(runtime_session_lost_error());
        }
        invalidate_lost_runtime_authority_in_transition(state);
        drop(executions);
        transition.release_and_retry_best_effort();
        return Err(runtime_session_lost_error());
    }
    executions.reset();
    after_store_reset();
    invalidate_lost_runtime_authority_in_transition(state);
    drop(executions);
    transition.release_and_retry_best_effort();
    Ok(())
}

/// Discard authority from a lost runtime after cleanup is confirmed while the
/// caller owns the execution store. The store reset, native authority change,
/// and qualification loss observation commit inside one transition.
fn invalidate_lost_runtime_authority_with_store(
    state: &AppState,
    executions: &mut ExecutionHandleStore,
) {
    let transition = crate::commands::qualification_transition_lock(state);
    let process_cleanup_confirmed = state.sidecar.runtime_process_cleanup_confirmed();
    if !runtime_loss_allows_execution_reset(process_cleanup_confirmed, executions) {
        if !process_cleanup_confirmed {
            transition.release_and_retry_best_effort();
            return;
        }
        invalidate_lost_runtime_authority_in_transition(state);
        transition.release_and_retry_best_effort();
        return;
    }
    executions.reset();
    invalidate_lost_runtime_authority_in_transition(state);
    transition.release_and_retry_best_effort();
}

fn runtime_loss_allows_execution_reset(
    process_cleanup_confirmed: bool,
    executions: &ExecutionHandleStore,
) -> bool {
    process_cleanup_confirmed
        && executions.setup_location_lease().is_none()
        && !executions.real_in_flight()
}

/// Native authority that cannot survive a lost runtime session. The caller owns
/// the transition gate and has already reset the execution store.
fn invalidate_lost_runtime_authority_in_transition(state: &AppState) {
    recover_poisoned_lock(&state.handles).invalidate_runtime_authority_preserving_identities();
    recover_poisoned_lock(&state.root_qualification).invalidate();
    crate::qualification_session::observe_product_runtime_session_lost_in_transition(state);
}

/// Discard all native authority derived from a sidecar process generation that
/// can no longer answer requests. Portable user intent is owned elsewhere and
/// remains intact; executions, launch actions, reviews, device facts, and root
/// qualification evidence cannot survive the lost in-memory runtime session.
fn recover_poisoned_lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            let guard = poisoned.into_inner();
            mutex.clear_poison();
            guard
        }
    }
}

/// Sanitized failure for any request that cannot complete because the shared
/// runtime session that owned native authority is gone.
pub(crate) fn runtime_session_lost_error() -> String {
    safe_error(
        "runtime_session_lost",
        "The execution runtime session is no longer available.",
    )
}

/// Whether one raw runtime response proves the shared runtime session is gone.
/// Request seams classify the raw error before sanitizing it so a lost session
/// clears every authority derived from that process generation instead of
/// being reported as an ordinary request failure.
pub(crate) fn runtime_session_lost(state: &AppState, error: &str) -> bool {
    execution_session_loss(error) == Some(ExecutionSessionLoss::RuntimeSessionLost)
        || state.sidecar.runtime_session_was_lost()
}

fn unknown_execution_error() -> String {
    safe_error(
        "unknown_execution",
        "The execution runtime no longer retains this execution.",
    )
}

trait InputReadability {
    fn file_readable(&self, path: &Path) -> bool;
    fn directory_readable(&self, path: &Path) -> bool;
}

struct SystemInputReadability;

impl InputReadability for SystemInputReadability {
    fn file_readable(&self, path: &Path) -> bool {
        fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) && File::open(path).is_ok()
    }

    fn directory_readable(&self, path: &Path) -> bool {
        if !fs::metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
            return false;
        }
        fs::read_dir(path)
            .and_then(|mut entries| entries.next().transpose().map(|_| ()))
            .is_ok()
    }
}

fn validate_retained_byo_inputs(
    review: &ReviewedPlanSnapshot,
    readability: &impl InputReadability,
) -> Result<(), String> {
    for input in review
        .response
        .get("resolvedInputs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if !matches!(
            input.get("source").and_then(Value::as_str),
            Some("explicit" | "user_configuration")
        ) {
            continue;
        }
        let Some(kind @ ("file" | "directory")) = input.get("type").and_then(Value::as_str) else {
            continue;
        };
        let Some(value) = input.get("value").filter(|value| !value.is_null()) else {
            continue;
        };
        let paths = if let Some(path) = value.as_str() {
            vec![path]
        } else if let Some(values) = value.as_array() {
            if values.iter().any(|value| !value.is_string()) {
                return Err(artifact_not_ready());
            }
            values
                .iter()
                .map(|value| value.as_str().expect("array values were checked above"))
                .collect::<Vec<_>>()
        } else {
            return Err(artifact_not_ready());
        };
        if paths.is_empty()
            || paths.iter().any(|path| {
                let path = Path::new(path);
                if kind == "file" {
                    !readability.file_readable(path)
                } else {
                    !readability.directory_readable(path)
                }
            })
        {
            return Err(artifact_not_ready());
        }
    }
    Ok(())
}

fn real_start_error(error: &str) -> String {
    let parsed = serde_json::from_str::<Value>(error).ok();
    let code = parsed
        .as_ref()
        .and_then(|value| value.get("code"))
        .and_then(Value::as_str);
    let detail_code = parsed
        .as_ref()
        .and_then(|value| value.pointer("/details/code"))
        .and_then(Value::as_str);
    match (code, detail_code) {
        (Some("execution_start_failed"), Some("artifact_not_ready")) => artifact_not_ready(),
        (Some("execution_in_progress"), _) => safe_error(
            "execution_in_progress",
            "Another execution is already starting or active.",
        ),
        (Some("plan_digest_mismatch" | "target_device_mismatch"), _) => {
            stale_review("The reviewed plan or target changed before execution.")
        }
        _ => real_start_failed(),
    }
}

fn device_disconnected() -> String {
    safe_error(
        "device_disconnected",
        "The reviewed device is not connected and available. Reconnect it and generate a new review.",
    )
}

fn artifact_not_ready() -> String {
    safe_error(
        "artifact_not_ready",
        "Required execution inputs or artifacts are not ready. Generate a fresh review after correcting them.",
    )
}

fn real_start_failed() -> String {
    safe_error(
        "real_execution_start_failed",
        "The real-device execution could not be started. Reopen confirmation before trying again.",
    )
}

fn real_execution_state_error() -> String {
    safe_error(
        "execution_state_unavailable",
        "Real-device execution state is unavailable.",
    )
}

/// Rejects retained plans whose backend-authored review cannot faithfully
/// describe every action. The UI cannot override this trusted decision.
fn validate_review_executable(
    review: &ReviewedPlanSnapshot,
    expected_mode: &str,
) -> Result<(), String> {
    let has_retroarch_config_write = review
        .response
        .pointer("/plan/steps")
        .and_then(Value::as_array)
        .is_some_and(|steps| {
            steps.iter().any(|step| {
                step.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id.ends_with("/seed_retroarch_cfg"))
            })
        });
    if has_retroarch_config_write
        && review.response.get("executionMode").and_then(Value::as_str) != Some(expected_mode)
    {
        return Err(safe_error(
            "review_execution_mode_mismatch",
            "The configuration review was prepared for a different execution mode. Generate a fresh review.",
        ));
    }
    if review.response.pointer("/review/canExecute") == Some(&Value::Bool(true)) {
        return Ok(());
    }
    Err(safe_error(
        "review_not_executable",
        "This plan cannot be executed safely. Generate a new review after updating EmuChef or the setup catalog.",
    ))
}

fn validate_target(target: &Value, serial: &str, facts: &Value) -> Result<(), String> {
    let reviewed_serial = target
        .get("serial")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if reviewed_serial.trim() != serial.trim() {
        return Err(stale_review("The target device changed after review."));
    }
    for (reviewed_field, actual_field) in [("manufacturer", "manufacturer"), ("model", "model")] {
        if let Some(expected) = target.get(reviewed_field).and_then(Value::as_str) {
            let actual = facts.get(actual_field).and_then(Value::as_str);
            if actual
                .is_none_or(|value| normalize_target_text(expected) != normalize_target_text(value))
            {
                return Err(stale_review(
                    "The target device facts changed after review.",
                ));
            }
        }
    }
    if let Some(expected) = target.get("androidApiLevel").and_then(Value::as_i64) {
        if facts.get("android_api_level").and_then(Value::as_i64) != Some(expected) {
            return Err(stale_review(
                "The target Android API level changed after review.",
            ));
        }
    }
    Ok(())
}

fn normalize_target_text(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn validate_plan_digest(review: &ReviewedPlanSnapshot) -> Result<(), String> {
    let plan = review
        .response
        .get("plan")
        .ok_or_else(|| stale_review("The retained reviewed plan is no longer available."))?;
    let actual = canonical_json_digest(plan)
        .map_err(|_| stale_review("The retained reviewed plan could not be verified."))?;
    if actual != review.plan_digest.to_lowercase() {
        return Err(stale_review("The reviewed plan changed after review."));
    }
    Ok(())
}

fn review_requires_root(review: &ReviewedPlanSnapshot) -> bool {
    review
        .response
        .get("plan")
        .is_some_and(root_requirements::reviewed_plan_requires_root_json)
}

fn validate_final_qualification(
    review: &ReviewedPlanSnapshot,
    current: &CurrentQualification,
    root_granted: bool,
) -> Result<(), String> {
    match current.snapshot.state {
        DeviceQualificationState::Supported => {}
        DeviceQualificationState::Unsupported => {
            return Err(safe_error(
                "device_qualification_unsupported",
                "The current device does not meet the supported qualification requirements.",
            ));
        }
        _ => {
            return Err(safe_error(
                "device_qualification_incomplete",
                "The current device could not be fully qualified for real execution.",
            ));
        }
    }
    let current_context = current.context.as_ref().ok_or_else(|| {
        safe_error(
            "device_qualification_incomplete",
            "The current device qualification context is incomplete.",
        )
    })?;
    if review.qualification_context.as_ref() != Some(current_context) {
        return Err(stale_review(
            "The device qualification changed after review. Generate a fresh review.",
        ));
    }
    if review_requires_root(review) && !root_granted {
        return Err(safe_error(
            "root_qualification_required",
            "Check root access again for this current device session before applying the plan.",
        ));
    }
    Ok(())
}

pub(crate) fn canonical_json_digest(value: &Value) -> Result<String, serde_json::Error> {
    let canonical = canonicalize(value.clone());
    let bytes = serde_json::to_vec(&canonical)?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

fn is_lowercase_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn canonicalize(value: Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut entries = object.into_iter().collect::<Vec<_>>();
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key, canonicalize(value)))
                    .collect::<Map<_, _>>(),
            )
        }
        Value::Array(values) => Value::Array(values.into_iter().map(canonicalize).collect()),
        scalar => scalar,
    }
}

fn project_real_snapshot(mapping: &ExecutionMapping, report: &Value) -> Value {
    let (identity_failure_count, post_identity_marker, root_failure_count, root_marker) =
        real_projection_facts(report);
    let mut public = project_snapshot(mapping, report);
    let exact_serial = mapping
        .review
        .target
        .get("serial")
        .and_then(Value::as_str)
        .unwrap_or_default();
    public["simulated"] = Value::Bool(false);
    public["verificationScope"] = Value::String("real_device".to_string());
    let status = allowlisted_real_string(
        report.get("status"),
        &[
            "queued",
            "running",
            "succeeded",
            "succeeded_with_warnings",
            "failed",
            "cancelled",
        ],
        "running",
    );
    public["status"] = Value::String(status.to_string());
    public["terminal"] = Value::Bool(is_terminal_status(Some(status)));
    public["warnings"] = Value::Array(project_real_issues(mapping, report.get("warnings")));
    public["errors"] = Value::Array(project_real_issues(mapping, report.get("errors")));

    if let Some(recipes) = public.get_mut("recipes").and_then(Value::as_array_mut) {
        for recipe in recipes {
            recipe["status"] = Value::String(
                allowlisted_real_string(
                    recipe.get("status"),
                    &[
                        "pending",
                        "running",
                        "succeeded",
                        "succeeded_with_warnings",
                        "failed",
                        "blocked",
                        "cancelled",
                    ],
                    "pending",
                )
                .to_string(),
            );
            sanitize_real_field(recipe, "name", exact_serial, "Setup recipe");
            sanitize_real_field(recipe, "description", exact_serial, "");
            if let Some(steps) = recipe.get_mut("steps").and_then(Value::as_array_mut) {
                for step in steps {
                    step["status"] = Value::String(
                        allowlisted_real_string(
                            step.get("status"),
                            &[
                                "pending",
                                "running",
                                "succeeded",
                                "skipped",
                                "failed",
                                "blocked",
                                "cancelled",
                            ],
                            "pending",
                        )
                        .to_string(),
                    );
                    sanitize_real_field(step, "name", exact_serial, "Setup step");
                    sanitize_real_field(step, "note", exact_serial, "");
                    let message = step
                        .get("message")
                        .and_then(Value::as_str)
                        .filter(|message| is_safe_projected_step_message(message))
                        .map(str::to_string)
                        .or_else(|| match step.get("status").and_then(Value::as_str) {
                            Some("failed" | "blocked") => {
                                Some("This device operation did not complete.".to_string())
                            }
                            _ => None,
                        });
                    step["message"] = message.map_or(Value::Null, Value::String);
                }
            }
        }
    }
    public["target"] = project_real_target(mapping, exact_serial);
    public["completion"] = completion_summary_with_identity_state(
        &public,
        true,
        identity_failure_count,
        post_identity_marker,
        root_failure_count,
        root_marker,
    );
    attach_terminal_policy(&mut public, false);
    sanitize_real_projection(&mut public, exact_serial);
    public
}

/// Project one development Phase 6D.6 UI-smoke terminal report through the
/// same production real-execution projection used for retained executions.
///
/// The mapping is deliberately authority-free: it owns no sidecar execution,
/// device target, review, or session authority. All recipes, step states,
/// statuses, and issues come from the caller-provided fixed terminal report,
/// and the returned DTO carries the same production terminal policy that a
/// normal retained real execution would present.
pub(crate) fn project_phase6d6_terminal(public_handle: &str, report: Value) -> Value {
    let mapping = ExecutionMapping {
        kind: ExecutionKind::Real,
        public_handle: public_handle.to_string(),
        sidecar_id: "phase6d6-ui-smoke".to_string(),
        review_handle: "phase6d6-ui-smoke-review".to_string(),
        review: ReviewedPlanSnapshot {
            response: json!({ "plan": { "recipes": [], "steps": [] } }),
            target: json!({}),
            catalog_identity: Value::Null,
            plan_digest: String::new(),
            device_handle: String::new(),
            qualification_context: None,
            platform_tools_identity: None,
            restricted_execution: None,
            configuration_backup_waiver: None,
            configuration_backup_enabled: true,
            created: std::time::Instant::now(),
            last_access: std::time::Instant::now(),
        },
    };
    project_real_snapshot(&mapping, &report)
}

/// Attach the production-authored terminal presentation policy to one public
/// real-execution snapshot.
///
/// This is the single production source for authority-invalidation state,
/// recovery-state identity, partial-change presentation classification, and
/// available terminal controls. Development UI-smoke capture copies these
/// values from the projected DTO instead of reconstructing a second catalog.
pub(crate) fn attach_terminal_policy(public: &mut Value, launch_action_present: bool) {
    if !is_terminal_status(public.get("status").and_then(Value::as_str)) {
        return;
    }
    let mut policy = terminal_policy(public);
    if launch_action_present {
        if let Some(controls) = policy
            .get_mut("availableControls")
            .and_then(Value::as_array_mut)
        {
            controls.push(Value::String("launch_configured_app".to_string()));
        }
    }
    public["terminalPolicy"] = policy;
    if public.get("status").and_then(Value::as_str) == Some("cancelled") {
        public["cancellation"] = json!({
            "title": "Execution cancelled",
            "message": CANCELLED_SAFE_BOUNDARY_TEXT,
            "remediation": {
                "kind": "generate_fresh_plan",
                "title": "Execution cancelled",
                "message": "Review the retained results, then create and review a fresh plan before another execution. The old execution cannot resume.",
            },
        });
    }
}

/// Derive the terminal presentation policy from one already-projected public
/// snapshot. Values are authored here, once, for both the normal real-terminal
/// UI and the Phase 6D.6 qualification bridge.
fn terminal_policy(snapshot: &Value) -> Value {
    let status = snapshot
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("running");
    let completion = snapshot.get("completion");
    let completed = completion
        .and_then(|value| value.get("counts"))
        .and_then(|value| value.get("completed"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let partial_possible = completion
        .and_then(|value| value.get("partialChangesPossible"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let partial_presentation = if !partial_possible {
        "none"
    } else if completed > 0 {
        "possible_partial_change"
    } else {
        "indeterminate"
    };
    let (recovery_state, authority_invalidated) = if status == "cancelled" {
        ("fresh_review_required", false)
    } else if status == "failed" {
        let remediation_kind = snapshot
            .get("errors")
            .and_then(Value::as_array)
            .and_then(|issues| issues.first())
            .and_then(|issue| issue.get("remediation"))
            .and_then(|remediation| remediation.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or("view_report");
        match remediation_kind {
            "reconnect_device" => ("requalification_required", true),
            "requalify_root" => ("root_requalification_required", true),
            "generate_fresh_plan" | "repair_platform_tools" => {
                ("fresh_qualification_required", true)
            }
            _ => ("fresh_review_required", false),
        }
    } else {
        ("none", false)
    };
    let mut controls = vec!["export_report", "fresh_workflow"];
    if matches!(status, "failed" | "cancelled" | "succeeded_with_warnings") {
        controls.push("repair_setup");
    }
    json!({
        "authorityInvalidated": authority_invalidated,
        "recoveryState": recovery_state,
        "partialChangePresentation": partial_presentation,
        "availableControls": controls,
    })
}

fn real_projection_facts(report: &Value) -> (u64, bool, u64, bool) {
    let mut failures = 0;
    let mut post_operation_marker = false;
    let mut root_failures = 0;
    let mut root_marker = false;
    for field in ["errors", "warnings"] {
        for issue in report
            .get(field)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            match issue.get("code").and_then(Value::as_str) {
                Some("device_identity_changed" | "device_identity_unverified") => {
                    failures += 1;
                    if issue.get("message").and_then(Value::as_str)
                        == Some(POST_OPERATION_IDENTITY_FAILURE_MARKER)
                    {
                        post_operation_marker = true;
                    }
                }
                Some("root_authority_revoked" | "root_authority_unverified") => {
                    root_failures += 1;
                    if issue.get("message").and_then(Value::as_str)
                        == Some(ROOT_AUTHORITY_FAILURE_AFTER_MUTATION_MARKER)
                    {
                        root_marker = true;
                    }
                }
                _ => {}
            }
        }
    }
    (failures, post_operation_marker, root_failures, root_marker)
}

fn eligible_launch_label(mapping: &ExecutionMapping, report: &Value) -> Option<String> {
    if report.get("simulated").and_then(Value::as_bool) != Some(false)
        || !matches!(
            report.get("status").and_then(Value::as_str),
            Some("succeeded" | "succeeded_with_warnings")
        )
    {
        return None;
    }
    let succeeded = report
        .get("recipes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|recipe| {
            recipe
                .get("steps")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .filter(|step| step.get("status").and_then(Value::as_str) == Some("succeeded"))
        .filter_map(|step| step.get("stepId").and_then(Value::as_str))
        .collect::<HashSet<_>>();
    // A reviewed App Definition snapshot, reached through app_id, establishes launch authority.
    let apps = mapping
        .review
        .response
        .pointer("/plan/apps")
        .and_then(Value::as_array)?;
    let mut candidates = HashMap::<(String, Option<String>), String>::new();
    for step in mapping
        .review
        .response
        .pointer("/plan/steps")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let step_id = step.get("id").and_then(Value::as_str)?;
        if step.get("type").and_then(Value::as_str) != Some("launch_app")
            || !succeeded.contains(step_id)
        {
            continue;
        }
        let app_id = step
            .get("app_id")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())?;
        let mut matching_apps = apps
            .iter()
            .filter(|app| app.get("id").and_then(Value::as_str) == Some(app_id));
        let app = matching_apps.next()?;
        if matching_apps.next().is_some() {
            return None;
        }
        app.get("name")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())?;
        let package_name = app
            .get("package_id")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())?;
        let step_package_name = step
            .pointer("/params/package_name/value")
            .and_then(Value::as_str)?;
        if step_package_name != package_name {
            return None;
        }
        let launcher_activity = app
            .get("launcher_activity")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())?;
        let step_activity = step
            .pointer("/params/activity/value")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())?;
        let mut activity_segments = launcher_activity.split('.');
        let is_fully_qualified_activity = activity_segments
            .next()
            .is_some_and(|segment| !segment.is_empty())
            && activity_segments
                .next()
                .is_some_and(|segment| !segment.is_empty())
            && activity_segments.all(|segment| !segment.is_empty());
        if !is_fully_qualified_activity || step_activity != launcher_activity {
            return None;
        }
        let label = step
            .get("note")
            .or_else(|| step.get("name"))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("Launch configured app")
            .to_string();
        candidates
            .entry((
                package_name.to_string(),
                Some(launcher_activity.to_string()),
            ))
            .or_insert(label);
    }
    if candidates.len() != 1 {
        return None;
    }
    candidates.into_values().next()
}

fn project_real_target(mapping: &ExecutionMapping, exact_serial: &str) -> Value {
    let plan = mapping.review.response.get("plan").unwrap_or(&Value::Null);
    let target = plan.get("target_device").unwrap_or(&mapping.review.target);
    let context = plan.get("device_context").unwrap_or(&Value::Null);
    let mut projected = Map::new();
    projected.insert(
        "label".to_string(),
        Value::String("Connected Android device".to_string()),
    );
    for field in ["manufacturer", "model"] {
        if let Some(value) = target
            .get(field)
            .or_else(|| context.get(field))
            .and_then(Value::as_str)
            .and_then(|value| safe_real_text(value, exact_serial))
        {
            projected.insert(field.to_string(), Value::String(value));
        }
    }
    if let Some(api) = target
        .get("android_api_level")
        .or_else(|| mapping.review.target.get("androidApiLevel"))
        .or_else(|| context.get("android_api_level"))
        .and_then(Value::as_i64)
    {
        projected.insert("androidApiLevel".to_string(), Value::from(api));
    }
    if let Some(version) = context
        .get("android_version")
        .or_else(|| target.get("android_version"))
        .and_then(Value::as_str)
        .and_then(|value| safe_real_text(value, exact_serial))
    {
        projected.insert("androidVersion".to_string(), Value::String(version));
    }
    Value::Object(projected)
}

fn project_real_issues(mapping: &ExecutionMapping, value: Option<&Value>) -> Vec<Value> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|issue| project_real_issue(mapping, issue))
        .collect()
}

fn project_real_issue(mapping: &ExecutionMapping, issue: &Value) -> Value {
    let internal = issue
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("execution_issue");
    let (code, message) = match internal {
        "dependency_blocked" => (
            internal,
            "Required work was blocked because a dependency did not complete.",
        ),
        "artifact_tls_verification_failed" => {
            (internal, "An artifact could not be verified securely.")
        }
        "artifact_http_status" => (
            internal,
            "An artifact server returned an unsuccessful response.",
        ),
        "artifact_transport_failed" => (internal, "An artifact could not be transferred."),
        "artifact_digest_mismatch" => (internal, "An artifact failed integrity verification."),
        "artifact_size_mismatch" => (internal, "An artifact size did not match its definition."),
        "unknown_artifact_ref" => (internal, "A required reviewed artifact was unavailable."),
        "verification_failed" => (internal, "Completed work could not be verified."),
        "missing_capability" => (internal, "The device lacks a required capability."),
        "step_conflict" => (internal, "Conflicting work prevented this operation."),
        "operation_timed_out" => (internal, "A device operation timed out."),
        "execution_operation_uncertain" => (
            internal,
            "EmuChef could not confirm that the remote device operation ended. New real execution remains blocked until the session is known to be quiescent.",
        ),
        "copy_staging_cleanup_pending" => (
            internal,
            "The copy completed successfully, but temporary staging cleanup is still pending.",
        ),
        "device_storage_exhausted" => (internal, "The device ran out of storage during execution."),
        "device_offline" => (
            internal,
            "The reviewed device went offline during execution.",
        ),
        "device_unauthorized" => (
            internal,
            "The intended reviewed device needs USB debugging authorization.",
        ),
        "device_disconnected" => (
            internal,
            "The intended reviewed device disconnected or could not be found.",
        ),
        "adb_server_unavailable" => (
            internal,
            "The local ADB/Platform-Tools service was unavailable.",
        ),
        "device_identity_changed" => (
            internal,
            "The reviewed device identity changed during execution.",
        ),
        "device_identity_unverified" => (
            internal,
            "The reviewed device identity could not be verified safely.",
        ),
        "root_authority_revoked" => (internal, "Root access was revoked during execution."),
        "root_authority_unverified" => (
            internal,
            "EmuChef could not safely confirm continued root access.",
        ),
        "device_transport_lost" => (internal, "The device connection was lost during execution."),
        "step_execution_failed" => (internal, "A device operation failed."),
        "optional_permission_failed" => (internal, "An optional permission action failed."),
        "execution_worker_panicked" => (internal, "The execution worker stopped unexpectedly."),
        _ => ("execution_issue", "Execution reported an issue."),
    };
    let message = if internal == "copy_staging_cleanup_pending" {
        message.to_string()
    } else {
        issue_action_context(mapping, issue).map_or_else(
            || message.to_string(),
            |(feature, action)| format!("{action} in {feature} did not complete. {message}"),
        )
    };
    json!({
        "message": message,
        "remediation": remediation_for_code(code),
    })
}

/// Resolves opaque executor identity only inside trusted code and returns
/// authored presentation text. Technical identifiers never enter the DTO.
fn issue_action_context(mapping: &ExecutionMapping, issue: &Value) -> Option<(String, String)> {
    let step_id = issue.get("stepId").and_then(Value::as_str)?;
    action_context_for_step_id(mapping, step_id)
}

fn action_context_for_step_id(
    mapping: &ExecutionMapping,
    step_id: &str,
) -> Option<(String, String)> {
    let plan = mapping.review.response.get("plan")?;
    let step = plan
        .get("steps")
        .and_then(Value::as_array)?
        .iter()
        .find(|step| step.get("id").and_then(Value::as_str) == Some(step_id))?;
    let recipe_id = step.get("recipe_ref").and_then(Value::as_str)?;
    let feature = plan
        .get("recipes")
        .and_then(Value::as_array)?
        .iter()
        .find(|recipe| recipe.get("id").and_then(Value::as_str) == Some(recipe_id))?
        .get("name")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())?;
    let action = step
        .get("note")
        .or_else(|| step.get("name"))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())?;
    let exact_serial = mapping
        .review
        .target
        .get("serial")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Some((
        sanitize_text(feature, exact_serial),
        sanitize_text(action, exact_serial),
    ))
}

fn remediation_for_code(code: &str) -> Value {
    let (kind, title, message) = match code {
        "copy_staging_cleanup_pending" => (
            "view_report",
            "Review temporary storage",
            "The copy completed. Temporary staging cleanup is pending. Check available device storage and contact support if the warning persists.",
        ),
        "artifact_tls_verification_failed"
        | "artifact_digest_mismatch"
        | "artifact_size_mismatch"
        | "unknown_artifact_ref"
        | "missing_capability"
        | "step_conflict" => (
            "review_inputs",
            "Review this configuration",
            "Refresh the configuration and review its inputs before creating a new plan.",
        ),
        "artifact_http_status" | "artifact_transport_failed" => (
            "generate_fresh_plan",
            "Try again with a fresh plan",
            "After resolving connectivity or artifact availability, generate and review a fresh plan.",
        ),
        "dependency_blocked"
        | "verification_failed"
        | "operation_timed_out"
        | "device_storage_exhausted"
        | "step_execution_failed"
        | "optional_permission_failed" => (
            "generate_fresh_plan",
            if code == "device_storage_exhausted" {
                "Free storage and start again"
            } else {
                "Repair and retry"
            },
            if code == "device_storage_exhausted" {
                "Free device storage, complete fresh qualification, then generate and review a fresh plan before starting a new execution. The old execution cannot resume."
            } else {
                "Resolve the reported feature problem, then generate and review a fresh plan."
            },
        ),
        "execution_operation_uncertain" => (
            "view_report",
            "Wait for the earlier operation to be confirmed complete",
            "Do not start another real execution. EmuChef will keep new real executions blocked until the previous device operation is confirmed quiescent.",
        ),
        "device_offline" | "device_unauthorized" | "device_disconnected" | "device_transport_lost" => (
            "reconnect_device",
            "Reconnect and requalify",
            "Reconnect or authorize the intended reviewed device, then complete fresh qualification and generate and review a fresh plan before another real run. Reconnecting does not resume the old execution.",
        ),
        "device_identity_changed" | "device_identity_unverified" => (
            "reconnect_device",
            "Reconnect and requalify",
            "Reconnect the intended device, complete a fresh identity probe and qualification, then generate and review a fresh plan before another real run. The old execution cannot be resumed.",
        ),
        "root_authority_revoked" | "root_authority_unverified" => (
            "requalify_root",
            "Requalify root access",
            "Complete fresh root qualification, generate a fresh plan, review it, and start a new execution. The old execution cannot be resumed.",
        ),
        "adb_server_unavailable" => (
            "repair_platform_tools",
            "Repair local ADB",
            "Restore the local ADB/Platform-Tools service, then complete fresh qualification and generate and review a fresh plan before another real run. Repairing the service does not resume the old execution.",
        ),
        _ => (
            "view_report",
            "Review the execution report",
            "Export the sanitized report for support, then start a fresh planning flow.",
        ),
    };
    json!({ "kind": kind, "title": title, "message": message })
}

fn project_real_event_batch(mapping: &ExecutionMapping, response: &Value) -> Value {
    let mut public = project_event_batch(mapping, response);
    let exact_serial = mapping
        .review
        .target
        .get("serial")
        .and_then(Value::as_str)
        .unwrap_or_default();
    sanitize_real_projection(&mut public, exact_serial);
    public
}

fn allowlisted_real_string<'a>(
    value: Option<&Value>,
    allowed: &[&'a str],
    fallback: &'a str,
) -> &'a str {
    value
        .and_then(Value::as_str)
        .and_then(|candidate| {
            allowed
                .iter()
                .copied()
                .find(|allowed| candidate == *allowed)
        })
        .unwrap_or(fallback)
}

fn allowlisted_real_optional_string(value: Option<&Value>, allowed: &[&str]) -> Value {
    value
        .and_then(Value::as_str)
        .and_then(|candidate| {
            allowed
                .iter()
                .copied()
                .find(|allowed| candidate == *allowed)
        })
        .map(|value| Value::String(value.to_string()))
        .unwrap_or(Value::Null)
}

fn sanitize_real_projection(value: &mut Value, exact_serial: &str) {
    match value {
        Value::String(text) => {
            *text = safe_real_text(text, exact_serial).unwrap_or_else(|| "[redacted]".to_string());
        }
        Value::Array(values) => {
            for value in values {
                sanitize_real_projection(value, exact_serial);
            }
        }
        Value::Object(values) => {
            for (key, value) in values.iter_mut() {
                if key == "redactedFinalUrl" {
                    *value = value
                        .as_str()
                        .and_then(redacted_public_report_url)
                        .map(Value::String)
                        .unwrap_or(Value::Null);
                    continue;
                }
                // These values are generated locally from fixed protocol enums,
                // counters, timestamps, booleans, or opaque public handles. Do
                // not let an arbitrary serial corrupt that protocol merely by
                // matching a fixed value such as `running`.
                if matches!(
                    key.as_str(),
                    "executionHandle"
                        | "reviewHandle"
                        | "simulated"
                        | "verificationScope"
                        | "status"
                        | "latestSequence"
                        | "terminal"
                        | "sequence"
                        | "eventType"
                        | "phase"
                        | "accepted"
                        | "code"
                        | "classification"
                        | "kind"
                        | "schema"
                        | "schemaVersion"
                        | "protocolVersion"
                ) {
                    continue;
                }
                sanitize_real_projection(value, exact_serial);
            }
        }
        _ => {}
    }
}

/// Keep only validated release-resolution facts in public execution snapshots.
fn project_resolved_releases(value: Option<&Value>) -> Value {
    let releases = value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|release| {
            let provider = release.get("provider").and_then(Value::as_str)?;
            if !matches!(provider, "github" | "gitlab" | "forgejo") {
                return None;
            }
            let kind = release.get("kind").and_then(Value::as_str)?;
            if !matches!(kind, "apk" | "file") {
                return None;
            }
            let timestamp_source = release.get("timestampSource").and_then(Value::as_str)?;
            if !matches!(
                timestamp_source,
                "published_at" | "released_at" | "created_at"
            ) {
                return None;
            }
            let calculated_sha256 = release
                .get("calculatedSha256")
                .and_then(Value::as_str)
                .filter(|digest| {
                    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                })?;
            let cache_hit = release.get("cacheHit").and_then(Value::as_bool)?;
            let recipe_artifact_id = non_empty_report_string(release, "recipeArtifactId")?;
            let app_id = non_empty_report_string(release, "appId")?;
            let artifact_id = non_empty_report_string(release, "artifactId")?;
            let release_tag = non_empty_report_string(release, "releaseTag")?;
            let asset_name = non_empty_report_string(release, "assetName")?;
            let redacted_final_url = release
                .get("redactedFinalUrl")
                .and_then(Value::as_str)
                .and_then(redacted_public_report_url);
            Some(json!({
                "recipeArtifactId": recipe_artifact_id,
                "provider": provider,
                "appId": app_id,
                "artifactId": artifact_id,
                "kind": kind,
                "releaseTag": release_tag,
                "assetName": asset_name,
                "publishedAt": release.get("publishedAt").and_then(Value::as_str),
                "createdAt": release.get("createdAt").and_then(Value::as_str),
                "timestampSource": timestamp_source,
                "size": release.get("size").and_then(Value::as_u64),
                "calculatedSha256": calculated_sha256,
                "cacheHit": cache_hit,
                "redactedFinalUrl": redacted_final_url,
            }))
        })
        .collect::<Vec<_>>();
    Value::Array(releases)
}

fn non_empty_report_string<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
}

fn redacted_public_report_url(value: &str) -> Option<String> {
    let mut url = tauri::Url::parse(value).ok()?;
    if url.scheme() != "https" || url.host_str().is_none() {
        return None;
    }
    url.set_username("").ok()?;
    url.set_password(None).ok()?;
    url.set_query(None);
    url.set_fragment(None);
    Some(url.to_string())
}

fn sanitize_real_field(value: &mut Value, field: &str, serial: &str, fallback: &str) {
    let replacement = value
        .get(field)
        .and_then(Value::as_str)
        .and_then(|text| safe_real_text(text, serial))
        .filter(|text| !text.is_empty())
        .map(Value::String)
        .unwrap_or_else(|| {
            if fallback.is_empty() {
                Value::Null
            } else {
                Value::String(fallback.to_string())
            }
        });
    value[field] = replacement;
}

fn safe_real_text(value: &str, exact_serial: &str) -> Option<String> {
    let lower = value.to_lowercase();
    if lower.contains("://") || contains_windows_absolute_path(value) {
        return None;
    }
    let serial = exact_serial.to_lowercase();
    if !serial.is_empty() && lower.contains(&serial) {
        return None;
    }
    let characters = serial.chars().collect::<Vec<_>>();
    if characters.len() >= 4 {
        for width in 4..=characters.len() {
            for start in 0..=characters.len() - width {
                let fragment = characters[start..start + width].iter().collect::<String>();
                if lower.contains(&fragment) {
                    return None;
                }
            }
        }
    }
    Some(redact_absolute_paths(value))
}

fn contains_windows_absolute_path(value: &str) -> bool {
    if value.contains("\\\\") {
        return true;
    }
    let characters = value.chars().collect::<Vec<_>>();
    characters.windows(3).any(|window| {
        window[0].is_ascii_alphabetic() && window[1] == ':' && matches!(window[2], '\\' | '/')
    })
}

fn project_snapshot(mapping: &ExecutionMapping, report: &Value) -> Value {
    let exact_serial = mapping
        .review
        .target
        .get("serial")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let report_recipes = report
        .get("recipes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let retained_recipes = mapping
        .review
        .response
        .pointer("/plan/recipes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut by_id = report_recipes
        .iter()
        .filter_map(|recipe| Some((recipe.get("recipeId")?.as_str()?.to_string(), recipe)))
        .collect::<HashMap<_, _>>();
    let mut recipes = Vec::new();
    for retained in retained_recipes {
        let Some(recipe_id) = retained.get("id").and_then(Value::as_str) else {
            continue;
        };
        if let Some(report_recipe) = by_id.remove(recipe_id) {
            recipes.push(project_recipe(report_recipe, Some(&retained), exact_serial));
        }
    }
    for report_recipe in &report_recipes {
        let recipe_id = report_recipe
            .get("recipeId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if by_id.remove(recipe_id).is_some() {
            recipes.push(project_recipe(report_recipe, None, exact_serial));
        }
    }
    let warnings = project_issues(mapping, report.get("warnings"), exact_serial);
    let errors = project_issues(mapping, report.get("errors"), exact_serial);
    let status = report
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("running");
    let mut public = json!({
        "executionHandle": mapping.public_handle,
        "reviewHandle": mapping.review_handle,
        "simulated": true,
        "verificationScope": "simulation_only",
        "status": status,
        "startedAt": report.get("startedAt"),
        "finishedAt": report.get("finishedAt"),
        "latestSequence": report.get("latestSequence").and_then(Value::as_u64).unwrap_or(0),
        "terminal": is_terminal_status(Some(status)),
        "recipes": recipes,
        "warnings": warnings,
        "errors": errors,
    });
    public["completion"] = completion_summary(&public, false);
    public["progress"] = execution_progress(&public);
    if !exact_serial.is_empty() {
        redact_exact_serial(&mut public, exact_serial);
    }
    public
}

fn project_recipe(recipe: &Value, retained: Option<&Value>, exact_serial: &str) -> Value {
    let name = recipe
        .get("name")
        .and_then(Value::as_str)
        .or_else(|| {
            retained
                .and_then(|value| value.get("name"))
                .and_then(Value::as_str)
        })
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "Setup feature".to_string());
    let steps = recipe
        .get("steps")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|step| project_step(step, exact_serial))
        .collect::<Vec<_>>();
    json!({
        "name": sanitize_text(&name, exact_serial),
        "description": retained
            .and_then(|value| value.get("description"))
            .and_then(Value::as_str)
            .map(|value| sanitize_text(value, exact_serial)),
        "status": recipe.get("status").and_then(Value::as_str).unwrap_or("pending"),
        "steps": steps,
    })
}

fn project_step(step: &Value, exact_serial: &str) -> Value {
    let name = step
        .get("name")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "Setup action".to_string());
    let status = step
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("pending");
    let configuration_backup_operation_id = step
        .get("outputs")
        .and_then(|outputs| outputs.get("configuration_create_report"))
        .map(|output| output.get("value").unwrap_or(output))
        .filter(|report| report.get("backupStatus").and_then(Value::as_str) == Some("verified"))
        .and_then(|report| report.get("operationId"))
        .and_then(Value::as_str);
    let configuration_backup_failure_operation_id = step
        .get("outputs")
        .and_then(|outputs| outputs.get("configuration_create_report"))
        .map(|output| output.get("value").unwrap_or(output))
        .filter(|report| {
            status == "failed"
                && matches!(
                    report.get("outcome").and_then(Value::as_str),
                    Some(
                        "backup_storage_unavailable"
                            | "backup_failed"
                            | "backup_verification_failed"
                    )
                )
                && report.get("operation").and_then(Value::as_str) == Some("replace")
                && report.get("backupMode").and_then(Value::as_str) == Some("verified")
                && report.get("backupStatus").and_then(Value::as_str) == Some("failed")
                && report.get("verificationScope").and_then(Value::as_str) == Some("device")
                && report.get("simulated").and_then(Value::as_bool) == Some(false)
                && report.get("mayHaveChanged").and_then(Value::as_bool) == Some(false)
                && report.get("verified").and_then(Value::as_bool) == Some(false)
                && report.get("appliedToDevice").and_then(Value::as_bool) == Some(false)
        })
        .and_then(|report| report.get("operationId"))
        .and_then(Value::as_str);
    let message = copy_commit_failure_message(step)
        .or_else(|| configuration_write_report_message(step))
        .or_else(|| match status {
            "failed" => Some("This action did not complete.".to_string()),
            "blocked" => Some("This action was blocked by required earlier work.".to_string()),
            "cancelled" => Some(CANCELLED_SAFE_BOUNDARY_TEXT.to_string()),
            _ => None,
        });
    json!({
        "name": sanitize_text(&name, exact_serial),
        "note": step.get("note").and_then(Value::as_str).map(|value| sanitize_text(value, exact_serial)),
        "status": status,
        "message": message,
        "configurationBackupOperationId": configuration_backup_operation_id,
        "configurationBackupFailureOperationId": configuration_backup_failure_operation_id,
    })
}

fn configuration_write_report_message(step: &Value) -> Option<String> {
    let output = step.get("outputs")?.get("configuration_create_report")?;
    let report = output.get("value").unwrap_or(output);
    let outcome = report.get("outcome")?.as_str()?;
    let mut messages = vec![match outcome {
        "simulated_create_verified" => {
            "The configuration file was simulated in a sandbox; no device file was changed."
        }
        "created_verified" => "The configuration file was created and its exact bytes were verified.",
        "replaced_verified" => "The RetroArch configuration was replaced and its exact bytes were verified.",
        "blocked_existing_target" => {
            "An existing destination entry blocked creation; it was left untouched."
        }
        "staging_failed_no_target_write" => {
            "The configuration write stopped before opening the destination."
        }
        "pre_dispatch_failed_no_target_write" => {
            "The configuration write did not reach the destination. Check staging cleanup before retrying."
        }
        "staged_source_hash_mismatch" => {
            "Staged bytes did not match the reviewed digest; the destination was not opened."
        }
        "partial_write_unverified" => {
            "The configuration write may have left partial bytes; inspect the destination before retrying."
        }
        "completion_uncertain" => {
            "The final configuration state is uncertain; inspect it before retrying."
        }
        "final_readback_mismatch" => {
            "The configuration file changed, but final byte verification failed."
        }
        "created_unverified" => {
            "The configuration file may have changed, but its final state could not be verified."
        }
        "app_still_running" => {
            "RetroArch stayed open after the stop request. Close it and create a fresh review."
        }
        "app_stop_failed" => {
            "RetroArch could not be stopped for this reviewed Replace; no replacement was started."
        }
        "app_relaunched_before_replace" => {
            "RetroArch reopened before replacement. Close it and create a fresh review."
        }
        "app_state_unverified" => {
            "RetroArch process state could not be verified; no replacement was started."
        }
        "backup_storage_unavailable" | "backup_failed" | "backup_verification_failed" => {
            "The private original-file backup could not be verified; no replacement was started."
        }
        "review_parent_changed" | "review_target_stale" | "review_precondition_invalid"
        | "review_authority_stale" => {
            "The reviewed destination or authority changed; no configuration file was created."
        }
        "target_inspection_failed" => {
            "The destination could not be inspected; no configuration file was opened."
        }
        "simulation_unsupported_host" => {
            "This host cannot safely simulate configuration creation; no device file was changed."
        }
        "create_failed_no_target_write" => {
            "The destination could not be created; no configuration bytes were written."
        }
        _ => return None,
    }
    .to_string()];

    match report.pointer("/cleanup/status").and_then(Value::as_str) {
        Some("warning") => messages.push("Temporary staging cleanup remains pending.".to_string()),
        Some("deferred_due_uncertain_outcome") => messages.push(
            "Temporary staging cleanup is deferred because the final outcome is uncertain."
                .to_string(),
        ),
        _ => {}
    }

    match report.get("backupStatus").and_then(Value::as_str) {
        Some("verified") => messages.push(
            "A private copy of the original file is available in the backup folder.".to_string(),
        ),
        Some("waived") => messages.push(
            "No private backup was created under the one-time waiver for this replacement."
                .to_string(),
        ),
        Some("disabled") => {
            messages.push("Private backup was disabled for this reviewed replacement.".to_string())
        }
        _ => {}
    }
    Some(messages.join(" "))
}

fn copy_commit_failure_message(step: &Value) -> Option<String> {
    let output = step.get("outputs")?.get("copy_commit_report")?;
    let report = output.get("value").unwrap_or(output);
    let outcome = copy_commit_report_outcome(step)?;
    if !matches!(outcome, "succeeded" | "noChange" | "partial" | "uncertain") {
        return None;
    }

    let destination_mutation_attempted = report
        .get("destinationMutationAttempted")
        .and_then(Value::as_bool);
    let staged_paths = report.get("stagedPaths").and_then(Value::as_array);
    let staging_cleanup_pending = report
        .get("stagingCleanupError")
        .and_then(Value::as_str)
        .is_some_and(|error| !error.trim().is_empty());
    let staging_used =
        staging_cleanup_pending || staged_paths.is_some_and(|paths| !paths.is_empty());

    let mut messages = Vec::new();
    match destination_mutation_attempted {
        Some(false) => messages.push("No destination changes were made."),
        Some(true) | None => match outcome {
            "noChange" => messages.push("No destination changes were made."),
            "partial" => messages.push(
                "Some destination changes were made before this action stopped; some changes may remain.",
            ),
            "uncertain" => messages.push(
                "The final destination state could not be confirmed.",
            ),
            _ => {}
        },
    }
    if staging_cleanup_pending {
        messages.push("Temporary staging cleanup remains pending.");
    } else if staging_used {
        messages.push("Temporary staging files were removed.");
    }

    (!messages.is_empty()).then(|| messages.join(" "))
}

fn copy_commit_report_outcome(step: &Value) -> Option<&str> {
    let output = step.get("outputs")?.get("copy_commit_report")?;
    let report = output.get("value").unwrap_or(output);
    report.get("outcome").and_then(Value::as_str)
}

fn report_has_uncertain_device_operation(report: &Value) -> bool {
    let copy_commit_uncertain =
        report
            .get("recipes")
            .and_then(Value::as_array)
            .is_some_and(|recipes| {
                recipes.iter().any(|recipe| {
                    recipe
                        .get("steps")
                        .and_then(Value::as_array)
                        .is_some_and(|steps| {
                            steps
                                .iter()
                                .any(|step| copy_commit_report_outcome(step) == Some("uncertain"))
                        })
                })
            });
    let worker_uncertain = report
        .get("errors")
        .and_then(Value::as_array)
        .is_some_and(|errors| {
            errors.iter().any(|issue| {
                issue.get("code").and_then(Value::as_str) == Some("execution_operation_uncertain")
            })
        });

    copy_commit_uncertain || worker_uncertain
}

fn report_confirms_terminal_status(report: &Value) -> bool {
    matches!(
        report.get("status").and_then(Value::as_str),
        Some("succeeded" | "succeeded_with_warnings" | "failed" | "cancelled")
    )
}

fn is_safe_projected_step_message(message: &str) -> bool {
    const SAFE_SENTENCES: &[&str] = &[
        "No destination changes were made.",
        "This action did not complete.",
        "This action was blocked by required earlier work.",
        "This device operation did not complete.",
        "No destination changes were made.",
        "Some destination changes were made before this action stopped; some changes may remain.",
        "The final destination state could not be confirmed.",
        "Temporary staging cleanup remains pending.",
        "Temporary staging files were removed.",
    ];

    message.split(". ").all(|sentence| {
        let sentence = if sentence.ends_with('.') {
            sentence.to_string()
        } else {
            format!("{sentence}.")
        };
        SAFE_SENTENCES.contains(&sentence.as_str()) || sentence == CANCELLED_SAFE_BOUNDARY_TEXT
    })
}

fn project_issues(
    mapping: &ExecutionMapping,
    value: Option<&Value>,
    exact_serial: &str,
) -> Vec<Value> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|issue| project_real_issue(mapping, issue))
        .map(|mut issue| {
            redact_exact_serial(&mut issue, exact_serial);
            issue
        })
        .collect()
}

fn completion_summary(snapshot: &Value, real: bool) -> Value {
    completion_summary_with_identity_state(snapshot, real, 0, false, 0, false)
}

fn completion_summary_with_identity_state(
    snapshot: &Value,
    real: bool,
    identity_failure_count: u64,
    post_identity_marker: bool,
    root_failure_count: u64,
    root_marker: bool,
) -> Value {
    let status = snapshot
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("running");
    let mut counts = BTreeMap::<&'static str, u64>::from([
        ("total", 0),
        ("completed", 0),
        ("skipped", 0),
        ("blocked", 0),
        ("failed", 0),
        ("cancelled", 0),
        ("pending", 0),
    ]);
    let mut features = Vec::new();
    for recipe in snapshot
        .get("recipes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let mut feature_counts = BTreeMap::<&'static str, u64>::new();
        for step in recipe
            .get("steps")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            *counts.get_mut("total").expect("count exists") += 1;
            let key = match step.get("status").and_then(Value::as_str) {
                Some("succeeded") => "completed",
                Some("skipped") => "skipped",
                Some("blocked") => "blocked",
                Some("failed") => "failed",
                Some("cancelled") => "cancelled",
                _ => "pending",
            };
            *counts.get_mut(key).expect("count exists") += 1;
            *feature_counts.entry(key).or_default() += 1;
        }
        features.push(json!({
            "name": recipe.get("name"),
            "status": recipe.get("status"),
            "counts": feature_counts,
        }));
    }
    let classification = match status {
        "succeeded" => "success",
        "succeeded_with_warnings" => "success_with_warnings",
        "failed" => "failed",
        "cancelled" => "cancelled",
        _ => "in_progress",
    };
    json!({
        "classification": classification,
        "counts": counts,
        "warningCount": snapshot.get("warnings").and_then(Value::as_array).map_or(0, Vec::len),
        "features": features,
        "partialChangesPossible": real
            && matches!(status, "failed" | "cancelled")
            && (counts.get("completed").copied().unwrap_or(0) > 0
                || counts
                    .get("failed")
                    .copied()
                    .unwrap_or(0)
                    > identity_failure_count.saturating_add(root_failure_count)
                || post_identity_marker
                || root_marker),
    })
}

fn execution_progress(snapshot: &Value) -> Value {
    for recipe in snapshot
        .get("recipes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let current = recipe
            .get("steps")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|step| step.get("status").and_then(Value::as_str) == Some("running"));
        if let Some(step) = current {
            return json!({
                "currentFeature": recipe.get("name"),
                "currentAction": step.get("note").or_else(|| step.get("name")),
            });
        }
    }
    json!({ "currentFeature": null, "currentAction": null })
}

fn project_event_batch(mapping: &ExecutionMapping, response: &Value) -> Value {
    let exact_serial = mapping
        .review
        .target
        .get("serial")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut seen = HashSet::new();
    let mut events = response
        .get("events")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|event| {
            let sequence = event.get("sequence").and_then(Value::as_u64)?;
            if !seen.insert(sequence) {
                return None;
            }
            let label = event_presentation_label(mapping, event, exact_serial);
            Some(json!({
                "sequence": sequence,
                "timestamp": event.get("timestamp"),
                "label": label,
                "status": allowlisted_real_optional_string(
                    event.get("status"),
                    &["pending", "running", "skipped", "blocked", "succeeded", "failed", "cancelled"],
                ),
                "issue": event.get("issue").map(|issue| project_issues(mapping, Some(&Value::Array(vec![issue.clone()])), exact_serial).into_iter().next().unwrap_or(Value::Null)),
            }))
        })
        .collect::<Vec<_>>();
    events.sort_by_key(|event| event.get("sequence").and_then(Value::as_u64).unwrap_or(0));
    let mut public = json!({
        "executionHandle": mapping.public_handle,
        "events": events,
        "latestSequence": response.get("latestSequence").and_then(Value::as_u64).unwrap_or(0),
        "terminal": response.get("terminal").and_then(Value::as_bool).unwrap_or(false),
    });
    if !exact_serial.is_empty() {
        redact_exact_serial(&mut public, exact_serial);
    }
    public
}

fn event_presentation_label(
    mapping: &ExecutionMapping,
    event: &Value,
    exact_serial: &str,
) -> String {
    if let Some(note) = event
        .get("note")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    {
        return sanitize_text(note, exact_serial);
    }
    if let Some((feature, action)) = event
        .get("stepId")
        .and_then(Value::as_str)
        .and_then(|step_id| action_context_for_step_id(mapping, step_id))
    {
        return sanitize_text(&format!("{action} in {feature}"), exact_serial);
    }
    let real = mapping.kind == ExecutionKind::Real;
    match event.get("eventType").and_then(Value::as_str) {
        Some("execution_started") => {
            if real {
                "Real-device execution started"
            } else {
                "Simulation started"
            }
        }
        Some("cancel_requested") => {
            "Cancellation requested; the current atomic operation may finish"
        }
        Some("execution_completed") => {
            if real {
                "Real-device execution completed"
            } else {
                "Simulation completed"
            }
        }
        Some("execution_worker_panicked") => "Execution stopped unexpectedly",
        _ => "Execution updated",
    }
    .to_string()
}

fn sanitize_text(value: &str, exact_serial: &str) -> String {
    let without_serial = if exact_serial.is_empty() {
        value.to_string()
    } else {
        value.replace(exact_serial, "[device]")
    };
    redact_absolute_paths(&without_serial)
}

fn is_terminal_status(status: Option<&str>) -> bool {
    matches!(
        status,
        Some("succeeded" | "succeeded_with_warnings" | "failed" | "cancelled")
    )
}

const POST_OPERATION_IDENTITY_FAILURE_MARKER: &str =
    "The device identity could not be verified after the operation may have run.";

fn report_has_identity_failure(report: &Value) -> bool {
    ["errors", "warnings"].into_iter().any(|field| {
        report
            .get(field)
            .and_then(Value::as_array)
            .is_some_and(|issues| {
                issues.iter().any(|issue| {
                    matches!(
                        issue.get("code").and_then(Value::as_str),
                        Some("device_identity_changed" | "device_identity_unverified")
                    )
                })
            })
    })
}

fn report_has_root_authority_failure(report: &Value) -> bool {
    ["errors", "warnings"].into_iter().any(|field| {
        report
            .get(field)
            .and_then(Value::as_array)
            .is_some_and(|issues| {
                issues.iter().any(|issue| {
                    matches!(
                        issue.get("code").and_then(Value::as_str),
                        Some("root_authority_revoked" | "root_authority_unverified")
                    )
                })
            })
    })
}

fn invalidate_identity_terminal_authority(
    handles: &Mutex<SessionHandles>,
    root_qualification: &Mutex<RootQualificationStore>,
    mapping: &ExecutionMapping,
) -> Result<(), String> {
    let device_handle = mapping.review.device_handle.clone();
    recover_poisoned_lock(handles).invalidate_identity_authority(&device_handle);
    recover_poisoned_lock(root_qualification).invalidate_for_device(&device_handle);
    Ok(())
}

fn invalidate_root_terminal_authority(
    handles: &Mutex<SessionHandles>,
    root_qualification: &Mutex<RootQualificationStore>,
    mapping: &ExecutionMapping,
) -> Result<(), String> {
    let device_handle = mapping.review.device_handle.clone();
    let mut handles = recover_poisoned_lock(handles);
    handles.invalidate_review(&mapping.review_handle, "root_authority_changed");
    handles.invalidate_reviews_for_device_if(&device_handle, "root_authority_changed", |review| {
        review_requires_root(review)
    });
    drop(handles);
    recover_poisoned_lock(root_qualification).invalidate_for_device(&device_handle);
    Ok(())
}

fn sidecar_error_code(error: &str) -> Option<String> {
    serde_json::from_str::<Value>(error)
        .ok()?
        .get("code")?
        .as_str()
        .map(str::to_string)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ExecutionSessionLoss {
    UnknownExecution,
    RuntimeSessionLost,
}

/// Classify only failures that prove execution authority no longer exists.
/// An unknown execution invalidates one mapping; a lost runtime process
/// invalidates every authority object derived from that process generation.
fn execution_session_loss(error: &str) -> Option<ExecutionSessionLoss> {
    match sidecar_error_code(error).as_deref() {
        Some("unknown_execution") => Some(ExecutionSessionLoss::UnknownExecution),
        Some("runtime_session_lost") => Some(ExecutionSessionLoss::RuntimeSessionLost),
        _ => None,
    }
}

fn execution_start_error(error: &str) -> String {
    match sidecar_error_code(error).as_deref() {
        Some("execution_in_progress") => safe_error(
            "execution_in_progress",
            "Another simulated run is already active.",
        ),
        Some("plan_digest_mismatch" | "target_device_mismatch") => {
            stale_review("The reviewed plan or target changed before simulation.")
        }
        _ => safe_error(
            "simulation_start_failed",
            "The simulated run could not be started.",
        ),
    }
}

fn stale_review(message: &str) -> String {
    safe_error("review_stale", message)
}

fn session_error() -> String {
    safe_error(
        "session_state_unavailable",
        "Review session state is unavailable.",
    )
}

fn execution_state_error() -> String {
    safe_error(
        "execution_state_unavailable",
        "Simulated execution state is unavailable.",
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Mutex;
    use std::time::Instant;

    use super::*;

    #[test]
    fn operation_fence_frontend_projection_omits_target_and_backup_paths() {
        let android_path =
            "/storage/emulated/0/Android/data/com.retroarch.aarch64/files/retroarch.cfg";
        let local_path = "/Users/private-user/EmuChef/original.cfg";
        let record = OperationFenceRecord {
            version: 1,
            operation_id: "operation-private".to_string(),
            runtime_generation: 7,
            attempt_sequence: 13,
            device_handle: "device-handle".to_string(),
            plan_digest: "a".repeat(64),
            phase: OperationFencePhase::RemoteQuiescent,
            outcome: Some(OperationFenceOutcome::PartialWriteTerminal),
            host_cleanup_complete: true,
            target: Some(operation::OperationFenceTarget {
                operation: "replace".to_string(),
                app_id: "retroarch".to_string(),
                target_id: "config".to_string(),
                package_id: "com.retroarch.aarch64".to_string(),
                android_user_id: 0,
                target_path: android_path.to_string(),
                source_sha256: "c".repeat(64),
                original_file_precondition: json!({
                    "status": "confirmed_existing",
                    "sha256": "d".repeat(64),
                    "byteLength": 42,
                    "targetPath": android_path,
                }),
                backup_mode: "verified".to_string(),
            }),
            backup: Some(operation::OperationFenceBackup {
                path: local_path.to_string(),
                metadata_path: format!("{local_path}.json"),
                operation: "replace".to_string(),
                device_handle: "device-handle".to_string(),
                package_id: "com.retroarch.aarch64".to_string(),
                target_path: android_path.to_string(),
                captured_at_unix_ms: 1_800_000_000_000,
                sha256: "b".repeat(64),
                length: 42,
            }),
        };
        let inspection = OperationFenceRecoveryInspection {
            record,
            status: "partial_write_terminal",
            guidance: format!("private path {local_path}; target {android_path}"),
            can_acknowledge: true,
        };

        let public = project_operation_fence_inspection(&inspection);
        let serialized = serde_json::to_string(&public).unwrap();

        assert!(!serialized.contains(local_path));
        assert!(!serialized.contains(android_path));
        assert!(!serialized.contains("metadataPath"));
        assert!(serialized.contains("partial_write_terminal"));
        assert!(serialized.contains("confirmed_existing"));
        assert!(serialized.contains(&"b".repeat(64)));
        assert!(public.can_acknowledge);
    }

    #[test]
    fn unresolved_real_start_persists_a_versioned_operation_identity() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("active-device-operation.marker");
        let mut store = ExecutionHandleStore::with_durable_operation_fence(path.clone());
        store
            .retain_unresolved_real_start(UnresolvedRealStart {
                runtime_generation: 7,
                attempt_sequence: 13,
                device_handle: "device-handle".to_string(),
                plan_digest: "a".repeat(64),
            })
            .unwrap();

        let record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(record["version"], 1);
        assert_eq!(record["phase"], "dispatching");
        assert_eq!(record["runtimeGeneration"], 7);
        assert_eq!(record["attemptSequence"], 13);
        assert_eq!(record["deviceHandle"], "device-handle");
        assert_eq!(record["planDigest"], "a".repeat(64));
        assert!(!record["operationId"].as_str().unwrap().is_empty());
    }

    #[test]
    fn recovered_terminal_partial_write_can_be_inspected_and_acknowledged() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("active-device-operation.marker");
        let operation = UnresolvedRealStart {
            runtime_generation: 7,
            attempt_sequence: 13,
            device_handle: "device-handle".to_string(),
            plan_digest: "a".repeat(64),
        };
        let record = operation.operation_fence_record();
        operation::write_initial(&path, &record).unwrap();
        let target_path =
            "/storage/emulated/0/Android/data/com.retroarch.aarch64/files/retroarch.cfg";
        let record = operation::record_reviewed_target(
            &path,
            &record,
            operation::OperationFenceTarget {
                operation: "replace".to_string(),
                app_id: "retroarch".to_string(),
                target_id: "config".to_string(),
                package_id: "com.retroarch.aarch64".to_string(),
                android_user_id: 0,
                target_path: target_path.to_string(),
                source_sha256: "c".repeat(64),
                original_file_precondition: json!({
                    "status": "confirmed_existing",
                    "targetPath": target_path,
                }),
                backup_mode: "verified".to_string(),
            },
        )
        .unwrap();
        let record = operation::record_verified_backup(
            &path,
            &record,
            operation::OperationFenceBackup {
                path: "/private/configuration-backups/op-1/original.cfg".to_string(),
                metadata_path: "/private/configuration-backups/op-1/metadata.v2.json".to_string(),
                operation: "replace".to_string(),
                device_handle: record.device_handle.clone(),
                package_id: "com.retroarch.aarch64".to_string(),
                target_path: target_path.to_string(),
                captured_at_unix_ms: 1_800_000_000_000,
                sha256: "b".repeat(64),
                length: 42,
            },
        )
        .unwrap();
        operation::advance(
            &path,
            &record,
            OperationFencePhase::Dispatching,
            OperationFencePhase::CommitPending,
        )
        .unwrap();
        operation::advance_with_outcome(
            &path,
            &record,
            OperationFencePhase::CommitPending,
            OperationFenceOutcome::PartialWriteTerminal,
        )
        .unwrap();
        assert!(!operation::read(&path).unwrap().can_acknowledge_quiescence());
        assert!(operation::mark_host_cleanup_complete(&path, &record).unwrap());

        let mut recovered = ExecutionHandleStore::with_durable_operation_fence(path.clone());
        let inspection = recovered
            .inspect_durable_operation_fence()
            .unwrap()
            .unwrap();
        assert_eq!(inspection.status, "partial_write_terminal");
        assert!(inspection.can_acknowledge);
        let message = operation_fence_confirmation_message(&inspection);
        for expected in [
            "Operation ID:",
            "Device handle: device-handle",
            "Runtime generation: 7",
            "Attempt sequence: 13",
            "Fence phase: RemoteQuiescent",
            "Recorded outcome: PartialWriteTerminal",
            "Reviewed operation: replace",
            "App Target: retroarch/config",
            "Package: com.retroarch.aarch64",
            "Android user: 0",
            "/private/configuration-backups/op-1/original.cfg",
            "com.retroarch.aarch64",
            "/storage/emulated/0/Android/data/com.retroarch.aarch64/files/retroarch.cfg",
        ] {
            assert!(
                message.contains(expected),
                "missing {expected:?} from {message:?}"
            );
        }
        assert!(!message.contains("Device session: 7"));

        recovered
            .acknowledge_durable_operation_fence(&inspection.record)
            .unwrap();

        assert!(!path.exists());
        assert!(!recovered.has_durable_operation_fence());
    }

    #[test]
    fn recovered_commit_pending_fence_remains_blocked_without_quiescence_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("active-device-operation.marker");
        let operation = UnresolvedRealStart {
            runtime_generation: 7,
            attempt_sequence: 14,
            device_handle: "device-handle".to_string(),
            plan_digest: "b".repeat(64),
        };
        let record = operation.operation_fence_record();
        operation::write_initial(&path, &record).unwrap();
        operation::advance(
            &path,
            &record,
            OperationFencePhase::Dispatching,
            OperationFencePhase::CommitPending,
        )
        .unwrap();

        let mut recovered = ExecutionHandleStore::with_durable_operation_fence(path.clone());
        let inspection = recovered
            .inspect_durable_operation_fence()
            .unwrap()
            .unwrap();
        assert_eq!(inspection.status, "write_unresolved");
        assert!(!inspection.can_acknowledge);
        assert!(recovered
            .acknowledge_durable_operation_fence(&inspection.record)
            .is_err());
        assert!(path.is_file());
    }

    pub(crate) fn profile_change_blocking_stores(
        root: &Path,
    ) -> Vec<(&'static str, ExecutionHandleStore)> {
        let mut reserved = ExecutionHandleStore::default();
        reserved.reserve_start(ExecutionKind::Real).unwrap();
        let mut active = ExecutionHandleStore::default();
        active.reserve_start(ExecutionKind::Real).unwrap();
        active.bind_started(
            ExecutionKind::Real,
            "guard-sidecar".into(),
            "guard-review".into(),
            review(),
        );
        let uncertain = ExecutionHandleStore {
            unresolved_real_start: Some(UnresolvedRealStart {
                runtime_generation: 1,
                attempt_sequence: 1,
                device_handle: "guard-device".into(),
                plan_digest: "guard-plan".into(),
            }),
            ..ExecutionHandleStore::default()
        };
        let path = root.join("profile-change-operation.fence");
        fs::write(&path, b"unresolved operation").unwrap();
        let durable = ExecutionHandleStore::with_durable_operation_fence(path);
        let pending_lease = ExecutionHandleStore {
            pending_setup_location_lease: Some(SetupLocationExecutionLease {
                attempt_sequence: 1,
                device_handle: "guard-device".into(),
                session_epoch: 1,
                runtime_generation: 1,
                plan_id: "guard-plan".into(),
                plan_digest: "a".repeat(64),
            }),
            ..ExecutionHandleStore::default()
        };
        vec![
            ("reserved", reserved),
            ("active", active),
            ("uncertain", uncertain),
            ("durable", durable),
            ("pending lease", pending_lease),
        ]
    }

    pub(crate) fn profile_change_fence_snapshot(store: &ExecutionHandleStore) -> Value {
        json!({
            "reserved": store.start_reserved.map(|kind| format!("{kind:?}")),
            "active": store.active.as_ref().map(|mapping| json!({
                "handle": mapping.public_handle, "sidecar": mapping.sidecar_id,
                "review": mapping.review_handle, "kind": format!("{:?}", mapping.kind)
            })),
            "uncertain": store.unresolved_real_start.as_ref().map(|start| json!({
                "generation": start.runtime_generation, "attempt": start.attempt_sequence,
                "device": start.device_handle, "digest": start.plan_digest
            })),
            "durable": store.durable_operation_fence_active,
            "path": store.durable_operation_fence_path,
            "marker": store.durable_operation_fence_path.as_ref().map(|path| fs::read(path).unwrap()),
            "pendingLease": store.setup_location_lease(),
        })
    }

    #[cfg(not(feature = "real-execution"))]
    #[test]
    fn execution_capabilities_report_real_execution_not_compiled_without_feature() {
        let capabilities =
            ExecutionCapabilities::from_readiness(false, PlatformToolsReadiness::Ready);

        assert_eq!(
            serde_json::to_value(capabilities).unwrap(),
            json!({
                "realExecutionCompiled": false,
                "platformToolsStatus": "notApplicable",
                "executorReadiness": "notCompiled",
            })
        );
    }

    #[cfg(feature = "real-execution")]
    #[test]
    fn execution_capabilities_report_real_execution_compiled_with_feature() {
        let capabilities =
            ExecutionCapabilities::from_readiness(true, PlatformToolsReadiness::Ready);

        assert_eq!(
            serde_json::to_value(capabilities).unwrap(),
            json!({
                "realExecutionCompiled": true,
                "platformToolsStatus": "ready",
                "executorReadiness": "ready",
            })
        );
    }

    #[test]
    fn execution_capabilities_serialize_as_the_exact_frontend_contract() {
        let capabilities =
            ExecutionCapabilities::from_readiness(true, PlatformToolsReadiness::Ready);
        let serialized = serde_json::to_value(capabilities).unwrap();

        assert_eq!(
            serialized,
            json!({
                "realExecutionCompiled": true,
                "platformToolsStatus": "ready",
                "executorReadiness": "ready",
            })
        );
        assert!(serialized.get("enabled").is_none());
        let serialized = serialized.to_string();
        for protected in [
            "/Users/fixture/platform-tools/adb",
            "sensitive fixture process details",
            "Android Debug Bridge version",
        ] {
            assert!(!serialized.contains(protected));
        }
    }

    #[test]
    fn execution_capabilities_derive_blocked_and_unknown_only_from_rust_readiness() {
        assert_eq!(
            ExecutionCapabilities::from_readiness(true, PlatformToolsReadiness::NotFound)
                .executor_readiness,
            ExecutorReadiness::Blocked
        );
        assert_eq!(
            ExecutionCapabilities::from_readiness(true, PlatformToolsReadiness::Invalid)
                .executor_readiness,
            ExecutorReadiness::Blocked
        );
        assert_eq!(
            ExecutionCapabilities::from_readiness(true, PlatformToolsReadiness::CheckFailed)
                .executor_readiness,
            ExecutorReadiness::Unknown
        );
    }

    #[test]
    fn readiness_snapshot_requires_matching_adb_and_runtime_generations() {
        let generations = ReadinessGenerations {
            adb_revision: 12,
            runtime_generation: 8,
        };

        assert!(generations.matches(12, 8));
        assert!(!generations.matches(13, 8));
        assert!(!generations.matches(12, 9));
    }

    #[test]
    fn review_requires_root_uses_shared_classifier_for_root_dependent_work() {
        let mut review = review();
        assert!(!review_requires_root(&review));
        review.response["plan"]["runtime_capabilities"] = json!({ "root_shell": true });
        assert!(
            !review_requires_root(&review),
            "capability availability alone must not retain root authority"
        );

        review.response["plan"]["steps"] = json!([{
            "id": "recipe.one/extract",
            "recipe_ref": "recipe.one",
            "type": "extract_archive",
            "name": "Extract",
            "note": "Extract",
            "dependencies": [],
            "constraints": { "capabilities": [], "conflicts_with": [] },
            "params": {
                "extract_on": { "value": "device" },
                "dest": { "value": "/data/data/com.example.app/extracted" }
            },
            "skip_if": [],
            "verify": []
        }]);
        assert!(review_requires_root(&review));

        let context = crate::device_observation::QualificationContextKey::new(
            "device_one",
            1,
            1,
            2,
            2,
            "input-bound-root",
        );
        review.qualification_context = Some(context.clone());
        let current = crate::device_observation::test_current_qualification(
            DeviceQualificationState::Supported,
            Some(context),
        );
        assert!(validate_final_qualification(&review, &current, false)
            .unwrap_err()
            .contains("root_qualification_required"));

        review.response["plan"]["steps"][0]["params"]["dest"] =
            json!({ "value": "/sdcard/EmuChef/extracted" });
        assert!(!review_requires_root(&review));
        assert!(validate_final_qualification(&review, &current, false).is_ok());

        review.response["plan"]["steps"] = json!([{
            "id": "recipe.one/copy",
            "recipe_ref": "recipe.one",
            "type": "copy_files",
            "name": "Copy",
            "note": "Copy",
            "dependencies": [],
            "constraints": { "capabilities": [], "conflicts_with": [] },
            "params": {
                "source": { "value": "/sdcard/EmuChef/source" },
                "dest": { "value": "/data/data/com.example.app/files" }
            },
            "skip_if": [],
            "verify": []
        }]);
        assert!(review_requires_root(&review));
    }

    fn review() -> ReviewedPlanSnapshot {
        let plan = json!({
            "kind": "execution_plan",
            "id": "plan.one",
            "recipes": [{ "id": "recipe.one", "name": "Recipe One", "description": "Safe description" }],
            "steps": [],
            "target_device": { "serial": "sensitive-serial", "manufacturer": "AYANEO", "model": "Pocket S", "android_api_level": 33 },
        });
        ReviewedPlanSnapshot {
            response: json!({
                "plan": plan,
                "review": { "canExecute": true }
            }),
            target: json!({ "serial": "sensitive-serial", "manufacturer": "AYANEO", "model": "Pocket S", "androidApiLevel": 33 }),
            catalog_identity: json!({
                "sourceKind": "bundled", "sourceId": "catalog", "version": "1",
                "contentDigest": { "algorithm": "sha256", "value": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" }
            }),
            plan_digest: canonical_json_digest(&plan).unwrap(),
            device_handle: "device_one".to_string(),
            qualification_context: None,
            platform_tools_identity: None,
            restricted_execution: None,
            configuration_backup_waiver: None,
            configuration_backup_enabled: true,
            created: Instant::now(),
            last_access: Instant::now(),
        }
    }

    fn retroarch_configuration_review() -> ReviewedPlanSnapshot {
        let mut reviewed = review();
        let recipe_id = "app.retroarch.configure";
        let package_id = "com.retroarch.aarch64";
        let plan = json!({
            "kind": "execution_plan",
            "id": "plan.retroarch-config",
            "source": {
                "device_profile_ref": "konkr.pocket_advance",
                "selected_recipe_refs": [recipe_id],
                "catalog": {"sourceId": "fixture-catalog"}
            },
            "resolved_inputs": [{
                "key": "app.retroarch.configure/retroarch_cfg_source",
                "recipeId": recipe_id,
                "inputId": "retroarch_cfg_source",
                "type": "enum",
                "value": "uploaded",
                "source": "explicit",
                "label": "Configuration source",
                "required": true,
                "sensitive": false
            }],
            "apps": [{"id": "retroarch", "package_id": package_id}],
            "steps": [{
                "id": "app.retroarch.configure/seed_retroarch_cfg",
                "recipe_ref": recipe_id,
                "app_id": "retroarch",
                "type": "copy_files",
                "params": {
                    "source": {"Literal": {"value": {
                        "type": "configuration_artifact",
                        "sourceIdentity": {"recipeId": recipe_id, "kind": "uploaded"},
                        "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                        "absencePrecondition": {"status": "confirmed_absent"},
                        "backupMode": "disabled",
                        "backupWaiverDigest": null,
                        "targetIdentity": {
                            "appId": "retroarch",
                            "packageId": package_id,
                            "targetId": "config",
                            "androidUserId": 0,
                            "target": {
                                "kind": "file",
                                "location": "external_app_data",
                                "path": "files/retroarch.cfg"
                            }
                        }
                    }}},
                    "dest": {"Literal": {"value": {"app_target": "config"}}},
                    "copy_policy": {"Literal": {"value": "create_only"}}
                }
            }]
        });
        reviewed.response["plan"] = plan.clone();
        reviewed.plan_digest = canonical_json_digest(&plan).unwrap();
        reviewed.qualification_context = Some(crate::device_observation::QualificationContextKey {
            device_handle: reviewed.device_handle.clone(),
            session_epoch: 4,
            runtime_generation: 7,
            platform_tools_revision: 2,
            qualification_revision: 9,
            capability_fingerprint: "capability-fingerprint".to_string(),
        });
        reviewed
    }

    #[test]
    fn native_configuration_write_intent_binds_confirmed_operation_and_session() {
        let reviewed = retroarch_configuration_review();
        let create = native_configuration_write_intent("review-native", &reviewed, 7, 4)
            .unwrap()
            .expect("the exact RetroArch config target requires native confirmation");
        assert_eq!(
            create.operation,
            crate::retroarch_config_write_policy::RetroArchConfigurationOperation::Create
        );
        assert_eq!(create.device_serial, "sensitive-serial");
        assert_eq!(create.session_epoch, 4);
        assert_eq!(create.target_identity["targetId"], "config");
        let message = create.confirmation_message();
        for expected in [
            "Create",
            "sensitive-serial",
            "Device session: 4",
            "konkr.pocket_advance",
            "/storage/emulated/0/Android/data/com.retroarch.aarch64/files/retroarch.cfg",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "confirmed_absent",
            "disabled",
            "RetroArch may be stopped if it is running",
            "Stopping it may discard unsaved application state",
            "checking that the target is absent",
            "Create has no original configuration file to back up",
        ] {
            assert!(
                message.contains(expected),
                "missing {expected:?} from {message:?}"
            );
        }
        let claim = create.clone().authorize().into_claim();
        assert_eq!(claim["purpose"], "retroarch_configuration_write");
        assert_eq!(claim["operation"], "create");
        assert_eq!(claim["reviewHandle"], "review-native");
        assert_eq!(claim["planDigest"], reviewed.plan_digest);
        assert_eq!(claim["nonce"].as_str().unwrap().len(), 32);

        let mut replace_review = reviewed.clone();
        replace_review.response["plan"]["steps"][0]["params"]["copy_policy"]["Literal"]["value"] =
            json!("replace");
        let artifact = &mut replace_review.response["plan"]["steps"][0]["params"]["source"]
            ["Literal"]["value"];
        artifact["absencePrecondition"] = Value::Null;
        artifact["originalFilePrecondition"] = json!({
            "status": "confirmed_existing",
            "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        });
        artifact["backupMode"] = json!("verified");
        replace_review.plan_digest =
            canonical_json_digest(&replace_review.response["plan"]).unwrap();
        let replace = native_configuration_write_intent("review-native", &replace_review, 7, 4)
            .unwrap()
            .expect("Replace also requires native confirmation");
        assert_eq!(
            replace.operation,
            crate::retroarch_config_write_policy::RetroArchConfigurationOperation::Replace
        );
        assert_eq!(replace.backup_mode, "verified");
        assert_eq!(
            replace.original_file_precondition["status"],
            "confirmed_existing"
        );
        let replace_message = replace.confirmation_message();
        for expected in [
            "Replace",
            "RetroArch may be stopped if it is running",
            "Stopping it may discard unsaved application state",
            "overwrites the entire configuration, including custom settings and comments",
            "non-atomic; interruption may leave partial contents",
            "A verified private backup is created before replacement and remains available for manual recovery",
        ] {
            assert!(
                replace_message.contains(expected),
                "missing {expected:?} from {replace_message:?}"
            );
        }

        let mut persistent_opt_out = replace_review.clone();
        persistent_opt_out.configuration_backup_enabled = false;
        persistent_opt_out.response["plan"]["steps"][0]["params"]["source"]["Literal"]["value"]
            ["backupMode"] = json!("disabled");
        persistent_opt_out.plan_digest =
            canonical_json_digest(&persistent_opt_out.response["plan"]).unwrap();
        let opted_out =
            native_configuration_write_intent("review-native", &persistent_opt_out, 7, 4)
                .unwrap()
                .unwrap();
        assert!(opted_out
            .confirmation_message()
            .contains("No verified private backup will be available for this replacement; recovery may not be possible."));

        assert_ne!(create, replace);
        assert!(native_configuration_write_intent("review-native", &reviewed, 7, 5).is_err());
    }

    #[test]
    fn native_configuration_write_intent_requires_a_matching_backup_waiver() {
        let mut reviewed = retroarch_configuration_review();
        reviewed.response["plan"]["steps"][0]["params"]["copy_policy"]["Literal"]["value"] =
            json!("replace");
        let artifact =
            &mut reviewed.response["plan"]["steps"][0]["params"]["source"]["Literal"]["value"];
        artifact["absencePrecondition"] = Value::Null;
        artifact["originalFilePrecondition"] = json!({
            "status": "confirmed_existing",
            "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        });
        artifact["backupMode"] = json!("verified");
        reviewed.plan_digest = canonical_json_digest(&reviewed.response["plan"]).unwrap();
        let verified = native_configuration_write_intent("review-native", &reviewed, 7, 4)
            .unwrap()
            .unwrap();

        let digest = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let mut waived = reviewed.clone();
        let artifact =
            &mut waived.response["plan"]["steps"][0]["params"]["source"]["Literal"]["value"];
        artifact["backupMode"] = json!("waived");
        artifact["backupWaiverDigest"] = json!(digest);
        waived.plan_digest = canonical_json_digest(&waived.response["plan"]).unwrap();
        assert!(native_configuration_write_intent("review-native", &waived, 7, 4).is_err());

        waived.configuration_backup_waiver = Some(crate::handles::ConfigurationBackupWaiver {
            digest: digest.to_string(),
            waiver_nonce: "waiver-nonce".to_string(),
            failure_execution_handle: "failed-execution".to_string(),
            failure_operation_id: "failed-operation".to_string(),
            failure_report_digest:
                "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd".to_string(),
            original_review_handle: "failed-review".to_string(),
            original_plan_digest:
                "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff".to_string(),
            device_handle: verified.device_handle.clone(),
            device_serial: verified.device_serial.clone(),
            session_epoch: verified.session_epoch,
            runtime_generation: verified.runtime_generation,
            qualification_context_digest: verified.qualification_context_digest.clone(),
            profile_id: verified.profile_id.clone(),
            target_identity: verified.target_identity.clone(),
            destination: verified.destination.clone(),
            source_sha256: verified.source_sha256.clone(),
            original_file_precondition: verified.original_file_precondition.clone(),
            created: Instant::now(),
        });
        let intent = native_configuration_write_intent("review-native", &waived, 7, 4)
            .unwrap()
            .unwrap();
        assert_eq!(intent.backup_mode, "waived");
        assert_eq!(intent.backup_waiver_digest.as_deref(), Some(digest));
        assert!(intent
            .confirmation_message()
            .contains("Backup failure operation: failed-operation"));
        assert!(intent
            .confirmation_message()
            .contains("No verified private backup will be available for this replacement; recovery may not be possible."));

        waived.response["plan"]["steps"][0]["params"]["source"]["Literal"]["value"]["sha256"] =
            json!("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee");
        waived.plan_digest = canonical_json_digest(&waived.response["plan"]).unwrap();
        assert!(native_configuration_write_intent("review-native", &waived, 7, 4).is_err());
    }

    #[test]
    fn consumed_backup_waiver_cannot_be_reused_after_store_reset() {
        let digest = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let mut store = ExecutionHandleStore::default();
        assert!(store.consume_configuration_backup_waiver(digest).is_ok());
        assert!(store.consume_configuration_backup_waiver(digest).is_err());
        store.reset();
        assert!(store.consume_configuration_backup_waiver(digest).is_err());
    }

    #[test]
    fn final_qualification_gate_rejects_unsupported_and_incomplete_profiles() {
        let review = review();
        let unsupported = crate::device_observation::test_current_qualification(
            DeviceQualificationState::Unsupported,
            None,
        );
        assert!(validate_final_qualification(&review, &unsupported, false)
            .unwrap_err()
            .contains("device_qualification_unsupported"));
        let incomplete = crate::device_observation::test_current_qualification(
            DeviceQualificationState::InsufficientlyQualified,
            None,
        );
        assert!(validate_final_qualification(&review, &incomplete, false)
            .unwrap_err()
            .contains("device_qualification_incomplete"));
    }

    #[test]
    fn final_qualification_gate_allows_only_matching_supported_context() {
        let context = crate::device_observation::QualificationContextKey::new(
            "device_one",
            1,
            1,
            2,
            2,
            "fingerprint",
        );
        let mut review = review();
        review.qualification_context = Some(context.clone());
        let current = crate::device_observation::test_current_qualification(
            DeviceQualificationState::Supported,
            Some(context),
        );
        assert!(validate_final_qualification(&review, &current, false).is_ok());

        review.response["plan"]["runtime_capabilities"] = json!({
            "root_shell": true,
            "app_data_write": true,
        });
        review.response["plan"]["steps"] = json!([{
            "id": "recipe.one/root-check",
            "recipe_ref": "recipe.one",
            "type": "wait",
            "name": "Root check",
            "note": "Root check",
            "dependencies": [],
            "constraints": { "capabilities": [], "conflicts_with": [] },
            "params": { "duration_ms": { "value": 1 } },
            "skip_if": [{
                "type": "path_exists",
                "params": { "path": "/data/data/com.example/root" }
            }],
            "verify": []
        }]);
        assert!(validate_final_qualification(&review, &current, false)
            .unwrap_err()
            .contains("root_qualification_required"));
    }

    #[test]
    fn store_is_bounded_and_handles_are_never_reused() {
        let mut store = ExecutionHandleStore::default();
        store.reserve_start(ExecutionKind::Simulated).unwrap();
        let first = store.bind_started(
            ExecutionKind::Simulated,
            "sidecar-1".into(),
            "review-1".into(),
            review(),
        );
        assert!(store.reserve_start(ExecutionKind::Real).is_err());
        store.mark_terminal(ExecutionKind::Simulated, &first.public_handle);
        store.reserve_start(ExecutionKind::Real).unwrap();
        let second = store.bind_started(
            ExecutionKind::Real,
            "sidecar-2".into(),
            "review-2".into(),
            review(),
        );
        assert_ne!(first.public_handle, second.public_handle);
        store.mark_terminal(ExecutionKind::Real, &second.public_handle);
        assert!(store
            .mapping(
                ExecutionKind::Simulated,
                &first.public_handle,
                "unavailable"
            )
            .unwrap_err()
            .contains("execution_unavailable"));
        assert_eq!(
            store
                .mapping(ExecutionKind::Real, &second.public_handle, "unavailable")
                .unwrap()
                .sidecar_id,
            "sidecar-2"
        );
    }

    #[test]
    fn failed_start_reservation_can_always_be_released() {
        let mut store = ExecutionHandleStore::default();
        store.reserve_start(ExecutionKind::Simulated).unwrap();
        store.release_start();
        store.reserve_start(ExecutionKind::Real).unwrap();
    }

    #[test]
    fn setup_location_attempt_sequence_survives_execution_store_reset() {
        let mut store = ExecutionHandleStore::default();
        assert_eq!(store.issue_setup_location_attempt_sequence().unwrap(), 1);
        store.reset();
        assert_eq!(store.issue_setup_location_attempt_sequence().unwrap(), 2);
    }

    #[test]
    fn unresolved_real_start_survives_reset_until_matching_operation_is_resolved() {
        let mut store = ExecutionHandleStore::default();
        let operation = UnresolvedRealStart {
            runtime_generation: 7,
            attempt_sequence: 3,
            device_handle: "device-test".to_string(),
            plan_digest: "a".repeat(64),
        };
        store
            .retain_unresolved_real_start(operation.clone())
            .unwrap();

        assert!(store.has_in_flight());
        assert!(store.real_in_flight());
        assert!(store.reserve_start(ExecutionKind::Real).is_err());

        store.reset();

        assert!(store.has_in_flight());
        assert!(store.reserve_start(ExecutionKind::Real).is_err());
        let mut stale_operation = operation.clone();
        stale_operation.runtime_generation = 8;
        assert!(!store.clear_unresolved_real_start(&stale_operation));
        assert!(store.clear_unresolved_real_start(&operation));
        assert!(!store.has_in_flight());
        store.reserve_start(ExecutionKind::Real).unwrap();
    }

    #[test]
    fn known_pre_start_rejection_clears_its_matching_durable_fence() {
        let temp = tempfile::tempdir().unwrap();
        let fence_path = temp.path().join("unresolved-device-operation.marker");
        let operation = UnresolvedRealStart {
            runtime_generation: 7,
            attempt_sequence: 6,
            device_handle: "device-test".to_string(),
            plan_digest: "d".repeat(64),
        };
        let mut store = ExecutionHandleStore::with_durable_operation_fence(fence_path.clone());
        store.reserve_start(ExecutionKind::Real).unwrap();
        store
            .retain_unresolved_real_start(operation.clone())
            .unwrap();

        assert!(fence_path.is_file());
        assert!(store.release_unrequested_real_start(&operation).unwrap());
        assert!(!fence_path.exists());
        assert!(!store.has_in_flight());
        store.reserve_start(ExecutionKind::Real).unwrap();
    }

    #[test]
    fn unresolved_real_start_fence_survives_store_reconstruction() {
        let temp = tempfile::tempdir().unwrap();
        let fence_path = temp.path().join("unresolved-device-operation.marker");
        let operation = UnresolvedRealStart {
            runtime_generation: 7,
            attempt_sequence: 4,
            device_handle: "device-test".to_string(),
            plan_digest: "b".repeat(64),
        };
        let mut store = ExecutionHandleStore::with_durable_operation_fence(fence_path.clone());
        store.reserve_start(ExecutionKind::Real).unwrap();
        store.retain_unresolved_real_start(operation).unwrap();

        assert!(fence_path.is_file());

        let mut recovered = ExecutionHandleStore::with_durable_operation_fence(fence_path);
        assert!(recovered.has_in_flight());
        assert!(recovered.reserve_start(ExecutionKind::Real).is_err());
    }

    #[test]
    fn confirmed_host_cleanup_alone_does_not_allow_reset_of_uncertain_real_start() {
        let temp = tempfile::tempdir().unwrap();
        let fence_path = temp.path().join("unresolved-device-operation.marker");
        let mut executions = ExecutionHandleStore::with_durable_operation_fence(fence_path.clone());
        executions.reserve_start(ExecutionKind::Real).unwrap();
        executions
            .retain_unresolved_real_start(UnresolvedRealStart {
                runtime_generation: 7,
                attempt_sequence: 5,
                device_handle: "device-test".to_string(),
                plan_digest: "c".repeat(64),
            })
            .unwrap();

        assert!(fence_path.is_file());
        assert!(!runtime_loss_allows_execution_reset(true, &executions));
        assert!(!runtime_loss_allows_execution_reset(false, &executions));
        assert!(executions.has_durable_operation_fence());
        assert!(executions.reserve_start(ExecutionKind::Real).is_err());
    }

    #[test]
    fn confirmed_terminal_report_clears_durable_operation_fence() {
        let temp = tempfile::tempdir().unwrap();
        let fence_path = temp.path().join("unresolved-device-operation.marker");
        let mut store = ExecutionHandleStore::with_durable_operation_fence(fence_path.clone());
        store.reserve_start(ExecutionKind::Real).unwrap();
        let operation = UnresolvedRealStart {
            runtime_generation: 7,
            attempt_sequence: 5,
            device_handle: "device-test".to_string(),
            plan_digest: "c".repeat(64),
        };
        store
            .retain_unresolved_real_start(operation.clone())
            .unwrap();
        let mapping = store.bind_started(
            ExecutionKind::Real,
            "sidecar-terminal".to_string(),
            "review-terminal".to_string(),
            review(),
        );
        assert!(store.clear_unresolved_real_start(&operation));

        assert!(store.mark_terminal_with_report(
            ExecutionKind::Real,
            &mapping.public_handle,
            json!({ "status": "failed", "errors": [] }),
            json!({}),
        ));

        assert!(!fence_path.exists());
        let mut recovered = ExecutionHandleStore::with_durable_operation_fence(fence_path);
        assert!(!recovered.has_in_flight());
        recovered.reserve_start(ExecutionKind::Real).unwrap();
    }

    #[test]
    fn uncertain_terminal_report_keeps_durable_operation_fence() {
        let temp = tempfile::tempdir().unwrap();
        let fence_path = temp.path().join("unresolved-device-operation.marker");
        let mut store = ExecutionHandleStore::with_durable_operation_fence(fence_path.clone());
        store.reserve_start(ExecutionKind::Real).unwrap();
        let operation = UnresolvedRealStart {
            runtime_generation: 7,
            attempt_sequence: 6,
            device_handle: "device-test".to_string(),
            plan_digest: "d".repeat(64),
        };
        store
            .retain_unresolved_real_start(operation.clone())
            .unwrap();
        let mapping = store.bind_started(
            ExecutionKind::Real,
            "sidecar-uncertain".to_string(),
            "review-uncertain".to_string(),
            review(),
        );
        assert!(store.clear_unresolved_real_start(&operation));

        assert!(store.mark_terminal_with_report(
            ExecutionKind::Real,
            &mapping.public_handle,
            json!({
                "errors": [
                    { "code": "execution_operation_uncertain" },
                    { "code": "operation_timed_out" }
                ]
            }),
            json!({}),
        ));

        assert!(fence_path.is_file());
        let mut recovered = ExecutionHandleStore::with_durable_operation_fence(fence_path);
        assert!(recovered.has_in_flight());
        assert!(recovered.reserve_start(ExecutionKind::Real).is_err());
    }

    #[test]
    fn confirmed_real_terminal_releases_the_execution_slot() {
        let mut store = ExecutionHandleStore::default();
        store.reserve_start(ExecutionKind::Real).unwrap();
        let operation = UnresolvedRealStart {
            runtime_generation: 7,
            attempt_sequence: 1,
            device_handle: "device-test".to_string(),
            plan_digest: "a".repeat(64),
        };
        store
            .retain_unresolved_real_start(operation.clone())
            .unwrap();
        let mapping = store.bind_started(
            ExecutionKind::Real,
            "sidecar-1".into(),
            "review-1".into(),
            review(),
        );

        assert!(store.clear_unresolved_real_start(&operation));
        assert!(store.real_in_flight());
        store.mark_terminal(ExecutionKind::Real, &mapping.public_handle);
        assert!(!store.has_in_flight());
        assert!(!store.real_in_flight());
    }

    #[test]
    fn setup_location_review_lease_rejects_prior_session_with_same_volume_identity() {
        let mut review = review();
        let plan = review.response.get_mut("plan").expect("reviewed plan");
        plan["copyCommitSnapshots"] = json!([{
            "setupLocationBinding": {
                "sessionEpoch": 4,
                "volumeIdentity": "stable-volume-identity",
                "volumeContinuity": "prior-session-continuity"
            }
        }]);
        review.plan_digest = canonical_json_digest(plan).expect("updated reviewed plan digest");

        let error = setup_location_lease_for_review(&review, 5, 1, 1)
            .expect_err("a prior reviewed destination cannot survive a reconnect");
        assert!(
            error.contains("setup_location_session_stale"),
            "error was {error}"
        );
    }

    #[test]
    fn setup_location_review_lease_reads_native_plan_snapshot_field() {
        let (handles, _root, original_review_handle) = prepared_real_review(false);
        let (review_handle, session_epoch) =
            add_setup_location_binding(&handles, &original_review_handle);
        let review = handles
            .lock()
            .unwrap()
            .review(&review_handle)
            .unwrap()
            .clone();

        let lease = setup_location_lease_for_review(&review, session_epoch, 1, 8)
            .expect("native plan snapshot field should be valid")
            .expect("native plan snapshot should issue a Setup Location lease");

        assert_eq!(lease.session_epoch, session_epoch);
        assert_eq!(lease.runtime_generation, 1);
    }

    #[test]
    fn setup_location_review_lease_rejects_ambiguous_snapshot_field_aliases() {
        let (handles, _root, original_review_handle) = prepared_real_review(false);
        let (review_handle, session_epoch) =
            add_setup_location_binding(&handles, &original_review_handle);
        let mut review = handles
            .lock()
            .unwrap()
            .review(&review_handle)
            .unwrap()
            .clone();
        let plan = review.response.get_mut("plan").unwrap();
        plan["copyCommitSnapshots"] = json!([]);
        review.plan_digest = canonical_json_digest(plan).unwrap();

        let error = setup_location_lease_for_review(&review, session_epoch, 1, 8)
            .expect_err("both snapshot field aliases must not be accepted together");

        assert!(error.contains("review_stale"), "error was {error}");
    }

    #[test]
    fn setup_location_review_lease_rejects_malformed_snapshot_field() {
        let (handles, _root, original_review_handle) = prepared_real_review(false);
        let (review_handle, session_epoch) =
            add_setup_location_binding(&handles, &original_review_handle);
        let mut review = handles
            .lock()
            .unwrap()
            .review(&review_handle)
            .unwrap()
            .clone();
        let plan = review.response.get_mut("plan").unwrap();
        plan["copy_commit_snapshots"] = json!({});
        review.plan_digest = canonical_json_digest(plan).unwrap();

        let error = setup_location_lease_for_review(&review, session_epoch, 1, 8)
            .expect_err("malformed snapshots must not hide a Setup Location binding");

        assert!(error.contains("review_stale"), "error was {error}");
    }

    #[test]
    fn setup_location_review_lease_rejects_a_different_device_handle() {
        let (executions, _handles, _root, public_handle, _) = active_setup_location_execution();
        let mapping = executions
            .mapping(
                ExecutionKind::Real,
                &public_handle,
                REAL_EXECUTION_UNAVAILABLE,
            )
            .unwrap();
        let mut review = mapping.review.clone();
        let session_epoch = review
            .qualification_context
            .as_ref()
            .expect("Setup Location review carries its qualified session")
            .session_epoch;
        review.device_handle = "another-device".to_string();

        let error = setup_location_lease_for_review(&review, session_epoch, 1, 8)
            .expect_err("Tauri must not issue a lease for a different device session");

        assert!(error.contains("setup_location_session_stale"), "{error}");
    }

    #[test]
    fn failed_setup_location_start_retires_only_its_attempt() {
        let lease = SetupLocationExecutionLease {
            attempt_sequence: 3,
            device_handle: "device-test".to_string(),
            session_epoch: 4,
            runtime_generation: 7,
            plan_id: "plan-test".to_string(),
            plan_digest: "a".repeat(64),
        };
        let runtime = ScriptedRuntime {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(vec![Ok(json!({ "retired": true }))]),
        };
        retire_setup_location_lease_attempt_with_runtime(&runtime, &lease)
            .expect("failed start should retire only its attempt");
        let requests = runtime.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "retireSetupLocationLeaseAttempt");
        assert_eq!(
            requests[0].1,
            serde_json::to_value(lease).expect("lease should serialize")
        );
    }

    #[test]
    fn failed_setup_location_start_keeps_lease_when_revocation_is_unconfirmed() {
        let (handles, root, original_review_handle) = prepared_real_review(false);
        let (review_handle, session_epoch) =
            add_setup_location_binding(&handles, &original_review_handle);
        let runtime = ScriptedRuntime {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(vec![
                Ok(supported_inventory("transport-1")),
                Ok(target_facts()),
                Ok(supported_qualification()),
                Err(json!({ "code": "runtime_session_lost" }).to_string()),
            ]),
        };
        let platform_tools = PlatformToolsSnapshot {
            adb_path: "/trusted/adb",
            runtime_generation: 1,
            platform_tools_revision: 2,
        };
        let mut executions = ExecutionHandleStore::default();
        executions.reserve_start(ExecutionKind::Real).unwrap();

        let error = start_real_execution_inner_with_runtime(
            &review_handle,
            None,
            &handles,
            &root,
            &mut executions,
            &runtime,
            &platform_tools,
        )
        .unwrap_err();

        assert!(!error.is_empty(), "a failed start returns an error");
        let requests = runtime.requests.lock().unwrap();
        let (_, payload) = requests
            .iter()
            .find(|(request_type, _)| request_type == "startExecution")
            .unwrap_or_else(|| panic!("start request missing after {error}: {requests:?}"));
        assert_eq!(payload["setupLocationLease"]["sessionEpoch"], session_epoch);
        drop(requests);
        assert!(
            executions.setup_location_lease().is_some(),
            "a lost start response cannot discard the lease needed for revocation"
        );
        assert_eq!(executions.start_reserved, Some(ExecutionKind::Real));

        executions.release_start();

        assert!(
            executions.setup_location_lease().is_some(),
            "public failed-start cleanup must retain an unrevoked lease"
        );
        assert_eq!(
            executions.start_reserved,
            Some(ExecutionKind::Real),
            "later starts remain gated until lease revocation is confirmed"
        );
        assert!(
            executions.reserve_start(ExecutionKind::Real).is_err(),
            "a later start cannot reserve while lease revocation is unresolved"
        );
    }

    #[test]
    fn runtime_loss_does_not_clear_a_setup_location_lease_after_sidecar_cleanup() {
        let (executions, handles, root, public_handle, lease) = active_setup_location_execution();
        let (_temp, app) = test_app(Mutex::new(executions), handles, root);
        let state = app.state::<AppState>();
        assert!(state.sidecar.runtime_process_cleanup_confirmed());

        let error = recover_from_real_execution_loss(
            &state,
            &public_handle,
            &safe_error("runtime_session_lost", "the runtime session is gone"),
        )
        .expect_err("sidecar cleanup does not prove the Setup Location mutation is idle");

        assert!(error.contains("runtime_session_lost"), "{error}");
        let executions = state.executions.lock().unwrap();
        assert_eq!(executions.setup_location_lease(), Some(lease));
        assert!(executions
            .mapping(
                ExecutionKind::Real,
                &public_handle,
                REAL_EXECUTION_UNAVAILABLE,
            )
            .is_ok());
    }

    #[test]
    fn uncertain_terminal_report_keeps_setup_location_lease_and_blocks_new_start() {
        let (mut executions, _handles, _root, public_handle, lease) =
            active_setup_location_execution();

        assert!(executions.mark_terminal_with_report(
            ExecutionKind::Real,
            &public_handle,
            json!({
                "recipes": [{
                    "steps": [{
                        "outputs": {
                            "copy_commit_report": {
                                "value": { "outcome": "uncertain" }
                            }
                        }
                    }]
                }]
            }),
            json!({ "status": "failed" }),
        ));

        assert_eq!(executions.setup_location_lease(), Some(lease));
        assert!(executions.reserve_start(ExecutionKind::Real).is_err());
    }

    #[test]
    fn terminal_identity_invalidation_waits_for_setup_location_revocation_acknowledgement() {
        let (executions, handles, root, public_handle, lease) = active_setup_location_execution();
        let (_temp, app) = test_app(Mutex::new(executions), handles, root);
        let state = app.state::<AppState>();
        let mapping = state
            .executions
            .lock()
            .unwrap()
            .mapping(
                ExecutionKind::Real,
                &public_handle,
                REAL_EXECUTION_UNAVAILABLE,
            )
            .unwrap()
            .clone();
        let initial_epoch = state
            .handles
            .lock()
            .unwrap()
            .device_session_epoch(&lease.device_handle)
            .expect("the setup location device session is retained");
        let report = json!({
            "executionId": "sidecar-setup-location",
            "status": "failed",
            "errors": [{ "code": "device_identity_changed" }],
            "recipes": [{
                "steps": [{
                    "outputs": {
                        "copy_commit_report": {
                            "value": { "outcome": "uncertain" }
                        }
                    }
                }]
            }]
        });

        let unconfirmed = retain_terminal_real_execution_with_lease_revoker(
            &state,
            &mapping,
            &report,
            "failed",
            "2026-11-05T00:00:00Z",
            |_| Err(runtime_session_lost_error()),
        );

        assert!(unconfirmed.is_err());
        assert_eq!(
            state
                .handles
                .lock()
                .unwrap()
                .device_session_epoch(&lease.device_handle),
            Some(initial_epoch),
            "an unconfirmed revocation must not advance the device session epoch"
        );
        let executions = state.executions.lock().unwrap();
        assert_eq!(executions.setup_location_lease(), Some(lease.clone()));
        assert!(!executions.terminal_retained(ExecutionKind::Real, &public_handle));
        drop(executions);

        let retained = retain_terminal_real_execution_with_lease_revoker(
            &state,
            &mapping,
            &report,
            "failed",
            "2026-11-05T00:00:01Z",
            |revoked| {
                assert_eq!(revoked, &lease);
                Ok(())
            },
        )
        .expect("confirmed lease revocation permits identity invalidation")
        .expect("the terminal report is retained once");

        assert!(matches!(
            retained,
            RealExecutionMonitorEvent::Terminal { .. }
        ));
        state
            .handles
            .lock()
            .unwrap()
            .update_devices(&supported_inventory("transport-1"))
            .expect("the invalidated device is reconciled as a new session");
        assert!(state
            .handles
            .lock()
            .unwrap()
            .device_session_epoch(&lease.device_handle)
            .is_some_and(|epoch| epoch > initial_epoch));
        assert_eq!(
            state.executions.lock().unwrap().setup_location_lease(),
            None
        );
    }

    #[test]
    fn resolved_terminal_report_releases_setup_location_lease() {
        let (mut executions, _handles, _root, public_handle, _) = active_setup_location_execution();
        assert!(executions.mark_terminal_with_report(
            ExecutionKind::Real,
            &public_handle,
            json!({
            "status": "succeeded",
                "recipes": [{
                    "steps": [{
                        "outputs": {
                            "copy_commit_report": {
                                "value": { "outcome": "succeeded" }
                            }
                        }
                    }]
                }]
            }),
            json!({ "status": "succeeded" }),
        ));
        assert_eq!(executions.setup_location_lease(), None);
        assert!(executions.reserve_start(ExecutionKind::Real).is_ok());
    }

    #[test]
    fn unknown_execution_does_not_discard_a_setup_location_lease_without_revocation() {
        let (executions, handles, root, public_handle, lease) = active_setup_location_execution();
        let (_temp, app) = test_app(Mutex::new(executions), handles, root);
        let state = app.state::<AppState>();
        state
            .sidecar
            .set_test_runtime_session_lost_with_uncertain_cleanup();

        let error = recover_from_real_execution_loss(
            &state,
            &public_handle,
            &safe_error("unknown_execution", "the execution is unavailable"),
        )
        .expect_err("a missing execution mapping cannot stand in for lease revocation");

        assert!(error.contains("runtime_session_lost"), "{error}");
        let executions = state.executions.lock().unwrap();
        assert_eq!(executions.setup_location_lease(), Some(lease));
        assert!(executions
            .mapping(
                ExecutionKind::Real,
                &public_handle,
                REAL_EXECUTION_UNAVAILABLE,
            )
            .is_ok());
    }

    fn app_less_launch_review() -> ReviewedPlanSnapshot {
        let mut reviewed = review();
        reviewed.response["plan"]["steps"] = json!([{
            "id": "recipe.one/launch",
            "recipe_ref": "recipe.one",
            "type": "launch_app",
            "name": "Launch app",
            "note": "Launch configured app",
            "params": {
                "package_name": { "value": "com.example.app" },
                "activity": { "value": ".MainActivity" }
            }
        }]);
        reviewed
    }

    fn launch_review() -> ReviewedPlanSnapshot {
        let mut reviewed = app_less_launch_review();
        reviewed.response["plan"]["apps"] = json!([{
            "id": "example-app",
            "name": "Example App",
            "package_id": "com.example.app",
            "launcher_activity": "com.example.app.MainActivity"
        }]);
        reviewed.response["plan"]["steps"][0]["app_id"] = json!("example-app");
        reviewed.response["plan"]["steps"][0]["params"]["activity"]["value"] =
            json!("com.example.app.MainActivity");
        reviewed
    }

    fn eligible_launch_report(status: &str) -> Value {
        json!({
            "simulated": false,
            "status": status,
            "recipes": [{
                "recipeId": "recipe.one",
                "name": "Recipe One",
                "status": status,
                "steps": [{
                    "stepId": "recipe.one/launch",
                    "status": "succeeded"
                }]
            }]
        })
    }

    #[test]
    fn app_less_reviewed_launch_does_not_create_or_retain_launch_action() {
        let mut store = ExecutionHandleStore::default();
        store.reserve_start(ExecutionKind::Real).unwrap();
        let mapping = store.bind_started(
            ExecutionKind::Real,
            "sidecar-real".into(),
            "review-real".into(),
            app_less_launch_review(),
        );
        let report = eligible_launch_report("succeeded");
        store.mark_terminal_with_report(
            ExecutionKind::Real,
            &mapping.public_handle,
            report.clone(),
            json!({ "status": "ready" }),
        );

        assert!(store.launch_action(&mapping, &report).is_none());
        assert!(store
            .retained_launch_action(&mapping.public_handle)
            .is_none());
        assert!(store.launch_actions.is_empty());
    }

    #[test]
    fn launch_eligibility_accepts_fully_qualified_launcher_in_different_namespace() {
        let mut store = ExecutionHandleStore::default();
        store.reserve_start(ExecutionKind::Real).unwrap();
        let mut mapping = store.bind_started(
            ExecutionKind::Real,
            "sidecar-real".into(),
            "review-real".into(),
            launch_review(),
        );
        let report = eligible_launch_report("succeeded");
        let launcher_activity = "org.vendor.launcher.MainActivity";
        mapping.review.response["plan"]["apps"][0]["launcher_activity"] = json!(launcher_activity);
        mapping.review.response["plan"]["steps"][0]["params"]["activity"]["value"] =
            json!(launcher_activity);

        assert_eq!(
            eligible_launch_label(&mapping, &report).as_deref(),
            Some("Launch configured app")
        );

        let relative_activity = ".MainActivity";
        mapping.review.response["plan"]["apps"][0]["launcher_activity"] = json!(relative_activity);
        mapping.review.response["plan"]["steps"][0]["params"]["activity"]["value"] =
            json!(relative_activity);
        assert!(eligible_launch_label(&mapping, &report).is_none());
    }

    #[test]
    fn launch_eligibility_requires_the_snapshot_package_and_launcher_activity() {
        let mut store = ExecutionHandleStore::default();
        store.reserve_start(ExecutionKind::Real).unwrap();
        let mut mapping = store.bind_started(
            ExecutionKind::Real,
            "sidecar-real".into(),
            "review-real".into(),
            launch_review(),
        );
        let report = eligible_launch_report("succeeded");

        assert_eq!(
            eligible_launch_label(&mapping, &report).as_deref(),
            Some("Launch configured app")
        );

        mapping.review.response["plan"]["steps"][0]["params"]["package_name"]["value"] =
            json!("com.other.app");
        assert!(eligible_launch_label(&mapping, &report).is_none());

        mapping.review.response["plan"]["steps"][0]["params"]["package_name"]["value"] =
            json!("com.example.app");
        mapping.review.response["plan"]["steps"][0]["params"]["activity"]["value"] =
            json!(".MainActivity");
        assert!(eligible_launch_label(&mapping, &report).is_none());

        mapping.review.response["plan"]["steps"][0]["params"]["activity"]["value"] =
            json!("com.example.app.OtherActivity");
        assert!(eligible_launch_label(&mapping, &report).is_none());

        mapping.review.response["plan"]["steps"][0]["params"]["activity"] = Value::Null;
        assert!(eligible_launch_label(&mapping, &report).is_none());

        mapping.review.response["plan"]["steps"][0]["params"]["activity"]["value"] = Value::Null;
        assert!(eligible_launch_label(&mapping, &report).is_none());
    }

    #[test]
    fn tauri_consumes_each_launch_handle_once_and_can_regenerate_after_failure() {
        let mut store = ExecutionHandleStore::default();
        store.reserve_start(ExecutionKind::Real).unwrap();
        let mapping = store.bind_started(
            ExecutionKind::Real,
            "sidecar-real".into(),
            "review-real".into(),
            launch_review(),
        );
        let report = eligible_launch_report("succeeded_with_warnings");
        store.mark_terminal_with_report(
            ExecutionKind::Real,
            &mapping.public_handle,
            report.clone(),
            json!({ "status": "ready" }),
        );
        let first = store.launch_action(&mapping, &report).unwrap();
        let first_handle = first.get("handle").and_then(Value::as_str).unwrap();
        let consumed = store.consume_launch_action(first_handle).unwrap();
        assert_eq!(consumed.mapping.public_handle, mapping.public_handle);
        assert!(store.consume_launch_action(first_handle).is_err());
        assert!(store.launch_action(&mapping, &report).is_none());

        let replacement = store.complete_failed_launch(&consumed).unwrap();
        assert_ne!(replacement.get("handle"), first.get("handle"));
        assert!(store.consume_launch_action(first_handle).is_err());
        assert_eq!(store.launch_actions.len(), 1);
        store.mark_launch_succeeded(&mapping.public_handle);
        assert!(store.launch_action(&mapping, &report).is_none());
        assert!(store.launch_actions.is_empty());
    }

    #[test]
    fn failed_launch_attempt_reissues_one_action_and_retry_success_disarms_it() {
        let mut executions = ExecutionHandleStore::default();
        executions.reserve_start(ExecutionKind::Real).unwrap();
        let mapping = executions.bind_started(
            ExecutionKind::Real,
            "sidecar-real".into(),
            "review-real".into(),
            launch_review(),
        );
        let report = eligible_launch_report("succeeded");
        executions.mark_terminal_with_report(
            ExecutionKind::Real,
            &mapping.public_handle,
            report.clone(),
            json!({ "status": "ready" }),
        );
        let first = executions.launch_action(&mapping, &report).unwrap();
        let first_handle = first["handle"].as_str().unwrap().to_string();
        let (_temp, app) = test_app(
            Mutex::new(executions),
            Mutex::new(SessionHandles::default()),
            Mutex::new(RootQualificationStore::default()),
        );
        let state = app.state::<AppState>();

        let failed = run_launch_action_attempt(&state, &first_handle, |_| {
            Err::<(), _>(safe_error(
                "launch_failed",
                "The configured app could not be launched. Refresh the completed execution to create a new launch action.",
            ))
        })
        .unwrap_err();
        assert!(failed.contains("launch_failed"));
        let refresh_runtime = FakeRuntime {
            requests: Mutex::new(Vec::new()),
            result: Err("retained terminal state should not require the sidecar".to_string()),
        };
        let refreshed = get_real_execution_inner_with_runtime(
            &mapping.public_handle,
            &state.executions,
            &refresh_runtime,
        )
        .unwrap();
        let replacement = refreshed["launchAction"].clone();
        let replacement_handle = replacement["handle"].as_str().unwrap().to_string();
        assert_ne!(replacement_handle, first_handle);
        assert!(refresh_runtime.requests.lock().unwrap().is_empty());
        assert!(state
            .executions
            .lock()
            .unwrap()
            .consume_launch_action(&first_handle)
            .is_err());

        for _ in 0..3 {
            let current = state
                .executions
                .lock()
                .unwrap()
                .retained_launch_action(&mapping.public_handle)
                .unwrap();
            let handle = current["handle"].as_str().unwrap().to_string();
            let transient_validation =
                run_launch_action_attempt(&state, &handle, |_| Err::<(), _>(device_disconnected()));
            assert!(transient_validation.is_err());
            let executions = state.executions.lock().unwrap();
            assert_eq!(executions.launch_actions.len(), 1);
            assert!(executions
                .retained_launch_action(&mapping.public_handle)
                .is_some());
        }

        let retry = state
            .executions
            .lock()
            .unwrap()
            .retained_launch_action(&mapping.public_handle)
            .unwrap();
        let retry_handle = retry["handle"].as_str().unwrap().to_string();
        assert_eq!(
            run_launch_action_attempt(&state, &retry_handle, |_| Ok("launched")),
            Ok("launched")
        );
        let executions = state.executions.lock().unwrap();
        assert!(executions
            .retained_launch_action(&mapping.public_handle)
            .is_none());
        assert!(executions.launch_actions.is_empty());
    }

    #[test]
    fn panicking_launch_attempt_releases_the_fence_and_reissues_one_action() {
        let mut executions = ExecutionHandleStore::default();
        executions.reserve_start(ExecutionKind::Real).unwrap();
        let mapping = executions.bind_started(
            ExecutionKind::Real,
            "sidecar-real".into(),
            "review-real".into(),
            launch_review(),
        );
        let report = eligible_launch_report("succeeded");
        executions.mark_terminal_with_report(
            ExecutionKind::Real,
            &mapping.public_handle,
            report.clone(),
            json!({ "status": "ready" }),
        );
        let first = executions.launch_action(&mapping, &report).unwrap();
        let first_handle = first["handle"].as_str().unwrap().to_string();
        let (_temp, app) = test_app(
            Mutex::new(executions),
            Mutex::new(SessionHandles::default()),
            Mutex::new(RootQualificationStore::default()),
        );
        let state = app.state::<AppState>();

        let panic_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = run_launch_action_attempt(&state, &first_handle, |_| -> Result<(), String> {
                panic!("injected panic during launch validation")
            });
        }));
        assert!(panic_result.is_err());

        let mut executions = state.executions.lock().unwrap();
        assert!(executions.launch_attempts_in_flight.is_empty());
        assert_eq!(executions.launch_actions.len(), 1);
        let replacement = executions
            .retained_launch_action(&mapping.public_handle)
            .expect("a retryable panic must leave one fresh launch action");
        assert_ne!(replacement["handle"], first_handle);
        assert!(executions.consume_launch_action(&first_handle).is_err());
    }

    #[test]
    fn failed_launch_does_not_reissue_for_lost_or_ineligible_execution() {
        let mut executions = ExecutionHandleStore::default();
        executions.reserve_start(ExecutionKind::Real).unwrap();
        let mapping = executions.bind_started(
            ExecutionKind::Real,
            "sidecar-real".into(),
            "review-real".into(),
            launch_review(),
        );
        let report = eligible_launch_report("succeeded");
        executions.mark_terminal_with_report(
            ExecutionKind::Real,
            &mapping.public_handle,
            report.clone(),
            json!({ "status": "ready" }),
        );
        let first = executions.launch_action(&mapping, &report).unwrap();
        let first_handle = first["handle"].as_str().unwrap().to_string();
        let (_temp, app) = test_app(
            Mutex::new(executions),
            Mutex::new(SessionHandles::default()),
            Mutex::new(RootQualificationStore::default()),
        );
        let state = app.state::<AppState>();

        let error = run_launch_action_attempt(&state, &first_handle, |_| {
            state
                .executions
                .lock()
                .unwrap()
                .mark_lost(&mapping.public_handle, Some(mapping.clone()));
            Err::<(), _>(device_disconnected())
        })
        .unwrap_err();
        assert!(error.contains("launch_unavailable"));
        let executions = state.executions.lock().unwrap();
        assert!(executions.launch_actions.is_empty());
        assert!(executions.is_lost(&mapping.public_handle));
    }

    #[test]
    fn runtime_session_loss_survives_launch_attempt_cleanup_without_replacement() {
        let mut executions = ExecutionHandleStore::default();
        executions.reserve_start(ExecutionKind::Real).unwrap();
        let mapping = executions.bind_started(
            ExecutionKind::Real,
            "sidecar-real".into(),
            "review-real".into(),
            launch_review(),
        );
        let report = eligible_launch_report("succeeded");
        executions.mark_terminal_with_report(
            ExecutionKind::Real,
            &mapping.public_handle,
            report.clone(),
            json!({ "status": "ready" }),
        );
        let first = executions.launch_action(&mapping, &report).unwrap();
        let first_handle = first["handle"].as_str().unwrap().to_string();
        let (_temp, app) = test_app(
            Mutex::new(executions),
            Mutex::new(SessionHandles::default()),
            Mutex::new(RootQualificationStore::default()),
        );
        let state = app.state::<AppState>();

        let error = run_launch_action_attempt(&state, &first_handle, |_| {
            state
                .executions
                .lock()
                .unwrap()
                .mark_lost(&mapping.public_handle, Some(mapping.clone()));
            Err::<(), _>(runtime_session_lost_error())
        })
        .unwrap_err();

        assert!(error.contains("runtime_session_lost"));
        let executions = state.executions.lock().unwrap();
        assert!(executions.is_lost(&mapping.public_handle));
        assert!(executions.launch_actions.is_empty());
        assert!(executions.launch_attempts_in_flight.is_empty());
    }

    #[test]
    fn concurrent_duplicate_launch_consumption_has_one_winner() {
        use std::sync::{Arc, Barrier};

        let mut store = ExecutionHandleStore::default();
        store.reserve_start(ExecutionKind::Real).unwrap();
        let mapping = store.bind_started(
            ExecutionKind::Real,
            "sidecar-real".into(),
            "review-real".into(),
            launch_review(),
        );
        let report = eligible_launch_report("succeeded");
        store.mark_terminal(ExecutionKind::Real, &mapping.public_handle);
        let action = store.launch_action(&mapping, &report).unwrap();
        let handle = action
            .get("handle")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();
        let store = Arc::new(Mutex::new(store));
        let barrier = Arc::new(Barrier::new(3));
        let mut workers = Vec::new();
        for _ in 0..2 {
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            let handle = handle.clone();
            workers.push(std::thread::spawn(move || {
                barrier.wait();
                store.lock().unwrap().consume_launch_action(&handle).is_ok()
            }));
        }
        barrier.wait();
        let successes = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .filter(|succeeded| *succeeded)
            .count();
        assert_eq!(successes, 1);
    }

    #[test]
    fn failed_completion_keeps_failure_primary_and_reports_partial_changes() {
        let snapshot = json!({
            "status": "failed",
            "warnings": [{ "code": "optional_permission_failed" }],
            "recipes": [{
                "recipeId": "recipe.one",
                "name": "Recipe One",
                "status": "failed",
                "steps": [
                    { "status": "succeeded" },
                    { "status": "blocked" },
                    { "status": "failed" }
                ]
            }]
        });
        let summary = completion_summary(&snapshot, true);
        assert_eq!(summary["classification"], "failed");
        assert_eq!(summary["counts"]["completed"], 1);
        assert_eq!(summary["counts"]["blocked"], 1);
        assert_eq!(summary["counts"]["failed"], 1);
        assert_eq!(summary["warningCount"], 1);
        assert_eq!(summary["partialChangesPossible"], true);
        assert_eq!(remediation_for_code("unrecognized")["kind"], "view_report");
    }

    #[test]
    fn timeout_issue_is_projected_without_backend_details() {
        let mapping = ExecutionMapping {
            kind: ExecutionKind::Real,
            public_handle: "execution_public".into(),
            sidecar_id: "execution-private".into(),
            review_handle: "review_public".into(),
            review: launch_review(),
        };
        let projected = project_real_issue(
            &mapping,
            &json!({
                "code": "operation_timed_out",
                "recipeId": "recipe.one",
                "stepId": "recipe.one/launch",
                "message": "private timeout detail",
            }),
        );
        assert_eq!(
            projected["message"],
            "Launch configured app in Recipe One did not complete. A device operation timed out."
        );
        assert_eq!(projected["remediation"]["kind"], "generate_fresh_plan");
        assert!(!projected.to_string().contains("private timeout detail"));
    }

    #[test]
    fn copy_cleanup_warning_projects_successful_deployment_and_safe_guidance() {
        let mapping = ExecutionMapping {
            kind: ExecutionKind::Real,
            public_handle: "execution_public".into(),
            sidecar_id: "execution-private".into(),
            review_handle: "review_public".into(),
            review: launch_review(),
        };
        let projected = project_real_issue(
            &mapping,
            &json!({
                "code": "copy_staging_cleanup_pending",
                "recipeId": "recipe.one",
                "stepId": "recipe.one/copy",
                "message": "cleanup pending staging path /private/tmp/emuchef-copy-stage: permission denied"
            }),
        );

        let message = projected["message"].as_str().unwrap();
        assert!(message.contains("copy completed successfully"));
        assert!(message.contains("cleanup is still pending"));
        assert!(!message.contains("did not complete"));
        assert!(!projected
            .to_string()
            .contains("/private/tmp/emuchef-copy-stage"));
        assert_eq!(projected["remediation"]["kind"], "view_report");
        assert_eq!(
            projected["remediation"]["title"],
            "Review temporary storage"
        );
    }

    #[test]
    fn storage_issue_is_projected_with_authored_recovery_without_backend_details() {
        let mapping = ExecutionMapping {
            kind: ExecutionKind::Real,
            public_handle: "execution_public".into(),
            sidecar_id: "execution-private".into(),
            review_handle: "review_public".into(),
            review: launch_review(),
        };
        let projected = project_real_issue(
            &mapping,
            &json!({
                "code": "device_storage_exhausted",
                "recipeId": "recipe.one",
                "stepId": "recipe.one/copy",
                "message": "private ADB output /data/private/path",
            }),
        );
        assert!(projected["message"]
            .as_str()
            .unwrap()
            .contains("The device ran out of storage during execution."));
        assert_eq!(projected["remediation"]["kind"], "generate_fresh_plan");
        let remediation = projected["remediation"]["message"].as_str().unwrap();
        assert!(remediation.contains("Free device storage"));
        assert!(remediation.contains("fresh qualification"));
        assert!(remediation.contains("old execution cannot resume"));
        assert!(!projected.to_string().contains("private ADB output"));
        assert!(!projected.to_string().contains("/data/private/path"));
    }

    #[test]
    fn transport_issue_codes_project_to_authored_guidance_without_backend_details() {
        let mapping = ExecutionMapping {
            kind: ExecutionKind::Real,
            public_handle: "execution_public".into(),
            sidecar_id: "execution-private".into(),
            review_handle: "review_public".into(),
            review: launch_review(),
        };
        let cases = [
            (
                "device_offline",
                "The reviewed device went offline during execution.",
                "reconnect_device",
            ),
            (
                "device_unauthorized",
                "The intended reviewed device needs USB debugging authorization.",
                "reconnect_device",
            ),
            (
                "device_disconnected",
                "The intended reviewed device disconnected or could not be found.",
                "reconnect_device",
            ),
            (
                "adb_server_unavailable",
                "The local ADB/Platform-Tools service was unavailable.",
                "repair_platform_tools",
            ),
            (
                "device_transport_lost",
                "The device connection was lost during execution.",
                "reconnect_device",
            ),
        ];
        for (code, authored_message, remediation_kind) in cases {
            let projected = project_real_issue(
                &mapping,
                &json!({
                    "code": code,
                    "recipeId": "recipe.one",
                    "stepId": "recipe.one/launch",
                    "message": "error: device 'private-serial' not found; /private/path; stderr detail",
                }),
            );
            assert!(projected["message"]
                .as_str()
                .unwrap()
                .contains(authored_message));
            assert_eq!(projected["remediation"]["kind"], remediation_kind);
            let remediation = projected["remediation"]["message"].as_str().unwrap();
            assert!(remediation.contains("fresh qualification"));
            assert!(remediation.contains("fresh plan"));
            assert!(remediation.contains("does not resume"));
            let text = projected.to_string();
            assert!(!text.contains("private-serial"));
            assert!(!text.contains("/private/path"));
            assert!(!text.contains("stderr detail"));
        }
    }

    #[test]
    fn identity_issue_codes_project_to_distinct_authored_guidance_without_backend_details() {
        let mapping = ExecutionMapping {
            kind: ExecutionKind::Real,
            public_handle: "execution_public".into(),
            sidecar_id: "execution-private".into(),
            review_handle: "review_public".into(),
            review: launch_review(),
        };
        let changed = project_real_issue(
            &mapping,
            &json!({
                "code": "device_identity_changed",
                "recipeId": "recipe.one",
                "stepId": "recipe.one/launch",
                "message": "private serial, android id, build fingerprint, and command"
            }),
        );
        let unverified = project_real_issue(
            &mapping,
            &json!({
                "code": "device_identity_unverified",
                "recipeId": "recipe.one",
                "stepId": "recipe.one/launch",
                "message": "private serial, android id, build fingerprint, and command"
            }),
        );
        assert_ne!(changed["message"], unverified["message"]);
        assert!(changed["message"]
            .as_str()
            .unwrap()
            .contains("identity changed"));
        assert!(unverified["message"]
            .as_str()
            .unwrap()
            .contains("could not be verified"));
        for projected in [changed, unverified] {
            assert_eq!(projected["remediation"]["kind"], "reconnect_device");
            let text = projected.to_string();
            assert!(!text.contains("private serial"));
            assert!(!text.contains("android id"));
            assert!(!text.contains("build fingerprint"));
            assert!(!text.contains("command"));
        }
    }

    #[test]
    fn root_issue_codes_project_to_authored_requalification_guidance() {
        let mapping = ExecutionMapping {
            kind: ExecutionKind::Real,
            public_handle: "execution_public".into(),
            sidecar_id: "execution-private".into(),
            review_handle: "review_public".into(),
            review: launch_review(),
        };
        for code in ["root_authority_revoked", "root_authority_unverified"] {
            let projected = project_real_issue(
                &mapping,
                &json!({
                    "code": code,
                    "recipeId": "recipe.one",
                    "stepId": "recipe.one/launch",
                    "message": "private root stderr and serial detail",
                }),
            );
            let authored = if code == "root_authority_revoked" {
                "Root access was revoked during execution."
            } else {
                "EmuChef could not safely confirm continued root access."
            };
            assert!(projected["message"].as_str().unwrap().contains(authored));
            assert_eq!(projected["remediation"]["kind"], "requalify_root");
            assert!(!projected.to_string().contains("private root stderr"));
            assert!(!projected.to_string().contains("serial detail"));
        }
    }

    #[test]
    fn restricted_execution_denial_is_not_misclassified_as_root_authority_failure() {
        let report = json!({
            "status": "failed",
            "errors": [{
                "code": "restricted_execution_denied",
                "message": "Restricted execution denied a privileged device operation."
            }]
        });

        assert!(!report_has_root_authority_failure(&report));
        assert!(!report_has_identity_failure(&report));
    }

    #[test]
    fn only_the_exact_post_identity_marker_allows_real_partial_warning_without_prior_evidence() {
        let mapping = ExecutionMapping {
            kind: ExecutionKind::Real,
            public_handle: "execution_public".into(),
            sidecar_id: "execution-private".into(),
            review_handle: "review_public".into(),
            review: launch_review(),
        };
        let report = |message: &str| {
            json!({
                "status": "failed",
                "errors": [{
                    "code": "device_identity_changed",
                    "message": message
                }],
                "recipes": [{
                    "recipeId": "recipe.one",
                    "name": "Recipe One",
                    "status": "failed",
                    "steps": [{ "stepId": "recipe.one/launch", "status": "failed" }]
                }]
            })
        };
        let marked =
            project_real_snapshot(&mapping, &report(POST_OPERATION_IDENTITY_FAILURE_MARKER));
        let arbitrary = project_real_snapshot(
            &mapping,
            &report("identity changed; private serial and command output"),
        );
        assert_eq!(marked["completion"]["partialChangesPossible"], true);
        assert_eq!(arbitrary["completion"]["partialChangesPossible"], false);
        assert!(!marked
            .to_string()
            .contains(POST_OPERATION_IDENTITY_FAILURE_MARKER));
        assert!(!arbitrary
            .to_string()
            .contains("private serial and command output"));
    }

    #[test]
    fn root_marker_requires_exact_root_issue_pair_for_partial_warning() {
        let mapping = ExecutionMapping {
            kind: ExecutionKind::Real,
            public_handle: "execution_public".into(),
            sidecar_id: "execution-private".into(),
            review_handle: "review_public".into(),
            review: launch_review(),
        };
        let report = |code: &str, message: &str| {
            json!({
                "status": "failed",
                "errors": [{ "code": code, "message": message }],
                "recipes": [{
                    "recipeId": "recipe.one",
                    "name": "Recipe One",
                    "status": "failed",
                    "steps": [{ "stepId": "recipe.one/launch", "status": "failed" }]
                }]
            })
        };
        let unmarked = project_real_snapshot(
            &mapping,
            &report("root_authority_revoked", "Root access was revoked."),
        );
        let marked = project_real_snapshot(
            &mapping,
            &report(
                "root_authority_unverified",
                ROOT_AUTHORITY_FAILURE_AFTER_MUTATION_MARKER,
            ),
        );
        let identity_with_root_marker = project_real_snapshot(
            &mapping,
            &report(
                "device_identity_changed",
                ROOT_AUTHORITY_FAILURE_AFTER_MUTATION_MARKER,
            ),
        );
        let root_with_identity_marker = project_real_snapshot(
            &mapping,
            &report(
                "root_authority_revoked",
                POST_OPERATION_IDENTITY_FAILURE_MARKER,
            ),
        );
        assert_eq!(unmarked["completion"]["partialChangesPossible"], false);
        assert_eq!(marked["completion"]["partialChangesPossible"], true);
        assert_eq!(
            identity_with_root_marker["completion"]["partialChangesPossible"],
            false
        );
        assert_eq!(
            root_with_identity_marker["completion"]["partialChangesPossible"],
            false
        );
    }

    #[test]
    fn real_identity_event_projection_is_authored_and_sanitized() {
        let mapping = ExecutionMapping {
            kind: ExecutionKind::Real,
            public_handle: "execution_public".into(),
            sidecar_id: "execution-private".into(),
            review_handle: "review_public".into(),
            review: launch_review(),
        };
        let projected = project_real_event_batch(
            &mapping,
            &json!({
                "events": [{
                    "sequence": 4,
                    "timestamp": "2026-08-02T13:44:00Z",
                    "executionId": "execution-private",
                    "eventType": "step_failed",
                    "stepId": "recipe.one/launch",
                    "status": "failed",
                    "issue": {
                        "code": "device_identity_changed",
                        "message": "serial=private; android_id=secret; build.fingerprint=raw; command=adb shell getprop"
                    }
                }],
                "latestSequence": 4,
                "terminal": true,
            }),
        );
        assert_eq!(
            projected["events"][0]["issue"]["message"],
            "The reviewed device identity changed during execution."
        );
        let serialized = projected.to_string();
        for forbidden in [
            "execution-private",
            "device_identity_changed",
            "private",
            "android_id",
            "build.fingerprint",
            "adb shell getprop",
        ] {
            assert!(!serialized.contains(forbidden), "leaked {forbidden}");
        }
    }

    #[test]
    fn execution_report_preserves_redacted_download_url_and_marks_cache_hits_without_one() {
        let mapping = ExecutionMapping {
            kind: ExecutionKind::Real,
            public_handle: "execution_public".into(),
            sidecar_id: "execution-private".into(),
            review_handle: "review_public".into(),
            review: launch_review(),
        };
        let release = json!({
            "recipeArtifactId": "recipe.install/app_apk",
            "provider": "forgejo",
            "appId": "example",
            "artifactId": "app-apk",
            "kind": "apk",
            "releaseTag": "v1.2.3",
            "assetName": "app.apk",
            "publishedAt": "2026-10-08T10:00:00Z",
            "createdAt": null,
            "timestampSource": "published_at",
            "size": 42,
            "calculatedSha256": "a".repeat(64),
            "cacheHit": false,
            "redactedFinalUrl": "https://user:secret@downloads.example.net/v1/app.apk?signature=sensitive#fragment",
            "downloadUrl": "https://downloads.example.net/private.apk?token=must-not-escape",
        });
        let cached_release = json!({
            "recipeArtifactId": "recipe.install/app_symbols",
            "provider": "forgejo",
            "appId": "example",
            "artifactId": "symbols",
            "kind": "file",
            "releaseTag": "v1.2.3",
            "assetName": "symbols.zip",
            "publishedAt": "2026-10-08T10:00:00Z",
            "createdAt": null,
            "timestampSource": "published_at",
            "size": 43,
            "calculatedSha256": "b".repeat(64),
            "cacheHit": true,
            "redactedFinalUrl": null,
            "downloadUrl": "https://downloads.example.net/cached.zip?token=must-not-escape",
        });
        let report = json!({
            "planId": "plan.release-report",
            "status": "succeeded",
            "recipes": [],
            "warnings": [],
            "errors": [],
            "resolvedReleases": [release, cached_release],
        });

        let polling = project_snapshot(&mapping, &report);
        assert!(polling.get("resolvedReleases").is_none());
        let mut polling_fields = polling
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        polling_fields.sort();
        assert_eq!(
            polling_fields,
            vec![
                "completion",
                "errors",
                "executionHandle",
                "finishedAt",
                "latestSequence",
                "progress",
                "recipes",
                "reviewHandle",
                "simulated",
                "startedAt",
                "status",
                "terminal",
                "verificationScope",
                "warnings",
            ]
        );
        let public = project_real_snapshot(&mapping, &report);
        assert!(public.get("resolvedReleases").is_none());

        let document =
            execution_report_document(&mapping, &report, &public, json!({ "status": "ready" }));
        let serialized = document.to_string();
        assert_eq!(
            document["execution"]["resolvedReleases"],
            json!([
                {
                    "recipeArtifactId": "recipe.install/app_apk",
                    "provider": "forgejo",
                    "appId": "example",
                    "artifactId": "app-apk",
                    "kind": "apk",
                    "releaseTag": "v1.2.3",
                    "assetName": "app.apk",
                    "publishedAt": "2026-10-08T10:00:00Z",
                    "createdAt": null,
                    "timestampSource": "published_at",
                    "size": 42,
                    "calculatedSha256": "a".repeat(64),
                    "cacheHit": false,
                    "redactedFinalUrl": "https://downloads.example.net/v1/app.apk",
                },
                {
                    "recipeArtifactId": "recipe.install/app_symbols",
                    "provider": "forgejo",
                    "appId": "example",
                    "artifactId": "symbols",
                    "kind": "file",
                    "releaseTag": "v1.2.3",
                    "assetName": "symbols.zip",
                    "publishedAt": "2026-10-08T10:00:00Z",
                    "createdAt": null,
                    "timestampSource": "published_at",
                    "size": 43,
                    "calculatedSha256": "b".repeat(64),
                    "cacheHit": true,
                    "redactedFinalUrl": null,
                }
            ])
        );
        for forbidden in [
            "secret",
            "signature",
            "sensitive",
            "must-not-escape",
            "downloadUrl",
        ] {
            assert!(!serialized.contains(forbidden), "leaked {forbidden}");
        }
    }

    #[test]
    fn real_identity_report_projection_is_sanitized_and_side_effect_free() {
        let mapping = ExecutionMapping {
            kind: ExecutionKind::Real,
            public_handle: "execution_public".into(),
            sidecar_id: "execution-private".into(),
            review_handle: "review_public".into(),
            review: launch_review(),
        };
        let report = json!({
            "executionId": "execution-private",
            "planId": "plan.one",
            "status": "failed",
            "recipes": [{
                "recipeId": "recipe.one",
                "name": "Recipe One",
                "status": "failed",
                "steps": [{
                    "stepId": "recipe.one/launch",
                    "name": "Launch app",
                    "status": "failed"
                }]
            }],
            "errors": [{
                "code": "device_identity_unverified",
                "recipeId": "recipe.one",
                "stepId": "recipe.one/launch",
                "message": "serial=private; android_id=secret; build.fingerprint=raw; path=/private"
            }],
            "warnings": []
        });
        let public = project_real_snapshot(&mapping, &report);
        let document = execution_report_document(
            &mapping,
            &report,
            &public,
            json!({ "status": "ready", "protocolVersion": 1 }),
        );
        assert_eq!(
            document["execution"]["errors"][0]["message"],
            "Launch configured app in Recipe One did not complete. The reviewed device identity could not be verified safely."
        );
        let serialized = document.to_string();
        for forbidden in [
            "execution-private",
            "device_identity_unverified",
            "private",
            "android_id",
            "build.fingerprint",
            "/private",
        ] {
            assert!(!serialized.contains(forbidden), "leaked {forbidden}");
        }
        assert_eq!(public["completion"]["partialChangesPossible"], false);
    }

    #[test]
    fn uncertain_operation_report_projection_is_sanitized_and_blocks_retry() {
        let mapping = ExecutionMapping {
            kind: ExecutionKind::Real,
            public_handle: "execution_public".into(),
            sidecar_id: "execution-private".into(),
            review_handle: "review_public".into(),
            review: launch_review(),
        };
        let projected = project_real_issue(
            &mapping,
            &json!({
                "code": "execution_operation_uncertain",
                "stepId": "recipe.one/copy",
                "message": "serial=private; path=/private/raw; remote process may still be active"
            }),
        );
        assert!(projected["message"]
            .as_str()
            .unwrap()
            .contains("could not confirm that the remote device operation ended"));
        assert!(projected["remediation"]["message"]
            .as_str()
            .unwrap()
            .contains("keep new real executions blocked"));
        let serialized = projected.to_string();
        for forbidden in [
            "execution_operation_uncertain",
            "execution-private",
            "serial=private",
            "/private/raw",
            "remote process may still be active",
        ] {
            assert!(!serialized.contains(forbidden), "leaked {forbidden}");
        }
    }

    #[test]
    fn real_storage_report_projection_exports_authored_recovery_without_private_details() {
        let mapping = ExecutionMapping {
            kind: ExecutionKind::Real,
            public_handle: "execution_public".into(),
            sidecar_id: "execution-private".into(),
            review_handle: "review_public".into(),
            review: launch_review(),
        };
        let report = json!({
            "executionId": "execution-private",
            "planId": "plan.private",
            "status": "failed",
            "recipes": [{
                "recipeId": "recipe.one",
                "name": "Recipe One",
                "status": "failed",
                "steps": [{ "stepId": "recipe.one/copy", "status": "failed" }]
            }],
            "errors": [{
                "code": "device_storage_exhausted",
                "recipeId": "recipe.one",
                "stepId": "recipe.one/copy",
                "message": "adb stderr /sdcard/private/raw-path secret-serial"
            }],
            "warnings": []
        });
        let public = project_real_snapshot(&mapping, &report);
        let document = execution_report_document(
            &mapping,
            &report,
            &public,
            json!({ "status": "ready", "protocolVersion": 1 }),
        );
        assert!(document["execution"]["errors"][0]["message"]
            .as_str()
            .unwrap()
            .contains("The device ran out of storage during execution."));
        assert!(document["execution"]["errors"][0]["remediation"]["message"]
            .as_str()
            .unwrap()
            .contains("old execution cannot resume"));
        let serialized = document.to_string();
        for forbidden in [
            "execution-private",
            "device_storage_exhausted",
            "/sdcard/private/raw-path",
            "secret-serial",
            "adb stderr",
        ] {
            assert!(!serialized.contains(forbidden), "leaked {forbidden}");
        }
    }

    #[test]
    fn terminal_pending_work_remains_derivable_without_a_new_completion_field() {
        let snapshot = json!({
            "status": "cancelled",
            "warnings": [],
            "recipes": [{
                "name": "Recipe One",
                "status": "cancelled",
                "steps": [
                    { "status": "succeeded" },
                    { "status": "pending" }
                ]
            }]
        });

        let summary = completion_summary(&snapshot, true);

        assert_eq!(summary["counts"]["completed"], 1);
        assert_eq!(summary["counts"]["pending"], 1);
        assert!(summary["counts"].get("unattempted").is_none());
        assert_eq!(summary["partialChangesPossible"], true);
    }

    #[test]
    fn failed_atomic_work_warns_about_possible_partial_changes() {
        let snapshot = json!({
            "status": "failed",
            "warnings": [],
            "recipes": [{
                "name": "Recipe One",
                "status": "failed",
                "steps": [{ "status": "failed" }]
            }]
        });

        let summary = completion_summary(&snapshot, true);

        assert_eq!(summary["counts"]["failed"], 1);
        assert_eq!(summary["partialChangesPossible"], true);
    }

    #[test]
    fn report_document_is_deterministic_and_excludes_private_authority() {
        let mut store = ExecutionHandleStore::default();
        store.reserve_start(ExecutionKind::Real).unwrap();
        let mapping = store.bind_started(
            ExecutionKind::Real,
            "sidecar-private-id".into(),
            "review-private-id".into(),
            review(),
        );
        let report = json!({ "planId": "/private/plan", "status": "failed" });
        let public = json!({
            "executionHandle": mapping.public_handle,
            "reviewHandle": mapping.review_handle,
            "simulated": false,
            "verificationScope": "real_device",
            "status": "failed",
            "startedAt": "2026-07-14T00:00:00Z",
            "finishedAt": "2026-07-14T00:00:01Z",
            "completion": { "classification": "failed" },
            "recipes": [{ "name": "/Users/private/input.apk", "status": "failed" }],
            "warnings": [],
            "errors": [{ "message": "https://user:secret@example.invalid/file" }],
            "target": { "model": "sensitive-serial" }
        });
        let runtime = json!({ "status": "ready", "protocolVersion": 1 });
        let first = execution_report_document(&mapping, &report, &public, runtime.clone());
        let second = execution_report_document(&mapping, &report, &public, runtime);
        assert_eq!(first, second);
        let serialized = serde_json::to_string_pretty(&first).unwrap();
        for forbidden in [
            "sidecar-private-id",
            "review-private-id",
            "sensitive-serial",
            "/Users/private",
            "user:secret",
        ] {
            assert!(!serialized.contains(forbidden), "leaked {forbidden}");
        }
        assert_eq!(first["schemaVersion"], 2);
        assert_eq!(first["execution"]["verificationScope"], "real_device");
        assert!(first["execution"]["recipes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|recipe| recipe.get("recipeId").is_none()));
    }

    #[test]
    fn production_report_bytes_match_the_sanitized_export_document() {
        let mut store = ExecutionHandleStore::default();
        store.reserve_start(ExecutionKind::Real).unwrap();
        let mapping = store.bind_started(
            ExecutionKind::Real,
            "sidecar-private-id".into(),
            "review-private-id".into(),
            review(),
        );
        let report = json!({ "planId": "/private/plan", "status": "failed" });
        let runtime = json!({ "status": "ready", "protocolVersion": 1 });
        let public = project_real_snapshot(&mapping, &report);
        let expected_document =
            execution_report_document(&mapping, &report, &public, runtime.clone());
        assert_eq!(expected_document["plan"]["planId"], "plan.one");
        assert_eq!(
            expected_document["plan"]["planDigest"],
            mapping.review.plan_digest
        );
        let mut expected_bytes = serde_json::to_string_pretty(&expected_document).unwrap();
        expected_bytes.push('\n');

        assert!(store.mark_terminal_with_report(
            ExecutionKind::Real,
            &mapping.public_handle,
            report,
            Value::Null,
        ));
        store
            .set_terminal_report_runtime(&mapping.public_handle, runtime)
            .unwrap();
        let actual = production_execution_report_bytes(&store, &mapping.public_handle).unwrap();

        assert_eq!(actual, expected_bytes.as_bytes());
        assert_eq!(
            serde_json::from_slice::<Value>(&actual).unwrap(),
            expected_document
        );
    }

    #[test]
    fn restricted_qualification_report_is_retained_and_matches_validator_contract() {
        let session = crate::qualification_session::QualificationSession::for_test_with_registered_target(
            &[],
            &["required.first", "required.second"],
            "device-target-sha256:7db2d1094b12e20600c2c9bf920c41bef07700b2131f9648fe2fa1f7e9cebafa",
            "ayaneo.pocket_air_mini",
        );
        let plan = json!({
            "kind": "execution_plan",
            "id": "plan.restricted",
            "recipes": [
                { "id": "required.first" },
                { "id": "required.second" }
            ],
            "runtime_capabilities": {
                "adb_available": true,
                "apk_install": true,
                "shared_storage_write": true,
                "app_launch": true,
                "shell_command": true,
                "package_remove_for_user": false,
                "root_shell": false,
                "app_data_write": false
            },
            "steps": [
                { "id": "step.first", "recipe_ref": "required.first" },
                { "id": "step.second", "recipe_ref": "required.second" }
            ]
        });
        let plan_digest = canonical_json_digest(&plan).unwrap();
        let reviewed_requirements = crate::handles::RestrictedQualificationStepRequirements {
            plan_digest: plan_digest.clone(),
            required_operation_step_ids: vec!["step.first".to_string(), "step.second".to_string()],
        };
        let terminal_report = json!({
            "planId": "plan.restricted",
            "planDigest": plan_digest.clone(),
            "status": "succeeded",
            "recipes": [
                {
                    "recipeId": "required.second",
                    "status": "succeeded",
                    "steps": [{
                        "stepId": "step.second",
                        "recipeId": "required.second",
                        "status": "succeeded"
                    }]
                },
                {
                    "recipeId": "required.first",
                    "status": "succeeded",
                    "steps": [{
                        "stepId": "step.first",
                        "recipeId": "required.first",
                        "status": "succeeded"
                    }]
                }
            ]
        });
        let runtime = json!({
            "status": "ready",
            "protocolVersion": 1,
            "catalogVersion": "1",
            "executionRestriction": {
                "enabled": true,
                "buildIdentity": session.build_identity(),
                "runtimeGeneration": 7,
                "strategy": "adb_shell",
                "rootShell": false,
                "appDataWrite": false
            }
        });
        let qualification =
            crate::qualification_session::restricted_qualification_claim_for_session(
                &session,
                &plan,
                &reviewed_requirements,
                &terminal_report,
                &runtime,
                Some(7),
                "succeeded",
            )
            .expect("native producer should create the restricted claim");

        let mut reviewed = review();
        reviewed.response["plan"] = plan.clone();
        reviewed.plan_digest = plan_digest.clone();
        reviewed.catalog_identity["contentDigest"]["value"] = Value::String("a".repeat(64));
        let mut store = ExecutionHandleStore::default();
        store.reserve_start(ExecutionKind::Real).unwrap();
        let mapping = store.bind_started(
            ExecutionKind::Real,
            "sidecar-private-id".into(),
            "review-private-id".into(),
            reviewed,
        );
        assert!(store.mark_terminal_with_qualification_report(
            ExecutionKind::Real,
            &mapping.public_handle,
            terminal_report.clone(),
            runtime.clone(),
            Some(qualification),
        ));

        let bytes = production_execution_report_bytes(&store, &mapping.public_handle)
            .expect("the normal report export should retain the restricted claim");
        const RUST_PRODUCED_FIXTURE: &[u8] = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../docs/testing/device-qualification/fixtures/execution-report-v2-real.json"
        ));
        assert_eq!(bytes, RUST_PRODUCED_FIXTURE);
        let document = serde_json::from_slice::<Value>(&bytes).unwrap();
        assert_eq!(document["schemaVersion"], 2);
        let qualification = document["qualification"]
            .as_object()
            .expect("report should contain the validator-facing qualification object");
        let mut fields = qualification.keys().cloned().collect::<Vec<_>>();
        fields.sort();
        assert_eq!(
            fields,
            vec![
                "attemptId",
                "buildIdentity",
                "claim",
                "deviceProfileId",
                "deviceTargetId",
                "effectiveCapabilities",
                "executionMode",
                "observedRootState",
                "operationOutcomes",
                "requiredOperationIds",
                "restriction",
                "reviewedPlanDigest",
                "reviewedPlanId",
                "strategy",
            ]
        );
        assert_eq!(document["execution"]["simulated"], false);
        assert_eq!(qualification["claim"], "restricted_unprivileged");
        assert_eq!(qualification["attemptId"], session.candidate_handle());
        assert_eq!(qualification["executionMode"], "real");
        assert_eq!(
            document["app"]["version"],
            qualification["buildIdentity"]["appVersion"]
        );
        assert_eq!(qualification["strategy"], "adb_unprivileged");
        assert_eq!(
            qualification["restriction"],
            "privileged_execution_disabled"
        );
        assert_eq!(qualification["observedRootState"], "non_root");
        assert_eq!(
            qualification["effectiveCapabilities"]
                .as_array()
                .unwrap()
                .len(),
            5
        );
        assert_eq!(
            qualification["buildIdentity"],
            json!(session.build_identity())
        );
        assert_eq!(
            qualification["deviceTargetId"],
            "device-target-sha256:7db2d1094b12e20600c2c9bf920c41bef07700b2131f9648fe2fa1f7e9cebafa"
        );
        assert_eq!(qualification["deviceProfileId"], "ayaneo.pocket_air_mini");
        assert_eq!(qualification["reviewedPlanId"], "plan.restricted");
        assert_eq!(qualification["reviewedPlanDigest"], plan_digest);
        assert_eq!(
            document["plan"]["planDigest"],
            qualification["reviewedPlanDigest"]
        );
        assert_eq!(
            qualification["requiredOperationIds"],
            json!(["required.first", "required.second"])
        );
        assert_eq!(
            qualification["operationOutcomes"],
            json!([
                { "operationId": "required.first", "outcome": "executed" },
                { "operationId": "required.second", "outcome": "executed" }
            ])
        );
        assert_eq!(
            document["execution"]["recipes"][0]["recipeId"],
            "required.first"
        );
        assert_eq!(
            document["execution"]["recipes"][0]["steps"][0]["recipeId"],
            "required.first"
        );
        assert_eq!(
            document["execution"]["recipes"][0]["steps"][0]["stepId"],
            "step.first"
        );

        let mut incomplete_report = terminal_report.clone();
        incomplete_report["recipes"][0]["steps"][0]["stepId"] =
            Value::String("step.unmatched".to_string());
        let incomplete_bytes = production_execution_report_bytes_for_with_qualification(
            &mapping,
            &incomplete_report,
            runtime.clone(),
            Some(Value::Object(qualification.clone())),
        )
        .expect("a bad qualification claim must fall back to the ordinary audit report")
        .bytes;
        let incomplete_document = serde_json::from_slice::<Value>(&incomplete_bytes).unwrap();
        assert_eq!(incomplete_document["schemaVersion"], 2);
        assert_eq!(incomplete_document["execution"]["status"], "succeeded");
        assert!(incomplete_document.get("qualification").is_none());
        assert!(incomplete_document["execution"]["recipes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|recipe| recipe.get("recipeId").is_none()));

        let failed_report = json!({
            "planId": "plan.restricted",
            "planDigest": plan_digest.clone(),
            "status": "failed",
            "recipes": [
                {
                    "recipeId": "required.first",
                    "status": "failed",
                    "steps": [{
                        "stepId": "step.first",
                        "recipeId": "required.first",
                        "status": "failed"
                    }]
                },
                {
                    "recipeId": "required.second",
                    "status": "succeeded",
                    "steps": [{
                        "stepId": "step.second",
                        "recipeId": "required.second",
                        "status": "succeeded"
                    }]
                }
            ]
        });
        let failed_claim =
            crate::qualification_session::restricted_qualification_claim_for_session(
                &session,
                &plan,
                &reviewed_requirements,
                &failed_report,
                &runtime,
                Some(7),
                "failed",
            )
            .expect("a matching failed terminal report should remain recordable");
        let mut failed_review = review();
        failed_review.response["plan"] = plan.clone();
        failed_review.plan_digest = plan_digest.clone();
        let mut failed_store = ExecutionHandleStore::default();
        failed_store.reserve_start(ExecutionKind::Real).unwrap();
        let failed_mapping = failed_store.bind_started(
            ExecutionKind::Real,
            "sidecar-failed-id".into(),
            "review-failed-id".into(),
            failed_review,
        );
        assert!(failed_store.mark_terminal_with_qualification_report(
            ExecutionKind::Real,
            &failed_mapping.public_handle,
            failed_report,
            runtime.clone(),
            Some(failed_claim),
        ));
        let failed_bytes =
            production_execution_report_bytes(&failed_store, &failed_mapping.public_handle)
                .expect("the failed terminal report should be retained for export");
        let failed_document = serde_json::from_slice::<Value>(&failed_bytes).unwrap();
        assert_eq!(failed_document["execution"]["status"], "failed");
        assert_eq!(
            failed_document["qualification"]["operationOutcomes"],
            json!([
                { "operationId": "required.first", "outcome": "failed" },
                { "operationId": "required.second", "outcome": "executed" }
            ])
        );

        let missing_operation_report = json!({
            "planId": "plan.restricted",
            "planDigest": plan_digest.clone(),
            "status": "succeeded",
            "recipes": []
        });
        let incomplete_claim =
            crate::qualification_session::restricted_qualification_claim_for_session(
                &session,
                &plan,
                &reviewed_requirements,
                &missing_operation_report,
                &json!({
                    "executionRestriction": {
                        "enabled": true,
                        "buildIdentity": session.build_identity(),
                        "runtimeGeneration": 7,
                        "strategy": "adb_shell",
                        "rootShell": false,
                        "appDataWrite": false
                    }
                }),
                Some(7),
                "succeeded",
            )
            .unwrap();
        assert_eq!(
            incomplete_claim["operationOutcomes"],
            json!([
                { "operationId": "required.first", "outcome": "blocked" },
                { "operationId": "required.second", "outcome": "blocked" }
            ])
        );

        let mut privileged_plan = plan.clone();
        privileged_plan["runtime_capabilities"]["root_shell"] = Value::Bool(true);
        assert!(
            crate::qualification_session::restricted_qualification_claim_for_session(
                &session,
                &privileged_plan,
                &reviewed_requirements,
                &terminal_report,
                &runtime,
                Some(7),
                "succeeded",
            )
            .is_err()
        );

        let stale_runtime = json!({
            "executionRestriction": {
                "enabled": true,
                "buildIdentity": session.build_identity(),
                "runtimeGeneration": 8,
                "strategy": "adb_shell",
                "rootShell": false,
                "appDataWrite": false
            }
        });
        assert!(
            crate::qualification_session::restricted_qualification_claim_for_session(
                &session,
                &plan,
                &reviewed_requirements,
                &terminal_report,
                &stale_runtime,
                Some(7),
                "succeeded",
            )
            .is_err()
        );
    }

    #[test]
    fn restricted_qualification_skips_a_required_recipe_without_executed_steps() {
        let session = crate::qualification_session::QualificationSession::for_test_with_recipes(
            &[],
            &["required.first", "required.second"],
        );
        let plan = json!({
            "kind": "execution_plan",
            "id": "plan.restricted",
            "recipes": [
                { "id": "required.first" },
                { "id": "required.second" }
            ],
            "runtime_capabilities": {
                "adb_available": true,
                "apk_install": true,
                "shared_storage_write": true,
                "app_launch": true,
                "shell_command": true,
                "package_remove_for_user": false,
                "root_shell": false,
                "app_data_write": false
            },
            "steps": [{ "id": "step.first", "recipe_ref": "required.first" }]
        });
        let plan_digest = canonical_json_digest(&plan).unwrap();
        let reviewed_requirements = crate::handles::RestrictedQualificationStepRequirements {
            plan_digest: plan_digest.clone(),
            required_operation_step_ids: vec!["step.first".to_string()],
        };
        let terminal_report = json!({
            "planId": "plan.restricted",
            "planDigest": plan_digest.clone(),
            "status": "succeeded",
            "recipes": [
                {
                    "recipeId": "required.first",
                    "status": "succeeded",
                    "steps": [{
                        "stepId": "step.first",
                        "recipeId": "required.first",
                        "status": "succeeded"
                    }]
                },
                {
                    "recipeId": "required.second",
                    "status": "succeeded",
                    "steps": []
                }
            ]
        });
        let runtime = json!({
            "executionRestriction": {
                "enabled": true,
                "buildIdentity": session.build_identity(),
                "runtimeGeneration": 7,
                "strategy": "adb_shell",
                "rootShell": false,
                "appDataWrite": false
            }
        });

        let claim = crate::qualification_session::restricted_qualification_claim_for_session(
            &session,
            &plan,
            &reviewed_requirements,
            &terminal_report,
            &runtime,
            Some(7),
            "succeeded",
        )
        .expect("a terminal report should preserve the unexecuted Recipe outcome");

        assert_eq!(
            claim["operationOutcomes"],
            json!([
                { "operationId": "required.first", "outcome": "executed" },
                { "operationId": "required.second", "outcome": "skipped" }
            ])
        );
    }

    #[test]
    fn restricted_qualification_does_not_let_optional_work_mask_a_skipped_required_step() {
        let session = crate::qualification_session::QualificationSession::for_test_with_recipes(
            &[],
            &["required.first", "required.second"],
        );
        let plan = json!({
            "kind": "execution_plan",
            "id": "plan.restricted",
            "recipes": [
                { "id": "required.first" },
                { "id": "required.second" }
            ],
            "runtime_capabilities": {
                "adb_available": true,
                "apk_install": true,
                "shared_storage_write": true,
                "app_launch": true,
                "shell_command": true,
                "package_remove_for_user": false,
                "root_shell": false,
                "app_data_write": false
            },
            "steps": [
                { "id": "step.first.required", "recipe_ref": "required.first" },
                { "id": "step.first.optional", "recipe_ref": "required.first" },
                { "id": "step.second.required", "recipe_ref": "required.second" }
            ]
        });
        let plan_digest = canonical_json_digest(&plan).unwrap();
        let reviewed_requirements = crate::handles::RestrictedQualificationStepRequirements {
            plan_digest,
            required_operation_step_ids: vec![
                "step.first.required".to_string(),
                "step.second.required".to_string(),
            ],
        };
        let terminal_report = json!({
            "planId": "plan.restricted",
            "planDigest": reviewed_requirements.plan_digest,
            "status": "succeeded",
            "recipes": [
                {
                    "recipeId": "required.first",
                    "status": "succeeded",
                    "steps": [
                        {
                            "stepId": "step.first.required",
                            "recipeId": "required.first",
                            "status": "skipped"
                        },
                        {
                            "stepId": "step.first.optional",
                            "recipeId": "required.first",
                            "status": "succeeded"
                        }
                    ]
                },
                {
                    "recipeId": "required.second",
                    "status": "succeeded",
                    "steps": [{
                        "stepId": "step.second.required",
                        "recipeId": "required.second",
                        "status": "succeeded"
                    }]
                }
            ]
        });
        let runtime = json!({
            "executionRestriction": {
                "enabled": true,
                "buildIdentity": session.build_identity(),
                "runtimeGeneration": 7,
                "strategy": "adb_shell",
                "rootShell": false,
                "appDataWrite": false
            }
        });

        let claim = crate::qualification_session::restricted_qualification_claim_for_session(
            &session,
            &plan,
            &reviewed_requirements,
            &terminal_report,
            &runtime,
            Some(7),
            "succeeded",
        )
        .expect("terminal evidence should preserve each operation's own outcome");

        assert_eq!(
            claim["operationOutcomes"],
            json!([
                { "operationId": "required.first", "outcome": "blocked" },
                { "operationId": "required.second", "outcome": "executed" }
            ])
        );
    }

    #[test]
    fn restricted_qualification_allows_an_optional_step_to_be_skipped() {
        let session = crate::qualification_session::QualificationSession::for_test_with_recipes(
            &[],
            &["required.first", "required.second"],
        );
        let plan = json!({
            "kind": "execution_plan",
            "id": "plan.restricted",
            "recipes": [
                { "id": "required.first" },
                { "id": "required.second" }
            ],
            "runtime_capabilities": {
                "adb_available": true,
                "apk_install": true,
                "shared_storage_write": true,
                "app_launch": true,
                "shell_command": true,
                "package_remove_for_user": false,
                "root_shell": false,
                "app_data_write": false
            },
            "steps": [
                { "id": "step.first.required", "recipe_ref": "required.first" },
                { "id": "step.first.optional", "recipe_ref": "required.first" },
                { "id": "step.second.required", "recipe_ref": "required.second" }
            ]
        });
        let plan_digest = canonical_json_digest(&plan).unwrap();
        let reviewed_requirements = crate::handles::RestrictedQualificationStepRequirements {
            plan_digest,
            required_operation_step_ids: vec![
                "step.first.required".to_string(),
                "step.second.required".to_string(),
            ],
        };
        let terminal_report = json!({
            "planId": "plan.restricted",
            "planDigest": reviewed_requirements.plan_digest,
            "status": "succeeded",
            "recipes": [
                {
                    "recipeId": "required.first",
                    "status": "succeeded",
                    "steps": [
                        {
                            "stepId": "step.first.required",
                            "recipeId": "required.first",
                            "status": "succeeded"
                        },
                        {
                            "stepId": "step.first.optional",
                            "recipeId": "required.first",
                            "status": "skipped"
                        }
                    ]
                },
                {
                    "recipeId": "required.second",
                    "status": "succeeded",
                    "steps": [{
                        "stepId": "step.second.required",
                        "recipeId": "required.second",
                        "status": "succeeded"
                    }]
                }
            ]
        });
        let runtime = json!({
            "executionRestriction": {
                "enabled": true,
                "buildIdentity": session.build_identity(),
                "runtimeGeneration": 7,
                "strategy": "adb_shell",
                "rootShell": false,
                "appDataWrite": false
            }
        });

        let claim = crate::qualification_session::restricted_qualification_claim_for_session(
            &session,
            &plan,
            &reviewed_requirements,
            &terminal_report,
            &runtime,
            Some(7),
            "succeeded",
        )
        .expect("optional work may be skipped after required work succeeds");

        assert_eq!(
            claim["operationOutcomes"],
            json!([
                { "operationId": "required.first", "outcome": "executed" },
                { "operationId": "required.second", "outcome": "executed" }
            ])
        );
    }

    #[test]
    fn restricted_qualification_blocks_incomplete_step_results() {
        let session = crate::qualification_session::QualificationSession::for_test_with_recipes(
            &[],
            &["required.first", "required.second"],
        );
        let plan = json!({
            "kind": "execution_plan",
            "id": "plan.restricted",
            "recipes": [
                { "id": "required.first" },
                { "id": "required.second" }
            ],
            "runtime_capabilities": {
                "adb_available": true,
                "apk_install": true,
                "shared_storage_write": true,
                "app_launch": true,
                "shell_command": true,
                "package_remove_for_user": false,
                "root_shell": false,
                "app_data_write": false
            },
            "steps": [
                { "id": "step.first.required", "recipe_ref": "required.first" },
                { "id": "step.first.optional", "recipe_ref": "required.first" },
                { "id": "step.second.required", "recipe_ref": "required.second" }
            ]
        });
        let plan_digest = canonical_json_digest(&plan).unwrap();
        let reviewed_requirements = crate::handles::RestrictedQualificationStepRequirements {
            plan_digest,
            required_operation_step_ids: vec![
                "step.first.required".to_string(),
                "step.second.required".to_string(),
            ],
        };
        let terminal_report = json!({
            "planId": "plan.restricted",
            "planDigest": reviewed_requirements.plan_digest,
            "status": "succeeded",
            "recipes": [
                {
                    "recipeId": "required.first",
                    "status": "succeeded",
                    "steps": [{
                        "stepId": "step.first.optional",
                        "recipeId": "required.first",
                        "status": "succeeded"
                    }]
                },
                {
                    "recipeId": "required.second",
                    "status": "succeeded",
                    "steps": [{
                        "stepId": "step.second.required",
                        "recipeId": "required.second",
                        "status": "succeeded"
                    }]
                }
            ]
        });
        let runtime = json!({
            "executionRestriction": {
                "enabled": true,
                "buildIdentity": session.build_identity(),
                "runtimeGeneration": 7,
                "strategy": "adb_shell",
                "rootShell": false,
                "appDataWrite": false
            }
        });

        let claim = crate::qualification_session::restricted_qualification_claim_for_session(
            &session,
            &plan,
            &reviewed_requirements,
            &terminal_report,
            &runtime,
            Some(7),
            "succeeded",
        )
        .expect("incomplete terminal evidence should remain observable as blocked");

        assert_eq!(
            claim["operationOutcomes"],
            json!([
                { "operationId": "required.first", "outcome": "blocked" },
                { "operationId": "required.second", "outcome": "executed" }
            ])
        );
    }

    #[test]
    fn restricted_qualification_claim_binds_observed_terminal_status_and_keeps_failures() {
        let session = crate::qualification_session::QualificationSession::for_test_with_recipes(
            &[],
            &["required.first", "required.second"],
        );
        let plan = json!({
            "kind": "execution_plan",
            "id": "plan.restricted",
            "recipes": [
                { "id": "required.first" },
                { "id": "required.second" }
            ],
            "runtime_capabilities": {
                "adb_available": true,
                "apk_install": true,
                "shared_storage_write": true,
                "app_launch": true,
                "shell_command": true,
                "package_remove_for_user": false,
                "root_shell": false,
                "app_data_write": false
            },
            "steps": [
                { "id": "step.first", "recipe_ref": "required.first" },
                { "id": "step.second", "recipe_ref": "required.second" }
            ]
        });
        let plan_digest = canonical_json_digest(&plan).unwrap();
        let reviewed_requirements = crate::handles::RestrictedQualificationStepRequirements {
            plan_digest: plan_digest.clone(),
            required_operation_step_ids: vec!["step.first".to_string(), "step.second".to_string()],
        };
        let report = json!({
            "planId": "plan.restricted",
            "planDigest": plan_digest.clone(),
            "status": "failed",
            "recipes": [
                {
                    "recipeId": "required.first",
                    "status": "failed",
                    "steps": [{
                        "stepId": "step.first",
                        "recipeId": "required.first",
                        "status": "failed"
                    }]
                },
                {
                    "recipeId": "required.second",
                    "status": "succeeded",
                    "steps": [{
                        "stepId": "step.second",
                        "recipeId": "required.second",
                        "status": "succeeded"
                    }]
                }
            ]
        });
        let runtime = json!({
            "executionRestriction": {
                "enabled": true,
                "buildIdentity": session.build_identity(),
                "runtimeGeneration": 7,
                "strategy": "adb_shell",
                "rootShell": false,
                "appDataWrite": false
            }
        });

        let claim = crate::qualification_session::restricted_qualification_claim_for_session(
            &session,
            &plan,
            &reviewed_requirements,
            &report,
            &runtime,
            Some(7),
            "failed",
        )
        .expect("matching failed terminal status should retain a failure claim");
        assert_eq!(
            claim["operationOutcomes"],
            json!([
                { "operationId": "required.first", "outcome": "failed" },
                { "operationId": "required.second", "outcome": "executed" }
            ])
        );
        let mut mismatched_digest_report = report.clone();
        mismatched_digest_report["planDigest"] = json!("b".repeat(64));
        assert!(
            crate::qualification_session::restricted_qualification_claim_for_session(
                &session,
                &plan,
                &reviewed_requirements,
                &mismatched_digest_report,
                &runtime,
                Some(7),
                "failed",
            )
            .is_err()
        );
        assert!(
            crate::qualification_session::restricted_qualification_claim_for_session(
                &session,
                &plan,
                &reviewed_requirements,
                &report,
                &runtime,
                Some(7),
                "succeeded",
            )
            .is_err()
        );
    }

    #[test]
    fn report_v2_omits_native_configuration_backup_controls() {
        let mut public = json!({
            "recipes": [{
                "steps": [{
                    "configurationBackupOperationId": "backup-operation",
                    "configurationBackupFailureOperationId": "failed-operation"
                }]
            }]
        });

        strip_ui_only_configuration_backup_fields(&mut public);

        let step = &public["recipes"][0]["steps"][0];
        assert!(step.get("configurationBackupOperationId").is_none());
        assert!(step.get("configurationBackupFailureOperationId").is_none());
    }

    /// Checks that Node validator fixtures match bytes from the retained report export path.
    #[test]
    fn ordinary_report_fixtures_match_the_production_serializer() {
        fn production_bytes(kind: ExecutionKind, report: Value) -> Vec<u8> {
            let mut store = ExecutionHandleStore::default();
            store.reserve_start(kind).unwrap();
            let mapping = store.bind_started(
                kind,
                "sidecar-private-id".into(),
                "review-private-id".into(),
                review(),
            );
            let runtime = json!({
                "status": "ready",
                "protocolVersion": 1,
                "catalogVersion": "1"
            });
            assert!(store.mark_terminal_with_report(kind, &mapping.public_handle, report, runtime,));
            production_execution_report_bytes(&store, &mapping.public_handle).unwrap()
        }

        let real_success = json!({
            "status": "succeeded_with_warnings",
            "startedAt": null,
            "finishedAt": null,
            "planId": "private-report-plan-id",
            "recipes": [{
                "recipeId": "recipe.one",
                "name": "Install app",
                "status": "succeeded_with_warnings",
                "steps": [{ "name": "Install app", "status": "succeeded" }]
            }],
            "warnings": [{
                "code": "copy_staging_cleanup_pending",
                "message": "private-warning-message"
            }],
            "errors": [],
            "resolvedReleases": [{
                "provider": "github",
                "kind": "apk",
                "timestampSource": "published_at",
                "calculatedSha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "cacheHit": true,
                "recipeArtifactId": "app.apk",
                "appId": "com.example.app",
                "artifactId": "app.apk",
                "releaseTag": "v1.2.3",
                "assetName": "app.apk",
                "publishedAt": "2026-11-19T12:34:56Z",
                "createdAt": null,
                "size": 123,
                "redactedFinalUrl": "https://operator:private-password@downloads.example.test/releases/app.apk?token=private-token#private-fragment"
            }]
        });
        let real_failure = json!({
            "status": "failed",
            "startedAt": null,
            "finishedAt": null,
            "planId": "private-report-plan-id",
            "recipes": [{
                "recipeId": "recipe.one",
                "name": "Install app",
                "status": "failed",
                "steps": [{ "name": "Install app", "status": "failed" }]
            }],
            "warnings": [],
            "errors": [{
                "code": "device_disconnected",
                "message": "private-failure-message sensitive-serial"
            }],
            "resolvedReleases": []
        });
        let simulated = json!({
            "status": "succeeded",
            "startedAt": null,
            "finishedAt": null,
            "planId": "private-report-plan-id",
            "recipes": [{
                "recipeId": "recipe.one",
                "name": "Install app",
                "status": "succeeded",
                "steps": [{ "name": "Install app", "status": "succeeded" }]
            }],
            "warnings": [],
            "errors": [],
            "resolvedReleases": []
        });

        const REAL_SUCCESS_FIXTURE: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../docs/testing/device-qualification/fixtures/execution-report-v2-ordinary-real-success.json"
    ));
        const REAL_FAILURE_FIXTURE: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../docs/testing/device-qualification/fixtures/execution-report-v2-ordinary-real-failure.json"
    ));
        const SIMULATED_FIXTURE: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../docs/testing/device-qualification/fixtures/execution-report-v2-simulated.json"
    ));

        assert_eq!(
            production_bytes(ExecutionKind::Real, real_success),
            REAL_SUCCESS_FIXTURE
        );
        assert_eq!(
            production_bytes(ExecutionKind::Real, real_failure),
            REAL_FAILURE_FIXTURE
        );
        assert_eq!(
            production_bytes(ExecutionKind::Simulated, simulated),
            SIMULATED_FIXTURE
        );
    }

    #[test]
    fn target_comparison_matches_phase_zero_normalization_only() {
        let target = json!({
            "serial": " serial ", "manufacturer": "AyaNeo", "model": "Pocket   S", "androidApiLevel": 33
        });
        let facts = json!({
            "manufacturer": " ayaneo ", "model": "pocket s", "android_api_level": 33,
            "brand": "irrelevant changed brand"
        });
        validate_target(&target, "serial", &facts).unwrap();
        assert!(validate_target(&target, "different", &facts)
            .unwrap_err()
            .contains("review_stale"));
        assert!(validate_target(
            &target,
            "serial",
            &json!({ "manufacturer": "AYANEO", "model": "Other", "android_api_level": 33 })
        )
        .unwrap_err()
        .contains("review_stale"));
    }

    #[test]
    fn canonical_digest_detects_retained_plan_mutation() {
        let mut retained = review();
        validate_plan_digest(&retained).unwrap();
        retained.response["plan"]["id"] = json!("changed");
        assert!(validate_plan_digest(&retained)
            .unwrap_err()
            .contains("review_stale"));
    }

    #[test]
    fn catalog_mutation_does_not_stale_unchanged_reviewed_plan() {
        let mut retained = review();
        let plan_before_catalog_change = retained.response["plan"].clone();
        retained.catalog_identity["contentDigest"]["value"] = json!("changed");

        validate_review_executable(&retained, "dry_run").unwrap();
        validate_plan_digest(&retained).unwrap();
        assert_eq!(retained.response["plan"], plan_before_catalog_change);
    }

    #[test]
    fn projections_are_ordered_and_remove_sensitive_runtime_fields() {
        let retained = review();
        let mapping = ExecutionMapping {
            kind: ExecutionKind::Simulated,
            public_handle: "execution_public".into(),
            sidecar_id: "execution-private".into(),
            review_handle: "review_public".into(),
            review: retained,
        };
        let report = json!({
            "executionId": "execution-private",
            "reviewedPlan": { "secret": true },
            "targetDevice": { "serial": "sensitive-serial" },
            "status": "failed", "startedAt": "2026-01-01T00:00:00Z", "finishedAt": "2026-01-01T00:00:01Z", "latestSequence": 4,
            "recipes": [{
                "recipeId": "recipe.one", "name": "Recipe One", "status": "blocked",
                "steps": [{ "stepId": "step.one", "name": "", "note": "Read /Users/private/file", "status": "blocked", "message": "sensitive-serial failed", "outputs": { "path": "/secret" } }]
            }],
            "warnings": [], "errors": [{ "code": "blocked", "message": "At /private/path", "recipeId": "recipe.one", "stepId": "step.one" }]
        });
        let public = project_snapshot(&mapping, &report);
        let serialized = public.to_string();
        assert_eq!(public["recipes"][0]["name"], "Recipe One");
        assert_eq!(public["recipes"][0]["steps"][0]["name"], "Setup action");
        assert!(!serialized.contains("execution-private"));
        assert!(!serialized.contains("reviewedPlan"));
        assert!(!serialized.contains("targetDevice"));
        assert!(!serialized.contains("outputs"));
        assert!(!serialized.contains("sensitive-serial"));
        assert!(!serialized.contains("/Users/private"));
        assert!(!serialized.contains("/private/path"));
    }

    #[test]
    fn failures_and_events_use_authored_action_context_without_exposing_identity() {
        let mapping = ExecutionMapping {
            kind: ExecutionKind::Simulated,
            public_handle: "execution_public".into(),
            sidecar_id: "execution-private".into(),
            review_handle: "review_public".into(),
            review: launch_review(),
        };
        let issue = json!({
            "code": "verification_failed",
            "recipeId": "recipe.one",
            "stepId": "recipe.one/launch",
            "message": "raw verifier text",
        });
        let projected = project_real_issue(&mapping, &issue);
        assert_eq!(
            projected["message"],
            "Launch configured app in Recipe One did not complete. Completed work could not be verified."
        );
        let event = project_event_batch(
            &mapping,
            &json!({
                "events": [{
                    "sequence": 1,
                    "timestamp": "2026-01-01T00:00:00Z",
                    "eventType": "step_progress",
                    "stepId": "recipe.one/launch",
                    "status": "running",
                }],
                "latestSequence": 1,
                "terminal": false,
            }),
        );
        assert_eq!(
            event["events"][0]["label"],
            "Launch configured app in Recipe One"
        );
        let serialized = json!({ "issue": projected, "event": event }).to_string();
        for forbidden in [
            "recipe.one",
            "stepId",
            "recipeId",
            "verification_failed",
            "raw verifier",
        ] {
            assert!(!serialized.contains(forbidden), "leaked {forbidden}");
        }
    }

    #[test]
    fn qualified_review_cannot_start_in_a_different_execution_mode() {
        for (review_mode, start_mode) in [("dry_run", "real"), ("real", "dry_run")] {
            let mut retained = review();
            retained.response["executionMode"] = json!(review_mode);
            retained.response["plan"]["steps"] = json!([{
                "id": "app.retroarch.configure/seed_retroarch_cfg"
            }]);

            let error = validate_review_executable(&retained, start_mode).unwrap_err();
            assert!(
                error.contains("review_execution_mode_mismatch"),
                "{review_mode} review started as {start_mode}: {error}"
            );
            validate_review_executable(&retained, review_mode)
                .expect("the selected mode should remain valid for its reviewed plan");
        }
    }

    #[test]
    fn unsafe_backend_review_cannot_start() {
        let mut retained = review();
        retained.response["review"]["canExecute"] = Value::Bool(false);
        assert!(validate_review_executable(&retained, "dry_run")
            .unwrap_err()
            .contains("review_not_executable"));
    }

    struct FakeRuntime {
        requests: Mutex<Vec<(String, Value)>>,
        result: Result<Value, String>,
    }

    impl RuntimeRequester for FakeRuntime {
        fn request(&self, request_type: &str, payload: Value) -> Result<Value, String> {
            self.requests
                .lock()
                .unwrap()
                .push((request_type.into(), payload));
            self.result.clone()
        }
    }

    struct ReplacingPlatformToolsRuntime<'a> {
        state: &'a AppState,
        inventory: Value,
        requests: Mutex<Vec<(String, Value)>>,
    }

    impl RuntimeRequester for ReplacingPlatformToolsRuntime<'_> {
        fn request(&self, request_type: &str, payload: Value) -> Result<Value, String> {
            self.requests
                .lock()
                .unwrap()
                .push((request_type.to_string(), payload));
            assert_eq!(request_type, "listAdbDevices");
            self.state.adb.lock().unwrap().remove().unwrap();
            Ok(self.inventory.clone())
        }
    }

    #[test]
    fn preflight_inventory_keeps_its_captured_adb_revision_when_tools_change_during_request() {
        let (_temp, app) = test_app(
            Mutex::new(ExecutionHandleStore::default()),
            Mutex::new(SessionHandles::default()),
            Mutex::new(RootQualificationStore::default()),
        );
        let state = app.state::<AppState>();
        let platform_tools = crate::commands::AdbRuntimeSnapshot {
            adb_path: "captured-adb-path".to_string(),
            revision: state.adb.lock().unwrap().revision(),
        };
        let runtime = ReplacingPlatformToolsRuntime {
            state: &state,
            inventory: supported_inventory("old-platform-tools-transport"),
            requests: Mutex::new(Vec::new()),
        };

        let snapshot = request_preflight_inventory(&state, &runtime, &platform_tools)
            .expect("the runtime inventory request should complete");

        assert_eq!(
            runtime.requests.lock().unwrap()[0].1["adbPath"],
            platform_tools.adb_path
        );
        assert_eq!(snapshot.platform_tools, platform_tools);
        let error = crate::commands::reconcile_inventory_snapshot_with_state_and_hook(
            &state,
            &snapshot.inventory,
            snapshot.runtime_generation,
            snapshot.platform_tools.revision,
            || {},
        )
        .expect_err("the old path's inventory must not commit under the new revision");
        assert!(error.contains("platform_tools_revision_stale"));
        assert!(state
            .handles
            .lock()
            .unwrap()
            .qualification_devices()
            .is_empty());
    }

    pub(crate) fn preflight_inventory_commit_for_test(
        state: &AppState,
        inventory: Value,
        after_product_commit: impl FnOnce(),
    ) -> Result<(), String> {
        let runtime = FakeRuntime {
            requests: Mutex::new(Vec::new()),
            result: Ok(inventory),
        };
        let platform_tools = crate::commands::AdbRuntimeSnapshot {
            adb_path: "test-adb".to_string(),
            revision: state.adb.lock().unwrap().revision(),
        };
        let snapshot = request_preflight_inventory(state, &runtime, &platform_tools)
            .map_err(|_| device_disconnected())?;
        crate::commands::reconcile_inventory_snapshot_with_state_and_hook(
            state,
            &snapshot.inventory,
            snapshot.runtime_generation,
            snapshot.platform_tools.revision,
            after_product_commit,
        )
        .map_err(|_| device_disconnected())
        .map(|_| ())
    }

    pub(crate) fn poll_simulated_runtime_loss_for_test(
        state: &AppState,
        after_store_reset: impl FnOnce(),
    ) -> Result<Value, String> {
        let mapping = {
            let mut executions = state.executions.lock().unwrap();
            executions.reserve_start(ExecutionKind::Simulated).unwrap();
            executions.bind_started(
                ExecutionKind::Simulated,
                "sidecar-simulated-loss".into(),
                "review-simulated-loss".into(),
                review(),
            )
        };
        let runtime = FakeRuntime {
            requests: Mutex::new(Vec::new()),
            result: Err(json!({ "code": "runtime_session_lost" }).to_string()),
        };
        get_simulated_execution_events_with_runtime(
            state,
            &runtime,
            &mapping.public_handle,
            0,
            || true,
            after_store_reset,
        )
    }

    struct ScriptedRuntime {
        requests: Mutex<Vec<(String, Value)>>,
        responses: Mutex<Vec<Result<Value, String>>>,
    }

    impl RuntimeRequester for ScriptedRuntime {
        fn request(&self, request_type: &str, payload: Value) -> Result<Value, String> {
            self.requests
                .lock()
                .unwrap()
                .push((request_type.to_string(), payload));
            self.responses.lock().unwrap().remove(0)
        }
    }

    struct ReplaceMappingWhenTerminalRuntime<'a> {
        state: &'a AppState,
        stale_handle: String,
        terminal_response: Value,
        requests: Mutex<usize>,
        replacement_handle: Mutex<Option<String>>,
    }

    impl RuntimeRequester for ReplaceMappingWhenTerminalRuntime<'_> {
        fn request(&self, request_type: &str, _payload: Value) -> Result<Value, String> {
            assert_eq!(request_type, "getExecution");
            *self.requests.lock().unwrap() += 1;
            let mut executions = self.state.executions.lock().unwrap();
            assert!(executions
                .forget_mapping(ExecutionKind::Real, &self.stale_handle)
                .is_some());
            executions.reserve_start(ExecutionKind::Real).unwrap();
            let replacement = executions.bind_started(
                ExecutionKind::Real,
                "newer-sidecar-execution".to_string(),
                "newer-review".to_string(),
                review(),
            );
            *self.replacement_handle.lock().unwrap() = Some(replacement.public_handle);
            Ok(self.terminal_response.clone())
        }
    }

    struct TerminalDuringPollRuntime<'a> {
        executions: &'a Mutex<ExecutionHandleStore>,
        execution_handle: &'a str,
        response: Value,
    }

    impl RuntimeRequester for TerminalDuringPollRuntime<'_> {
        fn request(&self, request_type: &str, _payload: Value) -> Result<Value, String> {
            assert_eq!(request_type, "getExecutionEvents");
            let mut executions = self.executions.lock().unwrap();
            assert!(executions.mark_terminal_with_report(
                ExecutionKind::Real,
                self.execution_handle,
                json!({
                    "status": "failed",
                    "finishedAt": "2026-10-03T10:02:00Z",
                    "latestSequence": 8,
                    "recipes": [],
                    "errors": [],
                    "warnings": []
                }),
                json!({ "status": "ready" }),
            ));
            Ok(self.response.clone())
        }
    }

    /// Build one application state around the exact authoritative stores a
    /// test prepared, so the product terminal monitor and the qualification
    /// session can be driven through the same process-wide seams production
    /// uses.
    fn test_app(
        executions: Mutex<ExecutionHandleStore>,
        handles: Mutex<SessionHandles>,
        root_qualification: Mutex<RootQualificationStore>,
    ) -> (tempfile::TempDir, tauri::App<tauri::test::MockRuntime>) {
        test_app_with_qualification(
            executions,
            handles,
            root_qualification,
            crate::qualification_repository::QualificationRepositoryProvider::default(),
        )
    }

    fn test_app_with_qualification(
        executions: Mutex<ExecutionHandleStore>,
        handles: Mutex<SessionHandles>,
        root_qualification: Mutex<RootQualificationStore>,
        qualification_repository: crate::qualification_repository::QualificationRepositoryProvider,
    ) -> (tempfile::TempDir, tauri::App<tauri::test::MockRuntime>) {
        let temp = tempfile::tempdir().expect("test app directory should be created");
        let app_root = temp.path();
        let app = tauri::test::mock_app();
        let catalog = crate::catalog::CatalogDescriptor::for_test()
            .expect("the repository catalog should be available to execution tests");
        let app_state = AppState {
            sidecar: SidecarState::new(app_root.join("sidecar-cache")),
            catalog: Ok(catalog),
            qualification_repository,
            qualification_transition_gate: crate::commands::QualificationTransitionGate::new(),
            adb: Mutex::new(crate::adb::AdbManager::new(app_root.join("platform-tools"))),
            platform_tools_selections: Mutex::new(
                crate::commands::PlatformToolsSelectionStore::default(),
            ),
            input_contracts: Mutex::new(crate::commands::InputContractSnapshot::default()),
            handles,
            root_qualification,
            executions,
            qualification_sessions: Mutex::new(
                crate::qualification_session::QualificationSessionStore::default(),
            ),
            saved_configurations: Mutex::new(
                crate::saved_configurations::SavedConfigurationStore::load(
                    app_root.join("recent-configurations.json"),
                ),
            ),
            recovery: Mutex::new(crate::recovery::RecoveryStore::load(
                app_root.join("recovery-draft.json"),
                app_root.join("session-active.marker"),
            )),
            support: Mutex::new(crate::support::SupportStore::new(
                app_root.join("support-cache"),
            )),
            updates: crate::updates::UpdateService::from_production_document()
                .expect("test update trust should be available"),
            update_activity: crate::updates::ActivityGate::default(),
        };
        assert!(app.manage(app_state));
        (temp, app)
    }

    fn select_test_profile(state: &AppState) {
        let mut handles = state.handles.lock().unwrap();
        let Some(device) = handles.single_available_device_handle() else {
            return;
        };
        let Ok(binding) = crate::commands::profile_binding(state, &handles, &device) else {
            return;
        };
        let view = handles
            .profile_selection
            .observe(binding, match_result("profile.test"), true);
        let selection = view["selectionHandle"].as_str().unwrap();
        handles.bind_test_reviews_to_profile_selection(&device, selection);
    }

    fn align_test_adb_revision(state: &AppState, expected_revision: u64) {
        let mut adb = state.adb.lock().unwrap();
        while adb.revision() < expected_revision {
            adb.remove()
                .expect("the test ADB manager should advance its revision");
        }
        assert_eq!(adb.revision(), expected_revision);
        drop(adb);
        select_test_profile(state);
    }

    fn supported_inventory(transport_id: &str) -> Value {
        json!({
            "devices": [{
                "serial": "sensitive-serial",
                "state": "available",
                "model": "Pocket S",
                "transportId": transport_id,
            }]
        })
    }

    fn supported_qualification() -> Value {
        json!({
            "state": "online",
            "androidMajor": 14,
            "androidApiLevel": 33,
            "abi": "arm64-v8a",
            "storage": "available",
            "packageManager": "available",
            "activityManager": "available",
        })
    }

    fn match_result(profile_id: &str) -> Value {
        json!({
            "profiles": [{"profileId": profile_id, "profileName":"Test profile", "generic":false,"eligibility":"eligible","plans":[{"planId":"test-plan"}]}],
            "resolutionStatus":"resolved", "selectedProfileId":profile_id,
            "confidence": "high",
            "recommendedPlanId": "test-plan",
            "requiresExplicitChoice": false,
            "candidates": [{
                "planId": "test-plan",
                "profileId": profile_id,
                "name": "Test plan",
                "description": null,
                "profileName": "Test profile",
                "confidence": "high",
                "reasons": [],
                "requiresExplicitChoice": false,
                "selectionMode": "automatic",
            }],
            "safeGenericPlans": [],
            "blankSetupPlans": [],
            "blocked": false,
            "blockReason": null,
        })
    }

    fn target_facts() -> Value {
        json!({
            "manufacturer": "AYANEO",
            "model": "Pocket S",
            "android_api_level": 33,
        })
    }

    fn prepared_real_review(
        root_required: bool,
    ) -> (Mutex<SessionHandles>, Mutex<RootQualificationStore>, String) {
        prepared_real_review_with_epoch(root_required, None)
    }

    fn prepared_real_review_with_epoch(
        root_required: bool,
        session_epoch: Option<u64>,
    ) -> (Mutex<SessionHandles>, Mutex<RootQualificationStore>, String) {
        let handles = Mutex::new(SessionHandles::default());
        let root = Mutex::new(RootQualificationStore::default());
        let handle = {
            let mut handles = handles.lock().unwrap();
            handles
                .update_devices(&supported_inventory("transport-1"))
                .unwrap();
            handles.single_available_device_handle().unwrap()
        };
        let setup_runtime = FakeRuntime {
            requests: Mutex::new(Vec::new()),
            result: Ok(supported_qualification()),
        };
        let mut setup_request =
            |request_type: &str, payload: Value| setup_runtime.request(request_type, payload);
        let context = crate::device_observation::qualify_reconciled_current_with_runtime(
            &handles,
            &root,
            "/trusted/adb",
            1,
            2,
            Some(&handle),
            &mut setup_request,
        )
        .unwrap()
        .context
        .unwrap();
        let mut retained = review();
        retained.device_handle = handle;
        let mut context = context;
        if let Some(session_epoch) = session_epoch {
            context.session_epoch = session_epoch;
        }
        retained.qualification_context = Some(context);
        if root_required {
            retained.response["plan"]["runtime_capabilities"] = json!({
                "root_shell": true,
                "app_data_write": true,
            });
            retained.response["plan"]["steps"] = json!([{
                "id": "recipe.one/extract",
                "recipe_ref": "recipe.one",
                "type": "extract_archive",
                "name": "Extract",
                "note": "Extract",
                "dependencies": [],
                "constraints": { "capabilities": [], "conflicts_with": [] },
                "params": {
                    "extract_on": { "value": "device" },
                    "dest": { "value": "/data/data/com.example.app/extracted" }
                },
                "skip_if": [],
                "verify": []
            }]);
            retained.plan_digest = canonical_json_digest(&retained.response["plan"]).unwrap();
        }
        handles
            .lock()
            .unwrap()
            .set_facts(&retained.device_handle, target_facts())
            .unwrap();
        let review_handle = handles.lock().unwrap().insert_review(retained);
        (handles, root, review_handle)
    }

    fn add_setup_location_binding(
        handles: &Mutex<SessionHandles>,
        review_handle: &str,
    ) -> (String, u64) {
        let (mut retained, session_epoch) = {
            let mut handles = handles.lock().unwrap();
            let retained = handles.review(review_handle).unwrap().clone();
            let session_epoch = handles
                .device(&retained.device_handle)
                .unwrap()
                .session_epoch;
            (retained, session_epoch)
        };
        retained.response["plan"]["copy_commit_snapshots"] = json!([{
            "setupLocationBinding": { "sessionEpoch": session_epoch }
        }]);
        retained.plan_digest = canonical_json_digest(&retained.response["plan"]).unwrap();

        let mut handles = handles.lock().unwrap();
        handles.discard_review(review_handle).unwrap();
        let review_handle = handles.insert_review(retained);
        (review_handle, session_epoch)
    }

    fn active_setup_location_execution() -> (
        ExecutionHandleStore,
        Mutex<SessionHandles>,
        Mutex<RootQualificationStore>,
        String,
        SetupLocationExecutionLease,
    ) {
        let (handles, root, review_handle) = prepared_real_review(false);
        let (review_handle, session_epoch) = add_setup_location_binding(&handles, &review_handle);
        let snapshot = handles
            .lock()
            .unwrap()
            .review(&review_handle)
            .unwrap()
            .clone();
        let lease = SetupLocationExecutionLease {
            attempt_sequence: 7,
            device_handle: snapshot.device_handle.clone(),
            session_epoch,
            runtime_generation: 1,
            plan_id: snapshot.response["plan"]["id"]
                .as_str()
                .unwrap()
                .to_string(),
            plan_digest: snapshot.plan_digest.clone(),
        };
        let mut executions = ExecutionHandleStore::default();
        executions.reserve_start(ExecutionKind::Real).unwrap();
        executions.set_test_setup_location_lease(lease.clone());
        let mapping = executions.bind_started(
            ExecutionKind::Real,
            "sidecar-setup-location".to_string(),
            review_handle,
            snapshot,
        );
        (executions, handles, root, mapping.public_handle, lease)
    }

    #[test]
    fn real_worker_uncertainty_retains_setup_location_lease() {
        let (mut executions, _handles, _root, execution_handle, lease) =
            active_setup_location_execution();
        let report = json!({
            "errors": [{ "code": "execution_operation_uncertain" }]
        });

        assert!(executions.mark_terminal_with_report(
            ExecutionKind::Real,
            &execution_handle,
            report,
            json!({}),
        ));
        assert_eq!(executions.setup_location_lease(), Some(lease));
    }

    fn run_integrated_case(
        review_handle: &str,
        handles: &Mutex<SessionHandles>,
        root: &Mutex<RootQualificationStore>,
        inventory: Value,
        qualification: Option<Value>,
        runtime_generation: u64,
        platform_tools_revision: u64,
    ) -> (Result<Value, String>, usize) {
        let mut responses = vec![Ok(inventory)];
        if let Some(qualification) = qualification {
            responses.push(Ok(target_facts()));
            responses.push(Ok(qualification));
            responses.push(Ok(
                json!({ "execution": { "executionId": "sidecar-real" } }),
            ));
        }
        let runtime = ScriptedRuntime {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(responses),
        };
        let mut executions = ExecutionHandleStore::default();
        executions
            .reserve_start(ExecutionKind::Real)
            .expect("integrated preflight owns the real start reservation");
        let platform_tools = PlatformToolsSnapshot {
            adb_path: "/trusted/adb",
            runtime_generation,
            platform_tools_revision,
        };
        let result = start_real_execution_inner_with_runtime(
            review_handle,
            None,
            handles,
            root,
            &mut executions,
            &runtime,
            &platform_tools,
        );
        let starts = runtime
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(request_type, _)| request_type == "startExecution")
            .count();
        (result, starts)
    }

    #[test]
    fn terminal_real_retrieval_invalidates_only_the_affected_identity_authority_once() {
        let inventory = json!({
            "devices": [
                {
                    "serial": "sensitive-serial",
                    "state": "available",
                    "model": "Pocket S",
                    "transportId": "transport-affected"
                },
                {
                    "serial": "unrelated-serial",
                    "state": "available",
                    "model": "Pocket Other",
                    "transportId": "transport-unrelated"
                }
            ]
        });
        let handles = Mutex::new(SessionHandles::default());
        let root = Mutex::new(RootQualificationStore::default());
        let (affected_handle, unrelated_handle) = {
            let mut handles = handles.lock().unwrap();
            handles.update_devices(&inventory).unwrap();
            let devices = handles.qualification_devices();
            let affected = devices
                .iter()
                .find(|device| device.serial == "sensitive-serial")
                .unwrap()
                .handle
                .clone();
            let unrelated = devices
                .iter()
                .find(|device| device.serial == "unrelated-serial")
                .unwrap()
                .handle
                .clone();
            handles
                .set_facts(&affected, target_facts())
                .expect("affected facts should be retained");
            handles
                .set_facts(
                    &unrelated,
                    json!({
                        "manufacturer": "Other",
                        "model": "Pocket Other",
                        "android_api_level": 33,
                    }),
                )
                .expect("unrelated facts should be retained");
            (affected, unrelated)
        };
        let affected_context = crate::device_observation::QualificationContextKey::new(
            &affected_handle,
            1,
            2,
            3,
            4,
            "affected-capabilities",
        );
        let unrelated_context = crate::device_observation::QualificationContextKey::new(
            &unrelated_handle,
            1,
            2,
            3,
            4,
            "unrelated-capabilities",
        );
        let (
            affected_review_handle,
            unrelated_review_handle,
            affected_review,
            affected_key,
            unrelated_key,
        ) = {
            let mut handles = handles.lock().unwrap();
            handles.set_qualification_context(affected_context.clone());
            handles.set_qualification_context(unrelated_context.clone());

            let mut affected_review = launch_review();
            affected_review.device_handle = affected_handle.clone();
            affected_review.qualification_context = Some(affected_context.clone());
            let affected_review_handle = handles.insert_review(affected_review.clone());

            let mut unrelated_review = review();
            unrelated_review.device_handle = unrelated_handle.clone();
            unrelated_review.qualification_context = Some(unrelated_context.clone());
            let unrelated_review_handle = handles.insert_review(unrelated_review);

            (
                affected_review_handle,
                unrelated_review_handle,
                affected_review,
                RootQualificationKey::from_context(&affected_context),
                RootQualificationKey::from_context(&unrelated_context),
            )
        };
        let late_attempt = {
            let mut root = root.lock().unwrap();
            let completed_affected = root.begin(affected_key.clone()).unwrap();
            assert!(root.complete(completed_affected, RootQualificationState::Granted));
            let completed_unrelated = root.begin(unrelated_key.clone()).unwrap();
            assert!(root.complete(completed_unrelated, RootQualificationState::Granted));
            assert_eq!(
                root.get(&affected_key),
                Some(RootQualificationState::Granted)
            );
            assert_eq!(
                root.get(&unrelated_key),
                Some(RootQualificationState::Granted)
            );
            root.begin(affected_key.clone()).unwrap()
        };

        let executions = Mutex::new(ExecutionHandleStore::default());
        let execution_handle = {
            let mut executions = executions.lock().unwrap();
            executions.reserve_start(ExecutionKind::Real).unwrap();
            executions
                .bind_started(
                    ExecutionKind::Real,
                    "sidecar-terminal".to_string(),
                    affected_review_handle.clone(),
                    affected_review,
                )
                .public_handle
                .clone()
        };
        let terminal_response = || {
            Ok(json!({
                "execution": {
                    "executionId": "sidecar-terminal",
                    "status": "failed",
                    "errors": [{
                        "code": "device_identity_changed",
                        "message": POST_OPERATION_IDENTITY_FAILURE_MARKER
                    }],
                    "recipes": []
                }
            }))
        };
        let runtime = ScriptedRuntime {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(vec![terminal_response(), terminal_response()]),
        };
        let generation_before = handles.lock().unwrap().device_generation();
        let affected_epoch_before = handles
            .lock()
            .unwrap()
            .session_epoch_for_test(&affected_handle)
            .unwrap();

        let (_temp, app) = test_app(executions, handles, root);
        let state = app.state::<AppState>();
        let handles = &state.handles;
        let root = &state.root_qualification;
        let executions = &state.executions;
        let event = monitor_real_terminal(&execution_handle, &state, &runtime, &mut |_| {});
        assert!(
            matches!(event, Some(RealExecutionMonitorEvent::Terminal { .. })),
            "the monitor must retain the authoritative terminal transition"
        );
        let first = get_real_execution_inner_with_runtime(&execution_handle, executions, &runtime)
            .expect("first terminal retrieval should succeed");
        assert_eq!(first["status"], "failed");
        assert_eq!(first["terminal"], true);
        assert!(!first.to_string().contains("sensitive-serial"));

        let generation_after_first = handles.lock().unwrap().device_generation();
        assert!(generation_after_first > generation_before);
        let mut handles_after_first = handles.lock().unwrap();
        assert!(handles_after_first.device(&affected_handle).is_err());
        assert!(handles_after_first.facts(&affected_handle).is_err());
        assert!(handles_after_first
            .qualification_context(&affected_handle)
            .is_none());
        assert!(handles_after_first
            .review(&affected_review_handle)
            .unwrap_err()
            .contains("review_stale"));
        assert!(handles_after_first.device(&unrelated_handle).is_ok());
        assert!(handles_after_first.facts(&unrelated_handle).is_ok());
        assert_eq!(
            handles_after_first.qualification_context(&unrelated_handle),
            Some(unrelated_context.clone())
        );
        assert!(handles_after_first.review(&unrelated_review_handle).is_ok());
        drop(handles_after_first);
        assert!(
            handles
                .lock()
                .unwrap()
                .session_epoch_for_test(&affected_handle)
                .unwrap()
                > affected_epoch_before
        );
        let affected_epoch_after_first = handles
            .lock()
            .unwrap()
            .session_epoch_for_test(&affected_handle)
            .unwrap();
        let root_after_first = root.lock().unwrap();
        assert_eq!(root_after_first.get(&affected_key), None);
        assert_eq!(
            root_after_first.get(&unrelated_key),
            Some(RootQualificationState::Granted)
        );
        drop(root_after_first);
        assert!(!root
            .lock()
            .unwrap()
            .complete(late_attempt, RootQualificationState::Granted));
        assert!(executions
            .lock()
            .unwrap()
            .mapping(ExecutionKind::Real, &execution_handle, "missing")
            .is_ok());

        let repeated = monitor_real_terminal(&execution_handle, &state, &runtime, &mut |_| {});
        assert!(
            repeated.is_none(),
            "an authoritative terminal transition must never be retained twice"
        );
        assert_eq!(
            handles.lock().unwrap().device_generation(),
            generation_after_first
        );
        assert_eq!(
            handles
                .lock()
                .unwrap()
                .session_epoch_for_test(&affected_handle),
            Some(affected_epoch_after_first)
        );
        assert!(handles.lock().unwrap().device(&unrelated_handle).is_ok());
        assert_eq!(
            root.lock().unwrap().get(&unrelated_key),
            Some(RootQualificationState::Granted)
        );

        let mapping = executions
            .lock()
            .unwrap()
            .mapping(ExecutionKind::Real, &execution_handle, "missing")
            .unwrap();
        let report = terminal_response().unwrap()["execution"].clone();
        let public_before_export = project_real_snapshot(&mapping, &report);
        let generation_before_export = handles.lock().unwrap().device_generation();
        let epoch_before_export = handles
            .lock()
            .unwrap()
            .session_epoch_for_test(&affected_handle);
        let document = execution_report_document(
            &mapping,
            &report,
            &public_before_export,
            json!({ "status": "ready" }),
        );
        let repeated_document = execution_report_document(
            &mapping,
            &report,
            &project_real_snapshot(&mapping, &report),
            json!({ "status": "ready" }),
        );
        assert_eq!(document, repeated_document);
        assert!(!document.to_string().contains("sensitive-serial"));
        assert!(!document
            .to_string()
            .contains(POST_OPERATION_IDENTITY_FAILURE_MARKER));
        assert_eq!(
            handles.lock().unwrap().device_generation(),
            generation_before_export
        );
        assert_eq!(
            handles
                .lock()
                .unwrap()
                .session_epoch_for_test(&affected_handle),
            epoch_before_export
        );
        assert!(executions
            .lock()
            .unwrap()
            .mapping(ExecutionKind::Real, &execution_handle, "missing")
            .is_ok());
    }

    #[test]
    fn terminal_root_failure_invalidates_only_root_reviews_for_single_device_once() {
        let (handles, root, root_review_handle) = prepared_real_review(true);
        let (device_handle, context, root_review) = {
            let mut handles = handles.lock().unwrap();
            let root_review = handles.review(&root_review_handle).unwrap().clone();
            let device_handle = root_review.device_handle.clone();
            let context = root_review
                .qualification_context
                .clone()
                .expect("prepared root review should retain qualification context");
            let mut non_root_review = review();
            non_root_review.device_handle = device_handle.clone();
            non_root_review.qualification_context = Some(context.clone());
            let non_root_handle = handles.insert_review(non_root_review);
            (device_handle, context, (root_review, non_root_handle))
        };
        let non_root_handle = root_review.1;
        let root_review = root_review.0;
        let root_key = RootQualificationKey::from_context(&context);
        handles
            .lock()
            .unwrap()
            .set_facts(&device_handle, target_facts())
            .expect("prepared device facts should be retained");
        let late_attempt = {
            let mut root = root.lock().unwrap();
            let attempt = root.begin(root_key.clone()).unwrap();
            assert!(root.complete(attempt, RootQualificationState::Granted));
            root.begin(root_key.clone()).unwrap()
        };

        let executions = Mutex::new(ExecutionHandleStore::default());
        let execution_handle = {
            let mut executions = executions.lock().unwrap();
            executions.reserve_start(ExecutionKind::Real).unwrap();
            executions
                .bind_started(
                    ExecutionKind::Real,
                    "sidecar-root-terminal".to_string(),
                    root_review_handle.clone(),
                    root_review,
                )
                .public_handle
                .clone()
        };
        let terminal_response = || {
            Ok(json!({
                "execution": {
                    "executionId": "sidecar-root-terminal",
                    "status": "failed",
                    "errors": [{
                        "code": "root_authority_revoked",
                        "message": "private root detail"
                    }],
                    "recipes": []
                }
            }))
        };
        let runtime = ScriptedRuntime {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(vec![terminal_response(), terminal_response()]),
        };
        let generation_before = handles.lock().unwrap().device_generation();
        let (_temp, app) = test_app(executions, handles, root);
        let state = app.state::<AppState>();
        let handles = &state.handles;
        let root = &state.root_qualification;
        let executions = &state.executions;
        let event = monitor_real_terminal(&execution_handle, &state, &runtime, &mut |_| {});
        assert!(
            matches!(event, Some(RealExecutionMonitorEvent::Terminal { .. })),
            "the monitor must retain the authoritative terminal transition"
        );
        let first = get_real_execution_inner_with_runtime(&execution_handle, executions, &runtime)
            .expect("first root terminal retrieval should succeed");
        assert_eq!(first["status"], "failed");
        assert_eq!(first["errors"][0]["remediation"]["kind"], "requalify_root");
        assert!(!first.to_string().contains("private root detail"));
        assert_eq!(
            handles.lock().unwrap().device_generation(),
            generation_before
        );
        assert!(handles.lock().unwrap().device(&device_handle).is_ok());
        assert!(handles.lock().unwrap().facts(&device_handle).is_ok());
        assert_eq!(
            handles
                .lock()
                .unwrap()
                .qualification_context(&device_handle),
            Some(context.clone())
        );
        assert!(handles
            .lock()
            .unwrap()
            .review(&root_review_handle)
            .unwrap_err()
            .contains("root_authority_changed"));
        assert!(handles.lock().unwrap().review(&non_root_handle).is_ok());
        assert_eq!(root.lock().unwrap().get(&root_key), None);
        assert!(!root
            .lock()
            .unwrap()
            .complete(late_attempt, RootQualificationState::Granted));

        let repeated = monitor_real_terminal(&execution_handle, &state, &runtime, &mut |_| {});
        assert!(
            repeated.is_none(),
            "an authoritative terminal transition must never be retained twice"
        );
        assert_eq!(
            handles.lock().unwrap().device_generation(),
            generation_before
        );
        assert!(handles.lock().unwrap().review(&non_root_handle).is_ok());
    }

    #[test]
    fn terminal_root_failure_invalidates_only_root_reviews_once() {
        let inventory = json!({
            "devices": [
                {
                    "serial": "sensitive-serial",
                    "state": "available",
                    "model": "Pocket S",
                    "transportId": "transport-affected"
                },
                {
                    "serial": "unrelated-serial",
                    "state": "available",
                    "model": "Pocket Other",
                    "transportId": "transport-unrelated"
                }
            ]
        });
        let handles = Mutex::new(SessionHandles::default());
        let root = Mutex::new(RootQualificationStore::default());
        let (affected_handle, unrelated_handle) = {
            let mut handles = handles.lock().unwrap();
            handles.update_devices(&inventory).unwrap();
            let devices = handles.qualification_devices();
            let affected = devices
                .iter()
                .find(|device| device.serial == "sensitive-serial")
                .unwrap()
                .handle
                .clone();
            let unrelated = devices
                .iter()
                .find(|device| device.serial == "unrelated-serial")
                .unwrap()
                .handle
                .clone();
            handles
                .set_facts(&affected, target_facts())
                .expect("affected facts should be retained");
            handles
                .set_facts(
                    &unrelated,
                    json!({
                        "manufacturer": "Other",
                        "model": "Pocket Other",
                        "android_api_level": 33,
                    }),
                )
                .expect("unrelated facts should be retained");
            (affected, unrelated)
        };
        let affected_context = crate::device_observation::QualificationContextKey::new(
            &affected_handle,
            1,
            2,
            3,
            4,
            "affected-capabilities",
        );
        let unrelated_context = crate::device_observation::QualificationContextKey::new(
            &unrelated_handle,
            1,
            2,
            3,
            4,
            "unrelated-capabilities",
        );
        let root_review_for = |device_handle: &str,
                               context: &crate::device_observation::QualificationContextKey,
                               input_bound_destination: bool| {
            let mut retained = review();
            retained.device_handle = device_handle.to_string();
            retained.qualification_context = Some(context.clone());
            retained.response["plan"]["runtime_capabilities"] = json!({
                "adb_available": true,
                "apk_install": true,
                "shared_storage_write": true,
                "app_launch": true,
                "shell_command": true,
                "package_remove_for_user": false,
                "root_shell": true,
                "app_data_write": true,
            });
            retained.response["plan"]["inputs"] = if input_bound_destination {
                json!([{
                    "id": "destination",
                    "value": {
                        "type": "device_path",
                        "value": "/data/data/com.example.app/files",
                        "location": "device"
                    }
                }])
            } else {
                json!([])
            };
            retained.response["plan"]["steps"] = json!([{
                "id": "recipe.one/root-copy",
                "recipe_ref": "recipe.one",
                "type": "copy_files",
                "name": "Root copy",
                "note": "Root copy",
                "dependencies": [],
                "constraints": { "capabilities": [], "conflicts_with": [] },
                "params": {
                    "source": {
                        "value": {
                            "type": "file_path",
                            "value": "fixture.txt",
                            "location": "host"
                        }
                    },
                    "dest": if input_bound_destination {
                        json!({ "ref": "inputs.destination" })
                    } else {
                        json!({ "value": "/data/data/com.example.app/files" })
                    },
                    "copy_policy": { "value": "merge" }
                },
                "skip_if": [],
                "verify": []
            }]);
            retained.plan_digest = canonical_json_digest(&retained.response["plan"]).unwrap();
            retained
        };
        let non_root_review_for =
            |device_handle: &str, context: &crate::device_observation::QualificationContextKey| {
                let mut retained = review();
                retained.device_handle = device_handle.to_string();
                retained.qualification_context = Some(context.clone());
                retained
            };
        let (
            originating_root_review_handle,
            second_affected_root_review_handle,
            input_bound_affected_root_review_handle,
            affected_non_root_review_handle,
            unrelated_root_review_handle,
            unrelated_non_root_review_handle,
            originating_root_review,
        ) = {
            let mut handles = handles.lock().unwrap();
            handles.set_qualification_context(affected_context.clone());
            handles.set_qualification_context(unrelated_context.clone());
            let originating_root_review =
                root_review_for(&affected_handle, &affected_context, true);
            let originating_root_review_handle =
                handles.insert_review(originating_root_review.clone());
            let second_affected_root_review_handle =
                handles.insert_review(root_review_for(&affected_handle, &affected_context, false));
            let input_bound_affected_root_review_handle =
                handles.insert_review(root_review_for(&affected_handle, &affected_context, true));
            let affected_non_root_review_handle =
                handles.insert_review(non_root_review_for(&affected_handle, &affected_context));
            let unrelated_root_review_handle = handles.insert_review(root_review_for(
                &unrelated_handle,
                &unrelated_context,
                false,
            ));
            let unrelated_non_root_review_handle =
                handles.insert_review(non_root_review_for(&unrelated_handle, &unrelated_context));
            (
                originating_root_review_handle,
                second_affected_root_review_handle,
                input_bound_affected_root_review_handle,
                affected_non_root_review_handle,
                unrelated_root_review_handle,
                unrelated_non_root_review_handle,
                originating_root_review,
            )
        };
        let affected_key = RootQualificationKey::from_context(&affected_context);
        let unrelated_key = RootQualificationKey::from_context(&unrelated_context);
        let late_attempt = {
            let mut root = root.lock().unwrap();
            let unrelated_attempt = root.begin(unrelated_key.clone()).unwrap();
            assert!(root.complete(unrelated_attempt, RootQualificationState::Granted));
            let completed_affected = root.begin(affected_key.clone()).unwrap();
            assert!(root.complete(completed_affected, RootQualificationState::Granted));
            root.begin(affected_key.clone()).unwrap()
        };

        let executions = Mutex::new(ExecutionHandleStore::default());
        let execution_handle = {
            let mut executions = executions.lock().unwrap();
            executions.reserve_start(ExecutionKind::Real).unwrap();
            executions
                .bind_started(
                    ExecutionKind::Real,
                    "sidecar-root-terminal-expanded".to_string(),
                    originating_root_review_handle.clone(),
                    originating_root_review,
                )
                .public_handle
                .clone()
        };
        let terminal_response = || {
            Ok(json!({
                "execution": {
                    "executionId": "sidecar-root-terminal-expanded",
                    "status": "failed",
                    "errors": [{
                        "code": "root_authority_revoked",
                        "message": ROOT_AUTHORITY_FAILURE_AFTER_MUTATION_MARKER,
                        "raw": "private root output: su -c id; uid=0; serial=sensitive-serial"
                    }],
                    "recipes": []
                }
            }))
        };
        let runtime = ScriptedRuntime {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(vec![terminal_response(), terminal_response()]),
        };
        let generation_before = handles.lock().unwrap().device_generation();
        let affected_epoch_before = handles
            .lock()
            .unwrap()
            .session_epoch_for_test(&affected_handle)
            .unwrap();
        let unrelated_epoch_before = handles
            .lock()
            .unwrap()
            .session_epoch_for_test(&unrelated_handle)
            .unwrap();
        assert_eq!(
            root.lock().unwrap().get(&affected_key),
            Some(RootQualificationState::Granted)
        );
        assert_eq!(
            root.lock().unwrap().get(&unrelated_key),
            Some(RootQualificationState::Granted)
        );

        let (_temp, app) = test_app(executions, handles, root);
        let state = app.state::<AppState>();
        let handles = &state.handles;
        let root = &state.root_qualification;
        let executions = &state.executions;
        let event = monitor_real_terminal(&execution_handle, &state, &runtime, &mut |_| {});
        assert!(
            matches!(event, Some(RealExecutionMonitorEvent::Terminal { .. })),
            "the monitor must retain the authoritative terminal transition"
        );
        let first = get_real_execution_inner_with_runtime(&execution_handle, executions, &runtime)
            .expect("first expanded root terminal retrieval should succeed");
        assert_eq!(first["status"], "failed");
        assert_eq!(first["errors"][0]["remediation"]["kind"], "requalify_root");
        assert_eq!(first["completion"]["partialChangesPossible"], true);
        for forbidden in [
            "private root output",
            "su -c id",
            "uid=0",
            "sensitive-serial",
        ] {
            assert!(!first.to_string().contains(forbidden), "leaked {forbidden}");
        }
        assert_eq!(
            handles.lock().unwrap().device_generation(),
            generation_before
        );
        assert!(handles.lock().unwrap().device(&affected_handle).is_ok());
        assert_eq!(
            handles.lock().unwrap().facts(&affected_handle).unwrap(),
            &target_facts()
        );
        assert_eq!(
            handles
                .lock()
                .unwrap()
                .qualification_context(&affected_handle),
            Some(affected_context.clone())
        );
        assert_eq!(
            handles
                .lock()
                .unwrap()
                .session_epoch_for_test(&affected_handle),
            Some(affected_epoch_before)
        );
        for review_handle in [
            &originating_root_review_handle,
            &second_affected_root_review_handle,
            &input_bound_affected_root_review_handle,
        ] {
            assert!(handles
                .lock()
                .unwrap()
                .review(review_handle)
                .unwrap_err()
                .contains("root_authority_changed"));
        }
        assert!(handles
            .lock()
            .unwrap()
            .review(&affected_non_root_review_handle)
            .is_ok());
        assert!(handles.lock().unwrap().device(&unrelated_handle).is_ok());
        assert_eq!(
            handles.lock().unwrap().facts(&unrelated_handle).unwrap(),
            &json!({
                "manufacturer": "Other",
                "model": "Pocket Other",
                "android_api_level": 33,
            })
        );
        assert_eq!(
            handles
                .lock()
                .unwrap()
                .qualification_context(&unrelated_handle),
            Some(unrelated_context.clone())
        );
        assert_eq!(
            handles
                .lock()
                .unwrap()
                .session_epoch_for_test(&unrelated_handle),
            Some(unrelated_epoch_before)
        );
        assert!(handles
            .lock()
            .unwrap()
            .review(&unrelated_root_review_handle)
            .is_ok());
        assert!(handles
            .lock()
            .unwrap()
            .review(&unrelated_non_root_review_handle)
            .is_ok());
        assert!(handles
            .lock()
            .unwrap()
            .qualification_devices()
            .iter()
            .any(|device| device.handle == affected_handle && device.serial == "sensitive-serial"));
        assert!(
            handles
                .lock()
                .unwrap()
                .qualification_devices()
                .iter()
                .any(|device| device.handle == unrelated_handle
                    && device.serial == "unrelated-serial")
        );
        assert_eq!(root.lock().unwrap().get(&affected_key), None);
        assert_eq!(
            root.lock().unwrap().get(&unrelated_key),
            Some(RootQualificationState::Granted)
        );
        assert!(!root
            .lock()
            .unwrap()
            .complete(late_attempt, RootQualificationState::Granted));
        let originating_stale_error = handles
            .lock()
            .unwrap()
            .review(&originating_root_review_handle)
            .unwrap_err();
        assert!(executions
            .lock()
            .unwrap()
            .mapping(ExecutionKind::Real, &execution_handle, "missing")
            .is_ok());

        let repeated = monitor_real_terminal(&execution_handle, &state, &runtime, &mut |_| {});
        assert!(
            repeated.is_none(),
            "an authoritative terminal transition must never be retained twice"
        );
        assert_eq!(
            handles.lock().unwrap().device_generation(),
            generation_before
        );
        assert_eq!(
            handles
                .lock()
                .unwrap()
                .session_epoch_for_test(&affected_handle),
            Some(affected_epoch_before)
        );
        assert_eq!(
            handles
                .lock()
                .unwrap()
                .session_epoch_for_test(&unrelated_handle),
            Some(unrelated_epoch_before)
        );
        assert!(handles
            .lock()
            .unwrap()
            .review(&affected_non_root_review_handle)
            .is_ok());
        assert!(handles
            .lock()
            .unwrap()
            .review(&unrelated_root_review_handle)
            .is_ok());
        assert!(handles
            .lock()
            .unwrap()
            .review(&unrelated_non_root_review_handle)
            .is_ok());
        assert_eq!(
            handles
                .lock()
                .unwrap()
                .review(&originating_root_review_handle)
                .unwrap_err(),
            originating_stale_error
        );
        assert_eq!(
            root.lock().unwrap().get(&unrelated_key),
            Some(RootQualificationState::Granted)
        );

        let mapping = executions
            .lock()
            .unwrap()
            .mapping(ExecutionKind::Real, &execution_handle, "missing")
            .unwrap();
        let report = terminal_response().unwrap()["execution"].clone();
        let public = project_real_snapshot(&mapping, &report);
        let document =
            execution_report_document(&mapping, &report, &public, json!({ "status": "ready" }));
        let serialized = document.to_string();
        for forbidden in [
            ROOT_AUTHORITY_FAILURE_AFTER_MUTATION_MARKER,
            "private root output",
            "su -c id",
            "uid=0",
            "serial=sensitive-serial",
        ] {
            assert!(!serialized.contains(forbidden), "leaked {forbidden}");
        }
        assert_eq!(
            handles.lock().unwrap().device_generation(),
            generation_before
        );
        assert_eq!(
            handles
                .lock()
                .unwrap()
                .session_epoch_for_test(&affected_handle),
            Some(affected_epoch_before)
        );
        assert_eq!(
            handles
                .lock()
                .unwrap()
                .session_epoch_for_test(&unrelated_handle),
            Some(unrelated_epoch_before)
        );
        assert_eq!(root.lock().unwrap().get(&affected_key), None);
        assert_eq!(
            root.lock().unwrap().get(&unrelated_key),
            Some(RootQualificationState::Granted)
        );
        assert!(handles
            .lock()
            .unwrap()
            .review(&affected_non_root_review_handle)
            .is_ok());
        assert!(handles
            .lock()
            .unwrap()
            .review(&unrelated_root_review_handle)
            .is_ok());
        assert!(handles
            .lock()
            .unwrap()
            .review(&unrelated_non_root_review_handle)
            .is_ok());
        assert!(executions
            .lock()
            .unwrap()
            .mapping(ExecutionKind::Real, &execution_handle, "missing")
            .is_ok());
    }

    /// Canonical tool runner for tests that never invoke the qualification
    /// tool: the session module only persists and materializes candidates.
    struct NoQualificationToolRunner;

    impl crate::qualification_repository::QualificationToolRunner for NoQualificationToolRunner {
        fn run(&self, _repo_root: &Path, _args: &[String]) -> Result<Vec<u8>, String> {
            Err(
                "terminal-monitor tests must not invoke the canonical qualification tool"
                    .to_string(),
            )
        }
    }

    fn qualification_build_json() -> Value {
        json!({
            "appVersion": "0.1.0",
            "gitCommit": "1".repeat(40),
            "materialBuildDigest": format!("sha256:{}", "a".repeat(64)),
            "realExecutionEnabled": true,
            "qualificationContract": 1,
        })
    }

    fn qualification_session_target() -> crate::qualification_session::QualificationTargetBinding {
        crate::qualification_session::QualificationTargetBinding {
            target_id: "target-test".to_string(),
            profile_id: "profile.test".to_string(),
            manufacturer: "Test".to_string(),
            model: "Device".to_string(),
            android_version: "15".to_string(),
            android_api: 35,
            abi_soc_class: "arm64".to_string(),
            root_state: crate::qualification_mode::QualificationRootState::NonRoot,
            connection_type: crate::qualification_mode::QualificationConnectionType::Usb3,
            firmware_build: "test/build".to_string(),
        }
    }

    fn qualification_session_workflow() -> crate::qualification_mode::QualificationWorkflow {
        crate::qualification_mode::QualificationWorkflow {
            id: "test-workflow".to_string(),
            version: 1,
            purpose: "test".to_string(),
            production_recipes: vec!["test.recipe".to_string()],
            required_capabilities: Vec::new(),
            prerequisites: Vec::new(),
            human_checkpoints: vec![crate::qualification_mode::QualificationWorkflowCheckpoint {
                id: "device_state_verified".to_string(),
                instruction: "Verify the device state".to_string(),
                fact: "device_state".to_string(),
                allowed_outcomes: vec![
                    crate::qualification_mode::QualificationCheckpointOutcome::Pass,
                    crate::qualification_mode::QualificationCheckpointOutcome::Fail,
                    crate::qualification_mode::QualificationCheckpointOutcome::UnableToVerify,
                ],
                required: true,
            }],
            compatibility_dimensions: Vec::new(),
            automated_observations: vec![
                crate::qualification_mode::QualificationWorkflowObservation {
                    id: "execution-report".to_string(),
                    required: true,
                },
            ],
        }
    }

    fn qualification_session_observation() -> crate::device_observation::SelectedDeviceObservation {
        qualification_session_observation_for("device-one")
    }

    fn qualification_session_observation_for(
        device_handle: &str,
    ) -> crate::device_observation::SelectedDeviceObservation {
        crate::device_observation::SelectedDeviceObservation {
            device_handle: device_handle.to_string(),
            session_epoch: Some(1),
            profile_id: Some("profile.test".to_string()),
            manufacturer: Some("Test".to_string()),
            model: Some("Device".to_string()),
            android_version: Some("15".to_string()),
            android_api: Some(35),
            abi_soc_class: Some("arm64".to_string()),
            firmware_build: Some("test/build".to_string()),
            root_state: Some(crate::device_qualification::RootQualificationState::Denied),
        }
    }

    fn qualification_admission_review_for(
        device_handle: &str,
    ) -> crate::qualification_session::ReviewObservation {
        crate::qualification_session::ReviewObservation {
            review_handle: "review-one".to_string(),
            device_handle: device_handle.to_string(),
            device_plan: "test-plan".to_string(),
            selected_recipes: vec!["test.recipe".to_string()],
            target_id: Some("target-test".to_string()),
            manufacturer: Some("Test".to_string()),
            model: Some("Device".to_string()),
            android_api: Some(35),
        }
    }

    /// Bind one real execution mapping for the monitor tests.
    fn bind_monitor_execution(
        executions: &Mutex<ExecutionHandleStore>,
        sidecar_id: &str,
    ) -> String {
        let mut executions = executions.lock().unwrap();
        executions.reserve_start(ExecutionKind::Real).unwrap();
        executions
            .bind_started(
                ExecutionKind::Real,
                sidecar_id.to_string(),
                "review-one".to_string(),
                review(),
            )
            .public_handle
            .clone()
    }

    #[test]
    fn product_terminal_monitor_retries_transient_failures_until_it_resolves() {
        let executions = Mutex::new(ExecutionHandleStore::default());
        let handles = Mutex::new(SessionHandles::default());
        let root = Mutex::new(RootQualificationStore::default());
        let execution_handle = bind_monitor_execution(&executions, "sidecar-retry");
        let runtime = ScriptedRuntime {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(vec![
                Err(safe_error(
                    "execution_status_unavailable",
                    "transient status",
                )),
                Err(safe_error(
                    "execution_status_unavailable",
                    "transient status",
                )),
                Ok(json!({
                    "execution": {
                        "executionId": "sidecar-retry",
                        "status": "succeeded",
                        "recipes": []
                    }
                })),
            ]),
        };
        let (_temp, app) = test_app(executions, handles, root);
        let state = app.state::<AppState>();
        let mut waits = Vec::new();
        let event = monitor_real_terminal(&execution_handle, &state, &runtime, &mut |interval| {
            waits.push(interval)
        });

        assert!(
            matches!(event, Some(RealExecutionMonitorEvent::Terminal { .. })),
            "the monitor must keep observing until the execution is resolved"
        );
        assert_eq!(
            waits,
            vec![Duration::from_secs(2), Duration::from_secs(4)],
            "transient failures must back off instead of giving up"
        );
        assert!(state
            .executions
            .lock()
            .unwrap()
            .terminal_retained(ExecutionKind::Real, &execution_handle));
        assert!(monitor_resolution_message(&event.unwrap()).contains(&execution_handle));
    }

    #[test]
    fn runtime_loss_keeps_an_active_execution_blocked_until_quiescence() {
        let executions = Mutex::new(ExecutionHandleStore::default());
        let handles = Mutex::new(SessionHandles::default());
        let root = Mutex::new(RootQualificationStore::default());
        let execution_handle = bind_monitor_execution(&executions, "sidecar-lost");
        let (_temp, app) = test_app(executions, handles, root);
        let state = app.state::<AppState>();

        let error = recover_from_real_execution_loss(
            &state,
            &execution_handle,
            &safe_error("runtime_session_lost", "the runtime session is gone"),
        )
        .expect_err("an active device operation cannot be retired without quiescence evidence");

        assert!(error.contains("runtime_session_lost"), "{error}");
        let mut executions = state.executions.lock().unwrap();
        assert!(executions.real_in_flight());
        assert!(executions
            .mapping(
                ExecutionKind::Real,
                &execution_handle,
                REAL_EXECUTION_UNAVAILABLE
            )
            .is_ok());
        assert!(executions.reserve_start(ExecutionKind::Real).is_err());
    }

    #[test]
    fn product_terminal_monitor_retries_when_runtime_loss_recovery_fails() {
        let executions = Mutex::new(ExecutionHandleStore::default());
        let handles = Mutex::new(SessionHandles::default());
        let root = Mutex::new(RootQualificationStore::default());
        let execution_handle = bind_monitor_execution(&executions, "sidecar-recovery-retry");
        let runtime = ScriptedRuntime {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(vec![Err(safe_error(
                "runtime_session_lost",
                "the runtime session is gone",
            ))]),
        };
        let (_temp, app) = test_app(executions, handles, root);
        let state = app.state::<AppState>();
        let attempts = std::cell::Cell::new(0);
        let mut waits = Vec::new();

        let monitor_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            monitor_real_terminal_with_loss_recovery(
                &execution_handle,
                &state,
                &runtime,
                &mut |interval| {
                    waits.push(interval);
                    if waits.len() == 3 {
                        panic!("stop after verifying two bounded recovery retries");
                    }
                },
                &mut |state, handle, error| {
                    let attempt = attempts.get() + 1;
                    attempts.set(attempt);
                    if attempt == 1 {
                        Err(safe_error(
                            "execution_recovery_unavailable",
                            "transient recovery failure",
                        ))
                    } else {
                        recover_from_real_execution_loss(state, handle, error)
                    }
                },
            )
        }));

        assert!(
            monitor_result.is_err(),
            "the test wait adapter should stop retrying"
        );
        assert_eq!(
            attempts.get(),
            2,
            "recovery is retried while an active operation lacks quiescence evidence"
        );
        assert_eq!(waits.len(), 3);
        let executions = state.executions.lock().unwrap();
        assert!(executions.real_in_flight());
        assert!(executions
            .mapping(
                ExecutionKind::Real,
                &execution_handle,
                REAL_EXECUTION_UNAVAILABLE
            )
            .is_ok());
        assert_eq!(
            waits,
            vec![
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4)
            ]
        );
        assert!(
            !executions.is_lost(&execution_handle),
            "unproven quiescence leaves the execution blocked rather than resolved"
        );
    }

    #[test]
    fn product_terminal_monitor_resolves_a_disappeared_mapping_and_invalidates_qualification() {
        let (_repository_root, _app_root, app, execution_handle, candidate) =
            begin_monitor_qualification_attempt();
        let state = app.state::<AppState>();
        let runtime = ScriptedRuntime {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(vec![Err(safe_error(
                "execution_status_unavailable",
                "transient status",
            ))]),
        };

        let event = monitor_real_terminal(&execution_handle, &state, &runtime, &mut |_| {
            state
                .executions
                .lock()
                .unwrap()
                .forget_mapping(ExecutionKind::Real, &execution_handle);
        });

        assert!(matches!(
            event,
            Some(RealExecutionMonitorEvent::Lost { .. })
        ));
        assert!(state.executions.lock().unwrap().is_lost(&execution_handle));
        let stored = state
            .qualification_repository
            .get()
            .unwrap()
            .load_candidate(&candidate)
            .unwrap();
        assert_eq!(
            stored.payload.get("runValidity").and_then(Value::as_str),
            Some("invalid"),
            "mapping loss must reach the active qualification attempt as product loss"
        );
    }

    #[test]
    fn terminal_monitor_drops_stale_mapping_before_any_retention_side_effect() {
        let (_repository_root, _app_root, app, execution_handle, candidate, device_handle) =
            begin_monitor_qualification_attempt_with_live_device();
        let state = app.state::<AppState>();
        let (review_handle, root_key) = {
            let mut handles = state.handles.lock().unwrap();
            let mut retained_review = review();
            retained_review.device_handle = device_handle.clone();
            let review_handle = handles.insert_review(retained_review.clone());
            let mut executions = state.executions.lock().unwrap();
            let active = executions.active.as_mut().unwrap();
            active.review_handle = review_handle.clone();
            active.review = retained_review;
            let root_key = RootQualificationKey::new(device_handle.clone(), 1, 1);
            let mut roots = state.root_qualification.lock().unwrap();
            let attempt = roots.begin(root_key.clone()).unwrap();
            assert!(roots.complete(attempt, RootQualificationState::Granted));
            (review_handle, root_key)
        };
        let runtime = ReplaceMappingWhenTerminalRuntime {
            state: &state,
            stale_handle: execution_handle.clone(),
            terminal_response: json!({
                "execution": {
                    "executionId": "sidecar-qualification",
                    "status": "failed",
                    "errors": [{ "code": "device_identity_changed" }],
                    "recipes": []
                }
            }),
            requests: Mutex::new(0),
            replacement_handle: Mutex::new(None),
        };

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            monitor_real_terminal(&execution_handle, &state, &runtime, &mut |_| {
                panic!("a stale terminal result must not retry after losing mapping ownership")
            })
        }));

        assert!(
            result.is_ok(),
            "stale monitor result must exit without retrying"
        );
        assert!(result.unwrap().is_none());
        assert_eq!(*runtime.requests.lock().unwrap(), 1);
        let replacement = runtime
            .replacement_handle
            .lock()
            .unwrap()
            .clone()
            .expect("the newer product execution should remain active");
        let executions = state.executions.lock().unwrap();
        assert!(executions
            .mapping(
                ExecutionKind::Real,
                &replacement,
                REAL_EXECUTION_UNAVAILABLE
            )
            .is_ok());
        assert!(!executions.terminal_retained(ExecutionKind::Real, &execution_handle));
        assert!(!executions
            .launch_actions
            .values()
            .any(|action| action.mapping.public_handle == execution_handle));
        drop(executions);

        let mut handles = state.handles.lock().unwrap();
        assert!(handles.device(&device_handle).is_ok());
        assert!(handles.review(&review_handle).is_ok());
        drop(handles);
        assert_eq!(
            state.root_qualification.lock().unwrap().get(&root_key),
            Some(RootQualificationState::Granted)
        );
        let provider = state.qualification_repository.get().unwrap();
        let persisted = provider.load_session(&candidate).unwrap();
        assert!(persisted.terminal_execution_status.is_none());
        assert_eq!(
            persisted.run_validity,
            crate::qualification_session::RunValidity::Valid
        );
    }

    #[test]
    fn poisoned_execution_store_is_recovered_but_active_mapping_remains_blocked() {
        let (_repository_root, _app_root, app, execution_handle, candidate) =
            begin_monitor_qualification_attempt();
        let state = app.state::<AppState>();
        let poison_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _executions = state.executions.lock().unwrap();
            panic!("poison the execution store for the recovery regression");
        }));
        assert!(poison_result.is_err());
        assert!(state.executions.is_poisoned());
        let runtime = ScriptedRuntime {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(Vec::new()),
        };

        let error = recover_from_real_execution_loss(
            &state,
            &execution_handle,
            &safe_error("runtime_session_lost", "the runtime session is gone"),
        )
        .expect_err("poison recovery cannot discard an active operation without quiescence");

        assert!(error.contains("runtime_session_lost"), "{error}");
        assert!(!state.executions.is_poisoned());
        let executions = state.executions.lock().unwrap();
        assert!(executions.real_in_flight());
        assert!(executions
            .mapping(
                ExecutionKind::Real,
                &execution_handle,
                REAL_EXECUTION_UNAVAILABLE
            )
            .is_ok());
        drop(executions);
        assert!(runtime.requests.lock().unwrap().is_empty());
        let stored = state
            .qualification_repository
            .get()
            .unwrap()
            .load_candidate(&candidate)
            .unwrap();
        assert_eq!(
            stored.payload.get("runValidity").and_then(Value::as_str),
            Some("invalid"),
            "the recovered runtime loss must reach the active qualification attempt"
        );
    }

    #[test]
    fn inventory_commit_cannot_be_overtaken_by_terminal_materialization() {
        let (_repository_root, _app_root, app, execution_handle, candidate, _device_handle) =
            begin_monitor_qualification_attempt_with_live_device();
        let state = app.state::<AppState>();
        let state = &*state;
        let mapping = state
            .executions
            .lock()
            .unwrap()
            .mapping(
                ExecutionKind::Real,
                &execution_handle,
                REAL_EXECUTION_UNAVAILABLE,
            )
            .unwrap();
        let report = json!({
            "executionId": "sidecar-qualification",
            "status": "succeeded",
            "errors": [],
            "recipes": []
        });
        let (inventory_committed_tx, inventory_committed_rx) = std::sync::mpsc::channel();
        let (continue_inventory_tx, continue_inventory_rx) = std::sync::mpsc::channel();
        let (terminal_started_tx, terminal_started_rx) = std::sync::mpsc::channel();
        let (terminal_done_tx, terminal_done_rx) = std::sync::mpsc::channel();

        let terminal_completed_early = std::thread::scope(|scope| {
            let inventory = scope.spawn(move || {
                crate::commands::reconcile_inventory_snapshot_with_state_and_hook(
                    state,
                    &json!({ "devices": [] }),
                    0,
                    0,
                    || {
                        inventory_committed_tx
                            .send(())
                            .expect("the inventory test must reach its commit barrier");
                        continue_inventory_rx
                            .recv()
                            .expect("the test must release the inventory notification");
                    },
                )
            });
            inventory_committed_rx
                .recv()
                .expect("product inventory authority should commit before notification");

            let terminal = scope.spawn(move || {
                terminal_started_tx
                    .send(())
                    .expect("the terminal attempt should start");
                let result = retain_terminal_real_execution(
                    state,
                    &mapping,
                    &report,
                    "succeeded",
                    "2026-10-03T12:00:00Z",
                );
                terminal_done_tx
                    .send(result)
                    .expect("the terminal result should be delivered");
            });
            terminal_started_rx
                .recv()
                .expect("terminal retention should be attempted while inventory is paused");
            let completed_before_inventory_notification = terminal_done_rx.try_recv().is_ok();

            continue_inventory_tx
                .send(())
                .expect("the inventory notification should be released");
            inventory
                .join()
                .expect("inventory reconciliation should complete")
                .expect("the inventory transition should remain a successful product result");
            terminal
                .join()
                .expect("terminal retention should complete after inventory notification");
            completed_before_inventory_notification
        });
        assert!(
            !terminal_completed_early,
            "terminal retention must wait behind the committed inventory notification"
        );
        let terminal = terminal_done_rx
            .recv()
            .expect("the ordered terminal result should be returned")
            .expect("terminal retention should succeed")
            .expect("terminal retention should be the first terminal commit");
        assert!(matches!(
            terminal,
            RealExecutionMonitorEvent::Terminal { .. }
        ));

        let stored = state
            .qualification_repository
            .get()
            .unwrap()
            .load_candidate(&candidate)
            .unwrap();
        assert_eq!(
            stored.payload["runValidity"], "invalid",
            "the committed disconnect must be observed before terminal evidence is materialized"
        );
    }

    #[test]
    fn terminal_commit_before_later_inventory_removal_keeps_the_completed_candidate_valid() {
        let (_repository_root, _app_root, app, execution_handle, candidate, _device_handle) =
            begin_monitor_qualification_attempt_with_live_device();
        let state = app.state::<AppState>();
        let state = &*state;
        let mapping = state
            .executions
            .lock()
            .unwrap()
            .mapping(
                ExecutionKind::Real,
                &execution_handle,
                REAL_EXECUTION_UNAVAILABLE,
            )
            .unwrap();
        let report = json!({
            "executionId": "sidecar-qualification",
            "status": "succeeded",
            "errors": [],
            "recipes": []
        });

        retain_terminal_real_execution(
            state,
            &mapping,
            &report,
            "succeeded",
            "2026-10-03T12:00:00Z",
        )
        .expect("the terminal product transition should be retained")
        .expect("the terminal product transition should be new");
        crate::commands::reconcile_inventory_snapshot_with_state_and_hook(
            state,
            &json!({ "devices": [] }),
            0,
            0,
            || {},
        )
        .expect("a later inventory change must retain its ordinary product result");

        let stored = state
            .qualification_repository
            .get()
            .unwrap()
            .load_candidate(&candidate)
            .unwrap();
        assert_eq!(stored.payload["runValidity"], "valid");
    }

    #[test]
    fn authoritative_runtime_loss_retries_deferred_qualification_materialization() {
        let (repository_root, _app_root, app, execution_handle, candidate) =
            begin_monitor_qualification_attempt();
        let state = app.state::<AppState>();
        let recipe_path = repository_root
            .path()
            .join("authored/recipes/test.recipe.yaml");
        std::fs::write(
            &recipe_path,
            b"id: test.recipe\nsteps: [temporary change]\n",
        )
        .unwrap();
        let mapping = state
            .executions
            .lock()
            .unwrap()
            .mapping(
                ExecutionKind::Real,
                &execution_handle,
                REAL_EXECUTION_UNAVAILABLE,
            )
            .unwrap();
        let report = json!({
            "executionId": "sidecar-qualification",
            "status": "succeeded",
            "errors": [],
            "recipes": []
        });
        retain_terminal_real_execution(
            &state,
            &mapping,
            &report,
            "succeeded",
            "2026-10-03T12:00:00Z",
        )
        .expect("the product terminal result should be retained")
        .expect("the terminal transition should be new");

        std::fs::write(&recipe_path, b"id: test.recipe\n").unwrap();
        let error = safe_error("runtime_session_lost", "the runtime session is gone");
        recover_from_real_execution_loss(&state, &execution_handle, &error)
            .expect("authoritative runtime loss should remain a successful product transition");

        assert!(state.executions.lock().unwrap().is_lost(&execution_handle));
        assert!(crate::qualification_session::session_status(&state)
            .unwrap()
            .is_none());
        let stored = state
            .qualification_repository
            .get()
            .unwrap()
            .load_candidate(&candidate)
            .unwrap();
        assert_eq!(stored.payload["runValidity"], "valid");
        assert!(stored.promotable);
    }

    #[test]
    fn inventory_request_discovering_a_lost_runtime_publishes_the_global_loss_transition() {
        let (_repository_root, _app_root, app, execution_handle, _candidate, _device_handle) =
            begin_monitor_qualification_attempt_with_live_device();
        let state = app.state::<AppState>();
        assert!(
            crate::qualification_session::session_status(&state)
                .unwrap()
                .is_some(),
            "the fixture must begin one active qualification attempt"
        );
        let platform_tools = crate::commands::AdbRuntimeSnapshot {
            adb_path: "adb-inventory-loss-test".to_string(),
            revision: 0,
        };
        let mut request = |_request_type: &str, _payload: Value| {
            Err(json!({
                "code": "runtime_session_lost",
                "message": "The local app service session was lost.",
            })
            .to_string())
        };
        let error = crate::commands::list_and_reconcile_inventory_for_state(
            &state,
            &platform_tools,
            0,
            &mut request,
        )
        .expect_err("a lost runtime session cannot answer an inventory request");
        assert!(error.contains("runtime_session_lost"), "{error}");
        assert!(
            state
                .executions
                .lock()
                .unwrap()
                .mapping(
                    ExecutionKind::Real,
                    &execution_handle,
                    REAL_EXECUTION_UNAVAILABLE,
                )
                .is_ok(),
            "the loss transition must retain the active execution until quiescence is proven"
        );
        assert!(
            state.executions.lock().unwrap().real_in_flight(),
            "the retained execution must block a new real start"
        );
        assert!(
        state
            .handles
            .lock()
            .unwrap()
            .qualification_devices()
            .is_empty(),
        "the loss transition must clear device authority derived from the dead process generation"
    );
        assert!(
        crate::qualification_session::session_status(&state)
            .unwrap()
            .is_none(),
        "the active attempt must fail closed instead of waiting for evidence it can never receive"
    );
    }

    #[test]
    fn ordinary_inventory_request_failure_keeps_runtime_authority() {
        let (_repository_root, _app_root, app, execution_handle, _candidate, device_handle) =
            begin_monitor_qualification_attempt_with_live_device();
        let state = app.state::<AppState>();
        let platform_tools = crate::commands::AdbRuntimeSnapshot {
            adb_path: "adb-inventory-loss-test".to_string(),
            revision: 0,
        };
        let mut request = |_request_type: &str, _payload: Value| {
            Err(safe_error("adb_inventory_failed", "adb could not be run"))
        };
        let error = crate::commands::list_and_reconcile_inventory_for_state(
            &state,
            &platform_tools,
            0,
            &mut request,
        )
        .expect_err("the fixture request fails");
        assert!(error.contains("adb_inventory_failed"), "{error}");
        assert!(state.handles.lock().unwrap().device(&device_handle).is_ok());
        assert!(state
            .executions
            .lock()
            .unwrap()
            .mapping(
                ExecutionKind::Real,
                &execution_handle,
                REAL_EXECUTION_UNAVAILABLE,
            )
            .is_ok());
        assert!(crate::qualification_session::session_status(&state)
            .unwrap()
            .is_some());
    }

    /// Prepare one active qualification attempt bound to one real execution so
    /// a test can drive the product terminal monitor through the same seams
    /// production uses.
    ///
    /// The first returned directory holds the authored corpus and qualification
    /// repository root, the second holds the application state directories.
    fn begin_monitor_qualification_attempt() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        tauri::App<tauri::test::MockRuntime>,
        String,
        String,
    ) {
        begin_monitor_qualification_attempt_with_handles(SessionHandles::default(), "device-one")
    }

    fn begin_monitor_qualification_attempt_with_live_device() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        tauri::App<tauri::test::MockRuntime>,
        String,
        String,
        String,
    ) {
        let mut handles = SessionHandles::default();
        handles
            .update_devices(&json!({
                "devices": [{
                    "serial": "monitor-test-serial",
                    "state": "available",
                    "model": "Device",
                    "transportId": "monitor-test-transport"
                }]
            }))
            .unwrap();
        let device_handle = handles
            .single_available_device_handle()
            .expect("the fixture should retain one available native device");
        let (repository_root, app_root, app, execution_handle, candidate) =
            begin_monitor_qualification_attempt_with_handles(handles, &device_handle);
        (
            repository_root,
            app_root,
            app,
            execution_handle,
            candidate,
            device_handle,
        )
    }

    fn begin_monitor_qualification_attempt_with_handles(
        mut native_handles: SessionHandles,
        device_handle: &str,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        tauri::App<tauri::test::MockRuntime>,
        String,
        String,
    ) {
        if !native_handles
            .device(device_handle)
            .is_ok_and(|device| device.state == "available" && device.session_epoch == 1)
        {
            native_handles.retain_available_device_for_test(device_handle, 1);
        }
        let repository_root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repository_root.path().join("authored/recipes")).unwrap();
        std::fs::write(
            repository_root
                .path()
                .join("authored/recipes/test.recipe.yaml"),
            b"id: test.recipe\n",
        )
        .unwrap();
        let repository =
            crate::qualification_repository::QualificationRepository::new_for_test_with_source_state(
                repository_root.path().to_path_buf(),
                Box::new(NoQualificationToolRunner),
                serde_json::from_value(qualification_build_json()).unwrap(),
                crate::qualification_repository::QualificationSourceState {
                    head: "1".repeat(40),
                    tracked_worktree_clean: true,
                },
            );
        let candidate = repository
            .create_candidate(
                crate::qualification_repository::CandidateKind::QualificationRun,
                &json!({
                    "capturedAt": "2026-08-23T12:00:00Z",
                    "build": qualification_build_json(),
                }),
                None,
            )
            .unwrap();
        let executions = Mutex::new(ExecutionHandleStore::default());
        let handles = Mutex::new(native_handles);
        let root = Mutex::new(RootQualificationStore::default());
        let provider =
            crate::qualification_repository::QualificationRepositoryProvider::for_test(repository);
        let (app_root, app) = test_app_with_qualification(executions, handles, root, provider);
        let state = app.state::<AppState>();
        let session_handle =
            crate::qualification_session::session_handle_for_candidate(&candidate).unwrap();
        crate::qualification_session::begin(
            &state,
            crate::qualification_session::BeginSessionRequest {
                session_handle: session_handle.clone(),
                candidate_handle: candidate.clone(),
                captured_at: "2026-08-23T12:00:00Z".to_string(),
                device_plan: "test-plan".to_string(),
                target: qualification_session_target(),
                workflow: qualification_session_workflow(),
                build: serde_json::from_value(qualification_build_json()).unwrap(),
                runtime_contract: "real-execution-v1".to_string(),
                observation: qualification_session_observation_for(device_handle),
            },
        )
        .expect("the attempt should begin against the prepared candidate");
        crate::qualification_session::record_checkpoint(
            &state,
            &session_handle,
            "device_state_verified",
            crate::qualification_mode::QualificationCheckpointOutcome::Pass,
        )
        .expect("the required checkpoint should be recorded");
        // Operator evidence is retained before the product binds its real
        // execution, matching the production "record checkpoints before
        // confirming the run" ordering.
        let execution_handle = bind_monitor_execution(&state.executions, "sidecar-qualification");
        crate::qualification_session::observe(
            &state,
            crate::qualification_session::QualificationLifecycleObservation::RealExecutionAdmitted(
                Box::new(
                    crate::qualification_session::ExecutionAdmissionObservation {
                        execution_handle: execution_handle.clone(),
                        review: qualification_admission_review_for(device_handle),
                        device_handle: device_handle.to_string(),
                    },
                ),
            ),
        );
        (repository_root, app_root, app, execution_handle, candidate)
    }

    /// Compose one scripted terminal execution report for the monitor tests.
    fn terminal_execution_json(execution_id: &str, status: &str, errors: Value) -> Value {
        json!({
            "execution": {
                "executionId": execution_id,
                "status": status,
                "errors": errors,
                "recipes": []
            }
        })
    }

    #[test]
    fn lost_execution_returns_a_terminal_empty_event_batch() {
        let executions = Mutex::new(ExecutionHandleStore::default());
        let execution_handle = bind_monitor_execution(&executions, "sidecar-lost-events");
        {
            let mut store = executions.lock().unwrap();
            let mapping = store
                .mapping(
                    ExecutionKind::Real,
                    &execution_handle,
                    REAL_EXECUTION_UNAVAILABLE,
                )
                .unwrap();
            store.mark_lost(&execution_handle, Some(mapping));
        }
        let runtime = FakeRuntime {
            requests: Mutex::new(Vec::new()),
            result: Err("the sidecar session was lost".to_string()),
        };

        let snapshot =
            get_real_execution_inner_with_runtime(&execution_handle, &executions, &runtime)
                .expect("lost execution state remains an authoritative terminal projection");
        assert_eq!(snapshot["executionHandle"], execution_handle);
        assert_eq!(snapshot["status"], "failed");
        assert_eq!(
            snapshot["terminalPolicy"]["terminalResolution"],
            "runtime_lost",
            "the reducer may treat only an explicitly authored runtime-loss snapshot as a sequence-resetting terminal"
        );
        assert_eq!(
            snapshot["terminalPolicy"]["availableControls"],
            json!(["fresh_workflow"]),
            "a synthetic lost snapshot has no report to export and must retain fresh-workflow recovery"
        );

        let events = get_real_execution_events_inner_with_runtime(
            &execution_handle,
            9,
            &executions,
            &runtime,
        )
        .expect("authoritative loss should project as an empty terminal batch");

        assert_eq!(events["executionHandle"], execution_handle);
        assert_eq!(events["events"], json!([]));
        assert_eq!(events["latestSequence"], 0);
        assert_eq!(events["terminal"], true);
        assert!(runtime.requests.lock().unwrap().is_empty());
    }

    #[test]
    fn retained_terminal_event_poll_preserves_unseen_runtime_tail() {
        let executions = Mutex::new(ExecutionHandleStore::default());
        let execution_handle = bind_monitor_execution(&executions, "sidecar-retained-event-tail");
        {
            let mut store = executions.lock().unwrap();
            assert!(store.mark_terminal_with_report(
                ExecutionKind::Real,
                &execution_handle,
                json!({
                    "status": "succeeded",
                    "latestSequence": 25,
                    "recipes": [],
                    "errors": [],
                    "warnings": []
                }),
                json!({ "status": "ready" }),
            ));
        }
        let runtime = FakeRuntime {
            requests: Mutex::new(Vec::new()),
            result: Ok(json!({
                "events": [
                    {
                        "sequence": 21,
                        "timestamp": "2026-10-03T10:01:21Z",
                        "eventType": "execution_started",
                        "status": "running"
                    },
                    {
                        "sequence": 25,
                        "timestamp": "2026-10-03T10:01:25Z",
                        "eventType": "execution_completed",
                        "status": "succeeded"
                    }
                ],
                "latestSequence": 24,
                "terminal": false
            })),
        };

        let batch = get_real_execution_events_inner_with_runtime(
            &execution_handle,
            20,
            &executions,
            &runtime,
        )
        .expect("retained terminal state should include any still-readable event tail");

        assert_eq!(batch["executionHandle"], execution_handle);
        assert_eq!(
            batch["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|event| event["sequence"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            vec![21, 25]
        );
        assert_eq!(batch["terminal"], true);
        assert_eq!(batch["latestSequence"], 25);
        let requests = runtime.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "getExecutionEvents");
        assert_eq!(requests[0].1["afterSequence"], 20);
    }

    #[test]
    fn retained_terminal_snapshot_and_event_poll_survive_runtime_loss() {
        let executions = Mutex::new(ExecutionHandleStore::default());
        let execution_handle = bind_monitor_execution(&executions, "sidecar-retained-terminal");
        {
            let mut store = executions.lock().unwrap();
            let mapping = store
                .mapping(
                    ExecutionKind::Real,
                    &execution_handle,
                    REAL_EXECUTION_UNAVAILABLE,
                )
                .unwrap();
            let report = json!({
                "status": "succeeded",
                "startedAt": "2026-10-03T10:00:00Z",
                "finishedAt": "2026-10-03T10:01:00Z",
                "latestSequence": 4,
                "recipes": [],
                "errors": [],
                "warnings": []
            });
            store.launch_actions.insert(
                "launch-retained".to_string(),
                LaunchActionRecord {
                    action_handle: "launch-retained".to_string(),
                    label: "Open app".to_string(),
                    mapping,
                },
            );
            assert!(store.mark_terminal_with_report(
                ExecutionKind::Real,
                &execution_handle,
                report,
                json!({ "status": "ready" }),
            ));
        }
        let (_temp, app) = test_app(
            executions,
            Mutex::new(SessionHandles::default()),
            Mutex::new(RootQualificationStore::default()),
        );

        let snapshot = get_real_execution(execution_handle.clone(), app.state())
            .expect("the retained terminal report remains a pure projection");
        assert_eq!(snapshot["status"], "succeeded");
        assert_eq!(snapshot["launchAction"]["handle"], "launch-retained");

        let runtime = FakeRuntime {
            requests: Mutex::new(Vec::new()),
            result: Err("the sidecar session was lost".to_string()),
        };
        let events = get_real_execution_events_inner_with_runtime(
            &execution_handle,
            2,
            &app.state::<AppState>().executions,
            &runtime,
        )
        .expect("retained terminal state remains available after runtime loss");
        assert_eq!(events["executionHandle"], execution_handle);
        assert_eq!(events["events"], json!([]));
        assert_eq!(events["latestSequence"], 4);
        assert_eq!(events["terminal"], true);
        let requests = runtime.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "getExecutionEvents");
        assert_eq!(requests[0].1["afterSequence"], 2);
        drop(requests);

        let still_retained = get_real_execution(execution_handle, app.state()).unwrap();
        assert_eq!(still_retained["status"], "succeeded");
        assert_eq!(still_retained["launchAction"]["handle"], "launch-retained");
    }

    #[test]
    fn terminal_retention_during_event_poll_preserves_unseen_runtime_events() {
        let executions = Mutex::new(ExecutionHandleStore::default());
        let execution_handle = bind_monitor_execution(&executions, "sidecar-terminal-during-poll");
        let (_temp, app) = test_app(
            executions,
            Mutex::new(SessionHandles::default()),
            Mutex::new(RootQualificationStore::default()),
        );
        let state = app.state::<AppState>();
        let runtime = TerminalDuringPollRuntime {
            executions: &state.executions,
            execution_handle: &execution_handle,
            response: json!({
                "events": [{
                    "sequence": 7,
                    "timestamp": "2026-10-03T10:01:30Z",
                    "status": "running"
                }],
                "latestSequence": 7,
                "terminal": false
            }),
        };

        let batch = get_real_execution_events_inner_with_runtime(
            &execution_handle,
            6,
            &state.executions,
            &runtime,
        )
        .expect("poll should retain runtime events and the authoritative terminal state");

        assert_eq!(batch["executionHandle"], execution_handle);
        assert_eq!(batch["events"][0]["sequence"], 7);
        assert_eq!(batch["latestSequence"], 8);
        assert_eq!(batch["terminal"], true);
    }

    #[test]
    fn product_terminal_monitor_feeds_the_committed_transition_to_qualification() {
        let (_repository_root, _app_root, app, execution_handle, candidate) =
            begin_monitor_qualification_attempt();
        let state = app.state::<AppState>();
        let runtime = ScriptedRuntime {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(vec![Ok(terminal_execution_json(
                "sidecar-qualification",
                "succeeded",
                json!([]),
            ))]),
        };

        let event = monitor_real_terminal(&execution_handle, &state, &runtime, &mut |_| {});
        assert!(matches!(
            event,
            Some(RealExecutionMonitorEvent::Terminal { .. })
        ));

        let stored = state
            .qualification_repository
            .get()
            .unwrap()
            .load_candidate(&candidate)
            .unwrap();
        assert_eq!(
            stored.payload.get("runValidity").and_then(Value::as_str),
            Some("valid"),
            "the product terminal transition must reach the qualification attempt"
        );
        assert_eq!(
            stored
                .payload
                .get("qualificationOutcome")
                .and_then(Value::as_str),
            Some("passed")
        );
        assert_eq!(
            stored
                .payload
                .pointer("/artifacts/0/path")
                .and_then(Value::as_str),
            Some("execution-report.json")
        );
        assert!(crate::qualification_session::session_status(&state)
            .unwrap()
            .is_none());
    }

    #[test]
    fn incomplete_restricted_report_ids_invalidate_qualification_after_product_terminal_retention()
    {
        let (_repository_root, _app_root, app, execution_handle, candidate) =
            begin_monitor_qualification_attempt();
        let state = app.state::<AppState>();
        let mapping = state
            .executions
            .lock()
            .unwrap()
            .mapping(
                ExecutionKind::Real,
                &execution_handle,
                REAL_EXECUTION_UNAVAILABLE,
            )
            .unwrap();
        let report = json!({
            "planId": "plan.one",
            "status": "succeeded",
            "startedAt": "2026-08-23T12:00:00Z",
            "finishedAt": "2026-08-23T12:00:01Z",
            "recipes": [{
                "recipeId": "recipe.unmatched",
                "status": "succeeded",
                "steps": []
            }],
            "warnings": [],
            "errors": []
        });

        let result = retain_terminal_real_execution_with_claim_builder(
            &state,
            &mapping,
            &report,
            "succeeded",
            "2026-08-23T12:00:01Z",
            |_| Ok(()),
            |_| {
                Ok(
                    crate::qualification_session::RestrictedQualificationReport::Available(
                        json!({ "claim": "test-only" }),
                    ),
                )
            },
        )
        .expect("claim ID failure must not strand product terminal retention");
        let Some(RealExecutionMonitorEvent::Terminal { observation }) = result else {
            panic!("the terminal product result must be retained");
        };
        assert!(state
            .executions
            .lock()
            .unwrap()
            .terminal_retained(ExecutionKind::Real, &execution_handle));

        let report_bytes = observation
            .report_bytes
            .as_deref()
            .expect("the ordinary terminal audit report must remain available");
        let document = serde_json::from_slice::<Value>(report_bytes).unwrap();
        assert_eq!(document["schemaVersion"], 2);
        assert_eq!(document["execution"]["status"], "succeeded");
        assert!(document.get("qualification").is_none());
        assert!(document["execution"]["recipes"][0]
            .get("recipeId")
            .is_none());

        let stored = state
            .qualification_repository
            .get()
            .unwrap()
            .load_candidate(&candidate)
            .unwrap();
        assert_eq!(
            stored.payload.get("runValidity").and_then(Value::as_str),
            Some("invalid")
        );
        let artifact = &stored.payload["artifacts"][0];
        assert_eq!(artifact["path"], "execution-report.json");
        assert_eq!(
            artifact["sha256"],
            hex::encode(Sha256::digest(report_bytes))
        );
        assert_eq!(
            std::fs::read(
                state
                    .qualification_repository
                    .get()
                    .unwrap()
                    .candidate_root()
                    .join(&candidate)
                    .join("execution-report.json")
            )
            .unwrap(),
            report_bytes
        );
    }

    #[test]
    fn qualification_report_write_failure_preserves_the_product_outcome() {
        let (_repository_root, _app_root, app, execution_handle, candidate) =
            begin_monitor_qualification_attempt();
        let state = app.state::<AppState>();
        let repository = state.qualification_repository.get().unwrap();
        let evidence_path = repository
            .candidate_root()
            .join(&candidate)
            .join("session-terminal-report.json");
        fs::create_dir(&evidence_path).expect("block the qualification report file");
        let mapping = state
            .executions
            .lock()
            .unwrap()
            .mapping(
                ExecutionKind::Real,
                &execution_handle,
                REAL_EXECUTION_UNAVAILABLE,
            )
            .unwrap();
        let report = json!({
            "planId": "plan.one",
            "status": "succeeded",
            "startedAt": "2026-08-23T12:00:00Z",
            "finishedAt": "2026-08-23T12:00:01Z",
            "recipes": [],
            "warnings": [],
            "errors": [],
        });
        let result = retain_terminal_real_execution_with_claim_builder(
            &state,
            &mapping,
            &report,
            "succeeded",
            "2026-08-23T12:00:01Z",
            |_| Ok(()),
            |_| Ok(crate::qualification_session::RestrictedQualificationReport::NotApplicable),
        )
        .expect("retain the product result despite the qualification write failure");
        let Some(RealExecutionMonitorEvent::Terminal { observation }) = result else {
            panic!("the established terminal result must remain available");
        };
        assert_eq!(observation.status.as_deref(), Some("succeeded"));
        let executions = state.executions.lock().unwrap();
        assert!(executions.terminal_retained(ExecutionKind::Real, &execution_handle));
        let bytes = production_execution_report_bytes(&executions, &execution_handle).unwrap();
        let document: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(document["execution"]["status"], "succeeded");
        assert!(!repository.load_candidate(&candidate).unwrap().promotable);
    }

    #[test]
    fn product_terminal_monitor_keeps_authority_loss_inside_qualification_evidence() {
        let (_repository_root, _app_root, app, execution_handle, candidate) =
            begin_monitor_qualification_attempt();
        let state = app.state::<AppState>();
        let runtime = ScriptedRuntime {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(vec![Ok(terminal_execution_json(
                "sidecar-qualification",
                "failed",
                json!([{ "code": "device_identity_changed", "message": "identity detail" }]),
            ))]),
        };

        let event = monitor_real_terminal(&execution_handle, &state, &runtime, &mut |_| {});
        let Some(RealExecutionMonitorEvent::Terminal { observation }) = event else {
            panic!("the monitor must retain the authoritative terminal transition");
        };
        assert!(
            observation.authority_invalidated,
            "a terminal identity failure must be reported as invalidated authority"
        );

        let stored = state
            .qualification_repository
            .get()
            .unwrap()
            .load_candidate(&candidate)
            .unwrap();
        assert_eq!(
            stored.payload.get("runValidity").and_then(Value::as_str),
            Some("invalid"),
            "an invalidated authority transition can never produce valid evidence"
        );
        assert_eq!(
            stored
                .payload
                .get("qualificationOutcome")
                .and_then(Value::as_str),
            Some("not_observed")
        );
        assert!(stored
            .payload
            .get("automatedObservations")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty));
        let artifacts = stored
            .payload
            .get("artifacts")
            .and_then(Value::as_array)
            .expect("the retained product report must remain an invalid-run artifact");
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0]["id"], "execution-report");
        assert_eq!(artifacts[0]["path"], "execution-report.json");
        let report_bytes = observation
            .report_bytes
            .as_deref()
            .expect("the product monitor must retain exact sanitized report bytes");
        assert_eq!(
            artifacts[0]["sha256"],
            hex::encode(Sha256::digest(report_bytes))
        );
        assert_eq!(
            std::fs::read(
                state
                    .qualification_repository
                    .get()
                    .unwrap()
                    .candidate_root()
                    .join(&candidate)
                    .join("execution-report.json")
            )
            .expect("the invalid candidate must preserve its execution report"),
            report_bytes
        );
        assert!(crate::qualification_session::session_status(&state)
            .unwrap()
            .is_none());
    }

    #[test]
    fn identity_failure_takes_precedence_over_root_invalidation() {
        let (handles, root, review_handle) = prepared_real_review(true);
        let device_handle = handles
            .lock()
            .unwrap()
            .review(&review_handle)
            .unwrap()
            .device_handle
            .clone();
        let review_snapshot = handles
            .lock()
            .unwrap()
            .review(&review_handle)
            .unwrap()
            .clone();
        let executions = Mutex::new(ExecutionHandleStore::default());
        let execution_handle = {
            let mut executions = executions.lock().unwrap();
            executions.reserve_start(ExecutionKind::Real).unwrap();
            executions
                .bind_started(
                    ExecutionKind::Real,
                    "sidecar-combined-terminal".to_string(),
                    review_handle.clone(),
                    review_snapshot,
                )
                .public_handle
                .clone()
        };
        let combined_terminal = || {
            Ok(json!({
                "execution": {
                    "executionId": "sidecar-combined-terminal",
                    "status": "failed",
                    "errors": [
                        { "code": "root_authority_revoked", "message": "root detail" },
                        { "code": "device_identity_changed", "message": "identity detail" }
                    ],
                    "recipes": []
                }
            }))
        };
        let runtime = ScriptedRuntime {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(vec![combined_terminal(), combined_terminal()]),
        };
        let (_temp, app) = test_app(executions, handles, root);
        let state = app.state::<AppState>();
        let handles = &state.handles;
        let executions = &state.executions;
        let event = monitor_real_terminal(&execution_handle, &state, &runtime, &mut |_| {});
        assert!(
            matches!(event, Some(RealExecutionMonitorEvent::Terminal { .. })),
            "the monitor must retain the authoritative terminal transition"
        );
        let public = get_real_execution_inner_with_runtime(&execution_handle, executions, &runtime)
            .expect("combined terminal retrieval should succeed");
        assert_eq!(
            public["errors"][1]["remediation"]["kind"],
            "reconnect_device"
        );
        assert!(handles.lock().unwrap().device(&device_handle).is_err());
        assert!(handles
            .lock()
            .unwrap()
            .review(&review_handle)
            .unwrap_err()
            .contains("review_stale"));
    }

    #[test]
    fn integrated_real_preflight_rejects_every_listed_qualification_failure_without_start() {
        let cases = [
            (
                "unsupported",
                supported_inventory("transport-1"),
                json!({
                    "state": "online", "androidMajor": 10, "androidApiLevel": 29,
                    "abi": "arm64-v8a", "storage": "available", "packageManager": "available", "activityManager": "available"
                }),
                1,
                2,
            ),
            (
                "insufficient",
                supported_inventory("transport-1"),
                json!({
                    "state": "online", "androidMajor": 14, "androidApiLevel": 33,
                    "abi": "arm64-v8a", "storage": "available", "packageManager": "unknown", "activityManager": "available"
                }),
                1,
                2,
            ),
            (
                "unauthorized",
                json!({ "devices": [{ "serial": "sensitive-serial", "state": "unauthorized", "model": "Pocket S", "transportId": "transport-1" }] }),
                supported_qualification(),
                1,
                2,
            ),
            (
                "offline",
                json!({ "devices": [{ "serial": "sensitive-serial", "state": "offline", "model": "Pocket S", "transportId": "transport-1" }] }),
                supported_qualification(),
                1,
                2,
            ),
            (
                "no-device",
                json!({ "devices": [] }),
                supported_qualification(),
                1,
                2,
            ),
            (
                "multiple-device",
                json!({ "devices": [
                { "serial": "sensitive-serial", "state": "available", "model": "Pocket S", "transportId": "transport-1" },
                { "serial": "second-serial", "state": "available", "model": "Other", "transportId": "transport-2" }
            ] }),
                supported_qualification(),
                1,
                2,
            ),
            (
                "changed-transport",
                supported_inventory("transport-2"),
                supported_qualification(),
                1,
                2,
            ),
            (
                "runtime-mismatch",
                supported_inventory("transport-1"),
                supported_qualification(),
                9,
                2,
            ),
            (
                "revision-mismatch",
                supported_inventory("transport-1"),
                supported_qualification(),
                1,
                9,
            ),
            (
                "changed-fingerprint",
                supported_inventory("transport-1"),
                json!({
                    "state": "online", "androidMajor": 15, "androidApiLevel": 35,
                    "abi": "arm64-v8a", "storage": "available", "packageManager": "available", "activityManager": "available"
                }),
                1,
                2,
            ),
        ];
        for (name, inventory, qualification, runtime_generation, platform_tools_revision) in cases {
            let (handles, root, review_handle) = prepared_real_review(false);
            let (result, starts) = run_integrated_case(
                &review_handle,
                &handles,
                &root,
                inventory,
                Some(qualification),
                runtime_generation,
                platform_tools_revision,
            );
            assert_eq!(starts, 0, "{name} sent startExecution: {result:?}");
            assert!(result.is_err(), "{name} unexpectedly started");
        }
    }

    #[test]
    fn integrated_real_preflight_rejects_stale_handle_and_root_without_start() {
        let (handles, root, _review_handle) = prepared_real_review(false);
        let (result, starts) = run_integrated_case(
            "review_unknown",
            &handles,
            &root,
            supported_inventory("transport-1"),
            Some(supported_qualification()),
            1,
            2,
        );
        assert!(result.is_err());
        assert_eq!(starts, 0);

        let (handles, root, review_handle) = prepared_real_review(true);
        let (result, starts) = run_integrated_case(
            &review_handle,
            &handles,
            &root,
            supported_inventory("transport-1"),
            Some(supported_qualification()),
            1,
            2,
        );
        let error = result.unwrap_err();
        assert!(error.contains("root_qualification_required"), "{error}");
        assert_eq!(starts, 0);

        let (handles, root, review_handle) = prepared_real_review(true);
        {
            let mut root = root.lock().unwrap();
            let stale_attempt = root
                .begin(RootQualificationKey::new("stale-device", 7, 8))
                .unwrap();
            assert!(root.complete(stale_attempt, RootQualificationState::Granted));
        }
        let (result, starts) = run_integrated_case(
            &review_handle,
            &handles,
            &root,
            supported_inventory("transport-1"),
            Some(supported_qualification()),
            1,
            2,
        );
        let error = result.unwrap_err();
        assert!(error.contains("root_qualification_required"), "{error}");
        assert_eq!(starts, 0);

        let (handles, root, review_handle) = prepared_real_review_with_epoch(false, Some(0));
        let (result, starts) = run_integrated_case(
            &review_handle,
            &handles,
            &root,
            supported_inventory("transport-1"),
            Some(supported_qualification()),
            1,
            2,
        );
        assert!(result.unwrap_err().contains("review_stale"));
        assert_eq!(starts, 0);
    }

    #[test]
    fn final_probe_drift_invalidates_selection_and_blocks_product_admission() {
        let repository_root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repository_root.path().join("authored/recipes")).unwrap();
        std::fs::write(
            repository_root
                .path()
                .join("authored/recipes/test.recipe.yaml"),
            b"id: test.recipe\n",
        )
        .unwrap();
        let repository =
            crate::qualification_repository::QualificationRepository::new_for_test_with_source_state(
                repository_root.path().to_path_buf(),
                Box::new(NoQualificationToolRunner),
                serde_json::from_value(qualification_build_json()).unwrap(),
                crate::qualification_repository::QualificationSourceState {
                    head: "1".repeat(40),
                    tracked_worktree_clean: true,
                },
            );
        let candidate = repository
            .create_candidate(
                crate::qualification_repository::CandidateKind::QualificationRun,
                &json!({
                    "capturedAt": "2026-08-23T12:00:00Z",
                    "build": qualification_build_json(),
                }),
                None,
            )
            .unwrap();
        let (handles, root, review_handle) = prepared_real_review(false);
        let device_handle = handles
            .lock()
            .unwrap()
            .review(&review_handle)
            .unwrap()
            .device_handle
            .clone();
        let device_session_epoch = handles
            .lock()
            .unwrap()
            .device_session_epoch(&device_handle)
            .expect("prepared review must retain the device epoch");
        let provider =
            crate::qualification_repository::QualificationRepositoryProvider::for_test(repository);
        let (_app_root, app) = test_app_with_qualification(
            Mutex::new(ExecutionHandleStore::default()),
            handles,
            root,
            provider,
        );
        let state = app.state::<AppState>();
        align_test_adb_revision(&state, 2);
        let session_handle =
            crate::qualification_session::session_handle_for_candidate(&candidate).unwrap();
        let mut target = qualification_session_target();
        target.manufacturer = "AYANEO".to_string();
        target.model = "Pocket S".to_string();
        target.android_version = "15".to_string();
        target.android_api = 33;
        target.abi_soc_class = "arm64-v8a".to_string();
        target.firmware_build = "original/build".to_string();
        let mut observation = qualification_session_observation();
        observation.device_handle = device_handle.clone();
        observation.session_epoch = Some(device_session_epoch);
        observation.manufacturer = Some(target.manufacturer.clone());
        observation.model = Some(target.model.clone());
        observation.android_version = Some(target.android_version.clone());
        observation.android_api = Some(target.android_api);
        observation.abi_soc_class = Some(target.abi_soc_class.clone());
        observation.firmware_build = Some(target.firmware_build.clone());
        crate::qualification_session::begin(
            &state,
            crate::qualification_session::BeginSessionRequest {
                session_handle: session_handle.clone(),
                candidate_handle: candidate.clone(),
                captured_at: "2026-08-23T12:00:00Z".to_string(),
                device_plan: "test-plan".to_string(),
                target,
                workflow: qualification_session_workflow(),
                build: serde_json::from_value(qualification_build_json()).unwrap(),
                runtime_contract: "real-execution-v1".to_string(),
                observation,
            },
        )
        .unwrap();
        crate::qualification_session::record_checkpoint(
            &state,
            &session_handle,
            "device_state_verified",
            crate::qualification_mode::QualificationCheckpointOutcome::Pass,
        )
        .unwrap();
        let mut executions = ExecutionHandleStore::default();
        executions.reserve_start(ExecutionKind::Real).unwrap();
        select_test_profile(&state);
        let runtime = ScriptedRuntime {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(vec![
                Ok(supported_inventory("transport-1")),
                Ok(json!({
                    "manufacturer": "AYANEO",
                    "model": "Pocket S",
                    "android_version": "15",
                    "android_api_level": 33,
                    "firmware_build": "changed/build",
                })),
                Ok(supported_qualification()),
                Ok(match_result("profile.test")),
                Ok(json!({ "execution": { "executionId": "sidecar-final-gate" } })),
            ]),
        };
        let platform_tools = PlatformToolsSnapshot {
            adb_path: "/trusted/adb",
            runtime_generation: 1,
            platform_tools_revision: 2,
        };

        let result = start_real_execution_inner_with_runtime(
            &review_handle,
            Some(&state),
            &state.handles,
            &state.root_qualification,
            &mut executions,
            &runtime,
            &platform_tools,
        );

        assert!(
            result.is_err(),
            "material identity drift must block product admission: {result:?}; requests: {:?}",
            runtime
                .requests
                .lock()
                .unwrap()
                .iter()
                .map(|(kind, _)| kind)
                .collect::<Vec<_>>()
        );
        let requests = runtime.requests.lock().unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|(request_type, _)| request_type == "probeDevice")
                .count(),
            1,
            "final device facts must come from the product probe"
        );
        let profile_match = requests
            .iter()
            .find(|(request_type, _)| request_type == "matchDevice")
            .expect("qualification should refresh the catalog profile from final probe facts");
        assert_eq!(
            profile_match.1["facts"]["firmware_build"], "changed/build",
            "the current profile match must consume the exact final probe payload"
        );
        assert_eq!(
            requests
                .iter()
                .filter(|(request_type, _)| request_type == "startExecution")
                .count(),
            0
        );
        drop(requests);
        let stored = state
            .qualification_repository
            .get()
            .unwrap()
            .load_candidate(&candidate)
            .unwrap();
        assert_eq!(
            stored.payload.get("runValidity").and_then(Value::as_str),
            Some("invalid"),
            "the exact final probe observation must invalidate the drifted target"
        );
    }

    #[test]
    fn lost_runtime_during_real_start_retains_operation_fence_and_invalidates_qualification() {
        let repository_root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repository_root.path().join("authored/recipes")).unwrap();
        std::fs::write(
            repository_root
                .path()
                .join("authored/recipes/test.recipe.yaml"),
            b"id: test.recipe\n",
        )
        .unwrap();
        let repository =
            crate::qualification_repository::QualificationRepository::new_for_test_with_source_state(
                repository_root.path().to_path_buf(),
                Box::new(NoQualificationToolRunner),
                serde_json::from_value(qualification_build_json()).unwrap(),
                crate::qualification_repository::QualificationSourceState {
                    head: "1".repeat(40),
                    tracked_worktree_clean: true,
                },
            );
        let candidate = repository
            .create_candidate(
                crate::qualification_repository::CandidateKind::QualificationRun,
                &json!({
                    "capturedAt": "2026-08-23T12:00:00Z",
                    "build": qualification_build_json(),
                }),
                None,
            )
            .unwrap();
        let (handles, root, review_handle) = prepared_real_review(false);
        let device_handle = handles
            .lock()
            .unwrap()
            .review(&review_handle)
            .unwrap()
            .device_handle
            .clone();
        let device_session_epoch = handles
            .lock()
            .unwrap()
            .device_session_epoch(&device_handle)
            .expect("prepared review must retain the device epoch");
        let provider =
            crate::qualification_repository::QualificationRepositoryProvider::for_test(repository);
        let (_app_root, app) = test_app_with_qualification(
            Mutex::new(ExecutionHandleStore::default()),
            handles,
            root,
            provider,
        );
        let state = app.state::<AppState>();
        install_test_platform_tools(&state);
        // Retain granted root evidence so the runtime-loss transition can be
        // proven to clear authority that only the lost session produced.
        let lost_root_key =
            crate::device_qualification::RootQualificationKey::new("lost-runtime-device", 3, 4);
        {
            let mut root_qualification = state.root_qualification.lock().unwrap();
            let attempt = root_qualification.begin(lost_root_key.clone()).unwrap();
            assert!(root_qualification.complete(attempt, RootQualificationState::Granted));
        }
        let session_handle =
            crate::qualification_session::session_handle_for_candidate(&candidate).unwrap();
        let mut target = qualification_session_target();
        target.manufacturer = "AYANEO".to_string();
        target.model = "Pocket S".to_string();
        target.android_version = "15".to_string();
        target.android_api = 33;
        target.abi_soc_class = "arm64-v8a".to_string();
        target.firmware_build = "original/build".to_string();
        let mut observation = qualification_session_observation();
        observation.device_handle = device_handle.clone();
        observation.session_epoch = Some(device_session_epoch);
        observation.manufacturer = Some(target.manufacturer.clone());
        observation.model = Some(target.model.clone());
        observation.android_version = Some(target.android_version.clone());
        observation.android_api = Some(target.android_api);
        observation.abi_soc_class = Some(target.abi_soc_class.clone());
        observation.firmware_build = Some(target.firmware_build.clone());
        crate::qualification_session::begin(
            &state,
            crate::qualification_session::BeginSessionRequest {
                session_handle: session_handle.clone(),
                candidate_handle: candidate.clone(),
                captured_at: "2026-08-23T12:00:00Z".to_string(),
                device_plan: "test-plan".to_string(),
                target,
                workflow: qualification_session_workflow(),
                build: serde_json::from_value(qualification_build_json()).unwrap(),
                runtime_contract: "real-execution-v1".to_string(),
                observation,
            },
        )
        .unwrap();
        crate::qualification_session::record_checkpoint(
            &state,
            &session_handle,
            "device_state_verified",
            crate::qualification_mode::QualificationCheckpointOutcome::Pass,
        )
        .unwrap();
        let mut executions = ExecutionHandleStore::default();
        executions.reserve_start(ExecutionKind::Real).unwrap();
        select_test_profile(&state);
        let runtime = ScriptedRuntime {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(vec![
                Ok(supported_inventory("transport-1")),
                Ok(target_facts()),
                Ok(supported_qualification()),
                Ok(match_result("profile.test")),
                Ok(match_result("profile.test")),
                Err(safe_error(
                    "runtime_session_lost",
                    "the runtime session is gone",
                )),
            ]),
        };
        let platform_tools = PlatformToolsSnapshot {
            adb_path: "/trusted/adb",
            runtime_generation: 1,
            platform_tools_revision: 2,
        };

        let result = start_real_execution_inner_with_runtime(
            &review_handle,
            Some(&state),
            &state.handles,
            &state.root_qualification,
            &mut executions,
            &runtime,
            &platform_tools,
        );

        let error = result.expect_err("a lost start runtime session must fail the start");
        assert!(error.contains("runtime_session_lost"), "{error}");
        assert_eq!(
            runtime
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(request_type, _)| request_type == "startExecution")
                .count(),
            1,
            "the loss must be observed on the one authoritative start request"
        );
        assert!(
            executions.has_in_flight(),
            "a lost real-start response must keep later executions blocked"
        );
        assert!(
            state
                .handles
                .lock()
                .unwrap()
                .review(&review_handle)
                .is_err(),
            "review authority derived from the lost runtime must be invalidated"
        );
        assert!(
            state
                .root_qualification
                .lock()
                .unwrap()
                .get(&lost_root_key)
                .is_none(),
            "root evidence derived from the lost runtime must be invalidated"
        );
        let stored = state
            .qualification_repository
            .get()
            .unwrap()
            .load_candidate(&candidate)
            .unwrap();
        assert_eq!(
            stored.payload.get("runValidity").and_then(Value::as_str),
            Some("invalid"),
            "the active attempt must fail closed when the runtime session is lost"
        );
    }

    /// Rebind one prepared review to the catalog the test app serves.
    ///
    /// Keep catalog provenance aligned with the test app when exercising
    /// request classification. Simulated-start admission checks the reviewed
    /// plan digest and session freshness, not catalog identity.
    fn rebind_review_to_test_catalog(
        handles: &Mutex<SessionHandles>,
        review_handle: &str,
    ) -> String {
        let mut handles = handles.lock().unwrap();
        let mut retained = handles.review(review_handle).unwrap().clone();
        let catalog = crate::catalog::CatalogDescriptor::for_test()
            .expect("the repository catalog should be available to execution tests");
        retained.catalog_identity = serde_json::to_value(catalog.public_identity()).unwrap();
        handles.insert_review(retained)
    }

    /// Install one managed Platform-Tools tree twice so the simulated-start
    /// seam resolves a live adb path at the revision the prepared device
    /// qualification context was built against.
    fn install_test_platform_tools(state: &AppState) {
        let mut adb = state.adb.lock().unwrap();
        for _ in 0..2 {
            let prepared = crate::adb::test_support::prepare_platform_tools_install(&adb);
            adb.activate_prepared(prepared)
                .expect("a prepared test Platform-Tools install should activate")
                .cleanup_retired_install();
        }
        assert_eq!(adb.revision(), 2);
        drop(adb);
        select_test_profile(state);
    }

    /// Start seam under test for scripted runtime-request coverage.
    #[derive(Clone, Copy)]
    enum StartSeam {
        Simulated,
        Real,
    }

    /// Observable consequences of one scripted start attempt.
    struct StartSeamOutcome {
        /// Sanitized error the seam returned.
        error: String,
        /// Runtime request types the scripted requester observed, in order.
        requests: Vec<String>,
        /// Whether execution authority remained in flight after the seam returned.
        in_flight: bool,
        /// Whether the seam failed the process-wide runtime session.
        runtime_session_lost: bool,
    }

    /// Drive one start whose runtime requests are scripted, assert the shared
    /// fail-closed consequences whenever a request proves a lost runtime session,
    /// and report the observable outcome.
    fn start_seam_runtime_loss(
        seam: StartSeam,
        responses: Vec<Result<Value, String>>,
    ) -> StartSeamOutcome {
        start_seam_runtime_loss_with_effect(seam, responses, StartSeamEffect::None)
    }

    /// One in-flight native side effect the scripted start-seam runtime commits
    /// before its scripted response is read.
    #[derive(Clone, Copy)]
    enum StartSeamEffect {
        /// Return the scripted response without touching native state.
        None,
        /// Advance the native device session epoch while a request is in flight,
        /// so the delayed response belongs to a replaced device session.
        AdvanceDeviceEpoch,
        LoseRuntimeSessionOnStartResponse,
    }

    /// Scripted runtime for the start-seam loss driver. It records every
    /// request and can commit one in-flight native side effect before the
    /// scripted response is read.
    struct StartSeamRuntime<'a> {
        handles: &'a Mutex<SessionHandles>,
        sidecar: &'a SidecarState,
        requests: Mutex<Vec<(String, Value)>>,
        responses: Mutex<Vec<Result<Value, String>>>,
        effect: StartSeamEffect,
    }

    impl RuntimeRequester for StartSeamRuntime<'_> {
        fn request(&self, request_type: &str, payload: Value) -> Result<Value, String> {
            self.requests
                .lock()
                .unwrap()
                .push((request_type.to_string(), payload));
            match self.effect {
                StartSeamEffect::AdvanceDeviceEpoch if request_type == "qualifyDevice" => {
                    let mut handles = self.handles.lock().unwrap();
                    let handle = handles
                        .single_available_device_handle()
                        .expect("the scripted device session must stay addressable");
                    let before = handles
                        .device_session_epoch(&handle)
                        .expect("the scripted device session must retain an epoch");
                    handles
                        .update_devices(&supported_inventory("transport-2"))
                        .unwrap();
                    let after = handles
                        .device_session_epoch(&handle)
                        .expect("the replaced device session must retain an epoch");
                    assert_ne!(
                        before, after,
                        "the scripted side effect must advance the native device session epoch"
                    );
                }
                StartSeamEffect::LoseRuntimeSessionOnStartResponse
                    if request_type == "startExecution" =>
                {
                    self.sidecar.invalidate_runtime_session();
                }
                _ => {}
            }
            self.responses.lock().unwrap().remove(0)
        }
    }

    /// Drive one start seam whose scripted runtime commits the requested
    /// in-flight side effect and then returns its scripted response.
    fn start_seam_runtime_loss_with_effect(
        seam: StartSeam,
        responses: Vec<Result<Value, String>>,
        effect: StartSeamEffect,
    ) -> StartSeamOutcome {
        let repository_root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repository_root.path().join("authored/recipes")).unwrap();
        std::fs::write(
            repository_root
                .path()
                .join("authored/recipes/test.recipe.yaml"),
            b"id: test.recipe\n",
        )
        .unwrap();
        let repository =
            crate::qualification_repository::QualificationRepository::new_for_test_with_source_state(
                repository_root.path().to_path_buf(),
                Box::new(NoQualificationToolRunner),
                serde_json::from_value(qualification_build_json()).unwrap(),
                crate::qualification_repository::QualificationSourceState {
                    head: "1".repeat(40),
                    tracked_worktree_clean: true,
                },
            );
        let candidate = repository
            .create_candidate(
                crate::qualification_repository::CandidateKind::QualificationRun,
                &json!({
                    "capturedAt": "2026-08-23T12:00:00Z",
                    "build": qualification_build_json(),
                }),
                None,
            )
            .unwrap();
        let (handles, root, review_handle) = prepared_real_review(false);
        let review_handle = rebind_review_to_test_catalog(&handles, &review_handle);
        let device_handle = handles
            .lock()
            .unwrap()
            .review(&review_handle)
            .unwrap()
            .device_handle
            .clone();
        let device_session_epoch = handles
            .lock()
            .unwrap()
            .device_session_epoch(&device_handle)
            .expect("prepared review must retain the device epoch");
        let provider =
            crate::qualification_repository::QualificationRepositoryProvider::for_test(repository);
        let (_app_root, app) = test_app_with_qualification(
            Mutex::new(ExecutionHandleStore::default()),
            handles,
            root,
            provider,
        );
        let state = app.state::<AppState>();
        install_test_platform_tools(&state);
        // Retain granted root evidence so the runtime-loss transition can be
        // proven to clear authority that only the lost session produced.
        let lost_root_key =
            crate::device_qualification::RootQualificationKey::new("lost-runtime-device", 3, 4);
        {
            let mut root_qualification = state.root_qualification.lock().unwrap();
            let attempt = root_qualification.begin(lost_root_key.clone()).unwrap();
            assert!(root_qualification.complete(attempt, RootQualificationState::Granted));
        }
        let session_handle =
            crate::qualification_session::session_handle_for_candidate(&candidate).unwrap();
        let mut target = qualification_session_target();
        target.manufacturer = "AYANEO".to_string();
        target.model = "Pocket S".to_string();
        target.android_version = "15".to_string();
        target.android_api = 33;
        target.abi_soc_class = "arm64-v8a".to_string();
        target.firmware_build = "original/build".to_string();
        let mut observation = qualification_session_observation();
        observation.device_handle = device_handle.clone();
        observation.session_epoch = Some(device_session_epoch);
        observation.manufacturer = Some(target.manufacturer.clone());
        observation.model = Some(target.model.clone());
        observation.android_version = Some(target.android_version.clone());
        observation.android_api = Some(target.android_api);
        observation.abi_soc_class = Some(target.abi_soc_class.clone());
        observation.firmware_build = Some(target.firmware_build.clone());
        crate::qualification_session::begin(
            &state,
            crate::qualification_session::BeginSessionRequest {
                session_handle: session_handle.clone(),
                candidate_handle: candidate.clone(),
                captured_at: "2026-08-23T12:00:00Z".to_string(),
                device_plan: "test-plan".to_string(),
                target,
                workflow: qualification_session_workflow(),
                build: serde_json::from_value(qualification_build_json()).unwrap(),
                runtime_contract: "real-execution-v1".to_string(),
                observation,
            },
        )
        .unwrap();
        crate::qualification_session::record_checkpoint(
            &state,
            &session_handle,
            "device_state_verified",
            crate::qualification_mode::QualificationCheckpointOutcome::Pass,
        )
        .unwrap();
        let fence_root = tempfile::tempdir().unwrap();
        let fence_path = fence_root.path().join("active-device-operation.marker");
        let mut executions = ExecutionHandleStore::with_durable_operation_fence(fence_path.clone());
        executions
            .reserve_start(match seam {
                StartSeam::Simulated => ExecutionKind::Simulated,
                StartSeam::Real => ExecutionKind::Real,
            })
            .unwrap();
        select_test_profile(&state);
        let mut responses = responses;
        let profile_check_index = match seam {
            StartSeam::Simulated => 2,
            StartSeam::Real => 4,
        };
        if responses.len() > profile_check_index {
            responses.insert(profile_check_index, Ok(match_result("profile.test")));
        }
        let runtime = StartSeamRuntime {
            handles: &state.handles,
            sidecar: &state.sidecar,
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(responses),
            effect,
        };

        let error = match seam {
            StartSeam::Simulated => start_simulated_execution_inner_with_runtime(
                &review_handle,
                &state,
                &mut executions,
                &runtime,
            )
            .expect_err("a scripted start seam must fail"),
            StartSeam::Real => {
                let platform_tools = PlatformToolsSnapshot {
                    adb_path: "/trusted/adb",
                    runtime_generation: 1,
                    platform_tools_revision: 2,
                };
                start_real_execution_inner_with_runtime(
                    &review_handle,
                    Some(&state),
                    &state.handles,
                    &state.root_qualification,
                    &mut executions,
                    &runtime,
                    &platform_tools,
                )
                .expect_err("a scripted start seam must fail")
            }
        };
        let in_flight = executions.has_in_flight();
        let requests = runtime
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|(request_type, _)| request_type.clone())
            .collect::<Vec<_>>();
        let may_have_accepted_real_execution = matches!(seam, StartSeam::Real)
            && requests.iter().any(|request| request == "startExecution");
        if error.contains("runtime_session_lost") {
            assert_eq!(
                in_flight, may_have_accepted_real_execution,
                "only a real start whose response may have been lost can retain mutation authority"
            );
            assert_eq!(
                fence_path.exists(),
                may_have_accepted_real_execution,
                "only a real start with an unconfirmed response retains its durable fence"
            );
            assert!(
                state
                    .handles
                    .lock()
                    .unwrap()
                    .review(&review_handle)
                    .is_err(),
                "review authority derived from the lost runtime must be invalidated"
            );
            assert!(
                state
                    .root_qualification
                    .lock()
                    .unwrap()
                    .get(&lost_root_key)
                    .is_none(),
                "root evidence derived from the lost runtime must be invalidated"
            );
            let stored = state
                .qualification_repository
                .get()
                .unwrap()
                .load_candidate(&candidate)
                .unwrap();
            assert_eq!(
                stored.payload.get("runValidity").and_then(Value::as_str),
                Some("invalid"),
                "the active attempt must fail closed when the runtime session is lost"
            );
        }
        StartSeamOutcome {
            error,
            requests,
            in_flight,
            runtime_session_lost: state.sidecar.runtime_session_was_lost(),
        }
    }

    /// Drive one simulated start whose scripted requests prove a lost runtime
    /// session and return the request types the runtime observed.
    fn simulated_start_runtime_loss(responses: Vec<Result<Value, String>>) -> Vec<String> {
        let outcome = start_seam_runtime_loss(StartSeam::Simulated, responses);
        assert!(
            outcome.error.contains("runtime_session_lost"),
            "{} after {:?}",
            outcome.error,
            outcome.requests
        );
        outcome.requests
    }

    /// Drive one real start whose scripted requests prove a lost runtime session
    /// and return the request types the runtime observed.
    fn real_start_runtime_loss(responses: Vec<Result<Value, String>>) -> Vec<String> {
        let outcome = start_seam_runtime_loss(StartSeam::Real, responses);
        assert!(
            outcome.error.contains("runtime_session_lost"),
            "{} after {:?}",
            outcome.error,
            outcome.requests
        );
        outcome.requests
    }

    /// Observable consequences of one scripted configured-app launch attempt.
    struct LaunchSeamOutcome {
        /// Result the launch path returned.
        result: Result<Value, String>,
        /// Runtime request types the scripted requester observed, in order.
        requests: Vec<String>,
        /// Whether the terminal execution mapping survived the attempt.
        mapping_retained: bool,
        /// Whether the reviewed plan retained by the execution stayed usable.
        review_retained: bool,
        /// Whether the active qualification attempt failed closed.
        attempt_invalidated: bool,
    }

    /// Drive one configured-app launch whose runtime requests are scripted.
    ///
    /// The harness builds the authority a production launch runs against: a
    /// reviewed plan with a launch step, a trusted Platform-Tools identity, one
    /// terminal execution retaining one launch action, and an active
    /// qualification attempt bound to that execution.
    fn launch_seam_outcome(responses: Vec<Result<Value, String>>) -> LaunchSeamOutcome {
        let repository_root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repository_root.path().join("authored/recipes")).unwrap();
        std::fs::write(
            repository_root
                .path()
                .join("authored/recipes/test.recipe.yaml"),
            b"id: test.recipe\n",
        )
        .unwrap();
        let repository =
            crate::qualification_repository::QualificationRepository::new_for_test_with_source_state(
                repository_root.path().to_path_buf(),
                Box::new(NoQualificationToolRunner),
                serde_json::from_value(qualification_build_json()).unwrap(),
                crate::qualification_repository::QualificationSourceState {
                    head: "1".repeat(40),
                    tracked_worktree_clean: true,
                },
            );
        let candidate = repository
            .create_candidate(
                crate::qualification_repository::CandidateKind::QualificationRun,
                &json!({
                    "capturedAt": "2026-08-23T12:00:00Z",
                    "build": qualification_build_json(),
                }),
                None,
            )
            .unwrap();
        let (handles, root, review_handle) = prepared_real_review(false);
        let provider =
            crate::qualification_repository::QualificationRepositoryProvider::for_test(repository);
        let (_app_root, app) = test_app_with_qualification(
            Mutex::new(ExecutionHandleStore::default()),
            handles,
            root,
            provider,
        );
        let state = app.state::<AppState>();
        install_test_platform_tools(&state);
        let review_handle = rebind_review_to_test_catalog(&state.handles, &review_handle);
        // The launch path resolves its launch step from the reviewed plan and
        // revalidates the trusted Platform-Tools identity the review retained.
        let review_handle = {
            let mut handles = state.handles.lock().unwrap();
            let mut retained = handles.review(&review_handle).unwrap().clone();
            retained.response["plan"] = launch_review().response["plan"].clone();
            retained.plan_digest = canonical_json_digest(&retained.response["plan"]).unwrap();
            retained.platform_tools_identity =
                Some(state.adb.lock().unwrap().installation_identity().unwrap());
            handles.insert_review(retained)
        };
        let device_handle = state
            .handles
            .lock()
            .unwrap()
            .review(&review_handle)
            .unwrap()
            .device_handle
            .clone();
        let device_session_epoch = state
            .handles
            .lock()
            .unwrap()
            .device_session_epoch(&device_handle)
            .expect("the prepared review must retain the device epoch");
        // One terminal execution that retained exactly one launch action.
        let (execution_handle, action) = {
            let mut executions = state.executions.lock().unwrap();
            executions.reserve_start(ExecutionKind::Real).unwrap();
            let mapping = executions.bind_started(
                ExecutionKind::Real,
                "sidecar-real".into(),
                review_handle.clone(),
                state
                    .handles
                    .lock()
                    .unwrap()
                    .review(&review_handle)
                    .unwrap()
                    .clone(),
            );
            let report = eligible_launch_report("succeeded");
            executions.mark_terminal_with_report(
                ExecutionKind::Real,
                &mapping.public_handle,
                report.clone(),
                json!({ "status": "ready" }),
            );
            let handle = executions
                .launch_action(&mapping, &report)
                .expect("the terminal report must retain one launch action");
            let action = executions
                .consume_launch_action(handle["handle"].as_str().unwrap())
                .unwrap();
            (mapping.public_handle, action)
        };
        // Retain granted root evidence so a process-wide runtime loss can be
        // proven to clear authority that only the lost session produced.
        let lost_root_key = crate::device_qualification::RootQualificationKey::new(
            "launch-runtime-loss-device",
            device_session_epoch,
            35,
        );
        {
            let mut root_qualification = state.root_qualification.lock().unwrap();
            let attempt = root_qualification.begin(lost_root_key.clone()).unwrap();
            assert!(root_qualification.complete(attempt, RootQualificationState::Granted));
        }
        // An active qualification attempt that owns the same device authority
        // and is bound to the terminal execution, so a proven process-wide
        // runtime loss can be shown to fail it closed.
        let session_handle =
            crate::qualification_session::session_handle_for_candidate(&candidate).unwrap();
        let mut observation = qualification_session_observation_for(&device_handle);
        observation.session_epoch = Some(device_session_epoch);
        crate::qualification_session::begin(
            &state,
            crate::qualification_session::BeginSessionRequest {
                session_handle: session_handle.clone(),
                candidate_handle: candidate.clone(),
                captured_at: "2026-08-23T12:00:00Z".to_string(),
                device_plan: "test-plan".to_string(),
                target: qualification_session_target(),
                workflow: qualification_session_workflow(),
                build: serde_json::from_value(qualification_build_json()).unwrap(),
                runtime_contract: "real-execution-v1".to_string(),
                observation,
            },
        )
        .expect("the attempt should begin against the prepared candidate");
        crate::qualification_session::record_checkpoint(
            &state,
            &session_handle,
            "device_state_verified",
            crate::qualification_mode::QualificationCheckpointOutcome::Pass,
        )
        .expect("the required checkpoint should be recorded");
        crate::qualification_session::observe(
            &state,
            crate::qualification_session::QualificationLifecycleObservation::RealExecutionAdmitted(
                Box::new(
                    crate::qualification_session::ExecutionAdmissionObservation {
                        execution_handle: execution_handle.clone(),
                        review: qualification_admission_review_for(&device_handle),
                        device_handle: device_handle.clone(),
                    },
                ),
            ),
        );

        let mut responses = responses;
        if responses.len() > 2 {
            responses.insert(2, Ok(match_result("profile.test")));
        }
        select_test_profile(&state);
        let runtime = StartSeamRuntime {
            handles: &state.handles,
            sidecar: &state.sidecar,
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(responses),
            effect: StartSeamEffect::None,
        };
        // The trusted Platform-Tools resolver is injected because a physically
        // signed installation cannot exist in a test environment.
        let result = launch_configured_app_after_consumption_with_platform_tools(
            &state,
            &action,
            &runtime,
            |_state, _review| {
                Ok(crate::commands::AdbRuntimeSnapshot {
                    adb_path: "/trusted/adb".to_string(),
                    revision: 2,
                })
            },
        );
        let requests = runtime
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|(request_type, _)| request_type.clone())
            .collect();
        let attempt_invalidated = state
            .qualification_repository
            .get()
            .unwrap()
            .load_candidate(&candidate)
            .unwrap()
            .payload
            .get("runValidity")
            .and_then(Value::as_str)
            == Some("invalid");
        let mapping_retained = state
            .executions
            .lock()
            .unwrap()
            .mapping(ExecutionKind::Real, &execution_handle, "missing")
            .is_ok();
        let review_retained = state.handles.lock().unwrap().review(&review_handle).is_ok();
        LaunchSeamOutcome {
            result,
            requests,
            mapping_retained,
            review_retained,
            attempt_invalidated,
        }
    }

    /// One proven runtime-session loss at a configured-app launch request seam
    /// must reach the frontend as the process-wide classification and clear the
    /// authority derived from the lost session.
    #[test]
    fn lost_runtime_during_launch_inventory_reports_process_loss_and_clears_authority() {
        let outcome = launch_seam_outcome(vec![Err(safe_error(
            "runtime_session_lost",
            "the runtime session is gone",
        ))]);
        let error = outcome.result.expect_err("the launch seam must fail");
        assert!(error.contains("runtime_session_lost"), "{error}");
        assert_eq!(outcome.requests, vec!["listAdbDevices"]);
        assert!(!outcome.mapping_retained);
        assert!(!outcome.review_retained);
        assert!(outcome.attempt_invalidated);
    }

    #[test]
    fn lost_runtime_during_launch_probe_reports_process_loss_and_clears_authority() {
        let outcome = launch_seam_outcome(vec![
            Ok(supported_inventory("transport-1")),
            Err(safe_error(
                "runtime_session_lost",
                "the runtime session is gone",
            )),
        ]);
        let error = outcome.result.expect_err("the launch seam must fail");
        assert!(error.contains("runtime_session_lost"), "{error}");
        assert_eq!(outcome.requests, vec!["listAdbDevices", "probeDevice"]);
        assert!(!outcome.mapping_retained);
        assert!(!outcome.review_retained);
        assert!(outcome.attempt_invalidated);
    }

    #[test]
    fn lost_runtime_during_launch_report_reports_process_loss_and_clears_authority() {
        let outcome = launch_seam_outcome(vec![
            Ok(supported_inventory("transport-1")),
            Ok(target_facts()),
            Err(safe_error(
                "runtime_session_lost",
                "the runtime session is gone",
            )),
        ]);
        let error = outcome.result.expect_err("the launch seam must fail");
        assert!(error.contains("runtime_session_lost"), "{error}");
        assert_eq!(
            outcome.requests,
            vec![
                "listAdbDevices",
                "probeDevice",
                "matchDevice",
                "getExecution"
            ]
        );
        assert!(!outcome.mapping_retained);
        assert!(outcome.attempt_invalidated);
    }

    #[test]
    fn lost_runtime_during_launch_request_reports_process_loss_and_clears_authority() {
        let outcome = launch_seam_outcome(vec![
            Ok(supported_inventory("transport-1")),
            Ok(target_facts()),
            Ok(json!({ "execution": eligible_launch_report("succeeded") })),
            Err(safe_error(
                "runtime_session_lost",
                "the runtime session is gone",
            )),
        ]);
        let error = outcome.result.expect_err("the launch seam must fail");
        assert!(error.contains("runtime_session_lost"), "{error}");
        assert_eq!(
            outcome.requests,
            vec![
                "listAdbDevices",
                "probeDevice",
                "matchDevice",
                "getExecution",
                "launchExecutionApp"
            ]
        );
        assert!(!outcome.mapping_retained);
        assert!(outcome.attempt_invalidated);
    }

    /// A configured-app launch whose requests all succeed keeps its existing
    /// success result.
    #[test]
    fn configured_app_launch_still_succeeds_for_a_live_runtime() {
        let outcome = launch_seam_outcome(vec![
            Ok(supported_inventory("transport-1")),
            Ok(target_facts()),
            Ok(json!({ "execution": eligible_launch_report("succeeded") })),
            Ok(json!({ "accepted": true })),
        ]);
        let result = outcome.result.expect("the launch must succeed");
        assert_eq!(result["launched"], Value::Bool(true));
        assert!(outcome.mapping_retained);
        assert!(outcome.review_retained);
        assert!(!outcome.attempt_invalidated);
    }

    /// Ordinary runtime-request failures from an otherwise-live runtime keep
    /// the bounded launch-local classifications and must not invalidate
    /// unrelated process or qualification authority.
    #[test]
    fn ordinary_launch_request_failures_keep_their_local_classifications() {
        let inventory = launch_seam_outcome(vec![Err(safe_error(
            "adb_unavailable",
            "adb could not list devices",
        ))]);
        let error = inventory.result.expect_err("the launch seam must fail");
        assert!(error.contains("device_disconnected"), "{error}");
        assert!(!error.contains("runtime_session_lost"));
        assert!(inventory.mapping_retained);
        assert!(!inventory.attempt_invalidated);

        let probe = launch_seam_outcome(vec![
            Ok(supported_inventory("transport-1")),
            Err(safe_error("probe_failed", "the device probe failed")),
        ]);
        let error = probe.result.expect_err("the launch seam must fail");
        assert!(error.contains("device_disconnected"), "{error}");
        assert!(probe.mapping_retained);
        assert!(!probe.attempt_invalidated);

        let report = launch_seam_outcome(vec![
            Ok(supported_inventory("transport-1")),
            Ok(target_facts()),
            Err(safe_error("status_failed", "the report could not be read")),
        ]);
        let error = report.result.expect_err("the launch seam must fail");
        assert!(error.contains("launch_unavailable"), "{error}");
        assert!(report.mapping_retained);
        assert!(!report.attempt_invalidated);

        let launch = launch_seam_outcome(vec![
            Ok(supported_inventory("transport-1")),
            Ok(target_facts()),
            Ok(json!({ "execution": eligible_launch_report("succeeded") })),
            Err(safe_error("launch_rejected", "the launch request failed")),
        ]);
        let error = launch.result.expect_err("the launch seam must fail");
        assert!(error.contains("launch_failed"), "{error}");
        assert!(!error.contains("runtime_session_lost"));
        assert!(launch.mapping_retained);
        assert!(!launch.attempt_invalidated);
    }

    /// A mapping-local `unknown_execution` failure stays a bounded launch
    /// failure and never becomes a process-wide runtime-session loss.
    #[test]
    fn unknown_execution_during_launch_stays_a_bounded_failure() {
        let outcome = launch_seam_outcome(vec![
            Ok(supported_inventory("transport-1")),
            Ok(target_facts()),
            Err(safe_error(
                "unknown_execution",
                "the execution mapping does not exist",
            )),
        ]);
        let error = outcome.result.expect_err("the launch seam must fail");
        assert!(error.contains("launch_unavailable"), "{error}");
        assert!(!error.contains("runtime_session_lost"));
        assert!(!outcome.mapping_retained);
        // The bounded loss drops exactly that mapping's review authority and
        // fails the attempt bound to it closed; nothing else is cleared.
        assert!(!outcome.review_retained);
        assert!(outcome.attempt_invalidated);
    }

    #[test]
    fn lost_runtime_during_simulated_inventory_clears_authority() {
        let requests = simulated_start_runtime_loss(vec![Err(safe_error(
            "runtime_session_lost",
            "the runtime session is gone",
        ))]);

        assert_eq!(requests, vec!["listAdbDevices"]);
    }

    #[test]
    fn lost_runtime_during_simulated_probe_clears_authority() {
        let requests = simulated_start_runtime_loss(vec![
            Ok(supported_inventory("transport-1")),
            Err(safe_error(
                "runtime_session_lost",
                "the runtime session is gone",
            )),
        ]);

        assert_eq!(requests, vec!["listAdbDevices", "probeDevice"]);
    }

    #[test]
    fn lost_runtime_during_simulated_start_clears_authority() {
        let requests = simulated_start_runtime_loss(vec![
            Ok(supported_inventory("transport-1")),
            Ok(target_facts()),
            Err(safe_error(
                "runtime_session_lost",
                "the runtime session is gone",
            )),
        ]);

        assert_eq!(
            requests,
            vec![
                "listAdbDevices",
                "probeDevice",
                "matchDevice",
                "startExecution"
            ]
        );
    }

    #[test]
    fn lost_runtime_during_real_inventory_clears_authority() {
        let requests = real_start_runtime_loss(vec![Err(safe_error(
            "runtime_session_lost",
            "the runtime session is gone",
        ))]);

        assert_eq!(requests, vec!["listAdbDevices"]);
    }

    #[test]
    fn lost_runtime_during_real_probe_clears_authority() {
        let requests = real_start_runtime_loss(vec![
            Ok(supported_inventory("transport-1")),
            Err(safe_error(
                "runtime_session_lost",
                "the runtime session is gone",
            )),
        ]);

        assert_eq!(requests, vec!["listAdbDevices", "probeDevice"]);
    }

    #[test]
    fn lost_runtime_during_real_qualification_probe_clears_authority() {
        let requests = real_start_runtime_loss(vec![
            Ok(supported_inventory("transport-1")),
            Ok(target_facts()),
            Err(safe_error(
                "runtime_session_lost",
                "the runtime session is gone",
            )),
        ]);

        assert_eq!(
            requests,
            vec!["listAdbDevices", "probeDevice", "qualifyDevice"]
        );
    }

    #[test]
    fn lost_runtime_during_real_match_clears_authority() {
        let requests = real_start_runtime_loss(vec![
            Ok(supported_inventory("transport-1")),
            Ok(target_facts()),
            Ok(supported_qualification()),
            Err(safe_error(
                "runtime_session_lost",
                "the runtime session is gone",
            )),
        ]);

        assert_eq!(
            requests,
            vec![
                "listAdbDevices",
                "probeDevice",
                "qualifyDevice",
                "matchDevice"
            ]
        );
    }

    /// A passive qualification probe can prove the shared runtime session is
    /// gone while the device session it answered for has already been
    /// replaced. The proven loss must still take the ordered runtime-loss
    /// transition instead of being reported as an ordinary device change.
    #[test]
    fn device_change_during_lost_probe_still_clears_runtime_authority() {
        let outcome = start_seam_runtime_loss_with_effect(
            StartSeam::Real,
            vec![
                Ok(supported_inventory("transport-1")),
                Ok(target_facts()),
                Err(safe_error(
                    "runtime_session_lost",
                    "the runtime session is gone",
                )),
            ],
            StartSeamEffect::AdvanceDeviceEpoch,
        );

        assert!(
            outcome.error.contains("runtime_session_lost"),
            "a device change that arrives with a lost-runtime probe response must not mask the proven loss: {}",
            outcome.error
        );
        assert_eq!(
            outcome.requests,
            vec!["listAdbDevices", "probeDevice", "qualifyDevice"]
        );
    }

    #[test]
    fn ordinary_real_start_device_failures_keep_their_product_classification() {
        let inventory = start_seam_runtime_loss(
            StartSeam::Real,
            vec![Err(safe_error(
                "device_unavailable",
                "adb could not list devices",
            ))],
        );
        assert!(
            inventory.error.contains("device_disconnected"),
            "{}",
            inventory.error
        );
        assert!(
            !inventory.error.contains("runtime_session_lost"),
            "{}",
            inventory.error
        );
        assert!(
            inventory.in_flight,
            "an ordinary inventory failure must leave the caller's reservation intact"
        );
        assert!(
            !inventory.runtime_session_lost,
            "a pre-acceptance failure must not fail the runtime session"
        );
        assert_eq!(inventory.requests, vec!["listAdbDevices"]);

        let probe = start_seam_runtime_loss(
            StartSeam::Real,
            vec![
                Ok(supported_inventory("transport-1")),
                Err(safe_error(
                    "device_unavailable",
                    "adb could not probe the device",
                )),
            ],
        );
        assert!(
            probe.error.contains("device_disconnected"),
            "{}",
            probe.error
        );
        assert!(
            !probe.error.contains("runtime_session_lost"),
            "{}",
            probe.error
        );
        assert!(
            probe.in_flight,
            "an ordinary probe failure must leave the caller's reservation intact"
        );
        assert!(
            !probe.runtime_session_lost,
            "a pre-acceptance failure must not fail the runtime session"
        );
        assert_eq!(probe.requests, vec!["listAdbDevices", "probeDevice"]);
    }

    #[test]
    fn accepted_real_start_without_execution_object_fails_the_runtime_session_closed() {
        let outcome = start_seam_runtime_loss(
            StartSeam::Real,
            vec![
                Ok(supported_inventory("transport-1")),
                Ok(target_facts()),
                Ok(supported_qualification()),
                Ok(match_result("profile.test")),
                Ok(json!({ "accepted": true })),
            ],
        );

        assert!(
            outcome.error.contains("runtime_session_lost"),
            "{}",
            outcome.error
        );
        assert!(
            outcome.runtime_session_lost,
            "an accepted start without a local execution identity must fail and stop the runtime session"
        );
        assert!(
            outcome.in_flight,
            "an accepted real start without a local execution identity must retain a recovery fence"
        );
        assert_eq!(
            outcome.requests.last().map(String::as_str),
            Some("startExecution")
        );
        assert_eq!(
            outcome
                .requests
                .iter()
                .filter(|request| *request == "probeDevice")
                .count(),
            1,
            "the ownership failure must not add a second device probe"
        );
    }

    #[test]
    fn accepted_real_start_with_empty_execution_id_fails_the_runtime_session_closed() {
        let outcome = start_seam_runtime_loss(
            StartSeam::Real,
            vec![
                Ok(supported_inventory("transport-1")),
                Ok(target_facts()),
                Ok(supported_qualification()),
                Ok(match_result("profile.test")),
                Ok(json!({ "execution": { "executionId": "" } })),
            ],
        );

        assert!(
            outcome.error.contains("runtime_session_lost"),
            "{}",
            outcome.error
        );
        assert!(
            outcome.runtime_session_lost,
            "an empty execution id cannot own the accepted execution, so the runtime session must fail closed"
        );
        assert!(
            outcome.in_flight,
            "an accepted real start without an execution id must retain a recovery fence"
        );
    }

    #[test]
    fn rejected_real_start_keeps_its_bounded_error_and_a_live_runtime_session() {
        let outcome = start_seam_runtime_loss(
            StartSeam::Real,
            vec![
                Ok(supported_inventory("transport-1")),
                Ok(target_facts()),
                Ok(supported_qualification()),
                Ok(match_result("profile.test")),
                Err(json!({
                    "code": "execution_start_failed",
                    "message": "The runtime rejected the start request.",
                    "details": { "code": "artifact_not_ready" },
                })
                .to_string()),
            ],
        );

        assert!(
            outcome.error.contains("artifact_not_ready"),
            "{}",
            outcome.error
        );
        assert!(
            !outcome.error.contains("runtime_session_lost"),
            "a structured rejection of the start request is a bounded product error: {}",
            outcome.error
        );
        assert!(
            !outcome.runtime_session_lost,
            "a rejected start must not kill the runtime session"
        );
        assert!(
            !outcome.in_flight,
            "a proven start rejection must release its reservation and fence"
        );
    }

    #[test]
    fn concurrent_runtime_loss_preserves_durable_fence_after_start_rejection() {
        let outcome = start_seam_runtime_loss_with_effect(
            StartSeam::Real,
            vec![
                Ok(supported_inventory("transport-1")),
                Ok(target_facts()),
                Ok(supported_qualification()),
                Ok(match_result("profile.test")),
                Err(json!({
                    "code": "execution_start_failed",
                    "message": "The runtime rejected the start request.",
                    "details": { "code": "artifact_not_ready" },
                })
                .to_string()),
            ],
            StartSeamEffect::LoseRuntimeSessionOnStartResponse,
        );

        assert!(
            outcome.error.contains("runtime_session_lost"),
            "{}",
            outcome.error
        );
        assert!(outcome.runtime_session_lost);
        assert!(outcome.in_flight);
    }

    #[test]
    fn ordinary_simulated_start_failures_keep_their_product_classification() {
        let (handles, root, review_handle) = prepared_real_review(false);
        let review_handle = rebind_review_to_test_catalog(&handles, &review_handle);
        let (_app_root, app) = test_app(Mutex::new(ExecutionHandleStore::default()), handles, root);
        let state = app.state::<AppState>();
        install_test_platform_tools(&state);

        let mut inventory_executions = ExecutionHandleStore::default();
        inventory_executions
            .reserve_start(ExecutionKind::Simulated)
            .unwrap();
        let inventory_runtime = ScriptedRuntime {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(vec![Err(safe_error("adb_unavailable", "private detail"))]),
        };
        let inventory_error = start_simulated_execution_inner_with_runtime(
            &review_handle,
            &state,
            &mut inventory_executions,
            &inventory_runtime,
        )
        .unwrap_err();
        assert!(
            inventory_error.contains("review_stale"),
            "{inventory_error}"
        );
        assert!(!inventory_error.contains("runtime_session_lost"));
        assert!(!inventory_error.contains("private"));
        assert!(
            inventory_executions.has_in_flight(),
            "an ordinary failure keeps the caller-owned reservation for cleanup"
        );

        let mut probe_executions = ExecutionHandleStore::default();
        probe_executions
            .reserve_start(ExecutionKind::Simulated)
            .unwrap();
        let probe_runtime = ScriptedRuntime {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(vec![
                Ok(supported_inventory("transport-1")),
                Err(safe_error("adb_unavailable", "private detail")),
            ]),
        };
        let probe_error = start_simulated_execution_inner_with_runtime(
            &review_handle,
            &state,
            &mut probe_executions,
            &probe_runtime,
        )
        .unwrap_err();
        assert!(probe_error.contains("review_stale"), "{probe_error}");
        assert!(!probe_error.contains("runtime_session_lost"));
        assert!(!probe_error.contains("private"));

        let mut start_executions = ExecutionHandleStore::default();
        start_executions
            .reserve_start(ExecutionKind::Simulated)
            .unwrap();
        let start_runtime = ScriptedRuntime {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(vec![
                Ok(supported_inventory("transport-1")),
                Ok(target_facts()),
                Err(safe_error("execution_in_progress", "private detail")),
            ]),
        };
        let start_error = start_simulated_execution_inner_with_runtime(
            &review_handle,
            &state,
            &mut start_executions,
            &start_runtime,
        )
        .unwrap_err();
        assert!(
            start_error.contains("execution_in_progress"),
            "{start_error}"
        );
        assert!(!start_error.contains("runtime_session_lost"));
    }

    #[test]
    fn final_catalog_profile_drift_invalidates_selection_and_blocks_product_admission() {
        let repository_root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repository_root.path().join("authored/recipes")).unwrap();
        std::fs::write(
            repository_root
                .path()
                .join("authored/recipes/test.recipe.yaml"),
            b"id: test.recipe\n",
        )
        .unwrap();
        let repository =
            crate::qualification_repository::QualificationRepository::new_for_test_with_source_state(
                repository_root.path().to_path_buf(),
                Box::new(NoQualificationToolRunner),
                serde_json::from_value(qualification_build_json()).unwrap(),
                crate::qualification_repository::QualificationSourceState {
                    head: "1".repeat(40),
                    tracked_worktree_clean: true,
                },
            );
        let candidate = repository
            .create_candidate(
                crate::qualification_repository::CandidateKind::QualificationRun,
                &json!({
                    "capturedAt": "2026-08-23T12:00:00Z",
                    "build": qualification_build_json(),
                }),
                None,
            )
            .unwrap();
        let (handles, root, review_handle) = prepared_real_review(false);
        let device_handle = handles
            .lock()
            .unwrap()
            .review(&review_handle)
            .unwrap()
            .device_handle
            .clone();
        let device_session_epoch = handles
            .lock()
            .unwrap()
            .device_session_epoch(&device_handle)
            .expect("prepared review must retain the device epoch");
        let provider =
            crate::qualification_repository::QualificationRepositoryProvider::for_test(repository);
        let (_app_root, app) = test_app_with_qualification(
            Mutex::new(ExecutionHandleStore::default()),
            handles,
            root,
            provider,
        );
        let state = app.state::<AppState>();
        align_test_adb_revision(&state, 2);
        let session_handle =
            crate::qualification_session::session_handle_for_candidate(&candidate).unwrap();
        let mut observation = qualification_session_observation();
        observation.device_handle = device_handle.clone();
        observation.session_epoch = Some(device_session_epoch);
        crate::qualification_session::begin(
            &state,
            crate::qualification_session::BeginSessionRequest {
                session_handle,
                candidate_handle: candidate.clone(),
                captured_at: "2026-08-23T12:00:00Z".to_string(),
                device_plan: "test-plan".to_string(),
                target: qualification_session_target(),
                workflow: qualification_session_workflow(),
                build: serde_json::from_value(qualification_build_json()).unwrap(),
                runtime_contract: "real-execution-v1".to_string(),
                observation,
            },
        )
        .unwrap();
        let mut executions = ExecutionHandleStore::default();
        executions.reserve_start(ExecutionKind::Real).unwrap();
        select_test_profile(&state);
        let runtime = ScriptedRuntime {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(vec![
                Ok(supported_inventory("transport-1")),
                Ok(json!({
                    "manufacturer": "AYANEO",
                    "model": "Pocket S",
                    "android_version": "15",
                    "android_api_level": 33,
                    "firmware_build": "original/build",
                })),
                Ok(supported_qualification()),
                Ok(match_result("profile.changed")),
                Ok(json!({ "execution": { "executionId": "sidecar-final-gate" } })),
            ]),
        };
        let platform_tools = PlatformToolsSnapshot {
            adb_path: "/trusted/adb",
            runtime_generation: 1,
            platform_tools_revision: 2,
        };

        let result = start_real_execution_inner_with_runtime(
            &review_handle,
            Some(&state),
            &state.handles,
            &state.root_qualification,
            &mut executions,
            &runtime,
            &platform_tools,
        );

        assert!(
            result.is_err(),
            "profile drift must block product admission: {result:?}; requests: {:?}",
            runtime
                .requests
                .lock()
                .unwrap()
                .iter()
                .map(|(kind, _)| kind)
                .collect::<Vec<_>>()
        );
        assert!(
            !state.sidecar.runtime_session_was_lost(),
            "a usable accepted start must leave the runtime session alive"
        );
        let requests = runtime.requests.lock().unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|(request_type, _)| request_type == "probeDevice")
                .count(),
            1,
            "profile revalidation must reuse the product's final probe facts"
        );
        assert_eq!(
            requests
                .iter()
                .filter(|(request_type, _)| request_type == "startExecution")
                .count(),
            0
        );
        drop(requests);
        let stored = state
            .qualification_repository
            .get()
            .unwrap()
            .load_candidate(&candidate)
            .unwrap();
        assert_eq!(stored.payload["runValidity"], "invalid");
    }

    #[test]
    fn final_probe_target_mismatch_is_observed_before_product_validation_returns() {
        let repository_root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repository_root.path().join("authored/recipes")).unwrap();
        std::fs::write(
            repository_root
                .path()
                .join("authored/recipes/test.recipe.yaml"),
            b"id: test.recipe\n",
        )
        .unwrap();
        let repository =
            crate::qualification_repository::QualificationRepository::new_for_test_with_source_state(
                repository_root.path().to_path_buf(),
                Box::new(NoQualificationToolRunner),
                serde_json::from_value(qualification_build_json()).unwrap(),
                crate::qualification_repository::QualificationSourceState {
                    head: "1".repeat(40),
                    tracked_worktree_clean: true,
                },
            );
        let candidate = repository
            .create_candidate(
                crate::qualification_repository::CandidateKind::QualificationRun,
                &json!({
                    "capturedAt": "2026-08-23T12:00:00Z",
                    "build": qualification_build_json(),
                }),
                None,
            )
            .unwrap();
        let (handles, root, review_handle) = prepared_real_review(false);
        let device_handle = handles
            .lock()
            .unwrap()
            .review(&review_handle)
            .unwrap()
            .device_handle
            .clone();
        let provider =
            crate::qualification_repository::QualificationRepositoryProvider::for_test(repository);
        let (_app_root, app) = test_app_with_qualification(
            Mutex::new(ExecutionHandleStore::default()),
            handles,
            root,
            provider,
        );
        let state = app.state::<AppState>();
        align_test_adb_revision(&state, 2);
        let session_handle =
            crate::qualification_session::session_handle_for_candidate(&candidate).unwrap();
        let mut target = qualification_session_target();
        target.manufacturer = "AYANEO".to_string();
        target.model = "Pocket S".to_string();
        target.android_version = "15".to_string();
        target.android_api = 33;
        target.abi_soc_class = "arm64-v8a".to_string();
        target.firmware_build = "original/build".to_string();
        let mut observation = qualification_session_observation();
        observation.device_handle = device_handle;
        observation.manufacturer = Some(target.manufacturer.clone());
        observation.model = Some(target.model.clone());
        observation.android_version = Some(target.android_version.clone());
        observation.android_api = Some(target.android_api);
        observation.abi_soc_class = Some(target.abi_soc_class.clone());
        observation.firmware_build = Some(target.firmware_build.clone());
        crate::qualification_session::begin(
            &state,
            crate::qualification_session::BeginSessionRequest {
                session_handle,
                candidate_handle: candidate.clone(),
                captured_at: "2026-08-23T12:00:00Z".to_string(),
                device_plan: "test-plan".to_string(),
                target,
                workflow: qualification_session_workflow(),
                build: serde_json::from_value(qualification_build_json()).unwrap(),
                runtime_contract: "real-execution-v1".to_string(),
                observation,
            },
        )
        .unwrap();
        let mut executions = ExecutionHandleStore::default();
        executions.reserve_start(ExecutionKind::Real).unwrap();
        let runtime = ScriptedRuntime {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(vec![
                Ok(supported_inventory("transport-1")),
                Ok(json!({
                    "manufacturer": "Different Manufacturer",
                    "model": "Pocket S",
                    "android_version": "15",
                    "android_api_level": 33,
                    "firmware_build": "original/build",
                })),
            ]),
        };
        let platform_tools = PlatformToolsSnapshot {
            adb_path: "/trusted/adb",
            runtime_generation: 1,
            platform_tools_revision: 2,
        };

        let result = start_real_execution_inner_with_runtime(
            &review_handle,
            Some(&state),
            &state.handles,
            &state.root_qualification,
            &mut executions,
            &runtime,
            &platform_tools,
        );

        assert!(
            result.is_err(),
            "product target validation must still reject drift"
        );
        let requests = runtime.requests.lock().unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|(request_type, _)| request_type == "probeDevice")
                .count(),
            1,
            "qualification must consume the same final probe as product validation"
        );
        assert!(!requests
            .iter()
            .any(|(request_type, _)| request_type == "startExecution"));
        drop(requests);
        let stored = state
            .qualification_repository
            .get()
            .unwrap()
            .load_candidate(&candidate)
            .unwrap();
        assert_eq!(stored.payload["runValidity"], "invalid");
    }

    #[test]
    fn lost_execution_without_retained_report_does_not_offer_report_export() {
        let snapshot = lost_real_execution_snapshot("execution-lost", None);

        assert_eq!(
            snapshot["terminalPolicy"]["availableControls"],
            json!(["fresh_workflow"]),
            "report export is only available when the report is retained"
        );
    }

    #[test]
    fn integrated_real_preflight_starts_once_for_current_supported_non_root_context() {
        let (handles, root, review_handle) = prepared_real_review(false);
        let (result, starts) = run_integrated_case(
            &review_handle,
            &handles,
            &root,
            supported_inventory("transport-1"),
            Some(supported_qualification()),
            1,
            2,
        );
        assert!(
            result.is_ok(),
            "current supported context rejected: {result:?}"
        );
        assert_eq!(starts, 1);
    }

    #[test]
    fn accepted_real_start_without_identity_fails_closed_without_qualification_state() {
        let (handles, root, review_handle) = prepared_real_review(false);
        let runtime = ScriptedRuntime {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(vec![
                Ok(supported_inventory("transport-1")),
                Ok(target_facts()),
                Ok(supported_qualification()),
                Ok(json!({ "accepted": true })),
            ]),
        };
        let mut executions = ExecutionHandleStore::default();
        executions.reserve_start(ExecutionKind::Real).unwrap();
        let platform_tools = PlatformToolsSnapshot {
            adb_path: "/trusted/adb",
            runtime_generation: 1,
            platform_tools_revision: 2,
        };

        let error = start_real_execution_inner_with_runtime(
            &review_handle,
            None,
            &handles,
            &root,
            &mut executions,
            &runtime,
            &platform_tools,
        )
        .expect_err("an accepted start without a local execution identity must fail closed");

        assert!(error.contains("runtime_session_lost"), "{error}");
        assert!(
            executions.has_in_flight(),
            "an accepted start without identity must retain a fail-closed execution fence"
        );
        assert!(
            executions.real_in_flight(),
            "the unresolved start must block a second real execution"
        );
    }

    #[test]
    fn deterministic_runtime_records_existing_phase_zero_request_shape() {
        let runtime = FakeRuntime {
            requests: Mutex::new(Vec::new()),
            result: Ok(json!({})),
        };
        runtime
            .request(
                "getExecutionEvents",
                json!({ "executionId": "private", "afterSequence": 7 }),
            )
            .unwrap();
        let requests = runtime.requests.lock().unwrap();
        assert_eq!(requests[0].0, "getExecutionEvents");
        assert_eq!(requests[0].1["afterSequence"], 7);
    }

    #[test]
    fn deterministic_runtime_proves_start_is_forced_dry_run_with_retained_data() {
        let runtime = FakeRuntime {
            requests: Mutex::new(Vec::new()),
            result: Ok(json!({ "execution": { "executionId": "sidecar-private" } })),
        };
        let retained = review();
        request_dry_run_start(&runtime, &retained).unwrap();
        let requests = runtime.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "startExecution");
        assert_eq!(requests[0].1["mode"], "dry_run");
        assert_eq!(requests[0].1["plan"], retained.response["plan"]);
        assert_eq!(requests[0].1["planDigest"], retained.plan_digest);
        assert_eq!(requests[0].1["targetDevice"], retained.target);
        assert!(requests[0].1.get("adbPath").is_none());
        assert!(requests[0].1.get("runtimeRoot").is_none());
        assert!(requests[0].1.get("cacheRoot").is_none());
    }

    #[test]
    fn simulated_retroarch_modes_keep_the_reviewed_plan_and_project_backend_reports() {
        for (source_kind, bytes) in [
            ("generated", b"video_threaded=false\n".as_slice()),
            (
                "uploaded",
                b"video_threaded = true\ncustom = \"as supplied\"\n".as_slice(),
            ),
        ] {
            let source_digest = format!("{:x}", Sha256::digest(bytes));
            let package_id = "com.retroarch.aarch64";
            let catalog_identity = serde_json::to_value(
                crate::catalog::CatalogDescriptor::for_test()
                    .expect("the repository catalog should be available to execution tests")
                    .public_identity(),
            )
            .unwrap();
            let artifact = json!({
                "type": "configuration_artifact",
                "schemaVersion": 1,
                "bytes": bytes,
                "byteLength": bytes.len(),
                "sha256": source_digest,
                "sourceIdentity": {
                    "recipeId": "app.retroarch.provision",
                    "kind": source_kind,
                    "sha256": source_digest,
                    "byteLength": bytes.len(),
                },
                "targetIdentity": {
                    "appId": "retroarch",
                    "packageId": package_id,
                    "targetId": "config",
                    "androidUserId": 0,
                    "target": {
                        "kind": "file",
                        "location": "external_app_data",
                        "path": "files/retroarch.cfg",
                    },
                },
                "absencePrecondition": {
                    "status": "confirmed_absent",
                    "authority": "device",
                    "targetPath": "/storage/emulated/0/Android/data/com.retroarch.aarch64/files/retroarch.cfg",
                    "parentPath": "/storage/emulated/0/Android/data/com.retroarch.aarch64/files",
                    "parentBinding": "reviewed-device-parent",
                    "entryName": "retroarch.cfg",
                },
            });
            let plan = json!({
                "kind": "execution_plan",
                "id": format!("plan.retroarch.{source_kind}"),
                "source": {
                    "device_profile_ref": "ayaneo.generic",
                    "selected_recipe_refs": ["app.retroarch.provision"],
                    "catalog": catalog_identity,
                },
                "resolved_inputs": [{
                    "recipeId": "app.retroarch.provision",
                    "inputId": "retroarch_cfg_source",
                    "value": if source_kind == "generated" { "managed" } else { "uploaded" },
                }],
                "apps": [{ "id": "retroarch", "package_id": package_id }],
                "recipes": [{
                    "id": "app.retroarch.provision",
                    "name": "RetroArch provisioning",
                    "description": "Install and configure RetroArch.",
                }],
                "steps": [{
                    "id": "app.retroarch.provision/seed_retroarch_cfg",
                    "recipe_ref": "app.retroarch.provision",
                    "app_id": "retroarch",
                    "type": "copy_files",
                    "name": "Create RetroArch configuration",
                    "note": "Create the reviewed configuration file.",
                    "dependencies": [],
                    "constraints": { "capabilities": [], "conflicts_with": [] },
                    "params": {
                        "source": { "value": artifact },
                        "dest": { "value": { "app_target": "config" } },
                        "copy_policy": { "value": "create_only" },
                    },
                    "skip_if": [],
                    "verify": [],
                }],
                "target_device": {
                    "serial": "sensitive-serial",
                    "manufacturer": "AYANEO",
                    "model": "Pocket S",
                    "android_api_level": 33,
                },
            });
            let (handles, root, initial_review_handle) = prepared_real_review(false);
            let initial_review_handle =
                rebind_review_to_test_catalog(&handles, &initial_review_handle);
            let mut retained = handles
                .lock()
                .unwrap()
                .review(&initial_review_handle)
                .unwrap()
                .clone();
            retained.response["plan"] = plan.clone();
            retained.response["executionMode"] = json!("dry_run");
            retained.plan_digest = canonical_json_digest(&plan).unwrap();
            let device_handle = retained.device_handle.clone();
            handles
                .lock()
                .unwrap()
                .discard_review(&initial_review_handle)
                .unwrap();
            let (_app_root, app) =
                test_app(Mutex::new(ExecutionHandleStore::default()), handles, root);
            let state = app.state::<AppState>();
            install_test_platform_tools(&state);
            let platform_tools = crate::commands::current_adb_runtime_snapshot(&state).unwrap();
            let runtime_generation = state.sidecar.try_generation().unwrap();
            {
                let mut handles = state.handles.lock().unwrap();
                let mut context = handles
                    .qualification_context(&device_handle)
                    .expect("the current test device should retain qualification context");
                context.runtime_generation = runtime_generation;
                context.platform_tools_revision = platform_tools.revision;
                assert!(handles.set_qualification_context(context));
            }
            let preflight_runtime = ScriptedRuntime {
                responses: Mutex::new(vec![Ok(supported_inventory("transport-1"))]),
                requests: Mutex::new(Vec::new()),
            };
            {
                let mut execution_store = ExecutionHandleStore::default();
                let mut executions = ExecutionStoreAccess::borrowed(&mut execution_store);
                list_and_reconcile_preflight_inventory(
                    &state,
                    &preflight_runtime,
                    &platform_tools,
                    Some(&mut executions),
                )
                .expect("the current device inventory should be reconciled before qualification");
            }
            let context = state
                .handles
                .lock()
                .unwrap()
                .qualification_context(&device_handle)
                .expect("the current test device should retain qualification context");
            let initial_root_key = RootQualificationKey::from_context(&context);
            let root_attempt = state
                .root_qualification
                .lock()
                .unwrap()
                .begin(initial_root_key.clone())
                .unwrap();
            assert!(state
                .root_qualification
                .lock()
                .unwrap()
                .complete_with_route(
                    root_attempt,
                    RootQualificationState::Granted,
                    Some(crate::device_qualification::RootShellRoute::SuCommand),
                ));
            crate::qualification_session::observe_in_transition(
                &state,
                crate::qualification_session::QualificationLifecycleObservation::RootChecked {
                    device_handle: device_handle.clone(),
                    session_epoch: context.session_epoch,
                    root_state: RootQualificationState::Granted,
                },
            );
            let current_context = state
                .handles
                .lock()
                .unwrap()
                .qualification_context(&device_handle)
                .expect("root observation should retain the current device context");
            let root_key = RootQualificationKey::from_context(&current_context);
            if root_key != initial_root_key {
                let root_attempt = state
                    .root_qualification
                    .lock()
                    .unwrap()
                    .begin(root_key.clone())
                    .unwrap();
                assert!(state
                    .root_qualification
                    .lock()
                    .unwrap()
                    .complete_with_route(
                        root_attempt,
                        RootQualificationState::Granted,
                        Some(crate::device_qualification::RootShellRoute::SuCommand),
                    ));
            }
            retained.qualification_context = Some(current_context);
            let review_handle = state
                .handles
                .lock()
                .unwrap()
                .insert_review(retained.clone());

            let configuration_report = json!({
                "schemaVersion": 1,
                "operation": "create_only",
                "outcome": "simulated_create_verified",
                "sourceKind": source_kind,
                "sha256": source_digest,
                "byteLength": bytes.len(),
                "target": { "appId": "retroarch", "targetId": "config" },
                "verificationScope": "dry_run_sandbox",
                "mayHaveChanged": true,
                "simulated": true,
                "appliedToDevice": false,
                "verified": true,
                "cleanup": { "status": "not_required", "warnings": [] },
            });
            let terminal_report = json!({
                "executionId": format!("sidecar-{source_kind}"),
                "status": "succeeded",
                "startedAt": "2026-11-10T00:00:00Z",
                "finishedAt": "2026-11-10T00:00:01Z",
                "latestSequence": 1,
                "recipes": [{
                    "recipeId": "app.retroarch.provision",
                    "name": "RetroArch provisioning",
                    "status": "succeeded",
                    "steps": [{
                        "stepId": "app.retroarch.provision/seed_retroarch_cfg",
                        "name": "Create RetroArch configuration",
                        "note": "Create the reviewed configuration file.",
                        "status": "succeeded",
                        "outputs": {
                            "configuration_create_report": {
                                "type": "configuration_create_report",
                                "value": configuration_report,
                            },
                        },
                    }],
                }],
                "warnings": [],
                "errors": [],
            });
            select_test_profile(&state);
            let runtime = ScriptedRuntime {
                requests: Mutex::new(Vec::new()),
                responses: Mutex::new(vec![
                    Ok(supported_inventory("transport-1")),
                    Ok(target_facts()),
                    Ok(match_result("profile.test")),
                    Ok(json!({
                        "execution": {
                            "executionId": format!("sidecar-{source_kind}"),
                            "status": "running",
                            "recipes": [],
                        }
                    })),
                    Ok(json!({ "execution": terminal_report })),
                ]),
            };

            let started = {
                let mut executions = state.executions.lock().unwrap();
                executions.reserve_start(ExecutionKind::Simulated).unwrap();
                start_simulated_execution_inner_with_runtime(
                    &review_handle,
                    &state,
                    &mut executions,
                    &runtime,
                )
                .unwrap()
            };
            let execution_handle = started["executionHandle"].as_str().unwrap();
            let completed =
                get_simulated_execution_with_runtime(&state, &runtime, execution_handle).unwrap();

            assert_eq!(completed["status"], "succeeded");
            assert_eq!(completed["simulated"], true);
            assert_eq!(completed["verificationScope"], "simulation_only");
            assert_eq!(
                completed["recipes"][0]["steps"][0]["message"],
                "The configuration file was simulated in a sandbox; no device file was changed."
            );
            let requests = runtime.requests.lock().unwrap();
            let start_request = requests
                .iter()
                .find(|(request_type, _)| request_type == "startExecution")
                .unwrap();
            assert_eq!(start_request.1["mode"], "dry_run");
            assert_eq!(start_request.1["plan"], retained.response["plan"]);
            assert_eq!(start_request.1["planDigest"], retained.plan_digest);
            assert_eq!(
                start_request.1["plan"]["steps"][0]["params"]["source"]["value"]["sourceIdentity"]
                    ["kind"],
                source_kind
            );
        }
    }

    #[test]
    fn configuration_report_projection_keeps_blocked_partial_and_uncertain_results_distinct() {
        for (outcome, cleanup, expected) in [
            (
                "blocked_existing_target",
                "not_started",
                "An existing destination entry blocked creation; it was left untouched.",
            ),
            (
                "partial_write_unverified",
                "not_required",
                "The configuration write may have left partial bytes; inspect the destination before retrying.",
            ),
            (
                "completion_uncertain",
                "deferred_due_uncertain_outcome",
                "The final configuration state is uncertain; inspect it before retrying. Temporary staging cleanup is deferred because the final outcome is uncertain.",
            ),
            (
                "staging_failed_no_target_write",
                "warning",
                "The configuration write stopped before opening the destination. Temporary staging cleanup remains pending.",
            ),
        ] {
            let step = json!({
                "outputs": {
                    "configuration_create_report": {
                        "value": {
                            "outcome": outcome,
                            "cleanup": { "status": cleanup },
                        },
                    },
                },
            });
            assert_eq!(
                configuration_write_report_message(&step).as_deref(),
                Some(expected),
                "unexpected projection for {outcome}"
            );
        }
    }

    #[test]
    fn backup_failure_operation_is_exposed_only_for_verified_prewrite_replace_failures() {
        let mut step = json!({
            "status": "failed",
            "outputs": {
                "configuration_create_report": {
                    "value": {
                        "operation": "replace",
                        "outcome": "backup_failed",
                        "backupMode": "verified",
                        "backupStatus": "failed",
                        "verificationScope": "device",
                        "simulated": false,
                        "mayHaveChanged": false,
                        "verified": false,
                        "appliedToDevice": false,
                        "operationId": "backup-failure-operation"
                    }
                }
            }
        });
        assert_eq!(
            project_step(&step, "serial")["configurationBackupFailureOperationId"],
            "backup-failure-operation"
        );

        step["outputs"]["configuration_create_report"]["value"]["mayHaveChanged"] =
            Value::Bool(true);
        assert!(project_step(&step, "serial")["configurationBackupFailureOperationId"].is_null());
    }

    #[test]
    fn unknown_event_session_releases_only_the_matching_active_mapping() {
        let runtime = FakeRuntime {
            requests: Mutex::new(Vec::new()),
            result: Err(json!({ "code": "unknown_execution", "message": "private" }).to_string()),
        };
        let mut store = ExecutionHandleStore::default();
        store.reserve_start(ExecutionKind::Simulated).unwrap();
        let active = store.bind_started(
            ExecutionKind::Simulated,
            "sidecar-active".into(),
            "review".into(),
            review(),
        );

        let error =
            request_simulated_execution_events(&runtime, &mut store, &active.public_handle, 3)
                .unwrap_err();
        assert!(error.contains("execution_unavailable"));
        assert!(!error.contains("sidecar-active"));
        assert!(!error.contains("private"));
        assert!(store
            .mapping(
                ExecutionKind::Simulated,
                &active.public_handle,
                "unavailable"
            )
            .unwrap_err()
            .contains("execution_unavailable"));
        store
            .reserve_start(ExecutionKind::Real)
            .expect("the lost active slot should be reusable");
    }

    #[test]
    fn event_request_defers_runtime_loss_reset_to_transition_resolution() {
        let runtime = FakeRuntime {
            requests: Mutex::new(Vec::new()),
            result: Err(json!({ "code": "runtime_session_lost" }).to_string()),
        };
        let mut store = ExecutionHandleStore::default();
        store.reserve_start(ExecutionKind::Simulated).unwrap();
        let terminal = store.bind_started(
            ExecutionKind::Simulated,
            "sidecar-terminal".into(),
            "terminal-review".into(),
            review(),
        );
        store.mark_terminal(ExecutionKind::Simulated, &terminal.public_handle);
        store.reserve_start(ExecutionKind::Real).unwrap();
        let active = store.bind_started(
            ExecutionKind::Real,
            "sidecar-active".into(),
            "active-review".into(),
            review(),
        );

        let error =
            request_simulated_execution_events(&runtime, &mut store, &terminal.public_handle, 0)
                .unwrap_err();

        assert!(error.contains("runtime_session_lost"));
        assert_eq!(
            store
                .mapping(ExecutionKind::Real, &active.public_handle, "unavailable")
                .unwrap()
                .sidecar_id,
            "sidecar-active",
            "event polling must not reset product authority before the transition gate is held"
        );
        assert!(store.reserve_start(ExecutionKind::Simulated).is_err());
    }

    #[test]
    fn simulated_event_runtime_loss_resets_authority_inside_transition_gate() {
        let (_temp, app) = test_app(
            Mutex::new(ExecutionHandleStore::default()),
            Mutex::new(SessionHandles::default()),
            Mutex::new(RootQualificationStore::default()),
        );
        let state = app.state::<AppState>();
        let mapping = {
            let mut executions = state.executions.lock().unwrap();
            executions.reserve_start(ExecutionKind::Simulated).unwrap();
            executions.bind_started(
                ExecutionKind::Simulated,
                "sidecar-simulated".into(),
                "review-simulated".into(),
                review(),
            )
        };
        let runtime = FakeRuntime {
            requests: Mutex::new(Vec::new()),
            result: Err(json!({ "code": "runtime_session_lost" }).to_string()),
        };
        let mut reset_was_inside_transition = false;

        let error = get_simulated_execution_events_with_runtime(
            &state,
            &runtime,
            &mapping.public_handle,
            0,
            || true,
            || {
                reset_was_inside_transition = state.qualification_transition_gate.is_active();
            },
        )
        .unwrap_err();

        // Process-wide loss keeps its runtime-session classification so the
        // frontend runs the centralized runtime-loss recovery instead of the
        // mapping-local unavailable transition.
        assert!(error.contains("runtime_session_lost"), "{error}");
        assert!(reset_was_inside_transition);
        assert!(state
            .executions
            .lock()
            .unwrap()
            .reserve_start(ExecutionKind::Simulated)
            .is_ok());
    }

    #[test]
    fn configuration_report_projection_explains_unsupported_simulation_hosts() {
        let step = json!({
            "outputs": {
                "configuration_create_report": {
                    "value": { "outcome": "simulation_unsupported_host" },
                },
            },
        });
        assert_eq!(
            configuration_write_report_message(&step).as_deref(),
            Some("This host cannot safely simulate configuration creation; no device file was changed.")
        );
    }

    #[test]
    fn simulated_snapshot_polling_keeps_unknown_execution_mapping_local() {
        let (_temp, app) = test_app(
            Mutex::new(ExecutionHandleStore::default()),
            Mutex::new(SessionHandles::default()),
            Mutex::new(RootQualificationStore::default()),
        );
        let state = app.state::<AppState>();
        let mapping = {
            let mut executions = state.executions.lock().unwrap();
            executions.reserve_start(ExecutionKind::Simulated).unwrap();
            executions.bind_started(
                ExecutionKind::Simulated,
                "sidecar-unknown".into(),
                "review-unknown".into(),
                review(),
            )
        };
        let root_key = crate::device_qualification::RootQualificationKey::new("kept-device", 5, 6);
        {
            let mut root = state.root_qualification.lock().unwrap();
            let attempt = root.begin(root_key.clone()).unwrap();
            assert!(root.complete(attempt, RootQualificationState::Granted));
        }
        let runtime = FakeRuntime {
            requests: Mutex::new(Vec::new()),
            result: Err(json!({ "code": "unknown_execution" }).to_string()),
        };

        let error = get_simulated_execution_with_runtime(&state, &runtime, &mapping.public_handle)
            .unwrap_err();

        assert!(error.contains("execution_unavailable"), "{error}");
        assert!(!error.contains("runtime_session_lost"), "{error}");
        assert!(
            state
                .executions
                .lock()
                .unwrap()
                .mapping(
                    ExecutionKind::Simulated,
                    &mapping.public_handle,
                    "unavailable"
                )
                .is_err(),
            "the vanished simulated mapping must be forgotten"
        );
        assert_eq!(
            state.root_qualification.lock().unwrap().get(&root_key),
            Some(RootQualificationState::Granted),
            "a mapping-local loss must not clear runtime-derived device authority"
        );
    }

    #[test]
    fn simulated_event_polling_keeps_unknown_execution_mapping_local() {
        let (_temp, app) = test_app(
            Mutex::new(ExecutionHandleStore::default()),
            Mutex::new(SessionHandles::default()),
            Mutex::new(RootQualificationStore::default()),
        );
        let state = app.state::<AppState>();
        let mapping = {
            let mut executions = state.executions.lock().unwrap();
            executions.reserve_start(ExecutionKind::Simulated).unwrap();
            executions.bind_started(
                ExecutionKind::Simulated,
                "sidecar-unknown".into(),
                "review-unknown".into(),
                review(),
            )
        };
        let root_key = crate::device_qualification::RootQualificationKey::new("kept-device", 7, 8);
        {
            let mut root = state.root_qualification.lock().unwrap();
            let attempt = root.begin(root_key.clone()).unwrap();
            assert!(root.complete(attempt, RootQualificationState::Granted));
        }
        let runtime = FakeRuntime {
            requests: Mutex::new(Vec::new()),
            result: Err(json!({ "code": "unknown_execution" }).to_string()),
        };

        let error = get_simulated_execution_events_with_runtime(
            &state,
            &runtime,
            &mapping.public_handle,
            0,
            || false,
            || {},
        )
        .unwrap_err();

        assert!(error.contains("execution_unavailable"), "{error}");
        assert!(!error.contains("runtime_session_lost"), "{error}");
        assert_eq!(
            state.root_qualification.lock().unwrap().get(&root_key),
            Some(RootQualificationState::Granted),
            "a mapping-local loss must not clear runtime-derived device authority"
        );
    }

    #[test]
    fn simulated_snapshot_runtime_loss_clears_authority_and_reports_runtime_session_lost() {
        let (_temp, app) = test_app(
            Mutex::new(ExecutionHandleStore::default()),
            Mutex::new(SessionHandles::default()),
            Mutex::new(RootQualificationStore::default()),
        );
        let state = app.state::<AppState>();
        let mapping = {
            let mut executions = state.executions.lock().unwrap();
            executions.reserve_start(ExecutionKind::Simulated).unwrap();
            executions.bind_started(
                ExecutionKind::Simulated,
                "sidecar-lost".into(),
                "review-lost".into(),
                review(),
            )
        };
        let root_key = crate::device_qualification::RootQualificationKey::new("lost-device", 9, 10);
        {
            let mut root = state.root_qualification.lock().unwrap();
            let attempt = root.begin(root_key.clone()).unwrap();
            assert!(root.complete(attempt, RootQualificationState::Granted));
        }
        let runtime = FakeRuntime {
            requests: Mutex::new(Vec::new()),
            result: Err(json!({ "code": "runtime_session_lost" }).to_string()),
        };

        let error = get_simulated_execution_with_runtime(&state, &runtime, &mapping.public_handle)
            .unwrap_err();

        assert!(error.contains("runtime_session_lost"), "{error}");
        assert!(!error.contains("execution_unavailable"), "{error}");
        assert!(
            state
                .executions
                .lock()
                .unwrap()
                .reserve_start(ExecutionKind::Simulated)
                .is_ok(),
            "process-wide runtime loss must reset the execution store"
        );
        assert_eq!(
            state.root_qualification.lock().unwrap().get(&root_key),
            None,
            "process-wide runtime loss must clear runtime-derived root authority"
        );
    }

    #[test]
    fn ordinary_event_failure_keeps_the_active_mapping_reserved() {
        let runtime = FakeRuntime {
            requests: Mutex::new(Vec::new()),
            result: Err(json!({ "code": "runtime_request_failed" }).to_string()),
        };
        let mut store = ExecutionHandleStore::default();
        store.reserve_start(ExecutionKind::Simulated).unwrap();
        let active = store.bind_started(
            ExecutionKind::Simulated,
            "sidecar-active".into(),
            "review".into(),
            review(),
        );

        let error =
            request_simulated_execution_events(&runtime, &mut store, &active.public_handle, 0)
                .unwrap_err();
        assert!(error.contains("execution_status_failed"));
        assert_eq!(
            store
                .mapping(
                    ExecutionKind::Simulated,
                    &active.public_handle,
                    "unavailable"
                )
                .unwrap()
                .sidecar_id,
            "sidecar-active"
        );
        assert!(store.reserve_start(ExecutionKind::Real).is_err());
    }

    #[test]
    fn unknown_terminal_event_session_does_not_remove_another_active_mapping() {
        let runtime = FakeRuntime {
            requests: Mutex::new(Vec::new()),
            result: Err(json!({ "code": "unknown_execution" }).to_string()),
        };
        let mut store = ExecutionHandleStore::default();
        store.reserve_start(ExecutionKind::Simulated).unwrap();
        let terminal = store.bind_started(
            ExecutionKind::Simulated,
            "sidecar-terminal".into(),
            "review-old".into(),
            review(),
        );
        store.mark_terminal(ExecutionKind::Simulated, &terminal.public_handle);
        store.reserve_start(ExecutionKind::Simulated).unwrap();
        let active = store.bind_started(
            ExecutionKind::Simulated,
            "sidecar-active".into(),
            "review-new".into(),
            review(),
        );

        let error =
            request_simulated_execution_events(&runtime, &mut store, &terminal.public_handle, 0)
                .unwrap_err();
        assert!(error.contains("execution_unavailable"));
        assert_eq!(
            store
                .mapping(
                    ExecutionKind::Simulated,
                    &terminal.public_handle,
                    "unavailable"
                )
                .unwrap()
                .sidecar_id,
            "sidecar-terminal"
        );
        assert_eq!(
            store
                .mapping(
                    ExecutionKind::Simulated,
                    &active.public_handle,
                    "unavailable"
                )
                .unwrap()
                .sidecar_id,
            "sidecar-active"
        );
        assert!(store.reserve_start(ExecutionKind::Real).is_err());
    }

    #[test]
    fn real_confirmation_is_strict_complete_and_request_local() {
        let valid = json!({
            "reviewHandle": "review_public",
            "confirmation": {
                "phrase": " APPLY TO DEVICE ",
                "irreversibleChangesAcknowledged": true,
                "noRollbackAcknowledged": true,
                "keepDeviceConnectedAcknowledged": true
            }
        });
        assert_eq!(
            parse_real_start_request(valid.clone())
                .unwrap()
                .review_handle,
            "review_public"
        );
        assert!(parse_real_start_request(valid).is_ok());

        for phrase in ["apply to device", "Apply To Device", "APPLY  TO DEVICE"] {
            let invalid = json!({
                "reviewHandle": "review_public",
                "confirmation": {
                    "phrase": phrase,
                    "irreversibleChangesAcknowledged": true,
                    "noRollbackAcknowledged": true,
                    "keepDeviceConnectedAcknowledged": true
                }
            });
            assert!(parse_real_start_request(invalid)
                .unwrap_err()
                .contains("real_execution_confirmation_invalid"));
        }

        for acknowledgment in [
            "irreversibleChangesAcknowledged",
            "noRollbackAcknowledged",
            "keepDeviceConnectedAcknowledged",
        ] {
            let mut invalid = json!({
                "reviewHandle": "review_public",
                "confirmation": {
                    "phrase": "APPLY TO DEVICE",
                    "irreversibleChangesAcknowledged": true,
                    "noRollbackAcknowledged": true,
                    "keepDeviceConnectedAcknowledged": true
                }
            });
            invalid["confirmation"][acknowledgment] = Value::Bool(false);
            assert!(parse_real_start_request(invalid)
                .unwrap_err()
                .contains("real_execution_confirmation_invalid"));
        }

        let mut missing_acknowledgment = json!({
            "reviewHandle": "review_public",
            "confirmation": {
                "phrase": "APPLY TO DEVICE",
                "irreversibleChangesAcknowledged": true,
                "noRollbackAcknowledged": true,
                "keepDeviceConnectedAcknowledged": true
            }
        });
        missing_acknowledgment["confirmation"]
            .as_object_mut()
            .unwrap()
            .remove("noRollbackAcknowledged");
        assert!(parse_real_start_request(missing_acknowledgment)
            .unwrap_err()
            .contains("real_execution_confirmation_invalid"));

        let unexpected = json!({
            "reviewHandle": "review_public",
            "confirmation": {
                "phrase": "APPLY TO DEVICE",
                "irreversibleChangesAcknowledged": true,
                "noRollbackAcknowledged": true,
                "keepDeviceConnectedAcknowledged": true
            },
            "plan": { "forbidden": true }
        });
        assert!(parse_real_start_request(unexpected)
            .unwrap_err()
            .contains("real_execution_confirmation_invalid"));
    }

    #[test]
    fn deterministic_runtime_proves_real_start_uses_only_retained_data() {
        let runtime = FakeRuntime {
            requests: Mutex::new(Vec::new()),
            result: Ok(json!({ "execution": { "executionId": "private" } })),
        };
        let mut retained = review();
        retained.response["plan"]["copy_commit_snapshots"] = json!([{
            "destinationBinding": "reviewed-device-parent-and-tree-identity",
            "sourceManifest": [{ "relativePath": "new.rom", "kind": "file", "size": 7 }],
            "destinationBeforeManifest": [{ "relativePath": "stale.rom", "kind": "file", "size": 9 }],
            "reviewedDeletionSet": ["stale.rom"]
        }]);
        retained.plan_digest = canonical_json_digest(&retained.response["plan"]).unwrap();
        request_real_start(&runtime, &retained, None).unwrap();
        let requests = runtime.requests.lock().unwrap();
        assert_eq!(requests[0].0, "startExecution");
        assert_eq!(requests[0].1["mode"], "real");
        assert_eq!(requests[0].1["plan"], retained.response["plan"]);
        assert_eq!(
        requests[0].1["plan"]["copy_commit_snapshots"],
        retained.response["plan"]["copy_commit_snapshots"],
        "Apply must use the exact destination binding, manifest, and deletion list retained by review"
    );
        assert_eq!(requests[0].1["planDigest"], retained.plan_digest);
        assert_eq!(requests[0].1["targetDevice"], retained.target);
        for forbidden in ["adbPath", "runtimeRoot", "cacheRoot", "artifactPath"] {
            assert!(requests[0].1.get(forbidden).is_none());
        }
    }

    #[test]
    fn real_start_sends_tauri_lease_in_one_request_while_transition_is_held() {
        let runtime = FakeRuntime {
            requests: Mutex::new(Vec::new()),
            result: Ok(json!({ "execution": { "executionId": "sidecar-execution" } })),
        };
        let mut retained = review();
        retained.response["plan"]["copy_commit_snapshots"] = json!([{
            "setup_location_binding": { "session_epoch": 4 }
        }]);
        retained.plan_digest = canonical_json_digest(&retained.response["plan"]).unwrap();
        let lease = SetupLocationExecutionLease {
            attempt_sequence: 9,
            device_handle: retained.device_handle.clone(),
            session_epoch: 4,
            runtime_generation: 7,
            plan_id: retained.response["plan"]["id"]
                .as_str()
                .expect("reviewed plan has an identity")
                .to_string(),
            plan_digest: retained.plan_digest.clone(),
        };
        let (_temp, app) = test_app(
            Mutex::new(ExecutionHandleStore::default()),
            Mutex::new(SessionHandles::default()),
            Mutex::new(RootQualificationStore::default()),
        );
        let state = app.state::<AppState>();
        let transition_guard = crate::commands::qualification_transition_lock(&state);

        request_real_start(&runtime, &retained, Some(&lease)).unwrap();

        assert!(state.qualification_transition_gate.is_active());
        let requests = runtime.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            1,
            "start uses no worker permission round trip"
        );
        assert_eq!(requests[0].0, "startExecution");
        assert_eq!(
            requests[0].1["setupLocationLease"],
            serde_json::to_value(&lease).unwrap()
        );
        drop(requests);
        drop(transition_guard);
    }

    #[derive(Default)]
    struct FakeReadability {
        files: HashSet<String>,
        directories: HashSet<String>,
    }

    impl InputReadability for FakeReadability {
        fn file_readable(&self, path: &Path) -> bool {
            self.files.contains(&path.to_string_lossy().into_owned())
        }

        fn directory_readable(&self, path: &Path) -> bool {
            self.directories
                .contains(&path.to_string_lossy().into_owned())
        }
    }

    #[test]
    fn retained_byo_checks_are_kind_aware_and_ignore_ambiguous_paths() {
        let mut retained = review();
        retained.response["resolvedInputs"] = json!([
            { "key": "recipe/file", "type": "file", "value": "/chosen/file", "source": "explicit" },
            { "key": "recipe/dir", "type": "directory", "value": ["/chosen/dir"], "source": "user_configuration" },
            { "key": "recipe/path", "type": "path", "value": "/ambiguous", "source": "explicit" },
            { "key": "recipe/path-list", "type": "path_list", "value": [42], "source": "explicit" },
            { "key": "recipe/default", "type": "file", "value": "/not-user-supplied", "source": "recipe_default" }
        ]);
        let mut readable = FakeReadability::default();
        readable.files.insert("/chosen/file".to_string());
        readable.directories.insert("/chosen/dir".to_string());
        validate_retained_byo_inputs(&retained, &readable).unwrap();
        readable.files.clear();
        assert!(validate_retained_byo_inputs(&retained, &readable)
            .unwrap_err()
            .contains("artifact_not_ready"));
    }

    #[test]
    fn retained_byo_value_shapes_reject_malformed_arrays_without_partial_acceptance() {
        let mut retained = review();
        let mut readable = FakeReadability::default();
        readable.files.extend([
            "/chosen/scalar".to_string(),
            "/chosen/array-one".to_string(),
            "/chosen/array-two".to_string(),
        ]);

        for value in [
            json!("/chosen/scalar"),
            json!(["/chosen/array-one", "/chosen/array-two"]),
        ] {
            retained.response["resolvedInputs"] = json!([{
                "key": "recipe/file",
                "type": "file",
                "value": value,
                "source": "explicit"
            }]);
            validate_retained_byo_inputs(&retained, &readable).unwrap();
        }

        for value in [
            json!(["/chosen/array-one", 42]),
            json!([42, false]),
            json!([]),
            json!({ "path": "/chosen/scalar" }),
            json!(42),
            json!(true),
        ] {
            retained.response["resolvedInputs"] = json!([{
                "key": "recipe/file",
                "type": "file",
                "value": value,
                "source": "explicit"
            }]);
            assert!(validate_retained_byo_inputs(&retained, &readable)
                .unwrap_err()
                .contains("artifact_not_ready"));
        }
    }

    #[test]
    fn system_readability_checks_open_files_and_enumerate_directories_without_mutation() {
        let temporary = tempfile::tempdir().unwrap();
        let file = temporary.path().join("input.bin");
        fs::write(&file, b"input").unwrap();
        let checker = SystemInputReadability;
        assert!(checker.file_readable(&file));
        assert!(checker.directory_readable(temporary.path()));
        assert!(!checker.file_readable(temporary.path()));
        assert!(!checker.directory_readable(&file));
    }

    #[test]
    fn real_projection_is_allowlisted_serial_free_and_does_not_invent_android_version() {
        let retained = review();
        let mapping = ExecutionMapping {
            kind: ExecutionKind::Real,
            public_handle: "execution_public".into(),
            sidecar_id: "execution-private".into(),
            review_handle: "review_public".into(),
            review: retained,
        };
        let report = json!({
            "executionId": "execution-private",
            "targetDevice": { "serial": "sensitive-serial" },
            "status": "sensitive-serial",
            "startedAt": "2026-01-01T00:00:00Z",
            "finishedAt": "2026-01-01T00:00:01Z",
            "latestSequence": 4,
            "recipes": [{
                "recipeId": "recipe.one", "name": "Recipe One", "status": "failed",
                "steps": [{
                    "stepId": "step.one", "name": "Step One", "note": "Open https://user:secret@example.test/file?token=x",
                    "status": "failed", "message": "sensitive-serial /Users/private", "outputs": {
                        "private": true,
                        "copy_commit_report": {
                            "type": "copy_commit_report",
                            "value": {
                                "destinationIdentity": "filesystem-uuid-private",
                                "outcome": "partial",
                                "destinationMutationAttempted": true,
                                "copiedPaths": ["/Volumes/SD-UUID-PRIVATE/roms/game.iso"],
                                "stagedPaths": ["/Volumes/SD-UUID-PRIVATE/.emuchef-stage/attempt"],
                                "stagingCleanupError": "could not remove /Volumes/SD-UUID-PRIVATE/.emuchef-stage/attempt"
                            },
                            "location": "device"
                        }
                    }
                }]
            }],
            "warnings": [],
            "errors": [{ "code": "unfamiliar_private_code", "message": "raw sensitive-serial", "stepId": "step.one" }]
        });
        let public = project_real_snapshot(&mapping, &report);
        let serialized = public.to_string();
        assert_eq!(public["simulated"], false);
        assert_eq!(public["verificationScope"], "real_device");
        assert_eq!(public["status"], "running");
        assert_eq!(public["terminal"], false);
        assert_eq!(public["target"]["manufacturer"], "AYANEO");
        assert_eq!(public["target"]["model"], "Pocket S");
        assert_eq!(public["target"]["androidApiLevel"], 33);
        assert!(public["target"].get("androidVersion").is_none());
        assert_eq!(
            public["recipes"][0]["steps"][0]["message"],
            "Some destination changes were made before this action stopped; some changes may remain. Temporary staging cleanup remains pending."
        );
        assert!(public["errors"][0].get("code").is_none());
        let mut no_change_report = report.clone();
        no_change_report["recipes"][0]["steps"][0]["outputs"]["copy_commit_report"]["value"]
            ["outcome"] = json!("noChange");
        no_change_report["recipes"][0]["steps"][0]["outputs"]["copy_commit_report"]["value"]
            ["copiedPaths"] = json!([]);
        let no_change_public = project_real_snapshot(&mapping, &no_change_report);
        assert_eq!(
            no_change_public["recipes"][0]["steps"][0]["message"],
            "No destination changes were made. Temporary staging cleanup remains pending."
        );
        let no_change_serialized = no_change_public.to_string();
        assert!(!no_change_serialized.contains("/Volumes/SD-UUID-PRIVATE"));
        for forbidden in [
            "execution-private",
            "sensitive-serial",
            "serial",
            "/Users/private",
            "user:secret",
            "token=x",
            "outputs",
            "filesystem-uuid-private",
            "/Volumes/SD-UUID-PRIVATE",
            "raw",
        ] {
            assert!(!serialized.contains(forbidden), "leaked {forbidden}");
        }
    }

    #[test]
    fn real_event_projection_allowlists_protocol_values_and_sanitizes_payload_text() {
        let mapping = ExecutionMapping {
            kind: ExecutionKind::Real,
            public_handle: "execution_public".into(),
            sidecar_id: "execution-private".into(),
            review_handle: "review_public".into(),
            review: review(),
        };
        let response = json!({
            "events": [{
                "sequence": 1,
                "timestamp": "HTTPS://user:secret@example.test/sensitive-serial",
                "eventType": "sensitive-serial",
                "recipeId": "recipe.sensitive-serial",
                "stepId": "step.sensitive-serial",
                "phase": "sensitive-serial",
                "status": "sensitive-serial",
                "note": "private C:\\Users\\operator sensitive-serial",
                "message": "raw sensitive-serial"
            }],
            "latestSequence": 1,
            "terminal": false
        });

        let public = project_real_event_batch(&mapping, &response);
        assert_eq!(public["events"][0]["label"], "[redacted]");
        assert!(public["events"][0].get("eventType").is_none());
        assert!(public["events"][0].get("phase").is_none());
        assert!(public["events"][0].get("stepId").is_none());
        assert!(public["events"][0]["status"].is_null());
        let serialized = public.to_string();
        for forbidden in [
            "sensitive-serial",
            "execution-private",
            "C:\\Users\\operator",
            "user:secret",
        ] {
            assert!(!serialized.contains(forbidden), "leaked {forbidden}");
        }
    }

    #[test]
    fn real_store_wrong_kind_is_private_and_terminal_loss_preserves_active_mapping() {
        let mut store = ExecutionHandleStore::default();
        store.reserve_start(ExecutionKind::Real).unwrap();
        let terminal = store.bind_started(
            ExecutionKind::Real,
            "real-sidecar".into(),
            "real-review".into(),
            review(),
        );
        store.mark_terminal(ExecutionKind::Real, &terminal.public_handle);
        assert!(store
            .mapping(
                ExecutionKind::Simulated,
                &terminal.public_handle,
                "simulation unavailable"
            )
            .unwrap_err()
            .contains("simulation unavailable"));
        store.reserve_start(ExecutionKind::Simulated).unwrap();
        let active = store.bind_started(
            ExecutionKind::Simulated,
            "sim-sidecar".into(),
            "sim-review".into(),
            review(),
        );
        let removed = store
            .forget_mapping(ExecutionKind::Real, &terminal.public_handle)
            .unwrap();
        assert_eq!(removed.review_handle, "real-review");
        assert_eq!(
            store
                .mapping(
                    ExecutionKind::Simulated,
                    &active.public_handle,
                    "unavailable"
                )
                .unwrap()
                .sidecar_id,
            "sim-sidecar"
        );
    }

    #[test]
    fn artifact_admission_errors_map_without_private_cause_details() {
        let error = json!({
            "code": "execution_start_failed",
            "message": "private path and URL",
            "details": { "code": "artifact_not_ready", "artifactCode": "private_cause" }
        })
        .to_string();
        let public = real_start_error(&error);
        assert!(public.contains("artifact_not_ready"));
        assert!(!public.contains("private_cause"));
        assert!(!public.contains("private path"));
    }

    #[test]
    fn phase6d6_terminal_projection_reports_possible_partial_change_for_completed_failure() {
        let report = json!({
            "status": "failed",
            "errors": [{ "code": "device_transport_lost" }],
            "recipes": [{
                "recipeId": "phase6d6-qualification",
                "name": "Reviewed device setup",
                "status": "failed",
                "steps": [
                    { "name": "Prepare reviewed setup", "status": "succeeded" },
                    { "name": "Apply reviewed changes", "status": "failed" },
                    { "name": "Verify completed setup", "status": "pending" }
                ]
            }]
        });
        let projected = project_phase6d6_terminal("phase6d6-projection-test", report);
        assert_eq!(projected["status"], "failed");
        assert_eq!(projected["terminal"], true);
        assert_eq!(
            projected["errors"][0]["message"],
            "The device connection was lost during execution."
        );
        assert_eq!(
            projected["errors"][0]["remediation"]["title"],
            "Reconnect and requalify"
        );
        let policy = &projected["terminalPolicy"];
        assert_eq!(
            policy["partialChangePresentation"],
            "possible_partial_change"
        );
        assert_eq!(policy["recoveryState"], "requalification_required");
        assert_eq!(policy["authorityInvalidated"], true);
        let controls = policy["availableControls"].as_array().unwrap();
        for expected in ["export_report", "repair_setup", "fresh_workflow"] {
            assert!(
                controls.contains(&Value::String(expected.to_string())),
                "missing {expected}"
            );
        }
        for forbidden in ["resume", "replay", "checkpoint", "ownership_transfer"] {
            assert!(
                !controls.contains(&Value::String(forbidden.to_string())),
                "forbidden {forbidden}"
            );
        }
        assert_eq!(projected["completion"]["counts"]["pending"], 1);
    }

    #[test]
    fn phase6d6_terminal_projection_reports_indeterminate_without_completed_work() {
        let report = json!({
            "status": "failed",
            "errors": [{ "code": "operation_timed_out" }],
            "recipes": [{
                "recipeId": "phase6d6-qualification",
                "name": "Reviewed device setup",
                "status": "failed",
                "steps": [
                    { "name": "Apply reviewed changes", "status": "failed" },
                    { "name": "Verify completed setup", "status": "pending" }
                ]
            }]
        });
        let projected = project_phase6d6_terminal("phase6d6-projection-test", report);
        assert_eq!(
            projected["terminalPolicy"]["partialChangePresentation"],
            "indeterminate"
        );
        assert_eq!(
            projected["terminalPolicy"]["recoveryState"],
            "fresh_qualification_required"
        );
        assert_eq!(projected["terminalPolicy"]["authorityInvalidated"], true);
        assert_eq!(projected["completion"]["counts"]["completed"], 0);
        assert_eq!(projected["completion"]["counts"]["pending"], 1);
    }

    #[test]
    fn phase6d6_terminal_projection_attaches_production_cancellation_guidance() {
        let report = json!({
            "status": "cancelled",
            "recipes": [{
                "recipeId": "phase6d6-qualification",
                "name": "Reviewed device setup",
                "status": "cancelled",
                "steps": [
                    { "name": "Prepare reviewed setup", "status": "succeeded" },
                    { "name": "Apply reviewed changes", "status": "cancelled" },
                    { "name": "Verify completed setup", "status": "pending" }
                ]
            }]
        });
        let projected = project_phase6d6_terminal("phase6d6-projection-test", report);
        assert_eq!(projected["cancellation"]["title"], "Execution cancelled");
        assert_eq!(
            projected["cancellation"]["message"],
            "This action was cancelled at a safe boundary."
        );
        assert!(projected["cancellation"]["remediation"]["message"]
            .as_str()
            .unwrap()
            .contains("The old execution cannot resume."));
        assert_eq!(
            projected["terminalPolicy"]["recoveryState"],
            "fresh_review_required"
        );
        assert_eq!(projected["terminalPolicy"]["authorityInvalidated"], false);
        assert_eq!(
            projected["terminalPolicy"]["partialChangePresentation"],
            "possible_partial_change"
        );
        assert_eq!(projected["completion"]["counts"]["pending"], 1);
    }

    #[test]
    fn terminal_policy_adds_launch_control_only_when_attached() {
        let report = json!({ "status": "succeeded", "recipes": [] });
        let mut projected = project_phase6d6_terminal("phase6d6-projection-test", report);
        let initial = projected["terminalPolicy"]["availableControls"]
            .as_array()
            .unwrap()
            .clone();
        assert!(!initial.contains(&Value::String("launch_configured_app".to_string())));
        attach_terminal_policy(&mut projected, true);
        let attached = projected["terminalPolicy"]["availableControls"]
            .as_array()
            .unwrap();
        assert!(attached.contains(&Value::String("launch_configured_app".to_string())));
    }

    #[test]
    fn locked_start_access_releases_the_execution_mutex_after_each_update() {
        let store = Mutex::new(ExecutionHandleStore::default());
        let token = store
            .lock()
            .unwrap()
            .reserve_start(ExecutionKind::Real)
            .unwrap();
        let mut access = ExecutionStoreAccess::locked(&store, token, None);

        access
            .with_store(|store| assert!(store.has_in_flight()))
            .unwrap();

        assert!(store.try_lock().is_ok());
    }

    fn reviewed_backup_preference_test_intent() -> NativeConfigurationWriteIntent {
        NativeConfigurationWriteIntent {
            review_handle: "review-preference-admission".to_string(),
            plan_digest: "a".repeat(64),
            device_handle: "device-preference-admission".to_string(),
            device_serial: "device-serial".to_string(),
            session_epoch: 3,
            runtime_generation: 7,
            qualification_context_digest: "b".repeat(64),
            profile_id: "profile-test".to_string(),
            target_identity: json!({ "appId": "retroarch", "targetId": "config" }),
            destination: "/data/retroarch.cfg".to_string(),
            operation:
                crate::retroarch_config_write_policy::RetroArchConfigurationOperation::Replace,
            source_sha256: "c".repeat(64),
            original_file_precondition: json!({
                "status": "confirmed_existing",
                "sha256": "d".repeat(64),
                "byteLength": 42,
            }),
            backup_mode: "verified".to_string(),
            configuration_backup_enabled: true,
            backup_waiver_digest: None,
            backup_failure_operation_id: None,
            backup_failure_report_digest: None,
        }
    }

    #[test]
    fn preference_change_after_admission_preserves_the_reviewed_operation_mode() {
        let root = tempfile::tempdir().unwrap();
        crate::configuration_backup_preferences::set_preference_for_test(root.path(), true)
            .unwrap();
        let executions = Mutex::new(ExecutionHandleStore::default());
        let token = executions
            .lock()
            .unwrap()
            .reserve_start(ExecutionKind::Real)
            .unwrap();
        let intent = reviewed_backup_preference_test_intent();

        let admission = crate::configuration_backup_preferences::with_reviewed_preference(
            root.path(),
            true,
            || {
                executions
                    .lock()
                    .unwrap()
                    .admit_reviewed_backup_preference(token, &intent)
            },
        )
        .unwrap();
        crate::configuration_backup_preferences::set_preference_for_test(root.path(), false)
            .unwrap();

        assert!(admission.configuration_backup_enabled);
        assert_eq!(admission.backup_mode, "verified");
        let mut changed_intent = intent.clone();
        changed_intent.source_sha256 = "e".repeat(64);
        assert_ne!(
            admission.operation_binding_digest,
            changed_intent
                .preference_admission_binding_digest()
                .unwrap()
        );
        let mut access = ExecutionStoreAccess::locked(&executions, token, Some(admission.clone()));
        access.with_store(|_| ()).unwrap();
        assert_eq!(
            executions
                .lock()
                .unwrap()
                .reviewed_backup_preference_admission,
            Some(admission)
        );
        assert!(!crate::configuration_backup_preferences::read_preference(root.path()).unwrap());
    }

    #[test]
    fn concurrent_attempt_cannot_admit_using_an_obsolete_backup_preference() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        let root = tempfile::tempdir().unwrap();
        crate::configuration_backup_preferences::set_preference_for_test(root.path(), true)
            .unwrap();
        let executions = Arc::new(Mutex::new(ExecutionHandleStore::default()));
        let first_token = executions
            .lock()
            .unwrap()
            .reserve_start(ExecutionKind::Real)
            .unwrap();
        let first_intent = reviewed_backup_preference_test_intent();
        let first_admission = crate::configuration_backup_preferences::with_reviewed_preference(
            root.path(),
            true,
            || {
                executions
                    .lock()
                    .unwrap()
                    .admit_reviewed_backup_preference(first_token, &first_intent)
            },
        )
        .unwrap();

        let barrier = Arc::new(Barrier::new(3));
        let competing_store = Arc::clone(&executions);
        let competing_path = root.path().to_path_buf();
        let competing_barrier = Arc::clone(&barrier);
        let competing_attempt = thread::spawn(move || {
            competing_barrier.wait();
            crate::configuration_backup_preferences::with_reviewed_preference(
                &competing_path,
                true,
                || {
                    let token = competing_store
                        .lock()
                        .unwrap()
                        .reserve_start(ExecutionKind::Real)
                        .map_err(|()| {
                            safe_error(
                                "execution_in_progress",
                                "Another execution is already starting or active.",
                            )
                        })?;
                    competing_store
                        .lock()
                        .unwrap()
                        .admit_reviewed_backup_preference(
                            token,
                            &reviewed_backup_preference_test_intent(),
                        )
                },
            )
        });
        let updating_path = root.path().to_path_buf();
        let updating_barrier = Arc::clone(&barrier);
        let preference_update = thread::spawn(move || {
            updating_barrier.wait();
            crate::configuration_backup_preferences::set_preference_for_test(&updating_path, false)
        });
        barrier.wait();

        assert!(competing_attempt.join().unwrap().is_err());
        preference_update.join().unwrap().unwrap();
        assert_eq!(
            executions
                .lock()
                .unwrap()
                .reviewed_backup_preference_admission,
            Some(first_admission)
        );
        assert!(!crate::configuration_backup_preferences::read_preference(root.path()).unwrap());
    }

    #[test]
    fn stale_start_reservation_token_cannot_release_a_later_start() {
        let mut store = ExecutionHandleStore::default();

        let first = store.reserve_start(ExecutionKind::Real).unwrap();
        assert!(store.has_in_flight());
        assert!(store.release_start_if_owned(&first));
        assert!(!store.has_in_flight());

        let second = store.reserve_start(ExecutionKind::Real).unwrap();
        assert_ne!(first, second);
        assert!(!store.release_start_if_owned(&first));
        assert!(store.has_in_flight());
        assert!(store.release_start_if_owned(&second));
        assert!(!store.has_in_flight());
    }
}
