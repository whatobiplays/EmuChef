//! Reviews and applies one frozen RetroArch configuration write.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use ring::rand::{SecureRandom, SystemRandom};
use serde::{de, Deserialize, Deserializer};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::{
    executor::{adb::RealAdbDevice, ConfigurationWriteReadback, ExecutorAdapters, ExecutorRunner},
    operation_fence::{OperationFenceBinding, OperationFencePhase, OperationFenceRecord},
    planner::ExecutionPlan,
    ProcessOutput,
};

use super::{
    recovery_originals::BackupPreference,
    reviewed::{CompletionEvidence, Effect, ExecutionResult, TerminalObservation},
    safety_state::OperationObligation,
    AdbIdentity, Engine, EngineError,
};

const REQUEST_VERSION: u8 = 1;
const MAX_REQUEST_BYTES: u64 = 4 * 1024 * 1024;
const MAX_WRITERS: usize = 4096;
const CONFIGURATION_WRITE_STAGE: &str = "configuration_write";
pub(super) const USAGE: &str = "usage: engine config apply --request <json-path> --catalog-root <path> --saved <ref> --serial <serial> --adb <adb-path> [--config-root <path>] [--review-only | --approve-review <digest>]";

pub(super) struct ApplyOptions {
    pub(super) request_path: PathBuf,
    pub(super) catalog_root: PathBuf,
    pub(super) configuration_root: Option<PathBuf>,
    pub(super) saved_reference: String,
    pub(super) serial: String,
    pub(super) adb_path: PathBuf,
    pub(super) review_only: bool,
    pub(super) approved_digest: Option<String>,
}

impl ApplyOptions {
    pub(super) fn parse(args: &[String]) -> Result<Self, ()> {
        let mut request_path = None;
        let mut catalog_root = None;
        let mut configuration_root = None;
        let mut saved_reference = None;
        let mut serial = None;
        let mut adb_path = None;
        let mut review_only = false;
        let mut approved_digest = None;
        let mut index = 0;

        while index < args.len() {
            let option = args[index].as_str();
            index += 1;
            match option {
                "--request" if request_path.is_none() => {
                    request_path = Some(PathBuf::from(args.get(index).ok_or(())?));
                    index += 1;
                }
                "--catalog-root" if catalog_root.is_none() => {
                    catalog_root = Some(PathBuf::from(args.get(index).ok_or(())?));
                    index += 1;
                }
                "--config-root" if configuration_root.is_none() => {
                    configuration_root = Some(PathBuf::from(args.get(index).ok_or(())?));
                    index += 1;
                }
                "--saved" if saved_reference.is_none() => {
                    saved_reference = Some(args.get(index).ok_or(())?.clone());
                    index += 1;
                }
                "--serial" if serial.is_none() => {
                    serial = Some(args.get(index).ok_or(())?.clone());
                    index += 1;
                }
                "--adb" if adb_path.is_none() => {
                    adb_path = Some(PathBuf::from(args.get(index).ok_or(())?));
                    index += 1;
                }
                "--review-only" if !review_only && approved_digest.is_none() => {
                    review_only = true;
                }
                "--approve-review" if !review_only && approved_digest.is_none() => {
                    let digest = args.get(index).ok_or(())?.clone();
                    if !is_sha256(&digest) {
                        return Err(());
                    }
                    approved_digest = Some(digest);
                    index += 1;
                }
                _ => return Err(()),
            }
        }

        let request_path = request_path.ok_or(())?;
        let catalog_root = catalog_root.ok_or(())?;
        let saved_reference = saved_reference
            .filter(|value| !value.trim().is_empty())
            .ok_or(())?;
        let serial = serial.filter(|value| !value.trim().is_empty()).ok_or(())?;
        let adb_path = adb_path.ok_or(())?;
        if !adb_path.is_absolute() {
            return Err(());
        }
        Ok(Self {
            request_path,
            catalog_root,
            configuration_root,
            saved_reference,
            serial,
            adb_path,
            review_only,
            approved_digest,
        })
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
/// User-selected property operations. Setup and catalog authority is resolved for each invocation.
pub(super) struct ConfigurationApplyRequest {
    version: u8,
    pub(super) writers: Vec<WriterIntent>,
    #[serde(default)]
    pub(super) restore_original_operation_id: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
/// Names an exposed Recipe property and the requested user operation.
pub(super) struct WriterIntent {
    pub(super) recipe_id: String,
    pub(super) property_id: String,
    pub(super) operation: WriterIntentOperation,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case", tag = "kind")]
/// A user operation that carries no property path, target, priority, or resolved reset value.
pub(super) enum WriterIntentOperation {
    Set { value: Value },
    Clear,
    Reset,
    Omit,
}

/// A plan and property writes derived from the current confirmed setup.
struct ApplyRequest {
    format: String,
    plan: Value,
    authority_digest: String,
    required_paths: Vec<Vec<String>>,
    writers: Vec<WriterRequest>,
    restore_original_operation_id: Option<String>,
}

/// One property writer with provenance derived from admitted Recipe and App Definition data.
struct WriterRequest {
    recipe_id: String,
    app_id: String,
    target_id: String,
    configuration_id: String,
    property_id: String,
    path: Vec<String>,
    priority: super::configuration_document::WritePriority,
    writer_order: u32,
    sensitive: bool,
    operation: WriterOperation,
}

#[derive(Clone)]
enum WriterOperation {
    Set { value: Value },
    Clear,
    Reset { value: Value },
    Omit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RequestFormat {
    KeyValueV1,
    JsonV1,
}

impl RequestFormat {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "key_value/v1" => Some(Self::KeyValueV1),
            "json/v1" => Some(Self::JsonV1),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::KeyValueV1 => "key_value/v1",
            Self::JsonV1 => "json/v1",
        }
    }

    fn composer_format(self) -> super::configuration_document::ConfigurationFormat {
        match self {
            Self::KeyValueV1 => super::configuration_document::ConfigurationFormat::KeyValueV1,
            Self::JsonV1 => super::configuration_document::ConfigurationFormat::JsonV1,
        }
    }
}

impl WriterOperation {
    fn compose(&self) -> super::configuration_document::WriteOperation {
        match self {
            Self::Set { value } => {
                super::configuration_document::WriteOperation::Set(value.clone())
            }
            Self::Clear => super::configuration_document::WriteOperation::Clear,
            Self::Reset { value } => {
                super::configuration_document::WriteOperation::Reset(value.clone())
            }
            Self::Omit => super::configuration_document::WriteOperation::Omit,
        }
    }

    fn review_value(&self, sensitive: bool) -> Value {
        match self {
            Self::Set { value } => json!({
                "kind": "set",
                "value": if sensitive { json!("[redacted]") } else { value.clone() },
            }),
            Self::Clear => json!({"kind": "clear"}),
            Self::Reset { value } => json!({
                "kind": "reset",
                "value": if sensitive { json!("[redacted]") } else { value.clone() },
            }),
            Self::Omit => json!({"kind": "omit"}),
        }
    }
}

struct NormalizedWriter {
    request: WriterRequest,
    recipe_order: u32,
    sensitive: bool,
    write: super::configuration_document::ManagedWrite,
}

enum ConfigurationApplyRunner {
    Device(ExecutorRunner<RealAdbDevice>),
    #[cfg(test)]
    Fake(ExecutorRunner<crate::executor::FakeDryRunDevice>),
}

impl ConfigurationApplyRunner {
    fn set_configuration_backup_root(&mut self, root: PathBuf) {
        match self {
            Self::Device(runner) => runner.set_configuration_backup_root(root),
            #[cfg(test)]
            Self::Fake(runner) => runner.set_configuration_backup_root(root),
        }
    }

    fn prepare_copy_commit_snapshots(
        &mut self,
        plan: &mut ExecutionPlan,
    ) -> Result<Vec<crate::executor::PreparedRetroArchConfigurationWrite>, String> {
        match self {
            Self::Device(runner) => {
                runner.prepare_copy_commit_snapshots_with_configuration_sources(plan, &[])
            }
            #[cfg(test)]
            Self::Fake(runner) => {
                runner.prepare_copy_commit_snapshots_with_configuration_sources(plan, &[])
            }
        }
    }

    fn run(
        &mut self,
        binding: OperationFenceBinding,
        plan: &ExecutionPlan,
        cancellation: &super::CancellationToken,
    ) -> crate::executor::ConfigurationRunResult {
        match self {
            Self::Device(runner) => {
                runner.set_operation_fence(Some(binding));
                runner.run_with_configuration_readback_and_cancel(
                    plan,
                    |_| {},
                    || cancellation.is_requested(),
                )
            }
            #[cfg(test)]
            Self::Fake(runner) => {
                runner.set_operation_fence(Some(binding));
                runner.run_with_configuration_readback_and_cancel(
                    plan,
                    |_| {},
                    || cancellation.is_requested(),
                )
            }
        }
    }
}

pub(super) struct ConfigurationApplyEffect {
    operation_id: String,
    plan: ExecutionPlan,
    runner: ConfigurationApplyRunner,
    _sandbox: Option<tempfile::TempDir>,
    adb_path: PathBuf,
    adb_identity: Option<AdbIdentity>,
    device_session_identity_digest: String,
    device_serial: String,
    authority_digest: String,
    plan_digest: String,
    reviewed_input_digest: String,
    target_identity_digest: String,
    format: RequestFormat,
    preview: Value,
    operation: String,
    destination: String,
    precondition: Value,
    expected_sha256: String,
    expected_byte_length: u64,
    base_recipe_id: Option<String>,
    package_id: String,
    android_user_id: u32,
    backup_mode: String,
    backup_preference: BackupPreference,
    restore_original_operation_id: Option<String>,
    review_writers: Vec<Value>,
}

/// Evidence from a backup failure that the Engine proved left the target unchanged.
///
/// The record holds digests and operation identity only. It never retains the failed report,
/// resolved paths, or configuration bytes.
#[derive(Debug)]
pub(super) struct ConfigurationBackupFailureEvidence {
    failed_operation_id: String,
    failure_code: String,
    failure_report_sha256: String,
    source_kind: String,
    source_sha256: String,
    source_byte_length: u64,
    target_identity_digest: String,
    precondition_digest: String,
    setup_authority_digest: String,
    device_session_identity_digest: String,
    plan_digest: String,
    backup_preference: BackupPreference,
    restore_original_operation_id: Option<String>,
}

impl ConfigurationApplyEffect {
    /// Returns the exact package and user whose configuration target is reviewed.
    pub(super) fn target_app_process_binding(&self) -> (&str, u32) {
        (&self.package_id, self.android_user_id)
    }

    pub(super) fn recovery_original_target(
        &self,
    ) -> crate::configuration_backups::ConfigurationBackupTarget<'_> {
        crate::configuration_backups::ConfigurationBackupTarget {
            device_handle: &self.device_serial,
            package_id: &self.package_id,
            target_path: &self.destination,
            operation: "replace",
        }
    }

    /// Validates saved bytes and freezes them for a fresh target review.
    pub(super) fn use_recovery_original(
        &mut self,
        backup: crate::configuration_backups::VerifiedConfigurationBackup,
    ) -> Result<(), &'static str> {
        if self.operation != "replace"
            || self.android_user_id != 0
            || self.restore_original_operation_id.as_deref()
                != Some(backup.backup.operation_id.as_str())
            || backup.original_bytes().len() as u64
                > crate::authored_models::MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT as u64
        {
            return Err("recovery original does not match the current configuration target");
        }
        super::configuration_document::compose_document(
            self.format.composer_format(),
            backup.original_bytes(),
            &[],
        )
        .map_err(compose_error_message)?;
        let step = self
            .plan
            .steps
            .first_mut()
            .ok_or("configuration step is missing")?;
        let artifact = crate::executor::retroarch_config_write_artifact_for_review(step)
            .ok_or("frozen configuration artifact is missing")?;
        let operation_id = backup.backup.operation_id.as_str();
        if artifact["sourceIdentity"]["kind"].as_str() != Some("recovery_original")
            || artifact["sourceIdentity"]["operationId"].as_str() != Some(operation_id)
            || artifact["recoveryOriginalOperationId"].as_str() != Some(operation_id)
        {
            return Err("recovery original does not match the reviewed source identity");
        }
        crate::executor::update_retroarch_config_write_artifact_bytes(
            step,
            backup.original_bytes(),
        )
        .map_err(|_| "recovery original could not be frozen for review")?;
        crate::executor::retroarch_config_write_artifact_for_review(step)
            .ok_or("frozen configuration artifact is missing")?;
        let crate::planner::ExecutionParamValue::Literal { value } = step
            .params
            .get_mut("source")
            .ok_or("frozen configuration source is missing")?
        else {
            return Err("frozen configuration source is not a literal artifact");
        };
        value["recoveryOriginalOperationId"] = Value::String(backup.backup.operation_id.clone());
        self.expected_sha256 = backup.backup.sha256.clone();
        self.expected_byte_length = backup.backup.length;
        self.plan_digest = crate::plan_digest::execution_plan_digest(&self.plan)
            .map_err(|_| "recovery original review could not be encoded")?;
        self.preview = json!({
            "kind": "verified_recovery_original",
            "sourceOperationId": backup.backup.operation_id,
            "sourceSha256": backup.backup.sha256,
            "sourceByteLength": backup.backup.length,
            "sourceKind": "recovery_original",
            "currentTargetSha256": self.precondition["sha256"],
            "currentTargetByteLength": self.precondition["byteLength"],
        });
        self.reviewed_input_digest = digest_json(&json!({
            "planDigest": self.plan_digest,
            "targetIdentityDigest": self.target_identity_digest,
            "outputSha256": self.expected_sha256,
            "outputByteLength": self.expected_byte_length,
            "backupPreferenceRevision": self.backup_preference.revision,
            "restoreOriginalOperationId": backup.backup.operation_id,
            "restoreOriginalSha256": backup.backup.sha256,
            "writerProvenance": self.review_writers,
        }))?;
        self.restore_original_operation_id = Some(backup.backup.operation_id);
        Ok(())
    }

    /// Applies a one-time waiver to a new review after an exact backup failure.
    ///
    /// The current effect must still describe the same source bytes, target, precondition,
    /// setup authority, preference revision, and plan that produced the failure. The new
    /// review contains the failed operation and a digest of its bounded report.
    pub(super) fn apply_backup_failure_waiver(
        &mut self,
        evidence: ConfigurationBackupFailureEvidence,
        failed_review_digest: &str,
    ) -> Result<(), &'static str> {
        let precondition_digest = digest_json(&self.precondition)?;
        let source_kind = self
            .plan
            .steps
            .first()
            .and_then(crate::executor::retroarch_config_write_artifact_for_review)
            .and_then(|artifact| artifact["sourceIdentity"]["kind"].as_str())
            .ok_or("configuration source identity is unavailable")?;
        if self.operation != "replace"
            || self.backup_mode != "verified"
            || !self.backup_preference.enabled
            || self.operation_id == evidence.failed_operation_id
            || !is_lowercase_sha256(failed_review_digest)
            || evidence.source_kind != source_kind
            || evidence.source_sha256 != self.expected_sha256
            || evidence.source_byte_length != self.expected_byte_length
            || evidence.target_identity_digest != self.target_identity_digest
            || evidence.precondition_digest != precondition_digest
            || evidence.setup_authority_digest != self.authority_digest
            || evidence.device_session_identity_digest != self.device_session_identity_digest
            || evidence.plan_digest != self.plan_digest
            || evidence.backup_preference != self.backup_preference
            || evidence.restore_original_operation_id != self.restore_original_operation_id
        {
            return Err("backup failure waiver no longer matches the reviewed configuration");
        }

        let waiver_binding = json!({
            "failedOperationId": evidence.failed_operation_id,
            "failedReviewDigest": failed_review_digest,
            "failureCode": evidence.failure_code,
            "failureReportSha256": evidence.failure_report_sha256,
            "sourceKind": evidence.source_kind,
            "sourceSha256": evidence.source_sha256,
            "sourceByteLength": evidence.source_byte_length,
            "targetIdentityDigest": evidence.target_identity_digest,
            "preconditionDigest": evidence.precondition_digest,
            "setupAuthorityDigest": evidence.setup_authority_digest,
            "deviceSessionIdentityDigest": evidence.device_session_identity_digest,
            "backupPreferenceRevision": evidence.backup_preference.revision,
            "mode": "waived_for_this_write",
        });
        let waiver_digest = digest_json(&waiver_binding)?;
        let step = self
            .plan
            .steps
            .first_mut()
            .ok_or("configuration step is missing")?;
        let artifact = crate::executor::retroarch_config_write_artifact_for_review(step)
            .ok_or("frozen configuration artifact is missing")?;
        if artifact["operation"] != "replace"
            || artifact["backupMode"] != "verified"
            || !artifact["backupWaiverDigest"].is_null()
        {
            return Err("configuration backup mode changed before waiver review");
        }
        let crate::planner::ExecutionParamValue::Literal { value } = step
            .params
            .get_mut("source")
            .ok_or("frozen configuration source is missing")?
        else {
            return Err("frozen configuration source is not a literal artifact");
        };
        value["backupMode"] = Value::String("waived".to_owned());
        value["backupWaiverDigest"] = Value::String(waiver_digest.clone());

        self.backup_mode = "waived".to_owned();
        self.plan_digest = crate::plan_digest::execution_plan_digest(&self.plan)
            .map_err(|_| "frozen plan could not be encoded")?;
        let preview = self
            .preview
            .as_object_mut()
            .ok_or("configuration preview is invalid")?;
        let mut reviewed_waiver = waiver_binding;
        reviewed_waiver["waiverDigest"] = Value::String(waiver_digest.clone());
        preview.insert("backupFailureWaiver".to_owned(), reviewed_waiver);

        let mut reviewed_input = json!({
            "planDigest": self.plan_digest,
            "targetIdentityDigest": self.target_identity_digest,
            "backupPreferenceRevision": self.backup_preference.revision,
            "outputSha256": self.expected_sha256,
            "outputByteLength": self.expected_byte_length,
            "writerProvenance": self.review_writers,
            "backupFailureWaiverDigest": waiver_digest,
        });
        if let Some(operation_id) = &self.restore_original_operation_id {
            reviewed_input["restoreOriginalOperationId"] = Value::String(operation_id.clone());
        }
        self.reviewed_input_digest = digest_json(&reviewed_input)?;
        Ok(())
    }
}

/// Builds the Dispatching fence identity persisted before the runner is entered.
fn initial_configuration_fence_record(
    obligation: &OperationObligation,
    device_serial: &str,
    plan_digest: &str,
) -> OperationFenceRecord {
    OperationFenceRecord {
        version: 1,
        operation_id: obligation.operation_id().to_owned(),
        runtime_generation: 1,
        attempt_sequence: 1,
        device_handle: device_serial.to_owned(),
        plan_digest: plan_digest.to_owned(),
        phase: OperationFencePhase::Dispatching,
        outcome: None,
        host_cleanup_complete: false,
        target: None,
        backup: None,
    }
}

/// Reconciles an untouched initial fence only when no step could have run.
fn reconcile_pre_dispatch_configuration_fence(
    path: &Path,
    expected: &OperationFenceRecord,
) -> bool {
    match crate::operation_fence::read(path) {
        Ok(record) if record == *expected => {}
        _ => return false,
    }
    if crate::operation_fence::advance_with_outcome(
        path,
        expected,
        OperationFencePhase::Dispatching,
        crate::operation_fence::OperationFenceOutcome::NotDispatched,
    )
    .is_err()
    {
        return false;
    }
    let Ok(record) = crate::operation_fence::read(path) else {
        return false;
    };
    if !record.has_same_identity(expected)
        || record.phase != OperationFencePhase::RemoteQuiescent
        || record.outcome != Some(crate::operation_fence::OperationFenceOutcome::NotDispatched)
        || record.target.is_some()
        || record.backup.is_some()
        || record.host_cleanup_complete
    {
        return false;
    }
    if !crate::operation_fence::mark_host_cleanup_complete(path, expected).is_ok_and(|done| done) {
        return false;
    }
    crate::operation_fence::read(path).is_ok_and(|record| {
        record.has_same_identity(expected)
            && record.phase == OperationFencePhase::RemoteQuiescent
            && record.outcome == Some(crate::operation_fence::OperationFenceOutcome::NotDispatched)
            && record.host_cleanup_complete
            && record.target.is_none()
            && record.backup.is_none()
    })
}

pub(super) fn read_request(path: &Path) -> Result<ConfigurationApplyRequest, ()> {
    let metadata = fs::metadata(path).map_err(|_| ())?;
    if !metadata.is_file() || metadata.len() > MAX_REQUEST_BYTES {
        return Err(());
    }
    let bytes = fs::read(path).map_err(|_| ())?;
    if bytes.len() as u64 > MAX_REQUEST_BYTES {
        return Err(());
    }
    serde_json::from_slice::<DuplicateCheckedJson>(&bytes).map_err(|_| ())?;
    serde_json::from_slice(&bytes).map_err(|_| ())
}

pub(super) fn request_version_is_supported(request: &ConfigurationApplyRequest) -> bool {
    request.version == REQUEST_VERSION
}

struct DuplicateCheckedJson;

impl<'de> Deserialize<'de> for DuplicateCheckedJson {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(DuplicateCheckedJsonVisitor)
    }
}

struct DuplicateCheckedJsonVisitor;

impl<'de> de::Visitor<'de> for DuplicateCheckedJsonVisitor {
    type Value = DuplicateCheckedJson;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("one JSON value without duplicate object keys")
    }

    fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(DuplicateCheckedJson)
    }

    fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(DuplicateCheckedJson)
    }

    fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(DuplicateCheckedJson)
    }

    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(DuplicateCheckedJson)
    }

    fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(DuplicateCheckedJson)
    }

    fn visit_string<E>(self, _value: String) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(DuplicateCheckedJson)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(DuplicateCheckedJson)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(DuplicateCheckedJson)
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
    where
        A: de::SeqAccess<'de>,
    {
        while sequence.next_element::<DuplicateCheckedJson>()?.is_some() {}
        Ok(DuplicateCheckedJson)
    }

    fn visit_map<A>(self, mut object: A) -> Result<Self::Value, A::Error>
    where
        A: de::MapAccess<'de>,
    {
        let mut keys = HashSet::new();
        while let Some(key) = object.next_key::<String>()? {
            if !keys.insert(key) {
                return Err(de::Error::custom("duplicate JSON object key"));
            }
            object.next_value::<DuplicateCheckedJson>()?;
        }
        Ok(DuplicateCheckedJson)
    }
}

pub(super) fn prepare_effect_from_confirmed_setup(
    request: ConfigurationApplyRequest,
    plan: ExecutionPlan,
    prepared: &crate::runtime_configuration::PreparedConfiguration,
    confirmation: &crate::runtime_configuration::CurrentProfileConfirmation,
    catalog_sha256: &str,
    adb_path: PathBuf,
    backup_preference: BackupPreference,
) -> Result<ConfigurationApplyEffect, &'static str> {
    let mut request = derive_apply_request(request, plan, prepared, confirmation, catalog_sha256)?;
    bind_backup_preference(&mut request, backup_preference)?;
    let device_serial = crate::cli::parse_execution_plan_json(&request.plan)
        .map_err(|_| "frozen execution plan is invalid")?
        .target_device
        .as_ref()
        .map(|device| device.serial.clone())
        .filter(|serial| !serial.is_empty())
        .ok_or("frozen plan has no exact target device serial")?;
    let identity = AdbIdentity::observe(Some(&adb_path), &device_serial)
        .map_err(|_| "the selected ADB and device identity could not be verified")?;
    prepare_effect_with_preference(request, adb_path, Some(identity), None, backup_preference)
}

fn bind_backup_preference(
    request: &mut ApplyRequest,
    preference: BackupPreference,
) -> Result<(), &'static str> {
    let steps = request
        .plan
        .get_mut("steps")
        .and_then(Value::as_array_mut)
        .ok_or("frozen execution plan is invalid")?;
    let step = steps.first_mut().ok_or("configuration step is missing")?;
    let artifact = step
        .get_mut("params")
        .and_then(|params| params.get_mut("source"))
        .and_then(|source| source.get_mut("value"))
        .filter(|artifact| artifact["type"].as_str() == Some("configuration_artifact"))
        .ok_or("frozen configuration artifact is missing")?;
    if artifact["operation"].as_str() == Some("replace") {
        artifact["backupMode"] = serde_json::Value::String(if preference.enabled {
            "verified".to_owned()
        } else {
            "disabled".to_owned()
        });
        artifact["backupWaiverDigest"] = serde_json::Value::Null;
    }
    Ok(())
}

fn derive_apply_request(
    request: ConfigurationApplyRequest,
    mut plan: ExecutionPlan,
    prepared: &crate::runtime_configuration::PreparedConfiguration,
    confirmation: &crate::runtime_configuration::CurrentProfileConfirmation,
    catalog_sha256: &str,
) -> Result<ApplyRequest, &'static str> {
    if !request_version_is_supported(&request) {
        return Err("unsupported configuration request version");
    }
    let restore_original_operation_id = request.restore_original_operation_id.clone();
    if request.writers.len() > MAX_WRITERS
        || (restore_original_operation_id.is_some() && !request.writers.is_empty())
        || (restore_original_operation_id.is_none() && request.writers.is_empty())
    {
        return Err("configuration writer set is empty or too large");
    }
    if plan.steps.len() != 1 || plan.source.expanded_recipe_refs != prepared.expanded_recipe_refs {
        return Err("configuration apply requires the current confirmed configuration plan");
    }
    let step = plan.steps.first().ok_or("configuration step is missing")?;
    if step.type_name != "copy_files"
        || step.app_id.as_deref() != Some("retroarch")
        || crate::executor::retroarch_config_write_artifact_for_review(step).is_none()
    {
        return Err("only a RetroArch configuration write step is supported");
    }
    let source_recipe = unique_prepared_recipe(prepared, &step.recipe_ref)?;
    let source_recipe_configuration = source_recipe
        .config
        .as_ref()
        .ok_or("configuration source recipe has no admitted App Configuration")?;
    let app_definitions = prepared
        .admitted_app_definitions
        .as_deref()
        .ok_or("the admitted App Definition catalog is unavailable")?;
    let source_app = unique_app_definition(app_definitions, &source_recipe_configuration.app_ref)?;
    let source_configuration = source_app
        .configurations
        .get(&source_recipe_configuration.configuration)
        .ok_or("configuration source App Configuration is unavailable")?;
    let source_target = source_app
        .targets
        .get(&source_configuration.target)
        .ok_or("configuration source App Target is unavailable")?;
    // The reviewed adapter is pinned to RetroArch's app-scoped external config file.
    if source_app.id != "retroarch"
        || source_configuration.target != "config"
        || source_target.kind != crate::authored_models::AppTargetKind::File
        || source_target.location != crate::authored_models::AppTargetLocation::ExternalAppData
        || source_target.path != "files/retroarch.cfg"
    {
        return Err("only RetroArch external_app_data/files/retroarch.cfg is supported");
    }
    let format = source_configuration.format.as_str();
    let mut required_paths = Vec::new();
    for recipe_id in &prepared.expanded_recipe_refs {
        let recipe = unique_prepared_recipe(prepared, recipe_id)?;
        let Some(recipe_configuration) = recipe.config.as_ref() else {
            continue;
        };
        let app = unique_app_definition(app_definitions, &recipe_configuration.app_ref)?;
        if app.id != source_app.id {
            continue;
        }
        let configuration = app
            .configurations
            .get(&recipe_configuration.configuration)
            .ok_or("required configuration App Definition is unavailable")?;
        if configuration.target != source_configuration.target
            || configuration.format.as_str() != format
        {
            continue;
        }
        for (property_id, exposure) in &recipe_configuration.properties {
            if exposure.required {
                let property = configuration
                    .managed_properties
                    .get(property_id)
                    .ok_or("required configuration property is absent from the App Definition")?;
                required_paths.push(property.path.clone());
            }
        }
    }
    let mut writers = Vec::with_capacity(request.writers.len());
    for (writer_order, intent) in request.writers.into_iter().enumerate() {
        let recipe = unique_prepared_recipe(prepared, &intent.recipe_id)?;
        let recipe_configuration = recipe
            .config
            .as_ref()
            .ok_or("configuration writer Recipe has no admitted App Configuration")?;
        if !prepared
            .expanded_recipe_refs
            .iter()
            .any(|recipe_id| recipe_id == &recipe.id)
        {
            return Err("configuration writer Recipe is not part of the current selection");
        }
        let app = unique_app_definition(app_definitions, &recipe_configuration.app_ref)?;
        if app.id != source_app.id {
            return Err("configuration writers resolve to conflicting App Definitions");
        }
        let configuration = app
            .configurations
            .get(&recipe_configuration.configuration)
            .ok_or("configuration writer App Configuration is unavailable")?;
        let target = app
            .targets
            .get(&configuration.target)
            .ok_or("configuration writer App Target is unavailable")?;
        if configuration.target != source_configuration.target
            || configuration.format.as_str() != format
            || target.kind != crate::authored_models::AppTargetKind::File
            || target.location != crate::authored_models::AppTargetLocation::ExternalAppData
            || target.path != "files/retroarch.cfg"
        {
            return Err("configuration writers resolve to conflicting targets or formats");
        }
        let _exposure = recipe_configuration
            .properties
            .get(&intent.property_id)
            .ok_or("configuration writer property is not exposed by the Recipe")?;
        let property = configuration
            .managed_properties
            .get(&intent.property_id)
            .ok_or("configuration writer property is absent from the App Definition")?;
        let (operation, priority) = match &intent.operation {
            WriterIntentOperation::Set { value } => {
                if !crate::authored_models::managed_property_value_is_valid(property, value) {
                    return Err("configuration writer value does not satisfy its App Definition");
                }
                (
                    WriterOperation::Set {
                        value: value.clone(),
                    },
                    super::configuration_document::WritePriority::User,
                )
            }
            WriterIntentOperation::Clear => {
                if !property.clearable {
                    return Err("configuration property does not allow clearing");
                }
                (
                    WriterOperation::Clear,
                    super::configuration_document::WritePriority::User,
                )
            }
            WriterIntentOperation::Reset => {
                let resolved =
                    crate::runtime_configuration::resolve_confirmed_managed_property_reset(
                        prepared,
                        confirmation,
                        &recipe.id,
                        &intent.property_id,
                    )?;
                let priority = match resolved.source {
                    crate::configuration_renderer::ResetValueSource::ExactModelRecommendation => {
                        super::configuration_document::WritePriority::Model
                    }
                    crate::configuration_renderer::ResetValueSource::BrandRecommendation => {
                        super::configuration_document::WritePriority::Brand
                    }
                    crate::configuration_renderer::ResetValueSource::GenericRecommendation
                    | crate::configuration_renderer::ResetValueSource::DeviceIndependentDefault => {
                        super::configuration_document::WritePriority::Generic
                    }
                };
                (
                    WriterOperation::Reset {
                        value: resolved.value,
                    },
                    priority,
                )
            }
            WriterIntentOperation::Omit => (
                WriterOperation::Omit,
                super::configuration_document::WritePriority::Generic,
            ),
        };
        let sensitive = crate::runtime_configuration::managed_property_value_is_sensitive(
            prepared,
            &app.id,
            &configuration.target,
            &property.path,
        );
        writers.push(WriterRequest {
            recipe_id: recipe.id.clone(),
            app_id: app.id.clone(),
            target_id: configuration.target.clone(),
            configuration_id: recipe_configuration.configuration.clone(),
            property_id: intent.property_id,
            path: property.path.clone(),
            priority,
            writer_order: u32::try_from(writer_order)
                .map_err(|_| "configuration writer order exceeds its supported range")?,
            sensitive,
            operation,
        });
    }
    // The single configuration step carries its source bytes in a literal.
    // Resolver artifacts belong to the steps excluded from this review.
    plan.artifacts.clear();
    let plan_digest = crate::plan_digest::execution_plan_digest(&plan)
        .map_err(|_| "confirmed configuration plan could not be encoded")?;
    let authority_digest = digest_json(&json!({
        "catalogContentSha256": catalog_sha256,
        "profileId": confirmation.profile_id,
        "devicePlanId": confirmation.device_plan_id,
        "planDigest": plan_digest,
    }))?;
    let plan = serde_json::to_value(plan)
        .map_err(|_| "confirmed configuration plan could not be encoded")?;
    Ok(ApplyRequest {
        format: format.to_owned(),
        plan,
        authority_digest,
        required_paths,
        writers,
        restore_original_operation_id,
    })
}

fn unique_prepared_recipe<'a>(
    prepared: &'a crate::runtime_configuration::PreparedConfiguration,
    recipe_id: &str,
) -> Result<&'a crate::model::Recipe, &'static str> {
    let mut matches = prepared
        .recipes
        .iter()
        .filter(|recipe| recipe.id == recipe_id);
    let recipe = matches
        .next()
        .ok_or("configuration writer Recipe is unavailable")?;
    if matches.next().is_some() {
        return Err("configuration writer Recipe identity is ambiguous");
    }
    Ok(recipe)
}

fn unique_app_definition<'a>(
    apps: &'a [crate::authored_models::AppDefinitionV1],
    app_id: &str,
) -> Result<&'a crate::authored_models::AppDefinitionV1, &'static str> {
    let mut matches = apps.iter().filter(|app| app.id == app_id);
    let app = matches
        .next()
        .ok_or("configuration writer App Definition is unavailable")?;
    if matches.next().is_some() {
        return Err("configuration writer App Definition identity is ambiguous");
    }
    Ok(app)
}

/// Runs the production review lifecycle with injectable Engine boundaries for host tests.
/// The confirmation callback keeps digest approval deterministic in those tests.
pub(super) fn review_and_apply_with_hooks<C, A, CE, AE>(
    engine: &mut Engine,
    effect: ConfigurationApplyEffect,
    options: &ApplyOptions,
    mut revalidate_setup: impl FnMut() -> Result<(), String>,
    review_hooks: (
        impl FnMut(&super::reviewed::Review, Option<&str>) -> Result<(), ()>,
        impl FnMut(
            &mut Engine,
            ConfigurationBackupFailureEvidence,
            &str,
        ) -> Result<ConfigurationApplyEffect, &'static str>,
    ),
    mut consent_to: C,
    mut admit_reviewed: A,
) -> ProcessOutput
where
    C: FnMut(&Engine, super::reviewed::Review) -> Result<super::reviewed::Consent, CE>,
    A: FnMut(
        &mut Engine,
        &mut super::reviewed::Consent,
    ) -> Result<super::reviewed::FinishedOperation, AE>,
{
    let (mut confirm_review, mut prepare_backup_waiver) = review_hooks;
    let review = match engine.review_effect(Effect::Configuration(Box::new(effect))) {
        Ok(review) => review,
        Err(_) => return failure(1, "configuration review could not be established"),
    };
    let review_digest = review.digest().to_owned();
    let operation_id = review.operation().operation_id().to_owned();
    if options.review_only {
        if let Err(reason) = revalidate_setup() {
            let message = match reason.as_str() {
                "configuration_apply_app_running" => "configuration_apply_app_running",
                "configuration_apply_app_process_unverified" => {
                    "configuration_apply_app_process_unverified"
                }
                _ => "configuration setup changed while preparing the review",
            };
            return failure(1, message);
        }
        return json_output(
            0,
            json!({
                "status": "review_ready",
                "operationId": operation_id,
                "reviewDigest": review_digest,
                "review": review.document(),
            }),
        );
    }

    if confirm_review(&review, options.approved_digest.as_deref()).is_err() {
        return failure(2, "configuration review consent was not confirmed");
    }
    let mut consent = match consent_to(engine, review) {
        Ok(consent) => consent,
        Err(_) => return failure(1, "configuration review is stale"),
    };
    if let Err(reason) = revalidate_setup() {
        let message = match reason.as_str() {
            "configuration_apply_app_running" => "configuration_apply_app_running",
            "configuration_apply_app_process_unverified" => {
                "configuration_apply_app_process_unverified"
            }
            _ => "configuration setup changed after consent",
        };
        return failure(1, message);
    }
    let mut finished = match admit_reviewed(engine, &mut consent) {
        Ok(finished) => finished,
        Err(_) => {
            return failure(
                1,
                "configuration operation could not be admitted or settled",
            )
        }
    };
    if let Some(evidence) = finished.take_backup_failure_evidence() {
        if revalidate_setup().is_err() {
            return failure(1, "configuration setup changed before backup waiver review");
        }
        let waiver_effect = match prepare_backup_waiver(engine, evidence, &review_digest) {
            Ok(effect) => effect,
            Err(_) => {
                return failure(
                    1,
                    "backup failure waiver no longer matches the reviewed configuration",
                )
            }
        };
        if revalidate_setup().is_err() {
            return failure(1, "configuration setup changed before backup waiver review");
        }
        let waiver_review =
            match engine.review_effect(Effect::Configuration(Box::new(waiver_effect))) {
                Ok(review) => review,
                Err(_) => return failure(1, "configuration backup waiver review is stale"),
            };
        let waiver_operation_id = waiver_review.operation().operation_id().to_owned();
        let waiver_review_digest = waiver_review.digest().to_owned();
        if confirm_review(&waiver_review, None).is_err() {
            return failure(2, "configuration backup waiver was not confirmed");
        }
        let mut waiver_consent = match consent_to(engine, waiver_review) {
            Ok(consent) => consent,
            Err(_) => return failure(1, "configuration backup waiver review is stale"),
        };
        if revalidate_setup().is_err() {
            return failure(1, "configuration setup changed after backup waiver consent");
        }
        let waiver_finished = match admit_reviewed(engine, &mut waiver_consent) {
            Ok(finished) => finished,
            Err(_) => {
                return failure(
                    1,
                    "configuration backup waiver operation could not be admitted or settled",
                )
            }
        };
        return configuration_finished_output(
            waiver_finished,
            &waiver_operation_id,
            &waiver_review_digest,
        );
    }

    configuration_finished_output(finished, &operation_id, &review_digest)
}

fn configuration_finished_output(
    finished: super::reviewed::FinishedOperation,
    operation_id: &str,
    review_digest: &str,
) -> ProcessOutput {
    match (finished.outcome(), finished.configuration_readback()) {
        (ExecutionResult::Settled, Some(readback)) => json_output(
            0,
            json!({
                "status": "settled",
                "operationId": operation_id,
                "reviewDigest": review_digest,
                "readback": readback,
            }),
        ),
        (ExecutionResult::NotDispatched, _) => json_output(
            2,
            json!({
                "status": "not_dispatched",
                "operationId": operation_id,
                "reviewDigest": review_digest,
            }),
        ),
        _ => json_output(
            3,
            json!({
                "status": "unresolved",
                "operationId": operation_id,
                "reviewDigest": review_digest,
            }),
        ),
    }
}

/// Prepares a reviewed configuration effect from the frozen plan and selected device identity.
/// Tests may omit the identity only when they use the isolated fake adapter.
#[cfg(all(test, unix))]
fn prepare_effect_with_identity(
    request: ApplyRequest,
    adb_path: PathBuf,
    adb_identity: Option<AdbIdentity>,
    external_sandbox_root: Option<&Path>,
) -> Result<ConfigurationApplyEffect, &'static str> {
    prepare_effect_with_preference(
        request,
        adb_path,
        adb_identity,
        external_sandbox_root,
        BackupPreference {
            enabled: false,
            revision: 0,
        },
    )
}

fn prepare_effect_with_preference(
    request: ApplyRequest,
    adb_path: PathBuf,
    adb_identity: Option<AdbIdentity>,
    external_sandbox_root: Option<&Path>,
    backup_preference: BackupPreference,
) -> Result<ConfigurationApplyEffect, &'static str> {
    prepare_effect_with_runner_override(
        request,
        adb_path,
        adb_identity,
        external_sandbox_root,
        backup_preference,
        None,
    )
}

#[cfg(all(
    test,
    any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    )
))]
fn prepare_effect_with_test_device(
    request: ApplyRequest,
    adb_path: PathBuf,
    adb_identity: Option<AdbIdentity>,
    external_sandbox_root: Option<&Path>,
    backup_preference: BackupPreference,
    fake_device: crate::executor::FakeDryRunDevice,
) -> Result<ConfigurationApplyEffect, &'static str> {
    prepare_effect_with_runner_override(
        request,
        adb_path,
        adb_identity,
        external_sandbox_root,
        backup_preference,
        Some(fake_device),
    )
}

fn prepare_effect_with_runner_override(
    request: ApplyRequest,
    adb_path: PathBuf,
    adb_identity: Option<AdbIdentity>,
    external_sandbox_root: Option<&Path>,
    backup_preference: BackupPreference,
    fake_device_override: Option<crate::executor::FakeDryRunDevice>,
) -> Result<ConfigurationApplyEffect, &'static str> {
    #[cfg(not(test))]
    let _ = fake_device_override;

    let restoring_original = request.restore_original_operation_id.is_some();
    let format = RequestFormat::parse(&request.format).ok_or("unsupported configuration format")?;
    if request.writers.len() > MAX_WRITERS
        || (request.restore_original_operation_id.is_some() && !request.writers.is_empty())
        || (request.restore_original_operation_id.is_none() && request.writers.is_empty())
    {
        return Err("configuration writer set is empty or too large");
    }

    let mut plan = crate::cli::parse_execution_plan_json(&request.plan)
        .map_err(|_| "frozen execution plan is invalid")?;
    if plan.steps.len() != 1 {
        return Err("configuration apply requires one configuration step and no other steps");
    }
    let step = plan.steps.first().ok_or("configuration step is missing")?;
    if step.type_name != "copy_files"
        || step.app_id.as_deref() != Some("retroarch")
        || crate::executor::retroarch_config_write_artifact_for_review(step).is_none()
    {
        return Err("only a RetroArch configuration write step is supported");
    }

    let device_serial = plan
        .target_device
        .as_ref()
        .map(|device| device.serial.clone())
        .filter(|serial| !serial.is_empty())
        .ok_or("frozen plan has no exact target device serial")?;
    let recipe_order = recipe_order_map(&plan)?;
    let normalized = normalize_writers(request.writers, &recipe_order, format, &plan)?;
    let compose_writes = normalized
        .iter()
        .map(|writer| writer.write.clone())
        .collect::<Vec<_>>();

    let device_session_identity_digest = match adb_identity.as_ref() {
        Some(identity) => identity
            .session_identity_digest()
            .map_err(|_| "the selected ADB session identity could not be encoded")?,
        None => {
            #[cfg(test)]
            {
                hex::encode(Sha256::digest(
                    format!("configuration-apply-test:{device_serial}").as_bytes(),
                ))
            }
            #[cfg(not(test))]
            {
                return Err("the selected ADB and device identity could not be verified");
            }
        }
    };
    let owned_sandbox = if external_sandbox_root.is_none() {
        Some(tempfile::tempdir().map_err(|_| "local configuration staging is unavailable")?)
    } else {
        None
    };
    let sandbox_root = external_sandbox_root
        .map(Path::to_path_buf)
        .or_else(|| owned_sandbox.as_ref().map(|root| root.path().to_path_buf()))
        .ok_or("local configuration staging is unavailable")?;
    let runtime_root = sandbox_root.join("runtime");
    let cache_root = sandbox_root.join("cache");
    let fake_device_root = sandbox_root.join("device");
    for path in [&runtime_root, &cache_root, &fake_device_root] {
        fs::create_dir_all(path).map_err(|_| "local configuration staging is unavailable")?;
    }

    let mut runner = if adb_identity.is_some() {
        let device = RealAdbDevice::new(
            adb_path.to_string_lossy().into_owned(),
            Some(device_serial.clone()),
        );
        let adapters = ExecutorAdapters::with_device_and_sandbox_roots(
            device,
            runtime_root,
            cache_root,
            fake_device_root,
            Vec::new(),
            true,
        );
        ConfigurationApplyRunner::Device(ExecutorRunner::new(adapters))
    } else {
        #[cfg(test)]
        {
            let adapters = if let Some(device) = fake_device_override {
                ExecutorAdapters::with_device_and_sandbox_roots(
                    device,
                    runtime_root,
                    cache_root,
                    fake_device_root,
                    Vec::new(),
                    true,
                )
            } else {
                ExecutorAdapters::with_sandbox_roots(
                    runtime_root,
                    cache_root,
                    fake_device_root,
                    Vec::new(),
                )
            };
            ConfigurationApplyRunner::Fake(ExecutorRunner::new(adapters))
        }
        #[cfg(not(test))]
        {
            return Err("the selected ADB and device identity could not be verified");
        }
    };
    let prepared = runner
        .prepare_copy_commit_snapshots(&mut plan)
        .map_err(|_| "RetroArch configuration target preparation failed")?;
    if prepared.len() != 1 {
        return Err("prepared plan does not contain exactly one configuration target");
    }
    let prepared = prepared
        .into_iter()
        .next()
        .ok_or("prepared configuration target is missing")?;
    let step = plan.steps.first().ok_or("configuration step is missing")?;
    if prepared.step_id != step.id
        || !matches!(prepared.operation.as_str(), "create" | "replace")
        || prepared.destination.is_empty()
        || !Path::new(&prepared.destination).is_absolute()
    {
        return Err("prepared configuration target identity is unsupported");
    }

    let artifact = crate::executor::retroarch_config_write_artifact_for_review(step)
        .cloned()
        .ok_or("frozen configuration artifact is missing")?;
    let source_recipe_id = artifact
        .get("sourceIdentity")
        .and_then(Value::as_object)
        .and_then(|source| source.get("recipeId"))
        .and_then(Value::as_str)
        .filter(|recipe_id| !recipe_id.is_empty())
        .ok_or("configuration source recipe identity is missing")?;
    if source_recipe_id != step.recipe_ref.as_str() {
        return Err("configuration source recipe does not match the frozen step");
    }
    if !recipe_order.contains_key(source_recipe_id) {
        return Err("configuration source recipe is absent from the frozen recipe order");
    }
    if !plan
        .source
        .expanded_recipe_refs
        .iter()
        .any(|recipe_id| recipe_id == source_recipe_id)
    {
        return Err("configuration source recipe is absent from the expanded plan");
    }
    let target_identity = artifact
        .get("targetIdentity")
        .and_then(Value::as_object)
        .ok_or("configuration target identity is missing")?;
    let app_id = target_identity
        .get("appId")
        .and_then(Value::as_str)
        .ok_or("configuration app identity is missing")?;
    let target_id = target_identity
        .get("targetId")
        .and_then(Value::as_str)
        .ok_or("configuration target identity is missing")?;
    let package_id = target_identity
        .get("packageId")
        .and_then(Value::as_str)
        .filter(|package_id| !package_id.is_empty())
        .ok_or("configuration package identity is missing")?;
    let android_user_id = target_identity
        .get("androidUserId")
        .and_then(Value::as_u64)
        .and_then(|user_id| u32::try_from(user_id).ok())
        .ok_or("configuration Android user identity is invalid")?;
    let backup_mode = artifact
        .get("backupMode")
        .and_then(Value::as_str)
        .filter(|mode| matches!(*mode, "disabled" | "verified" | "waived"))
        .ok_or("configuration backup behavior is outside this operation")?;
    let waiver = artifact.get("backupWaiverDigest").and_then(Value::as_str);
    if (backup_mode == "waived") != waiver.is_some()
        || (backup_mode == "verified")
            != (backup_preference.enabled && prepared.operation == "replace")
        || (backup_mode == "disabled")
            != (!backup_preference.enabled || prepared.operation == "create")
    {
        return Err("configuration backup preference does not match the frozen mode");
    }
    if app_id != "retroarch" || target_id != "config" || android_user_id != 0 {
        return Err("prepared configuration target is not RetroArch config");
    }
    let matching_apps = plan
        .apps
        .iter()
        .filter(|app| app.id == app_id)
        .collect::<Vec<_>>();
    if matching_apps.len() != 1 || matching_apps[0].package_id.as_str() != package_id {
        return Err("configuration app identity conflicts with the frozen plan");
    }
    if normalized.iter().any(|writer| {
        writer.request.app_id.as_str() != app_id || writer.request.target_id.as_str() != target_id
    }) {
        return Err("writer provenance conflicts with the prepared configuration target");
    }

    if format == RequestFormat::KeyValueV1
        && request.required_paths.iter().any(|path| {
            path.len() != 1
                || !super::configuration_document::retroarch_key_is_representable(&path[0])
        })
    {
        return Err("required configuration path cannot be represented in key_value/v1");
    }
    if format == RequestFormat::KeyValueV1 {
        super::configuration_document::validate_retroarch_key_value_winning_values(&compose_writes)
            .map_err(compose_error_message)?;
    }

    let base = if prepared.operation == "replace" {
        prepared
            .original_bytes
            .clone()
            .ok_or("captured existing configuration bytes are missing")?
    } else {
        crate::executor::retroarch_config_write_artifact_bytes(&artifact)
            .map_err(|_| "generated configuration base bytes are invalid")?
    };
    let composed = if restoring_original {
        base.clone()
    } else {
        let composed = super::configuration_document::compose_document(
            format.composer_format(),
            &base,
            &compose_writes,
        )
        .map_err(compose_error_message)?;
        super::configuration_document::validate_required_properties(
            format.composer_format(),
            &composed,
            &request.required_paths,
        )
        .map_err(compose_error_message)?;
        composed
    };

    let step = plan
        .steps
        .first_mut()
        .ok_or("configuration step is missing")?;
    crate::executor::update_retroarch_config_write_artifact_bytes(step, &composed)
        .map_err(|_| "composed configuration artifact could not be frozen")?;
    let plan_digest = crate::plan_digest::execution_plan_digest(&plan)
        .map_err(|_| "frozen plan could not be encoded")?;
    let expected_sha256 = crate::runtime_configuration::sha256_hex(&composed);
    let expected_byte_length = composed.len() as u64;
    let base_recipe_id = (prepared.operation == "create").then(|| source_recipe_id.to_owned());
    let target_descriptor = json!({
        "deviceSerial": device_serial,
        "deviceSessionIdentityDigest": device_session_identity_digest,
        "appId": app_id,
        "targetId": target_id,
        "packageId": package_id,
        "androidUserId": android_user_id,
        "destination": prepared.destination,
        "stage": CONFIGURATION_WRITE_STAGE,
        "format": format.label(),
        "operation": prepared.operation,
        "baseRecipeId": base_recipe_id,
        "precondition": prepared.precondition,
    });
    let target_identity_digest = digest_json(&target_descriptor)?;
    let provenance = normalized
        .iter()
        .map(|writer| {
            json!({
                "recipeId": writer.request.recipe_id,
                "appId": writer.request.app_id,
                "targetId": writer.request.target_id,
                "configurationId": writer.request.configuration_id,
                "propertyId": writer.request.property_id,
                "path": writer.request.path,
                "priority": priority_label(writer.request.priority),
                "recipeOrder": writer.recipe_order,
                "writerOrder": writer.request.writer_order,
                "operation": writer.request.operation.review_value(writer.sensitive),
                "sensitive": writer.sensitive,
            })
        })
        .collect::<Vec<_>>();
    // Review exact changed value spans while withholding unrelated document values.
    let sensitive_paths = normalized
        .iter()
        .filter(|writer| writer.sensitive)
        .map(|writer| writer.write.path.clone())
        .collect::<Vec<_>>();
    let changes = if restoring_original {
        Vec::new()
    } else {
        super::configuration_document::review_changes(
            format.composer_format(),
            &base,
            &composed,
            &compose_writes,
            &sensitive_paths,
        )
        .map_err(compose_error_message)?
    };
    let preview_spans = changes
        .iter()
        .map(|change| {
            let span_value = |span: Option<&super::configuration_document::ReviewSpan>| {
                span.map(|span| {
                    json!({
                        "startByte": span.start_byte,
                        "endByte": span.end_byte,
                        "text": if change.sensitive { "[redacted]" } else { &span.text },
                    })
                })
            };
            json!({
                "propertyId": change.property_id,
                "path": change.path,
                "operation": change.operation,
                "source": span_value(change.source.as_ref()),
                "output": span_value(change.output.as_ref()),
                "sensitive": change.sensitive,
            })
        })
        .collect::<Vec<_>>();
    let preview_text = serde_json::to_string_pretty(&preview_spans)
        .map_err(|_| "configuration change preview could not be encoded")?;
    let preview_bytes = preview_text.as_bytes();
    let preview = json!({
        "kind": "source_preserving_change_spans",
        "text": preview_text,
        "outputSha256": expected_sha256,
        "outputByteLength": expected_byte_length,
        "displaySha256": crate::runtime_configuration::sha256_hex(preview_bytes),
        "displayByteLength": preview_bytes.len(),
    });
    let reviewed_input_digest = digest_json(&json!({
        "planDigest": plan_digest,
        "targetIdentityDigest": target_identity_digest,
        "backupPreferenceRevision": backup_preference.revision,
        "outputSha256": expected_sha256,
        "outputByteLength": expected_byte_length,
        "writerProvenance": provenance,
    }))?;
    let operation_id = next_configuration_operation_id()?;

    Ok(ConfigurationApplyEffect {
        operation_id,
        plan,
        runner,
        _sandbox: owned_sandbox,
        adb_path,
        adb_identity,
        device_session_identity_digest,
        device_serial,
        authority_digest: request.authority_digest,
        plan_digest,
        reviewed_input_digest,
        target_identity_digest,
        format,
        preview,
        operation: prepared.operation,
        destination: prepared.destination,
        precondition: prepared.precondition,
        expected_sha256,
        expected_byte_length,
        base_recipe_id,
        package_id: package_id.to_owned(),
        android_user_id,
        backup_mode: backup_mode.to_owned(),
        backup_preference,
        restore_original_operation_id: request.restore_original_operation_id,
        review_writers: provenance,
    })
}

fn recipe_order_map(plan: &ExecutionPlan) -> Result<HashMap<String, u32>, &'static str> {
    if plan.recipes.is_empty() || plan.recipes.len() > u32::MAX as usize {
        return Err("frozen plan has no stable recipe order");
    }
    let mut order = HashMap::new();
    for (index, recipe) in plan.recipes.iter().enumerate() {
        if recipe.id.is_empty() || order.insert(recipe.id.clone(), index as u32).is_some() {
            return Err("frozen recipe order is ambiguous");
        }
    }
    Ok(order)
}

fn normalize_writers(
    writers: Vec<WriterRequest>,
    recipe_order: &HashMap<String, u32>,
    format: RequestFormat,
    plan: &ExecutionPlan,
) -> Result<Vec<NormalizedWriter>, &'static str> {
    let mut local_orders = HashSet::new();
    let mut normalized = Vec::with_capacity(writers.len());
    for writer in writers {
        if writer.recipe_id.is_empty()
            || writer.configuration_id.is_empty()
            || writer.property_id.is_empty()
            || writer.path.is_empty()
            || writer.path.len() > 32
            || writer
                .path
                .iter()
                .any(|part| part.is_empty() || part.chars().any(char::is_control))
        {
            return Err("configuration writer identity or path is invalid");
        }
        let recipe_index = *recipe_order
            .get(&writer.recipe_id)
            .ok_or("configuration writer recipe is absent from the frozen plan")?;
        if !plan
            .source
            .expanded_recipe_refs
            .iter()
            .any(|recipe_id| recipe_id == &writer.recipe_id)
        {
            return Err("configuration writer recipe is absent from the expanded plan");
        }
        let sensitive = writer_value_is_sensitive(&writer);
        if !local_orders.insert((recipe_index, writer.writer_order)) {
            return Err("configuration writer order is ambiguous within its recipe");
        }
        if format == RequestFormat::KeyValueV1
            && (writer.path.len() != 1
                || !super::configuration_document::retroarch_key_is_representable(&writer.path[0]))
        {
            return Err("configuration path cannot be represented in key_value/v1");
        }
        let order = (u64::from(recipe_index) << 32) | u64::from(writer.writer_order);
        let write = super::configuration_document::ManagedWrite {
            property_id: writer.property_id.clone(),
            path: writer.path.clone(),
            priority: writer.priority,
            order,
            operation: writer.operation.compose(),
        };
        normalized.push(NormalizedWriter {
            request: writer,
            recipe_order: recipe_index,
            sensitive,
            write,
        });
    }
    normalized.sort_by_key(|writer| (writer.recipe_order, writer.request.writer_order));
    Ok(normalized)
}

fn writer_value_is_sensitive(writer: &WriterRequest) -> bool {
    writer.sensitive && !matches!(&writer.operation, WriterOperation::Omit)
}

fn priority_label(priority: super::configuration_document::WritePriority) -> &'static str {
    match priority {
        super::configuration_document::WritePriority::Generic => "generic",
        super::configuration_document::WritePriority::Brand => "brand",
        super::configuration_document::WritePriority::Model => "model",
        super::configuration_document::WritePriority::User => "user",
    }
}

fn compose_error_message(error: super::configuration_document::ComposeError) -> &'static str {
    match error {
        super::configuration_document::ComposeError::DocumentTooLarge => {
            "configuration document exceeds its size limit"
        }
        super::configuration_document::ComposeError::TooManyWrites => {
            "configuration writer set exceeds its size limit"
        }
        super::configuration_document::ComposeError::InvalidDocument => {
            "configuration source is invalid for its declared format"
        }
        super::configuration_document::ComposeError::UnsupportedPath => {
            "configuration path is not representable in its declared format"
        }
        super::configuration_document::ComposeError::InvalidValue => {
            "configuration value is invalid or exceeds its size limit"
        }
        super::configuration_document::ComposeError::RequiredPropertyMissing => {
            "composed configuration omits a required managed property"
        }
        super::configuration_document::ComposeError::DuplicateManagedProperty => {
            "configuration source has duplicate managed properties"
        }
        super::configuration_document::ComposeError::AmbiguousWriterOrder => {
            "configuration writer precedence is ambiguous"
        }
        super::configuration_document::ComposeError::OverlappingManagedPaths => {
            "configuration writer paths overlap"
        }
    }
}

fn next_configuration_operation_id() -> Result<String, &'static str> {
    let mut token = [0_u8; 16];
    SystemRandom::new()
        .fill(&mut token)
        .map_err(|_| "configuration operation identity is unavailable")?;
    Ok(format!("config-{}", hex::encode(token)))
}

fn digest_json(value: &Value) -> Result<String, &'static str> {
    let bytes =
        serde_json::to_vec(value).map_err(|_| "configuration review identity is invalid")?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

fn is_lowercase_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Accepts only the four backup failures reported before a replacement could change its target.
fn verified_backup_failure_report_digest(
    report: &Value,
    operation_id: &str,
    expected_sha256: &str,
    expected_byte_length: u64,
) -> Option<(String, String)> {
    let outcome = report["outcome"].as_str()?;
    if report["schemaVersion"] != 1
        || report["operationId"].as_str() != Some(operation_id)
        || report["operation"].as_str() != Some("replace")
        || report["backupMode"].as_str() != Some("verified")
        || report["backupStatus"].as_str() != Some("failed")
        || !report["backupWaiverDigest"].is_null()
        || report["mayHaveChanged"] != false
        || report["verified"] != false
        || report["appliedToDevice"] != false
        || report["target"]["appId"].as_str() != Some("retroarch")
        || report["target"]["targetId"].as_str() != Some("config")
        || !matches!(
            outcome,
            "backup_storage_unavailable"
                | "backup_failed"
                | "backup_verification_failed"
                | "backup_fence_persistence_failed"
        )
        || report["sha256"].as_str() != Some(expected_sha256)
        || report["byteLength"].as_u64() != Some(expected_byte_length)
        || !report["sourceKind"]
            .as_str()
            .is_some_and(|kind| !kind.is_empty())
    {
        return None;
    }
    Some((outcome.to_owned(), digest_json(report).ok()?))
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl ConfigurationApplyEffect {
    fn revalidate_device_identity(&self) -> std::io::Result<()> {
        if let Some(identity) = &self.adb_identity {
            return identity.revalidate(Some(&self.adb_path));
        }
        #[cfg(test)]
        {
            Ok(())
        }
        #[cfg(not(test))]
        {
            Err(std::io::Error::other(
                "reviewed device identity is unavailable",
            ))
        }
    }

    pub(super) fn mutation_ineligibility_reason(&self) -> Option<String> {
        self.revalidate_device_identity()
            .err()
            .map(|_| "the reviewed ADB executable or device identity changed".to_owned())
    }

    pub(super) fn observe_identity(&self) -> Result<OperationObligation, EngineError> {
        self.revalidate_device_identity().map_err(|_| {
            EngineError::review("the reviewed ADB executable or device identity changed")
        })?;
        OperationObligation::new(
            self.operation_id.clone(),
            self.reviewed_input_digest.clone(),
            self.target_identity_digest.clone(),
        )
        .map_err(EngineError::safety_state)
    }

    pub(super) fn revalidate_backup_preference(
        &self,
        state_root: &Path,
    ) -> Result<(), EngineError> {
        let current = super::recovery_originals::read_preference(state_root)
            .map_err(EngineError::recovery_original)?;
        if current != self.backup_preference {
            return Err(EngineError::review(
                "configuration backup preference changed after review",
            ));
        }
        Ok(())
    }

    pub(super) fn review_document(
        &self,
        _obligation: &OperationObligation,
    ) -> Result<Value, String> {
        Ok(json!({
            "operation": "configuration_apply",
            "operationId": self.operation_id,
            "planId": self.plan.id,
            "planDigest": self.plan_digest,
            "device": {
                "serial": self.device_serial,
                "sessionIdentityDigest": self.device_session_identity_digest,
            },
            "setupAuthorityDigest": self.authority_digest,
            "target": {
                "appId": "retroarch",
                "targetId": "config",
                "packageId": self.package_id,
                "androidUserId": self.android_user_id,
                "destination": self.destination,
                "stage": CONFIGURATION_WRITE_STAGE,
                "format": self.format.label(),
                "operation": self.operation,
                "baseRecipeId": self.base_recipe_id,
                "precondition": self.precondition,
                "backupMode": self.backup_mode,
                "backupPreferenceRevision": self.backup_preference.revision,
                "restoreOriginalOperationId": self.restore_original_operation_id,
            },
            "configuration": {
                "sha256": self.expected_sha256,
                "byteLength": self.expected_byte_length,
                "preview": self.preview,
            },
            "writers": self.review_writers,
        }))
    }

    fn capture_backup_failure_evidence(
        &self,
        failed_operation_id: &str,
        report: &Value,
    ) -> Option<ConfigurationBackupFailureEvidence> {
        if self.operation != "replace"
            || self.backup_mode != "verified"
            || !self.backup_preference.enabled
        {
            return None;
        }
        let (failure_code, failure_report_sha256) = verified_backup_failure_report_digest(
            report,
            failed_operation_id,
            &self.expected_sha256,
            self.expected_byte_length,
        )?;
        let source_kind = report["sourceKind"].as_str()?.to_owned();
        let artifact_source_kind = self
            .plan
            .steps
            .first()
            .and_then(crate::executor::retroarch_config_write_artifact_for_review)
            .and_then(|artifact| artifact["sourceIdentity"]["kind"].as_str())?;
        if source_kind != artifact_source_kind {
            return None;
        }
        Some(ConfigurationBackupFailureEvidence {
            failed_operation_id: failed_operation_id.to_owned(),
            failure_code,
            failure_report_sha256,
            source_kind,
            source_sha256: self.expected_sha256.clone(),
            source_byte_length: self.expected_byte_length,
            target_identity_digest: self.target_identity_digest.clone(),
            precondition_digest: digest_json(&self.precondition).ok()?,
            setup_authority_digest: self.authority_digest.clone(),
            device_session_identity_digest: self.device_session_identity_digest.clone(),
            plan_digest: self.plan_digest.clone(),
            backup_preference: self.backup_preference,
            restore_original_operation_id: self.restore_original_operation_id.clone(),
        })
    }

    pub(super) fn execute(
        mut self,
        obligation: &OperationObligation,
        cancellation: &super::CancellationToken,
        safety: &super::safety_state::SafetyState,
    ) -> (
        ExecutionResult,
        Option<ConfigurationWriteReadback>,
        Option<super::reviewed::TerminalObservation>,
        Option<String>,
        Option<ConfigurationBackupFailureEvidence>,
    ) {
        self.runner
            .set_configuration_backup_root(safety.root_path().to_path_buf());
        if self.revalidate_device_identity().is_err() {
            return (
                ExecutionResult::NotDispatched,
                None,
                Some(super::reviewed::TerminalObservation::ConfigurationNotDispatched),
                Some("configuration_device_identity_changed".to_owned()),
                None,
            );
        }
        let path = match safety.configuration_fence_path(obligation.operation_id()) {
            Ok(path) => path,
            Err(_) => {
                return (
                    ExecutionResult::NotDispatched,
                    None,
                    Some(super::reviewed::TerminalObservation::ConfigurationNotDispatched),
                    Some("configuration_fence_unavailable".to_owned()),
                    None,
                )
            }
        };
        let fence_record =
            initial_configuration_fence_record(obligation, &self.device_serial, &self.plan_digest);
        let binding = OperationFenceBinding {
            path,
            record: fence_record.clone(),
        };
        if crate::operation_fence::write_initial(&binding.path, &binding.record).is_err() {
            let no_dispatch = matches!(crate::operation_fence::read(&binding.path),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound)
                || reconcile_pre_dispatch_configuration_fence(&binding.path, &fence_record);
            return (
                if no_dispatch {
                    ExecutionResult::NotDispatched
                } else {
                    ExecutionResult::Unresolved
                },
                None,
                no_dispatch
                    .then_some(super::reviewed::TerminalObservation::ConfigurationNotDispatched),
                Some("configuration_fence_persistence_failed".to_owned()),
                None,
            );
        }
        let fence_path = binding.path.clone();
        let fence_identity = binding.record.clone();
        let crate::executor::ConfigurationRunResult {
            result,
            readback,
            step_started,
        } = self.runner.run(binding, &self.plan, cancellation);
        if !step_started
            && readback.is_none()
            && result.total_steps == 1
            && matches!((self.plan.steps.as_slice(), result.steps.as_slice()),
                ([step], [record]) if step.id == record.step_id)
            && reconcile_pre_dispatch_configuration_fence(&fence_path, &fence_identity)
        {
            let (terminal, diagnostic) = if result.cancelled {
                (
                    TerminalObservation::CancelledBeforeDispatch,
                    "configuration_cancelled_before_step_scheduling",
                )
            } else {
                (
                    TerminalObservation::ConfigurationNotDispatched,
                    "configuration_step_not_started",
                )
            };
            return (
                ExecutionResult::NotDispatched,
                None,
                Some(terminal),
                Some(diagnostic.to_owned()),
                None,
            );
        }
        let no_target_change = step_started
            && readback.is_none()
            && !result.success
            && crate::operation_fence::read(&fence_path).is_ok_and(|record| {
                configuration_fence_proves_no_target_change(
                    &record,
                    &fence_identity,
                    &ConfigurationFenceTargetExpectation {
                        operation: &self.operation,
                        destination: &self.destination,
                        package_id: &self.package_id,
                        android_user_id: self.android_user_id,
                        output_sha256: &self.expected_sha256,
                        precondition: &self.precondition,
                        backup_mode: &self.backup_mode,
                    },
                )
            });
        if no_target_change {
            let backup_failure = result
                .steps
                .first()
                .and_then(|record| record.outputs.get("configuration_create_report"))
                .and_then(|report| {
                    self.capture_backup_failure_evidence(obligation.operation_id(), &report.value)
                });
            return (
                ExecutionResult::NotDispatched,
                None,
                Some(super::reviewed::TerminalObservation::ConfigurationTargetUnchanged),
                Some("configuration_target_write_refused_without_change".to_owned()),
                backup_failure,
            );
        }
        let Some(readback) = readback.filter(|readback| {
            step_started
                && result.success
                && !result.cancelled
                && readback.operation == self.operation
                && readback.sha256 == self.expected_sha256
                && readback.byte_length == self.expected_byte_length
        }) else {
            return (
                ExecutionResult::Unresolved,
                None,
                None,
                Some("configuration_write_unresolved".to_owned()),
                None,
            );
        };
        (ExecutionResult::Settled, Some(readback), None, None, None)
    }

    pub(super) fn not_dispatched(
        self,
        _obligation: &OperationObligation,
    ) -> (
        ExecutionResult,
        Option<CompletionEvidence>,
        Option<String>,
        Option<ConfigurationBackupFailureEvidence>,
    ) {
        (
            ExecutionResult::NotDispatched,
            Some(CompletionEvidence::Terminal(
                TerminalObservation::CancelledBeforeDispatch,
            )),
            None,
            None,
        )
    }
}

/// Reviewed configuration fields that a persisted target must still match.
struct ConfigurationFenceTargetExpectation<'a> {
    operation: &'a str,
    destination: &'a str,
    package_id: &'a str,
    android_user_id: u32,
    output_sha256: &'a str,
    precondition: &'a Value,
    backup_mode: &'a str,
}

/// Accepts a terminal no-write fence only when its target and any recorded backup match the review.
fn configuration_fence_proves_no_target_change(
    record: &OperationFenceRecord,
    expected: &OperationFenceRecord,
    expected_target: &ConfigurationFenceTargetExpectation<'_>,
) -> bool {
    let backup_matches = match (record.backup.as_ref(), record.target.as_ref()) {
        (None, _) => true,
        (Some(backup), Some(target)) => {
            expected_target.operation == "replace"
                && expected_target.backup_mode == "verified"
                && target.operation == "replace"
                && backup.operation == target.operation
                && backup.device_handle == record.device_handle
                && backup.package_id == target.package_id
                && backup.target_path == target.target_path
                && expected_target
                    .precondition
                    .get("sha256")
                    .and_then(Value::as_str)
                    .is_some_and(|sha256| backup.sha256.as_str() == sha256)
                && expected_target
                    .precondition
                    .get("byteLength")
                    .and_then(Value::as_u64)
                    .is_some_and(|length| backup.length == length)
        }
        (Some(_), None) => false,
    };
    if !record.has_same_identity(expected)
        || record.plan_digest != expected.plan_digest
        || record.phase != OperationFencePhase::RemoteQuiescent
        || !record.host_cleanup_complete
        || !backup_matches
    {
        return false;
    }

    match (record.outcome, record.target.as_ref()) {
        (Some(crate::operation_fence::OperationFenceOutcome::NotDispatched), None) => true,
        (
            Some(
                crate::operation_fence::OperationFenceOutcome::NotDispatched
                | crate::operation_fence::OperationFenceOutcome::AbortedBeforeWrite,
            ),
            Some(target),
        ) => {
            target.operation == expected_target.operation
                && target.app_id == "retroarch"
                && target.target_id == "config"
                && target.package_id == expected_target.package_id
                && target.android_user_id == expected_target.android_user_id
                && target.target_path == expected_target.destination
                && target.source_sha256 == expected_target.output_sha256
                && target.original_file_precondition == *expected_target.precondition
                && target.backup_mode == expected_target.backup_mode
        }
        _ => false,
    }
}

fn json_output(exit_code: i32, value: Value) -> ProcessOutput {
    match serde_json::to_string(&value) {
        Ok(stdout) => ProcessOutput {
            exit_code,
            stdout: format!("{stdout}\n"),
            stderr: String::new(),
        },
        Err(_) => failure(1, "configuration result could not be encoded"),
    }
}

fn failure(exit_code: i32, message: &str) -> ProcessOutput {
    ProcessOutput {
        exit_code,
        stdout: String::new(),
        stderr: format!("{message}\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn derive_set_request(
        prepared: &crate::runtime_configuration::PreparedConfiguration,
        confirmation: &crate::runtime_configuration::CurrentProfileConfirmation,
        plan: ExecutionPlan,
        recipe_id: &str,
        property_id: &str,
        value: Value,
    ) -> Result<ApplyRequest, &'static str> {
        let catalog_sha256 = "a".repeat(64);
        derive_apply_request(
            ConfigurationApplyRequest {
                version: REQUEST_VERSION,
                writers: vec![WriterIntent {
                    recipe_id: recipe_id.to_owned(),
                    property_id: property_id.to_owned(),
                    operation: WriterIntentOperation::Set { value },
                }],
                restore_original_operation_id: None,
            },
            plan,
            prepared,
            confirmation,
            &catalog_sha256,
        )
    }

    fn add_missing_local_artifact(plan: &mut ExecutionPlan, path: &Path) {
        use crate::planner::{
            ExecutionArtifact, ExecutionArtifactSource, ExecutionInputValue, RuntimeValue,
        };
        let input_id = "other.recipe/apk_file".to_owned();
        plan.inputs.push(ExecutionInputValue {
            id: input_id.clone(),
            value: RuntimeValue {
                type_name: "file_path".to_owned(),
                value: json!(path),
                location: Some("host".to_owned()),
            },
        });
        plan.artifacts.push(ExecutionArtifact {
            id: "other.recipe/installer".to_owned(),
            type_name: "apk".to_owned(),
            source: ExecutionArtifactSource::LocalInput { input_id },
            cache: "none".to_owned(),
            app_provenance: None,
        });
        crate::planner::validate_execution_plan_local_input_bindings(plan).unwrap();
    }

    #[test]
    fn configuration_review_excludes_artifacts_of_removed_steps() {
        let (prepared, confirmation, mut plan) =
            crate::runtime_configuration::test_prepared_retroarch_apply_context();
        let temporary = tempfile::tempdir().unwrap();
        add_missing_local_artifact(&mut plan, &temporary.path().join("missing.apk"));
        let request = derive_apply_request(
            configuration_apply_cli_request_for("app.retroarch.provision"),
            plan,
            &prepared,
            &confirmation,
            &"a".repeat(64),
        )
        .unwrap();
        let frozen = crate::cli::parse_execution_plan_json(&request.plan).unwrap();
        assert!(frozen.artifacts.is_empty());
        assert!(
            crate::executor::retroarch_config_write_artifact_for_review(&frozen.steps[0]).is_some()
        );
    }

    #[test]
    fn request_derives_identity_target_and_path_from_admitted_recipe_and_app_definition() {
        let (prepared, confirmation, plan) =
            crate::runtime_configuration::test_prepared_retroarch_apply_context();
        let derived = derive_set_request(
            &prepared,
            &confirmation,
            plan,
            "app.retroarch.provision",
            "video_threaded",
            json!(true),
        )
        .expect("the admitted boolean property should be accepted");
        let writer = derived.writers.first().expect("one derived writer");
        let recipe = prepared
            .recipes
            .iter()
            .find(|recipe| recipe.id == "app.retroarch.provision")
            .expect("the selected Recipe is admitted");
        let exposure = recipe
            .config
            .as_ref()
            .expect("the Recipe exposes app configuration")
            .properties
            .get("video_threaded")
            .expect("the boolean property is exposed");
        let app = prepared
            .admitted_app_definitions
            .as_ref()
            .expect("App Definitions are admitted")
            .iter()
            .find(|app| app.id == "retroarch")
            .expect("the RetroArch App Definition is admitted");
        let configuration = app
            .configurations
            .get(&recipe.config.as_ref().unwrap().configuration)
            .expect("the exposed App Configuration is admitted");
        let property = configuration
            .managed_properties
            .get("video_threaded")
            .expect("the managed property is admitted");

        assert_eq!(writer.recipe_id, recipe.id);
        assert_eq!(writer.app_id, app.id);
        assert_eq!(writer.target_id, configuration.target);
        assert_eq!(
            writer.configuration_id,
            recipe.config.as_ref().unwrap().configuration
        );
        assert_eq!(writer.property_id, "video_threaded");
        assert_eq!(writer.path, property.path);
        assert_eq!(
            derived.required_paths.contains(&property.path),
            exposure.required
        );
        assert_eq!(
            writer.priority,
            super::super::configuration_document::WritePriority::User
        );
        assert!(
            matches!(&writer.operation, WriterOperation::Set { value } if value == &json!(true))
        );
    }

    #[test]
    fn required_property_status_is_derived_from_the_admitted_recipe_exposure() {
        let (mut prepared, confirmation, plan) =
            crate::runtime_configuration::test_prepared_retroarch_apply_context();
        let recipe = prepared
            .recipes
            .iter_mut()
            .find(|recipe| recipe.id == "app.retroarch.provision")
            .expect("the selected Recipe is admitted");
        recipe
            .config
            .as_mut()
            .expect("the Recipe exposes app configuration")
            .properties
            .get_mut("video_threaded")
            .expect("the boolean property is exposed")
            .required = true;

        let derived = derive_set_request(
            &prepared,
            &confirmation,
            plan,
            "app.retroarch.provision",
            "video_threaded",
            json!(true),
        )
        .expect("the admitted boolean property should be accepted");
        assert!(derived
            .required_paths
            .contains(&vec!["video_threaded".to_owned()]));
    }

    #[cfg(unix)]
    #[test]
    fn composition_checks_requiredness_after_writer_precedence() {
        use crate::planner::TargetDeviceBinding;

        let temporary = tempfile::tempdir().expect("temporary configuration test root");
        let mut plan = crate::runtime_configuration::test_generated_retroarch_config_plan();
        plan.target_device = Some(TargetDeviceBinding {
            serial: "configuration-fake-device".to_owned(),
            manufacturer: None,
            model: None,
            android_api_level: None,
        });
        crate::executor::update_retroarch_config_write_artifact_bytes(
            plan.steps.first_mut().expect("one config step"),
            b"video_threaded = true\n",
        )
        .expect("freeze a source with the required property");
        let frozen_plan = serde_json::to_value(&plan).expect("serialize frozen plan");
        let request = |writers| ApplyRequest {
            format: "key_value/v1".to_owned(),
            plan: frozen_plan.clone(),
            authority_digest: "test-authority".to_owned(),
            required_paths: vec![vec!["video_threaded".to_owned()]],
            writers,
            restore_original_operation_id: None,
        };
        let writer = |writer_order, priority, operation| WriterRequest {
            recipe_id: "app.retroarch.provision".to_owned(),
            app_id: "retroarch".to_owned(),
            target_id: "config".to_owned(),
            configuration_id: "retroarch-main".to_owned(),
            property_id: "video-threaded".to_owned(),
            path: vec!["video_threaded".to_owned()],
            priority,
            writer_order,
            sensitive: false,
            operation,
        };
        let missing = prepare_effect_with_identity(
            request(vec![
                writer(
                    0,
                    super::super::configuration_document::WritePriority::Model,
                    WriterOperation::Reset { value: json!(true) },
                ),
                writer(
                    1,
                    super::super::configuration_document::WritePriority::User,
                    WriterOperation::Clear,
                ),
            ]),
            PathBuf::from("test-only-adb"),
            None,
            Some(&temporary.path().join("required-clear-wins")),
        );
        assert!(matches!(
            missing,
            Err("composed configuration omits a required managed property")
        ));

        let restored = prepare_effect_with_identity(
            request(vec![
                writer(
                    0,
                    super::super::configuration_document::WritePriority::Model,
                    WriterOperation::Clear,
                ),
                writer(
                    1,
                    super::super::configuration_document::WritePriority::User,
                    WriterOperation::Reset { value: json!(true) },
                ),
            ]),
            PathBuf::from("test-only-adb"),
            None,
            Some(&temporary.path().join("required-reset-wins")),
        )
        .expect("the winning reset restores the required property");
        let artifact = restored
            .plan
            .steps
            .first()
            .expect("one frozen configuration step")
            .params
            .get("source")
            .and_then(|source| match source {
                crate::planner::ExecutionParamValue::Literal { value } => Some(value),
                _ => None,
            })
            .expect("frozen configuration artifact");
        let output = crate::executor::retroarch_config_write_artifact_bytes(artifact)
            .expect("read composed required property");
        assert_eq!(output, b"video_threaded = true\n");
    }

    #[cfg(unix)]
    #[test]
    fn required_key_value_paths_must_match_retroarch_syntax_at_apply_boundary() {
        use crate::planner::TargetDeviceBinding;

        let temporary = tempfile::tempdir().expect("temporary configuration test root");
        let mut plan = crate::runtime_configuration::test_generated_retroarch_config_plan();
        plan.target_device = Some(TargetDeviceBinding {
            serial: "configuration-fake-device".to_owned(),
            manufacturer: None,
            model: None,
            android_api_level: None,
        });
        crate::executor::update_retroarch_config_write_artifact_bytes(
            plan.steps.first_mut().expect("one config step"),
            b"video threaded = true\n",
        )
        .expect("freeze a source with the generic key");
        let request = ApplyRequest {
            format: "key_value/v1".to_owned(),
            plan: serde_json::to_value(&plan).expect("serialize frozen plan"),
            authority_digest: "test-authority".to_owned(),
            required_paths: vec![vec!["video threaded".to_owned()]],
            restore_original_operation_id: None,
            writers: vec![WriterRequest {
                recipe_id: "app.retroarch.provision".to_owned(),
                app_id: "retroarch".to_owned(),
                target_id: "config".to_owned(),
                configuration_id: "retroarch-main".to_owned(),
                property_id: "video-threaded".to_owned(),
                path: vec!["video_threaded".to_owned()],
                priority: super::super::configuration_document::WritePriority::User,
                writer_order: 0,
                sensitive: false,
                operation: WriterOperation::Set { value: json!(true) },
            }],
        };

        let result = prepare_effect_with_identity(
            request,
            PathBuf::from("test-only-adb"),
            None,
            Some(&temporary.path().join("unrepresentable-required-key")),
        );
        let error = match result {
            Ok(_) => panic!("unrepresentable required key must be rejected"),
            Err(error) => error,
        };
        assert_eq!(
            error,
            "required configuration path cannot be represented in key_value/v1"
        );
    }

    #[test]
    fn retroarch_apply_validates_only_winning_key_value_strings() {
        let plan = crate::runtime_configuration::test_generated_retroarch_config_plan();
        let recipe_id = "app.retroarch.provision".to_owned();
        let recipe_order = std::collections::HashMap::from([(recipe_id.clone(), 0)]);
        let make_writer = |property_id: &str,
                           priority: super::super::configuration_document::WritePriority,
                           writer_order: u32,
                           operation: WriterOperation| {
            WriterRequest {
                recipe_id: recipe_id.clone(),
                app_id: "retroarch".to_owned(),
                target_id: "config".to_owned(),
                configuration_id: "retroarch-main".to_owned(),
                property_id: property_id.to_owned(),
                path: vec!["video_threaded".to_owned()],
                priority,
                writer_order,
                sensitive: false,
                operation,
            }
        };

        let unsafe_value = json!(r#"quote" and backslash\ value"#);
        let normalized = normalize_writers(
            vec![
                make_writer(
                    "shadowed-reset",
                    super::super::configuration_document::WritePriority::Generic,
                    0,
                    WriterOperation::Reset {
                        value: unsafe_value.clone(),
                    },
                ),
                make_writer(
                    "winning-set",
                    super::super::configuration_document::WritePriority::User,
                    1,
                    WriterOperation::Set { value: json!(true) },
                ),
            ],
            &recipe_order,
            RequestFormat::KeyValueV1,
            &plan,
        )
        .unwrap();
        let writes = normalized
            .into_iter()
            .map(|writer| writer.write)
            .collect::<Vec<_>>();
        super::super::configuration_document::validate_retroarch_key_value_winning_values(&writes)
            .unwrap();
        assert_eq!(
            super::super::configuration_document::compose_document(
                super::super::configuration_document::ConfigurationFormat::KeyValueV1,
                b"video_threaded = false
",
                &writes,
            )
            .unwrap(),
            b"video_threaded = true
"
        );

        for value in [
            unsafe_value,
            json!(
                "control
value"
            ),
        ] {
            for operation in [
                WriterOperation::Set {
                    value: value.clone(),
                },
                WriterOperation::Reset {
                    value: value.clone(),
                },
            ] {
                let normalized = normalize_writers(
                    vec![make_writer(
                        "winning-value",
                        super::super::configuration_document::WritePriority::User,
                        0,
                        operation,
                    )],
                    &recipe_order,
                    RequestFormat::KeyValueV1,
                    &plan,
                )
                .unwrap();
                let writes = normalized
                    .into_iter()
                    .map(|writer| writer.write)
                    .collect::<Vec<_>>();
                assert!(matches!(
                    super::super::configuration_document::validate_retroarch_key_value_winning_values(
                        &writes
                    ),
                    Err(super::super::configuration_document::ComposeError::InvalidValue)
                ));
            }
        }
    }

    #[test]
    fn request_rejects_a_changed_retroarch_target_location_or_path() {
        let (mut prepared, confirmation, plan) =
            crate::runtime_configuration::test_prepared_retroarch_apply_context();
        {
            let app = prepared
                .admitted_app_definitions
                .as_mut()
                .expect("the current App Definitions are admitted")
                .iter_mut()
                .find(|app| app.id == "retroarch")
                .expect("RetroArch is admitted");
            app.targets
                .get_mut("config")
                .expect("the RetroArch config target is admitted")
                .location = crate::authored_models::AppTargetLocation::AppData;
        }
        let wrong_location = derive_set_request(
            &prepared,
            &confirmation,
            plan.clone(),
            "app.retroarch.provision",
            "video_threaded",
            json!(true),
        );
        assert_eq!(
            wrong_location.err(),
            Some("only RetroArch external_app_data/files/retroarch.cfg is supported")
        );

        {
            let app = prepared
                .admitted_app_definitions
                .as_mut()
                .expect("the current App Definitions are admitted")
                .iter_mut()
                .find(|app| app.id == "retroarch")
                .expect("RetroArch is admitted");
            let target = app
                .targets
                .get_mut("config")
                .expect("the RetroArch config target is admitted");
            target.location = crate::authored_models::AppTargetLocation::ExternalAppData;
            target.path = "files/other.cfg".to_owned();
        }
        let wrong_path = derive_set_request(
            &prepared,
            &confirmation,
            plan,
            "app.retroarch.provision",
            "video_threaded",
            json!(true),
        );
        assert_eq!(
            wrong_path.err(),
            Some("only RetroArch external_app_data/files/retroarch.cfg is supported")
        );
    }

    #[test]
    fn request_rejects_unselected_recipe_unexposed_property_and_wrong_value_type() {
        let (prepared, confirmation, plan) =
            crate::runtime_configuration::test_prepared_retroarch_apply_context();

        let unselected_recipe = derive_set_request(
            &prepared,
            &confirmation,
            plan.clone(),
            "app.retroarch.configure",
            "video_threaded",
            json!(true),
        );
        assert!(unselected_recipe.is_err());

        let unexposed_property = derive_set_request(
            &prepared,
            &confirmation,
            plan.clone(),
            "app.retroarch.provision",
            "not_exposed",
            json!(true),
        );
        assert!(unexposed_property.is_err());

        let wrong_type = derive_set_request(
            &prepared,
            &confirmation,
            plan,
            "app.retroarch.provision",
            "video_threaded",
            json!("true"),
        );
        assert_eq!(
            wrong_type.err(),
            Some("configuration writer value does not satisfy its App Definition")
        );
    }

    #[test]
    fn request_rejects_a_value_outside_the_admitted_numeric_range() {
        let (mut prepared, confirmation, plan) =
            crate::runtime_configuration::test_prepared_retroarch_apply_context();
        let recipe = prepared
            .recipes
            .iter()
            .find(|recipe| recipe.id == "app.retroarch.provision")
            .expect("the selected Recipe is admitted");
        let configuration_id = recipe
            .config
            .as_ref()
            .expect("the Recipe exposes app configuration")
            .configuration
            .clone();
        let app = prepared
            .admitted_app_definitions
            .as_mut()
            .expect("App Definitions are admitted")
            .iter_mut()
            .find(|app| app.id == "retroarch")
            .expect("the RetroArch App Definition is admitted");
        let property = app
            .configurations
            .get_mut(&configuration_id)
            .expect("the exposed App Configuration is admitted")
            .managed_properties
            .get_mut("video_threaded")
            .expect("the managed property is admitted");
        property.type_name = crate::authored_models::ConfigValueTypeV1::Integer;
        property.default = Some(json!(1));
        property.validators.minimum = Some(json!(1));
        property.validators.maximum = Some(json!(10));

        let outside_range = derive_set_request(
            &prepared,
            &confirmation,
            plan,
            "app.retroarch.provision",
            "video_threaded",
            json!(0),
        );
        assert_eq!(
            outside_range.err(),
            Some("configuration writer value does not satisfy its App Definition")
        );
    }

    #[test]
    fn request_reader_rejects_duplicate_keys_inside_nested_values() {
        let root = tempfile::tempdir().expect("temporary request directory");
        let path = root.path().join("request.json");
        let valid = r#"{"version":1,"writers":[{"recipeId":"app.retroarch.configure","propertyId":"video_threaded","operation":{"kind":"set","value":{"flag":true}}}]}"#;
        fs::write(&path, valid).unwrap();
        let request = read_request(&path).expect("valid Set request envelope");
        assert!(request_version_is_supported(&request));
        assert!(
            matches!(&request.writers[0].operation, WriterIntentOperation::Set { value } if value == &json!({"flag":true}))
        );

        let duplicate = valid.replace(r#""flag":true"#, r#""flag":false,"flag":true"#);
        assert!(serde_json::from_str::<ConfigurationApplyRequest>(&duplicate).is_ok());
        fs::write(&path, duplicate).unwrap();
        assert!(read_request(&path).is_err());
    }

    #[test]
    fn no_write_settlement_requires_matching_quiescent_fence_and_cleanup() {
        let destination = "/data/user/0/com.retroarch/files/retroarch.cfg";
        let precondition = json!({
            "status": "confirmed_absent",
            "targetPath": destination,
        });
        let expected = OperationFenceRecord {
            version: 1,
            operation_id: "config-no-write-test".to_owned(),
            runtime_generation: 1,
            attempt_sequence: 1,
            device_handle: "serial-test".to_owned(),
            plan_digest: "a".repeat(64),
            phase: OperationFencePhase::Dispatching,
            outcome: None,
            host_cleanup_complete: false,
            target: None,
            backup: None,
        };
        let target = crate::operation_fence::OperationFenceTarget {
            operation: "create".to_owned(),
            app_id: "retroarch".to_owned(),
            target_id: "config".to_owned(),
            package_id: "com.retroarch".to_owned(),
            android_user_id: 0,
            target_path: destination.to_owned(),
            source_sha256: "b".repeat(64),
            original_file_precondition: precondition.clone(),
            backup_mode: "disabled".to_owned(),
        };
        let terminal = OperationFenceRecord {
            phase: OperationFencePhase::RemoteQuiescent,
            outcome: Some(crate::operation_fence::OperationFenceOutcome::AbortedBeforeWrite),
            host_cleanup_complete: true,
            target: Some(target),
            ..expected.clone()
        };

        assert!(configuration_fence_proves_no_target_change(
            &terminal,
            &expected,
            &ConfigurationFenceTargetExpectation {
                operation: "create",
                destination,
                package_id: "com.retroarch",
                android_user_id: 0,
                output_sha256: &"b".repeat(64),
                precondition: &precondition,
                backup_mode: "disabled",
            },
        ));

        let mut partial = terminal.clone();
        partial.outcome = Some(crate::operation_fence::OperationFenceOutcome::PartialWriteTerminal);
        assert!(!configuration_fence_proves_no_target_change(
            &partial,
            &expected,
            &ConfigurationFenceTargetExpectation {
                operation: "create",
                destination,
                package_id: "com.retroarch",
                android_user_id: 0,
                output_sha256: &"b".repeat(64),
                precondition: &precondition,
                backup_mode: "disabled",
            },
        ));

        let mut cleanup_pending = terminal.clone();
        cleanup_pending.host_cleanup_complete = false;
        assert!(!configuration_fence_proves_no_target_change(
            &cleanup_pending,
            &expected,
            &ConfigurationFenceTargetExpectation {
                operation: "create",
                destination,
                package_id: "com.retroarch",
                android_user_id: 0,
                output_sha256: &"b".repeat(64),
                precondition: &precondition,
                backup_mode: "disabled",
            },
        ));
    }

    #[test]
    fn no_write_settlement_accepts_only_matching_recorded_backup() {
        let destination = "/data/user/0/com.retroarch/files/retroarch.cfg";
        let original = b"previous exact configuration";
        let original_sha256 = crate::runtime_configuration::sha256_hex(original);
        let precondition = json!({
            "status": "confirmed_existing",
            "targetPath": destination,
            "sha256": original_sha256,
            "byteLength": original.len(),
        });
        let expected = OperationFenceRecord {
            version: 1,
            operation_id: "config-no-write-backup-test".to_owned(),
            runtime_generation: 1,
            attempt_sequence: 1,
            device_handle: "serial-test".to_owned(),
            plan_digest: "a".repeat(64),
            phase: OperationFencePhase::Dispatching,
            outcome: None,
            host_cleanup_complete: false,
            target: None,
            backup: None,
        };
        let output_sha256 = "b".repeat(64);
        let target = crate::operation_fence::OperationFenceTarget {
            operation: "replace".to_owned(),
            app_id: "retroarch".to_owned(),
            target_id: "config".to_owned(),
            package_id: "com.retroarch".to_owned(),
            android_user_id: 0,
            target_path: destination.to_owned(),
            source_sha256: output_sha256.clone(),
            original_file_precondition: precondition.clone(),
            backup_mode: "verified".to_owned(),
        };
        let backup = crate::operation_fence::OperationFenceBackup {
            path: "/private/backups/config-no-write-backup-test/original.cfg".to_owned(),
            metadata_path: "/private/backups/config-no-write-backup-test/metadata.json".to_owned(),
            operation: "replace".to_owned(),
            device_handle: expected.device_handle.clone(),
            package_id: "com.retroarch".to_owned(),
            target_path: destination.to_owned(),
            captured_at_unix_ms: 1_800_000_000_000,
            sha256: original_sha256,
            length: original.len() as u64,
        };
        let terminal = OperationFenceRecord {
            phase: OperationFencePhase::RemoteQuiescent,
            outcome: Some(crate::operation_fence::OperationFenceOutcome::AbortedBeforeWrite),
            host_cleanup_complete: true,
            target: Some(target),
            backup: Some(backup),
            ..expected.clone()
        };
        let expectation = ConfigurationFenceTargetExpectation {
            operation: "replace",
            destination,
            package_id: "com.retroarch",
            android_user_id: 0,
            output_sha256: &output_sha256,
            precondition: &precondition,
            backup_mode: "verified",
        };

        assert!(configuration_fence_proves_no_target_change(
            &terminal,
            &expected,
            &expectation,
        ));

        let mut unresolved = terminal.clone();
        unresolved.phase = OperationFencePhase::Dispatching;
        unresolved.outcome = None;
        unresolved.host_cleanup_complete = false;
        assert!(!configuration_fence_proves_no_target_change(
            &unresolved,
            &expected,
            &expectation,
        ));

        let mut wrong_digest = terminal.clone();
        wrong_digest.backup.as_mut().unwrap().sha256 = "0".repeat(64);
        assert!(!configuration_fence_proves_no_target_change(
            &wrong_digest,
            &expected,
            &expectation,
        ));

        let mut wrong_length = terminal.clone();
        wrong_length.backup.as_mut().unwrap().length += 1;
        assert!(!configuration_fence_proves_no_target_change(
            &wrong_length,
            &expected,
            &expectation,
        ));

        let mut wrong_device = terminal.clone();
        wrong_device.backup.as_mut().unwrap().device_handle = "other-device".to_owned();
        assert!(!configuration_fence_proves_no_target_change(
            &wrong_device,
            &expected,
            &expectation,
        ));

        let mut wrong_package = terminal.clone();
        wrong_package.backup.as_mut().unwrap().package_id = "other.package".to_owned();
        assert!(!configuration_fence_proves_no_target_change(
            &wrong_package,
            &expected,
            &expectation,
        ));

        let mut wrong_target = terminal.clone();
        wrong_target.backup.as_mut().unwrap().target_path =
            "/data/user/0/com.retroarch/files/other.cfg".to_owned();
        assert!(!configuration_fence_proves_no_target_change(
            &wrong_target,
            &expected,
            &expectation,
        ));

        let mut wrong_operation = terminal.clone();
        wrong_operation.backup.as_mut().unwrap().operation = "create".to_owned();
        assert!(!configuration_fence_proves_no_target_change(
            &wrong_operation,
            &expected,
            &expectation,
        ));

        let mut targetless = terminal;
        targetless.target = None;
        assert!(!configuration_fence_proves_no_target_change(
            &targetless,
            &expected,
            &expectation,
        ));
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    #[test]
    fn non_sensitive_review_preview_exposes_exact_value_spans_from_fake_configuration() {
        use crate::planner::TargetDeviceBinding;

        const RECIPE_ID: &str = "app.retroarch.provision";

        let temporary = tempfile::tempdir().expect("temporary configuration test root");
        let mut plan = crate::runtime_configuration::test_generated_retroarch_config_plan();
        plan.target_device = Some(TargetDeviceBinding {
            serial: "configuration-fake-device".to_owned(),
            manufacturer: None,
            model: None,
            android_api_level: None,
        });
        let selected_input = plan
            .resolved_inputs
            .iter_mut()
            .find(|input| input.recipe_id == RECIPE_ID && input.input_id == "retroarch_cfg_source")
            .expect("frozen plan contains the selected configuration-source input");
        selected_input.sensitive = false;
        let value = selected_input
            .value
            .clone()
            .expect("selected input has a frozen value");
        let source_artifact = plan
            .steps
            .first()
            .expect("configuration plan has one step")
            .params
            .get("source")
            .and_then(|source| match source {
                crate::planner::ExecutionParamValue::Literal { value } => Some(value),
                _ => None,
            })
            .expect("configuration plan has a frozen source artifact");
        let source_bytes = crate::executor::retroarch_config_write_artifact_bytes(source_artifact)
            .expect("read exact base configuration bytes");
        let request = ApplyRequest {
            format: "key_value/v1".to_owned(),
            plan: serde_json::to_value(plan).expect("serialize frozen plan"),
            authority_digest: "test-authority".to_owned(),
            required_paths: Vec::new(),
            restore_original_operation_id: None,
            writers: vec![WriterRequest {
                recipe_id: RECIPE_ID.to_owned(),
                app_id: "retroarch".to_owned(),
                target_id: "config".to_owned(),
                configuration_id: "retroarch-main".to_owned(),
                property_id: "ManagedVideoSetting".to_owned(),
                path: vec!["video_threaded".to_owned()],
                priority: super::super::configuration_document::WritePriority::User,
                writer_order: 0,
                sensitive: false,
                operation: WriterOperation::Set { value },
            }],
        };
        let effect = prepare_effect_with_identity(
            request,
            PathBuf::from("test-only-adb"),
            None,
            Some(&temporary.path().join("configuration-sandbox")),
        )
        .expect("compose a reviewed non-sensitive property change");
        let output_bytes = crate::executor::retroarch_config_write_artifact_bytes(
            effect
                .plan
                .steps
                .first()
                .expect("one configuration step")
                .params
                .get("source")
                .and_then(|source| match source {
                    crate::planner::ExecutionParamValue::Literal { value } => Some(value),
                    _ => None,
                })
                .expect("frozen configuration artifact"),
        )
        .expect("read exact composed configuration bytes");
        assert!(output_bytes.starts_with(b"video_threaded = "));
        let mut engine = crate::engine::Engine::open_read_only();
        let review = engine
            .review_effect(crate::engine::reviewed::Effect::Configuration(Box::new(
                effect,
            )))
            .expect("Engine reviews exact composed configuration");
        let document = review.document();
        let preview = &document["configuration"]["preview"];
        let spans: Vec<Value> = serde_json::from_str(preview["text"].as_str().unwrap())
            .expect("preview contains structured source and output spans");
        let change = spans
            .iter()
            .find(|change| change["path"] == json!(["video_threaded"]))
            .expect("preview identifies the changed managed property");
        assert_eq!(change["sensitive"], false);
        let output_span = &change["output"];
        let start = output_span["startByte"].as_u64().unwrap() as usize;
        let end = output_span["endByte"].as_u64().unwrap() as usize;
        let output_text = output_span["text"].as_str().unwrap();
        assert_ne!(output_text, "[redacted]");
        assert_eq!(&output_bytes[start..end], output_text.as_bytes());
        if !change["source"].is_null() {
            let source_span = &change["source"];
            let start = source_span["startByte"].as_u64().unwrap() as usize;
            let end = source_span["endByte"].as_u64().unwrap() as usize;
            assert_eq!(
                &source_bytes[start..end],
                source_span["text"].as_str().unwrap().as_bytes()
            );
        }
        assert_eq!(preview["outputSha256"], document["configuration"]["sha256"]);
    }

    #[cfg(unix)]
    fn configuration_apply_cli_request() -> ConfigurationApplyRequest {
        configuration_apply_cli_request_for("app.retroarch.configure")
    }

    fn configuration_apply_cli_request_for(recipe_id: &str) -> ConfigurationApplyRequest {
        serde_json::from_value(json!({
            "version": 1,
            "writers": [{
                "recipeId": recipe_id,
                "propertyId": "video_threaded",
                "operation": {"kind": "set", "value": true}
            }]
        }))
        .expect("deserialize one exposed configuration property intent")
    }

    #[cfg(unix)]
    fn fake_verified_replace_effect() -> (tempfile::TempDir, ConfigurationApplyEffect) {
        let temporary = tempfile::tempdir().expect("temporary configuration test root");
        let effect = fake_verified_replace_effect_in(&temporary);
        (temporary, effect)
    }

    #[cfg(unix)]
    fn fake_verified_replace_effect_in(temporary: &tempfile::TempDir) -> ConfigurationApplyEffect {
        let mut effect = fake_configuration_effect_in(temporary);
        effect.operation = "replace".to_owned();
        effect.backup_mode = "verified".to_owned();
        effect.backup_preference = BackupPreference {
            enabled: true,
            revision: 7,
        };
        let step = effect
            .plan
            .steps
            .first_mut()
            .expect("one configuration step");
        let crate::planner::ExecutionParamValue::Literal { value } =
            step.params.get_mut("source").expect("configuration source")
        else {
            panic!("configuration source should be a literal artifact");
        };
        value["operation"] = Value::String("replace".to_owned());
        value["backupMode"] = Value::String("verified".to_owned());
        value["backupWaiverDigest"] = Value::Null;
        effect.plan_digest = crate::plan_digest::execution_plan_digest(&effect.plan)
            .expect("digest the exact replacement plan");
        effect
    }

    #[cfg(unix)]
    fn fake_backup_failure_report(
        effect: &ConfigurationApplyEffect,
        operation_id: &str,
        outcome: &str,
    ) -> Value {
        let artifact = crate::executor::retroarch_config_write_artifact_for_review(
            effect.plan.steps.first().expect("one configuration step"),
        )
        .expect("frozen configuration artifact");
        json!({
            "schemaVersion": 1,
            "operationId": operation_id,
            "operation": "replace",
            "outcome": outcome,
            "sourceKind": artifact["sourceIdentity"]["kind"],
            "sha256": effect.expected_sha256,
            "byteLength": effect.expected_byte_length,
            "target": { "appId": "retroarch", "targetId": "config" },
            "mayHaveChanged": false,
            "verified": false,
            "appliedToDevice": false,
            "backupMode": "verified",
            "backupStatus": "failed",
            "backupWaiverDigest": Value::Null,
        })
    }

    #[cfg(unix)]
    #[test]
    fn backup_failure_evidence_accepts_only_exact_unchanged_target_reports() {
        let (temporary, effect) = fake_verified_replace_effect();
        let operation_id = "config-failed-operation";
        let backup = crate::configuration_backups::ConfigurationBackup {
            path: temporary.path().join("original.cfg"),
            metadata_path: temporary.path().join("metadata.v2.json"),
            operation_id: operation_id.to_owned(),
            sha256: "d".repeat(64),
            length: 12,
            captured_at_unix_ms: 1_800_000_000_000,
        };
        let artifact = crate::executor::retroarch_config_write_artifact_for_review(
            effect.plan.steps.first().expect("one configuration step"),
        )
        .expect("frozen configuration artifact");
        for outcome in [
            "backup_storage_unavailable",
            "backup_failed",
            "backup_verification_failed",
            "backup_fence_persistence_failed",
        ] {
            let report = if outcome == "backup_fence_persistence_failed" {
                crate::executor::configuration_backup_fence_persistence_failure_report(
                    artifact, "device", &backup,
                )
            } else {
                fake_backup_failure_report(&effect, operation_id, outcome)
            };
            assert_eq!(report["mayHaveChanged"], false);
            let evidence = effect
                .capture_backup_failure_evidence(operation_id, &report)
                .expect("an allowed no-change backup failure has evidence");
            assert_eq!(evidence.failed_operation_id, operation_id);
            assert_eq!(evidence.failure_code, outcome);
            assert_eq!(evidence.source_sha256, effect.expected_sha256);
            assert_eq!(evidence.source_byte_length, effect.expected_byte_length);
            assert_eq!(evidence.backup_preference, effect.backup_preference);
            assert_eq!(evidence.failure_report_sha256.len(), 64);
        }

        let report = fake_backup_failure_report(&effect, operation_id, "backup_failed");
        let mut rejected = Vec::new();
        let mut changed = report.clone();
        changed["operationId"] = json!("different-operation");
        rejected.push(changed);
        let mut changed = report.clone();
        changed["sha256"] = json!("00".repeat(32));
        rejected.push(changed);
        let mut changed = report.clone();
        changed["byteLength"] = json!(effect.expected_byte_length + 1);
        rejected.push(changed);
        let mut changed = report.clone();
        changed["backupMode"] = json!("disabled");
        rejected.push(changed);
        let mut changed = report.clone();
        changed["backupWaiverDigest"] = json!("11".repeat(32));
        rejected.push(changed);
        let mut changed = report.clone();
        changed["mayHaveChanged"] = json!(true);
        rejected.push(changed);
        let mut changed = report.clone();
        changed["verified"] = json!(true);
        rejected.push(changed);
        let mut changed = report.clone();
        changed["target"]["targetId"] = json!("other");
        rejected.push(changed);
        let mut changed = report;
        changed["outcome"] = json!("configuration_target_write_refused_without_change");
        rejected.push(changed);

        assert!(rejected.into_iter().all(|report| {
            effect
                .capture_backup_failure_evidence(operation_id, &report)
                .is_none()
        }));
    }

    #[cfg(unix)]
    #[test]
    fn backup_failure_waiver_rebinds_once_to_the_exact_source_target_and_preference() {
        let (temporary, failed_effect) = fake_verified_replace_effect();
        let failed_operation_id = "config-failed-operation";
        let report =
            fake_backup_failure_report(&failed_effect, failed_operation_id, "backup_failed");
        let evidence = failed_effect
            .capture_backup_failure_evidence(failed_operation_id, &report)
            .expect("failure evidence binds to the first reviewed operation");
        let mut fresh_effect = fake_verified_replace_effect_in(&temporary);
        assert_ne!(fresh_effect.operation_id, failed_operation_id);
        let prior_plan_digest = fresh_effect.plan_digest.clone();
        fresh_effect
            .apply_backup_failure_waiver(evidence, &"ab".repeat(32))
            .expect("matching fresh operation may present a one-time waiver review");

        let artifact = crate::executor::retroarch_config_write_artifact_for_review(
            fresh_effect
                .plan
                .steps
                .first()
                .expect("one configuration step"),
        )
        .expect("waived configuration artifact");
        assert_eq!(fresh_effect.backup_mode, "waived");
        assert_eq!(artifact["backupMode"], "waived");
        assert!(artifact["backupWaiverDigest"]
            .as_str()
            .is_some_and(is_lowercase_sha256));
        assert_ne!(fresh_effect.plan_digest, prior_plan_digest);
        let waiver = &fresh_effect.preview["backupFailureWaiver"];
        assert_eq!(waiver["failedOperationId"], failed_operation_id);
        assert_eq!(waiver["sourceSha256"], fresh_effect.expected_sha256);
        assert_eq!(
            waiver["sourceByteLength"],
            fresh_effect.expected_byte_length
        );
        assert_eq!(waiver["backupPreferenceRevision"], 7);
        assert_eq!(waiver["mode"], "waived_for_this_write");
        assert_eq!(waiver["failureCode"], "backup_failed");
    }

    #[cfg(unix)]
    #[test]
    fn backup_failure_waiver_rejects_changed_source_target_or_preference() {
        let (temporary, failed_effect) = fake_verified_replace_effect();
        let failed_operation_id = "config-failed-operation";
        let report =
            fake_backup_failure_report(&failed_effect, failed_operation_id, "backup_failed");
        let make_evidence = || {
            failed_effect
                .capture_backup_failure_evidence(failed_operation_id, &report)
                .expect("exact failure report")
        };

        let mut changed_source = fake_verified_replace_effect_in(&temporary);
        changed_source.expected_sha256 = "00".repeat(32);
        assert!(changed_source
            .apply_backup_failure_waiver(make_evidence(), &"cd".repeat(32))
            .is_err());

        let mut changed_target = fake_verified_replace_effect_in(&temporary);
        changed_target.target_identity_digest = "00".repeat(32);
        assert!(changed_target
            .apply_backup_failure_waiver(make_evidence(), &"cd".repeat(32))
            .is_err());

        let mut changed_preference = fake_verified_replace_effect_in(&temporary);
        changed_preference.backup_preference.revision += 1;
        assert!(changed_preference
            .apply_backup_failure_waiver(make_evidence(), &"cd".repeat(32))
            .is_err());

        let mut reused_operation = fake_verified_replace_effect_in(&temporary);
        reused_operation.operation_id = failed_operation_id.to_owned();
        assert!(reused_operation
            .apply_backup_failure_waiver(make_evidence(), &"cd".repeat(32))
            .is_err());
    }

    #[cfg(unix)]
    fn run_backup_failure_waiver_confirmation_flow(
        accept_waiver: bool,
        stale_after_waiver_confirmation: bool,
    ) -> (crate::ProcessOutput, usize, usize, usize, Vec<String>) {
        let (temporary, effect) = fake_verified_replace_effect();
        let failed_operation_id = effect.operation_id.clone();
        let failure_report =
            fake_backup_failure_report(&effect, &failed_operation_id, "backup_storage_unavailable");
        let mut failure_evidence = Some(
            effect
                .capture_backup_failure_evidence(&failed_operation_id, &failure_report)
                .expect("the synthetic report matches an unchanged-target backup failure"),
        );
        let options = ApplyOptions {
            request_path: PathBuf::from("request.json"),
            catalog_root: temporary.path().to_path_buf(),
            configuration_root: None,
            saved_reference: "saved-test-setup".to_owned(),
            serial: "configuration-fake-device".to_owned(),
            adb_path: PathBuf::from("fake-adb"),
            review_only: false,
            approved_digest: None,
        };
        let mut revalidation_calls = 0;
        let mut confirmation_calls = 0;
        let mut admission_calls = 0;
        let mut review_digests = Vec::new();
        let mut engine = crate::engine::Engine::open_read_only();
        let output = review_and_apply_with_hooks(
            &mut engine,
            effect,
            &options,
            || {
                revalidation_calls += 1;
                if stale_after_waiver_confirmation && revalidation_calls == 4 {
                    Err("setup changed after waiver confirmation".to_owned())
                } else {
                    Ok(())
                }
            },
            (
                |review, approved_digest| {
                    confirmation_calls += 1;
                    assert_eq!(approved_digest, None);
                    review_digests.push(review.digest().to_owned());
                    if confirmation_calls == 2 && !accept_waiver {
                        return Err(());
                    }
                    let digest = review.digest().to_owned();
                    super::super::rom::confirm_configuration_review(review, Some(&digest))
                        .map_err(|_| ())
                },
                |_engine, evidence, failed_review_digest| {
                    let mut waiver_effect = fake_verified_replace_effect_in(&temporary);
                    waiver_effect
                        .apply_backup_failure_waiver(evidence, failed_review_digest)
                        .map_err(|_| "backup failure evidence must match the fresh effect")?;
                    Ok(waiver_effect)
                },
            ),
            |engine, review| engine.consent_to(review),
            |_engine, _consent| -> Result<super::super::reviewed::FinishedOperation, String> {
                admission_calls += 1;
                if admission_calls == 1 {
                    Ok(
                        super::super::reviewed::FinishedOperation::test_backup_failure(
                            &failed_operation_id,
                            failure_evidence
                                .take()
                                .expect("the first admission supplies failure evidence once"),
                        ),
                    )
                } else {
                    Err("test stops at the second admission boundary".to_owned())
                }
            },
        );

        (
            output,
            revalidation_calls,
            confirmation_calls,
            admission_calls,
            review_digests,
        )
    }

    #[cfg(unix)]
    #[test]
    fn backup_failure_waiver_requires_fresh_confirmation_and_current_setup() {
        let (
            accepted,
            accepted_revalidations,
            accepted_confirmations,
            accepted_admissions,
            digests,
        ) = run_backup_failure_waiver_confirmation_flow(true, false);
        assert_eq!(accepted.exit_code, 1);
        assert!(accepted
            .stderr
            .contains("configuration backup waiver operation could not be admitted or settled"));
        assert_eq!(accepted_revalidations, 4);
        assert_eq!(accepted_confirmations, 2);
        assert_eq!(accepted_admissions, 2);
        assert_eq!(digests.len(), 2);
        assert_ne!(digests[0], digests[1]);

        let (declined, _, declined_confirmations, declined_admissions, _) =
            run_backup_failure_waiver_confirmation_flow(false, false);
        assert_eq!(declined.exit_code, 2);
        assert_eq!(declined_confirmations, 2);
        assert_eq!(declined_admissions, 1);

        let (stale, stale_revalidations, stale_confirmations, stale_admissions, _) =
            run_backup_failure_waiver_confirmation_flow(true, true);
        assert_eq!(stale.exit_code, 1);
        assert!(stale
            .stderr
            .contains("configuration setup changed after backup waiver consent"));
        assert_eq!(stale_revalidations, 4);
        assert_eq!(stale_confirmations, 2);
        assert_eq!(stale_admissions, 1);
    }

    #[cfg(unix)]
    fn fake_configuration_effect() -> (tempfile::TempDir, ConfigurationApplyEffect) {
        let temporary = tempfile::tempdir().expect("temporary configuration test root");
        let effect = fake_configuration_effect_in(&temporary);
        (temporary, effect)
    }

    #[cfg(unix)]
    fn fake_configuration_effect_with_preference(
        backup_preference: BackupPreference,
    ) -> (tempfile::TempDir, ConfigurationApplyEffect) {
        let temporary = tempfile::tempdir().expect("temporary configuration test root");
        let effect = fake_configuration_effect_in_with_preference(&temporary, backup_preference);
        (temporary, effect)
    }

    #[cfg(unix)]
    fn fake_configuration_effect_in(temporary: &tempfile::TempDir) -> ConfigurationApplyEffect {
        fake_configuration_effect_in_with_preference(
            temporary,
            BackupPreference {
                enabled: false,
                revision: 0,
            },
        )
    }

    #[cfg(unix)]
    fn fake_configuration_effect_in_with_preference(
        temporary: &tempfile::TempDir,
        backup_preference: BackupPreference,
    ) -> ConfigurationApplyEffect {
        use crate::planner::TargetDeviceBinding;

        let mut plan = crate::runtime_configuration::test_generated_retroarch_config_plan();
        plan.target_device = Some(TargetDeviceBinding {
            serial: "configuration-fake-device".to_owned(),
            manufacturer: None,
            model: None,
            android_api_level: None,
        });
        let request = ApplyRequest {
            format: "key_value/v1".to_owned(),
            plan: serde_json::to_value(plan).expect("serialize frozen plan"),
            authority_digest: "test-authority".to_owned(),
            required_paths: Vec::new(),
            restore_original_operation_id: None,
            writers: vec![WriterRequest {
                recipe_id: "app.retroarch.provision".to_owned(),
                app_id: "retroarch".to_owned(),
                target_id: "config".to_owned(),
                configuration_id: "retroarch-main".to_owned(),
                property_id: "video-threaded".to_owned(),
                path: vec!["video_threaded".to_owned()],
                priority: super::super::configuration_document::WritePriority::User,
                writer_order: 0,
                sensitive: false,
                operation: WriterOperation::Set { value: json!(true) },
            }],
        };
        let sandbox_root = temporary.path().join("configuration-sandbox");
        prepare_effect_with_preference(
            request,
            PathBuf::from("test-only-adb"),
            None,
            Some(&sandbox_root),
            backup_preference,
        )
        .expect("prepare fake configuration target")
    }

    fn fake_root_probe_for_route(
        adb_path: &str,
        serial: &str,
        route: crate::planner::RootShellRoute,
    ) -> crate::executor::adb::RootProbeEvidence {
        let mut executor = crate::executor::adb::FakeAdbCommandExecutor::default();
        match route {
            crate::planner::RootShellRoute::SuCommand => {
                executor.push_completed(0, "uid=0(root) gid=0(root) context=u:r:su:s0\n", "")
            }
            crate::planner::RootShellRoute::SuZero => {
                executor.push_completed(1, "", "su: invalid uid/gid '-c'\n");
                executor.push_completed(0, "uid=0(root) gid=0(root) context=u:r:su:s0\n", "");
            }
        }
        let evidence = crate::executor::adb::probe_root_with_route(&mut executor, adb_path, serial);
        assert_eq!(
            evidence.outcome,
            crate::executor::adb::RootProbeOutcome::Granted
        );
        assert_eq!(evidence.route, Some(route));
        assert!(executor.calls().iter().all(|argv| {
            argv.first().map(String::as_str) == Some(adb_path)
                && argv.windows(2).any(|pair| pair == ["-s", serial])
        }));
        evidence
    }

    #[cfg(unix)]
    fn fake_app_process_probe<'a>(
        mut running_states: std::collections::VecDeque<bool>,
        calls: &'a std::cell::Cell<usize>,
        expected_serial: &'a str,
    ) -> impl FnMut(&str, &str, u32, &crate::planner::TargetDeviceBinding) -> Result<bool, String> + 'a
    {
        move |adb_path, package_id, android_user_id, target| {
            assert_eq!(adb_path, "fake-adb");
            assert_eq!(target.serial, expected_serial);
            assert!(package_id.starts_with("com.retroarch"));
            assert_eq!(android_user_id, 0);
            calls.set(calls.get() + 1);
            let running = running_states
                .pop_front()
                .expect("each app-process check has a scripted fake ADB response");
            let mut executor = crate::executor::adb::FakeAdbCommandExecutor::default();
            executor.push_completed(0, &format!("package:{package_id} uid:10123\n"), "");
            let processes = if running {
                format!("UID PID NAME\n10123 42 {package_id}\n")
            } else {
                "UID PID NAME\n10123 43 com.android.systemui\n".to_owned()
            };
            executor.push_completed(0, &processes, "");
            let mut device = crate::executor::adb::RealAdbDevice::with_executor(
                adb_path,
                Some(target.serial.as_str()),
                executor,
            );
            let result = device.app_process_running_for_user(package_id, android_user_id);
            let commands = device.command_executor().calls();
            assert_eq!(commands.len(), 2);
            assert!(commands.iter().all(|argv| {
                argv.first().map(String::as_str) == Some(adb_path)
                    && argv.get(1).map(String::as_str) == Some("-s")
                    && argv.get(2).map(String::as_str) == Some(target.serial.as_str())
            }));
            result
        }
    }

    fn apply_test_options(
        prepared: &crate::runtime_configuration::PreparedConfiguration,
        confirmation: &crate::runtime_configuration::CurrentProfileConfirmation,
        review_only: bool,
        approved_digest: Option<String>,
    ) -> ApplyOptions {
        ApplyOptions {
            request_path: PathBuf::from("request.json"),
            catalog_root: prepared.catalog.root().to_path_buf(),
            configuration_root: None,
            saved_reference: "saved-test-setup".to_owned(),
            serial: confirmation
                .facts
                .serial
                .clone()
                .expect("confirmed setup has a selected serial"),
            adb_path: PathBuf::from("fake-adb"),
            review_only,
            approved_digest,
        }
    }

    #[cfg(unix)]
    #[test]
    fn configuration_apply_cli_reconstructs_review_and_blocks_route_change_after_consent() {
        let (prepared, confirmation, _) =
            crate::runtime_configuration::test_prepared_retroarch_configure_apply_context();
        let selected_serial = confirmation.facts.serial.as_deref().unwrap();
        let catalog_sha256 = hex::encode(
            crate::catalog_source::capture_saved_setup_catalog(prepared.catalog.root())
                .expect("capture current catalog for the prepared setup")
                .content_sha256(),
        );
        let sandbox = tempfile::TempDir::new().expect("create isolated fake adapter root");
        let sandbox_root = sandbox.path().to_path_buf();
        let review_options = apply_test_options(&prepared, &confirmation, true, None);
        let mut review_routes = std::collections::VecDeque::from([
            crate::planner::RootShellRoute::SuCommand,
            crate::planner::RootShellRoute::SuCommand,
        ]);
        let review_probe_count = std::cell::Cell::new(0);
        let review_probe = |adb_path: &str, serial: &str| {
            review_probe_count.set(review_probe_count.get() + 1);
            fake_root_probe_for_route(
                adb_path,
                serial,
                review_routes
                    .pop_front()
                    .expect("review-only path probes only the current selected route twice"),
            )
        };
        let review_revalidations = std::cell::Cell::new(0);
        let review_revalidate = || {
            review_revalidations.set(review_revalidations.get() + 1);
            Ok(())
        };
        let review_process_calls = std::cell::Cell::new(0);
        let review_process_probe = fake_app_process_probe(
            std::collections::VecDeque::from([false, false]),
            &review_process_calls,
            selected_serial,
        );
        let review_engine = &mut crate::engine::Engine::open_read_only();
        let review_output = super::super::setup_session::run_prepared_configuration_apply_with(
            review_engine,
            configuration_apply_cli_request(),
            &prepared,
            &confirmation,
            confirmation.facts.serial.as_deref(),
            selected_serial,
            &catalog_sha256,
            &review_options,
            BackupPreference {
                enabled: false,
                revision: 0,
            },
            review_probe,
            review_revalidate,
            review_process_probe,
            |request,
             plan,
             prepared,
             confirmation,
             catalog_sha256,
             adb_path,
             _backup_preference| {
                let derived =
                    derive_apply_request(request, plan, prepared, confirmation, catalog_sha256)?;
                prepare_effect_with_identity(derived, adb_path, None, Some(&sandbox_root))
            },
            |_, _| Err("review-only must not request consent"),
            |_, _| Err("review-only must not admit an operation"),
        );
        assert_eq!(review_output.exit_code, 0, "{}", review_output.stderr);
        let review: Value = serde_json::from_str(&review_output.stdout)
            .expect("parse the production review response");
        assert_eq!(review["status"], "review_ready");
        let digest = review["reviewDigest"]
            .as_str()
            .expect("review includes the semantic digest")
            .to_owned();
        assert_eq!(review_probe_count.get(), 2);
        assert_eq!(review_process_calls.get(), 2);
        assert_eq!(review_revalidations.get(), 6);

        let (prepared, confirmation, _) =
            crate::runtime_configuration::test_prepared_retroarch_configure_apply_context();
        let selected_serial = confirmation.facts.serial.as_deref().unwrap();
        let catalog_sha256 = hex::encode(
            crate::catalog_source::capture_saved_setup_catalog(prepared.catalog.root())
                .expect("capture current catalog for the newly prepared setup")
                .content_sha256(),
        );
        let approval_options =
            apply_test_options(&prepared, &confirmation, false, Some(digest.clone()));
        let mut approval_routes = std::collections::VecDeque::from([
            crate::planner::RootShellRoute::SuCommand,
            crate::planner::RootShellRoute::SuZero,
        ]);
        let approval_probe_count = std::cell::Cell::new(0);
        let approval_probe = |adb_path: &str, serial: &str| {
            approval_probe_count.set(approval_probe_count.get() + 1);
            fake_root_probe_for_route(
                adb_path,
                serial,
                approval_routes
                    .pop_front()
                    .expect("approval path stops after the route changes"),
            )
        };
        let consented = std::cell::Cell::new(false);
        let setup_revalidations = std::cell::Cell::new(0);
        let revalidate = || {
            setup_revalidations.set(setup_revalidations.get() + 1);
            if setup_revalidations.get() > 3 {
                assert!(
                    consented.get(),
                    "route revalidation must follow Engine consent"
                );
            }
            Ok(())
        };
        let approval_process_calls = std::cell::Cell::new(0);
        let approval_process_probe = fake_app_process_probe(
            std::collections::VecDeque::from([false]),
            &approval_process_calls,
            selected_serial,
        );
        let admission_calls = std::cell::Cell::new(0);
        let approval_engine = &mut crate::engine::Engine::open_read_only();
        let approval_output = super::super::setup_session::run_prepared_configuration_apply_with(
            approval_engine,
            configuration_apply_cli_request(),
            &prepared,
            &confirmation,
            confirmation.facts.serial.as_deref(),
            selected_serial,
            &catalog_sha256,
            &approval_options,
            BackupPreference {
                enabled: false,
                revision: 0,
            },
            approval_probe,
            revalidate,
            approval_process_probe,
            |request,
             plan,
             prepared,
             confirmation,
             catalog_sha256,
             adb_path,
             _backup_preference| {
                let derived =
                    derive_apply_request(request, plan, prepared, confirmation, catalog_sha256)?;
                prepare_effect_with_identity(derived, adb_path, None, Some(&sandbox_root))
            },
            |engine, review| {
                let consent = engine.consent_to(review)?;
                consented.set(true);
                Ok::<_, crate::engine::EngineError>(consent)
            },
            |_, _| {
                admission_calls.set(admission_calls.get() + 1);
                Err("route change must stop before admission")
            },
        );
        assert_eq!(approval_output.exit_code, 1);
        assert!(approval_output
            .stderr
            .contains("configuration setup changed after consent"));
        assert!(consented.get());
        assert_eq!(approval_probe_count.get(), 2);
        assert_eq!(approval_process_calls.get(), 1);
        assert_eq!(setup_revalidations.get(), 5);
        assert_eq!(admission_calls.get(), 0);

        let (prepared, confirmation, _) =
            crate::runtime_configuration::test_prepared_retroarch_configure_apply_context();
        let selected_serial = confirmation.facts.serial.as_deref().unwrap();
        let catalog_sha256 = hex::encode(
            crate::catalog_source::capture_saved_setup_catalog(prepared.catalog.root())
                .expect("capture current catalog for the prepared setup")
                .content_sha256(),
        );
        let app_running_options = apply_test_options(&prepared, &confirmation, false, Some(digest));
        let mut app_running_routes = std::collections::VecDeque::from([
            crate::planner::RootShellRoute::SuCommand,
            crate::planner::RootShellRoute::SuCommand,
        ]);
        let app_running_probe_count = std::cell::Cell::new(0);
        let app_running_probe = |adb_path: &str, serial: &str| {
            app_running_probe_count.set(app_running_probe_count.get() + 1);
            fake_root_probe_for_route(
                adb_path,
                serial,
                app_running_routes
                    .pop_front()
                    .expect("approval path probes the selected root route twice"),
            )
        };
        let app_process_calls = std::cell::Cell::new(0);
        let app_process_probe = fake_app_process_probe(
            std::collections::VecDeque::from([false, true]),
            &app_process_calls,
            selected_serial,
        );
        let consented = std::cell::Cell::new(false);
        let setup_revalidations = std::cell::Cell::new(0);
        let revalidate = || {
            setup_revalidations.set(setup_revalidations.get() + 1);
            if setup_revalidations.get() > 3 {
                assert!(consented.get(), "post-review checks must follow consent");
            }
            Ok(())
        };
        let admission_calls = std::cell::Cell::new(0);
        let app_running_engine = &mut crate::engine::Engine::open_read_only();
        let app_running_output = super::super::setup_session::run_prepared_configuration_apply_with(
            app_running_engine,
            configuration_apply_cli_request(),
            &prepared,
            &confirmation,
            confirmation.facts.serial.as_deref(),
            selected_serial,
            &catalog_sha256,
            &app_running_options,
            BackupPreference {
                enabled: false,
                revision: 0,
            },
            app_running_probe,
            revalidate,
            app_process_probe,
            |request,
             plan,
             prepared,
             confirmation,
             catalog_sha256,
             adb_path,
             _backup_preference| {
                let derived =
                    derive_apply_request(request, plan, prepared, confirmation, catalog_sha256)?;
                prepare_effect_with_identity(derived, adb_path, None, Some(&sandbox_root))
            },
            |engine, review| {
                let consent = engine.consent_to(review)?;
                consented.set(true);
                Ok::<_, crate::engine::EngineError>(consent)
            },
            |_, _| {
                admission_calls.set(admission_calls.get() + 1);
                Err("running app must stop before admission")
            },
        );
        assert_eq!(app_running_output.exit_code, 1);
        assert!(
            app_running_output
                .stderr
                .contains("configuration_apply_app_running"),
            "{}",
            app_running_output.stderr
        );
        assert!(consented.get());
        assert_eq!(app_running_probe_count.get(), 2);
        assert_eq!(app_process_calls.get(), 2);
        assert_eq!(setup_revalidations.get(), 6);
        assert_eq!(admission_calls.get(), 0);
    }

    #[test]
    fn configuration_apply_refuses_unverified_provisioning_prerequisites() {
        let (prepared, confirmation, _) =
            crate::runtime_configuration::test_prepared_retroarch_apply_context();
        let provision_recipe = prepared
            .recipes
            .iter()
            .find(|recipe| recipe.id == "app.retroarch.provision")
            .expect("prepared setup contains the provision Recipe");
        let config_step = provision_recipe
            .steps
            .iter()
            .find(|step| step.id == "seed_retroarch_cfg")
            .expect("provision Recipe contains the selected config action");
        assert!(
            config_step
                .dependencies
                .iter()
                .any(|dependency| dependency.ends_with("stop_retroarch_after_permissions")),
            "{:?}",
            config_step.dependencies
        );
        let selected_serial = confirmation.facts.serial.as_deref().unwrap();
        let catalog_sha256 = hex::encode(
            crate::catalog_source::capture_saved_setup_catalog(prepared.catalog.root())
                .expect("capture current catalog for the prepared setup")
                .content_sha256(),
        );
        let options = apply_test_options(&prepared, &confirmation, true, None);
        let root_probe_calls = std::cell::Cell::new(0);
        let root_probe = |adb_path: &str, serial: &str| {
            root_probe_calls.set(root_probe_calls.get() + 1);
            fake_root_probe_for_route(adb_path, serial, crate::planner::RootShellRoute::SuCommand)
        };
        let setup_revalidations = std::cell::Cell::new(0);
        let revalidate = || {
            setup_revalidations.set(setup_revalidations.get() + 1);
            Ok(())
        };
        let process_probe_calls = std::cell::Cell::new(0);
        let process_probe = |_: &str,
                             _: &str,
                             _: u32,
                             _: &crate::planner::TargetDeviceBinding|
         -> Result<bool, String> {
            process_probe_calls.set(process_probe_calls.get() + 1);
            Ok(false)
        };
        let prepare_effect_calls = std::cell::Cell::new(0);
        let engine = &mut crate::engine::Engine::open_read_only();
        let output = super::super::setup_session::run_prepared_configuration_apply_with(
            engine,
            configuration_apply_cli_request_for("app.retroarch.provision"),
            &prepared,
            &confirmation,
            confirmation.facts.serial.as_deref(),
            selected_serial,
            &catalog_sha256,
            &options,
            BackupPreference {
                enabled: false,
                revision: 0,
            },
            root_probe,
            revalidate,
            process_probe,
            |_, _, _, _, _, _, _| {
                prepare_effect_calls.set(prepare_effect_calls.get() + 1);
                Err("unresolved prerequisite must stop before effect preparation")
            },
            |_, _| Err("unresolved prerequisite must stop before consent"),
            |_, _| Err("unresolved prerequisite must stop before admission"),
        );
        assert_eq!(output.exit_code, 1);
        assert!(output
            .stderr
            .contains("configuration_apply_prerequisite_unverified"));
        assert_eq!(root_probe_calls.get(), 1);
        assert_eq!(setup_revalidations.get(), 1);
        assert_eq!(process_probe_calls.get(), 0);
        assert_eq!(prepare_effect_calls.get(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn configuration_apply_refuses_a_running_app_before_review() {
        let (prepared, confirmation, _) =
            crate::runtime_configuration::test_prepared_retroarch_configure_apply_context();
        let selected_serial = confirmation.facts.serial.as_deref().unwrap();
        let catalog_sha256 = hex::encode(
            crate::catalog_source::capture_saved_setup_catalog(prepared.catalog.root())
                .expect("capture current catalog for the prepared setup")
                .content_sha256(),
        );
        let options = apply_test_options(&prepared, &confirmation, true, None);
        let mut routes =
            std::collections::VecDeque::from([crate::planner::RootShellRoute::SuCommand]);
        let root_probe_calls = std::cell::Cell::new(0);
        let root_probe = |adb_path: &str, serial: &str| {
            root_probe_calls.set(root_probe_calls.get() + 1);
            fake_root_probe_for_route(
                adb_path,
                serial,
                routes
                    .pop_front()
                    .expect("the running-app check stops before review revalidation"),
            )
        };
        let process_calls = std::cell::Cell::new(0);
        let process_probe = fake_app_process_probe(
            std::collections::VecDeque::from([true]),
            &process_calls,
            selected_serial,
        );
        let setup_revalidations = std::cell::Cell::new(0);
        let revalidate = || {
            setup_revalidations.set(setup_revalidations.get() + 1);
            Ok(())
        };
        let sandbox = tempfile::TempDir::new().expect("create isolated fake adapter root");
        let sandbox_root = sandbox.path().to_path_buf();
        let engine = &mut crate::engine::Engine::open_read_only();
        let output = super::super::setup_session::run_prepared_configuration_apply_with(
            engine,
            configuration_apply_cli_request(),
            &prepared,
            &confirmation,
            confirmation.facts.serial.as_deref(),
            selected_serial,
            &catalog_sha256,
            &options,
            BackupPreference {
                enabled: false,
                revision: 0,
            },
            root_probe,
            revalidate,
            process_probe,
            |request,
             plan,
             prepared,
             confirmation,
             catalog_sha256,
             adb_path,
             _backup_preference| {
                let derived =
                    derive_apply_request(request, plan, prepared, confirmation, catalog_sha256)?;
                prepare_effect_with_identity(derived, adb_path, None, Some(&sandbox_root))
            },
            |_, _| Err("a running app must stop before review"),
            |_, _| Err("a running app must stop before admission"),
        );
        assert_eq!(output.exit_code, 1);
        assert!(output.stderr.contains("configuration_apply_app_running"));
        assert_eq!(root_probe_calls.get(), 1);
        assert_eq!(process_calls.get(), 1);
        assert_eq!(setup_revalidations.get(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn composed_configuration_is_reviewed_staged_and_receipted_from_verified_fake_readback() {
        use crate::engine::{root::ResolvedRoot, safety_state::SafetyState};
        use crate::planner::TargetDeviceBinding;
        use std::os::unix::fs::PermissionsExt;

        const RECIPE_ID: &str = "app.retroarch.provision";

        let temporary = tempfile::tempdir().expect("temporary configuration test root");
        let state_root = temporary.path().join("engine-state");
        fs::create_dir(&state_root).expect("create Engine state root");
        fs::set_permissions(&state_root, fs::Permissions::from_mode(0o700))
            .expect("make the test Engine root private");
        let safety = SafetyState::initialize(&state_root).expect("initialize Engine state");
        let backup_preference = BackupPreference {
            enabled: false,
            revision: 1,
        };
        assert_eq!(
            super::super::recovery_originals::update_preference(&state_root, false, true)
                .expect("persist the matching backup opt-out"),
            backup_preference
        );
        let mut plan = crate::runtime_configuration::test_generated_retroarch_config_plan();
        plan.target_device = Some(TargetDeviceBinding {
            serial: "configuration-fake-device".to_owned(),
            manufacturer: None,
            model: None,
            android_api_level: None,
        });
        let profile_capabilities = crate::planner::RuntimeCapabilities {
            adb_available: true,
            apk_install: true,
            shared_storage_write: true,
            app_launch: true,
            shell_command: true,
            package_remove_for_user: false,
            root_shell: true,
            app_data_write: true,
            root_shell_route: None,
        };
        let mut probe_executor = crate::executor::adb::FakeAdbCommandExecutor::default();
        probe_executor.push_completed(0, "uid=0(root) gid=0(root) context=u:r:su:s0\n", "");
        let root_probe = crate::executor::adb::probe_root_with_route(
            &mut probe_executor,
            "fake-adb",
            "configuration-fake-device",
        );
        let availability =
            crate::engine::setup_session::configuration_apply_runtime_capability_availability(
                &profile_capabilities,
                &root_probe,
            )
            .expect("the selected profile and fake root probe support configuration writes");
        plan.runtime_capabilities.root_shell = availability.root_shell;
        plan.runtime_capabilities.app_data_write = availability.app_data_write;
        plan.runtime_capabilities.root_shell_route = availability.root_shell_route;
        assert_eq!(
            plan.runtime_capabilities.root_shell_route,
            Some(crate::planner::RootShellRoute::SuCommand)
        );
        let selected_input = plan
            .resolved_inputs
            .iter_mut()
            .find(|input| input.recipe_id == RECIPE_ID && input.input_id == "retroarch_cfg_source")
            .expect("frozen plan contains the selected configuration-source input");
        let sensitive_value = selected_input
            .value
            .clone()
            .expect("selected input has a frozen value");
        let sensitive_marker = sensitive_value
            .as_str()
            .expect("configuration test input is a string")
            .to_owned();
        selected_input.sensitive = true;
        let unmanaged_secret_marker = "unmanaged-secret-review-marker";
        let source_artifact = plan
            .steps
            .first()
            .expect("configuration plan has one step")
            .params
            .get("source")
            .and_then(|source| match source {
                crate::planner::ExecutionParamValue::Literal { value } => Some(value),
                _ => None,
            })
            .expect("configuration plan has a frozen source artifact");
        let mut base_bytes =
            crate::executor::retroarch_config_write_artifact_bytes(source_artifact)
                .expect("read exact base configuration bytes");
        base_bytes.extend_from_slice(
            format!("\nunmanaged_secret = {unmanaged_secret_marker}").as_bytes(),
        );
        crate::executor::update_retroarch_config_write_artifact_bytes(
            plan.steps
                .first_mut()
                .expect("configuration plan has one step"),
            &base_bytes,
        )
        .expect("retain the extra unclassified value in the frozen source");

        let request = ApplyRequest {
            format: "key_value/v1".to_owned(),
            plan: serde_json::to_value(plan).expect("serialize frozen plan"),
            authority_digest: "test-authority".to_owned(),
            required_paths: Vec::new(),
            restore_original_operation_id: None,
            writers: vec![WriterRequest {
                recipe_id: RECIPE_ID.to_owned(),
                app_id: "retroarch".to_owned(),
                target_id: "config".to_owned(),
                configuration_id: "retroarch-main".to_owned(),
                property_id: "ManagedVideoSetting".to_owned(),
                path: vec!["video_threaded".to_owned()],
                priority: super::super::configuration_document::WritePriority::User,
                writer_order: 0,
                sensitive: true,
                operation: WriterOperation::Set {
                    value: sensitive_value,
                },
            }],
        };
        let sandbox_root = temporary.path().join("configuration-sandbox");
        let effect = prepare_effect_with_preference(
            request,
            PathBuf::from("test-only-adb"),
            None,
            Some(&sandbox_root),
            backup_preference,
        )
        .expect("compose the frozen plan through the normal preparation path");
        let destination = effect.destination.clone();
        let expected_bytes = crate::executor::retroarch_config_write_artifact_bytes(
            effect
                .plan
                .steps
                .first()
                .expect("one configuration step")
                .params
                .get("source")
                .and_then(|source| match source {
                    crate::planner::ExecutionParamValue::Literal { value } => Some(value),
                    _ => None,
                })
                .expect("frozen configuration artifact"),
        )
        .expect("read exact composed artifact bytes");

        let mut engine = crate::engine::Engine::open_read_only();
        let review = engine
            .review_effect(crate::engine::reviewed::Effect::Configuration(Box::new(
                effect,
            )))
            .expect("Engine reviews composed configuration effect");
        let review_document = review.document().clone();
        let preview = &review_document["configuration"]["preview"];
        assert_eq!(preview["kind"], "source_preserving_change_spans");
        assert_eq!(
            preview["outputSha256"],
            review_document["configuration"]["sha256"]
        );
        assert!(!preview["text"]
            .as_str()
            .unwrap()
            .contains(&sensitive_marker));
        assert!(!preview["text"]
            .as_str()
            .unwrap()
            .contains(unmanaged_secret_marker));
        assert!(preview["text"].as_str().unwrap().contains("\"source\""));
        assert!(preview["text"].as_str().unwrap().contains("\"output\""));
        assert!(preview["text"].as_str().unwrap().contains("[redacted]"));
        assert!(String::from_utf8_lossy(&expected_bytes).contains(unmanaged_secret_marker));
        assert_eq!(
            preview["displaySha256"],
            crate::runtime_configuration::sha256_hex(preview["text"].as_str().unwrap().as_bytes())
        );
        assert_eq!(review_document["writers"][0]["sensitive"], true);
        assert_eq!(
            review_document["writers"][0]["operation"]["value"],
            "[redacted]"
        );

        let mut review_probe_executor = crate::executor::adb::FakeAdbCommandExecutor::default();
        review_probe_executor.push_completed(0, "uid=0(root) gid=0(root) context=u:r:su:s0\n", "");
        let review_probe = crate::executor::adb::probe_root_with_route(
            &mut review_probe_executor,
            "fake-adb",
            "configuration-fake-device",
        );
        assert!(
            crate::engine::setup_session::revalidate_configuration_apply_root_route(
                &profile_capabilities,
                &availability,
                &review_probe,
            )
            .is_ok()
        );

        let mut consent = engine.consent_to(review).expect("consent to exact review");
        let mut consent_probe_executor = crate::executor::adb::FakeAdbCommandExecutor::default();
        consent_probe_executor.push_completed(0, "uid=0(root) gid=0(root) context=u:r:su:s0\n", "");
        let consent_probe = crate::executor::adb::probe_root_with_route(
            &mut consent_probe_executor,
            "fake-adb",
            "configuration-fake-device",
        );
        assert!(
            crate::engine::setup_session::revalidate_configuration_apply_root_route(
                &profile_capabilities,
                &availability,
                &consent_probe,
            )
            .is_ok()
        );
        let locked = crate::engine::LockedState {
            safety,
            _root: ResolvedRoot::for_test(state_root.clone(), false),
            legacy_roots: Vec::new(),
        };
        let finished = engine
            .admit_under_exclusion(locked, &mut consent)
            .expect("admit and settle exact reviewed configuration");
        assert_eq!(
            finished.outcome(),
            crate::engine::reviewed::ExecutionResult::Settled
        );

        let expected_sha256 = crate::runtime_configuration::sha256_hex(&expected_bytes);
        let staged_path = sandbox_root
            .join("device")
            .join(destination.trim_start_matches('/'));
        assert_eq!(
            fs::read(&staged_path).expect("read staged fake-device configuration"),
            expected_bytes
        );
        let readback = finished
            .configuration_readback()
            .expect("Engine returns verified configuration readback");
        assert_eq!(readback.sha256, expected_sha256);
        assert_eq!(readback.byte_length, expected_bytes.len() as u64);

        let receipt_path = state_root
            .join("receipts")
            .join(format!("{}.json", finished.operation().operation_id()));
        let receipt_bytes = fs::read(receipt_path).expect("read durable configuration receipt");
        let receipt: Value = serde_json::from_slice(&receipt_bytes).expect("parse receipt");
        assert_eq!(receipt["version"], 7);
        assert_eq!(receipt["evidence"]["sha256"], expected_sha256);
        assert_eq!(
            receipt["evidence"]["byte_length"],
            expected_bytes.len() as u64
        );
        assert!(!String::from_utf8_lossy(&receipt_bytes).contains(&sensitive_marker));
        SafetyState::open_existing(&state_root)
            .expect("reopen settled Engine state")
            .ensure_admission_clear()
            .expect("verified configuration receipt clears admission");
    }

    #[test]
    fn writer_intent_cannot_supply_authority_or_sensitivity_fields() {
        let request = json!({
            "recipeId": "app.retroarch.provision",
            "appId": "retroarch",
            "targetId": "config",
            "configurationId": "retroarch-main",
            "propertyId": "managed-video-setting",
            "path": ["video_threaded"],
            "priority": "user",
            "writerOrder": 0,
            "sensitive": false,
            "operation": {"kind": "set", "value": true}
        });

        assert!(serde_json::from_value::<WriterIntent>(request).is_err());
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    #[test]
    fn verified_no_change_refusal_settles_the_existing_not_dispatched_receipt() {
        use crate::engine::{root::ResolvedRoot, safety_state::SafetyState};
        use crate::planner::TargetDeviceBinding;

        const RECIPE_ID: &str = "app.retroarch.provision";

        let temporary = tempfile::tempdir().expect("temporary configuration test root");
        let mut plan = crate::runtime_configuration::test_generated_retroarch_config_plan();
        plan.target_device = Some(TargetDeviceBinding {
            serial: "configuration-fake-device".to_owned(),
            manufacturer: None,
            model: None,
            android_api_level: None,
        });
        let request = ApplyRequest {
            format: "key_value/v1".to_owned(),
            plan: serde_json::to_value(plan).expect("serialize frozen plan"),
            authority_digest: "test-authority".to_owned(),
            required_paths: Vec::new(),
            restore_original_operation_id: None,
            writers: vec![WriterRequest {
                recipe_id: RECIPE_ID.to_owned(),
                app_id: "retroarch".to_owned(),
                target_id: "config".to_owned(),
                configuration_id: "retroarch-main".to_owned(),
                property_id: "video-threaded".to_owned(),
                path: vec!["video_threaded".to_owned()],
                priority: super::super::configuration_document::WritePriority::User,
                writer_order: 0,
                sensitive: true,
                operation: WriterOperation::Set { value: json!(true) },
            }],
        };
        let sandbox_root = temporary.path().join("configuration-sandbox");
        let backup_preference = BackupPreference {
            enabled: false,
            revision: 1,
        };
        let effect = prepare_effect_with_preference(
            request,
            PathBuf::from("test-only-adb"),
            None,
            Some(&sandbox_root),
            backup_preference,
        )
        .expect("prepare fake configuration target");
        let destination = effect.destination.clone();
        let mut engine = crate::engine::Engine::open_read_only();
        let review = engine
            .review_effect(crate::engine::reviewed::Effect::Configuration(Box::new(
                effect,
            )))
            .expect("review exact configuration effect");
        let mut consent = engine.consent_to(review).expect("consent to exact review");

        let target = sandbox_root
            .join("device")
            .join(destination.trim_start_matches('/'));
        fs::create_dir_all(target.parent().expect("configuration target parent"))
            .expect("create simulated outside-writer parent");
        let appeared = b"outside writer retained these bytes";
        fs::write(&target, appeared).expect("simulate target appearing after review");

        let state_root = temporary.path().join("engine-state");
        let safety = SafetyState::initialize(&state_root).expect("initialize Engine state");
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&state_root, fs::Permissions::from_mode(0o700))
            .expect("make the fake Engine root private");
        assert_eq!(
            super::super::recovery_originals::update_preference(&state_root, false, true)
                .expect("persist the matching backup opt-out"),
            backup_preference
        );
        let locked = crate::engine::LockedState {
            safety,
            _root: ResolvedRoot::for_test(state_root.clone(), false),
            legacy_roots: Vec::new(),
        };
        let finished = engine
            .admit_under_exclusion(locked, &mut consent)
            .expect("settle verified no-change refusal");
        assert_eq!(
            finished.outcome(),
            crate::engine::reviewed::ExecutionResult::NotDispatched
        );
        assert_eq!(
            finished.execution_diagnostic(),
            Some("configuration_target_write_refused_without_change")
        );
        assert_eq!(fs::read(&target).expect("read unchanged target"), appeared);

        let receipt_path = state_root
            .join("receipts")
            .join(format!("{}.json", finished.operation().operation_id()));
        let receipt: Value =
            serde_json::from_slice(&fs::read(receipt_path).expect("read not-dispatched receipt"))
                .expect("parse not-dispatched receipt");
        assert_eq!(receipt["version"], 2);
        assert_eq!(receipt["evidence"]["kind"], "notDispatched");
        SafetyState::open_existing(&state_root)
            .expect("reopen settled Engine state")
            .ensure_admission_clear()
            .expect("verified no-change receipt clears admission");
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    #[test]
    fn matching_verified_backup_settles_staging_failure_as_not_dispatched() {
        use crate::engine::{root::ResolvedRoot, safety_state::SafetyState};
        use crate::planner::{ExecutionParamValue, TargetDeviceBinding};

        let temporary = tempfile::tempdir().expect("temporary configuration test root");
        let mut plan = crate::runtime_configuration::test_generated_retroarch_config_plan();
        plan.target_device = Some(TargetDeviceBinding {
            serial: "configuration-fake-device".to_owned(),
            manufacturer: None,
            model: None,
            android_api_level: None,
        });
        let step = plan.steps.first_mut().expect("one configuration step");
        let destination = match step.params.get("dest").expect("configuration destination") {
            ExecutionParamValue::Literal { value } => value
                .as_str()
                .expect("configuration destination is text")
                .to_owned(),
            ExecutionParamValue::Ref { .. } => panic!("configuration destination is literal"),
        };
        let crate::planner::ExecutionParamValue::Literal { value } =
            step.params.get_mut("source").expect("configuration source")
        else {
            panic!("configuration source is a literal artifact");
        };
        let package_id = value["targetIdentity"]["packageId"]
            .as_str()
            .expect("configuration artifact has a package identity")
            .to_owned();
        value["operation"] = Value::String("replace".to_owned());
        value["backupMode"] = Value::String("verified".to_owned());
        value["backupWaiverDigest"] = Value::Null;
        let crate::planner::ExecutionParamValue::Literal { value: copy_policy } = step
            .params
            .get_mut("copy_policy")
            .expect("configuration copy policy")
        else {
            panic!("configuration copy policy is a literal");
        };
        *copy_policy = Value::String("replace".to_owned());

        let original_bytes = b"video_threaded = false\n".to_vec();
        let fake_device = crate::executor::FakeDryRunDevice::with_existing_retroarch_configuration(
            destination,
            package_id,
            0,
            original_bytes.clone(),
        );
        let request = ApplyRequest {
            format: "key_value/v1".to_owned(),
            plan: serde_json::to_value(plan).expect("serialize frozen replacement plan"),
            authority_digest: "test-authority".to_owned(),
            required_paths: Vec::new(),
            restore_original_operation_id: None,
            writers: vec![WriterRequest {
                recipe_id: "app.retroarch.provision".to_owned(),
                app_id: "retroarch".to_owned(),
                target_id: "config".to_owned(),
                configuration_id: "retroarch-main".to_owned(),
                property_id: "video-threaded".to_owned(),
                path: vec!["video_threaded".to_owned()],
                priority: super::super::configuration_document::WritePriority::User,
                writer_order: 0,
                sensitive: false,
                operation: WriterOperation::Set { value: json!(true) },
            }],
        };
        let sandbox_root = temporary.path().join("configuration-sandbox");
        let backup_preference = BackupPreference {
            enabled: true,
            revision: 0,
        };
        let effect = prepare_effect_with_test_device(
            request,
            PathBuf::from("test-only-adb"),
            None,
            Some(&sandbox_root),
            backup_preference,
            fake_device,
        )
        .expect("prepare backup-enabled replacement against the fake existing target");
        let mut engine = crate::engine::Engine::open_read_only();
        let review = engine
            .review_effect(crate::engine::reviewed::Effect::Configuration(Box::new(
                effect,
            )))
            .expect("review exact backup-enabled replacement");
        let mut consent = engine.consent_to(review).expect("consent to exact review");

        let state_root = temporary.path().join("engine-state");
        let safety = SafetyState::initialize(&state_root).expect("initialize Engine state");
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&state_root, fs::Permissions::from_mode(0o700))
            .expect("make the fake Engine root private");
        assert_eq!(
            super::super::recovery_originals::update_preference(&state_root, true, false)
                .expect("retain the enabled backup preference"),
            backup_preference
        );
        let locked = crate::engine::LockedState {
            safety,
            _root: ResolvedRoot::for_test(state_root.clone(), false),
            legacy_roots: Vec::new(),
        };
        let finished = engine
            .admit_under_exclusion(locked, &mut consent)
            .expect("settle staging failure using the verified backup fence");
        assert_eq!(
            finished.outcome(),
            crate::engine::reviewed::ExecutionResult::NotDispatched,
            "diagnostic: {:?}",
            finished.execution_diagnostic()
        );
        assert_eq!(
            finished.execution_diagnostic(),
            Some("configuration_target_write_refused_without_change")
        );

        let operation_id = finished.operation().operation_id();
        let backup_directory =
            crate::configuration_backups::configuration_backup_directory(&state_root, operation_id)
                .expect("open the durable backup for the settled operation");
        assert_eq!(
            fs::read(backup_directory.join("original.cfg")).expect("read stored original bytes"),
            original_bytes
        );
        let receipt_path = state_root
            .join("receipts")
            .join(format!("{operation_id}.json"));
        let receipt: Value =
            serde_json::from_slice(&fs::read(receipt_path).expect("read not-dispatched receipt"))
                .expect("parse not-dispatched receipt");
        assert_eq!(receipt["version"], 2);
        assert_eq!(receipt["evidence"]["kind"], "notDispatched");
        SafetyState::open_existing(&state_root)
            .expect("reopen settled Engine state")
            .ensure_admission_clear()
            .expect("verified matching backup receipt clears admission");
    }

    #[test]
    fn value_bearing_writes_are_redacted_when_internal_sensitivity_is_true() {
        let plan = crate::runtime_configuration::test_generated_retroarch_config_plan();
        let selected_input = plan
            .resolved_inputs
            .iter()
            .find(|input| {
                input.recipe_id == "app.retroarch.provision"
                    && input.input_id == "retroarch_cfg_source"
            })
            .expect("frozen plan contains the selected configuration-source input");
        let value = selected_input
            .value
            .clone()
            .expect("selected input has a frozen value");
        let request = |operation| WriterRequest {
            recipe_id: "app.retroarch.provision".to_owned(),
            app_id: "retroarch".to_owned(),
            target_id: "config".to_owned(),
            configuration_id: "retroarch-main".to_owned(),
            property_id: "video-threaded".to_owned(),
            path: vec!["video_threaded".to_owned()],
            priority: super::super::configuration_document::WritePriority::User,
            writer_order: 0,
            sensitive: true,
            operation,
        };
        let order = recipe_order_map(&plan).expect("stable frozen recipe order");
        let normalize = |writer| {
            normalize_writers(vec![writer], &order, RequestFormat::KeyValueV1, &plan)
                .expect("writer normalizes")
                .remove(0)
                .sensitive
        };

        assert!(normalize(request(WriterOperation::Set {
            value: value.clone()
        })));
        assert!(normalize(request(WriterOperation::Reset { value })));
        assert!(normalize(request(WriterOperation::Clear)));
        assert!(!normalize(request(WriterOperation::Omit)));
    }

    #[cfg(unix)]
    #[test]
    fn clearing_a_parent_redacts_sensitive_descendants_across_configurations() {
        use crate::runtime_configuration::managed_property_value_is_sensitive;
        let (mut prepared, confirmation, mut plan) =
            crate::runtime_configuration::test_prepared_retroarch_configure_apply_context();
        let recipe = prepared
            .recipes
            .iter()
            .find(|recipe| recipe.id == "app.retroarch.configure")
            .unwrap();
        let parent = crate::runtime_configuration::ManagedPropertyRecommendationDescription {
            profile_id: confirmation.profile_id.clone(),
            plan_id: confirmation.device_plan_id.clone(),
            recipe_id: recipe.id.clone(),
            app_id: "retroarch".to_owned(),
            configuration_id: recipe.config.as_ref().unwrap().configuration.clone(),
            property_id: "video_threaded".to_owned(),
            value: json!(true),
            tier: "generic",
            explicit: false,
            override_recipe_id: None,
            override_value: None,
            sensitive: false,
        };
        let mut child = parent.clone();
        child.configuration_id = "credentials".to_owned();
        child.sensitive = true;
        let app = prepared
            .admitted_app_definitions
            .as_mut()
            .unwrap()
            .iter_mut()
            .find(|app| app.id == "retroarch")
            .unwrap();
        let configuration = app
            .configurations
            .get_mut(&parent.configuration_id)
            .unwrap();
        configuration.format = crate::authored_models::AppConfigurationFormatV1::JsonV1;
        let property = configuration
            .managed_properties
            .get_mut("video_threaded")
            .unwrap();
        property.path = vec!["auth".to_owned()];
        property.clearable = true;
        let mut nested = configuration.clone();
        nested
            .managed_properties
            .get_mut("video_threaded")
            .unwrap()
            .path = vec!["auth".to_owned(), "token".to_owned()];
        app.configurations
            .insert(child.configuration_id.clone(), nested);
        let sensitive = |prepared: &crate::runtime_configuration::PreparedConfiguration,
                         path: &[String]| {
            managed_property_value_is_sensitive(prepared, "retroarch", "config", path)
        };
        prepared.managed_property_recommendations = vec![parent];
        assert!(!sensitive(&prepared, &["auth".to_owned()]));
        assert!(sensitive(
            &prepared,
            &["auth".to_owned(), "unknown".to_owned()]
        ));
        prepared.managed_property_recommendations.push(child);
        assert!(sensitive(&prepared, &["auth".to_owned()]));
        crate::executor::update_retroarch_config_write_artifact_bytes(
            &mut plan.steps[0],
            br#"{"auth":{"token":"old-private-marker"},"other":1}"#,
        )
        .unwrap();
        let mut intent = configuration_apply_cli_request();
        intent.writers[0].operation = WriterIntentOperation::Clear;
        let request =
            derive_apply_request(intent, plan, &prepared, &confirmation, &"a".repeat(64)).unwrap();
        let temporary = tempfile::tempdir().unwrap();
        let effect = prepare_effect_with_identity(
            request,
            PathBuf::from("test-only-adb"),
            None,
            Some(temporary.path()),
        )
        .unwrap();
        let mut engine = Engine::open_read_only();
        let review = engine
            .review_effect(Effect::Configuration(Box::new(effect)))
            .unwrap();
        let document = review.document();
        assert!(!document.to_string().contains("old-private-marker"));
        let spans: Value = serde_json::from_str(
            document["configuration"]["preview"]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(spans[0]["source"]["text"], "[redacted]");
        assert!(spans[0]["output"].is_null());
        prepared.managed_property_recommendations[0].sensitive = true;
        prepared.managed_property_recommendations[1].sensitive = false;
        assert!(sensitive(
            &prepared,
            &["auth".to_owned(), "token".to_owned()]
        ));
        let app = prepared
            .admitted_app_definitions
            .as_mut()
            .unwrap()
            .iter_mut()
            .find(|app| app.id == "retroarch")
            .unwrap();
        app.configurations
            .get_mut("credentials")
            .unwrap()
            .managed_properties
            .get_mut("video_threaded")
            .unwrap()
            .path[0] = "author".to_owned();
        assert!(!sensitive(
            &prepared,
            &["author".to_owned(), "token".to_owned()]
        ));
    }

    #[cfg(unix)]
    #[test]
    fn sensitive_clear_redacts_the_existing_value_in_engine_review() {
        use crate::planner::TargetDeviceBinding;

        const SOURCE: &[u8] = b"video_threaded = true # keep this note\n";
        let temporary = tempfile::tempdir().expect("temporary configuration test root");
        let mut plan = crate::runtime_configuration::test_generated_retroarch_config_plan();
        plan.target_device = Some(TargetDeviceBinding {
            serial: "configuration-fake-device".to_owned(),
            manufacturer: None,
            model: None,
            android_api_level: None,
        });
        let step = plan
            .steps
            .first_mut()
            .expect("generated configuration plan has one step");
        crate::executor::update_retroarch_config_write_artifact_bytes(step, SOURCE)
            .expect("freeze a deterministic source value");
        let request = ApplyRequest {
            format: "key_value/v1".to_owned(),
            plan: serde_json::to_value(plan).expect("serialize frozen plan"),
            authority_digest: "test-authority".to_owned(),
            required_paths: Vec::new(),
            restore_original_operation_id: None,
            writers: vec![WriterRequest {
                recipe_id: "app.retroarch.provision".to_owned(),
                app_id: "retroarch".to_owned(),
                target_id: "config".to_owned(),
                configuration_id: "retroarch-main".to_owned(),
                property_id: "video-threaded".to_owned(),
                path: vec!["video_threaded".to_owned()],
                priority: super::super::configuration_document::WritePriority::User,
                writer_order: 0,
                sensitive: true,
                operation: WriterOperation::Clear,
            }],
        };
        let effect = prepare_effect_with_identity(
            request,
            PathBuf::from("test-only-adb"),
            None,
            Some(&temporary.path().join("configuration-sandbox")),
        )
        .expect("compose a sensitive clear operation");
        let mut engine = crate::engine::Engine::open_read_only();
        let review = engine
            .review_effect(crate::engine::reviewed::Effect::Configuration(Box::new(
                effect,
            )))
            .expect("Engine reviews exact composed configuration");
        let preview = &review.document()["configuration"]["preview"];
        let spans: Vec<Value> = serde_json::from_str(preview["text"].as_str().unwrap())
            .expect("preview contains structured source and output spans");
        let change = spans
            .iter()
            .find(|change| change["path"] == json!(["video_threaded"]))
            .expect("preview identifies the cleared property");
        assert_eq!(change["sensitive"], true);
        let source_span = &change["source"];
        assert_eq!(source_span["text"], "[redacted]");
        assert!(change["output"].is_null());
        assert!(!preview["text"]
            .as_str()
            .unwrap()
            .contains("\"text\": \"true\""));
        let start = source_span["startByte"].as_u64().unwrap() as usize;
        let end = source_span["endByte"].as_u64().unwrap() as usize;
        assert_eq!(&SOURCE[start..end], b"true");
    }

    #[cfg(unix)]
    #[test]
    fn pre_runner_fence_failure_settles_only_an_exact_initial_fence() {
        use crate::engine::safety_state::SafetyState;

        let (temporary, effect) = fake_configuration_effect();
        let state_root = temporary.path().join("engine-state");
        let safety = SafetyState::initialize(&state_root).expect("initialize Engine state");
        let obligation = effect
            .observe_identity()
            .expect("observe fake operation identity");
        safety
            .publish_obligation(obligation.clone())
            .expect("publish the operation obligation");
        let fence_path = safety
            .configuration_fence_path(obligation.operation_id())
            .expect("resolve operation fence path");
        let initial = initial_configuration_fence_record(
            &obligation,
            &effect.device_serial,
            &effect.plan_digest,
        );
        crate::operation_fence::write_initial(&fence_path, &initial)
            .expect("prepare a fence left by failed initial persistence");

        let cancellation = crate::engine::CancellationToken::new();
        let (outcome, readback, terminal, diagnostic, _) =
            effect.execute(&obligation, &cancellation, &safety);
        assert_eq!(outcome, ExecutionResult::NotDispatched);
        assert!(readback.is_none());
        assert!(matches!(
            terminal,
            Some(super::super::reviewed::TerminalObservation::ConfigurationNotDispatched)
        ));
        assert_eq!(
            diagnostic.as_deref(),
            Some("configuration_fence_persistence_failed")
        );
        let fence = crate::operation_fence::read(&fence_path).expect("read reconciled fence");
        assert_eq!(fence.phase, OperationFencePhase::RemoteQuiescent);
        assert_eq!(
            fence.outcome,
            Some(crate::operation_fence::OperationFenceOutcome::NotDispatched)
        );
        assert!(fence.host_cleanup_complete);
        assert!(fence.target.is_none());
        assert!(fence.backup.is_none());

        let partial_path = temporary.path().join("partial-fence.json");
        assert!(!reconcile_pre_dispatch_configuration_fence(
            &partial_path,
            &initial
        ));
        assert!(!reconcile_pre_dispatch_configuration_fence(
            &fence_path,
            &initial
        ));
        fs::write(&partial_path, b"{\"version\":1").expect("write partial fence control");
        assert!(!reconcile_pre_dispatch_configuration_fence(
            &partial_path,
            &initial
        ));
    }

    #[cfg(unix)]
    #[test]
    fn verified_restore_uses_saved_original_and_rejects_a_stale_target() {
        use crate::configuration_backups::ConfigurationBackupContext;
        use crate::engine::{root::ResolvedRoot, safety_state::SafetyState};
        use std::os::unix::fs::PermissionsExt;

        let (temporary, seed) = fake_configuration_effect();
        let sandbox_root = temporary.path().join("configuration-sandbox");
        let target = sandbox_root
            .join("device")
            .join(seed.destination.trim_start_matches('/'));
        fs::create_dir_all(target.parent().expect("configuration target parent"))
            .expect("create fake configuration target parent");
        let malformed_current = b"this is not a configuration assignment\n";
        fs::write(&target, malformed_current).expect("write malformed current target");

        let state_root = temporary.path().join("engine-state");
        fs::create_dir(&state_root).expect("create Engine state root");
        fs::set_permissions(&state_root, fs::Permissions::from_mode(0o700))
            .expect("make the test Engine root private");
        let safety = SafetyState::initialize(&state_root).expect("initialize Engine state");
        let backup_preference = BackupPreference {
            enabled: false,
            revision: 1,
        };
        assert_eq!(
            super::super::recovery_originals::update_preference(&state_root, false, true)
                .expect("persist the matching backup opt-out"),
            backup_preference
        );

        let restore_operation_id = "restore-original-test";
        let mut restore_plan = crate::runtime_configuration::test_generated_retroarch_config_plan();
        restore_plan.target_device = Some(crate::planner::TargetDeviceBinding {
            serial: "configuration-fake-device".to_owned(),
            manufacturer: None,
            model: None,
            android_api_level: None,
        });
        let step = restore_plan
            .steps
            .first_mut()
            .expect("one configuration step");
        let crate::planner::ExecutionParamValue::Literal { value } =
            step.params.get_mut("source").expect("configuration source")
        else {
            panic!("configuration source is a literal");
        };
        value["sourceIdentity"]["kind"] = Value::String("recovery_original".to_owned());
        value["sourceIdentity"]["operationId"] = Value::String(restore_operation_id.to_owned());
        value["recoveryOriginalOperationId"] = Value::String(restore_operation_id.to_owned());
        value["operation"] = Value::String("replace".to_owned());
        let crate::planner::ExecutionParamValue::Literal { value: policy } = step
            .params
            .get_mut("copy_policy")
            .expect("configuration copy policy")
        else {
            panic!("configuration copy policy is a literal");
        };
        *policy = Value::String("replace".to_owned());

        let request = ApplyRequest {
            format: "key_value/v1".to_owned(),
            plan: serde_json::to_value(&restore_plan).expect("serialize reviewed plan"),
            authority_digest: "test-authority".to_owned(),
            required_paths: vec![vec!["missing_in_original".to_owned()]],
            restore_original_operation_id: Some(restore_operation_id.to_owned()),
            writers: Vec::new(),
        };
        let mut effect = prepare_effect_with_preference(
            request,
            PathBuf::from("test-only-adb"),
            None,
            Some(&sandbox_root),
            backup_preference,
        )
        .expect("prepare restore without parsing the current target");
        assert_eq!(effect.operation, "replace");
        assert_eq!(
            effect.precondition["sha256"],
            crate::runtime_configuration::sha256_hex(malformed_current)
        );
        assert_eq!(
            effect.precondition["byteLength"],
            malformed_current.len() as u64
        );

        let invalid_original_operation_id = "restore-invalid-original-test";
        let invalid_original = b"invalid saved configuration\n";
        {
            let context = ConfigurationBackupContext {
                device_handle: &effect.device_serial,
                runtime_generation: 1,
                attempt_sequence: 1,
                package_id: &effect.package_id,
                target_path: &effect.destination,
                operation: "replace",
            };
            super::super::recovery_originals::capture_original(
                &state_root,
                invalid_original_operation_id,
                &context,
                invalid_original,
            )
            .expect("store the malformed test original");
        }
        let invalid_verified = super::super::recovery_originals::reopen_original_for_target(
            &state_root,
            invalid_original_operation_id,
            &effect.recovery_original_target(),
        )
        .expect("verify the malformed test original against the selected target");
        effect.restore_original_operation_id = Some(invalid_original_operation_id.to_owned());
        assert!(effect.use_recovery_original(invalid_verified).is_err());

        let invalid_verified = super::super::recovery_originals::reopen_original_for_target(
            &state_root,
            invalid_original_operation_id,
            &effect.recovery_original_target(),
        )
        .expect("reopen the malformed test original");
        let step = effect
            .plan
            .steps
            .first_mut()
            .expect("one configuration step");
        let crate::planner::ExecutionParamValue::Literal { value } =
            step.params.get_mut("source").expect("configuration source")
        else {
            panic!("configuration source is a literal");
        };
        value["sourceIdentity"]["operationId"] =
            Value::String(invalid_original_operation_id.to_owned());
        value["recoveryOriginalOperationId"] =
            Value::String(invalid_original_operation_id.to_owned());
        assert!(effect.use_recovery_original(invalid_verified).is_err());
        let step = effect
            .plan
            .steps
            .first_mut()
            .expect("one configuration step");
        let crate::planner::ExecutionParamValue::Literal { value } =
            step.params.get_mut("source").expect("configuration source")
        else {
            panic!("configuration source is a literal");
        };
        value["sourceIdentity"]["operationId"] = Value::String(restore_operation_id.to_owned());
        value["recoveryOriginalOperationId"] = Value::String(restore_operation_id.to_owned());
        effect.restore_original_operation_id = Some(restore_operation_id.to_owned());

        let original = b"video_threaded = true\n";
        {
            let context = ConfigurationBackupContext {
                device_handle: &effect.device_serial,
                runtime_generation: 1,
                attempt_sequence: 1,
                package_id: &effect.package_id,
                target_path: &effect.destination,
                operation: "replace",
            };
            super::super::recovery_originals::capture_original(
                &state_root,
                restore_operation_id,
                &context,
                original,
            )
            .expect("store the verified restore source");
        }
        let verified = super::super::recovery_originals::reopen_original_for_target(
            &state_root,
            restore_operation_id,
            &effect.recovery_original_target(),
        )
        .expect("verify the restore source against the selected target");
        effect
            .use_recovery_original(verified)
            .expect("bind the verified original to the restore review");
        let artifact = effect
            .plan
            .steps
            .first()
            .expect("one configuration step")
            .params
            .get("source")
            .and_then(|source| match source {
                crate::planner::ExecutionParamValue::Literal { value } => Some(value),
                _ => None,
            })
            .expect("frozen restore artifact");
        assert_eq!(
            crate::executor::retroarch_config_write_artifact_bytes(artifact)
                .expect("read frozen restore bytes"),
            original
        );

        let mut engine = Engine::open_read_only();
        let review = engine
            .review_effect(Effect::Configuration(Box::new(effect)))
            .expect("review the verified original");
        let mut consent = engine
            .consent_to(review)
            .expect("consent to the restore review");
        let stale_target = b"changed after restore review\n";
        fs::write(&target, stale_target).expect("change target after consent");
        let locked = crate::engine::LockedState {
            safety,
            _root: ResolvedRoot::for_test(state_root, false),
            legacy_roots: Vec::new(),
        };
        let finished = engine
            .admit_under_exclusion(locked, &mut consent)
            .expect("settle stale target rejection");
        assert_eq!(
            finished.outcome(),
            crate::engine::reviewed::ExecutionResult::NotDispatched
        );
        assert!(finished.configuration_readback().is_none());
        assert_eq!(fs::read(&target).expect("read stale target"), stale_target);
    }

    #[cfg(unix)]
    #[test]
    fn configuration_local_admission_failure_reconciles_the_initial_fence() {
        use crate::engine::{root::ResolvedRoot, safety_state::SafetyState};
        use std::os::unix::fs::PermissionsExt;

        let backup_preference = BackupPreference {
            enabled: false,
            revision: 1,
        };
        let (temporary, mut effect) = fake_configuration_effect_with_preference(backup_preference);
        add_missing_local_artifact(&mut effect.plan, &temporary.path().join("missing.apk"));
        let root = temporary.path().join("engine-state");
        fs::create_dir(&root).expect("create Engine state root");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))
            .expect("make the test Engine root private");
        let safety = SafetyState::initialize(&root).unwrap();
        assert_eq!(
            super::super::recovery_originals::update_preference(&root, false, true).unwrap(),
            backup_preference
        );
        let mut engine = Engine::open_read_only();
        let review = engine
            .review_effect(Effect::Configuration(Box::new(effect)))
            .unwrap();
        let mut consent = engine.consent_to(review).unwrap();
        let locked = crate::engine::LockedState {
            safety,
            _root: ResolvedRoot::for_test(root.clone(), false),
            legacy_roots: Vec::new(),
        };
        let finished = engine.admit_under_exclusion(locked, &mut consent).unwrap();
        assert_eq!(finished.outcome(), ExecutionResult::NotDispatched);
        assert!(finished.configuration_readback().is_none());
        let safety = SafetyState::open_existing(&root).unwrap();
        safety.ensure_admission_clear().unwrap();
        let id = finished.operation().operation_id();
        let receipt: Value = serde_json::from_slice(
            &fs::read(root.join("receipts").join(format!("{id}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(receipt["version"], 2);
        assert_eq!(receipt["evidence"]["kind"], "notDispatched");
        let fence =
            crate::operation_fence::read(&safety.configuration_fence_path(id).unwrap()).unwrap();
        assert_eq!(fence.phase, OperationFencePhase::RemoteQuiescent);
        assert_eq!(
            fence.outcome,
            Some(crate::operation_fence::OperationFenceOutcome::NotDispatched)
        );
        assert!(fence.host_cleanup_complete && fence.target.is_none() && fence.backup.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn failed_verification_after_a_configuration_write_keeps_admission_blocked() {
        let (temporary, mut effect) = fake_configuration_effect();
        let staged = temporary
            .path()
            .join("configuration-sandbox/device")
            .join(effect.destination.trim_start_matches('/'));
        effect.plan.steps[0]
            .verify
            .push(crate::planner::ExecutionStepCondition {
                type_name: "package_installed".to_owned(),
                app_id: Some("unavailable".to_owned()),
                params: Default::default(),
            });
        let safety = super::super::safety_state::SafetyState::initialize(
            &temporary.path().join("engine-state"),
        )
        .unwrap();
        let obligation = effect.observe_identity().unwrap();
        safety.publish_obligation(obligation.clone()).unwrap();
        let (outcome, readback, terminal, _, _) = effect.execute(
            &obligation,
            &crate::engine::CancellationToken::new(),
            &safety,
        );
        assert!(staged.is_file());
        assert_eq!(outcome, ExecutionResult::Unresolved);
        assert!(readback.is_none() && terminal.is_none());
        assert!(safety.ensure_admission_clear().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_before_configuration_step_scheduling_is_not_dispatched() {
        use crate::engine::safety_state::SafetyState;

        let (temporary, effect) = fake_configuration_effect();
        let state_root = temporary.path().join("engine-state");
        let safety = SafetyState::initialize(&state_root).expect("initialize Engine state");
        let obligation = effect
            .observe_identity()
            .expect("observe fake operation identity");
        safety
            .publish_obligation(obligation.clone())
            .expect("publish the operation obligation");
        let cancellation = crate::engine::CancellationToken::new();
        assert!(cancellation.request());

        let (outcome, readback, terminal, diagnostic, _) =
            effect.execute(&obligation, &cancellation, &safety);
        assert_eq!(outcome, ExecutionResult::NotDispatched);
        assert!(readback.is_none());
        assert!(matches!(
            terminal,
            Some(super::super::reviewed::TerminalObservation::CancelledBeforeDispatch)
        ));
        assert_eq!(
            diagnostic.as_deref(),
            Some("configuration_cancelled_before_step_scheduling")
        );
        let fence_path = safety
            .configuration_fence_path(obligation.operation_id())
            .expect("resolve operation fence path");
        let fence = crate::operation_fence::read(&fence_path).expect("read settled fence");
        assert_eq!(fence.phase, OperationFencePhase::RemoteQuiescent);
        assert_eq!(
            fence.outcome,
            Some(crate::operation_fence::OperationFenceOutcome::NotDispatched)
        );
        assert!(fence.host_cleanup_complete);
        assert!(fence.target.is_none());
        assert!(fence.backup.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn changed_adb_identity_before_runner_dispatch_is_not_dispatched() {
        use crate::engine::safety_state::{OperationObligation, SafetyState};
        use std::os::unix::fs::PermissionsExt;

        let (temporary, mut effect) = fake_configuration_effect();
        let adb_path = temporary.path().join("fake-adb");
        fs::write(&adb_path, b"never executed").expect("create local identity fixture");
        fs::set_permissions(&adb_path, fs::Permissions::from_mode(0o700))
            .expect("mark identity fixture executable");
        effect.adb_identity = Some(
            AdbIdentity::for_test(&adb_path, &effect.device_serial)
                .expect("pin local identity fixture"),
        );
        effect.adb_path = adb_path.clone();
        fs::remove_file(&adb_path).expect("simulate executable identity change");

        let obligation = OperationObligation::new(
            effect.operation_id.clone(),
            effect.reviewed_input_digest.clone(),
            effect.target_identity_digest.clone(),
        )
        .expect("create obligation for the reviewed effect");
        let state_root = temporary.path().join("engine-state");
        let safety = SafetyState::initialize(&state_root).expect("initialize Engine state");
        safety
            .publish_obligation(obligation.clone())
            .expect("publish the operation obligation");

        let cancellation = crate::engine::CancellationToken::new();
        let (outcome, readback, terminal, diagnostic, _) =
            effect.execute(&obligation, &cancellation, &safety);
        assert_eq!(outcome, ExecutionResult::NotDispatched);
        assert!(readback.is_none());
        assert!(matches!(
            terminal,
            Some(super::super::reviewed::TerminalObservation::ConfigurationNotDispatched)
        ));
        assert_eq!(
            diagnostic.as_deref(),
            Some("configuration_device_identity_changed")
        );
        let fence_path = safety
            .configuration_fence_path(obligation.operation_id())
            .expect("resolve operation fence path");
        assert!(matches!(
            fs::symlink_metadata(fence_path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        ));
    }
}
