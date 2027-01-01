use std::{
    collections::{hash_map::RandomState, BTreeMap, BTreeSet},
    hash::{BuildHasher, Hasher},
    io::{BufRead, Cursor, IsTerminal, Write},
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[cfg(any(
    all(feature = "real-execution", feature = "android-copy-commit-helper"),
    restricted_execution_copy_commit_helper
))]
use super::rom_approval::current_approval_ineligibility_reason;
use super::{
    adb_protocol::{
        format_remote_command_failure, parse_device_listing, AdbProtocolError, SelectedTransport,
    },
    adb_server::DirectAdbServer,
    reviewed::{CompletionEvidence, ExecutionResult, VerifiedRomTerminal},
    rom_approval::current_executable_sha256,
    safety_state::{
        OperationObligation, RemoteArtifactCleanup, RemoteRecoveryArtifactCleanup,
        RemoteWriterLockDisposition, RomOperationDescriptor, RomPhase, SafetyState, SettledOutcome,
        MAX_ROM_RECOVERY_EVIDENCE_BYTES,
    },
    CancellationToken, Engine, EngineError,
};
use crate::executor::copy_commit::{CopyEntryKind, ReviewedSourceTree};
use crate::{catalog_source::CatalogSnapshot, device_probe::DetectedDeviceFacts};

const MAX_REQUEST_BYTES: u64 = 64 * 1024;
const MAX_DESTINATION_MANIFEST_BYTES: usize = 16 * 1024 * 1024;
const REMOTE_JOURNAL_STATUS_PAGE_INVOCATIONS: usize = 16;
const MAX_REMOTE_JOURNAL_STATUS_PAGE_BYTES: usize = 8 * 1024;
/// Keeps operator-supplied legacy marker inventory checks bounded.
const MAX_ADDITIONAL_LEGACY_ROOTS: usize = 32;

/// Returns the review reason when recovery evidence exceeds its durable limit.
/// Omits oversized recovery data from review so Engine can report why admission is disabled.
fn bounded_review_recovery_evidence(
    recovery_evidence: &impl serde::Serialize,
    maximum_bytes: usize,
) -> Result<Option<serde_json::Value>, String> {
    let encoded = serde_json::to_vec(recovery_evidence)
        .map_err(|error| format!("cannot size ROM recovery evidence: {error}"))?;
    if encoded.len() > maximum_bytes {
        return Ok(None);
    }
    serde_json::from_slice(&encoded)
        .map(Some)
        .map_err(|error| format!("cannot preserve ROM recovery evidence: {error}"))
}

#[cfg(any(
    test,
    all(feature = "real-execution", feature = "android-copy-commit-helper"),
    restricted_execution_copy_commit_helper
))]
fn recovery_evidence_ineligibility_reason(encoded_bytes: usize) -> Option<String> {
    (encoded_bytes > MAX_ROM_RECOVERY_EVIDENCE_BYTES).then(|| {
        format!(
            "the reviewed ROM recovery evidence exceeds the {} MiB limit",
            MAX_ROM_RECOVERY_EVIDENCE_BYTES / (1024 * 1024)
        )
    })
}
const DEVICE_PROPERTY_COMMAND: &str = "printf 'SERIAL=%s\\nFINGERPRINT=%s\\nMANUFACTURER=%s\\nBRAND=%s\\nMODEL=%s\\nPRODUCT=%s\\nDEVICE=%s\\nBOARD=%s\\nHARDWARE=%s\\nABIS=%s\\nRELEASE=%s\\nSDK=%s\\n' \"$(getprop ro.serialno)\" \"$(getprop ro.build.fingerprint)\" \"$(getprop ro.product.manufacturer)\" \"$(getprop ro.product.brand)\" \"$(getprop ro.product.model)\" \"$(getprop ro.product.name)\" \"$(getprop ro.product.device)\" \"$(getprop ro.product.board)\" \"$(getprop ro.hardware)\" \"$(getprop ro.product.cpu.abilist)\" \"$(getprop ro.build.version.release)\" \"$(getprop ro.build.version.sdk)\"";
const DEVICE_AVD_IDENTITY_COMMAND: &str = "printf \"QEMU=%s\\nAVD_NAME=%s\\n\" \"$(getprop ro.kernel.qemu)\" \"$(getprop ro.boot.qemu.avd_name)\"";
const DEVICE_READ_ONLY_AUTHORITY_COMMAND: &str = "printf 'SERIAL=%s\\nFINGERPRINT=%s\\nMANUFACTURER=%s\\nBRAND=%s\\nMODEL=%s\\nPRODUCT=%s\\nDEVICE=%s\\nBOARD=%s\\nHARDWARE=%s\\n' \"$(getprop ro.serialno)\" \"$(getprop ro.build.fingerprint)\" \"$(getprop ro.product.manufacturer)\" \"$(getprop ro.product.brand)\" \"$(getprop ro.product.model)\" \"$(getprop ro.product.name)\" \"$(getprop ro.product.device)\" \"$(getprop ro.product.board)\" \"$(getprop ro.hardware)\"";
const DEVICE_MUTATION_AUTHORITY_COMMAND: &str = "printf \"SERIAL=%s\\nFINGERPRINT=%s\\nMANUFACTURER=%s\\nBRAND=%s\\nMODEL=%s\\nPRODUCT=%s\\nDEVICE=%s\\nBOARD=%s\\nHARDWARE=%s\\nQEMU=%s\\nAVD_NAME=%s\\n\" \"$(getprop ro.serialno)\" \"$(getprop ro.build.fingerprint)\" \"$(getprop ro.product.manufacturer)\" \"$(getprop ro.product.brand)\" \"$(getprop ro.product.model)\" \"$(getprop ro.product.name)\" \"$(getprop ro.product.device)\" \"$(getprop ro.product.board)\" \"$(getprop ro.hardware)\" \"$(getprop ro.kernel.qemu)\" \"$(getprop ro.boot.qemu.avd_name)\"";

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct EmulatorIdentityObservation {
    qemu_marker: String,
    avd_name: String,
}

impl EmulatorIdentityObservation {
    fn is_empty(&self) -> bool {
        self.qemu_marker.is_empty() && self.avd_name.is_empty()
    }

    fn is_controlled_fixture(&self) -> bool {
        self.qemu_marker == "1"
            && self.avd_name == crate::qualification_build::CONTROLLED_ROM_AVD_NAME
    }
}

fn device_identity_properties(facts: &DetectedDeviceFacts) -> String {
    format!(
        "SERIAL={}\nFINGERPRINT={}\nMANUFACTURER={}\nBRAND={}\nMODEL={}\nPRODUCT={}\nDEVICE={}\nBOARD={}\nHARDWARE={}\n",
        facts.serial.as_deref().unwrap_or_default(),
        facts.firmware_build.as_deref().unwrap_or_default(),
        facts.manufacturer.as_deref().unwrap_or_default(),
        facts.brand.as_deref().unwrap_or_default(),
        facts.model.as_deref().unwrap_or_default(),
        facts.product.as_deref().unwrap_or_default(),
        facts.device.as_deref().unwrap_or_default(),
        facts.board.as_deref().unwrap_or_default(),
        facts.hardware.as_deref().unwrap_or_default(),
    )
}

fn stable_device_identity_digest(facts: &DetectedDeviceFacts) -> String {
    hex::encode(Sha256::digest(device_identity_properties(facts).as_bytes()))
}

/// Builds a digest from Android device facts and the observed controlled AVD identity.
/// ADB server and transport identifiers stay in operation authority records because they can
/// change without changing the device.
fn controlled_avd_identity_matches(
    android_serial: Option<&str>,
    emulator_identity: &EmulatorIdentityObservation,
) -> bool {
    emulator_identity.is_controlled_fixture()
        && android_serial == Some(crate::qualification_build::CONTROLLED_ROM_ANDROID_SERIAL)
}

fn stable_target_identity_digest(
    facts: &DetectedDeviceFacts,
    emulator_identity: &EmulatorIdentityObservation,
) -> Result<String, String> {
    match emulator_identity.qemu_marker.as_str() {
        "1" if controlled_avd_identity_matches(facts.serial.as_deref(), emulator_identity) => {
            let mut properties = device_identity_properties(facts);
            properties.push_str(&format!(
                "QEMU={}\nAVD_NAME={}\n",
                emulator_identity.qemu_marker, emulator_identity.avd_name
            ));
            Ok(hex::encode(Sha256::digest(properties.as_bytes())))
        }
        "0" if emulator_identity.avd_name.is_empty() => Ok(stable_device_identity_digest(facts)),
        _ => Err("target identity is outside the controlled ROM scope".to_owned()),
    }
}

pub(super) fn service_authority_frame(
    operation_id: &str,
    uid: &str,
    context: &str,
    abi: &str,
    helper_digest: &str,
    properties: &str,
) -> Result<Vec<u8>, String> {
    if !valid_operation_id(operation_id)
        || uid.is_empty()
        || !uid.bytes().all(|byte| byte.is_ascii_digit())
        || context.is_empty()
        || context.contains([' ', '\r', '\n', '\0'])
        || abi.is_empty()
        || abi.contains([' ', '\r', '\n', '\0'])
        || (!helper_digest.is_empty()
            && (helper_digest.len() != 64
                || !helper_digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))))
        || !properties.ends_with('\n')
        || properties.len() > 1500
        || properties.contains(['\r', '\0'])
    {
        return Err("mutation service authority observation is malformed".to_owned());
    }
    let frame = format!(
        "AUTH {operation_id} uid={uid} context={context} abi={abi} helper={helper_digest}\n{properties}AUTH-END {operation_id}\n"
    )
    .into_bytes();
    if frame.len() > 2048 {
        return Err("mutation service authority frame exceeds its bound".to_owned());
    }
    Ok(frame)
}

const ROM_WRITER_LOCK_PATH: &str = "/data/local/tmp/.emuchef-rom-writer";
const ROM_WRITER_MUTEX_PATH: &str = "/data/local/tmp/.emuchef-rom-writer.mutex";
const ROM_REMOTE_ROOT_PREFIX: &str = "/data/local/tmp/emuchef-rom-";
const ANDROID_TOYBOX_FLOCK_MIN_API_LEVEL: u32 = 28;
const ROM_JOURNAL_PARENT_PATH: &str = "/data/local/tmp/.emuchef-rom-journals";

fn remote_transaction_record(
    snapshot: &ReviewSnapshot,
    helper_abi: &str,
    helper_sha256: &str,
) -> Result<String, String> {
    let recovery_evidence_digest = recovery_snapshot_digest(snapshot)?;
    remote_transaction_record_with_recovery_digest(
        snapshot,
        helper_abi,
        helper_sha256,
        &recovery_evidence_digest,
    )
}

fn remote_transaction_record_with_recovery_digest(
    snapshot: &ReviewSnapshot,
    helper_abi: &str,
    helper_sha256: &str,
    recovery_evidence_digest: &str,
) -> Result<String, String> {
    if !is_sha256(recovery_evidence_digest) {
        return Err("ROM recovery snapshot digest is malformed".to_owned());
    }
    let stable_identity_digest =
        stable_target_identity_digest(&snapshot.device_facts, &snapshot.emulator_identity)?;
    let mut record = serde_json::json!({
        "operationId": snapshot.operation_id,
        "writerOwnerId": writer_owner_id(snapshot),
        "profileId": snapshot.profile_id,
        "stableDeviceIdentitySha256": stable_identity_digest,
        "adbServerIdentitySha256": snapshot.server_identity_digest,
        "transportId": snapshot.transport_id,
        "selectedRoot": snapshot.selected_root,
        "selectedRootIdentity": snapshot.selected_root_identity,
        "setupLocation": snapshot.setup_location,
        "destination": snapshot.destination,
        "sourceManifestSha256": snapshot.source_manifest_digest,
        "helperSha256": helper_sha256,
        "helperAbi": helper_abi,
        "recoveryEvidenceSha256": recovery_evidence_digest,
    });
    if !snapshot.recovery_directory.is_empty() {
        record["recoveryDirectory"] = serde_json::json!(snapshot.recovery_directory);
    }
    serde_json::to_string(&record)
        .map_err(|error| format!("cannot encode remote ROM transaction record: {error}"))
}

fn recovery_snapshot_digest(snapshot: &ReviewSnapshot) -> Result<String, String> {
    let mut evidence = serde_json::to_value(snapshot)
        .map_err(|error| format!("cannot encode ROM recovery snapshot: {error}"))?;
    recovery_snapshot_digest_from_persisted_value(&mut evidence)
}

/// Hashes stored recovery evidence without changing its JSON field order.
///
/// The remote transaction identity includes the snapshot's persisted field
/// order. The `serde_json` `preserve_order` feature keeps it intact so
/// reconciliation can validate older records after the typed model changes.
fn recovery_snapshot_digest_from_persisted_value(evidence: &mut Value) -> Result<String, String> {
    let object = evidence
        .as_object_mut()
        .ok_or_else(|| "ROM recovery snapshot is not an object".to_owned())?;
    match object.get("recovery_directory") {
        None => {}
        Some(Value::String(path)) if path.is_empty() => {
            object.remove("recovery_directory");
        }
        Some(Value::String(_)) => {}
        Some(_) => return Err("ROM recovery directory is malformed".to_owned()),
    }
    digest_json(evidence)
}

/// Builds the post-authorization preamble that creates a missing mutex and locks it before READY.
fn remote_writer_mutex_preamble() -> String {
    let mutex_path = shell_quote(ROM_WRITER_MUTEX_PATH);
    format!(
        "umask 077; \
         (set -C; : > {mutex_path}) 2>/dev/null || :; \
         test -f {mutex_path} && test ! -L {mutex_path} || exit 117; \
         mutex_identity=$(toybox stat -c '%d:%i:%u:%a' {mutex_path}) || exit 118; \
         case \"$mutex_identity\" in *:2000:600) ;; *) exit 119 ;; esac; \
         exec 9< {mutex_path} || exit 120; \
         mutex_fd_identity=$(toybox stat -L -c '%d:%i:%u:%a' /proc/$$/fd/9) || exit 121; \
         mutex_path_identity=$(toybox stat -c '%d:%i:%u:%a' {mutex_path}) || exit 122; \
         test \"$mutex_identity\" = \"$mutex_fd_identity\" && \
         test \"$mutex_fd_identity\" = \"$mutex_path_identity\" || exit 123; \
         toybox flock -n -x 9 9<&9 || exit 124; \
         mutex_path_identity_after_lock=$(toybox stat -c '%d:%i:%u:%a' {mutex_path}) || exit 125; \
         test \"$mutex_fd_identity\" = \"$mutex_path_identity_after_lock\" || exit 126; \
         : EMUCHEF_WRITER_MUTEX; "
    )
}

fn android_writer_mutex_supported(api_level: Option<i64>) -> bool {
    api_level.is_some_and(|level| level >= i64::from(ANDROID_TOYBOX_FLOCK_MIN_API_LEVEL))
}

fn target_authority_digest(snapshot: &ReviewSnapshot) -> Result<String, String> {
    let mut authority = serde_json::json!({
        "adbServerIdentitySha256": snapshot.server_identity_digest,
        "stableDeviceIdentitySha256": stable_target_identity_digest(
            &snapshot.device_facts,
            &snapshot.emulator_identity,
        )?,
        "transportId": snapshot.transport_id,
        "selectedRoot": snapshot.selected_root,
        "selectedRootIdentity": snapshot.selected_root_identity,
        "profileId": snapshot.profile_id,
        "setupLocation": snapshot.setup_location,
        "destinationEntries": snapshot.destination_entries,
        "destinationManifest": snapshot.destination_manifest,
    });
    if !snapshot.recovery_directory.is_empty() {
        authority["recoveryDirectory"] = serde_json::json!(snapshot.recovery_directory);
    }
    if let Some(adb_executable_path) = &snapshot.adb_executable_path {
        authority["adbExecutablePath"] = serde_json::json!(adb_executable_path);
    }
    if !snapshot.selected_volume_identity_token.is_empty()
        || !snapshot.selected_volume_continuity_token.is_empty()
    {
        authority["selectedVolumeIdentityToken"] =
            serde_json::json!(snapshot.selected_volume_identity_token);
        authority["selectedVolumeContinuityToken"] =
            serde_json::json!(snapshot.selected_volume_continuity_token);
    }
    digest_json(&authority)
}

fn remote_transaction_record_digest(
    snapshot: &ReviewSnapshot,
    helper_abi: &str,
    helper_sha256: &str,
    persisted_recovery_evidence: &Value,
) -> Result<String, String> {
    let persisted_snapshot = persisted_recovery_evidence
        .get("snapshot")
        .ok_or_else(|| "stored ROM recovery evidence has no snapshot".to_owned())?;
    let mut persisted_snapshot = persisted_snapshot.clone();
    let recovery_evidence_digest =
        recovery_snapshot_digest_from_persisted_value(&mut persisted_snapshot)?;
    let record = remote_transaction_record_with_recovery_digest(
        snapshot,
        helper_abi,
        helper_sha256,
        &recovery_evidence_digest,
    )?;
    Ok(transaction_record_digest(&record))
}

fn transaction_record_digest(record: &str) -> String {
    let mut encoded = record.as_bytes().to_vec();
    encoded.push(b'\n');
    hex::encode(Sha256::digest(encoded))
}

fn journaled_mutation_command(
    command: &str,
    top_operation_id: &str,
    owner_id: &str,
    invocation_id: &str,
    phase: &str,
    transaction_digest: &str,
) -> Result<String, String> {
    if !valid_operation_id(top_operation_id)
        || !valid_writer_owner_id(owner_id)
        || !valid_operation_id(invocation_id)
        || !is_sha256(transaction_digest)
        || !matches!(phase, "publish-file" | "publish-directory")
    {
        return Err("remote ROM journal identity is malformed".to_owned());
    }
    let journal_root = format!("{ROM_JOURNAL_PARENT_PATH}/{top_operation_id}");
    let owner_dir = format!("{ROM_WRITER_LOCK_PATH}/active");
    let owner_path = format!("{owner_dir}/owner.v1");
    let transaction_path = format!("{journal_root}/transaction.v1");
    let started_path = format!("{journal_root}/invocation-{invocation_id}.started");
    let started_temp_path = format!("{started_path}.tmp");
    let terminal_path = format!("{journal_root}/invocation-{invocation_id}.terminal");
    let terminal_temp_path = format!("{terminal_path}.tmp");
    let writer_lock = shell_quote(ROM_WRITER_LOCK_PATH);
    let owner_dir = shell_quote(&owner_dir);
    let owner_path = shell_quote(&owner_path);
    let owner_record = shell_quote(&writer_owner_record(
        top_operation_id,
        owner_id,
        transaction_digest,
    ));
    let transaction_path = shell_quote(&transaction_path);
    let started_path = shell_quote(&started_path);
    let started_temp_path = shell_quote(&started_temp_path);
    let terminal_path = shell_quote(&terminal_path);
    let terminal_temp_path = shell_quote(&terminal_temp_path);
    let operation = shell_quote(top_operation_id);
    let owner = shell_quote(owner_id);
    let digest = shell_quote(transaction_digest);
    let invocation = shell_quote(invocation_id);
    let started_record = shell_quote(&invocation_started_record(
        top_operation_id,
        owner_id,
        transaction_digest,
        invocation_id,
        phase,
    ));
    Ok(format!(
        "test -d {writer_lock} && test ! -L {writer_lock} || exit 90; \
         test -d {owner_dir} && test ! -L {owner_dir} || exit 91; \
         test -f {owner_path} && test ! -L {owner_path} || exit 92; \
         test \"$(cat {owner_path})\" = {owner_record} || exit 93; \
         test -f {transaction_path} && test ! -L {transaction_path} || exit 94; \
         recorded_digest=$(sha256sum {transaction_path} | cut -d ' ' -f 1) || exit 95; \
         test \"$recorded_digest\" = {digest} || exit 96; \
         test ! -e {started_path} && test ! -L {started_path} && \
         test ! -e {started_temp_path} && test ! -L {started_temp_path} || exit 97; \
         test ! -e {terminal_path} && test ! -L {terminal_path} && \
         test ! -e {terminal_temp_path} && test ! -L {terminal_temp_path} || exit 98; \
         printf '%s\\n' {started_record} > {started_temp_path} || exit 99; \
         sync || exit 100; \
         mv {started_temp_path} {started_path} || exit 101; \
         sync || exit 102; \
         {command}; status=$?; \
         printf 'TERMINAL %s %s %s %s %s\\n' {operation} {owner} {digest} {invocation} \"$status\" > {terminal_temp_path} || exit 103; \
         sync || exit 104; \
         mv {terminal_temp_path} {terminal_path} || exit 105; \
         sync || exit 106; \
         exit \"$status\""
    ))
}

fn recovery_invocation_ids(snapshot: &ReviewSnapshot) -> Result<Vec<String>, String> {
    if snapshot.source_entries.len() != snapshot.destination_entries.len()
        || !valid_operation_id(&snapshot.operation_id)
    {
        return Err("stored ROM manifest cannot reconstruct helper invocations".to_owned());
    }
    let mut ids = vec![format!("{}-bootstrap", snapshot.operation_id)];
    for (index, (source, _)) in snapshot
        .source_entries
        .iter()
        .zip(&snapshot.destination_entries)
        .enumerate()
    {
        if source.kind == CopyEntryKind::File {
            ids.push(format!("{}-f{index:06}", snapshot.operation_id));
        }
    }
    let directories =
        ordered_directory_entries(&snapshot.source_entries, &snapshot.destination_entries);
    for (directory_index, (_, destination)) in directories.iter().enumerate() {
        let destination = *destination;
        let file_descendant = snapshot.destination_entries.iter().any(|entry| {
            entry.kind == CopyEntryKind::File
                && entry
                    .relative_path
                    .strip_prefix(&destination.relative_path)
                    .is_some_and(|suffix| suffix.starts_with('/'))
        });
        if matches!(&destination.state, DestinationEntryState::Absent) && !file_descendant {
            ids.push(format!("{}-d{directory_index:06}", snapshot.operation_id));
        }
    }
    ids.push(format!("{}-cleanup", snapshot.operation_id));
    Ok(ids)
}

/// Returns directories in the order used for helper dispatch and recovery IDs.
fn ordered_directory_entries<'a>(
    source_entries: &'a [ReviewedSourceEntry],
    destination_entries: &'a [ReviewedDestinationEntry],
) -> Vec<(&'a ReviewedSourceEntry, &'a ReviewedDestinationEntry)> {
    let mut directories = source_entries
        .iter()
        .zip(destination_entries)
        .filter(|(source, _)| source.kind == CopyEntryKind::Directory)
        .collect::<Vec<_>>();
    directories.sort_by_key(|(_, destination)| {
        (
            destination.relative_path.matches('/').count(),
            destination.relative_path.clone(),
        )
    });
    directories
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RemoteJournalObservation {
    artifact_cleanup: RemoteArtifactCleanup,
    recovery_artifact_cleanup: RemoteRecoveryArtifactCleanup,
    writer_lock_disposition: RemoteWriterLockDisposition,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RemoteWriterOwner {
    operation_id: String,
    owner_id: String,
    transaction_digest: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SettledRemoteOwnerProof {
    operation_id: String,
    owner_id: String,
    transaction_digest: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RemotePublishStatus {
    protocol_version: u8,
    phase: String,
    relative_path: String,
    recovery_path: Option<String>,
    source_sha256: String,
    source_length: u64,
    original_sha256: String,
    original_length: u64,
    stage_name: Option<String>,
    staged_identity: Option<String>,
    original_name: Option<String>,
    original_identity: Option<String>,
    result_sha256: String,
    result_length: u64,
    write_state: String,
    flush_state: String,
    exchange_supported: Option<bool>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum RemoteRecoveryFile {
    Absent,
    Present {
        identity: String,
        length: u64,
        sha256: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RemotePublishEvidence {
    status: Option<RemotePublishStatus>,
    recovery_root_present: bool,
    staged_file: RemoteRecoveryFile,
    original_file: RemoteRecoveryFile,
    probe_exchange_target: Option<RemoteRecoveryFile>,
    probe_noreplace_target: Option<RemoteRecoveryFile>,
}

struct RemoteJournalStatusPages {
    observation: RemoteJournalObservation,
    journal_record: String,
    recovery_evidence: BTreeMap<String, RemotePublishEvidence>,
    status_text: String,
}

/// Confirms that the durable phase log proves no remote writer command was dispatched.
fn phase_proves_no_remote_dispatch<E>(phase: Result<Option<RomPhase>, E>) -> bool {
    matches!(phase, Ok(None))
}

/// Returns normalized journal and helper recovery rows without the query nonce.
fn remote_status_evidence_records(output: &str) -> Option<Vec<&str>> {
    let mut ready_records = 0;
    let mut journal_records = Vec::new();
    let mut supplemental_records = Vec::new();
    for line in output.lines() {
        if line.starts_with("READY ") {
            ready_records += 1;
        } else if line.starts_with("JOURNAL ") {
            journal_records.push(line);
        } else if line.starts_with("PUBLISH_STATUS ")
            || line.starts_with("RECOVERY_ROOT ")
            || line.starts_with("RECOVERY_FILE ")
        {
            supplemental_records.push(line);
        } else {
            return None;
        }
    }
    if ready_records == 0
        || journal_records.is_empty()
        || journal_records
            .iter()
            .any(|record| *record != journal_records[0])
    {
        return None;
    }
    supplemental_records.sort_unstable();
    let mut records = Vec::with_capacity(supplemental_records.len() + 1);
    records.push(journal_records[0].trim());
    records.extend(supplemental_records.into_iter().map(str::trim));
    Some(records)
}

/// Returns the JOURNAL row without per-query READY correlation data.
fn remote_journal_record_line(output: &str) -> Option<&str> {
    remote_status_evidence_records(output)?.first().copied()
}

struct ReconciliationEvidence<'a> {
    stable_device_identity: &'a str,
    selected_root_identity: &'a str,
    transaction_digest: &'a str,
    first_status: &'a str,
    second_status: &'a str,
    destination_manifest: &'a serde_json::Value,
    outcome: &'a str,
    cleanup_name: &'a str,
    recovery_cleanup_name: &'a str,
    recovery_directory: &'a str,
    lock_name: &'a str,
}

/// Hashes journal and recovery evidence; current server and transport stay in the report.
fn reconciliation_evidence_digest(evidence: &ReconciliationEvidence<'_>) -> Result<String, String> {
    let first_records = remote_status_evidence_records(evidence.first_status)
        .ok_or_else(|| "remote evidence before readback is malformed".to_owned())?;
    let second_records = remote_status_evidence_records(evidence.second_status)
        .ok_or_else(|| "remote evidence after readback is malformed".to_owned())?;
    digest_json(&serde_json::json!({
        "stableDeviceIdentitySha256": evidence.stable_device_identity,
        "selectedRootIdentity": evidence.selected_root_identity,
        "remoteTransactionSha256": evidence.transaction_digest,
        "remoteEvidenceRecordsBeforeReadback": first_records,
        "remoteEvidenceRecordsAfterReadback": second_records,
        "destinationManifest": evidence.destination_manifest,
        "outcome": evidence.outcome,
        "remoteArtifactCleanup": evidence.cleanup_name,
        "remoteRecoveryArtifactCleanup": evidence.recovery_cleanup_name,
        "recoveryDirectory": evidence.recovery_directory,
        "remoteWriterLockDisposition": evidence.lock_name,
    }))
}

fn invocation_phase(operation_id: &str, invocation_id: &str) -> Option<&'static str> {
    if invocation_id == format!("{operation_id}-bootstrap") {
        Some("bootstrap")
    } else if invocation_id == format!("{operation_id}-cleanup") {
        Some("cleanup")
    } else if invocation_id
        .strip_prefix(&format!("{operation_id}-f"))
        .is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        })
    {
        Some("publish-file")
    } else if invocation_id
        .strip_prefix(&format!("{operation_id}-d"))
        .is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        })
    {
        Some("publish-directory")
    } else {
        None
    }
}

/// Builds bounded journal queries while retaining shared lifecycle invocations in each page.
fn reconciliation_status_invocation_batches(
    operation_id: &str,
    invocation_ids: &[String],
) -> Result<Vec<Vec<String>>, String> {
    let mut file_invocations = Vec::new();
    for invocation_id in invocation_ids {
        match invocation_phase(operation_id, invocation_id) {
            Some("publish-file") => file_invocations.push(invocation_id.clone()),
            Some(_) => {}
            None => return Err("remote ROM invocation identity is malformed".to_owned()),
        }
    }

    if file_invocations.is_empty() {
        return Ok(vec![invocation_ids.to_vec()]);
    }

    let mut batches = Vec::new();
    for file_page in file_invocations.chunks(REMOTE_JOURNAL_STATUS_PAGE_INVOCATIONS) {
        let selected_files = file_page.iter().cloned().collect::<BTreeSet<_>>();
        let batch = invocation_ids
            .iter()
            .filter(|invocation_id| {
                invocation_phase(operation_id, invocation_id) != Some("publish-file")
                    || selected_files.contains(*invocation_id)
            })
            .cloned()
            .collect();
        batches.push(batch);
    }
    Ok(batches)
}

/// Compresses consecutive six digit invocation indexes without changing their order or identity.
fn compact_invocation_suffixes(
    operation_id: &str,
    invocation_ids: &[String],
) -> Result<String, String> {
    let prefix = format!("{operation_id}-");
    let mut suffixes = Vec::with_capacity(invocation_ids.len());
    let mut unique_suffixes = BTreeSet::new();
    for invocation_id in invocation_ids {
        if invocation_phase(operation_id, invocation_id).is_none() {
            return Err("remote ROM invocation identity is malformed".to_owned());
        }
        let suffix = invocation_id
            .strip_prefix(&prefix)
            .ok_or_else(|| "remote ROM invocation identity is malformed".to_owned())?;
        if !unique_suffixes.insert(suffix.to_owned()) {
            return Err("remote ROM invocation identity is duplicated".to_owned());
        }
        suffixes.push(suffix);
    }

    let mut compacted = Vec::with_capacity(suffixes.len());
    let mut index = 0;
    while index < suffixes.len() {
        let suffix = suffixes[index];
        let Some((kind, digits)) = indexed_invocation_suffix(suffix) else {
            compacted.push(suffix.to_owned());
            index += 1;
            continue;
        };
        let mut end = index + 1;
        let mut previous = digits.parse::<u32>().expect("six digits fit in u32");
        while end < suffixes.len() {
            let Some((next_kind, next_digits)) = indexed_invocation_suffix(suffixes[end]) else {
                break;
            };
            let next = next_digits.parse::<u32>().expect("six digits fit in u32");
            if next_kind != kind || next != previous + 1 {
                break;
            }
            previous = next;
            end += 1;
        }
        if end - index > 1 {
            compacted.push(format!("{kind}{digits}-{:06}", previous));
        } else {
            compacted.push(suffix.to_owned());
        }
        index = end;
    }

    Ok(compacted
        .iter()
        .map(|suffix| shell_quote(suffix))
        .collect::<Vec<_>>()
        .join(" "))
}

fn indexed_invocation_suffix(suffix: &str) -> Option<(char, &str)> {
    let (kind, digits) = suffix.split_at(1);
    let kind = kind.chars().next()?;
    if !matches!(kind, 'f' | 'd')
        || digits.len() != 6
        || !digits.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some((kind, digits))
}

fn writer_owner_directory(writer_lock: &str, owner_id: &str) -> String {
    format!("{writer_lock}.staged-owner-{owner_id}")
}

fn writer_owner_record(operation_id: &str, owner_id: &str, transaction_digest: &str) -> String {
    format!("OWNER {operation_id} {owner_id} {transaction_digest}")
}

fn invocation_started_record(
    operation_id: &str,
    owner_id: &str,
    transaction_digest: &str,
    invocation_id: &str,
    phase: &str,
) -> String {
    format!("DISPATCH {operation_id} {owner_id} {transaction_digest} {invocation_id} {phase}")
}

fn invocation_terminal_record(
    operation_id: &str,
    owner_id: &str,
    transaction_digest: &str,
    invocation_id: &str,
) -> String {
    format!("TERMINAL {operation_id} {owner_id} {transaction_digest} {invocation_id} 0")
}

/// Moves the matching active owner record into its unique retired archive.
fn writer_lock_release_script(
    writer_lock_path: &str,
    operation_id: &str,
    owner_id: &str,
    transaction_digest: &str,
) -> String {
    let writer_lock = shell_quote(writer_lock_path);
    let active_owner_dir = shell_quote(&format!("{writer_lock_path}/active"));
    let owner_path = shell_quote(&format!("{writer_lock_path}/active/owner.v1"));
    let owner_record = shell_quote(&writer_owner_record(
        operation_id,
        owner_id,
        transaction_digest,
    ));
    let retired_owner_dir = shell_quote(&format!("{writer_lock_path}.retired-owner-{owner_id}"));
    format!(
        "rom_record_matches() {{ printf '%s\\n' \"$2\" | cmp - \"$1\" >/dev/null 2>&1; }}; \\
         writer_lock_disposition=retained; \\
         if test ! -e {writer_lock} && test ! -L {writer_lock}; then writer_lock_disposition=released; \\
         elif test -d {writer_lock} && test ! -L {writer_lock}; then \\
           if test -d {active_owner_dir} && test ! -L {active_owner_dir} && \\
             test -f {owner_path} && test ! -L {owner_path} && \\
             rom_record_matches {owner_path} {owner_record}; then \\
             owner_contents_valid=1; \\
             for owner_entry in {active_owner_dir}/* {active_owner_dir}/.[!.]* {active_owner_dir}/..?*; do \\
               test -e \"$owner_entry\" || test -L \"$owner_entry\" || continue; \\
               if [ \"$owner_entry\" != {owner_path} ]; then owner_contents_valid=0; fi; \\
             done; \\
             if [ \"$owner_contents_valid\" = 1 ] && \\
               test ! -e {retired_owner_dir} && test ! -L {retired_owner_dir} && \\
               toybox mv {active_owner_dir} {retired_owner_dir} && sync; then \\
               writer_lock_disposition=released; \\
             fi; \\
           elif test ! -e {active_owner_dir} && test ! -L {active_owner_dir}; then \\
             lock_entries=0; \\
             for lock_entry in {writer_lock}/* {writer_lock}/.[!.]* {writer_lock}/..?*; do \\
               test -e \"$lock_entry\" || test -L \"$lock_entry\" || continue; \\
               lock_entries=$((lock_entries + 1)); \\
             done; \\
             if [ \"$lock_entries\" = 0 ]; then writer_lock_disposition=released; fi; \\
           fi; \\
         fi"
    )
}

/// Shares exact record-framing checks across writer and recovery shell scripts.
fn remote_record_matching_shell() -> &'static str {
    r#"rom_record_matches() {
  printf '%s\n' "$2" | cmp - "$1" >/dev/null 2>&1
}
rom_legacy_record_matches() {
  printf '%s' "$2" | cmp - "$1" >/dev/null 2>&1
}
rom_recovery_record_matches() {
  case "$3" in
    canonical) rom_record_matches "$1" "$2" ;;
    legacy) rom_legacy_record_matches "$1" "$2$legacy_newline_suffix" ;;
    either) rom_record_matches "$1" "$2" || rom_legacy_record_matches "$1" "$2$legacy_newline_suffix" ;;
    *) return 1 ;;
  esac
}
legacy_newline_suffix='\n'
escaped_newline_suffix=$legacy_newline_suffix"#
}

/// Verifies canonical LF and legacy escaped-newline transaction records.
fn transaction_record_encoding_shell() -> &'static str {
    r#"rom_transaction_encoding() {
  rom_transaction_path=$1
  rom_expected_digest=$2
  rom_recorded_digest=$(sha256sum "$rom_transaction_path" | cut -d ' ' -f 1) || return 1
  rom_transaction_record=$(cat "$rom_transaction_path") || return 1
  rom_recorded_length=$(wc -c < "$rom_transaction_path") || return 1
  rom_record_length=$(printf '%s' "$rom_transaction_record" | wc -c) || return 1
  if [ "$rom_recorded_digest" = "$rom_expected_digest" ]; then
    test "$rom_recorded_length" -eq "$((rom_record_length + 1))" || return 1
    printf '%s' canonical
    return 0
  fi
  case "$rom_transaction_record" in
    *"$legacy_newline_suffix")
      rom_normalized_record=${rom_transaction_record%"$legacy_newline_suffix"}
      rom_normalized_length=$(printf '%s' "$rom_normalized_record" | wc -c) || return 1
      test "$rom_recorded_length" -eq "$((rom_normalized_length + 2))" || return 1
      rom_normalized_hash=$(printf '%s\n' "$rom_normalized_record" | sha256sum) || return 1
      rom_normalized_digest=${rom_normalized_hash%% *}
      test "$rom_normalized_digest" = "$rom_expected_digest" || return 1
      printf '%s' legacy
      ;;
    *) return 1 ;;
  esac
}"#
}

/// Validates transaction-bound owner records before publishing or retiring lock directories.
/// Owner and transaction records must share an exact supported encoding.
/// Legacy phase records are accepted only when their transaction digest verifies.
#[cfg(test)]
fn writer_lock_takeover_script(
    writer_lock_path: &str,
    remote_root_prefix_path: &str,
    journal_parent_path: &str,
    new_operation_id: &str,
    new_owner_id: &str,
    new_transaction_digest: &str,
) -> String {
    writer_lock_takeover_script_with_proof(
        writer_lock_path,
        remote_root_prefix_path,
        journal_parent_path,
        new_operation_id,
        new_owner_id,
        new_transaction_digest,
        None,
    )
}

fn writer_lock_takeover_script_with_proof(
    writer_lock_path: &str,
    remote_root_prefix_path: &str,
    journal_parent_path: &str,
    new_operation_id: &str,
    new_owner_id: &str,
    new_transaction_digest: &str,
    settled_owner_proof: Option<&SettledRemoteOwnerProof>,
) -> String {
    let writer_lock = shell_quote(writer_lock_path);
    let active_owner_dir = shell_quote(&format!("{writer_lock_path}/active"));
    let staged_owner_dir = shell_quote(&writer_owner_directory(writer_lock_path, new_owner_id));
    let remote_root_prefix = shell_quote(remote_root_prefix_path);
    let journal_parent = shell_quote(journal_parent_path);
    let new_journal = shell_quote(&format!("{journal_parent_path}/{new_operation_id}"));
    let new_transaction_path = shell_quote(&format!(
        "{journal_parent_path}/{new_operation_id}/transaction.v1"
    ));
    let new_bootstrap_id = format!("{new_operation_id}-bootstrap");
    let new_bootstrap_started = shell_quote(&format!(
        "{journal_parent_path}/{new_operation_id}/invocation-{new_bootstrap_id}.started"
    ));
    let new_owner_record = shell_quote(&writer_owner_record(
        new_operation_id,
        new_owner_id,
        new_transaction_digest,
    ));
    let new_bootstrap_record = shell_quote(&invocation_started_record(
        new_operation_id,
        new_owner_id,
        new_transaction_digest,
        &new_bootstrap_id,
        "bootstrap",
    ));
    let new_digest = shell_quote(new_transaction_digest);
    let transaction_encoding_shell = transaction_record_encoding_shell();
    let record_matching_shell = remote_record_matching_shell();
    let staged_owner_prefix = shell_quote(&format!("{writer_lock_path}.staged-owner-"));
    let retired_owner_prefix = shell_quote(&format!("{writer_lock_path}.retired-owner-"));
    let new_retired_owner_dir =
        shell_quote(&format!("{writer_lock_path}.retired-owner-{new_owner_id}"));
    let settled_operation_id =
        shell_quote(settled_owner_proof.map_or("", |proof| proof.operation_id.as_str()));
    let settled_owner_id =
        shell_quote(settled_owner_proof.map_or("", |proof| proof.owner_id.as_str()));
    let settled_transaction_digest =
        shell_quote(settled_owner_proof.map_or("", |proof| proof.transaction_digest.as_str()));
    format!(
        r#"{record_matching_shell}
{transaction_encoding_shell}
settled_operation_id={settled_operation_id}
settled_owner_id={settled_owner_id}
settled_transaction_digest={settled_transaction_digest}
toybox mkdir -p {writer_lock} || exit 109
test -d {writer_lock} && test ! -L {writer_lock} || exit 110
for lock_entry in {writer_lock}/* {writer_lock}/.[!.]* {writer_lock}/..?*; do
  test -e "$lock_entry" || test -L "$lock_entry" || continue
  test "$lock_entry" = {active_owner_dir} || exit 110
done
test ! -e {new_retired_owner_dir} && test ! -L {new_retired_owner_dir} || exit 110
test -d {staged_owner_dir} && test ! -L {staged_owner_dir} || exit 111
test -f {staged_owner_dir}/owner.v1 && test ! -L {staged_owner_dir}/owner.v1 || exit 112
test -d {new_journal} && test ! -L {new_journal} || exit 116
test -f {new_transaction_path} && test ! -L {new_transaction_path} || exit 117
new_transaction_encoding=$(rom_transaction_encoding {new_transaction_path} {new_digest}) || exit 118
new_later_record_encoding=canonical
if [ "$new_transaction_encoding" = legacy ]; then new_later_record_encoding=either; fi
if ! rom_recovery_record_matches {staged_owner_dir}/owner.v1 {new_owner_record} "$new_transaction_encoding"; then
  printf '%s\n' 'staged owner record mismatch before lock publication' >&2
  exit 114
fi
for staged_entry in {staged_owner_dir}/* {staged_owner_dir}/.[!.]* {staged_owner_dir}/..?*; do
  test -e "$staged_entry" || test -L "$staged_entry" || continue
  test "$staged_entry" = {staged_owner_dir}/owner.v1 || exit 115
done
toybox grep -Fq "\"operationId\":\"{new_operation_id}\"" {new_transaction_path} || exit 120
toybox grep -Fq "\"writerOwnerId\":\"{new_owner_id}\"" {new_transaction_path} || exit 121
test -f {new_bootstrap_started} && test ! -L {new_bootstrap_started} || exit 122
rom_recovery_record_matches {new_bootstrap_started} {new_bootstrap_record} "$new_later_record_encoding" || exit 123
validated_foreign_staged_owners=
for staged_entry in {writer_lock}.staged-owner-*; do
  test -e "$staged_entry" || test -L "$staged_entry" || continue
  test "$staged_entry" = {staged_owner_dir} && continue
  test -d "$staged_entry" && test ! -L "$staged_entry" || exit 170
  test -f "$staged_entry/owner.v1" && test ! -L "$staged_entry/owner.v1" || exit 171
  candidate_owner_record=$(cat "$staged_entry/owner.v1") || exit 172
  candidate_owner_legacy=0
  case "$candidate_owner_record" in
    *"$legacy_newline_suffix")
      candidate_owner_record=${{candidate_owner_record%"$legacy_newline_suffix"}}
      candidate_owner_legacy=1 ;;
  esac
  set -f
  set -- $candidate_owner_record
  test "$#" -eq 4 && test "$1" = OWNER || exit 173
  candidate_operation_id=$2
  candidate_owner_id=$3
  candidate_digest=$4
  expected_candidate_record="OWNER $candidate_operation_id $candidate_owner_id $candidate_digest"
  if [ "$candidate_owner_legacy" = 1 ]; then
    expected_legacy_candidate_record="$expected_candidate_record$legacy_newline_suffix"
    rom_legacy_record_matches "$staged_entry/owner.v1" "$expected_legacy_candidate_record" || exit 174
  else
    rom_record_matches "$staged_entry/owner.v1" "$expected_candidate_record" || exit 174
  fi
  case "$candidate_operation_id" in rom-????????????????????????????????) ;; *) exit 175 ;; esac
  case "$candidate_operation_id" in rom-*[!0-9a-f]*) exit 175 ;; esac
  case "$candidate_owner_id" in
    writer-*) candidate_owner_token=$(printf '%s' "$candidate_owner_id" | sed 's/^writer-//'); writer_token=1 ;;
    rom-*) candidate_owner_token=$(printf '%s' "$candidate_owner_id" | sed 's/^rom-//'); writer_token=0 ;;
    *) exit 176 ;;
  esac
  case "$candidate_owner_token" in ''|*[!0-9a-f]*) exit 176 ;; esac
  candidate_owner_token_length=$(printf '%s' "$candidate_owner_token" | wc -c)
  if test "$writer_token" -eq 1; then
    test "$candidate_owner_token_length" -eq 32 || test "$candidate_owner_token_length" -eq 64 || exit 176
  else
    test "$candidate_owner_token_length" -eq 32 || exit 176
  fi
  case "$candidate_digest" in ''|*[!0-9a-f]*) exit 177 ;; esac
  test "$(printf '%s' "$candidate_digest" | wc -c)" -eq 64 || exit 177
  test "$candidate_owner_id" != {new_owner_id} && test "$candidate_operation_id" != {new_operation_id} || exit 178
  expected_staged_dir={staged_owner_prefix}$candidate_owner_id
  test "$staged_entry" = "$expected_staged_dir" || exit 179
  set +f
  for owner_entry in "$staged_entry"/* "$staged_entry"/.[!.]* "$staged_entry"/..?*; do
    test -e "$owner_entry" || test -L "$owner_entry" || continue
    test "$owner_entry" = "$staged_entry/owner.v1" || exit 180
  done
  candidate_journal={journal_parent}/$candidate_operation_id
  test -d "$candidate_journal" && test ! -L "$candidate_journal" || exit 181
  candidate_transaction_path="$candidate_journal/transaction.v1"
  test -f "$candidate_transaction_path" && test ! -L "$candidate_transaction_path" || exit 182
candidate_transaction_encoding=$(rom_transaction_encoding "$candidate_transaction_path" "$candidate_digest") || exit 184
candidate_transaction_legacy=0
if [ "$candidate_transaction_encoding" = legacy ]; then candidate_transaction_legacy=1; fi
  test "$candidate_transaction_legacy" = "$candidate_owner_legacy" || exit 184
candidate_later_record_encoding=canonical
if [ "$candidate_transaction_legacy" = 1 ]; then candidate_later_record_encoding=either; fi
  toybox grep -Fq "\"operationId\":\"$candidate_operation_id\"" "$candidate_transaction_path" || exit 185
  toybox grep -Fq "\"writerOwnerId\":\"$candidate_owner_id\"" "$candidate_transaction_path" || exit 186
  candidate_bootstrap_id="$candidate_operation_id-bootstrap"
  candidate_bootstrap_started="$candidate_journal/invocation-$candidate_bootstrap_id.started"
  test -f "$candidate_bootstrap_started" && test ! -L "$candidate_bootstrap_started" || exit 187
  candidate_bootstrap_record="DISPATCH $candidate_operation_id $candidate_owner_id $candidate_digest $candidate_bootstrap_id bootstrap"
rom_recovery_record_matches "$candidate_bootstrap_started" "$candidate_bootstrap_record" "$candidate_later_record_encoding" || exit 188
  for journal_entry in "$candidate_journal"/* "$candidate_journal"/.[!.]* "$candidate_journal"/..?*; do
    test -e "$journal_entry" || test -L "$journal_entry" || continue
    test -f "$journal_entry" && test ! -L "$journal_entry" || exit 189
    test "$journal_entry" = "$candidate_transaction_path" || test "$journal_entry" = "$candidate_bootstrap_started" || exit 190
  done
  candidate_remote_root={remote_root_prefix}$candidate_operation_id
  test ! -e "$candidate_remote_root" && test ! -L "$candidate_remote_root" || exit 191
  if test -e {active_owner_dir} || test -L {active_owner_dir}; then
    test -d {active_owner_dir} && test ! -L {active_owner_dir} || exit 192
    test -f {active_owner_dir}/owner.v1 && test ! -L {active_owner_dir}/owner.v1 || exit 193
    active_owner_record=$(cat {active_owner_dir}/owner.v1) || exit 194
    active_owner_encoding=canonical
    case "$active_owner_record" in
      *"$legacy_newline_suffix")
        active_owner_record=${{active_owner_record%"$legacy_newline_suffix"}}
        active_owner_encoding=legacy ;;
    esac
    set -f
    set -- $active_owner_record
    test "$#" -eq 4 && test "$1" = OWNER || exit 195
    active_owner_record="OWNER $2 $3 $4"
    rom_recovery_record_matches {active_owner_dir}/owner.v1 "$active_owner_record" "$active_owner_encoding" || exit 195
    test "$3" != "$candidate_owner_id" || exit 196
    set +f
  fi
  candidate_retired_owner_dir={retired_owner_prefix}$candidate_owner_id
  test ! -e "$candidate_retired_owner_dir" && test ! -L "$candidate_retired_owner_dir" || exit 197
  validated_foreign_staged_owners="$validated_foreign_staged_owners $candidate_operation_id,$candidate_owner_id,$candidate_digest,$candidate_transaction_legacy"
done
retire_validated_foreign_stages() {{
  for staged_identity in $validated_foreign_staged_owners; do
    candidate_operation_id=${{staged_identity%%,*}}
    staged_identity=${{staged_identity#*,}}
    candidate_owner_id=${{staged_identity%%,*}}
    staged_identity=${{staged_identity#*,}}
    candidate_digest=${{staged_identity%%,*}}
    candidate_legacy_encoding=${{staged_identity#*,}}
    staged_entry={staged_owner_prefix}$candidate_owner_id
    candidate_retired_owner_dir={retired_owner_prefix}$candidate_owner_id
    expected_candidate_record="OWNER $candidate_operation_id $candidate_owner_id $candidate_digest"
    test -d "$staged_entry" && test ! -L "$staged_entry" || exit 200
    test -f "$staged_entry/owner.v1" && test ! -L "$staged_entry/owner.v1" || exit 201
    case "$candidate_legacy_encoding" in
      0) rom_record_matches "$staged_entry/owner.v1" "$expected_candidate_record" || exit 202 ;;
      1)
        expected_candidate_record="$expected_candidate_record$legacy_newline_suffix"
        rom_legacy_record_matches "$staged_entry/owner.v1" "$expected_candidate_record" || exit 202 ;;
      *) exit 202 ;;
    esac
    for owner_entry in "$staged_entry"/* "$staged_entry"/.[!.]* "$staged_entry"/..?*; do
      test -e "$owner_entry" || test -L "$owner_entry" || continue
      test "$owner_entry" = "$staged_entry/owner.v1" || exit 203
    done
    if test -e {active_owner_dir} || test -L {active_owner_dir}; then
      test "$validated_active_owner_record" != none || exit 204
      test -d {active_owner_dir} && test ! -L {active_owner_dir} || exit 205
      test -f {active_owner_dir}/owner.v1 && test ! -L {active_owner_dir}/owner.v1 || exit 206
      rom_recovery_record_matches {active_owner_dir}/owner.v1 "$validated_active_owner_record" "$validated_active_owner_encoding" || exit 208
    else
      test "$validated_active_owner_record" = none || exit 209
    fi
    test ! -e "$candidate_retired_owner_dir" && test ! -L "$candidate_retired_owner_dir" || exit 210
    toybox mv "$staged_entry" "$candidate_retired_owner_dir" || exit 211
    sync || exit 212
  done
}}
validated_active_owner_record=none
validated_active_owner_encoding=canonical
if test ! -e {active_owner_dir} && test ! -L {active_owner_dir}; then
  retire_validated_foreign_stages
  toybox mv {staged_owner_dir} {active_owner_dir} || exit 124
  sync || exit 125
else
  test -d {active_owner_dir} && test ! -L {active_owner_dir} || exit 126
  test -f {active_owner_dir}/owner.v1 && test ! -L {active_owner_dir}/owner.v1 || exit 127
  stale_owner_record=$(cat {active_owner_dir}/owner.v1) || exit 128
  stale_owner_encoding=canonical
  case "$stale_owner_record" in
    *"$legacy_newline_suffix")
      stale_owner_record=${{stale_owner_record%"$legacy_newline_suffix"}}
      stale_owner_encoding=legacy ;;
  esac
  set -f
  set -- $stale_owner_record
  test "$#" -eq 4 && test "$1" = OWNER || exit 129
  stale_operation_id=$2
  stale_owner=$3
  stale_digest=$4
  stale_owner_record="OWNER $stale_operation_id $stale_owner $stale_digest"
  rom_recovery_record_matches {active_owner_dir}/owner.v1 "$stale_owner_record" "$stale_owner_encoding" || exit 133
  case "$stale_operation_id" in rom-????????????????????????????????) ;; *) exit 130 ;; esac
  case "$stale_operation_id" in rom-*[!0-9a-f]*) exit 130 ;; esac
  case "$stale_owner" in
    writer-*) stale_owner_token=$(printf '%s' "$stale_owner" | sed 's/^writer-//'); writer_token=1 ;;
    rom-*) stale_owner_token=$(printf '%s' "$stale_owner" | sed 's/^rom-//'); writer_token=0 ;;
    *) exit 130 ;;
  esac
  case "$stale_owner_token" in ''|*[!0-9a-f]*) exit 130 ;; esac
  stale_owner_token_length=$(printf '%s' "$stale_owner_token" | wc -c)
  if test "$writer_token" -eq 1; then
    test "$stale_owner_token_length" -eq 32 || test "$stale_owner_token_length" -eq 64 || exit 130
  else
    test "$stale_owner_token_length" -eq 32 || exit 130
  fi
  case "$stale_digest" in ''|*[!0-9a-f]*) exit 131 ;; esac
  test "$(printf '%s' "$stale_digest" | wc -c)" -eq 64 || exit 132
  test "$stale_owner" != {new_owner_id} || exit 134
  set +f
  for active_entry in {active_owner_dir}/* {active_owner_dir}/.[!.]* {active_owner_dir}/..?*; do
    test -e "$active_entry" || test -L "$active_entry" || continue
    test "$active_entry" = {active_owner_dir}/owner.v1 || exit 135
  done
  stale_journal={journal_parent}/$stale_operation_id
stale_remote_root={remote_root_prefix}$stale_operation_id
  test -d "$stale_journal" && test ! -L "$stale_journal" || exit 136
  transaction_path="$stale_journal/transaction.v1"
  test -f "$transaction_path" && test ! -L "$transaction_path" || exit 137
  stale_transaction_encoding=$(rom_transaction_encoding "$transaction_path" "$stale_digest") || exit 139
  test "$stale_transaction_encoding" = "$stale_owner_encoding" || exit 139
stale_later_record_encoding=canonical
if [ "$stale_transaction_encoding" = legacy ]; then stale_later_record_encoding=either; fi
  toybox grep -Fq "\"operationId\":\"$stale_operation_id\"" "$transaction_path" || exit 140
  toybox grep -Fq "\"writerOwnerId\":\"$stale_owner\"" "$transaction_path" || exit 141
  cleanup_started=0
  if test -e "$stale_journal/cleanup.started" || test -L "$stale_journal/cleanup.started"; then
    test -f "$stale_journal/cleanup.started" && test ! -L "$stale_journal/cleanup.started" || exit 146
 rom_recovery_record_matches "$stale_journal/cleanup.started" "CLEANUP_STARTED $stale_operation_id $stale_owner $stale_digest" "$stale_later_record_encoding" || exit 148
    cleanup_started=1
  fi
  if test -e "$stale_journal/terminal.v1" || test -L "$stale_journal/terminal.v1"; then
    test -f "$stale_journal/terminal.v1" && test ! -L "$stale_journal/terminal.v1" || exit 142
 if rom_recovery_record_matches "$stale_journal/terminal.v1" "QUIESCENT $stale_operation_id $stale_owner $stale_digest cleaned" "$stale_later_record_encoding"; then
      test ! -e "$stale_remote_root" && test ! -L "$stale_remote_root" || exit 144
 elif ! rom_recovery_record_matches "$stale_journal/terminal.v1" "QUIESCENT $stale_operation_id $stale_owner $stale_digest pending" "$stale_later_record_encoding"; then
      exit 145
    fi
    test "$cleanup_started" -eq 1 || exit 149
  else
    test "$cleanup_started" -eq 0 || exit 149
  fi
  for journal_entry in "$stale_journal"/* "$stale_journal"/.[!.]* "$stale_journal"/..?*; do
    test -e "$journal_entry" || test -L "$journal_entry" || continue
    journal_name=${{journal_entry##*/}}
    case "$journal_name" in
      transaction.v1|terminal.v1|cleanup.started|invocation-*.started|invocation-*.terminal) ;;
      *) exit 170 ;;
    esac
  done
  bootstrap_complete=0
  cleanup_complete=0
  for started in "$stale_journal"/invocation-*.started; do
    test -e "$started" || test -L "$started" || continue
    test -f "$started" && test ! -L "$started" || exit 150
    invocation_id=$(toybox basename "$started" | sed -e 's/^invocation-//' -e 's/\.started$//') || exit 151
    case "$invocation_id" in ''|*[!A-Za-z0-9._-]*) exit 152 ;; esac
    started_record=$(cat "$started") || exit 153
    started_encoding=canonical
    case "$started_record" in
      *"$legacy_newline_suffix")
        started_record=${{started_record%"$legacy_newline_suffix"}}
        started_encoding=legacy ;;
    esac
test "$started_encoding" != legacy || test "$stale_transaction_encoding" = legacy || exit 154
    set -- $started_record
    test "$#" -eq 6 && test "$1" = DISPATCH && test "$2" = "$stale_operation_id" && test "$3" = "$stale_owner" && test "$4" = "$stale_digest" && test "$5" = "$invocation_id" || exit 154
    case "$invocation_id" in
      "$stale_operation_id"-bootstrap) expected_phase=bootstrap; bootstrap_complete=1 ;;
      "$stale_operation_id"-cleanup) expected_phase=cleanup ;;
      "$stale_operation_id"-f[0-9][0-9][0-9][0-9][0-9][0-9]) expected_phase=publish-file ;;
      "$stale_operation_id"-d[0-9][0-9][0-9][0-9][0-9][0-9]) expected_phase=publish-directory ;;
      *) exit 155 ;;
    esac
    test "$6" = "$expected_phase" || exit 156
    rom_recovery_record_matches "$started" "DISPATCH $stale_operation_id $stale_owner $stale_digest $invocation_id $expected_phase" "$started_encoding" || exit 156
invocation_terminal="$stale_journal/invocation-$invocation_id.terminal"
if test ! -e "$invocation_terminal" && test ! -L "$invocation_terminal"; then
  case "$expected_phase" in
    publish-file|publish-directory)
      test "$settled_operation_id" = "$stale_operation_id" || exit 157
      test "$settled_owner_id" = "$stale_owner" || exit 157
      test "$settled_transaction_digest" = "$stale_digest" || exit 157
      continue ;;
    *) exit 157 ;;
  esac
fi
test -f "$invocation_terminal" && test ! -L "$invocation_terminal" || exit 157
    if test "$expected_phase" = cleanup; then
if rom_recovery_record_matches "$invocation_terminal" "TERMINAL $stale_operation_id $stale_owner $stale_digest $invocation_id 0 lock=released" "$stale_later_record_encoding" \
|| rom_recovery_record_matches "$invocation_terminal" "TERMINAL $stale_operation_id $stale_owner $stale_digest $invocation_id 0 lock=retained" "$stale_later_record_encoding"; then
        cleanup_complete=1
      else exit 159
      fi
    elif test "$expected_phase" = bootstrap; then
      rom_recovery_record_matches "$invocation_terminal" "TERMINAL $stale_operation_id $stale_owner $stale_digest $invocation_id 0" "$stale_later_record_encoding" || exit 160
    else
# A terminal record proves the helper returned; its status does not prove transfer success.
      terminal_record=$(cat "$invocation_terminal") || exit 158
      case "$terminal_record" in
        *"$legacy_newline_suffix")
          terminal_record=${{terminal_record%"$legacy_newline_suffix"}} ;;
      esac
      terminal_prefix="TERMINAL $stale_operation_id $stale_owner $stale_digest $invocation_id "
      case "$terminal_record" in
        "$terminal_prefix"*) terminal_status=${{terminal_record#"$terminal_prefix"}} ;;
        *) exit 160 ;;
      esac
      case "$terminal_status" in
        0|[1-9]|[1-9][0-9]|1[0-9][0-9]|2[0-4][0-9]|25[0-5]) ;;
        *) exit 160 ;;
      esac
      rom_recovery_record_matches "$invocation_terminal" "$terminal_prefix$terminal_status" "$stale_later_record_encoding" || exit 160
    fi
  done
  test "$bootstrap_complete" -eq 1 || exit 161
  if test "$cleanup_started" -eq 1; then
    test "$cleanup_complete" -eq 1 || exit 161
  else
    test "$cleanup_complete" -eq 0 || exit 161
  fi
  for terminal in "$stale_journal"/invocation-*.terminal; do
    test -e "$terminal" || test -L "$terminal" || continue
    test -f "$terminal" && test ! -L "$terminal" || exit 162
    invocation_id=$(toybox basename "$terminal" | sed -e 's/^invocation-//' -e 's/\.terminal$//') || exit 163
    test -f "$stale_journal/invocation-$invocation_id.started" && test ! -L "$stale_journal/invocation-$invocation_id.started" || exit 164
  done
  validated_active_owner_record="$stale_owner_record"
  validated_active_owner_encoding="$stale_owner_encoding"
  retire_validated_foreign_stages
  retired_owner_dir={writer_lock}.retired-owner-$stale_owner
  test ! -e "$retired_owner_dir" && test ! -L "$retired_owner_dir" || exit 165
  toybox mv {active_owner_dir} "$retired_owner_dir" || exit 166
  sync || exit 167
  toybox mv {staged_owner_dir} {active_owner_dir} || exit 168
  sync || exit 169
fi"#
    )
}

/// Builds a read-only query for journal ownership and retained helper artifacts.
/// It holds the existing mutex open with read-only access while collecting recovery evidence.
/// Foreign staged owners count only when their transaction and bootstrap records prove no helper was dispatched.
/// Owner and transaction records must share a supported encoding that verifies against the admitted digest.
#[allow(clippy::too_many_arguments)]
fn remote_journal_status_command(
    operation_id: &str,
    owner_id: &str,
    query_id: &str,
    expected_transaction_digest: &str,
    expected_helper_digest: &str,
    journal_root: &str,
    remote_root: &str,
    selected_root: &str,
    selected_root_identity: &str,
    recovery_directory: &str,
    invocation_ids: &[String],
) -> Result<String, String> {
    if !valid_operation_id(operation_id)
        || !valid_writer_owner_id(owner_id)
        || !valid_operation_id(query_id)
        || !is_sha256(expected_transaction_digest)
        || !is_sha256(expected_helper_digest)
        || !selected_root.starts_with('/')
        || selected_root.contains(['\0', '\r', '\n'])
        || !valid_filesystem_identity(selected_root_identity)
        || !recovery_directory_is_operation_scoped(selected_root, recovery_directory, operation_id)
        || invocation_ids.is_empty()
        || invocation_ids
            .iter()
            .any(|id| !valid_operation_id(id) || invocation_phase(operation_id, id).is_none())
    {
        return Err("remote ROM journal query identity is malformed".to_owned());
    }
    let remote_root_prefix_path = remote_root
        .strip_suffix(operation_id)
        .filter(|prefix| !prefix.is_empty())
        .ok_or_else(|| "remote ROM helper root does not bind the operation identity".to_owned())?;
    let writer_lock = shell_quote(ROM_WRITER_LOCK_PATH);
    let active_owner_dir = shell_quote(&format!("{ROM_WRITER_LOCK_PATH}/active"));
    let staged_owner_dir = shell_quote(&writer_owner_directory(ROM_WRITER_LOCK_PATH, owner_id));
    let retired_owner_dir =
        shell_quote(&format!("{ROM_WRITER_LOCK_PATH}.retired-owner-{owner_id}"));
    let mutex_path = shell_quote(ROM_WRITER_MUTEX_PATH);
    let journal_root_path = journal_root;
    let journal_root = shell_quote(journal_root_path);
    let terminal_path = shell_quote(&format!("{journal_root_path}/terminal.v1"));
    let transaction_path = shell_quote(&format!("{journal_root_path}/transaction.v1"));
    let cleanup_record_path = shell_quote(&format!("{journal_root_path}/cleanup.started"));
    let helper_path = shell_quote(&format!("{remote_root}/copy-commit"));
    let helper_journal_path = shell_quote(&format!("{remote_root}/journal"));
    let expected_recovery_owner = shell_quote(&format!(
        "RECOVERY 1 {operation_id} {selected_root_identity}"
    ));
    let selected_root = shell_quote(selected_root);
    let selected_root_identity = shell_quote(selected_root_identity);
    let recovery_directory = shell_quote(recovery_directory);
    let remote_root_prefix = shell_quote(remote_root_prefix_path);
    let staged_owner_prefix = shell_quote(&format!("{ROM_WRITER_LOCK_PATH}.staged-owner-"));
    let remote_root = shell_quote(remote_root);
    let expected_helper_digest = shell_quote(expected_helper_digest);
    let transaction_encoding_shell = transaction_record_encoding_shell();
    let record_matching_shell = remote_record_matching_shell();
    let expected_owner_record = shell_quote(&writer_owner_record(
        operation_id,
        owner_id,
        expected_transaction_digest,
    ));
    let expected_quiescent_cleaned = shell_quote(&format!(
        "QUIESCENT {operation_id} {owner_id} {expected_transaction_digest} cleaned"
    ));
    let expected_quiescent_pending = shell_quote(&format!(
        "QUIESCENT {operation_id} {owner_id} {expected_transaction_digest} pending"
    ));
    let expected_cleanup_record = shell_quote(&format!(
        "CLEANUP_STARTED {operation_id} {owner_id} {expected_transaction_digest}"
    ));
    let operation_id_value = shell_quote(operation_id);
    let owner_id_value = shell_quote(owner_id);
    let transaction_digest_value = shell_quote(expected_transaction_digest);
    let invocation_suffixes = compact_invocation_suffixes(operation_id, invocation_ids)?;
    Ok(format!(
        r#"printf 'READY {query_id}\n'
IFS= read -r commit || exit 201
[ "$commit" = 'COMMIT {query_id}' ] || exit 202
test -f {mutex_path} && test ! -L {mutex_path} || exit 230
mutex_identity_before=$(toybox stat -c '%d:%i:%u:%a' {mutex_path}) || exit 231
case "$mutex_identity_before" in *:2000:600) ;; *) exit 232 ;; esac
exec 9< {mutex_path} || exit 233
mutex_fd_identity=$(toybox stat -L -c '%d:%i:%u:%a' /proc/$$/fd/9) || exit 234
mutex_identity_after_open=$(toybox stat -c '%d:%i:%u:%a' {mutex_path}) || exit 235
test "$mutex_identity_before" = "$mutex_fd_identity" && test "$mutex_fd_identity" = "$mutex_identity_after_open" || exit 236
mutex_lock_output=$(toybox flock -n -x 9 9<&9 2>&1)
mutex_lock_status=$?
mutex_identity_after_lock=$(toybox stat -c '%d:%i:%u:%a' {mutex_path}) || exit 237
test "$mutex_fd_identity" = "$mutex_identity_after_lock" || exit 238
if [ "$mutex_lock_status" = 0 ] && [ -z "$mutex_lock_output" ]; then writer=idle
elif [ "$mutex_lock_status" = 1 ] && [ -z "$mutex_lock_output" ]; then
  printf 'JOURNAL %s owner=unknown lock=unknown writer=busy terminal=unknown helpers=incomplete cleanupInvocation=unknown cleanupLock=unknown helperRoot=unknown helperArtifacts=invalid foreignStagedOwners=unknown transaction=%s\n' {operation_id_value} {transaction_digest_value}
  exit 0
else
  test -z "$mutex_lock_output" || printf '%s\n' "$mutex_lock_output" >&2
  exit 239
fi
: JOURNAL_STATUS {operation_id}
{record_matching_shell}
{transaction_encoding_shell}
journal_root={journal_root}
remote_root_prefix={remote_root_prefix}
operation_id_value={operation_id_value}
owner_id_value={owner_id_value}
transaction_digest_value={transaction_digest_value}
journal_entry_names='transaction.v1 terminal.v1'
journal_root_present=0
if test -e {journal_root} || test -L {journal_root}; then
  test -d {journal_root} && test ! -L {journal_root} || exit 203
  journal_root_present=1
fi
transaction=missing
owner_record_encoding=canonical
later_record_encoding=canonical
if test -f {transaction_path} && test ! -L {transaction_path}; then
  transaction=$(sha256sum {transaction_path} | cut -d ' ' -f 1) || exit 204
  transaction_record_encoding=$(rom_transaction_encoding {transaction_path} {transaction_digest_value}) || transaction_record_encoding=invalid
  if [ "$transaction_record_encoding" = invalid ]; then transaction=invalid
  else
    transaction={transaction_digest_value}
    owner_record_encoding=$transaction_record_encoding
    if [ "$owner_record_encoding" = legacy ]; then later_record_encoding=either; fi
  fi
fi
terminal=missing
if test -e {terminal_path} || test -L {terminal_path}; then
  if test -f {terminal_path} && test ! -L {terminal_path}; then
    if rom_recovery_record_matches {terminal_path} {expected_quiescent_cleaned} "$later_record_encoding"; then terminal=cleaned
    elif rom_recovery_record_matches {terminal_path} {expected_quiescent_pending} "$later_record_encoding"; then terminal=pending
    else terminal=invalid
    fi
  else terminal=invalid
  fi
fi
helpers=complete
cleanup_record=missing
if test -e {cleanup_record_path} || test -L {cleanup_record_path}; then
if test -f {cleanup_record_path} && test ! -L {cleanup_record_path}; then
      if rom_recovery_record_matches {cleanup_record_path} {expected_cleanup_record} "$later_record_encoding"; then
cleanup_record=valid
journal_entry_names="$journal_entry_names cleanup.started"
else helpers=incomplete
cleanup_record=invalid
fi
else helpers=incomplete; cleanup_record=invalid
fi
fi
if [ "$terminal" = cleaned ] || [ "$terminal" = pending ]; then
if [ "$cleanup_record" != valid ]; then terminal=invalid; helpers=incomplete; fi
fi
cleanupInvocation=not_started
cleanupLock=not_applicable
expanded_invocation_suffixes=
bootstrap_started_without_terminal=0
nonbootstrap_invocation_record=0
for invocation_token in {invocation_suffixes}; do
case "$invocation_token" in
bootstrap|cleanup|f[0-9][0-9][0-9][0-9][0-9][0-9]|d[0-9][0-9][0-9][0-9][0-9][0-9])
expanded_invocation_suffixes="$expanded_invocation_suffixes $invocation_token" ;;
f[0-9][0-9][0-9][0-9][0-9][0-9]-[0-9][0-9][0-9][0-9][0-9][0-9]|d[0-9][0-9][0-9][0-9][0-9][0-9]-[0-9][0-9][0-9][0-9][0-9][0-9])
invocation_kind=${{invocation_token%??????-??????}}
invocation_range=${{invocation_token#?}}
range_start=${{invocation_range%-*}}
range_end=${{invocation_range#*-}}
while [ "${{range_start#0}}" != "$range_start" ]; do range_start=${{range_start#0}}; done
while [ "${{range_end#0}}" != "$range_end" ]; do range_end=${{range_end#0}}; done
[ -n "$range_start" ] || range_start=0
[ -n "$range_end" ] || range_end=0
if [ "$range_start" -gt "$range_end" ]; then helpers=incomplete; continue; fi
range_index=$range_start
while [ "$range_index" -le "$range_end" ]; do
range_suffix=$(printf '%06d' "$range_index") || {{ helpers=incomplete; break; }}
expanded_invocation_suffixes="$expanded_invocation_suffixes $invocation_kind$range_suffix"
range_index=$((range_index + 1))
done ;;
*) helpers=incomplete ;;
esac
done
for invocation_suffix in $expanded_invocation_suffixes; do
  case "$invocation_suffix" in
    bootstrap) phase=bootstrap ;;
    cleanup) phase=cleanup ;;
    f[0-9][0-9][0-9][0-9][0-9][0-9]) phase=publish-file ;;
    d[0-9][0-9][0-9][0-9][0-9][0-9]) phase=publish-directory ;;
    *) helpers=incomplete; continue ;;
  esac
  invocation_id="$operation_id_value-$invocation_suffix"
  invocation_started_path="$journal_root/invocation-$invocation_id.started"
  invocation_terminal_path="$journal_root/invocation-$invocation_id.terminal"
  journal_entry_names="$journal_entry_names invocation-$invocation_id.started invocation-$invocation_id.terminal"
  started_record="DISPATCH $operation_id_value $owner_id_value $transaction_digest_value $invocation_id $phase"
  invocation_terminal_record="TERMINAL $operation_id_value $owner_id_value $transaction_digest_value $invocation_id 0"
  if [ "$phase" = cleanup ]; then
    if test ! -e "$invocation_started_path" && test ! -L "$invocation_started_path" && test ! -e "$invocation_terminal_path" && test ! -L "$invocation_terminal_path"; then :
elif test -f "$invocation_started_path" && test ! -L "$invocation_started_path" \
  && rom_recovery_record_matches "$invocation_started_path" "$started_record" "$later_record_encoding"; then
      cleanup_released="$invocation_terminal_record lock=released"
      cleanup_retained="$invocation_terminal_record lock=retained"
      cleanup_terminal_record=missing
      if test -e "$invocation_terminal_path" || test -L "$invocation_terminal_path"; then
        if test -f "$invocation_terminal_path" && test ! -L "$invocation_terminal_path"; then
          if rom_recovery_record_matches "$invocation_terminal_path" "$cleanup_released" "$later_record_encoding"; then
            cleanup_terminal_record=$cleanup_released
          elif rom_recovery_record_matches "$invocation_terminal_path" "$cleanup_retained" "$later_record_encoding"; then
            cleanup_terminal_record=$cleanup_retained
          else cleanup_terminal_record=invalid
          fi
        else cleanup_terminal_record=invalid
        fi
      fi
      case "$cleanup_terminal_record" in
        "$cleanup_released") cleanupInvocation=complete; cleanupLock=released ;;
        "$cleanup_retained") cleanupInvocation=complete; cleanupLock=retained ;;
        *) cleanupInvocation=incomplete; cleanupLock=unknown ;;
      esac
    else cleanupInvocation=incomplete; cleanupLock=unknown
    fi
  elif [ "$phase" = bootstrap ]; then
    if [ "$journal_root_present" = 0 ] \
      && test ! -e "$invocation_started_path" && test ! -L "$invocation_started_path" \
      && test ! -e "$invocation_terminal_path" && test ! -L "$invocation_terminal_path"; then :
elif test -f "$invocation_started_path" && test ! -L "$invocation_started_path" \
  && rom_recovery_record_matches "$invocation_started_path" "$started_record" "$later_record_encoding" \
      && test -f "$invocation_terminal_path" && test ! -L "$invocation_terminal_path" \
  && rom_recovery_record_matches "$invocation_terminal_path" "$invocation_terminal_record" "$later_record_encoding"; then :
elif test -f "$invocation_started_path" && test ! -L "$invocation_started_path" \
  && rom_recovery_record_matches "$invocation_started_path" "$started_record" "$later_record_encoding" \
      && test ! -e "$invocation_terminal_path" && test ! -L "$invocation_terminal_path"; then
      bootstrap_started_without_terminal=1
    else helpers=incomplete
    fi
  elif test ! -e "$invocation_started_path" && test ! -L "$invocation_started_path" && test ! -e "$invocation_terminal_path" && test ! -L "$invocation_terminal_path"; then :
  else
    nonbootstrap_invocation_record=1
    if test -f "$invocation_started_path" && test ! -L "$invocation_started_path" \
      && rom_recovery_record_matches "$invocation_started_path" "$started_record" "$later_record_encoding"; then
      if test -f "$invocation_terminal_path" && test ! -L "$invocation_terminal_path"; then
        if rom_recovery_record_matches "$invocation_terminal_path" "$invocation_terminal_record" "$later_record_encoding"; then :
        elif [ "$phase" = publish-file ] || [ "$phase" = publish-directory ]; then
          terminal_record=$(cat "$invocation_terminal_path") || terminal_record=invalid
          terminal_prefix="TERMINAL $operation_id_value $owner_id_value $transaction_digest_value $invocation_id "
          case "$terminal_record" in
          "$terminal_prefix"*)
            terminal_exit_status=${{terminal_record#"$terminal_prefix"}}
            case "$terminal_exit_status" in
            [1-9]|[1-9][0-9]|[1-9][0-9][0-9])
              if [ "$terminal_exit_status" -le 255 ] \
                && rom_recovery_record_matches "$invocation_terminal_path" "$terminal_prefix$terminal_exit_status" "$later_record_encoding"; then :
              else helpers=incomplete
              fi ;;
            *) helpers=incomplete ;;
            esac ;;
          *) helpers=incomplete ;;
          esac
        else helpers=incomplete
        fi
      elif [ "$phase" = publish-file ] \
        && test ! -e "$invocation_terminal_path" && test ! -L "$invocation_terminal_path"; then
        helpers=incomplete
      else helpers=incomplete
      fi

      if [ "$phase" = publish-file ]; then
          if test ! -e {remote_root} && test ! -L {remote_root}; then
            publish_status=missing
          elif test -d {remote_root} && test ! -L {remote_root}; then
            if test -f {helper_path} && test ! -L {helper_path} && test -x {helper_path}; then
              if publish_status=$({helper_path} {selected_root} {selected_root} {selected_root_identity} {helper_journal_path} operation-status "$invocation_id" v2 2>&1); then
                case "$publish_status" in
                  "STATUS 2 $invocation_id publish "*|missing) ;;
                  *) publish_status=invalid ;;
                esac
              else
                case "$publish_status" in
                  "selected-root helper unsupported operation status version: Invalid argument")
                    if publish_status=$({helper_path} {selected_root} {selected_root} {selected_root_identity} {helper_journal_path} operation-status "$invocation_id" v1 2>&1); then
                      case "$publish_status" in
                        "STATUS 1 $invocation_id publish "*|missing) ;;
                        *) publish_status=invalid ;;
                      esac
                    else publish_status=invalid
                    fi ;;
                  *) publish_status=invalid ;;
                esac
              fi
            else publish_status=invalid
            fi
          else publish_status=invalid
          fi
        printf 'PUBLISH_STATUS %s %s\n' "$invocation_id" "$publish_status"
        recovery_directory={recovery_directory}
        recovery_owner_record={expected_recovery_owner}
        recovery_root_state=absent
        if test -e "$recovery_directory" || test -L "$recovery_directory"; then
          if test -d "$recovery_directory" && test ! -L "$recovery_directory" \
            && test -f "$recovery_directory/.owner.v1" && test ! -L "$recovery_directory/.owner.v1"; then
            recovery_owner=$(cat "$recovery_directory/.owner.v1") || recovery_owner=invalid
            if [ "$recovery_owner" = "$recovery_owner_record" ]; then recovery_root_state=present
            else recovery_root_state=invalid
            fi
          else recovery_root_state=invalid
          fi
        fi
        printf 'RECOVERY_ROOT %s %s\n' "$invocation_id" "$recovery_root_state"
        for recovery_role in stage original; do
          recovery_file="$recovery_directory/.$recovery_role-$invocation_id"
          if [ "$recovery_root_state" = absent ]; then
            printf 'RECOVERY_FILE %s %s absent\n' "$invocation_id" "$recovery_role"
          elif [ "$recovery_root_state" != present ]; then
            printf 'RECOVERY_FILE %s %s invalid\n' "$invocation_id" "$recovery_role"
          elif test ! -e "$recovery_file" && test ! -L "$recovery_file"; then
            printf 'RECOVERY_FILE %s %s absent\n' "$invocation_id" "$recovery_role"
          elif test -f "$recovery_file" && test ! -L "$recovery_file"; then
            recovery_identity=$(toybox stat -c '%d:%i' "$recovery_file") || recovery_identity=invalid
            recovery_length=$(toybox stat -c '%s' "$recovery_file") || recovery_length=invalid
            recovery_sha=$(sha256sum "$recovery_file" | cut -d ' ' -f 1) || recovery_sha=invalid
            printf 'RECOVERY_FILE %s %s %s %s %s\n' "$invocation_id" "$recovery_role" "$recovery_identity" "$recovery_length" "$recovery_sha"
          else
            printf 'RECOVERY_FILE %s %s invalid\n' "$invocation_id" "$recovery_role"
          fi
        done
case "$publish_status" in
"STATUS 2 $invocation_id publish probe_pending "*) probe_pending=1 ;;
*) probe_pending=0 ;;
esac
if [ "$probe_pending" = 1 ]; then
for probe_role in exchange-target noreplace-target; do
recovery_file="$recovery_directory/.rename-probe-$invocation_id-$probe_role"
recovery_record_role="probe-$probe_role"
if [ "$recovery_root_state" = absent ]; then
printf 'RECOVERY_FILE %s %s absent\n' "$invocation_id" "$recovery_record_role"
elif [ "$recovery_root_state" != present ]; then
printf 'RECOVERY_FILE %s %s invalid\n' "$invocation_id" "$recovery_record_role"
elif test ! -e "$recovery_file" && test ! -L "$recovery_file"; then
printf 'RECOVERY_FILE %s %s absent\n' "$invocation_id" "$recovery_record_role"
elif test -f "$recovery_file" && test ! -L "$recovery_file"; then
recovery_identity=$(toybox stat -c '%d:%i' "$recovery_file") || recovery_identity=invalid
recovery_length=$(toybox stat -c '%s' "$recovery_file") || recovery_length=invalid
recovery_sha=$(sha256sum "$recovery_file" | cut -d ' ' -f 1) || recovery_sha=invalid
printf 'RECOVERY_FILE %s %s %s %s %s\n' "$invocation_id" "$recovery_record_role" "$recovery_identity" "$recovery_length" "$recovery_sha"
else
printf 'RECOVERY_FILE %s %s invalid\n' "$invocation_id" "$recovery_record_role"
fi
done
fi
      fi
    else helpers=incomplete
    fi
  fi
done
if [ "$cleanup_record" = valid ] && [ "$cleanupInvocation" = not_started ]; then
cleanupInvocation=incomplete
cleanupLock=unknown
helpers=incomplete
fi
if [ "$cleanupInvocation" = complete ] && [ "$cleanup_record" != valid ]; then
cleanupInvocation=incomplete
cleanupLock=unknown
helpers=incomplete
fi
for journal_entry in "$journal_root"/* "$journal_root"/.[!.]* "$journal_root"/..?*; do
  test -e "$journal_entry" || test -L "$journal_entry" || continue
  journal_name=${{journal_entry##*/}}
  case " $journal_entry_names " in *" $journal_name "*)
    test ! -L "$journal_entry" || helpers=incomplete
    ;;
    *) helpers=incomplete ;;
  esac
done
helper_root=absent
helperArtifacts=absent
if test -e {remote_root} || test -L {remote_root}; then
  if test -d {remote_root} && test ! -L {remote_root}; then helper_root=present
  else helper_root=invalid
  fi
fi
if [ "$helper_root" = present ]; then
  helperArtifacts=invalid
  if test -f {helper_path} && test ! -L {helper_path} && test -x {helper_path} \
    && test -d {helper_journal_path} && test ! -L {helper_journal_path}; then
    helper_checksum=$(sha256sum {helper_path}) || helper_checksum=invalid
    helper_digest=${{helper_checksum%% *}}
    if [ "$helper_digest" = {expected_helper_digest} ]; then helperArtifacts=complete; fi
  fi
fi
owner=none
lock=absent
bootstrap_owner_state=0
validate_foreign_active_owner() {{
  if test ! -e {writer_lock} && test ! -L {writer_lock}; then return 0; fi
  test -d {writer_lock} && test ! -L {writer_lock} || exit 211
  active_owner_present=0
  for active_entry in {writer_lock}/* {writer_lock}/.[!.]* {writer_lock}/..?*; do
    test -e "$active_entry" || test -L "$active_entry" || continue
    if [ "$active_entry" = {active_owner_dir} ]; then active_owner_present=1
    else exit 212
    fi
  done
  if [ "$active_owner_present" = 1 ]; then
    test -d {active_owner_dir} && test ! -L {active_owner_dir} || exit 213
    test -f {active_owner_dir}/owner.v1 && test ! -L {active_owner_dir}/owner.v1 || exit 214
    active_record=$(cat {active_owner_dir}/owner.v1) || exit 215
    active_owner_encoding=canonical
    case "$active_record" in
      *"$escaped_newline_suffix")
        active_record=${{active_record%"$escaped_newline_suffix"}}
        active_owner_encoding=legacy ;;
    esac
    if [ "$active_owner_encoding" = legacy ]; then
      rom_legacy_record_matches {active_owner_dir}/owner.v1 "$active_record$escaped_newline_suffix" || exit 215
    else
      rom_record_matches {active_owner_dir}/owner.v1 "$active_record" || exit 215
    fi
    set -f
    set -- $active_record
    test "$#" -eq 4 && test "$1" = OWNER || exit 216
    active_operation_id=$2
    active_owner_id=$3
    active_digest=$4
    case "$active_operation_id" in rom-????????????????????????????????) ;; *) exit 217 ;; esac
    case "$active_operation_id" in rom-*[!0-9a-f]*) exit 217 ;; esac
    case "$active_owner_id" in
      writer-*) active_owner_token=${{active_owner_id#writer-}}; writer_token=1 ;;
      rom-*) active_owner_token=${{active_owner_id#rom-}}; writer_token=0 ;;
      *) exit 218 ;;
    esac
    case "$active_owner_token" in ''|*[!0-9a-f]*) exit 218 ;; esac
    active_owner_token_length=$(printf '%s' "$active_owner_token" | wc -c)
    if test "$writer_token" -eq 1; then
      test "$active_owner_token_length" -eq 32 || test "$active_owner_token_length" -eq 64 || exit 218
    else
      test "$active_owner_token_length" -eq 32 || exit 218
    fi
    case "$active_digest" in ''|*[!0-9a-f]*) exit 219 ;; esac
    test "$(printf '%s' "$active_digest" | wc -c)" -eq 64 || exit 219
    test "$active_operation_id" != {operation_id} && test "$active_owner_id" != {owner_id} || exit 220
    test "$active_record" = "OWNER $active_operation_id $active_owner_id $active_digest" || exit 221
foreign_journal_root="${{journal_root%/*}}/$active_operation_id"
foreign_transaction_path="$foreign_journal_root/transaction.v1"
test -d "$foreign_journal_root" && test ! -L "$foreign_journal_root" || exit 223
test -f "$foreign_transaction_path" && test ! -L "$foreign_transaction_path" || exit 224
foreign_transaction_encoding=$(rom_transaction_encoding "$foreign_transaction_path" "$active_digest") || exit 226
test "$foreign_transaction_encoding" = "$active_owner_encoding" || exit 227
toybox grep -Fq "\"operationId\":\"$active_operation_id\"" "$foreign_transaction_path" || exit 228
toybox grep -Fq "\"writerOwnerId\":\"$active_owner_id\"" "$foreign_transaction_path" || exit 229
    set +f
    for active_entry in {active_owner_dir}/* {active_owner_dir}/.[!.]* {active_owner_dir}/..?*; do
      test -e "$active_entry" || test -L "$active_entry" || continue
      test "$active_entry" = {active_owner_dir}/owner.v1 || exit 222
    done
  fi
}}
validate_foreign_staged_owner() {{
  foreign_staged_dir=$1
  test -d "$foreign_staged_dir" && test ! -L "$foreign_staged_dir" || return 1
  test -f "$foreign_staged_dir/owner.v1" && test ! -L "$foreign_staged_dir/owner.v1" || return 1
  foreign_owner_record=$(cat "$foreign_staged_dir/owner.v1") || return 1
  foreign_owner_encoding=canonical
  case "$foreign_owner_record" in
    *"$legacy_newline_suffix")
      foreign_owner_record=${{foreign_owner_record%"$legacy_newline_suffix"}}
      foreign_owner_encoding=legacy ;;
  esac
  set -f
  set -- $foreign_owner_record
  if [ "$#" -eq 4 ] && [ "$1" = OWNER ]; then
    foreign_operation_id=$2
    foreign_owner_id=$3
    foreign_digest=$4
  else
    set +f
    return 1
  fi
  set +f
  case "$foreign_operation_id" in rom-????????????????????????????????) ;; *) return 1 ;; esac
  case "$foreign_operation_id" in rom-*[!0-9a-f]*) return 1 ;; esac
  case "$foreign_owner_id" in
    writer-*) foreign_owner_token=${{foreign_owner_id#writer-}}; foreign_writer_token=1 ;;
    rom-*) foreign_owner_token=${{foreign_owner_id#rom-}}; foreign_writer_token=0 ;;
    *) return 1 ;;
  esac
  case "$foreign_owner_token" in ''|*[!0-9a-f]*) return 1 ;; esac
  foreign_owner_token_length=$(printf '%s' "$foreign_owner_token" | wc -c) || return 1
  if [ "$foreign_writer_token" = 1 ]; then
    test "$foreign_owner_token_length" -eq 32 || test "$foreign_owner_token_length" -eq 64 || return 1
  else
    test "$foreign_owner_token_length" -eq 32 || return 1
  fi
  case "$foreign_digest" in ''|*[!0-9a-f]*) return 1 ;; esac
  test "$(printf '%s' "$foreign_digest" | wc -c)" -eq 64 || return 1
  test "$foreign_operation_id" != {operation_id} && test "$foreign_owner_id" != {owner_id} || return 1
  foreign_expected_stage_dir={staged_owner_prefix}$foreign_owner_id
  test "$foreign_staged_dir" = "$foreign_expected_stage_dir" || return 1
  foreign_expected_owner_record="OWNER $foreign_operation_id $foreign_owner_id $foreign_digest"
  rom_recovery_record_matches "$foreign_staged_dir/owner.v1" "$foreign_expected_owner_record" "$foreign_owner_encoding" || return 1
  for foreign_owner_entry in "$foreign_staged_dir"/* "$foreign_staged_dir"/.[!.]* "$foreign_staged_dir"/..?*; do
    test -e "$foreign_owner_entry" || test -L "$foreign_owner_entry" || continue
    test "$foreign_owner_entry" = "$foreign_staged_dir/owner.v1" || return 1
  done
  foreign_journal_root="${{journal_root%/*}}/$foreign_operation_id"
  foreign_transaction_path="$foreign_journal_root/transaction.v1"
  test -d "$foreign_journal_root" && test ! -L "$foreign_journal_root" || return 1
  test -f "$foreign_transaction_path" && test ! -L "$foreign_transaction_path" || return 1
  foreign_transaction_encoding=$(rom_transaction_encoding "$foreign_transaction_path" "$foreign_digest") || return 1
  test "$foreign_transaction_encoding" = "$foreign_owner_encoding" || return 1
  toybox grep -Fq "\"operationId\":\"$foreign_operation_id\"" "$foreign_transaction_path" || return 1
  toybox grep -Fq "\"writerOwnerId\":\"$foreign_owner_id\"" "$foreign_transaction_path" || return 1
  foreign_bootstrap_id="$foreign_operation_id-bootstrap"
  foreign_bootstrap_started="$foreign_journal_root/invocation-$foreign_bootstrap_id.started"
  test -f "$foreign_bootstrap_started" && test ! -L "$foreign_bootstrap_started" || return 1
  foreign_bootstrap_record="DISPATCH $foreign_operation_id $foreign_owner_id $foreign_digest $foreign_bootstrap_id bootstrap"
  foreign_bootstrap_bytes=$(cat "$foreign_bootstrap_started") || return 1
  foreign_bootstrap_encoding=canonical
  case "$foreign_bootstrap_bytes" in
    *"$legacy_newline_suffix")
      foreign_bootstrap_bytes=${{foreign_bootstrap_bytes%"$legacy_newline_suffix"}}
      foreign_bootstrap_encoding=legacy ;;
  esac
  foreign_later_record_encoding=canonical
  if [ "$foreign_transaction_encoding" = legacy ]; then foreign_later_record_encoding=either; fi
  rom_recovery_record_matches "$foreign_bootstrap_started" "$foreign_bootstrap_record" "$foreign_later_record_encoding" || return 1
  for foreign_journal_entry in "$foreign_journal_root"/* "$foreign_journal_root"/.[!.]* "$foreign_journal_root"/..?*; do
    test -e "$foreign_journal_entry" || test -L "$foreign_journal_entry" || continue
    test -f "$foreign_journal_entry" && test ! -L "$foreign_journal_entry" || return 1
    test "$foreign_journal_entry" = "$foreign_transaction_path" || test "$foreign_journal_entry" = "$foreign_bootstrap_started" || return 1
  done
  foreign_remote_root={remote_root_prefix}$foreign_operation_id
  test ! -e "$foreign_remote_root" && test ! -L "$foreign_remote_root" || return 1
  foreign_stage_identity="$foreign_operation_id,$foreign_owner_id,$foreign_digest,$foreign_owner_encoding,$foreign_transaction_encoding,$foreign_bootstrap_encoding"
}}
foreign_staged_owner=0
foreign_staged_owner_invalid=0
foreign_staged_evidence=
for staged_entry in {writer_lock}.staged-owner-*; do
  test -e "$staged_entry" || test -L "$staged_entry" || continue
  if [ "$staged_entry" != {staged_owner_dir} ]; then
    foreign_staged_owner=1
    if validate_foreign_staged_owner "$staged_entry"; then
      foreign_staged_evidence="$foreign_staged_evidence$foreign_stage_identity;"
    else
      foreign_staged_owner_invalid=1
    fi
  fi
done
foreign_staged_owners=none
if [ "$foreign_staged_owner_invalid" = 1 ]; then
  foreign_staged_owners=unknown
elif [ "$foreign_staged_owner" = 1 ]; then
  foreign_staged_digest_line=$(printf '%s' "$foreign_staged_evidence" | sha256sum) || exit 240
  foreign_staged_digest=${{foreign_staged_digest_line%% *}}
  case "$foreign_staged_digest" in *[!0-9a-f]*|'') exit 241 ;; esac
  test "$(printf '%s' "$foreign_staged_digest" | wc -c)" -eq 64 || exit 241
  foreign_staged_owners=$foreign_staged_digest
  active_owner_present=0
  validate_foreign_active_owner
  if [ "$active_owner_present" = 1 ]; then foreign_staged_owner_invalid=1; foreign_staged_owners=unknown; fi
fi
if (test -e {staged_owner_dir} || test -L {staged_owner_dir}) \
  && (test -e {retired_owner_dir} || test -L {retired_owner_dir}); then
  owner=invalid
  lock=ambiguous
elif [ "$foreign_staged_owner_invalid" = 1 ]; then
  owner=invalid
  lock=ambiguous
elif test -e {staged_owner_dir} || test -L {staged_owner_dir}; then
  if test -d {staged_owner_dir} && test ! -L {staged_owner_dir} && test -f {staged_owner_dir}/owner.v1 && test ! -L {staged_owner_dir}/owner.v1; then
if rom_recovery_record_matches {staged_owner_dir}/owner.v1 {expected_owner_record} "$owner_record_encoding"; then owner={owner_id}; lock=staged
    else owner=invalid; lock=ambiguous
    fi
    for staged_entry in {staged_owner_dir}/* {staged_owner_dir}/.[!.]* {staged_owner_dir}/..?*; do
      test -e "$staged_entry" || test -L "$staged_entry" || continue
      if [ "$staged_entry" != {staged_owner_dir}/owner.v1 ]; then owner=invalid; lock=ambiguous; fi
    done
    if [ "$lock" = staged ]; then
      validate_foreign_active_owner
      if [ "$active_owner_present" = 1 ]; then lock=staged_foreign; fi
      bootstrap_owner_state=1
    fi
  else owner=invalid; lock=ambiguous
  fi
elif test -e {retired_owner_dir} || test -L {retired_owner_dir}; then
  if test -d {retired_owner_dir} && test ! -L {retired_owner_dir} && test -f {retired_owner_dir}/owner.v1 && test ! -L {retired_owner_dir}/owner.v1; then
if rom_recovery_record_matches {retired_owner_dir}/owner.v1 {expected_owner_record} "$owner_record_encoding"; then owner={owner_id}; lock=retired
    else owner=invalid; lock=ambiguous
    fi
    for retired_entry in {retired_owner_dir}/* {retired_owner_dir}/.[!.]* {retired_owner_dir}/..?*; do
      test -e "$retired_entry" || test -L "$retired_entry" || continue
      if [ "$retired_entry" != {retired_owner_dir}/owner.v1 ]; then owner=invalid; lock=ambiguous; fi
    done
    if [ "$lock" = retired ]; then
      validate_foreign_active_owner
      if [ "$active_owner_present" = 1 ]; then lock=retired_foreign; fi
      bootstrap_owner_state=1
    fi
  else owner=invalid; lock=ambiguous
  fi
elif test -e {writer_lock} || test -L {writer_lock}; then
  if test -d {writer_lock} && test ! -L {writer_lock}; then
    lock=empty
    for entry in {writer_lock}/* {writer_lock}/.[!.]* {writer_lock}/..?*; do
      test -e "$entry" || test -L "$entry" || continue
      if [ "$entry" != {active_owner_dir} ]; then lock=ambiguous; owner=invalid; break; fi
    done
    if [ "$lock" != ambiguous ] && (test -e {active_owner_dir} || test -L {active_owner_dir}); then
      if test -d {active_owner_dir} && test ! -L {active_owner_dir} && test -f {active_owner_dir}/owner.v1 && test ! -L {active_owner_dir}/owner.v1; then
        active_record=$(cat {active_owner_dir}/owner.v1) || active_record=invalid
if rom_recovery_record_matches {active_owner_dir}/owner.v1 {expected_owner_record} "$owner_record_encoding"; then owner={owner_id}; lock=owned
        else owner=invalid; lock=ambiguous
        fi
        for active_entry in {active_owner_dir}/* {active_owner_dir}/.[!.]* {active_owner_dir}/..?*; do
          test -e "$active_entry" || test -L "$active_entry" || continue
          if [ "$active_entry" != {active_owner_dir}/owner.v1 ]; then lock=ambiguous; owner=invalid; fi
        done
      else lock=ambiguous; owner=invalid
      fi
    fi
  else lock=ambiguous; owner=invalid
  fi
fi
if [ "$bootstrap_started_without_terminal" = 1 ]; then
  bootstrap_owner_valid=0
  if [ "$bootstrap_owner_state" = 1 ] && [ "$owner" = "$owner_id_value" ]; then bootstrap_owner_valid=1
  elif [ "$bootstrap_owner_state" = 0 ] && [ "$owner" = none ] && [ "$lock" = empty ]; then bootstrap_owner_valid=1
  fi
  if [ "$helpers" = complete ] \
    && [ "$nonbootstrap_invocation_record" = 0 ] \
    && [ "$cleanup_record" = missing ] \
    && [ "$cleanupInvocation" = not_started ] \
    && [ "$cleanupLock" = not_applicable ] \
    && [ "$terminal" = missing ] \
    && [ "$helper_root" = absent ] \
    && [ "$helperArtifacts" = absent ] \
    && [ "$bootstrap_owner_valid" = 1 ] \
    && [ "$writer" = idle ]; then
    helpers=complete
  else
    helpers=incomplete
  fi
fi
printf 'JOURNAL %s owner=%s lock=%s writer=%s terminal=%s helpers=%s cleanupInvocation=%s cleanupLock=%s helperRoot=%s helperArtifacts=%s foreignStagedOwners=%s transaction=%s\n' {operation_id} "$owner" "$lock" "$writer" "$terminal" "$helpers" "$cleanupInvocation" "$cleanupLock" "$helper_root" "$helperArtifacts" "$foreign_staged_owners" "$transaction""#
    ))
}

fn parse_remote_journal_status(
    output: &str,
    query_id: &str,
    operation_id: &str,
    expected_owner_id: &str,
    expected_transaction_digest: &str,
) -> Result<Option<RemoteJournalObservation>, String> {
    if !valid_operation_id(query_id)
        || !valid_operation_id(operation_id)
        || !valid_writer_owner_id(expected_owner_id)
        || !is_sha256(expected_transaction_digest)
    {
        return Err("expected remote ROM journal identity is malformed".to_owned());
    }
    let expected_ready = format!("READY {query_id}");
    if output.lines().next() != Some(expected_ready.as_str()) {
        return Err("remote ROM journal readiness identity is malformed".to_owned());
    }
    let response_records = remote_status_evidence_records(output)
        .ok_or_else(|| "remote ROM journal response records are malformed".to_owned())?;
    let line = response_records
        .first()
        .copied()
        .ok_or_else(|| "remote ROM journal response is empty".to_owned())?;
    let auxiliary_records = &response_records[1..];
    // The collector rechecks these records against the quiescence result before
    // using them for settlement.
    let publish_evidence =
        parse_remote_publish_evidence_records(auxiliary_records, operation_id, true)?;
    let recovery_artifact_cleanup = if publish_evidence
        .values()
        .any(|evidence| evidence.recovery_root_present)
    {
        RemoteRecoveryArtifactCleanup::Pending
    } else {
        RemoteRecoveryArtifactCleanup::NotCreated
    };
    let fields = line.split_ascii_whitespace().collect::<Vec<_>>();
    if fields.len() != 13 || fields[0] != "JOURNAL" || fields[1] != operation_id {
        return Err("remote ROM journal response identity is malformed".to_owned());
    }
    let mut values = BTreeMap::new();
    for field in &fields[2..] {
        let (key, value) = field
            .split_once('=')
            .ok_or_else(|| "remote ROM journal response field is malformed".to_owned())?;
        if values.insert(key, value).is_some() {
            return Err("remote ROM journal response repeats a field".to_owned());
        }
    }
    if values.len() != 11
        || ![
            "owner",
            "lock",
            "writer",
            "terminal",
            "helpers",
            "cleanupInvocation",
            "cleanupLock",
            "helperRoot",
            "helperArtifacts",
            "foreignStagedOwners",
            "transaction",
        ]
        .iter()
        .all(|key| values.contains_key(key))
    {
        return Err("remote ROM journal response is incomplete".to_owned());
    }
    if values["foreignStagedOwners"] != "none" && !is_sha256(values["foreignStagedOwners"]) {
        return Ok(None);
    }
    let no_remote_dispatch = values["transaction"] == "missing"
        && values["writer"] == "idle"
        && values["helpers"] == "complete"
        && values["terminal"] == "missing"
        && values["cleanupInvocation"] == "not_started"
        && values["cleanupLock"] == "not_applicable"
        && values["helperRoot"] == "absent"
        && values["helperArtifacts"] == "absent"
        && values["owner"] == "none"
        && values["lock"] == "absent";
    if no_remote_dispatch {
        return Ok(Some(RemoteJournalObservation {
            artifact_cleanup: RemoteArtifactCleanup::NotCreated,
            recovery_artifact_cleanup,
            writer_lock_disposition: RemoteWriterLockDisposition::NotCreated,
        }));
    }
    if values["transaction"] != expected_transaction_digest
        || values["writer"] != "idle"
        || !matches!(values["helpers"], "complete" | "incomplete")
        || !matches!(values["helperArtifacts"], "complete" | "absent" | "invalid")
    {
        return Ok(None);
    }
    // A stopped bootstrap must retain its exact owner record or prove it never
    // published one, with no later dispatch or helper artifacts.
    let bootstrap_stopped_before_owner_publication = values["terminal"] == "missing"
        && values["helpers"] == "complete"
        && values["cleanupInvocation"] == "not_started"
        && values["cleanupLock"] == "not_applicable"
        && values["helperRoot"] == "absent"
        && values["helperArtifacts"] == "absent"
        && matches!(values["lock"], "empty" | "absent")
        && values["owner"] == "none"
        && values["writer"] == "idle";
    if bootstrap_stopped_before_owner_publication {
        return Ok(Some(RemoteJournalObservation {
            artifact_cleanup: RemoteArtifactCleanup::NotCreated,
            recovery_artifact_cleanup,
            writer_lock_disposition: RemoteWriterLockDisposition::NotCreated,
        }));
    }
    // A no-create settlement also accepts an exact staged or retired owner
    // when the writer mutex is idle and no competing operation can mutate.
    let bootstrap_stopped_before_activation = values["terminal"] == "missing"
        && values["helpers"] == "complete"
        && values["cleanupInvocation"] == "not_started"
        && values["cleanupLock"] == "not_applicable"
        && values["helperRoot"] == "absent"
        && values["helperArtifacts"] == "absent"
        && matches!(
            values["lock"],
            "staged" | "retired" | "staged_foreign" | "retired_foreign"
        )
        && values["owner"] == expected_owner_id
        && values["writer"] == "idle";
    if bootstrap_stopped_before_activation {
        return Ok(Some(RemoteJournalObservation {
            artifact_cleanup: RemoteArtifactCleanup::NotCreated,
            recovery_artifact_cleanup,
            writer_lock_disposition: RemoteWriterLockDisposition::Retained,
        }));
    }
    // Pre-cleanup settlement requires well-formed terminal records and an idle
    // writer. A failed publish terminal still completes its invocation record;
    // destination readback must match the baseline or full source result.
    // A retired owner is accepted only after no different owner is active,
    // since that owner could change the destination during readback.
    let cleanup_was_never_started = values["terminal"] == "missing"
        && values["cleanupInvocation"] == "not_started"
        && values["cleanupLock"] == "not_applicable"
        && values["helperRoot"] == "present"
        && values["helperArtifacts"] == "complete"
        && matches!(values["lock"], "owned" | "retired")
        && values["owner"] == expected_owner_id;
    if cleanup_was_never_started {
        return Ok(Some(RemoteJournalObservation {
            artifact_cleanup: RemoteArtifactCleanup::Pending,
            recovery_artifact_cleanup,
            writer_lock_disposition: match values["lock"] {
                "owned" => RemoteWriterLockDisposition::Retained,
                "retired" => RemoteWriterLockDisposition::Released,
                _ => return Ok(None),
            },
        }));
    }
    if values["helpers"] != "complete"
        || values["cleanupInvocation"] != "complete"
        || !matches!(values["cleanupLock"], "released" | "retained")
    {
        return Ok(None);
    }
    let artifact_cleanup = match (values["terminal"], values["helperRoot"]) {
        ("cleaned", "absent") => RemoteArtifactCleanup::Cleaned,
        ("pending", "present" | "absent") => RemoteArtifactCleanup::Pending,
        _ => return Ok(None),
    };
    let writer_lock_disposition = match (values["lock"], values["owner"], values["cleanupLock"]) {
        ("absent", "none", "retained") => RemoteWriterLockDisposition::Retained,
        ("empty", "none", "released") => RemoteWriterLockDisposition::Released,
        ("empty", "none", "retained") => RemoteWriterLockDisposition::Retained,
        ("absent", "none", "released") => RemoteWriterLockDisposition::Released,
        ("retired", owner, _) if owner == expected_owner_id => {
            RemoteWriterLockDisposition::Released
        }
        ("owned", owner, "retained") if owner == expected_owner_id => {
            RemoteWriterLockDisposition::Retained
        }
        _ => return Ok(None),
    };
    if !matches!(values["lock"], "absent" | "empty" | "owned" | "retired")
        || (values["owner"] != "none" && values["owner"] != expected_owner_id)
    {
        return Ok(None);
    }
    Ok(Some(RemoteJournalObservation {
        artifact_cleanup,
        recovery_artifact_cleanup,
        writer_lock_disposition,
    }))
}

#[cfg(test)]
mod setup_session_engine_entry_tests {
    use super::cli_test_server::{
        FakeAdbServer, ServerBehavior, TEST_STORAGE_MOUNT_REPORT,
        TEST_STORAGE_MOUNT_REPORT_WITH_REMOVABLE, TEST_STORAGE_VOLUME_REPORT,
        TEST_STORAGE_VOLUME_REPORT_WITH_REMOVABLE,
    };
    #[cfg(unix)]
    use std::io::{BufRead, BufReader, Read};
    use std::{
        fs,
        io::Write,
        path::{Path, PathBuf},
        process::Stdio,
    };

    fn write_profile(root: &Path, profile_id: &str) {
        fs::write(
            root.join("device_profiles").join(format!("{profile_id}.yaml")),
            format!(
                "schema_version: 1\nkind: device_profile\nid: {profile_id}\nname: {profile_id}\nmatch:\n  manufacturer_contains: [AYANEO]\ncapability_defaults:\n  adb_available: true\n  apk_install: true\n  shared_storage_write: true\n  app_launch: true\n  shell_command: true\n  package_remove_for_user: false\n  root_shell: false\n  app_data_write: false\n"
            ),
        )
        .unwrap();
    }

    fn write_plan(root: &Path, plan_id: &str, profile_id: &str) {
        fs::write(
            root.join("device_plans").join(format!("{plan_id}.yaml")),
            format!(
                "schema_version: 1\nkind: device_plan\nid: {plan_id}\nname: {plan_id}\ndevice_profile_ref: {profile_id}\nrecipes:\n  - recipe_ref: shared.recipe\n    selected_by_default: true\n"
            ),
        )
        .unwrap();
    }

    fn write_setup_catalog(catalog_root: &Path, configuration_root: &Path) -> (PathBuf, Vec<u8>) {
        for directory in ["apps", "recipes", "device_profiles", "device_plans"] {
            fs::create_dir_all(catalog_root.join(directory)).unwrap();
        }
        fs::write(
            catalog_root.join("recipes/shared.yaml"),
            "schema_version: 1\nkind: recipe\nid: shared.recipe\nname: Shared recipe\nrecipe_dependencies: []\nprovides: {features: []}\ninputs:\n  value:\n    type: string\n    required: false\n    default: current\nartifacts: {}\nsteps: []\n",
        )
        .unwrap();
        write_profile(catalog_root, "profile.alpha");
        write_profile(catalog_root, "profile.beta");
        write_plan(catalog_root, "plan.alpha", "profile.alpha");
        write_plan(catalog_root, "plan.beta", "profile.beta");

        fs::create_dir_all(configuration_root).unwrap();
        let saved_path = configuration_root.join("saved.alpha.yaml");
        let mut saved = crate::user_configuration::parse_user_configuration(
            "schema_version: 3\nkind: user_configuration\nid: saved.alpha\nname: Saved Alpha\ndevice_plan: plan.alpha\nselected_recipes: [shared.recipe]\nbindings:\n  shared.recipe/value: {value: saved-value}\ncompatibility:\n  device_plan: {id: plan.alpha, label: Alpha, fingerprint: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa}\n  recipes: []\n",
        )
        .unwrap();
        crate::user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &saved_path,
            catalog_root,
        )
        .unwrap();
        let bytes = crate::user_configuration::emit_user_configuration_yaml(&saved)
            .unwrap()
            .into_bytes();
        fs::write(&saved_path, &bytes).unwrap();
        (saved_path, bytes)
    }

    fn write_setup_location_fixture(
        catalog_root: &Path,
        configuration_root: &Path,
    ) -> (PathBuf, Vec<u8>, PathBuf, Vec<u8>) {
        let (saved_path, _) = write_setup_catalog(catalog_root, configuration_root);
        let recipe_path = catalog_root.join("recipes/shared.yaml");
        let recipe = fs::read_to_string(&recipe_path).unwrap();
        let recipe = recipe.replace(
            "  value:\n    type: string\n    required: false\n    default: current\n",
            "  save_location:\n    type: setup_location_ref\n    required: true\n  value:\n    type: string\n    required: false\n    default: current\n",
        );
        assert_ne!(recipe, fs::read_to_string(&recipe_path).unwrap());
        fs::write(&recipe_path, recipe).unwrap();
        let saved_bytes = refresh_saved_setup_baseline(&saved_path, catalog_root);
        let recipe_a = fs::read(&recipe_path).unwrap();
        let recipe_b = String::from_utf8(recipe_a)
            .unwrap()
            .replace("name: Shared recipe", "name: Changed recipe")
            .into_bytes();
        assert_ne!(fs::read(&recipe_path).unwrap(), recipe_b);
        (saved_path, saved_bytes, recipe_path, recipe_b)
    }

    fn add_api_bounded_permission_step(catalog_root: &Path, saved_path: &Path) -> Vec<u8> {
        fs::write(
            catalog_root.join("apps/test.app.yaml"),
            "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\ncategory: emulator\npackage_id: com.example.test\nartifacts: {}\npermission_sets:\n  baseline:\n    runtime:\n      - permission: android.permission.POST_NOTIFICATIONS\n        android_api_min: 30\ntargets: {}\nconfigurations: {}\nmetadata: {}\n",
        )
        .unwrap();
        let recipe_path = catalog_root.join("recipes/shared.yaml");
        let recipe = fs::read_to_string(&recipe_path).unwrap();
        let recipe = recipe.replace(
            "steps: []",
            "steps:\n  - id: grant\n    type: grant_permissions\n    app_ref: test.app\n    name: Grant app permissions\n    user_toggleable: false\n    dependencies: []\n    constraints:\n      capabilities: []\n      conflicts_with: []\n    skip_if: []\n    params:\n      permission_set: baseline\n      policy:\n        on_failure: warn\n    verify: []",
        );
        assert_ne!(recipe, fs::read_to_string(&recipe_path).unwrap());
        fs::write(recipe_path, recipe).unwrap();
        refresh_saved_setup_baseline(saved_path, catalog_root)
    }

    fn add_template_configuration(
        catalog_root: &Path,
        saved_path: &Path,
        template_filename: &str,
    ) -> (PathBuf, Vec<u8>) {
        let authored_template_path = format!("test.app/{template_filename}");
        let template_path = catalog_root.join("apps").join(&authored_template_path);
        fs::create_dir_all(template_path.parent().unwrap()).unwrap();
        let app_definition = "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\ncategory: emulator\npackage_id: com.example.test\nartifacts: {}\ntargets:\n  config:\n    kind: file\n    location: external_app_data\n    path: files/test.cfg\nconfigurations:\n  main:\n    format: key_value/v1\n    target: config\n    templates:\n      default:\n        path: test.app/default.cfg\n        variables: {}\n    managed_properties: {}\nmetadata: {}\n"
            .replace("test.app/default.cfg", &authored_template_path);
        fs::write(catalog_root.join("apps/test.app.yaml"), app_definition).unwrap();
        fs::write(&template_path, "frame_limit=30\n").unwrap();
        let recipe_path = catalog_root.join("recipes/shared.yaml");
        let recipe = fs::read_to_string(&recipe_path).unwrap();
        let recipe = format!(
            "{recipe}\nconfig:\n  app_ref: test.app\n  configuration: main\n  target: config\n  base:\n    template: default\n  variables: {{}}\n"
        );
        fs::write(recipe_path, recipe).unwrap();
        let saved_bytes = refresh_saved_setup_baseline(saved_path, catalog_root);
        (template_path, saved_bytes)
    }

    fn refresh_saved_setup_baseline(saved_path: &Path, catalog_root: &Path) -> Vec<u8> {
        let mut saved = crate::user_configuration::parse_user_configuration(
            &fs::read_to_string(saved_path).unwrap(),
        )
        .unwrap();
        crate::user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            saved_path,
            catalog_root,
        )
        .unwrap();
        let bytes = crate::user_configuration::emit_user_configuration_yaml(&saved)
            .unwrap()
            .into_bytes();
        fs::write(saved_path, &bytes).unwrap();
        bytes
    }

    fn keep_only_alpha_profile(catalog_root: &Path, saved_path: &Path, explicit: bool) -> Vec<u8> {
        fs::remove_file(catalog_root.join("device_profiles/profile.beta.yaml")).unwrap();
        fs::remove_file(catalog_root.join("device_plans/plan.beta.yaml")).unwrap();
        if explicit {
            let profile_path = catalog_root.join("device_profiles/profile.alpha.yaml");
            let profile = fs::read_to_string(&profile_path).unwrap();
            let profile = profile.replace(
                "capability_defaults:",
                "metadata:\n  selection_policy: explicit_operator_selection\ncapability_defaults:",
            );
            fs::write(profile_path, profile).unwrap();
        }
        refresh_saved_setup_baseline(saved_path, catalog_root)
    }

    fn reassign_saved_plan(saved_path: &Path, catalog_root: &Path, plan_id: &str) -> Vec<u8> {
        let saved = fs::read_to_string(saved_path).unwrap();
        fs::write(saved_path, saved.replace("plan.alpha", plan_id)).unwrap();
        refresh_saved_setup_baseline(saved_path, catalog_root)
    }

    fn run_setup_cli_in_child(
        server: &FakeAdbServer,
        temp: &tempfile::TempDir,
        catalog_root: &Path,
        configuration_root: &Path,
        input: &[u8],
    ) -> serde_json::Value {
        collect_setup_output(
            spawn_setup_cli_child(server, temp, catalog_root, configuration_root),
            input,
        )
    }

    fn collect_setup_output(
        (mut child, result_path): (std::process::Child, PathBuf),
        input: &[u8],
    ) -> serde_json::Value {
        child
            .stdin
            .take()
            .expect("pipe current setup choice into CLI")
            .write_all(input)
            .expect("send current setup choice");
        let mut stdout = child.stdout.take().expect("pipe Engine CLI stdout");
        let stdout_reader = std::thread::spawn(move || {
            let mut captured = Vec::new();
            std::io::Read::read_to_end(&mut stdout, &mut captured).expect("read Engine CLI stdout");
            captured
        });
        let mut stderr = child.stderr.take().expect("pipe Engine CLI stderr");
        let stderr_reader = std::thread::spawn(move || {
            let mut captured = Vec::new();
            std::io::Read::read_to_end(&mut stderr, &mut captured).expect("read Engine CLI stderr");
            captured
        });
        super::super::test_support::wait_for_exit(&mut child);
        child.wait().expect("collect Engine CLI process status");
        let actual_stdout = stdout_reader.join().expect("join Engine CLI stdout reader");
        let actual_stderr = stderr_reader.join().expect("join Engine CLI stderr reader");
        let mut result: serde_json::Value =
            serde_json::from_slice(&fs::read(result_path).unwrap()).unwrap();
        result["actualStdout"] = serde_json::json!(String::from_utf8_lossy(&actual_stdout));
        result["actualStderr"] = serde_json::json!(String::from_utf8_lossy(&actual_stderr));
        result
    }

    fn spawn_setup_cli_child(
        server: &FakeAdbServer,
        temp: &tempfile::TempDir,
        catalog_root: &Path,
        configuration_root: &Path,
    ) -> (std::process::Child, PathBuf) {
        let executable = std::env::current_exe().unwrap();
        let args = vec![
            "setup".to_string(),
            "describe".to_string(),
            "--catalog-root".to_string(),
            catalog_root.display().to_string(),
            "--saved".to_string(),
            "saved.alpha".to_string(),
            "--serial".to_string(),
            "device-1".to_string(),
            "--adb".to_string(),
            executable.display().to_string(),
            "--config-root".to_string(),
            configuration_root.display().to_string(),
        ];
        spawn_engine_cli_child(server, temp, args)
    }

    fn spawn_engine_cli_child(
        server: &FakeAdbServer,
        temp: &tempfile::TempDir,
        args: Vec<String>,
    ) -> (std::process::Child, PathBuf) {
        let home = temp.path().join("home");
        let local_app_data = temp.path().join("local-app-data");
        let state_home = temp.path().join("state-home");
        let result_path = temp.path().join("result.json");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&local_app_data).unwrap();
        fs::create_dir_all(&state_home).unwrap();
        let executable = std::env::current_exe().unwrap();
        let mut command =
            super::super::test_support::make_child_command(&home, &local_app_data, &state_home);
        command
            .env(super::super::test_support::CHILD_MODE, "rom-cli")
            .env(
                super::super::test_support::ROM_CLI_ARGS,
                serde_json::to_string(&args).unwrap(),
            )
            .env(super::super::test_support::RESULT_PATH, &result_path)
            .env(
                super::super::test_support::ROM_CLI_TEST_ADB_ENDPOINT,
                server.endpoint().to_string(),
            )
            .env(
                super::super::test_support::ROM_CLI_TEST_ADB_SERVER_PID,
                std::process::id().to_string(),
            )
            .env(
                super::super::test_support::ROM_CLI_TEST_ADB_SERVER_EXECUTABLE,
                executable,
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        (
            command.spawn().expect("spawn isolated Engine CLI fixture"),
            result_path,
        )
    }

    #[cfg(unix)]
    fn library_setup(temp: &tempfile::TempDir, user: bool) -> PathBuf {
        let root = temp.path().join("catalog");
        let source_root = temp.path().join("source-root");
        fs::create_dir_all(&source_root).unwrap();
        let source_path = source_root.join("private-template.cfg");
        let (saved, _, recipe, _) =
            write_setup_location_fixture(&root, &temp.path().join("user-configurations"));
        fs::create_dir(root.join("apps/example")).unwrap();
        fs::write(
            root.join("apps/example.yaml"),
            r#"schema_version: 1
kind: app_definition
id: example
name: Example
package_id: com.example.app
targets:
  settings: {kind: file, location: app_data, path: files/settings.cfg}
configurations:
  main:
    format: key_value/v1
    target: settings
    templates:
      default:
        path: example/default.cfg
        variables: {driver: string, destination: device_path}
    managed_properties:
      driver:
        path: [driver]
        type: string
        validators: {allowed_values: [saved-value, fresh-value]}
      mode: {path: [mode], type: boolean}
"#,
        )
        .unwrap();
        let template = concat!(
            "\t# fixture header\r\n",
            " \t\r\n",
            "driver \t= \t{{emuchef:driver}} # driver note\r\n",
            "folder\t=\t{{emuchef:destination}}\r\n",
            "mode = false # default mode\r\n",
            "unknown=keep # literal note\r\n",
        );
        fs::write(root.join("apps/example/default.cfg"), template).unwrap();
        fs::write(&source_path, template).unwrap();
        let base = if user {
            "{input: file, variables: {driver: string, destination: device_path}}"
        } else {
            "{template: default}"
        };
        let mut text = fs::read_to_string(&recipe)
            .unwrap()
            .replace(
                "inputs:\n",
                &format!(
                    "inputs:\n  file: {{type: file, required: false, validation: {{allowed_prefixes: [{}]}}}}\n",
                    serde_json::to_string(source_root.to_str().unwrap()).unwrap()
                ),
            )
            .replace(
                "type: setup_location_ref",
                "type: setup_location_ref\n    label: /private/secret-label",
            );
        text.push_str(&format!("config:\n  app_ref: example\n  configuration: main\n  target: settings\n  base: {base}\n  variables: {{driver: value, destination: save_location}}\n  properties:\n    driver: {{required: true}}\n    mode: {{override: {{value: true}}}}\n"));
        if user {
            text.push_str("  unmanaged_literals:\n    - {path: [custom_extension], type: string, value: declared}\n");
        }
        fs::write(recipe, text).unwrap();
        if user {
            let value = serde_json::to_string(source_path.to_str().unwrap()).unwrap();
            let text = fs::read_to_string(&saved).unwrap().replace(
                "bindings:\n",
                &format!("bindings:\n  shared.recipe/file: {{value: {value}}}\n"),
            );
            fs::write(&saved, text).unwrap();
        }
        refresh_saved_setup_baseline(&saved, &root);
        saved
    }

    #[cfg(unix)]
    fn library_command(
        temp: &tempfile::TempDir,
        server: &FakeAdbServer,
        action: &str,
        entry: &str,
        input: &[u8],
        exit: i32,
    ) -> serde_json::Value {
        let catalog = temp.path().join("catalog");
        let config = temp.path().join("user-configurations");
        let file = temp.path().join("source-root/private-template.cfg");
        let executable = std::env::current_exe().unwrap();
        let mut args = vec!["config", "library", action];
        if action != "list" {
            args.extend(["--catalog-root", catalog.to_str().unwrap()]);
        }
        if action.starts_with("import-") {
            args.extend(["--app", "example", "--configuration", "main"]);
            if action == "import-user" {
                args.extend(["--file", file.to_str().unwrap()]);
            } else {
                args.extend(["--template", "default"]);
            }
        } else if action != "list" {
            args.extend([
                "--entry",
                entry,
                "--recipe",
                "shared.recipe",
                "--saved",
                "saved.alpha",
                "--serial",
                "device-1",
                "--config-root",
                config.to_str().unwrap(),
                "--adb",
                executable.to_str().unwrap(),
            ]);
        }
        let child =
            spawn_engine_cli_child(server, temp, args.into_iter().map(str::to_owned).collect());
        let process = collect_setup_output(child, input);
        for key in ["stdout", "stderr", "actualStdout", "actualStderr"] {
            let stream = process[key].as_str().unwrap();
            for private in [
                "device-1",
                "private-template",
                "secret-label",
                "/storage/",
                "8C4B-1A2F",
                "saved-value",
                "fresh-value",
                temp.path().to_str().unwrap(),
            ] {
                assert!(!stream.contains(private), "private data in {key}");
            }
        }
        assert_eq!(process["exitCode"], exit, "{action}: {process}");
        if exit == 0 && matches!(action, "review" | "save-generated") {
            let actual_stderr = process["actualStderr"].as_str().unwrap();
            assert!(actual_stderr.contains("Choose current storage for"));
            assert!(actual_stderr.contains("Relative folder under this volume [EmuChef]:"));
        }
        let snapshot = server.snapshot();
        assert_eq!(snapshot.publish_dispatches, 0);
        assert!(snapshot.shell_commands.iter().all(|command| matches!(
            command.as_str(),
            "getprop" | "dumpsys mount" | "sm list-volumes all"
        )));
        if exit != 0 {
            assert_eq!(process["stdout"], "");
            assert!(process["actualStderr"]
                .as_str()
                .unwrap()
                .contains(process["stderr"].as_str().unwrap().trim()));
            return process["stderr"].clone();
        }
        assert_eq!(process["stderr"], "");
        assert!(process["actualStdout"]
            .as_str()
            .unwrap()
            .contains(process["stdout"].as_str().unwrap().trim()));
        serde_json::from_str(process["stdout"].as_str().unwrap()).unwrap()
    }

    #[cfg(unix)]
    fn library_store(temp: &tempfile::TempDir) -> PathBuf {
        let state = if cfg!(target_os = "macos") {
            "home/Library/Application Support/EmuChef/Engine"
        } else {
            "state-home/emuchef/engine"
        };
        temp.path().join(state).join("configuration-library")
    }

    #[cfg(unix)]
    #[test]
    fn library_cli_reopens_generated_bytes_with_current_inputs_and_volume() {
        let temp = tempfile::tempdir().unwrap();
        let saved = library_setup(&temp, true);
        let source_path = temp.path().join("source-root/private-template.cfg");
        let original = fs::read_to_string(&saved).unwrap();
        assert!(original.contains(source_path.to_str().unwrap()));
        let server = FakeAdbServer::start("device-1", ServerBehavior::Stable, Vec::new());
        let command = |action, id, input: &[u8], exit| {
            library_command(&temp, &server, action, id, input, exit)
        };
        assert_eq!(command("list", "", b"", 1), "library_storage_unavailable\n");
        let imported = command("import-user", "", b"", 0);
        let source = imported["id"].as_str().unwrap();
        let store = library_store(&temp);
        let imported_archive = store.join(source).join("payload.cfg");
        assert_eq!(
            fs::read(&imported_archive).unwrap(),
            fs::read(&source_path).unwrap()
        );
        fs::remove_file(&source_path).unwrap();
        let choice = b"profile.alpha plan.alpha\n1\nFirst\n";
        let saved_id = command("save-generated", source, choice, 0);
        assert_eq!(saved_id["changes"], 1);
        let id = saved_id["id"].as_str().unwrap();
        let archive = store.join(id).join("payload.cfg");
        assert!(!archive.starts_with(temp.path().join("source-root")));
        let first = fs::read_to_string(&archive).unwrap();
        assert!(first.starts_with("\t# fixture header\n"));
        assert!(
            first.contains("/storage/emulated/0/First")
                && first.contains("saved-value")
                && first.contains("keep")
                && first
                    .lines()
                    .any(|line| line.starts_with("custom_extension") && line.contains("declared"))
        );
        assert!(first
            .lines()
            .any(|line| line.replace(' ', "") == "mode=true"));
        assert_eq!(fs::read_to_string(&saved).unwrap(), original);
        assert_eq!(
            command("list", "", b"", 0)["entries"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let updated = original.replace("saved-value", "fresh-value");
        assert_ne!(updated, original);
        fs::write(&saved, &updated).unwrap();
        server.set_storage_reports(
            TEST_STORAGE_MOUNT_REPORT_WITH_REMOVABLE.as_bytes().to_vec(),
            TEST_STORAGE_VOLUME_REPORT_WITH_REMOVABLE
                .as_bytes()
                .to_vec(),
        );
        let fresh = b"profile.alpha plan.alpha\n2\nSecond\n";
        assert_eq!(command("review", id, fresh, 0)["changes"], 1);
        let rebound = command("save-generated", id, fresh, 0);
        let next = fs::read_to_string(
            store
                .join(rebound["id"].as_str().unwrap())
                .join("payload.cfg"),
        )
        .unwrap();
        assert!(
            next.contains("/storage/8C4B-1A2F/Second")
                && next.contains("fresh-value")
                && next.contains("keep")
                && next
                    .lines()
                    .any(|line| line.starts_with("custom_extension") && line.contains("declared"))
        );
        assert!(!next.contains("saved-value") && !next.contains("/First"));
        assert_eq!(fs::read_to_string(&archive).unwrap(), first);
        assert_eq!(fs::read_to_string(&saved).unwrap(), updated);
        let outside_path = temp.path().join("outside/private-template.cfg");
        let outside_binding = updated.replace(
            source_path.to_str().unwrap(),
            outside_path.to_str().unwrap(),
        );
        fs::write(&saved, &outside_binding).unwrap();
        assert_eq!(
            command("review", id, fresh, 1),
            "library_current_binding_invalid\n"
        );
        fs::write(&saved, &updated).unwrap();
        fs::write(&archive, "tampered").unwrap();
        assert_eq!(command("review", id, fresh, 1), "library_entry_corrupt\n");
        fs::write(&archive, first).unwrap();
        fs::remove_file(store.join(source).join("payload.cfg")).unwrap();
        assert_eq!(command("review", id, fresh, 1), "library_entry_corrupt\n");
    }

    #[cfg(unix)]
    #[test]
    fn library_cli_rebinds_optional_template_without_saved_file_binding() {
        let temp = tempfile::tempdir().unwrap();
        let saved = library_setup(&temp, true);
        let source_path = temp.path().join("source-root/private-template.cfg");
        let mut configuration = crate::user_configuration::parse_user_configuration(
            &fs::read_to_string(&saved).unwrap(),
        )
        .unwrap();
        assert!(configuration
            .bindings
            .shift_remove("shared.recipe/file")
            .is_some());
        crate::user_configuration::prepare_configuration_for_v3_write(
            &mut configuration,
            &saved,
            &temp.path().join("catalog"),
        )
        .unwrap();
        let without_binding =
            crate::user_configuration::emit_user_configuration_yaml(&configuration).unwrap();
        fs::write(&saved, &without_binding).unwrap();

        let server = FakeAdbServer::start("device-1", ServerBehavior::Stable, Vec::new());
        let imported = library_command(&temp, &server, "import-user", "", b"", 0);
        let source = imported["id"].as_str().unwrap();
        let store = library_store(&temp);
        assert_eq!(
            fs::read(store.join(source).join("payload.cfg")).unwrap(),
            fs::read(&source_path).unwrap()
        );
        fs::remove_file(&source_path).unwrap();

        let generated = library_command(
            &temp,
            &server,
            "save-generated",
            source,
            b"profile.alpha plan.alpha\n1\nFirst\n",
            0,
        );
        assert_eq!(generated["changes"], 1);
        let generated_bytes = fs::read(
            store
                .join(generated["id"].as_str().unwrap())
                .join("payload.cfg"),
        )
        .unwrap();
        let generated_text = String::from_utf8(generated_bytes).unwrap();
        assert!(
            generated_text.contains("/storage/emulated/0/First")
                && generated_text.contains("saved-value")
                && generated_text.contains("keep")
        );
        assert_eq!(fs::read_to_string(&saved).unwrap(), without_binding);
        assert!(!fs::read_to_string(&saved)
            .unwrap()
            .contains(source_path.to_str().unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn library_cli_rechecks_catalog_setup_and_managed_values() {
        let temp = tempfile::tempdir().unwrap();
        let saved = library_setup(&temp, false);
        let original = fs::read_to_string(&saved).unwrap();
        let server = FakeAdbServer::start("device-1", ServerBehavior::Stable, Vec::new());
        let imported = library_command(&temp, &server, "import-catalog", "", b"", 0);
        let id = imported["id"].as_str().unwrap();
        let choice = b"profile.alpha plan.alpha\n1\nFirst\n";
        library_command(&temp, &server, "review", id, choice, 0);
        assert_eq!(
            library_command(
                &temp,
                &server,
                "review",
                id,
                b"profile.beta plan.beta\n1\nFirst\n",
                1
            ),
            "library_current_authority_invalid\n"
        );
        fs::write(&saved, original.replace("saved-value", "incompatible")).unwrap();
        assert_eq!(
            library_command(&temp, &server, "review", id, choice, 1),
            "library_current_configuration_invalid\n"
        );
        // Change a variable once during selection and once during the last
        // storage observation after review. Neither attempt may publish.
        for probe in [2, 9] {
            fs::write(&saved, &original).unwrap();
            let drift = FakeAdbServer::start("device-1", ServerBehavior::Stable, Vec::new());
            drift.change_catalog_on_storage_probe(
                probe,
                saved.clone(),
                original.replace("saved-value", "fresh-value").into_bytes(),
            );
            let error = library_command(&temp, &drift, "save-generated", id, choice, 1);
            assert!(error
                .as_str()
                .unwrap()
                .contains("library_current_authority_invalid"));
            assert_eq!(fs::read_dir(library_store(&temp)).unwrap().count(), 1);
            assert!(fs::read_to_string(&saved).unwrap().contains("fresh-value"));
        }
        fs::write(&saved, &original).unwrap();
        let changed = FakeAdbServer::start("device-1", ServerBehavior::Stable, Vec::new());
        changed.set_storage_reports(
            TEST_STORAGE_MOUNT_REPORT_WITH_REMOVABLE.as_bytes().to_vec(),
            TEST_STORAGE_VOLUME_REPORT_WITH_REMOVABLE
                .as_bytes()
                .to_vec(),
        );
        changed.change_storage_reports_on_transport_listing_request(
            17,
            TEST_STORAGE_MOUNT_REPORT.as_bytes().to_vec(),
            TEST_STORAGE_VOLUME_REPORT.as_bytes().to_vec(),
        );
        assert_eq!(
            library_command(
                &temp,
                &changed,
                "review",
                id,
                b"profile.alpha plan.alpha\n2\nSecond\n",
                1
            ),
            "library_current_authority_invalid\n"
        );
        let stale = FakeAdbServer::start(
            "device-1",
            ServerBehavior::ChangeTransportAfterChoice,
            Vec::new(),
        );
        assert_eq!(
            library_command(&temp, &stale, "review", id, choice, 1),
            "library_current_authority_invalid\n"
        );
        fs::write(
            temp.path().join("catalog/apps/example/default.cfg"),
            "driver=other\n",
        )
        .unwrap();
        assert_eq!(
            library_command(&temp, &server, "review", id, choice, 1),
            "library_catalog_changed\n"
        );
    }

    #[test]
    fn engine_entry_describes_saved_setup_without_device_or_state_mutation() {
        let temp = tempfile::tempdir().unwrap();
        let catalog_root = temp.path().join("catalog");
        let configuration_root = temp.path().join("user-configurations");
        let (saved_path, saved_bytes) = write_setup_catalog(&catalog_root, &configuration_root);
        let catalog_before = crate::catalog_source::capture_catalog(&catalog_root).unwrap();
        let config_names_before = fs::read_dir(&configuration_root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>();
        let server = FakeAdbServer::start("device-1", ServerBehavior::Stable, Vec::new());
        let process = run_setup_cli_in_child(
            &server,
            &temp,
            &catalog_root,
            &configuration_root,
            b"profile.alpha plan.alpha\n",
        );
        let snapshot = server.snapshot();

        assert_eq!(process["exitCode"], 0);
        let description: serde_json::Value =
            serde_json::from_str(process["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(description["status"], "ready");
        assert_eq!(description["profileId"], "profile.alpha");
        assert!(!description.to_string().contains("device-1"));
        assert!(snapshot
            .shell_commands
            .iter()
            .all(|command| command == "getprop"));
        assert_eq!(snapshot.publish_dispatches, 0);
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
        assert_eq!(
            crate::catalog_source::capture_catalog(&catalog_root)
                .unwrap()
                .content_sha256(),
            catalog_before.content_sha256()
        );
        let config_names_after = fs::read_dir(&configuration_root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(config_names_after, config_names_before);
    }

    #[test]
    fn engine_setup_child_drains_large_offer_output_before_waiting() {
        let temp = tempfile::tempdir().unwrap();
        let catalog_root = temp.path().join("catalog");
        let configuration_root = temp.path().join("user-configurations");
        let _ = write_setup_catalog(&catalog_root, &configuration_root);
        let profile_path = catalog_root.join("device_profiles/profile.alpha.yaml");
        let profile = fs::read_to_string(&profile_path).unwrap();
        let large_display_name = "A".repeat(256 * 1024);
        let large_profile = profile.replace(
            "name: profile.alpha",
            &format!("name: {large_display_name}"),
        );
        assert_ne!(
            profile, large_profile,
            "fixture display name must be replaced"
        );
        fs::write(profile_path, large_profile).unwrap();
        let server = FakeAdbServer::start("device-1", ServerBehavior::Stable, Vec::new());

        let process = run_setup_cli_in_child(
            &server,
            &temp,
            &catalog_root,
            &configuration_root,
            b"profile.alpha plan.alpha\n",
        );

        assert_eq!(process["exitCode"], 0);
        let actual_stderr = process["actualStderr"].as_str().unwrap();
        assert!(actual_stderr.len() > 64 * 1024);
        assert!(actual_stderr.contains(&large_display_name));
        let description: serde_json::Value =
            serde_json::from_str(process["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(description["status"], "ready");
        assert!(!process["actualStderr"]
            .as_str()
            .unwrap()
            .contains("device-1"));
    }

    #[test]
    fn engine_entry_rejects_transport_change_after_current_profile_choice() {
        let temp = tempfile::tempdir().unwrap();
        let catalog_root = temp.path().join("catalog");
        let configuration_root = temp.path().join("user-configurations");
        let (saved_path, saved_bytes) = write_setup_catalog(&catalog_root, &configuration_root);
        let catalog_before = crate::catalog_source::capture_catalog(&catalog_root).unwrap();
        let config_names_before = fs::read_dir(&configuration_root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>();
        let server = FakeAdbServer::start(
            "device-1",
            ServerBehavior::ChangeTransportAfterChoice,
            Vec::new(),
        );
        let process = run_setup_cli_in_child(
            &server,
            &temp,
            &catalog_root,
            &configuration_root,
            b"profile.alpha plan.alpha\n",
        );
        let snapshot = server.snapshot();

        assert_eq!(process["exitCode"], 1);
        assert!(process["stdout"].as_str().unwrap().is_empty());
        assert!(process["stderr"]
            .as_str()
            .unwrap()
            .contains("setup_session_changed"));
        assert!(snapshot
            .shell_commands
            .iter()
            .all(|command| command == "getprop"));
        assert_eq!(snapshot.publish_dispatches, 0);
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
        assert_eq!(
            crate::catalog_source::capture_catalog(&catalog_root)
                .unwrap()
                .content_sha256(),
            catalog_before.content_sha256()
        );
        let config_names_after = fs::read_dir(&configuration_root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(config_names_after, config_names_before);
    }

    #[test]
    fn engine_entry_requires_choice_for_a_single_profile_that_disables_automatic_matching() {
        let temp = tempfile::tempdir().unwrap();
        let catalog_root = temp.path().join("catalog");
        let configuration_root = temp.path().join("user-configurations");
        let (saved_path, _) = write_setup_catalog(&catalog_root, &configuration_root);
        let saved_bytes = keep_only_alpha_profile(&catalog_root, &saved_path, true);
        let server = FakeAdbServer::start("device-1", ServerBehavior::Stable, Vec::new());

        let process =
            run_setup_cli_in_child(&server, &temp, &catalog_root, &configuration_root, b"");

        assert_eq!(process["exitCode"], 3);
        assert!(process["stdout"].as_str().unwrap().is_empty());
        assert!(process["stderr"]
            .as_str()
            .unwrap()
            .contains("affirmative choice"));
        assert!(!process["actualStdout"].as_str().unwrap().contains("status"));
        assert!(process["actualStderr"]
            .as_str()
            .unwrap()
            .contains("Choose a profile and plan from this offer:"));

        let confirmed = run_setup_cli_in_child(
            &server,
            &temp,
            &catalog_root,
            &configuration_root,
            b"profile.alpha plan.alpha\n",
        );
        assert_eq!(confirmed["exitCode"], 0, "error: {}", confirmed["stderr"]);
        let description: serde_json::Value =
            serde_json::from_str(confirmed["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(description["status"], "ready");
        assert_eq!(description["profileId"], "profile.alpha");
        assert!(confirmed["actualStdout"]
            .as_str()
            .unwrap()
            .contains(confirmed["stdout"].as_str().unwrap()));
        assert!(!confirmed["actualStdout"]
            .as_str()
            .unwrap()
            .contains("Choose a profile and plan from this offer:"));
        assert!(confirmed["actualStderr"]
            .as_str()
            .unwrap()
            .contains("Choose a profile and plan from this offer:"));
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
    }

    #[cfg(unix)]
    #[test]
    fn engine_entry_exits_on_ctrl_c_while_waiting_for_a_profile_choice() {
        let temp = tempfile::tempdir().unwrap();
        let catalog_root = temp.path().join("catalog");
        let configuration_root = temp.path().join("user-configurations");
        let (saved_path, saved_bytes) = write_setup_catalog(&catalog_root, &configuration_root);
        let server = FakeAdbServer::start("device-1", ServerBehavior::Stable, Vec::new());
        let (mut child, result_path) =
            spawn_setup_cli_child(&server, &temp, &catalog_root, &configuration_root);
        let _stdin = child.stdin.take().expect("keep the choice prompt open");
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let mut prompt = String::new();
        while !prompt.contains("Enter: <profile-id> <plan-id>") {
            let mut line = String::new();
            let bytes = stderr.read_line(&mut line).unwrap();
            assert_ne!(
                bytes, 0,
                "the child exited before showing its choice prompt"
            );
            prompt.push_str(&line);
        }

        let signal = std::process::Command::new("kill")
            .args(["-INT", &child.id().to_string()])
            .status()
            .expect("send Ctrl+C to the isolated Engine child");
        assert!(signal.success());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                child.kill().expect("stop a child that ignored Ctrl+C");
                let _ = child.wait();
                panic!("setup description did not exit after Ctrl+C");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        drop(_stdin);

        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(2), "child did not receive SIGINT");
        let mut stdout = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut stdout)
            .unwrap();
        assert!(
            !stdout.contains("\"status\""),
            "cancelled CLI emitted a description"
        );
        assert!(!result_path.exists());
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn engine_entry_automatically_selects_an_ordinary_single_profile() {
        let temp = tempfile::tempdir().unwrap();
        let catalog_root = temp.path().join("catalog");
        let configuration_root = temp.path().join("user-configurations");
        let (saved_path, _) = write_setup_catalog(&catalog_root, &configuration_root);
        let saved_bytes = keep_only_alpha_profile(&catalog_root, &saved_path, false);
        let server = FakeAdbServer::start("device-1", ServerBehavior::Stable, Vec::new());

        let process =
            run_setup_cli_in_child(&server, &temp, &catalog_root, &configuration_root, b"");

        assert_eq!(process["exitCode"], 0);
        let description: serde_json::Value =
            serde_json::from_str(process["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(description["status"], "ready");
        assert_eq!(description["profileId"], "profile.alpha");
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn engine_entry_requires_generic_ack_before_describing_a_saved_setup() {
        let temp = tempfile::tempdir().unwrap();
        let catalog_root = temp.path().join("catalog");
        let configuration_root = temp.path().join("user-configurations");
        let (saved_path, _) = write_setup_catalog(&catalog_root, &configuration_root);
        for relative in [
            "device_profiles/profile.alpha.yaml",
            "device_profiles/profile.beta.yaml",
            "device_plans/plan.alpha.yaml",
            "device_plans/plan.beta.yaml",
        ] {
            fs::remove_file(catalog_root.join(relative)).unwrap();
        }
        fs::write(
            catalog_root.join("device_profiles/profile.generic.yaml"),
            "schema_version: 1\nkind: device_profile\nid: profile.generic\nname: Generic profile\nmatch:\n  manufacturer_contains: [AYANEO]\nmetadata:\n  safe_generic: true\ncapability_defaults:\n  adb_available: true\n  apk_install: true\n  shared_storage_write: true\n  app_launch: true\n  shell_command: true\n  package_remove_for_user: false\n  root_shell: false\n  app_data_write: false\n",
        )
        .unwrap();
        write_plan(&catalog_root, "plan.generic", "profile.generic");
        let saved_bytes = reassign_saved_plan(&saved_path, &catalog_root, "plan.generic");
        let server = FakeAdbServer::start("device-1", ServerBehavior::Stable, Vec::new());

        let no_choice =
            run_setup_cli_in_child(&server, &temp, &catalog_root, &configuration_root, b"");
        assert_eq!(no_choice["exitCode"], 3, "error: {}", no_choice["stderr"]);
        assert!(no_choice["stderr"]
            .as_str()
            .unwrap()
            .contains("affirmative choice"));

        let missing_ack = run_setup_cli_in_child(
            &server,
            &temp,
            &catalog_root,
            &configuration_root,
            b"profile.generic plan.generic\n",
        );
        assert_ne!(missing_ack["exitCode"], 0);
        assert!(missing_ack["stdout"].as_str().unwrap().is_empty());

        let acknowledged = run_setup_cli_in_child(
            &server,
            &temp,
            &catalog_root,
            &configuration_root,
            b"profile.generic plan.generic ack-generic\n",
        );
        assert_eq!(acknowledged["exitCode"], 0);
        let description: serde_json::Value =
            serde_json::from_str(acknowledged["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(description["status"], "ready");
        assert_eq!(description["profileId"], "profile.generic");
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn engine_entry_with_an_incomplete_competitor_does_not_offer_a_complete_model() {
        let temp = tempfile::tempdir().unwrap();
        let catalog_root = temp.path().join("catalog");
        let configuration_root = temp.path().join("user-configurations");
        let (saved_path, _) = write_setup_catalog(&catalog_root, &configuration_root);
        let profile_path = catalog_root.join("device_profiles/profile.beta.yaml");
        let profile = fs::read_to_string(&profile_path).unwrap();
        fs::write(
            profile_path,
            profile.replace(
                "manufacturer_contains: [AYANEO]",
                "model_patterns: [\"AYANEO.*\"]",
            ),
        )
        .unwrap();
        let saved_bytes = refresh_saved_setup_baseline(&saved_path, &catalog_root);
        let server =
            FakeAdbServer::start("device-1", ServerBehavior::MissingProductModel, Vec::new());

        let process = run_setup_cli_in_child(
            &server,
            &temp,
            &catalog_root,
            &configuration_root,
            b"profile.alpha plan.alpha\n",
        );

        assert_ne!(process["exitCode"], 0);
        assert!(process["stdout"].as_str().unwrap().is_empty());
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn engine_entry_keeps_unknown_api_level_unknown_while_describing_an_eligible_profile() {
        let temp = tempfile::tempdir().unwrap();
        let catalog_root = temp.path().join("catalog");
        let configuration_root = temp.path().join("user-configurations");
        let (saved_path, _) = write_setup_catalog(&catalog_root, &configuration_root);
        keep_only_alpha_profile(&catalog_root, &saved_path, false);
        let saved_bytes = add_api_bounded_permission_step(&catalog_root, &saved_path);
        let missing_api =
            FakeAdbServer::start("device-1", ServerBehavior::MissingApiLevel, Vec::new());

        let process =
            run_setup_cli_in_child(&missing_api, &temp, &catalog_root, &configuration_root, b"");

        assert_eq!(process["exitCode"], 0);
        let description: serde_json::Value =
            serde_json::from_str(process["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(description["status"], "ready");
        assert_eq!(description["profileId"], "profile.alpha");
        assert!(description["currentDevice"]["androidApiLevel"].is_null());
        assert!(description["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| { diagnostic["code"] == "permission_api_level_unknown" }));
        assert_eq!(fs::read(&saved_path).unwrap(), saved_bytes);

        let known_api = FakeAdbServer::start("device-1", ServerBehavior::Stable, Vec::new());
        let process =
            run_setup_cli_in_child(&known_api, &temp, &catalog_root, &configuration_root, b"");
        assert_eq!(process["exitCode"], 0, "error: {}", process["stderr"]);
        let description: serde_json::Value =
            serde_json::from_str(process["stdout"].as_str().unwrap()).unwrap();
        assert!(description["currentDevice"]["androidApiLevel"].is_number());
        assert!(!description["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| { diagnostic["code"] == "permission_api_level_unknown" }));
        assert_eq!(fs::read(&saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn engine_entry_rejects_selected_oversized_template_after_capture() {
        let temp = tempfile::tempdir().unwrap();
        let catalog_root = temp.path().join("catalog");
        let configuration_root = temp.path().join("user-configurations");
        let (saved_path, _) = write_setup_catalog(&catalog_root, &configuration_root);
        let (template_path, saved_bytes) =
            add_template_configuration(&catalog_root, &saved_path, "default.cfg");
        let oversized =
            vec![b'x'; crate::authored_models::MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT + 1];
        fs::write(&template_path, oversized).unwrap();

        let captured = crate::catalog_source::capture_saved_setup_catalog(&catalog_root).unwrap();
        assert_eq!(
            captured.file("apps/test.app/default.cfg").unwrap().len(),
            crate::authored_models::MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT + 1
        );
        let server = FakeAdbServer::start("device-1", ServerBehavior::Stable, Vec::new());
        let process = run_setup_cli_in_child(
            &server,
            &temp,
            &catalog_root,
            &configuration_root,
            b"profile.alpha plan.alpha\n",
        );
        let snapshot = server.snapshot();

        assert_eq!(process["exitCode"], 1);
        assert!(process["stdout"].as_str().unwrap().is_empty());
        assert!(process["stderr"]
            .as_str()
            .unwrap()
            .contains("Saved setup requires explicit repair."));
        assert!(!process["actualStdout"].as_str().unwrap().contains("status"));
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
        assert_eq!(snapshot.publish_dispatches, 0);
        assert!(snapshot
            .shell_commands
            .iter()
            .all(|command| command == "getprop"));
    }

    #[test]
    fn engine_entry_describes_a_valid_extensionless_template() {
        let temp = tempfile::tempdir().unwrap();
        let catalog_root = temp.path().join("catalog");
        let configuration_root = temp.path().join("user-configurations");
        let (saved_path, _) = write_setup_catalog(&catalog_root, &configuration_root);
        let (template_path, saved_bytes) =
            add_template_configuration(&catalog_root, &saved_path, "default");

        assert_eq!(
            crate::catalog_source::capture_catalog(&catalog_root)
                .unwrap_err()
                .code(),
            "catalog_integrity_failed"
        );
        assert_eq!(
            crate::catalog_source::compute_catalog_sha256(&catalog_root)
                .unwrap_err()
                .code(),
            "catalog_integrity_failed"
        );
        assert_eq!(fs::read(&template_path).unwrap(), b"frame_limit=30\n");

        let server = FakeAdbServer::start("device-1", ServerBehavior::Stable, Vec::new());
        let process = run_setup_cli_in_child(
            &server,
            &temp,
            &catalog_root,
            &configuration_root,
            b"profile.alpha plan.alpha\n",
        );
        let snapshot = server.snapshot();

        assert_eq!(process["exitCode"], 0, "error: {}", process["stderr"]);
        let description: serde_json::Value =
            serde_json::from_str(process["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(description["status"], "ready");
        assert_eq!(description["profileId"], "profile.alpha");
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
        assert_eq!(snapshot.publish_dispatches, 0);
        assert!(snapshot
            .shell_commands
            .iter()
            .all(|command| command == "getprop"));
    }

    #[test]
    fn engine_entry_blanks_for_a_different_profile_with_unused_oversized_template() {
        let temp = tempfile::tempdir().unwrap();
        let catalog_root = temp.path().join("catalog");
        let configuration_root = temp.path().join("user-configurations");
        let (saved_path, _) = write_setup_catalog(&catalog_root, &configuration_root);
        let (template_path, saved_bytes) =
            add_template_configuration(&catalog_root, &saved_path, "default.cfg");
        let oversized =
            vec![b'x'; crate::authored_models::MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT + 1];
        fs::write(&template_path, oversized).unwrap();

        let captured = crate::catalog_source::capture_saved_setup_catalog(&catalog_root).unwrap();
        assert_eq!(
            captured.file("apps/test.app/default.cfg").unwrap().len(),
            crate::authored_models::MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT + 1
        );
        let server = FakeAdbServer::start("device-1", ServerBehavior::Stable, Vec::new());
        let process = run_setup_cli_in_child(
            &server,
            &temp,
            &catalog_root,
            &configuration_root,
            b"profile.beta plan.beta\n",
        );
        let snapshot = server.snapshot();

        assert_eq!(process["exitCode"], 0, "error: {}", process["stderr"]);
        let description: serde_json::Value =
            serde_json::from_str(process["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(description["status"], "blank_setup");
        assert_eq!(description["profileId"], "profile.beta");
        assert_eq!(description["selectedRecipes"], serde_json::json!([]));
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
        assert_eq!(snapshot.publish_dispatches, 0);
        assert!(snapshot
            .shell_commands
            .iter()
            .all(|command| command == "getprop"));
    }

    #[test]
    fn engine_entry_rejects_catalog_change_after_storage_observation() {
        let temp = tempfile::tempdir().unwrap();
        let catalog_root = temp.path().join("catalog");
        let configuration_root = temp.path().join("user-configurations");
        let (saved_path, saved_bytes, recipe_path, recipe_b) =
            write_setup_location_fixture(&catalog_root, &configuration_root);
        let config_names_before = fs::read_dir(&configuration_root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>();
        let server = FakeAdbServer::start("device-1", ServerBehavior::Stable, Vec::new());
        server.change_catalog_on_storage_probe(2, recipe_path.clone(), recipe_b.clone());
        let process = run_setup_cli_in_child(
            &server,
            &temp,
            &catalog_root,
            &configuration_root,
            b"profile.alpha plan.alpha\n1\nSavegames\n",
        );
        let snapshot = server.snapshot();

        assert_eq!(process["exitCode"], 1);
        assert!(process["stdout"].as_str().unwrap().is_empty());
        assert!(process["stderr"]
            .as_str()
            .unwrap()
            .contains("setup_session_changed"));
        assert!(!process["actualStdout"].as_str().unwrap().contains("status"));
        assert!(process["actualStderr"]
            .as_str()
            .unwrap()
            .contains("setup_session_changed"));
        assert!(snapshot
            .shell_commands
            .contains(&"dumpsys mount".to_string()));
        assert!(snapshot.shell_commands.iter().all(|command| matches!(
            command.as_str(),
            "getprop" | "dumpsys mount" | "sm list-volumes all"
        )));
        assert_eq!(snapshot.publish_dispatches, 0);
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
        assert_eq!(fs::read(recipe_path).unwrap(), recipe_b);
        let config_names_after = fs::read_dir(&configuration_root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(config_names_after, config_names_before);
    }

    #[test]
    fn engine_entry_rejects_catalog_change_during_final_device_observation() {
        let temp = tempfile::tempdir().unwrap();
        let catalog_root = temp.path().join("catalog");
        let configuration_root = temp.path().join("user-configurations");
        let (saved_path, saved_bytes, recipe_path, recipe_b) =
            write_setup_location_fixture(&catalog_root, &configuration_root);
        let server = FakeAdbServer::start("device-1", ServerBehavior::Stable, Vec::new());
        server.change_catalog_on_getprop(5, recipe_path.clone(), recipe_b.clone());

        let process = run_setup_cli_in_child(
            &server,
            &temp,
            &catalog_root,
            &configuration_root,
            b"profile.alpha plan.alpha\n1\nSavegames\n",
        );
        let snapshot = server.snapshot();

        assert_eq!(process["exitCode"], 1);
        assert!(process["stdout"].as_str().unwrap().is_empty());
        assert!(process["stderr"]
            .as_str()
            .unwrap()
            .contains("setup_session_changed"));
        assert_eq!(
            snapshot
                .shell_commands
                .iter()
                .filter(|command| command.as_str() == "getprop")
                .count(),
            5
        );
        assert_eq!(snapshot.publish_dispatches, 0);
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
        assert_eq!(fs::read(recipe_path).unwrap(), recipe_b);
    }

    #[test]
    fn engine_entry_rejects_transport_change_during_final_catalog_capture() {
        let temp = tempfile::tempdir().unwrap();
        let catalog_root = temp.path().join("catalog");
        let configuration_root = temp.path().join("user-configurations");
        let (saved_path, saved_bytes) = write_setup_catalog(&catalog_root, &configuration_root);
        let server = FakeAdbServer::start("device-1", ServerBehavior::Stable, Vec::new());
        server.return_transient_device_listing_on_transport_listing_request(
            5,
            b"List of devices attached\ndevice-1\tdevice transport_id:2\n".to_vec(),
        );

        let process = run_setup_cli_in_child(
            &server,
            &temp,
            &catalog_root,
            &configuration_root,
            b"profile.alpha plan.alpha\n",
        );
        let snapshot = server.snapshot();

        assert_eq!(process["exitCode"], 1);
        assert!(process["stdout"].as_str().unwrap().is_empty());
        assert!(process["actualStderr"]
            .as_str()
            .unwrap()
            .contains("setup_session_changed"));
        assert_eq!(
            snapshot
                .shell_commands
                .iter()
                .filter(|command| command.as_str() == "getprop")
                .count(),
            3
        );
        assert_eq!(snapshot.transport_listing_requests, 5);
        assert!(!snapshot
            .shell_commands
            .iter()
            .any(|command| command == "dumpsys mount"));
        assert_eq!(snapshot.publish_dispatches, 0);
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn engine_entry_reports_storage_transport_loss_as_session_change() {
        let temp = tempfile::tempdir().unwrap();
        let catalog_root = temp.path().join("catalog");
        let configuration_root = temp.path().join("user-configurations");
        let (saved_path, saved_bytes, _, _) =
            write_setup_location_fixture(&catalog_root, &configuration_root);
        let server = FakeAdbServer::start("device-1", ServerBehavior::Stable, Vec::new());
        server.change_device_listing_on_transport_listing_request(
            18,
            b"List of devices attached\n".to_vec(),
        );

        let process = run_setup_cli_in_child(
            &server,
            &temp,
            &catalog_root,
            &configuration_root,
            b"profile.alpha plan.alpha\n1\nSavegames\n",
        );
        let snapshot = server.snapshot();

        assert_eq!(process["exitCode"], 1);
        assert!(process["stdout"].as_str().unwrap().is_empty());
        assert!(process["actualStderr"]
            .as_str()
            .unwrap()
            .contains("setup_session_changed"));
        assert!(snapshot
            .shell_commands
            .contains(&"dumpsys mount".to_string()));
        assert_eq!(snapshot.transport_listing_requests, 18);
        assert_eq!(
            snapshot
                .shell_commands
                .iter()
                .filter(|command| command.as_str() == "dumpsys mount")
                .count(),
            3
        );
        assert_eq!(
            snapshot
                .shell_commands
                .iter()
                .filter(|command| command.as_str() == "getprop")
                .count(),
            6
        );
        assert_eq!(snapshot.publish_dispatches, 0);
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn engine_entry_reports_storage_probe_failure_as_reselection_with_live_transport() {
        let temp = tempfile::tempdir().unwrap();
        let catalog_root = temp.path().join("catalog");
        let configuration_root = temp.path().join("user-configurations");
        let (saved_path, saved_bytes, _, _) =
            write_setup_location_fixture(&catalog_root, &configuration_root);
        let server = FakeAdbServer::start("device-1", ServerBehavior::Stable, Vec::new());
        server.fail_storage_probe_on(1);

        let process = run_setup_cli_in_child(
            &server,
            &temp,
            &catalog_root,
            &configuration_root,
            b"profile.alpha plan.alpha\n",
        );
        let snapshot = server.snapshot();

        assert_eq!(process["exitCode"], 1);
        assert!(process["stdout"].as_str().unwrap().is_empty());
        assert!(process["stderr"]
            .as_str()
            .unwrap()
            .contains("setup_storage_reselection_required"));
        assert!(snapshot
            .shell_commands
            .contains(&"dumpsys mount".to_string()));
        assert_eq!(snapshot.transport_listing_requests, 6);
        assert_eq!(snapshot.publish_dispatches, 0);
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn engine_entry_rejects_removed_sd_after_final_catalog_observation() {
        let temp = tempfile::tempdir().unwrap();
        let catalog_root = temp.path().join("catalog");
        let configuration_root = temp.path().join("user-configurations");
        let (saved_path, saved_bytes, _, _) =
            write_setup_location_fixture(&catalog_root, &configuration_root);
        let server = FakeAdbServer::start("device-1", ServerBehavior::Stable, Vec::new());
        server.set_storage_reports(
            TEST_STORAGE_MOUNT_REPORT_WITH_REMOVABLE.as_bytes().to_vec(),
            TEST_STORAGE_VOLUME_REPORT_WITH_REMOVABLE
                .as_bytes()
                .to_vec(),
        );
        server.change_storage_reports_on_transport_listing_request(
            17,
            TEST_STORAGE_MOUNT_REPORT.as_bytes().to_vec(),
            TEST_STORAGE_VOLUME_REPORT.as_bytes().to_vec(),
        );

        let process = run_setup_cli_in_child(
            &server,
            &temp,
            &catalog_root,
            &configuration_root,
            b"profile.alpha plan.alpha\n2\nSavegames\n",
        );
        let snapshot = server.snapshot();

        assert_eq!(process["exitCode"], 1);
        assert!(process["stdout"].as_str().unwrap().is_empty());
        assert!(process["actualStderr"]
            .as_str()
            .unwrap()
            .contains("setup_storage_reselection_required"));
        assert!(process["actualStderr"]
            .as_str()
            .unwrap()
            .contains("Removable SD storage"));
        assert_eq!(snapshot.transport_listing_requests, 19);
        assert_eq!(
            snapshot
                .shell_commands
                .iter()
                .filter(|command| command.as_str() == "dumpsys mount")
                .count(),
            4
        );
        assert_eq!(
            snapshot
                .shell_commands
                .iter()
                .filter(|command| command.as_str() == "getprop")
                .count(),
            6
        );
        assert_eq!(snapshot.publish_dispatches, 0);
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn engine_entry_rejects_catalog_change_during_final_storage_probe() {
        let temp = tempfile::tempdir().unwrap();
        let catalog_root = temp.path().join("catalog");
        let configuration_root = temp.path().join("user-configurations");
        let (saved_path, saved_bytes, recipe_path, recipe_b) =
            write_setup_location_fixture(&catalog_root, &configuration_root);
        let server = FakeAdbServer::start("device-1", ServerBehavior::Stable, Vec::new());
        server.change_catalog_on_storage_probe(4, recipe_path.clone(), recipe_b.clone());

        let process = run_setup_cli_in_child(
            &server,
            &temp,
            &catalog_root,
            &configuration_root,
            b"profile.alpha plan.alpha\n1\nSavegames\n",
        );
        let snapshot = server.snapshot();

        assert_eq!(process["exitCode"], 1);
        assert!(process["stdout"].as_str().unwrap().is_empty());
        assert!(process["actualStderr"]
            .as_str()
            .unwrap()
            .contains("setup_session_changed"));
        assert_eq!(snapshot.transport_listing_requests, 21);
        assert_eq!(
            snapshot
                .shell_commands
                .iter()
                .filter(|command| command.as_str() == "dumpsys mount")
                .count(),
            4
        );
        assert_eq!(snapshot.publish_dispatches, 0);
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
        assert_eq!(fs::read(recipe_path).unwrap(), recipe_b);
    }
}

fn parse_remote_publish_evidence_records(
    records: &[&str],
    operation_id: &str,
    allow_statusless_recovery: bool,
) -> Result<BTreeMap<String, RemotePublishEvidence>, String> {
    #[derive(Default)]
    struct Builder {
        status: Option<Option<RemotePublishStatus>>,
        recovery_root_present: Option<bool>,
        staged_file: Option<RemoteRecoveryFile>,
        original_file: Option<RemoteRecoveryFile>,
        probe_exchange_target: Option<RemoteRecoveryFile>,
        probe_noreplace_target: Option<RemoteRecoveryFile>,
    }

    let mut builders = BTreeMap::<String, Builder>::new();
    for record in records {
        let fields = record.split_ascii_whitespace().collect::<Vec<_>>();
        let (kind, invocation_id) = match fields.as_slice() {
            ["PUBLISH_STATUS", invocation_id, ..]
            | ["RECOVERY_ROOT", invocation_id, ..]
            | ["RECOVERY_FILE", invocation_id, ..] => (*fields.first().unwrap(), *invocation_id),
            _ => return Err("remote ROM recovery evidence record is malformed".to_owned()),
        };
        if !valid_operation_id(invocation_id)
            || invocation_phase(operation_id, invocation_id) != Some("publish-file")
        {
            return Err("remote ROM recovery evidence identity is malformed".to_owned());
        }
        let builder = builders.entry(invocation_id.to_owned()).or_default();
        match kind {
            "PUBLISH_STATUS" => {
                if builder.status.is_some() {
                    return Err("remote ROM operation status is duplicated".to_owned());
                }
                let status = match fields.as_slice() {
                    ["PUBLISH_STATUS", _, "missing"] => None,
                    ["PUBLISH_STATUS", _, "STATUS", ..] => Some(parse_remote_publish_status(
                        &record["PUBLISH_STATUS ".len() + invocation_id.len() + 1..],
                        invocation_id,
                    )?),
                    _ => return Err("remote ROM operation status is malformed".to_owned()),
                };
                builder.status = Some(status);
            }
            "RECOVERY_ROOT" => {
                if builder.recovery_root_present.is_some() {
                    return Err("remote ROM recovery directory record is duplicated".to_owned());
                }
                let present = match fields.as_slice() {
                    ["RECOVERY_ROOT", _, "present"] => true,
                    ["RECOVERY_ROOT", _, "absent"] => false,
                    _ => return Err("remote ROM recovery directory record is malformed".to_owned()),
                };
                builder.recovery_root_present = Some(present);
            }
            "RECOVERY_FILE" => {
                if fields.len() < 4 {
                    return Err("remote ROM recovery file record is incomplete".to_owned());
                }
                let slot = match fields[2] {
                    "stage" => &mut builder.staged_file,
                    "original" => &mut builder.original_file,
                    "probe-exchange-target" => &mut builder.probe_exchange_target,
                    "probe-noreplace-target" => &mut builder.probe_noreplace_target,
                    _ => return Err("remote ROM recovery file role is malformed".to_owned()),
                };
                if slot.is_some() {
                    return Err("remote ROM recovery file record is duplicated".to_owned());
                }
                let file = match fields.as_slice() {
                    ["RECOVERY_FILE", _, _, "absent"] => RemoteRecoveryFile::Absent,
                    ["RECOVERY_FILE", _, _, identity, length, sha256]
                        if valid_filesystem_identity(identity)
                            && length.parse::<u64>().is_ok()
                            && is_sha256(sha256) =>
                    {
                        RemoteRecoveryFile::Present {
                            identity: (*identity).to_owned(),
                            length: length
                                .parse::<u64>()
                                .map_err(|_| "remote ROM recovery file length is malformed")?,
                            sha256: (*sha256).to_owned(),
                        }
                    }
                    _ => return Err("remote ROM recovery file record is malformed".to_owned()),
                };
                *slot = Some(file);
            }
            _ => return Err("remote ROM recovery evidence type is unsupported".to_owned()),
        }
    }

    let mut evidence = BTreeMap::new();
    for (invocation_id, builder) in builders {
        let Some(status) = builder.status else {
            return Err("remote ROM recovery status record is missing".to_owned());
        };
        let Some(recovery_root_present) = builder.recovery_root_present else {
            return Err("remote ROM recovery directory evidence is missing".to_owned());
        };
        let Some(staged_file) = builder.staged_file else {
            return Err("remote ROM staged-file evidence is missing".to_owned());
        };
        let Some(original_file) = builder.original_file else {
            return Err("remote ROM original-file evidence is missing".to_owned());
        };
        let has_probe_evidence =
            builder.probe_exchange_target.is_some() || builder.probe_noreplace_target.is_some();
        let probe_pending = status
            .as_ref()
            .is_some_and(|status| status.phase == "probe_pending");
        if probe_pending
            != (builder.probe_exchange_target.is_some() && builder.probe_noreplace_target.is_some())
        {
            return Err("remote ROM rename-probe evidence does not match its phase".to_owned());
        }
        if has_probe_evidence && !probe_pending {
            return Err("remote ROM rename-probe evidence is outside its pending phase".to_owned());
        }
        if probe_pending {
            let exchange_target = builder
                .probe_exchange_target
                .as_ref()
                .expect("pending probe evidence was checked above");
            let noreplace_target = builder
                .probe_noreplace_target
                .as_ref()
                .expect("pending probe evidence was checked above");
            if !probe_recovery_file_matches(exchange_target, "exchange-target")
                || !probe_recovery_file_matches(noreplace_target, "noreplace-target")
            {
                return Err("remote ROM rename-probe recovery file is unexpected".to_owned());
            }
        }
        if !recovery_root_present
            && (staged_file != RemoteRecoveryFile::Absent
                || original_file != RemoteRecoveryFile::Absent
                || builder
                    .probe_exchange_target
                    .as_ref()
                    .is_some_and(|file| *file != RemoteRecoveryFile::Absent)
                || builder
                    .probe_noreplace_target
                    .as_ref()
                    .is_some_and(|file| *file != RemoteRecoveryFile::Absent))
        {
            return Err("remote ROM artifacts exist without their recovery directory".to_owned());
        }
        let mut recovery_identities = BTreeSet::new();
        for file in [
            Some(&staged_file),
            Some(&original_file),
            builder.probe_exchange_target.as_ref(),
            builder.probe_noreplace_target.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            if let RemoteRecoveryFile::Present { identity, .. } = file {
                if !recovery_identities.insert(identity) {
                    return Err("remote ROM recovery entries share one file identity".to_owned());
                }
            }
        }
        if status.is_none() && recovery_root_present && !allow_statusless_recovery {
            return Err("remote ROM recovery directory lacks a matching durable status".to_owned());
        }
        if let Some(status) = &status {
            for file in [&staged_file, &original_file] {
                let RemoteRecoveryFile::Present {
                    identity,
                    length,
                    sha256,
                } = file
                else {
                    continue;
                };
                let matches_staged = status.staged_identity.as_deref() == Some(identity.as_str())
                    && length == &status.source_length
                    && sha256 == &status.source_sha256;
                let matches_original = status.original_sha256 != "absent"
                    && status.original_identity.as_deref() == Some(identity.as_str())
                    && length == &status.original_length
                    && sha256 == &status.original_sha256;
                if !matches_staged && !matches_original {
                    return Err(
                        "remote ROM recovery file differs from its durable identity".to_owned()
                    );
                }
            }
            if let (
                RemoteRecoveryFile::Present {
                    identity: first, ..
                },
                RemoteRecoveryFile::Present {
                    identity: second, ..
                },
            ) = (&staged_file, &original_file)
            {
                if first == second {
                    return Err("remote ROM recovery entries share one file identity".to_owned());
                }
            }
        }
        evidence.insert(
            invocation_id,
            RemotePublishEvidence {
                status,
                recovery_root_present,
                staged_file,
                original_file,
                probe_exchange_target: builder.probe_exchange_target,
                probe_noreplace_target: builder.probe_noreplace_target,
            },
        );
    }
    Ok(evidence)
}

fn probe_recovery_file_matches(file: &RemoteRecoveryFile, role: &str) -> bool {
    let RemoteRecoveryFile::Present { length, sha256, .. } = file else {
        return true;
    };
    let payloads: &[&[u8]] = match role {
        "exchange-target" => &[b"exchange-target\n", b"exchange-source\n"],
        "noreplace-target" => &[b"noreplace-source\n"],
        _ => return false,
    };
    payloads.iter().any(|payload| {
        *length == payload.len() as u64 && *sha256 == hex::encode(Sha256::digest(payload))
    })
}

fn parse_remote_publish_status(
    line: &str,
    expected_invocation_id: &str,
) -> Result<RemotePublishStatus, String> {
    let fields = line.split_ascii_whitespace().collect::<Vec<_>>();
    if fields.get(1).copied() == Some("1") {
        return parse_legacy_remote_publish_status(&fields, expected_invocation_id);
    }
    if !matches!(fields.len(), 19 | 20)
        || fields[0] != "STATUS"
        || fields[1] != "2"
        || fields[2] != expected_invocation_id
        || fields[3] != "publish"
    {
        return Err("remote ROM publish status identity is malformed".to_owned());
    }
    let phase = fields[4];
    if !matches!(
        phase,
        "ready"
            | "prepared"
            | "probe_pending"
            | "probe_complete"
            | "commit_pending"
            | "original_parked"
            | "published"
            | "complete"
            | "aborted"
            | "failed"
    ) {
        return Err("remote ROM publish status phase is unsupported".to_owned());
    }
    let relative_path = decode_status_path(fields[5])?;
    let recovery_path = decode_status_path(fields[6])?;
    if !is_sha256(fields[7]) {
        return Err("remote ROM publish source digest is malformed".to_owned());
    }
    let source_length = fields[8]
        .parse::<u64>()
        .map_err(|_| "remote ROM publish source length is malformed")?;
    let (original_sha256, original_length, stage_index) = if fields.len() == 20 {
        let original_sha256 = fields[9];
        if original_sha256 != "absent" && !is_sha256(original_sha256) {
            return Err("remote ROM publish original digest is malformed".to_owned());
        }
        (
            original_sha256.to_owned(),
            fields[10]
                .parse::<u64>()
                .map_err(|_| "remote ROM publish original length is malformed")?,
            11,
        )
    } else {
        (
            "absent".to_owned(),
            fields[9]
                .parse::<u64>()
                .map_err(|_| "remote ROM publish original length is malformed")?,
            10,
        )
    };
    let stage_name = fields[stage_index];
    let staged_identity = fields[stage_index + 1];
    let original_name = fields[stage_index + 2];
    let original_identity = fields[stage_index + 3];
    let result_sha256 = fields[stage_index + 4];
    let result_length = fields[stage_index + 5]
        .parse::<u64>()
        .map_err(|_| "remote ROM publish result length is malformed")?;
    let write_state = fields[stage_index + 6];
    let flush_state = fields[stage_index + 7];
    let exchange = fields[stage_index + 8];
    if stage_name != format!(".stage-{expected_invocation_id}")
        || original_name != format!(".original-{expected_invocation_id}")
        || !is_status_identity(staged_identity)
        || !is_status_identity(original_identity)
        || (original_sha256 == "absent") != (original_identity == "0:0")
        || (original_sha256 == "absent" && original_length != 0)
        || (result_sha256 != "unknown" && !is_sha256(result_sha256))
        || !matches!(write_state, "none" | "complete" | "unknown")
        || !matches!(flush_state, "none" | "complete" | "unknown")
    {
        return Err("remote ROM publish status fields are inconsistent".to_owned());
    }
    let exchange_supported = match exchange {
        "exchange=0" => false,
        "exchange=1" => true,
        _ => return Err("remote ROM rename capability status is malformed".to_owned()),
    };
    Ok(RemotePublishStatus {
        protocol_version: 2,
        phase: phase.to_owned(),
        relative_path,
        recovery_path: Some(recovery_path),
        source_sha256: fields[7].to_owned(),
        source_length,
        original_sha256,
        original_length,
        stage_name: Some(stage_name.to_owned()),
        staged_identity: Some(staged_identity.to_owned()),
        original_name: Some(original_name.to_owned()),
        original_identity: Some(original_identity.to_owned()),
        result_sha256: result_sha256.to_owned(),
        result_length,
        write_state: write_state.to_owned(),
        flush_state: flush_state.to_owned(),
        exchange_supported: Some(exchange_supported),
    })
}

/// Parses the older helper status format, which omits recovery-file identities.
/// Reconciliation checks the observed destination before accepting its outcome.
fn parse_legacy_remote_publish_status(
    fields: &[&str],
    expected_invocation_id: &str,
) -> Result<RemotePublishStatus, String> {
    if fields.len() != 14
        || fields[0] != "STATUS"
        || fields[1] != "1"
        || fields[2] != expected_invocation_id
        || fields[3] != "publish"
    {
        return Err("legacy remote ROM publish status identity is malformed".to_owned());
    }
    let phase = fields[4];
    if !matches!(phase, "complete" | "failed") {
        return Err("legacy remote ROM publish status phase is unsupported".to_owned());
    }
    let relative_path = validate_status_path(fields[5])?;
    if !is_sha256(fields[6]) {
        return Err("legacy remote ROM publish source digest is malformed".to_owned());
    }
    let source_length = fields[7]
        .parse::<u64>()
        .map_err(|_| "legacy remote ROM publish source length is malformed")?;
    let original_sha256 = fields[8];
    if original_sha256 != "absent" && !is_sha256(original_sha256) {
        return Err("legacy remote ROM publish original digest is malformed".to_owned());
    }
    let original_length = fields[9]
        .parse::<u64>()
        .map_err(|_| "legacy remote ROM publish original length is malformed")?;
    if (original_sha256 == "absent") != (original_length == 0) {
        return Err("legacy remote ROM publish original fields are inconsistent".to_owned());
    }
    let result_sha256 = fields[10];
    if result_sha256 != "unknown" && !is_sha256(result_sha256) {
        return Err("legacy remote ROM publish result digest is malformed".to_owned());
    }
    let result_length = fields[11]
        .parse::<u64>()
        .map_err(|_| "legacy remote ROM publish result length is malformed")?;
    let write_state = fields[12];
    let flush_state = fields[13];
    if !matches!(write_state, "none" | "complete" | "unknown")
        || !matches!(flush_state, "none" | "complete" | "unknown")
        || (result_sha256 == "unknown" && result_length != 0)
    {
        return Err("legacy remote ROM publish result fields are inconsistent".to_owned());
    }
    if phase == "complete"
        && (result_sha256 != fields[6]
            || result_length != source_length
            || write_state != "complete"
            || flush_state != "complete")
    {
        return Err("legacy completed ROM status lacks durable transfer evidence".to_owned());
    }

    Ok(RemotePublishStatus {
        protocol_version: 1,
        phase: phase.to_owned(),
        relative_path,
        recovery_path: None,
        source_sha256: fields[6].to_owned(),
        source_length,
        original_sha256: original_sha256.to_owned(),
        original_length,
        stage_name: None,
        staged_identity: None,
        original_name: None,
        original_identity: None,
        result_sha256: result_sha256.to_owned(),
        result_length,
        write_state: write_state.to_owned(),
        flush_state: flush_state.to_owned(),
        exchange_supported: None,
    })
}

fn is_status_identity(identity: &str) -> bool {
    identity == "0:0" || valid_filesystem_identity(identity)
}

fn decode_status_path(encoded: &str) -> Result<String, String> {
    if encoded.is_empty() || !encoded.len().is_multiple_of(2) {
        return Err("remote ROM operation status path is malformed".to_owned());
    }
    let mut bytes = Vec::with_capacity(encoded.len() / 2);
    for pair in encoded.as_bytes().as_chunks::<2>().0 {
        let high = (pair[0] as char)
            .to_digit(16)
            .ok_or_else(|| "remote ROM operation status path is not hexadecimal".to_owned())?;
        let low = (pair[1] as char)
            .to_digit(16)
            .ok_or_else(|| "remote ROM operation status path is not hexadecimal".to_owned())?;
        bytes.push(((high << 4) | low) as u8);
    }
    let path = String::from_utf8(bytes)
        .map_err(|_| "remote ROM operation status path is not UTF-8".to_owned())?;
    validate_status_path(&path)
}

fn validate_status_path(path: &str) -> Result<String, String> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains(['\0', '\r', '\n'])
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err("remote ROM operation status path escapes its selected root".to_owned());
    }
    Ok(path.to_owned())
}

#[cfg(test)]
fn parse_remote_publish_evidence(
    output: &str,
    operation_id: &str,
) -> Result<BTreeMap<String, RemotePublishEvidence>, String> {
    parse_remote_publish_evidence_with_status_policy(output, operation_id, false)
}

fn parse_remote_publish_evidence_with_status_policy(
    output: &str,
    operation_id: &str,
    allow_statusless_recovery: bool,
) -> Result<BTreeMap<String, RemotePublishEvidence>, String> {
    let records = remote_status_evidence_records(output)
        .ok_or_else(|| "remote ROM journal response is incomplete".to_owned())?;
    parse_remote_publish_evidence_records(&records[1..], operation_id, allow_statusless_recovery)
}

fn verified_recovery_original_paths(
    snapshot: &ReviewSnapshot,
    evidence: &BTreeMap<String, RemotePublishEvidence>,
    readback: &[ReviewedDestinationEntry],
    allow_statusless_recovery: bool,
) -> Result<BTreeSet<String>, String> {
    let setup_location_prefix = snapshot
        .setup_location
        .relative_path
        .to_str()
        .ok_or_else(|| "setupLocation.relativePath is not valid UTF-8".to_owned())?;
    let expected_recovery_path = if snapshot.recovery_directory.is_empty() {
        format!(".emuchef-rom-recovery/{}", snapshot.operation_id)
    } else {
        recovery_directory_relative(snapshot)?
    };
    verified_recovery_original_paths_for_review(
        &snapshot.operation_id,
        &expected_recovery_path,
        setup_location_prefix,
        &snapshot.source_entries,
        &snapshot.destination_entries,
        evidence,
        readback,
        allow_statusless_recovery,
    )
}

#[allow(clippy::too_many_arguments)]
fn verified_recovery_original_paths_for_review(
    operation_id: &str,
    expected_recovery_path: &str,
    setup_location_prefix: &str,
    source_entries: &[ReviewedSourceEntry],
    destination_entries: &[ReviewedDestinationEntry],
    evidence: &BTreeMap<String, RemotePublishEvidence>,
    location_readback: &[ReviewedDestinationEntry],
    allow_statusless_recovery: bool,
) -> Result<BTreeSet<String>, String> {
    let mut recovered_originals = BTreeSet::new();
    for (invocation_id, observation) in evidence {
        let suffix = invocation_id
            .strip_prefix(&format!("{operation_id}-f"))
            .ok_or_else(|| "remote ROM publish invocation is outside the review".to_owned())?;
        let file_index = suffix
            .parse::<usize>()
            .map_err(|_| "remote ROM publish invocation index is malformed")?;
        let source = source_entries
            .get(file_index)
            .ok_or_else(|| "remote ROM publish invocation has no reviewed source".to_owned())?;
        let destination_relative_path = if setup_location_prefix.is_empty() {
            source.relative_path.clone()
        } else {
            format!("{setup_location_prefix}/{}", source.relative_path)
        };
        let destination = destination_entries.get(file_index).ok_or_else(|| {
            "remote ROM publish invocation has no reviewed destination".to_owned()
        })?;
        if source.kind != CopyEntryKind::File
            || destination.kind != CopyEntryKind::File
            || destination_relative_path != destination.relative_path
        {
            return Err(
                "remote ROM publish invocation does not match the reviewed file".to_owned(),
            );
        }
        let Some(status) = &observation.status else {
            // Cleanup can remove per-file status; reconstruct only states that
            // the reviewed source, baseline, readback, and retained files prove.
            if !allow_statusless_recovery {
                return Err(
                    "remote ROM publish status is missing without quiescent journal evidence"
                        .to_owned(),
                );
            }

            let source_sha256 = source
                .sha256
                .as_deref()
                .ok_or_else(|| "reviewed ROM source digest is missing".to_owned())?;
            let source_length = source
                .length
                .ok_or_else(|| "reviewed ROM source length is missing".to_owned())?;
            // Helper paths include Setup Location; readback paths are relative to it.
            let readback_entry = location_readback
                .iter()
                .find(|entry| entry.relative_path == source.relative_path);
            if readback_entry.is_some_and(|entry| entry.kind != CopyEntryKind::File) {
                return Err("remote ROM publish readback differs from the reviewed file".to_owned());
            }

            let destination_is_source = matches!(
                readback_entry.map(|entry| &entry.state),
                Some(DestinationEntryState::File { length, sha256, .. })
                    if *length == source_length && sha256 == source_sha256
            );
            let destination_is_baseline =
                match (&destination.state, readback_entry.map(|entry| &entry.state)) {
                    (DestinationEntryState::Absent, None) => true,
                    (
                        DestinationEntryState::File {
                            identity,
                            length,
                            sha256,
                        },
                        Some(DestinationEntryState::File {
                            identity: actual_identity,
                            length: actual_length,
                            sha256: actual_sha256,
                        }),
                    ) => {
                        identity == actual_identity
                            && length == actual_length
                            && sha256 == actual_sha256
                    }
                    _ => false,
                };
            let recovered_original = match (&destination.state, &observation.original_file) {
                (
                    DestinationEntryState::File {
                        identity,
                        length,
                        sha256,
                    },
                    RemoteRecoveryFile::Present {
                        identity: actual_identity,
                        length: actual_length,
                        sha256: actual_sha256,
                    },
                ) => {
                    identity == actual_identity
                        && length == actual_length
                        && sha256 == actual_sha256
                }
                (DestinationEntryState::Absent, RemoteRecoveryFile::Absent) => false,
                _ => false,
            };
            let staged_source_matches = match &observation.staged_file {
                RemoteRecoveryFile::Absent => true,
                RemoteRecoveryFile::Present { length, sha256, .. } => {
                    *length == source_length && sha256 == source_sha256
                }
            };
            let baseline_is_absent = matches!(&destination.state, DestinationEntryState::Absent);
            let destination_is_parked = readback_entry.is_none() && recovered_original;
            let original_file_is_absent =
                matches!(&observation.original_file, RemoteRecoveryFile::Absent);
            let baseline_is_preserved = if baseline_is_absent {
                original_file_is_absent
            } else {
                recovered_original || (original_file_is_absent && destination_is_baseline)
            };
            if !staged_source_matches
                || (!destination_is_source && !destination_is_baseline && !destination_is_parked)
                || !baseline_is_preserved
            {
                return Err(
                    "status-less remote ROM evidence does not match the reviewed source, baseline, and retained artifacts"
                        .to_owned(),
                );
            }
            if recovered_original {
                recovered_originals.insert(source.relative_path.clone());
            }
            continue;
        };
        let source_sha256 = source
            .sha256
            .as_deref()
            .ok_or_else(|| "reviewed ROM source digest is missing".to_owned())?;
        let source_length = source
            .length
            .ok_or_else(|| "reviewed ROM source length is missing".to_owned())?;
        if status.relative_path != destination_relative_path
            || (status.protocol_version == 2
                && status.recovery_path.as_deref() != Some(expected_recovery_path))
            || status.source_sha256 != source_sha256
            || status.source_length != source_length
        {
            return Err(
                "remote ROM publish status differs from the reviewed file bounds".to_owned(),
            );
        }

        let (expected_original_sha256, expected_original_length, expected_original_identity) =
            match &destination.state {
                DestinationEntryState::Absent => ("absent", 0, "0:0"),
                DestinationEntryState::File {
                    identity,
                    length,
                    sha256,
                } => (sha256.as_str(), *length, identity.as_str()),
                DestinationEntryState::Directory { .. } => {
                    return Err("reviewed ROM file destination was a directory".to_owned());
                }
            };
        if status.original_sha256 != expected_original_sha256
            || status.original_length != expected_original_length
            || (status.protocol_version == 2
                && status.original_identity.as_deref() != Some(expected_original_identity))
        {
            return Err(
                "remote ROM publish original differs from the reviewed baseline".to_owned(),
            );
        }
        if status.protocol_version == 1 {
            // V1 does not inventory recovery-directory contents. Keep cleanup pending.
            // Settle only after quiescence and exact readback show both invocation files absent.
            if observation.staged_file != RemoteRecoveryFile::Absent
                || observation.original_file != RemoteRecoveryFile::Absent
            {
                return Err(
                    "legacy remote ROM status cannot identify retained recovery artifacts"
                        .to_owned(),
                );
            }
            let readback_entry = location_readback
                .iter()
                .find(|entry| entry.relative_path == source.relative_path);
            if readback_entry.is_some_and(|entry| entry.kind != CopyEntryKind::File) {
                return Err(
                    "legacy remote ROM status readback differs from the reviewed file".to_owned(),
                );
            }
            let destination_is_source =
                readback_entry.is_some_and(|entry| destination_matches_source_entry(source, entry));
            let destination_is_reviewed_baseline =
                match (&destination.state, readback_entry.map(|entry| &entry.state)) {
                    (DestinationEntryState::Absent, None) => true,
                    (
                        DestinationEntryState::File {
                            identity,
                            length,
                            sha256,
                        },
                        Some(DestinationEntryState::File {
                            identity: actual_identity,
                            length: actual_length,
                            sha256: actual_sha256,
                        }),
                    ) => {
                        identity == actual_identity
                            && length == actual_length
                            && sha256 == actual_sha256
                    }
                    _ => false,
                };
            if (!destination_is_source && !destination_is_reviewed_baseline)
                || (status.phase == "complete" && !destination_is_source)
            {
                return Err(
                    "legacy remote ROM status does not match the reviewed source or exact destination baseline"
                        .to_owned(),
                );
            }
            continue;
        }
        if status.phase == "complete"
            && (status.result_sha256 != source_sha256
                || status.result_length != source_length
                || status.write_state != "complete"
                || status.flush_state != "complete")
        {
            return Err(
                "remote ROM completed status lacks matching durable transfer evidence".to_owned(),
            );
        }
        let staged_at_destination = location_readback
            .iter()
            .find(|entry| entry.relative_path == source.relative_path)
            .is_some_and(|entry| {
                destination_matches_source_entry(source, entry)
                    && matches!(
                        &entry.state,
                        DestinationEntryState::File { identity, .. }
                            if status.staged_identity.as_deref() == Some(identity.as_str())
                    )
            });
        if status.protocol_version == 2
            && !observation.recovery_root_present
            && (status.phase != "ready"
                || observation.staged_file != RemoteRecoveryFile::Absent
                || observation.original_file != RemoteRecoveryFile::Absent)
        {
            return Err(
                "remote ROM recovery directory disappeared after publication began".to_owned(),
            );
        }

        let mut recovered_source = false;
        let mut recovered_original = false;
        for file in [&observation.staged_file, &observation.original_file] {
            let RemoteRecoveryFile::Present {
                identity,
                length,
                sha256,
            } = file
            else {
                continue;
            };
            if status.staged_identity.as_deref() == Some(identity.as_str())
                && length == &source_length
                && sha256 == source_sha256
            {
                recovered_source = true;
            } else if expected_original_sha256 != "absent"
                && status.original_identity.as_deref() == Some(identity.as_str())
                && length == &expected_original_length
                && sha256 == expected_original_sha256
            {
                recovered_original = true;
            } else {
                return Err("remote ROM recovery file differs from its durable identity".to_owned());
            }
        }
        if let (
            RemoteRecoveryFile::Present {
                identity: first, ..
            },
            RemoteRecoveryFile::Present {
                identity: second, ..
            },
        ) = (&observation.staged_file, &observation.original_file)
        {
            if first == second {
                return Err("remote ROM recovery entries share one file identity".to_owned());
            }
        }
        if matches!(
            status.phase.as_str(),
            "prepared" | "original_parked" | "published" | "complete"
        ) && status.protocol_version == 2
            && status
                .staged_identity
                .as_deref()
                .is_some_and(|identity| identity != "0:0")
            && !recovered_source
            && !staged_at_destination
        {
            return Err("remote ROM staged bytes are not present at the reviewed destination or in recovery".to_owned());
        }
        if expected_original_sha256 != "absent" && recovered_original {
            recovered_originals.insert(source.relative_path.clone());
        }
    }
    Ok(recovered_originals)
}

fn verify_destination_matches_partial_union_with_recovery(
    baseline: &[ReviewedDestinationEntry],
    sources: &[ReviewedSourceEntry],
    readback: &[ReviewedDestinationEntry],
    recovered_originals: &BTreeSet<String>,
) -> Result<(), String> {
    let actual_paths = readback
        .iter()
        .map(|entry| entry.relative_path.as_str())
        .collect::<BTreeSet<_>>();
    let effective_baseline = baseline
        .iter()
        .filter(|entry| {
            !recovered_originals.contains(&entry.relative_path)
                || actual_paths.contains(entry.relative_path.as_str())
        })
        .cloned()
        .collect::<Vec<_>>();
    verify_destination_matches_partial_union(&effective_baseline, sources, readback)
}

/// Selects a settled outcome without treating an unchanged bootstrap as a transfer.
fn reconciled_outcome(
    artifact_cleanup: RemoteArtifactCleanup,
    destination_matches_source: bool,
    destination_matches_baseline: bool,
    destination_matches_partial_union: bool,
) -> Option<SettledOutcome> {
    if artifact_cleanup == RemoteArtifactCleanup::NotCreated {
        return destination_matches_baseline.then_some(SettledOutcome::NoChange);
    }
    if destination_matches_source {
        Some(SettledOutcome::Applied)
    } else if destination_matches_baseline {
        Some(SettledOutcome::NoChange)
    } else if destination_matches_partial_union {
        Some(SettledOutcome::Failed)
    } else {
        None
    }
}

fn mutation_service_command(
    command: &str,
    operation_id: &str,
    facts: &DetectedDeviceFacts,
    abi: &str,
    helper: Option<(&str, &str)>,
) -> Result<(String, Vec<u8>), String> {
    authorized_service_command(command, operation_id, facts, abi, helper, true)
}

fn read_only_service_command(
    command: &str,
    operation_id: &str,
    facts: &DetectedDeviceFacts,
    abi: &str,
) -> Result<(String, Vec<u8>), String> {
    authorized_service_command(command, operation_id, facts, abi, None, false)
}

fn authorized_service_command(
    command: &str,
    operation_id: &str,
    facts: &DetectedDeviceFacts,
    abi: &str,
    helper: Option<(&str, &str)>,
    acquire_writer_mutex: bool,
) -> Result<(String, Vec<u8>), String> {
    if !valid_operation_id(operation_id) {
        return Err("mutation service operation identity is malformed".to_owned());
    }
    let mut properties = device_identity_properties(facts);
    let identity_command = if acquire_writer_mutex {
        properties.push_str(&format!(
            "QEMU=1\nAVD_NAME={}\n",
            crate::qualification_build::CONTROLLED_ROM_AVD_NAME
        ));
        DEVICE_MUTATION_AUTHORITY_COMMAND
    } else {
        DEVICE_READ_ONLY_AUTHORITY_COMMAND
    };
    let properties_without_final_newline = properties
        .strip_suffix('\n')
        .ok_or_else(|| "device identity observation is malformed".to_owned())?;
    if properties.len() > 1500
        || properties.contains(['\r', '\0'])
        || abi.is_empty()
        || abi.contains(['\r', '\n', '\0', ' '])
    {
        return Err("device identity observation exceeds its protocol bounds".to_owned());
    }
    let (expected_helper_digest, helper_probe) = match helper {
        Some((path, digest))
            if digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)) =>
        {
            (
                digest,
                format!(
                    "test -f {} && test ! -L {} || exit 125; \
                 helper_digest=$(sha256sum {} | cut -d ' ' -f 1) || exit 126; \
                 test \"$helper_digest\" = {} || exit 127; ",
                    shell_quote(path),
                    shell_quote(path),
                    shell_quote(path),
                    shell_quote(digest),
                ),
            )
        }
        Some(_) => return Err("reviewed helper digest is malformed".to_owned()),
        None => ("", "helper_digest=''; ".to_owned()),
    };
    let authority_frame = service_authority_frame(
        operation_id,
        "2000",
        "u:r:shell:s0",
        abi,
        expected_helper_digest,
        &properties,
    )?;
    let writer_mutex = if acquire_writer_mutex {
        remote_writer_mutex_preamble()
    } else {
        String::new()
    };
    let wrapped_prefix = format!(
        "uid=$(id -u) || exit 121; \
         context=$(cat /proc/self/attr/current) || exit 122; \
         abi=$(getprop ro.product.cpu.abi) || exit 123; \
         identity=$({identity_command}) || exit 124; \
         [ \"$uid\" = '2000' ] && [ \"$context\" = 'u:r:shell:s0' ] && \
         [ \"$abi\" = {} ] && [ \"$identity\" = {} ] || exit 125; \
         {helper_probe} \
         printf 'AUTH %s uid=%s context=%s abi=%s helper=%s\\n' {} \"$uid\" \"$context\" \"$abi\" \"$helper_digest\"; \
         printf '%s\\n' \"$identity\"; \
         printf 'AUTH-END %s\\n' {}; \
         {writer_mutex} ",
        shell_quote(abi),
        shell_quote(properties_without_final_newline),
        shell_quote(operation_id),
        shell_quote(operation_id),
    );
    let wrapped = format!("{wrapped_prefix}{command}");
    let service_command = match encode_adb_service_command(&wrapped) {
        Ok(service_command) => service_command,
        Err(error) if error.starts_with("ADB shell command exceeds ") => {
            let compressed_command = compressed_shell_command(command)?;
            let compressed_wrapped = format!("{wrapped_prefix}{compressed_command}");
            encode_adb_service_command(&compressed_wrapped)?
        }
        Err(error) => return Err(error),
    };
    Ok((service_command, authority_frame))
}

/// Compresses long shell bodies while keeping their authorization wrapper in the ADB frame.
fn compressed_shell_command(command: &str) -> Result<String, String> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder
        .write_all(command.as_bytes())
        .map_err(|error| format!("cannot compress ADB shell command: {error}"))?;
    let compressed = encoder
        .finish()
        .map_err(|error| format!("cannot finish compressed ADB shell command: {error}"))?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(compressed);
    let digest = hex::encode(Sha256::digest(command.as_bytes()));
    Ok(format!(
        ": EMUCHEF_COMPRESSED_SCRIPT_V1 {digest}; decoded_command=$(printf '%s' {} | toybox base64 -d | toybox gzip -dc; status=$?; printf '\\001'; exit \"$status\") || exit 130; decoded_command=${{decoded_command%?}}; decoded_digest=$(printf '%s' \"$decoded_command\" | sha256sum | cut -d ' ' -f 1) || exit 131; test \"$decoded_digest\" = {} || exit 132; eval \"$decoded_command\"",
        shell_quote(&encoded),
        shell_quote(&digest)
    ))
}

/// Encodes a shell command as one bounded, newline-free ADB service command.
fn encode_adb_service_command(command: &str) -> Result<String, String> {
    if command.as_bytes().contains(&0) || command.contains('\r') {
        return Err("ADB shell command contains an unsupported control byte".to_owned());
    }
    let mut format = String::new();
    let mut arguments = Vec::new();
    let bytes = command.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if (b' '..=b'~').contains(&byte) {
            let start = index;
            while index < bytes.len() && (b' '..=b'~').contains(&bytes[index]) {
                index += 1;
            }
            format.push_str("%s");
            arguments.push(
                std::str::from_utf8(&bytes[start..index])
                    .expect("printable ASCII is valid UTF-8")
                    .to_owned(),
            );
        } else if byte == b'\n' {
            format.push_str("\\n");
            index += 1;
        } else {
            let start = index;
            while index < bytes.len()
                && !(b' '..=b'~').contains(&bytes[index])
                && bytes[index] != b'\n'
            {
                index += 1;
            }
            let mut octal = String::with_capacity((index - start) * 4);
            for byte in &bytes[start..index] {
                use std::fmt::Write as _;
                write!(&mut octal, "\\0{byte:03o}").expect("writing to a String cannot fail");
            }
            format.push_str("%b");
            arguments.push(octal);
        }
    }
    let format = shell_quote(&format);
    let arguments = arguments
        .iter()
        .map(|argument| shell_quote(argument))
        .collect::<Vec<_>>()
        .join(" ");
    let service_command = format!(
        "decoded_script=$(printf {format} {arguments}; printf '.'); eval \"${{decoded_script%?}}\""
    );
    if service_command.len() > super::adb_protocol::MAX_ADB_SHELL_COMMAND_BYTES {
        return Err(format!(
            "ADB shell command exceeds the {} byte service limit after encoding ({} encoded bytes from {} source bytes)",
            super::adb_protocol::MAX_ADB_SHELL_COMMAND_BYTES,
            service_command.len(),
            command.len()
        ));
    }
    Ok(service_command)
}

#[cfg(test)]
#[path = "rom_cli_test_server.rs"]
mod cli_test_server;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum RomOperation {
    Add,
    Update,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RomRequest {
    schema_version: u8,
    operation: RomOperation,
    source: PathBuf,
    serial: String,
    profile_id: String,
    setup_location: SetupLocationRequest,
    adb_path: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SetupLocationRequest {
    id: String,
    name: String,
    volume_kind: VolumeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    volume_identity_token: Option<String>,
    relative_path: PathBuf,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
enum VolumeKind {
    InternalShared,
    Removable,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct ReviewedSourceEntry {
    relative_path: String,
    kind: CopyEntryKind,
    sha256: Option<String>,
    length: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
enum DestinationEntryState {
    Absent,
    Directory {
        identity: String,
    },
    File {
        identity: String,
        length: u64,
        sha256: String,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct ReviewedDestinationEntry {
    relative_path: String,
    kind: CopyEntryKind,
    state: DestinationEntryState,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct ReviewSnapshot {
    operation_id: String,
    /// Fresh remote lock identity, retained with the evidence needed for recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    writer_owner_id: Option<String>,
    operation: RomOperation,
    source_root: String,
    source_manifest_digest: String,
    source_entries: Vec<ReviewedSourceEntry>,
    source_bytes: u64,
    profile_id: String,
    profile_name: String,
    serial: String,
    transport_id: u64,
    device_facts: DetectedDeviceFacts,
    #[serde(default, skip_serializing_if = "EmulatorIdentityObservation::is_empty")]
    emulator_identity: EmulatorIdentityObservation,
    server_identity_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    adb_executable_path: Option<String>,
    #[serde(default)]
    selected_volume_identity_token: String,
    #[serde(default)]
    selected_volume_continuity_token: String,
    selected_root: String,
    selected_root_identity: String,
    #[serde(default)]
    recovery_directory: String,
    setup_location: SetupLocationRequest,
    destination: String,
    destination_entries: Vec<ReviewedDestinationEntry>,
    destination_manifest: Vec<ReviewedDestinationEntry>,
}

fn writer_owner_id(snapshot: &ReviewSnapshot) -> &str {
    snapshot
        .writer_owner_id
        .as_deref()
        .unwrap_or(&snapshot.operation_id)
}

/// Android paths use `/` on every host, so parse them without host-specific path rules.
fn android_absolute_path_components(path: &str) -> Option<Vec<&str>> {
    if path == "/" {
        return Some(Vec::new());
    }

    let relative = path.strip_prefix('/')?;
    if relative.starts_with('/') || relative.ends_with('/') {
        return None;
    }

    let components = relative.split('/').collect::<Vec<_>>();
    if components
        .iter()
        .any(|component| component.is_empty() || *component == "." || *component == "..")
    {
        return None;
    }

    Some(components)
}

fn android_path_relative_to_root(selected_root: &str, path: &str) -> Result<String, String> {
    let (Some(root_components), Some(path_components)) = (
        android_absolute_path_components(selected_root),
        android_absolute_path_components(path),
    ) else {
        return Err("reviewed ROM recovery path escaped the selected root".to_owned());
    };
    if !path_components.starts_with(&root_components) {
        return Err("reviewed ROM recovery path escaped the selected root".to_owned());
    }

    Ok(path_components[root_components.len()..].join("/"))
}

fn recovery_directory_is_operation_scoped(
    selected_root: &str,
    recovery_directory: &str,
    operation_id: &str,
) -> bool {
    let (Some(root_components), Some(recovery_components)) = (
        android_absolute_path_components(selected_root),
        android_absolute_path_components(recovery_directory),
    ) else {
        return false;
    };

    if !recovery_components.starts_with(&root_components) {
        return false;
    }

    let relative = &recovery_components[root_components.len()..];
    let Some(recovery_component) = relative.len().checked_sub(2) else {
        return false;
    };

    relative[..recovery_component]
        .iter()
        .all(|component| !component.is_empty() && *component != "." && *component != "..")
        && relative[recovery_component] == ".emuchef-rom-recovery"
        && relative[recovery_component + 1] == operation_id
}

/// Places operation-owned recovery storage beside the reviewed ROM tree using Android path syntax.
fn reviewed_recovery_directory(
    selected_root: &str,
    destination: &str,
    operation_id: &str,
) -> Result<String, String> {
    let (Some(root_components), Some(destination_components)) = (
        android_absolute_path_components(selected_root),
        android_absolute_path_components(destination),
    ) else {
        return Err("ROM recovery path identity is malformed".to_owned());
    };
    if !valid_operation_id(operation_id) {
        return Err("ROM recovery path identity is malformed".to_owned());
    }

    if destination_components.len() <= root_components.len()
        || !destination_components.starts_with(&root_components)
    {
        return Err("ROM recovery location is outside the selected storage root".to_owned());
    }

    let parent_components = &destination_components[..destination_components.len() - 1];
    let relative_parent = &parent_components[root_components.len()..];
    let mut recovery_components = root_components.clone();
    recovery_components.extend_from_slice(relative_parent);
    recovery_components.push(".emuchef-rom-recovery");
    recovery_components.push(operation_id);

    if recovery_components.starts_with(&destination_components)
        || destination_components.starts_with(&recovery_components)
    {
        return Err("ROM recovery storage overlaps the destination tree".to_owned());
    }

    Ok(format!("/{}", recovery_components.join("/")))
}

fn recovery_directory_relative(snapshot: &ReviewSnapshot) -> Result<String, String> {
    let expected = reviewed_recovery_directory(
        &snapshot.selected_root,
        &snapshot.destination,
        &snapshot.operation_id,
    )?;
    if expected != snapshot.recovery_directory {
        return Err("reviewed ROM recovery path changed".to_owned());
    }
    android_path_relative_to_root(&snapshot.selected_root, &snapshot.recovery_directory)
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct RomRecoveryEvidence {
    snapshot: ReviewSnapshot,
    target_authority_digest: String,
    helper_abi: String,
    helper_sha256: String,
}

fn remote_writer_owner_probe_command(writer_lock_path: &str) -> String {
    let writer_lock = shell_quote(writer_lock_path);
    let active_owner = shell_quote(&format!("{writer_lock_path}/active"));
    let owner_record = shell_quote(&format!("{writer_lock_path}/active/owner.v1"));
    format!(
        r#": EMUCHEF_ROM_OWNER_PROBE; if test ! -e {writer_lock} && test ! -L {writer_lock}; then printf 'NONE\n'; exit 0; fi; test -d {writer_lock} && test ! -L {writer_lock} || exit 2; if test ! -e {active_owner} && test ! -L {active_owner}; then printf 'NONE\n'; exit 0; fi; test -d {active_owner} && test ! -L {active_owner} || exit 3; if test ! -e {owner_record} && test ! -L {owner_record}; then printf 'NONE\n'; exit 0; fi; test -f {owner_record} && test ! -L {owner_record} || exit 4; cat {owner_record}"#
    )
}

fn parse_remote_writer_owner(output: &str) -> Result<Option<RemoteWriterOwner>, String> {
    let record = output.strip_suffix('\n').unwrap_or(output);
    if record.contains(['\n', '\r', '\0']) {
        return Err("remote ROM writer owner probe returned multiple records".to_owned());
    }
    if record == "NONE" {
        return Ok(None);
    }
    let fields = record.split_ascii_whitespace().collect::<Vec<_>>();
    if fields.len() != 4 || fields[0] != "OWNER" {
        return Err("remote ROM writer owner record is malformed".to_owned());
    }
    let owner = RemoteWriterOwner {
        operation_id: fields[1].to_owned(),
        owner_id: fields[2].to_owned(),
        transaction_digest: fields[3].to_owned(),
    };
    if !valid_operation_id(&owner.operation_id)
        || !valid_writer_owner_id(&owner.owner_id)
        || !is_sha256(&owner.transaction_digest)
        || writer_owner_record(
            &owner.operation_id,
            &owner.owner_id,
            &owner.transaction_digest,
        ) != record
    {
        return Err("remote ROM writer owner identity is invalid".to_owned());
    }
    Ok(Some(owner))
}

fn settled_remote_owner_proof(
    safety: &SafetyState,
    remote_owner: &RemoteWriterOwner,
) -> Option<SettledRemoteOwnerProof> {
    let obligation = safety
        .settled_remote_journal_rom_obligation(&remote_owner.operation_id)
        .ok()??;
    if obligation.operation_id() != remote_owner.operation_id {
        return None;
    }
    let persisted_recovery = obligation.rom_descriptor()?.recovery_evidence()?.clone();
    let recovery: RomRecoveryEvidence = serde_json::from_value(persisted_recovery).ok()?;
    if recovery.snapshot.operation_id != remote_owner.operation_id
        || writer_owner_id(&recovery.snapshot) != remote_owner.owner_id
    {
        return None;
    }
    let transaction = remote_transaction_record(
        &recovery.snapshot,
        &recovery.helper_abi,
        &recovery.helper_sha256,
    )
    .ok()?;
    if transaction_record_digest(&transaction) != remote_owner.transaction_digest {
        return None;
    }
    Some(SettledRemoteOwnerProof {
        operation_id: remote_owner.operation_id.clone(),
        owner_id: remote_owner.owner_id.clone(),
        transaction_digest: remote_owner.transaction_digest.clone(),
    })
}

fn read_remote_writer_owner(
    server: &DirectAdbServer,
    transport: &SelectedTransport,
    cancellation: &CancellationToken,
) -> Result<Option<RemoteWriterOwner>, String> {
    let command = remote_writer_owner_probe_command(ROM_WRITER_LOCK_PATH);
    let output =
        run_read_only_shell_cancellable(server, transport, &command, 1024, Some(cancellation))?;
    parse_remote_writer_owner(&output)
}

/// Retains the read-only identities needed to recheck one ROM review.
/// Keeps the operator diagnostic with the evidence needed to classify a failed ROM invocation.
#[derive(Debug)]
enum RomExecutionFailure {
    ProvenNotDispatched(String),
    Unresolved(String),
}

impl RomExecutionFailure {
    fn bootstrap(error: AdbProtocolError) -> Self {
        let diagnostic = format!("Android helper bootstrap failed: {error}");
        // The service performs no remote writes until READY and COMMIT are accepted.
        if matches!(
            &error,
            AdbProtocolError::RemoteCommandExitedBeforeReady { .. }
        ) {
            Self::ProvenNotDispatched(diagnostic)
        } else {
            Self::Unresolved(diagnostic)
        }
    }

    fn is_proven_not_dispatched(&self) -> bool {
        matches!(self, Self::ProvenNotDispatched(_))
    }

    fn diagnostic(&self) -> &str {
        match self {
            Self::ProvenNotDispatched(diagnostic) | Self::Unresolved(diagnostic) => diagnostic,
        }
    }
}

impl From<String> for RomExecutionFailure {
    fn from(diagnostic: String) -> Self {
        Self::Unresolved(diagnostic)
    }
}

pub(super) struct RomEffect {
    request: RomRequest,
    source: Option<ReviewedSourceTree>,
    server: DirectAdbServer,
    snapshot: ReviewSnapshot,
    progress: Option<ProgressReporter>,
}

#[derive(Debug, Default)]
struct RomCliOptions {
    request: Option<PathBuf>,
    guided: bool,
    source: Option<PathBuf>,
    adb_path: Option<PathBuf>,
    runtime_root: Option<PathBuf>,
    cache_root: Option<PathBuf>,
    legacy_roots: Vec<PathBuf>,
    operation_id: Option<String>,
    review_only: bool,
    approved_review: Option<String>,
    evidence_path: Option<PathBuf>,
}

/// Writes ordered JSON progress events to stderr while a ROM CLI operation runs.
#[derive(Clone, Debug, Default)]
struct ProgressReporter {
    next_sequence: Arc<AtomicU64>,
}

impl ProgressReporter {
    fn emit(&self, phase: &str, state: &str, details: Value) {
        let mut event = serde_json::Map::new();
        event.insert("phase".to_owned(), serde_json::json!(phase));
        event.insert("state".to_owned(), serde_json::json!(state));
        if let Value::Object(details) = details {
            event.extend(details);
        }
        let sequence = self.next_sequence.fetch_add(1, Ordering::Relaxed) + 1;
        event.insert("sequence".to_owned(), serde_json::json!(sequence));

        if let Ok(json) = serde_json::to_string(&Value::Object(event)) {
            let _ = writeln!(std::io::stderr().lock(), "ROM_PROGRESS {json}");
        }
    }
}

/// Limits transfer events to roughly five percent increments and the final write.
fn payload_progress_callback(
    reporter: Option<ProgressReporter>,
    operation_id: String,
    relative_path: String,
    total_bytes: u64,
) -> impl FnMut(u64) {
    let interval = (total_bytes / 20).max(64 * 1024);
    let mut last_reported = 0_u64;
    move |bytes_sent| {
        if bytes_sent != total_bytes && bytes_sent.saturating_sub(last_reported) < interval {
            return;
        }
        if let Some(reporter) = &reporter {
            reporter.emit(
                "payloadTransfer",
                "progress",
                serde_json::json!({
                    "operationId": operation_id,
                    "relativePath": relative_path,
                    "bytesSent": bytes_sent,
                    "totalBytes": total_bytes,
                }),
            );
        }
        last_reported = bytes_sent;
    }
}

pub(super) fn run_cli(args: &[String]) -> crate::ProcessOutput {
    run_cli_with_operation_id(args, next_operation_id)
}

fn run_cli_with_operation_id(
    args: &[String],
    operation_id: impl FnOnce() -> Result<String, String>,
) -> crate::ProcessOutput {
    let error = |message: String, exit_code| crate::ProcessOutput {
        exit_code,
        stdout: String::new(),
        stderr: format!("{message}\n"),
    };
    if args.first().map(String::as_str) != Some("rom") {
        return error(engine_usage().to_owned(), 2);
    }
    let Some(command) = args.get(1).map(String::as_str) else {
        return error(rom_usage().to_owned(), 2);
    };
    if command == "inspect" {
        return run_inspect(&args[2..]);
    }
    if command == "reconcile" {
        return run_reconcile(&args[2..]);
    }
    let operation = match command {
        "add" => RomOperation::Add,
        "update" => RomOperation::Update,
        _ => return error(rom_usage().to_owned(), 2),
    };
    let options = match parse_cli_options(&args[2..]) {
        Ok(options) => options,
        Err(message) => return error(message, 2),
    };
    if options.operation_id.is_some() && !options.guided {
        return error(
            "--operation-id is only valid with inspect or reconcile".to_owned(),
            2,
        );
    }
    let mut legacy_roots = options.legacy_roots.clone();
    legacy_roots.extend(options.runtime_root.iter().cloned());
    legacy_roots.extend(options.cache_root.iter().cloned());
    let mut engine = match Engine::open_with_legacy_roots(legacy_roots) {
        Ok(engine) => engine,
        Err(engine_error) => {
            return error(
                format!("cannot start Engine invocation: {engine_error:?}"),
                2,
            )
        }
    };
    let cancellation = engine.cancellation_token();
    let reporter = ProgressReporter::default();
    let mut progress = Vec::new();
    let request = if options.guided {
        if options.request.is_some() || options.operation_id.is_some() {
            return error(
                "guided ROM setup cannot be combined with --request or --operation-id".to_owned(),
                2,
            );
        }
        match build_guided_request(
            operation,
            options.source.as_deref(),
            options.adb_path.clone(),
            &mut progress,
            &reporter,
            &cancellation,
        ) {
            Ok(request) => request,
            Err(message) => {
                if cancellation.is_requested() {
                    reporter.emit("terminal", "cancelled", serde_json::json!({}));
                    return error(format!("emuchef engine rom {command}: {message}"), 130);
                }
                return error(format!("emuchef engine rom {command}: {message}"), 2);
            }
        }
    } else {
        if options.source.is_some() || options.adb_path.is_some() {
            return error("--source and --adb require --guided".to_owned(), 2);
        }
        let Some(request_path) = options.request else {
            return error("emuchef engine rom: --request is required".to_owned(), 2);
        };
        match read_request(&request_path, operation) {
            Ok(request) => request,
            Err(message) => {
                return error(
                    format!("emuchef engine rom {command}: invalid request: {message}"),
                    2,
                );
            }
        }
    };
    progress.push(serde_json::json!({
        "sequence": progress.len() + 1,
        "phase": "requestPreparation",
        "state": "completed",
        "operation": command,
    }));
    reporter.emit(
        "requestPreparation",
        "completed",
        serde_json::json!({ "operation": command }),
    );
    if cancellation.is_requested() {
        reporter.emit("terminal", "cancelled", serde_json::json!({}));
        return error("ROM CLI operation was cancelled".to_owned(), 130);
    }
    reporter.emit("sourceReview", "started", serde_json::json!({}));
    let source = match crate::executor::copy_commit::ReviewedSourceTree::open(&request.source) {
        Ok(source) => source,
        Err(message) => {
            return error(
                format!("emuchef engine rom {command}: invalid source: {message}"),
                2,
            );
        }
    };
    progress.push(serde_json::json!({
        "sequence": progress.len() + 1,
        "phase": "sourceReview",
        "state": "completed",
    }));
    if cancellation.is_requested() {
        reporter.emit("terminal", "cancelled", serde_json::json!({}));
        return error("ROM CLI operation was cancelled".to_owned(), 130);
    }
    reporter.emit("sourceReview", "completed", serde_json::json!({}));
    if cancellation.is_requested() {
        reporter.emit("terminal", "cancelled", serde_json::json!({}));
        return error("ROM CLI operation was cancelled".to_owned(), 130);
    }
    let operation_id = match operation_id() {
        Ok(operation_id) => operation_id,
        Err(message) => return error(format!("emuchef engine rom {command}: {message}"), 2),
    };
    if cancellation.is_requested() {
        reporter.emit("terminal", "cancelled", serde_json::json!({}));
        return error("ROM CLI operation was cancelled".to_owned(), 130);
    }
    reporter.emit("targetPreparation", "started", serde_json::json!({}));
    let effect = match RomEffect::prepare_for_operation(request, source, operation_id) {
        Ok(mut effect) => {
            effect.progress = Some(reporter.clone());
            effect
        }
        Err(message) => {
            return error(format!("emuchef engine rom {command}: {message}"), 2);
        }
    };
    if cancellation.is_requested() {
        reporter.emit("terminal", "cancelled", serde_json::json!({}));
        return error("ROM CLI operation was cancelled".to_owned(), 130);
    }
    progress.push(serde_json::json!({
        "sequence": progress.len() + 1,
        "phase": "targetPreparation",
        "state": "completed",
        "volumeIdentityToken": &effect.snapshot.selected_volume_identity_token,
        "selectedRoot": &effect.snapshot.selected_root,
    }));
    reporter.emit(
        "targetPreparation",
        "completed",
        serde_json::json!({
            "volumeIdentityToken": &effect.snapshot.selected_volume_identity_token,
            "selectedRoot": &effect.snapshot.selected_root,
        }),
    );
    if cancellation.is_requested() {
        reporter.emit("terminal", "cancelled", serde_json::json!({}));
        return error("ROM CLI operation was cancelled".to_owned(), 130);
    }
    reporter.emit("engineReview", "started", serde_json::json!({}));
    let review = match engine.review_effect(super::reviewed::Effect::Rom(Box::new(effect))) {
        Ok(review) => review,
        Err(review_error) => return error(format!("ROM review failed: {review_error:?}"), 2),
    };
    if cancellation.is_requested() {
        reporter.emit("terminal", "cancelled", serde_json::json!({}));
        return error("ROM CLI operation was cancelled".to_owned(), 130);
    }
    let mut review_document = review.document().clone();
    let review_digest = review.digest().to_owned();
    progress.push(serde_json::json!({
        "sequence": progress.len() + 1,
        "phase": "engineReview",
        "state": "completed",
        "reviewDigest": &review_digest,
    }));
    reporter.emit(
        "engineReview",
        "completed",
        serde_json::json!({ "reviewDigest": &review_digest }),
    );
    review_document["outcome"] = serde_json::json!("reviewed");
    review_document["progress"] = serde_json::json!(progress);
    let review_json = match serde_json::to_string_pretty(&review_document) {
        Ok(json) => format!("{json}\n"),
        Err(format_error) => return error(format!("cannot format ROM review: {format_error}"), 2),
    };
    if options.review_only {
        progress.push(serde_json::json!({
            "sequence": progress.len() + 1,
            "phase": "terminal",
            "state": "reviewed",
        }));
        reporter.emit("terminal", "reviewed", serde_json::json!({}));
        review_document["progress"] = serde_json::json!(progress);
        let review_json = serde_json::to_string_pretty(&review_document)
            .map(|json| format!("{json}\n"))
            .unwrap_or_else(|_| "{\"outcome\":\"reviewed\"}\n".to_owned());
        return crate::ProcessOutput {
            exit_code: 0,
            stdout: review_json,
            stderr: String::new(),
        };
    }
    if review_document
        .get("mutationEligible")
        .and_then(Value::as_bool)
        != Some(true)
    {
        let reason = review_document
            .get("mutationIneligibilityReason")
            .and_then(Value::as_str)
            .unwrap_or("ROM mutation is not eligible on this host")
            .to_owned();
        reporter.emit(
            "terminal",
            "mutationIneligible",
            serde_json::json!({ "reason": reason }),
        );
        return crate::ProcessOutput {
            exit_code: 1,
            stdout: review_json,
            stderr: format!("{reason}\n"),
        };
    }
    if let Err(message) = confirm_review(&review, options.approved_review.as_deref()) {
        reporter.emit(
            "terminal",
            "reviewRefused",
            serde_json::json!({ "reason": message }),
        );
        return error(message, 2);
    }
    progress.push(serde_json::json!({
        "sequence": progress.len() + 1,
        "phase": "operatorConsent",
        "state": "completed",
    }));
    reporter.emit("operatorConsent", "completed", serde_json::json!({}));
    if cancellation.is_requested() {
        reporter.emit("terminal", "cancelled", serde_json::json!({}));
        return error("ROM CLI operation was cancelled".to_owned(), 130);
    }
    let mut consent = match engine.consent_to(review) {
        Ok(consent) => consent,
        Err(consent_error) => {
            reporter.emit("terminal", "consentFailed", serde_json::json!({}));
            return error(format!("ROM consent failed: {consent_error:?}"), 2);
        }
    };
    reporter.emit(
        "engineExecution",
        "started",
        serde_json::json!({ "reviewDigest": &review_digest }),
    );
    let finished = match engine.admit_reviewed(&mut consent) {
        Ok(finished) => finished,
        Err(admission_error) => {
            reporter.emit(
                "engineExecution",
                "unresolved",
                serde_json::json!({ "reason": format!("{admission_error:?}") }),
            );
            reporter.emit("terminal", "unresolved", serde_json::json!({}));
            return error(
                format!("ROM operation could not be admitted or settled: {admission_error:?}"),
                1,
            );
        }
    };
    let operation_outcome = finished.outcome();
    let transfer_outcome = finished.transfer_outcome();
    let remote_artifact_cleanup = finished.remote_artifact_cleanup();
    let remote_recovery_artifact_cleanup = finished.remote_recovery_artifact_cleanup();
    let remote_recovery_directory = finished.remote_recovery_directory();
    progress.push(serde_json::json!({
        "sequence": progress.len() + 1,
        "phase": "engineExecution",
        "state": "completed",
        "outcome": &operation_outcome,
    }));
    reporter.emit(
        "engineExecution",
        "completed",
        serde_json::json!({ "outcome": &operation_outcome }),
    );
    progress.push(serde_json::json!({
    "sequence": progress.len() + 1,
    "phase": "transferVerification",
    "state": if transfer_outcome.is_some() { "verified" } else { "notEstablished" },
    "outcome": transfer_outcome,
    }));
    reporter.emit(
        "transferVerification",
        if transfer_outcome.is_some() {
            "verified"
        } else {
            "notEstablished"
        },
        serde_json::json!({ "outcome": transfer_outcome }),
    );
    let cleanup_state = match remote_artifact_cleanup {
        Some(RemoteArtifactCleanup::Cleaned) => "cleaned",
        Some(RemoteArtifactCleanup::Pending) => "pending",
        Some(RemoteArtifactCleanup::NotCreated) => "notCreated",
        None => "notReported",
    };
    progress.push(serde_json::json!({
    "sequence": progress.len() + 1,
    "phase": "remoteArtifactCleanup",
    "state": cleanup_state,
    }));
    reporter.emit(
        "remoteArtifactCleanup",
        cleanup_state,
        serde_json::json!({}),
    );
    let recovery_cleanup_state = match remote_recovery_artifact_cleanup {
        Some(RemoteRecoveryArtifactCleanup::NotCreated) => "notCreated",
        Some(RemoteRecoveryArtifactCleanup::Pending) => "pending",
        None => "notReported",
    };
    progress.push(serde_json::json!({
        "sequence": progress.len() + 1,
        "phase": "recoveryArtifactCleanup",
        "state": recovery_cleanup_state,
        "recoveryDirectory": remote_recovery_directory,
    }));
    reporter.emit(
        "recoveryArtifactCleanup",
        recovery_cleanup_state,
        serde_json::json!({
            "recoveryDirectory": remote_recovery_directory,
        }),
    );
    reporter.emit(
        "evidenceExport",
        if options.evidence_path.is_none() {
            "notRequested"
        } else {
            "started"
        },
        serde_json::json!({}),
    );
    let export_error = options
        .evidence_path
        .as_deref()
        .and_then(|path| engine.export_qualification_evidence(&finished, path).err());
    progress.push(serde_json::json!({
        "sequence": progress.len() + 1,
        "phase": "evidenceExport",
        "state": if options.evidence_path.is_none() {
            "notRequested"
        } else if export_error.is_some() {
            "failed"
        } else {
            "completed"
        },
    }));
    reporter.emit(
        "evidenceExport",
        if options.evidence_path.is_none() {
            "notRequested"
        } else if export_error.is_some() {
            "failed"
        } else {
            "completed"
        },
        serde_json::json!({}),
    );
    progress.push(serde_json::json!({
        "sequence": progress.len() + 1,
        "phase": "terminal",
        "state": &operation_outcome,
    }));
    reporter.emit(
        "terminal",
        match operation_outcome {
            super::reviewed::ExecutionResult::Settled => "settled",
            super::reviewed::ExecutionResult::Unresolved => "unresolved",
            super::reviewed::ExecutionResult::NotDispatched => "notDispatched",
        },
        serde_json::json!({}),
    );
    let result = serde_json::json!({
        "schemaVersion": 1,
        "reviewDigest": review_digest,
        "outcome": operation_outcome,
    "transferOutcome": transfer_outcome,
    "remoteArtifactCleanup": remote_artifact_cleanup,
        "remoteRecoveryArtifactCleanup": remote_recovery_artifact_cleanup,
        "recoveryDirectory": remote_recovery_directory,
        "operation": finished.operation(),
        "evidenceExported": options.evidence_path.is_some() && export_error.is_none(),
        "progress": progress,
    });
    let stdout = serde_json::to_string_pretty(&result)
        .map(|json| format!("{json}\n"))
        .unwrap_or_else(|_| "{\"outcome\":\"unresolved\"}\n".to_owned());
    if let Some(export_error) = export_error {
        return crate::ProcessOutput {
            exit_code: 1,
            stdout,
            stderr: format!("operation settled, but evidence export failed: {export_error}\n"),
        };
    }
    if remote_artifact_cleanup == Some(RemoteArtifactCleanup::Pending) {
        return crate::ProcessOutput {
            exit_code: 1,
            stdout,
            stderr: "ROM transfer was verified, but remote artifact cleanup is pending\n"
                .to_owned(),
        };
    }
    crate::ProcessOutput {
        exit_code: if finished.outcome() == super::reviewed::ExecutionResult::Settled {
            0
        } else {
            1
        },
        stdout,
        stderr: finished
            .execution_diagnostic()
            .map(|diagnostic| format!("{diagnostic}\n"))
            .unwrap_or_default(),
    }
}

fn run_inspect(args: &[String]) -> crate::ProcessOutput {
    let error = |message: String, exit_code| crate::ProcessOutput {
        exit_code,
        stdout: String::new(),
        stderr: format!("{message}\n"),
    };
    let options = match parse_cli_options(args) {
        Ok(options) => options,
        Err(message) => return error(message, 2),
    };
    if options.request.is_some()
        || options.approved_review.is_some()
        || options.evidence_path.is_some()
        || options.review_only
        || !options.legacy_roots.is_empty()
    {
        return error("inspect accepts only --operation-id".to_owned(), 2);
    }
    let Some(operation_id) = options.operation_id else {
        return error("inspect requires --operation-id".to_owned(), 2);
    };
    let engine = match Engine::open() {
        Ok(engine) => engine,
        Err(engine_error) => {
            return error(
                format!("cannot start Engine invocation: {engine_error:?}"),
                2,
            )
        }
    };
    let inspection = match engine.inspect_rom_operation(&operation_id) {
        Ok(inspection) => inspection,
        Err(engine_error) => {
            return error(format!("cannot inspect ROM operation: {engine_error:?}"), 1)
        }
    };
    json_output(inspection, 0)
}

fn run_reconcile(args: &[String]) -> crate::ProcessOutput {
    let error = |message: String, exit_code| crate::ProcessOutput {
        exit_code,
        stdout: String::new(),
        stderr: format!("{message}\n"),
    };
    let options = match parse_cli_options(args) {
        Ok(options) => options,
        Err(message) => return error(message, 2),
    };
    if options.request.is_some()
        || options.approved_review.is_some()
        || options.evidence_path.is_some()
        || options.review_only
        || !options.legacy_roots.is_empty()
        || options.runtime_root.is_some()
        || options.cache_root.is_some()
    {
        return error("reconcile accepts only --operation-id".to_owned(), 2);
    }
    let Some(operation_id) = options.operation_id else {
        return error("reconcile requires --operation-id".to_owned(), 2);
    };
    let engine = match Engine::open() {
        Ok(engine) => engine,
        Err(engine_error) => {
            return error(
                format!("cannot start Engine invocation: {engine_error:?}"),
                2,
            )
        }
    };
    let report = match engine.reconcile_rom_operation(
        &operation_id,
        |obligation, inspection, safety, cancellation| {
            if inspection["receipt"].is_object() {
                let writer_lock_disposition =
                    inspection["receipt"]["remoteWriterLockDisposition"].as_str();
                let settlement_proven = matches!(
                    writer_lock_disposition,
                    Some("released" | "retained" | "not_created")
                );
                return Ok(serde_json::json!({
                    "schemaVersion": 1,
                    "operationId": operation_id,
                    "durableReceiptFound": true,
                    "alreadySettled": settlement_proven,
                    "settlementCompleted": settlement_proven,
                    "settlementReason": if settlement_proven {
                        "durable receipt records a settled ROM outcome and writer-lock disposition"
                    } else {
                        "durable receipt does not prove its writer-lock disposition"
                    },
                    "remoteWriterLockDisposition": writer_lock_disposition,
                "remoteArtifactCleanup": inspection["receipt"]["remoteArtifactCleanup"],
                    "deviceMutationPerformed": false,
                    "localSafetyState": inspection,
                }));
            }
            let effect = RomEffect::prepare_for_reconciliation(obligation)?;
            effect.reconcile(obligation, inspection, safety, cancellation)
        },
    ) {
        Ok(report) => report,
        Err(engine_error) => {
            return error(
                format!("ROM reconciliation could not be completed: {engine_error:?}"),
                1,
            )
        }
    };
    let exit_code = reconciliation_exit_code(&report);
    json_output(report, exit_code)
}

fn reconciliation_exit_code(report: &Value) -> i32 {
    let settled = report["settlementCompleted"] == true;
    let writer_lock_disposition = report["remoteWriterLockDisposition"].as_str();
    let writer_lock_disposition_proven = matches!(
        writer_lock_disposition,
        Some("released" | "retained" | "not_created")
    );
    let remote_cleanup_finished = matches!(
        report["remoteArtifactCleanup"].as_str(),
        Some("cleaned" | "not_created")
    );
    if settled && writer_lock_disposition_proven && remote_cleanup_finished {
        0
    } else {
        1
    }
}

fn json_output(value: Value, exit_code: i32) -> crate::ProcessOutput {
    match serde_json::to_string_pretty(&value) {
        Ok(json) => crate::ProcessOutput {
            exit_code,
            stdout: format!("{json}\n"),
            stderr: String::new(),
        },
        Err(error) => crate::ProcessOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("cannot format ROM result: {error}\n"),
        },
    }
}

fn confirm_review(
    review: &super::reviewed::Review,
    approved_digest: Option<&str>,
) -> Result<(), String> {
    confirm_review_for_operation(review, approved_digest, "ROM")
}

/// Uses the shared digest approval and interactive consent flow for configuration review.
pub(super) fn confirm_configuration_review(
    review: &super::reviewed::Review,
    approved_digest: Option<&str>,
) -> Result<(), String> {
    confirm_review_for_operation(review, approved_digest, "configuration")
}

fn confirm_review_for_operation(
    review: &super::reviewed::Review,
    approved_digest: Option<&str>,
    operation: &str,
) -> Result<(), String> {
    if let Some(approved_digest) = approved_digest {
        if !is_sha256(approved_digest) || approved_digest != review.digest() {
            return Err("--approve-review must exactly match the current review digest".to_owned());
        }
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        return Err(format!(
            "noninteractive {operation} mutation requires --approve-review DIGEST"
        ));
    }
    let mut stderr = std::io::stderr().lock();
    let document = serde_json::to_vec_pretty(review.document())
        .map_err(|error| format!("cannot format {operation} review: {error}"))?;
    stderr
        .write_all(&document)
        .and_then(|_| stderr.write_all(b"\nType this exact review digest to consent: "))
        .and_then(|_| stderr.flush())
        .map_err(|error| format!("cannot display {operation} review before consent: {error}"))?;
    let mut response = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut response)
        .map_err(|error| format!("cannot read {operation} consent: {error}"))?;
    while response.ends_with(['\r', '\n']) {
        response.pop();
    }
    if response != review.digest() {
        return Err(format!(
            "typed {operation} consent did not match the current review digest"
        ));
    }
    Ok(())
}

impl RomEffect {
    fn prepare_for_operation(
        mut request: RomRequest,
        source: ReviewedSourceTree,
        operation_id: String,
    ) -> Result<Self, String> {
        let server = DirectAdbServer::connect(request.adb_path.as_deref())
            .map_err(|error| format!("cannot use pinned ADB server: {error}"))?;
        let adb_executable_path = server.executable_path().to_string_lossy().into_owned();
        request.adb_path = Some(PathBuf::from(&adb_executable_path));
        let transport = server
            .select_transport_for_serial(&request.serial)
            .map_err(|error| format!("selected transport is unavailable: {error}"))?;
        let emulator_identity = inspect_emulator_identity(&server, &transport, None)?;
        let device_facts = inspect_device_with_emulator_identity_cancellable(
            &server,
            &transport,
            &emulator_identity,
            None,
        )?;
        let profile_name = require_profile_match(&request.profile_id, &device_facts)?;
        let volumes = inspect_device_volumes(&server, &transport)?;
        let selected_volume =
            resolve_setup_location_volume(&request.setup_location, &volumes, None, None)?;
        let selected_volume_identity_token = selected_volume.identity_token.clone();
        let selected_volume_continuity_token = selected_volume.continuity_token.clone();
        request.setup_location.volume_identity_token = Some(selected_volume_identity_token.clone());
        let selected_root = selected_volume.mount_root.clone().ok_or_else(|| {
            "selected Setup Location volume has no verified mount root".to_owned()
        })?;
        let destination = resolve_destination(&selected_root, &request.setup_location)?;
        let recovery_directory =
            reviewed_recovery_directory(&selected_root, &destination, &operation_id)?;
        let selected_root_identity = inspect_selected_root(&server, &transport, &selected_root)?;
        let source_entries = collect_source_entries(&source)?;
        let source_bytes = total_source_bytes(&source_entries)?;
        let source_manifest_digest = digest_json(&source_entries)?;
        let destination_manifest = inspect_destination_manifest(
            &server,
            &transport,
            &selected_root,
            &selected_root_identity,
            &request.setup_location,
        )?;
        let destination_entries = inspect_destination_entries(
            &request.setup_location,
            &source_entries,
            &destination_manifest,
        )?;
        validate_destination_filesystem_context(
            &selected_root_identity,
            &source_entries,
            &destination_manifest,
        )?;
        let snapshot = ReviewSnapshot {
            operation_id,
            writer_owner_id: Some(next_writer_owner_id()?),
            operation: request.operation,
            source_root: source.root().to_string_lossy().into_owned(),
            source_manifest_digest,
            source_entries,
            source_bytes,
            profile_id: request.profile_id.clone(),
            profile_name,
            serial: transport.serial,
            transport_id: transport.transport_id,
            device_facts,
            emulator_identity,
            server_identity_digest: server.identity_digest(),
            adb_executable_path: Some(adb_executable_path),
            selected_volume_identity_token,
            selected_volume_continuity_token,
            selected_root,
            selected_root_identity,
            recovery_directory,
            setup_location: request.setup_location.clone(),
            destination,
            destination_entries,
            destination_manifest,
        };
        source.revalidate()?;
        Ok(Self {
            request,
            source: Some(source),
            server,
            snapshot,
            progress: None,
        })
    }

    fn prepare_for_reconciliation(obligation: &OperationObligation) -> Result<Self, String> {
        let descriptor = obligation
            .rom_descriptor()
            .ok_or_else(|| "stored operation is not a ROM obligation".to_owned())?;
        let evidence = descriptor
            .recovery_evidence()
            .cloned()
            .ok_or_else(|| "stored ROM obligation has no recovery evidence".to_owned())?;
        let recovery: RomRecoveryEvidence = serde_json::from_value(evidence)
            .map_err(|error| format!("stored ROM recovery evidence is malformed: {error}"))?;
        let snapshot = recovery.snapshot;
        let stable_identity_digest =
            stable_target_identity_digest(&snapshot.device_facts, &snapshot.emulator_identity)?;
        let source_manifest_matches =
            digest_json(&snapshot.source_entries)? == snapshot.source_manifest_digest;
        let target_authority_matches =
            target_authority_digest(&snapshot)? == recovery.target_authority_digest;
        let destination_matches =
            resolve_destination(&snapshot.selected_root, &snapshot.setup_location)?
                == snapshot.destination;
        let serial_matches =
            snapshot
                .device_facts
                .serial
                .as_deref()
                .is_some_and(|android_serial| {
                    android_serial_matches_transport(
                        android_serial,
                        &snapshot.serial,
                        &snapshot.emulator_identity,
                    )
                });
        if snapshot.operation_id != obligation.operation_id()
            || !source_manifest_matches
            || !target_authority_matches
            || !destination_matches
            || !serial_matches
            || !descriptor.matches_recovery_snapshot(
                obligation.operation_id(),
                operation_name(snapshot.operation),
                &snapshot.profile_id,
                &snapshot.source_root,
                &snapshot.source_manifest_digest,
                &snapshot.destination,
                &recovery.target_authority_digest,
                &stable_identity_digest,
                snapshot.transport_id,
            )
            || recovery.helper_abi.is_empty()
            || recovery.helper_sha256.len() != 64
            || !recovery
                .helper_sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
        {
            return Err("stored ROM recovery evidence does not match its obligation".to_owned());
        }
        let adb_path = snapshot.adb_executable_path.as_ref().map(PathBuf::from);
        let request = RomRequest {
            schema_version: 1,
            operation: snapshot.operation,
            source: PathBuf::from(&snapshot.source_root),
            serial: snapshot.serial.clone(),
            profile_id: snapshot.profile_id.clone(),
            setup_location: snapshot.setup_location.clone(),
            adb_path: adb_path.clone(),
        };
        let server = DirectAdbServer::connect(adb_path.as_deref())
            .map_err(|error| format!("cannot use pinned ADB server: {error}"))?;
        Ok(Self {
            request,
            source: None,
            server,
            snapshot,
            progress: None,
        })
    }

    pub(super) fn review_document(
        &self,
        _obligation: &OperationObligation,
    ) -> Result<Value, String> {
        let cli_sha256 = current_executable_sha256()
            .map_err(|error| format!("cannot identify the running CLI artifact: {error}"))?;
        let target_stable_identity_sha256 = stable_target_identity_digest(
            &self.snapshot.device_facts,
            &self.snapshot.emulator_identity,
        )?;
        let mut declarative_snapshot = serde_json::to_value(&self.snapshot)
            .map_err(|error| format!("cannot serialize ROM review snapshot: {error}"))?;
        super::reviewed::remove_invocation_specific_review_fields(&mut declarative_snapshot);
        let digest = digest_json(&declarative_snapshot)?;
        let mutation_ineligibility_reason = self.mutation_ineligibility_reason();
        Ok(serde_json::json!({
            "schemaVersion": 1,
            "reviewSnapshotSha256": digest,
            "operationId": self.snapshot.operation_id,
            "operation": operation_name(self.snapshot.operation),
            "semantics": "A = B union S; source files win and destination-only entries remain",
            "profile": {
                "id": self.snapshot.profile_id,
                "name": self.snapshot.profile_name,
            },
            "source": {
                "root": self.snapshot.source_root,
                "manifestSha256": self.snapshot.source_manifest_digest,
                "entryCount": self.snapshot.source_entries.len(),
                "fileCount": self.snapshot.source_entries.iter().filter(|entry| entry.kind == CopyEntryKind::File).count(),
                "bytes": self.snapshot.source_bytes,
                "entries": self.snapshot.source_entries,
            },
            "setupLocation": self.snapshot.setup_location,
        "recoveryDirectory": self.snapshot.recovery_directory,
            "destination": {
                "path": self.snapshot.destination,
                "reviewedEntries": self.snapshot.destination_entries,
            "baselineManifest": self.snapshot.destination_manifest,
                "destinationOnlyEntries": "retained",
            },
            "device": {
                "serial": self.snapshot.serial,
                "transportId": self.snapshot.transport_id,
                "facts": self.snapshot.device_facts,
                "emulatorIdentity": self.snapshot.emulator_identity,
                "adbServerIdentitySha256": self.snapshot.server_identity_digest,
                "selectedVolumeIdentityToken": self.snapshot.selected_volume_identity_token,
                "selectedVolumeContinuityToken": self.snapshot.selected_volume_continuity_token,
                "selectedRoot": self.snapshot.selected_root,
                "selectedRootIdentity": self.snapshot.selected_root_identity,
            },
            "mutationEligible": mutation_ineligibility_reason.is_none(),
            "mutationIneligibilityReason": mutation_ineligibility_reason,
            "candidateApproval": {
                "cliSha256": cli_sha256,
                "targetStableIdentitySha256": target_stable_identity_sha256,
            },
        }))
    }

    pub(super) fn observe_identity(&self) -> Result<OperationObligation, EngineError> {
        self.revalidate().map_err(EngineError::review)?;
        let stable_device_identity_digest = stable_target_identity_digest(
            &self.snapshot.device_facts,
            &self.snapshot.emulator_identity,
        )
        .map_err(EngineError::review)?;
        let recovery = self.recovery_evidence().map_err(EngineError::review)?;
        let target_identity_digest = recovery.target_authority_digest.clone();
        let recovery_evidence =
            bounded_review_recovery_evidence(&recovery, MAX_ROM_RECOVERY_EVIDENCE_BYTES).map_err(
                |error| {
                    EngineError::review(format!("cannot preserve ROM recovery evidence: {error}"))
                },
            )?;
        let descriptor = RomOperationDescriptor::new(
            operation_name(self.snapshot.operation),
            self.snapshot.profile_id.clone(),
            self.snapshot.source_root.clone(),
            self.snapshot.source_manifest_digest.clone(),
            self.snapshot.destination.clone(),
            target_identity_digest,
            stable_device_identity_digest,
            self.snapshot.transport_id,
        )
        .and_then(|descriptor| match recovery_evidence {
            Some(recovery_evidence) => descriptor.with_recovery_evidence(recovery_evidence),
            None => Ok(descriptor),
        })
        .map_err(|error| EngineError::review(format!("invalid ROM obligation: {error:?}")))?;
        OperationObligation::new_rom(self.snapshot.operation_id.clone(), descriptor)
            .map_err(|error| EngineError::review(format!("invalid ROM obligation: {error:?}")))
    }

    fn recovery_evidence(&self) -> Result<RomRecoveryEvidence, String> {
        let helper_abi = self
            .snapshot
            .device_facts
            .abis
            .first()
            .cloned()
            .unwrap_or_default();
        let helper_sha256 = embedded_android_helper(&helper_abi)
            .ok()
            .map(|helper| hex::encode(Sha256::digest(helper)))
            .unwrap_or_default();
        Ok(RomRecoveryEvidence {
            snapshot: self.snapshot.clone(),
            target_authority_digest: target_authority_digest(&self.snapshot)?,
            helper_abi,
            helper_sha256,
        })
    }

    /// Measures the JSON snapshot that an admitted operation must retain.
    #[cfg(any(
        all(feature = "real-execution", feature = "android-copy-commit-helper"),
        restricted_execution_copy_commit_helper
    ))]
    fn recovery_evidence_size(&self) -> Result<usize, String> {
        serde_json::to_vec(&self.recovery_evidence()?)
            .map(|encoded| encoded.len())
            .map_err(|error| format!("cannot size ROM recovery evidence: {error}"))
    }

    fn restricted_candidate_identity_is_valid(identity: &str) -> bool {
        let Ok(identity) = serde_json::from_str::<serde_json::Value>(identity) else {
            return false;
        };
        let Some(identity) = identity.as_object() else {
            return false;
        };
        if identity.len() != 5 {
            return false;
        }
        let Some(app_version) = identity.get("appVersion").and_then(|value| value.as_str()) else {
            return false;
        };
        let Some(git_commit) = identity.get("gitCommit").and_then(|value| value.as_str()) else {
            return false;
        };
        let Some(material_digest) = identity
            .get("materialBuildDigest")
            .and_then(|value| value.as_str())
            .and_then(|value| value.strip_prefix("sha256:"))
        else {
            return false;
        };

        !app_version.is_empty()
            && git_commit.len() == 40
            && git_commit
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
            && material_digest.len() == 64
            && material_digest
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
            && identity
                .get("realExecutionEnabled")
                .and_then(|value| value.as_bool())
                == Some(true)
            && identity
                .get("qualificationContract")
                .and_then(|value| value.as_u64())
                == Some(1)
    }

    fn mutation_build_ineligibility_reason() -> Option<String> {
        if cfg!(target_os = "windows") {
            return Some(
                "Windows ROM mutation remains disabled until native qualification passes"
                    .to_owned(),
            );
        }
        if !cfg!(all(
            any(target_os = "macos", target_os = "linux"),
            any(target_arch = "aarch64", target_arch = "x86_64"),
            target_pointer_width = "64"
        )) {
            return Some(
                "ROM mutation requires a supported 64-bit native macOS or Linux target".to_owned(),
            );
        }
        let identity = option_env!("EMU_CHEF_RESTRICTED_EXECUTION_BUILD_IDENTITY");
        if !cfg!(restricted_execution_copy_commit_helper)
            || !identity.is_some_and(Self::restricted_candidate_identity_is_valid)
        {
            return Some(
                "ROM mutation requires a binary bound to a restricted candidate identity"
                    .to_owned(),
            );
        }
        None
    }

    /// Requires build provenance, the owner approval record, and Engine admission independently.
    pub(super) fn mutation_ineligibility_reason(&self) -> Option<String> {
        if let Some(reason) = Self::mutation_build_ineligibility_reason() {
            return Some(reason);
        }
        if !self.snapshot.emulator_identity.is_controlled_fixture() {
            return Some(
                "ROM mutation requires the approved emulator identity on the selected ADB transport"
                    .to_owned(),
            );
        }
        if !android_writer_mutex_supported(self.snapshot.device_facts.android_api_level) {
            return Some(format!(
                "remote ROM writer coordination requires Android API {ANDROID_TOYBOX_FLOCK_MIN_API_LEVEL} or newer"
            ));
        }
        if !self
            .snapshot
            .source_entries
            .iter()
            .any(|entry| entry.kind == CopyEntryKind::File)
        {
            return Some("the reviewed ROM source contains no regular files".to_owned());
        }
        let Some(abi) = self.snapshot.device_facts.abis.first() else {
            return Some("the connected device did not report supported ABI".to_owned());
        };
        #[cfg(any(
            all(feature = "real-execution", feature = "android-copy-commit-helper"),
            restricted_execution_copy_commit_helper
        ))]
        {
            if crate::qualification_build::verified_android_helper(abi).is_none() {
                return Some(
                    "this build has no verified Android mutation helper for the selected ABI"
                        .to_owned(),
                );
            }
            match self.recovery_evidence_size() {
                Ok(encoded_bytes) => {
                    if let Some(reason) = recovery_evidence_ineligibility_reason(encoded_bytes) {
                        return Some(reason);
                    }
                }
                Err(reason) => {
                    return Some(format!("ROM recovery evidence unavailable: {reason}"));
                }
            }
            let cli_sha256 = match current_executable_sha256() {
                Ok(digest) => digest,
                Err(_) => return Some("cannot identify the running CLI artifact".to_owned()),
            };
            let target_sha256 = match stable_target_identity_digest(
                &self.snapshot.device_facts,
                &self.snapshot.emulator_identity,
            ) {
                Ok(digest) => digest,
                Err(reason) => {
                    return Some(format!("ROM target identity unavailable: {reason}"));
                }
            };
            current_approval_ineligibility_reason(
                &cli_sha256,
                &target_sha256,
                operation_name(self.snapshot.operation),
            )
        }
        #[cfg(not(any(
            all(feature = "real-execution", feature = "android-copy-commit-helper"),
            restricted_execution_copy_commit_helper
        )))]
        {
            let _ = abi;
            Some("this build does not embed a verified Android mutation helper".to_owned())
        }
    }

    pub(super) fn execute(
        self,
        obligation: &OperationObligation,
        cancellation: &CancellationToken,
        safety: &SafetyState,
    ) -> (ExecutionResult, Option<CompletionEvidence>, Option<String>) {
        if cancellation.is_requested() {
            return self.not_dispatched(obligation);
        }
        if let Some(reason) = self.mutation_ineligibility_reason() {
            return self.not_dispatched_with_reason(
                obligation,
                format!("ROM mutation became ineligible before dispatch: {reason}"),
            );
        }
        match self.execute_rom(obligation, safety, cancellation) {
            Ok(proof) => (
                ExecutionResult::Settled,
                Some(CompletionEvidence::Rom(Box::new(proof))),
                None,
            ),
            Err(failure)
                if failure.is_proven_not_dispatched()
                    || phase_proves_no_remote_dispatch(
                        safety.last_rom_phase(obligation.operation_id()),
                    ) =>
            {
                #[cfg(test)]
                trace_rom_execution_failure(failure.diagnostic());
                self.not_dispatched_with_reason(obligation, failure.diagnostic().to_owned())
            }
            Err(failure) => {
                #[cfg(test)]
                trace_rom_execution_failure(failure.diagnostic());
                (
                    ExecutionResult::Unresolved,
                    None,
                    Some(failure.diagnostic().to_owned()),
                )
            }
        }
    }

    /// Applies the reviewed tree after durable admission and settles only verified completion.
    fn execute_rom(
        &self,
        obligation: &OperationObligation,
        safety: &SafetyState,
        cancellation: &CancellationToken,
    ) -> Result<VerifiedRomTerminal, RomExecutionFailure> {
        if cfg!(target_os = "windows") {
            return Err(
                "Windows ROM mutation is disabled pending native qualification"
                    .to_owned()
                    .into(),
            );
        }
        self.revalidate_cancellable(Some(cancellation))?;
        if cancellation.is_requested() {
            return Err("ROM mutation was cancelled during device revalidation"
                .to_owned()
                .into());
        }
        let abi = self
            .snapshot
            .device_facts
            .abis
            .first()
            .ok_or_else(|| "the selected device did not report an ABI".to_owned())?;
        let helper = embedded_android_helper(abi)?;
        let helper_digest = hex::encode(Sha256::digest(helper));
        let operation_id = &self.snapshot.operation_id;
        let bootstrap_id = format!("{operation_id}-bootstrap");
        let remote_root = format!("{ROM_REMOTE_ROOT_PREFIX}{operation_id}");
        let helper_path = format!("{remote_root}/copy-commit");
        let stage_root = format!("{remote_root}/journal");
        let recovery_relative = recovery_directory_relative(&self.snapshot)?;
        let journal_root = format!("{ROM_JOURNAL_PARENT_PATH}/{operation_id}");
        let transaction_record = remote_transaction_record(&self.snapshot, abi, &helper_digest)?;
        let transaction_digest = transaction_record_digest(&transaction_record);

        if cancellation.is_requested() {
            return Err("ROM mutation was cancelled before bootstrap admission"
                .to_owned()
                .into());
        }
        let mutation_transport = SelectedTransport {
            serial: self.snapshot.serial.clone(),
            transport_id: self.snapshot.transport_id,
        };
        let remote_owner =
            read_remote_writer_owner(&self.server, &mutation_transport, cancellation)?;
        let settled_owner_proof = remote_owner
            .as_ref()
            .and_then(|owner| settled_remote_owner_proof(safety, owner));
        let bootstrap_command = bootstrap_command_with_proof(
            &remote_root,
            &helper_path,
            &stage_root,
            ROM_WRITER_LOCK_PATH,
            writer_owner_id(&self.snapshot),
            &journal_root,
            operation_id,
            &bootstrap_id,
            &transaction_record,
            &helper_digest,
            abi,
            settled_owner_proof.as_ref(),
        );
        let (bootstrap_command, bootstrap_authority) = mutation_service_command(
            &bootstrap_command,
            &bootstrap_id,
            &self.snapshot.device_facts,
            abi,
            None,
        )?;
        let cleanup_id = format!("{operation_id}-cleanup");
        let cleanup_owner_id = writer_owner_id(&self.snapshot);
        let destination_root_relative_path = self
            .snapshot
            .setup_location
            .relative_path
            .to_str()
            .ok_or_else(|| "ROM destination root is not valid UTF-8".to_owned())?;
        let planned_cleanup_invocations = planned_cleanup_invocations(
            operation_id,
            destination_root_relative_path,
            &self.snapshot.source_entries,
            &self.snapshot.destination_entries,
        )?;
        let cleanup_preflight = cleanup_command(
            &remote_root,
            MAX_FILESYSTEM_IDENTITY,
            operation_id,
            &cleanup_id,
            &journal_root,
            ROM_WRITER_LOCK_PATH,
            cleanup_owner_id,
            &planned_cleanup_invocations,
            &transaction_digest,
        );
        preflight_cleanup_service_command(
            &cleanup_preflight,
            &cleanup_id,
            &self.snapshot.device_facts,
            abi,
        )
        .map_err(|error| {
            format!("ROM cleanup command preflight failed before bootstrap: {error}")
        })?;
        let helper_payload_bytes = helper.len() as u64;
        let mut helper_payload = Cursor::new(helper);
        if cancellation.is_requested() {
            return Err("ROM mutation was cancelled before bootstrap dispatch"
                .to_owned()
                .into());
        }
        if let Some(reporter) = &self.progress {
            reporter.emit(
                "payloadTransfer",
                "started",
                serde_json::json!({
                    "operationId": &bootstrap_id,
                    "relativePath": "copy-commit",
                    "bytesSent": 0,
                    "totalBytes": helper_payload_bytes,
                }),
            );
        }
        let mut bootstrap_progress = payload_progress_callback(
            self.progress.clone(),
            bootstrap_id.clone(),
            "copy-commit".to_owned(),
            helper_payload_bytes,
        );
        // Keep the durable phase adjacent to the first remote request, after local preflight.
        append_rom_phase(
            safety,
            obligation,
            RomPhase::BootstrapStarted,
            &serde_json::json!({
                "helperSha256": &helper_digest,
                "remoteRoot": &remote_root,
                "transportId": self.snapshot.transport_id,
            }),
        )?;
        let bootstrap = self
            .server
            .shell_v2_authorized_with_payload_cancellable_and_progress(
                self.snapshot.transport_id,
                &bootstrap_command,
                &bootstrap_id,
                &bootstrap_authority,
                1024,
                1024,
                &mut helper_payload,
                helper_payload_bytes,
                cancellation,
                &mut bootstrap_progress,
            )
            .map_err(RomExecutionFailure::bootstrap)?;
        if bootstrap.exit_code != 0 || !bootstrap.stderr.is_empty() {
            return Err(format_remote_command_failure(
                "Android helper bootstrap failed",
                bootstrap.exit_code,
                &bootstrap.stderr,
            )
            .into());
        }
        let remote_root_identity = parse_bootstrap_ack(&bootstrap.stdout, &bootstrap_id)?;
        if let Some(reporter) = &self.progress {
            reporter.emit(
                "payloadTransfer",
                "verified",
                serde_json::json!({
                    "operationId": &bootstrap_id,
                    "relativePath": "copy-commit",
                    "bytesSent": helper_payload_bytes,
                    "totalBytes": helper_payload_bytes,
                }),
            );
        }
        append_rom_phase(
            safety,
            obligation,
            RomPhase::HelperReady,
            &serde_json::json!({
                "helperSha256": &helper_digest,
                "remoteRootIdentity": &remote_root_identity,
                "stdoutSha256": hex::encode(Sha256::digest(&bootstrap.stdout)),
            }),
        )?;

        self.revalidate_cancellable(Some(cancellation))?;
        append_rom_phase(
            safety,
            obligation,
            RomPhase::TransactionStarted,
            &serde_json::json!({
                "operationId": operation_id,
                "sourceManifestSha256": self.snapshot.source_manifest_digest,
            }),
        )?;

        let mut helper_terminals = Vec::new();
        let mut completed_invocations = vec![bootstrap_id.clone()];
        for (index, (source, destination)) in self
            .snapshot
            .source_entries
            .iter()
            .zip(&self.snapshot.destination_entries)
            .enumerate()
        {
            if cancellation.is_requested() {
                return Err("ROM mutation was cancelled before the next file dispatch"
                    .to_owned()
                    .into());
            }
            if source.kind != CopyEntryKind::File {
                continue;
            }
            let expected_digest = source
                .sha256
                .as_deref()
                .ok_or_else(|| "reviewed ROM file has no content digest".to_owned())?;
            let expected_length = source
                .length
                .ok_or_else(|| "reviewed ROM file has no content length".to_owned())?;
            let expected_precondition = destination_precondition(&destination.state)?;
            let helper_operation_id = format!("{operation_id}-f{index:06}");
            let command = helper_publish_stream_command(
                &helper_path,
                &self.snapshot.selected_root,
                &self.snapshot.selected_root_identity,
                &stage_root,
                &recovery_relative,
                operation_id,
                &destination.relative_path,
                &expected_precondition,
                expected_digest,
                &helper_operation_id,
                expected_length,
            );
            let journaled_command = journaled_mutation_command(
                &command,
                operation_id,
                writer_owner_id(&self.snapshot),
                &helper_operation_id,
                "publish-file",
                &transaction_digest,
            )?;
            let (command, authority) = mutation_service_command(
                &journaled_command,
                &helper_operation_id,
                &self.snapshot.device_facts,
                abi,
                Some((&helper_path, &helper_digest)),
            )?;
            let source_tree = self
                .source
                .as_ref()
                .ok_or_else(|| "ROM recovery effect cannot dispatch source files".to_owned())?;
            let mut source_file = source_tree.open_file(&source.relative_path)?;
            if let Some(reporter) = &self.progress {
                reporter.emit(
                    "payloadTransfer",
                    "started",
                    serde_json::json!({
                        "operationId": &helper_operation_id,
                        "relativePath": &source.relative_path,
                        "bytesSent": 0,
                        "totalBytes": expected_length,
                    }),
                );
            }
            let mut file_progress = payload_progress_callback(
                self.progress.clone(),
                helper_operation_id.clone(),
                source.relative_path.clone(),
                expected_length,
            );
            let output = self
                .server
                .shell_v2_authorized_with_payload_cancellable_and_progress(
                    self.snapshot.transport_id,
                    &command,
                    &helper_operation_id,
                    &authority,
                    2048,
                    1024,
                    &mut source_file,
                    expected_length,
                    cancellation,
                    &mut file_progress,
                )
                .map_err(|error| format!("ROM file helper failed: {error}; command={command:?}"))?;
            let expected_output = format!(
                "READY {helper_operation_id}\nAPPLIED {expected_digest} {expected_length}\n"
            );
            if output.exit_code != 0
                || !output.stderr.is_empty()
                || output.stdout != expected_output.as_bytes()
            {
                return Err(format!(
                    "ROM helper did not acknowledge the reviewed file {}; exit_code={}; stdout={:?}; stderr={:?}; command={command:?}",
                    source.relative_path,
                    output.exit_code,
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                )
                .into());
            }
            if let Some(reporter) = &self.progress {
                reporter.emit(
                    "payloadTransfer",
                    "verified",
                    serde_json::json!({
                        "operationId": &helper_operation_id,
                        "relativePath": &source.relative_path,
                        "bytesSent": expected_length,
                        "totalBytes": expected_length,
                    }),
                );
            }
            completed_invocations.push(helper_operation_id.clone());
            helper_terminals.push(serde_json::json!({
                "operationId": helper_operation_id,
                "path": destination.relative_path,
                "sha256": expected_digest,
                "length": expected_length,
                "stdoutSha256": hex::encode(Sha256::digest(&output.stdout)),
            }));
        }

        let directories = ordered_directory_entries(
            &self.snapshot.source_entries,
            &self.snapshot.destination_entries,
        );
        let transport = SelectedTransport {
            serial: self.snapshot.serial.clone(),
            transport_id: self.snapshot.transport_id,
        };
        for (index, (source, destination)) in directories.into_iter().enumerate() {
            if cancellation.is_requested() {
                return Err(
                    "ROM mutation was cancelled before the next directory dispatch"
                        .to_owned()
                        .into(),
                );
            }
            let file_descendant = self.snapshot.destination_entries.iter().any(|entry| {
                entry.kind == CopyEntryKind::File
                    && entry
                        .relative_path
                        .strip_prefix(&destination.relative_path)
                        .is_some_and(|suffix| suffix.starts_with('/'))
            });
            let current = inspect_destination_entry(
                &self.server,
                &transport,
                &self.snapshot.selected_root,
                &destination.relative_path,
            )?;
            match (&destination.state, current, file_descendant) {
                (
                    DestinationEntryState::Directory { identity },
                    DestinationEntryState::Directory { identity: current },
                    _,
                ) if identity == &current => continue,
                (DestinationEntryState::Absent, DestinationEntryState::Directory { .. }, true) => {
                    continue;
                }
                (DestinationEntryState::Absent, DestinationEntryState::Absent, false) => {}
                _ => {
                    return Err(format!(
                        "reviewed ROM directory changed: {}",
                        source.relative_path
                    )
                    .into());
                }
            }
            let helper_operation_id = format!("{operation_id}-d{index:06}");
            let command = helper_publish_directory_command(
                &helper_path,
                &self.snapshot.selected_root,
                &self.snapshot.selected_root_identity,
                &stage_root,
                &destination.relative_path,
                &helper_operation_id,
            );
            let journaled_command = journaled_mutation_command(
                &command,
                operation_id,
                writer_owner_id(&self.snapshot),
                &helper_operation_id,
                "publish-directory",
                &transaction_digest,
            )?;
            let (command, authority) = mutation_service_command(
                &journaled_command,
                &helper_operation_id,
                &self.snapshot.device_facts,
                abi,
                Some((&helper_path, &helper_digest)),
            )?;
            if cancellation.is_requested() {
                return Err("ROM mutation was cancelled before directory dispatch"
                    .to_owned()
                    .into());
            }
            let output = self
                .server
                .shell_v2_authorized_cancellable(
                    self.snapshot.transport_id,
                    &command,
                    &helper_operation_id,
                    &authority,
                    1024,
                    1024,
                    cancellation,
                )
                .map_err(|error| {
                    format!("ROM directory helper failed: {error}; command={command:?}")
                })?;
            let expected_output =
                format!("READY {helper_operation_id}\nDIRECTORY_CREATED {helper_operation_id}\n");
            if output.exit_code != 0
                || !output.stderr.is_empty()
                || output.stdout != expected_output.as_bytes()
            {
                return Err(format!(
                    "ROM helper did not acknowledge directory {}; exit_code={}; stdout={:?}; stderr={:?}; command={command:?}",
                    source.relative_path,
                    output.exit_code,
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                )
                .into());
            }
            completed_invocations.push(helper_operation_id.clone());
            helper_terminals.push(serde_json::json!({
                "operationId": helper_operation_id,
                "path": destination.relative_path,
                "kind": "directory",
                "stdoutSha256": hex::encode(Sha256::digest(&output.stdout)),
            }));
        }

        let payload_evidence = serde_json::json!({
            "helperTerminals": &helper_terminals,
            "sourceManifestSha256": self.snapshot.source_manifest_digest,
        });
        append_rom_phase(
            safety,
            obligation,
            RomPhase::PayloadApplied,
            &payload_evidence,
        )?;
        let readback = inspect_destination_manifest_cancellable(
            &self.server,
            &transport,
            &self.snapshot.selected_root,
            &self.snapshot.selected_root_identity,
            &self.snapshot.setup_location,
            Some(cancellation),
        )?;
        verify_destination_union_readback(
            &self.snapshot.destination_manifest,
            &self.snapshot.source_entries,
            &readback,
        )?;
        append_rom_phase(safety, obligation, RomPhase::DestinationVerified, &readback)?;
        if completed_invocations != planned_cleanup_invocations {
            return Err("ROM cleanup invocation set differs from its preflight"
                .to_owned()
                .into());
        }
        let cleanup_owner_record =
            writer_owner_record(operation_id, cleanup_owner_id, &transaction_digest);
        let cleanup_command = cleanup_command(
            &remote_root,
            &remote_root_identity,
            operation_id,
            &cleanup_id,
            &journal_root,
            ROM_WRITER_LOCK_PATH,
            cleanup_owner_id,
            &completed_invocations,
            &transaction_digest,
        );
        let (cleanup_command, cleanup_authority) = mutation_service_command(
            &cleanup_command,
            &cleanup_id,
            &self.snapshot.device_facts,
            abi,
            None,
        )?;
        if cancellation.is_requested() {
            return Err("ROM mutation was cancelled before cleanup dispatch"
                .to_owned()
                .into());
        }
        let cleanup = self
            .server
            .shell_v2_authorized_cancellable(
                self.snapshot.transport_id,
                &cleanup_command,
                &cleanup_id,
                &cleanup_authority,
                1024,
                1024,
                cancellation,
            )
            .map_err(|error| format!("ROM cleanup service failed: {error}"))?;
        let Some((cleanup_disposition, writer_lock_disposition)) = validate_cleanup_acknowledgment(
            cleanup.exit_code,
            &cleanup.stdout,
            &cleanup.stderr,
            operation_id,
            &cleanup_id,
            &cleanup_owner_record,
        ) else {
            #[cfg(test)]
            if std::env::var_os("EMUCHEF_TEST_TRACE_ROM_FAILURES").is_some() {
                eprintln!(
                    "ROM_CLEANUP_RESPONSE: exit={} stdout={:?} stderr={:?}",
                    cleanup.exit_code, cleanup.stdout, cleanup.stderr
                );
            }
            return Err("remote ROM cleanup did not prove a terminal journal state"
                .to_owned()
                .into());
        };
        append_rom_phase(
            safety,
            obligation,
            RomPhase::RemoteQuiescent,
            &serde_json::json!({
                    "operationId": operation_id,
                    "journalRoot": &journal_root,
                    "transportId": self.snapshot.transport_id,
                    "serverIdentitySha256": self.snapshot.server_identity_digest,
                    "helperTerminals": &helper_terminals,
                    "cleanupDisposition": cleanup_disposition,
            "recoveryArtifactCleanup": if helper_terminals.is_empty() {
                RemoteRecoveryArtifactCleanup::NotCreated
            } else {
                RemoteRecoveryArtifactCleanup::Pending
            },
            "recoveryDirectory": &self.snapshot.recovery_directory,
                    "writerLockDisposition": writer_lock_disposition,
                }),
        )?;
        if cleanup_disposition == RemoteArtifactCleanup::Cleaned {
            append_rom_phase(
                safety,
                obligation,
                RomPhase::RemoteArtifactsRemoved,
                &serde_json::json!({
                    "cleanupStdoutSha256": hex::encode(Sha256::digest(&cleanup.stdout)),
                    "remoteRoot": &remote_root,
                }),
            )?;
        }
        let evidence_digest = digest_json(&serde_json::json!({
            "helperSha256": helper_digest,
            "helperTerminals": helper_terminals,
            "destinationReadback": readback,
            "cleanupStdout": String::from_utf8_lossy(&cleanup.stdout),
            "reviewSnapshotSha256": digest_json(&self.snapshot)?,
        }))?;
        Ok(VerifiedRomTerminal::remote_quiescent(
            obligation.clone(),
            SettledOutcome::Applied,
            evidence_digest,
            cleanup_disposition,
            if helper_terminals.is_empty() {
                RemoteRecoveryArtifactCleanup::NotCreated
            } else {
                RemoteRecoveryArtifactCleanup::Pending
            },
            self.snapshot.recovery_directory.clone(),
            writer_lock_disposition,
        ))
    }

    /// Reconciles a stored operation from read-only device observations and durable Engine evidence.
    pub(super) fn reconcile(
        &self,
        stored_obligation: &OperationObligation,
        local_inspection: &Value,
        safety: &SafetyState,
        cancellation: &CancellationToken,
    ) -> Result<Value, String> {
        let operation_id = self.snapshot.operation_id.as_str();
        if stored_obligation.operation_id() != operation_id {
            return Err("stored ROM obligation does not match its recovery snapshot".to_owned());
        }
        let descriptor = stored_obligation
            .rom_descriptor()
            .ok_or_else(|| "stored operation is not a ROM obligation".to_owned())?;
        let evidence = descriptor
            .recovery_evidence()
            .cloned()
            .ok_or_else(|| "stored ROM obligation has no recovery evidence".to_owned())?;
        let recovery: RomRecoveryEvidence = serde_json::from_value(evidence.clone())
            .map_err(|error| format!("stored ROM recovery evidence is malformed: {error}"))?;
        if recovery.snapshot != self.snapshot
            || !is_sha256(&recovery.helper_sha256)
            || recovery.helper_abi.is_empty()
        {
            return Err("stored ROM recovery evidence is inconsistent".to_owned());
        }
        let expected_stable_identity = stable_target_identity_digest(
            &self.snapshot.device_facts,
            &self.snapshot.emulator_identity,
        )?;
        let expected_target_authority = target_authority_digest(&self.snapshot)?;
        if digest_json(&self.snapshot.source_entries)? != self.snapshot.source_manifest_digest
            || !descriptor.matches_recovery_snapshot(
                operation_id,
                operation_name(self.snapshot.operation),
                &self.snapshot.profile_id,
                &self.snapshot.source_root,
                &self.snapshot.source_manifest_digest,
                &self.snapshot.destination,
                &expected_target_authority,
                &expected_stable_identity,
                self.snapshot.transport_id,
            )
        {
            return Err("stored ROM recovery snapshot does not match its obligation".to_owned());
        }

        let mut report = serde_json::json!({
            "schemaVersion": 1,
            "operationId": operation_id,
            "deviceMutationPerformed": false,
            "reconciliationIdentityMatches": false,
            "stableDeviceIdentityMatches": false,
            "selectedRootIdentityMatches": false,
            "authorityChanged": false,
            "serverAuthorityChanged": null,
            "transportAuthorityChanged": null,
            "sourceManifestSha256": self.snapshot.source_manifest_digest,
            "localSafetyStateBefore": local_inspection,
            "settlementCompleted": false,
            "settlementOutcome": null,
            "settlementReason": null,
            "remoteJournalStatus": null,
            "remoteTransactionSha256": null,
            "remoteArtifactCleanup": null,
            "remoteWriterLockDisposition": null,
            "destinationMatchesSource": false,
            "destinationMatchesBaseline": false,
            "currentDestination": null,
        });

        if cancellation.is_requested() {
            report["settlementReason"] = serde_json::json!("reconciliation was cancelled");
            return Ok(report);
        }
        let transport = match self
            .server
            .select_transport_for_serial_cancellable(&self.snapshot.serial, cancellation)
        {
            Ok(transport) => transport,
            Err(_) => {
                report["settlementReason"] = serde_json::json!("reviewed device is unavailable");
                return Ok(report);
            }
        };
        let current_emulator_identity =
            match inspect_emulator_identity(&self.server, &transport, Some(cancellation)) {
                Ok(identity) => identity,
                Err(_) => {
                    report["settlementReason"] =
                        serde_json::json!("current emulator identity is unavailable");
                    return Ok(report);
                }
            };
        let current_facts = match inspect_device_with_emulator_identity_cancellable(
            &self.server,
            &transport,
            &current_emulator_identity,
            Some(cancellation),
        ) {
            Ok(facts) => facts,
            Err(_) => {
                report["settlementReason"] =
                    serde_json::json!("current device identity is unavailable");
                return Ok(report);
            }
        };
        let current_stable_identity =
            match stable_target_identity_digest(&current_facts, &current_emulator_identity) {
                Ok(identity) => identity,
                Err(_) => {
                    report["settlementReason"] =
                        serde_json::json!("current device identity is unavailable");
                    return Ok(report);
                }
            };
        let identity_matches = current_stable_identity == expected_stable_identity;
        let current_server_identity = self.server.identity_digest();
        let server_authority_changed =
            current_server_identity != self.snapshot.server_identity_digest;
        let transport_authority_changed = transport.transport_id != self.snapshot.transport_id;
        report["reconciliationIdentityMatches"] = serde_json::json!(identity_matches);
        report["stableDeviceIdentityMatches"] = serde_json::json!(identity_matches);
        report["serverAuthorityChanged"] = serde_json::json!(server_authority_changed);
        report["transportAuthorityChanged"] = serde_json::json!(transport_authority_changed);
        report["authorityChanged"] =
            serde_json::json!(server_authority_changed || transport_authority_changed);
        report["currentServerIdentitySha256"] = serde_json::json!(current_server_identity);
        report["currentTransportId"] = serde_json::json!(transport.transport_id);
        report["currentEmulatorIdentity"] =
            serde_json::to_value(&current_emulator_identity).unwrap_or(Value::Null);
        if !identity_matches {
            report["settlementReason"] =
                serde_json::json!("stable device identity does not match the admitted target");
            return Ok(report);
        }

        let current_root_identity = match inspect_selected_root_cancellable(
            &self.server,
            &transport,
            &self.snapshot.selected_root,
            Some(cancellation),
        ) {
            Ok(identity) => identity,
            Err(_) => {
                report["settlementReason"] =
                    serde_json::json!("selected storage root identity could not be verified");
                return Ok(report);
            }
        };
        let root_identity_matches = current_root_identity == self.snapshot.selected_root_identity;
        report["selectedRootIdentityMatches"] = serde_json::json!(root_identity_matches);
        report["currentSelectedRootIdentity"] = serde_json::json!(current_root_identity);
        if !root_identity_matches {
            report["settlementReason"] =
                serde_json::json!("selected storage root identity changed");
            return Ok(report);
        }

        let invocation_ids = recovery_invocation_ids(&self.snapshot)?;
        let transaction_digest = remote_transaction_record_digest(
            &self.snapshot,
            &recovery.helper_abi,
            &recovery.helper_sha256,
            &evidence,
        )?;
        let journal_root = format!("{ROM_JOURNAL_PARENT_PATH}/{operation_id}");
        let remote_root = format!("{ROM_REMOTE_ROOT_PREFIX}{operation_id}");
        let recovery_directory = if self.snapshot.recovery_directory.is_empty() {
            format!(
                "{}/.emuchef-rom-recovery/{operation_id}",
                self.snapshot.selected_root.trim_end_matches('/')
            )
        } else {
            self.snapshot.recovery_directory.clone()
        };
        let invocation_batches =
            reconciliation_status_invocation_batches(operation_id, &invocation_ids)?;
        let observe_remote_journal = |query_id: &str, batch: &[String]| -> Result<String, String> {
            let command = remote_journal_status_command(
                operation_id,
                writer_owner_id(&self.snapshot),
                query_id,
                &transaction_digest,
                &recovery.helper_sha256,
                &journal_root,
                &remote_root,
                &self.snapshot.selected_root,
                &self.snapshot.selected_root_identity,
                &recovery_directory,
                batch,
            )?;
            let (authorized_command, authority_frame) = read_only_service_command(
                &command,
                query_id,
                &current_facts,
                &recovery.helper_abi,
            )?;
            let output = self
                .server
                .shell_v2_authorized_cancellable(
                    transport.transport_id,
                    &authorized_command,
                    query_id,
                    &authority_frame,
                    MAX_REMOTE_JOURNAL_STATUS_PAGE_BYTES,
                    4096,
                    cancellation,
                )
                .map_err(|_| "remote transaction journal could not be observed".to_owned())?;
            if output.exit_code != 0 || !output.stderr.is_empty() {
                return Err(format_remote_command_failure(
                    "remote transaction journal observation failed",
                    output.exit_code,
                    &output.stderr,
                ));
            }
            String::from_utf8(output.stdout)
                .map_err(|_| "remote transaction journal response was not valid text".to_owned())
        };
        let unquiescent_status = std::cell::RefCell::new(None);
        let collect_remote_journal_status = || -> Result<RemoteJournalStatusPages, String> {
            let mut stable_observation = None;
            let mut stable_journal_record: Option<String> = None;
            let mut recovery_evidence = BTreeMap::new();
            let mut status_pages = Vec::with_capacity(invocation_batches.len());

            for batch in &invocation_batches {
                if cancellation.is_requested() {
                    return Err("reconciliation was cancelled".to_owned());
                }
                let query_id = next_operation_id()?;
                let status = observe_remote_journal(&query_id, batch)?;
                let observation = match parse_remote_journal_status(
                    &status,
                    &query_id,
                    operation_id,
                    writer_owner_id(&self.snapshot),
                    &transaction_digest,
                ) {
                    Ok(Some(observation)) => observation,
                    Ok(None) => {
                        // Keep the observed status for diagnosis; it cannot authorize
                        // settlement without quiescence evidence.
                        unquiescent_status.replace(Some(status));
                        return Err(
                            "remote journal does not prove quiescence or an active writer remains"
                                .to_owned(),
                        );
                    }
                    Err(reason) => {
                        unquiescent_status.replace(Some(status));
                        return Err(format!("remote journal status is malformed: {reason}"));
                    }
                };
                // A statusless file record is usable only after this journal page proves
                // the writer is quiescent. Destination and recovery identities are then
                // checked independently before settlement.
                let allow_statusless_recovery = true;
                let journal_record = remote_journal_record_line(&status)
                    .ok_or_else(|| "remote journal status record is malformed".to_owned())?
                    .to_owned();
                if stable_observation
                    .as_ref()
                    .is_some_and(|current| current != &observation)
                    || stable_journal_record
                        .as_ref()
                        .is_some_and(|current| current != &journal_record)
                {
                    return Err(
                        "remote writer or journal state changed while reading status pages"
                            .to_owned(),
                    );
                }
                stable_observation.get_or_insert(observation);
                stable_journal_record.get_or_insert(journal_record);

                let page_evidence = parse_remote_publish_evidence_with_status_policy(
                    &status,
                    operation_id,
                    allow_statusless_recovery,
                )?;
                for (invocation_id, evidence) in page_evidence {
                    if recovery_evidence.insert(invocation_id, evidence).is_some() {
                        return Err(
                            "remote recovery evidence was duplicated across pages".to_owned()
                        );
                    }
                }
                status_pages.push(status.trim_end().to_owned());
            }

            Ok(RemoteJournalStatusPages {
                observation: stable_observation
                    .ok_or_else(|| "remote journal status pages are empty".to_owned())?,
                journal_record: stable_journal_record
                    .ok_or_else(|| "remote journal status record is missing".to_owned())?,
                recovery_evidence,
                status_text: status_pages.join("\n"),
            })
        };

        if cancellation.is_requested() {
            report["settlementReason"] = serde_json::json!("reconciliation was cancelled");
            return Ok(report);
        }
        let first_pages = match collect_remote_journal_status() {
            Ok(pages) => pages,
            Err(reason) => {
                if let Some(status) = unquiescent_status.borrow_mut().take() {
                    report["remoteJournalStatus"] = serde_json::json!(status.trim());
                }
                report["settlementReason"] = serde_json::json!(reason);
                return Ok(report);
            }
        };
        let first_status = first_pages.status_text;
        report["remoteJournalStatus"] = serde_json::json!(first_status.trim());
        report["remoteTransactionSha256"] = serde_json::json!(transaction_digest);
        let first_observation = first_pages.observation;
        let first_journal_record = first_pages.journal_record;
        let first_recovery_evidence = first_pages.recovery_evidence;
        let cleanup_name = match first_observation.artifact_cleanup {
            RemoteArtifactCleanup::NotCreated => "not_created",
            RemoteArtifactCleanup::Cleaned => "cleaned",
            RemoteArtifactCleanup::Pending => "pending",
        };
        let recovery_cleanup_name = match first_observation.recovery_artifact_cleanup {
            RemoteRecoveryArtifactCleanup::NotCreated => "not_created",
            RemoteRecoveryArtifactCleanup::Pending => "pending",
        };
        report["remoteRecoveryArtifactCleanup"] =
            serde_json::json!(first_observation.recovery_artifact_cleanup);
        report["recoveryDirectory"] = serde_json::json!(&recovery_directory);
        let lock_name = match first_observation.writer_lock_disposition {
            RemoteWriterLockDisposition::Released => "released",
            RemoteWriterLockDisposition::Retained => "retained",
            RemoteWriterLockDisposition::NotCreated
                if first_observation.artifact_cleanup == RemoteArtifactCleanup::NotCreated =>
            {
                "not_created"
            }
            RemoteWriterLockDisposition::NotCreated => {
                report["settlementReason"] =
                    serde_json::json!("remote journal has no writer-lock disposition");
                return Ok(report);
            }
        };
        report["remoteArtifactCleanup"] = serde_json::json!(cleanup_name);
        report["remoteWriterLockDisposition"] = serde_json::json!(lock_name);

        let readback = match inspect_destination_manifest_cancellable(
            &self.server,
            &transport,
            &self.snapshot.selected_root,
            &self.snapshot.selected_root_identity,
            &self.snapshot.setup_location,
            Some(cancellation),
        ) {
            Ok(entries) => entries,
            Err(_) => {
                report["settlementReason"] =
                    serde_json::json!("destination state could not be verified");
                return Ok(report);
            }
        };
        let emulator_identity_after_readback =
            match inspect_emulator_identity(&self.server, &transport, Some(cancellation)) {
                Ok(identity) => identity,
                Err(_) => {
                    report["settlementReason"] = serde_json::json!(
                        "emulator identity could not be rechecked after destination inspection"
                    );
                    return Ok(report);
                }
            };
        let facts_after_readback = match inspect_device_with_emulator_identity_cancellable(
            &self.server,
            &transport,
            &emulator_identity_after_readback,
            Some(cancellation),
        ) {
            Ok(facts) => facts,
            Err(_) => {
                report["settlementReason"] = serde_json::json!(
                    "device identity could not be rechecked after destination inspection"
                );
                return Ok(report);
            }
        };
        let identity_after_readback = match stable_target_identity_digest(
            &facts_after_readback,
            &emulator_identity_after_readback,
        ) {
            Ok(identity) => identity,
            Err(_) => {
                report["settlementReason"] =
                    serde_json::json!("device identity changed during reconciliation");
                return Ok(report);
            }
        };
        if identity_after_readback != expected_stable_identity {
            report["settlementReason"] =
                serde_json::json!("device identity changed during reconciliation");
            return Ok(report);
        }
        let root_after_readback = match inspect_selected_root_cancellable(
            &self.server,
            &transport,
            &self.snapshot.selected_root,
            Some(cancellation),
        ) {
            Ok(identity) => identity,
            Err(_) => {
                report["settlementReason"] = serde_json::json!(
                    "selected storage root could not be rechecked after destination inspection"
                );
                return Ok(report);
            }
        };
        if root_after_readback != self.snapshot.selected_root_identity {
            report["settlementReason"] =
                serde_json::json!("selected storage root changed during reconciliation");
            return Ok(report);
        }

        if cancellation.is_requested() {
            report["settlementReason"] = serde_json::json!("reconciliation was cancelled");
            return Ok(report);
        }
        let second_pages = match collect_remote_journal_status() {
            Ok(pages) => pages,
            Err(reason) => {
                if let Some(status) = unquiescent_status.borrow_mut().take() {
                    report["remoteJournalStatusAfterReadback"] = serde_json::json!(status.trim());
                }
                report["settlementReason"] = serde_json::json!(reason);
                return Ok(report);
            }
        };
        let second_status = second_pages.status_text;
        report["remoteJournalStatusAfterReadback"] = serde_json::json!(second_status.trim());
        if second_pages.observation != first_observation
            || second_pages.journal_record != first_journal_record
            || second_pages.recovery_evidence != first_recovery_evidence
        {
            report["settlementReason"] = serde_json::json!(
                "remote journal or writer-lock disposition changed during reconciliation"
            );
            return Ok(report);
        }

        let recovered_original_paths = match verified_recovery_original_paths(
            &self.snapshot,
            &first_recovery_evidence,
            &readback,
            true,
        ) {
            Ok(paths) => paths,
            Err(reason) => {
                report["settlementReason"] = serde_json::json!(reason);
                return Ok(report);
            }
        };
        let ReconciliationDestinationVerification {
            destination_matches_source,
            destination_matches_baseline,
            destination_matches_partial_union,
            retained_probe_paths,
        } = match verify_reconciliation_destination_readback(
            &self.snapshot.setup_location.relative_path,
            &self.snapshot.destination_manifest,
            &self.snapshot.source_entries,
            &first_recovery_evidence,
            &recovered_original_paths,
            &readback,
        ) {
            Ok(result) => result,
            Err(reason) => {
                report["settlementReason"] = serde_json::json!(reason);
                return Ok(report);
            }
        };
        report["destinationMatchesSource"] = serde_json::json!(destination_matches_source);
        report["destinationMatchesBaseline"] = serde_json::json!(destination_matches_baseline);
        report["destinationMatchesPartialUnion"] =
            serde_json::json!(destination_matches_partial_union);
        report["verifiedRecoveryOriginalPaths"] = serde_json::json!(recovered_original_paths);
        report["retainedRenameProbeDestinationArtifacts"] = serde_json::json!(retained_probe_paths);
        let rename_probe_recovery = first_recovery_evidence
            .iter()
            .filter_map(|(invocation_id, evidence)| {
                let status = evidence.status.as_ref()?;
                (status.phase == "probe_pending").then(|| {
                    serde_json::json!({
                        "invocationId": invocation_id,
                        "exchangeTarget": remote_recovery_file_report(
                            evidence.probe_exchange_target.as_ref()
                        ),
                        "noReplaceTarget": remote_recovery_file_report(
                            evidence.probe_noreplace_target.as_ref()
                        ),
                    })
                })
            })
            .collect::<Vec<_>>();
        let probe_recovery_retained = rename_probe_recovery.iter().any(|record| {
            ["exchangeTarget", "noReplaceTarget"]
                .iter()
                .any(|field| record[*field]["state"] == "present")
        });
        let probe_destination_retained = !report["retainedRenameProbeDestinationArtifacts"]
            .as_array()
            .is_some_and(Vec::is_empty);
        report["renameProbeRecoveryEntries"] = serde_json::json!(rename_probe_recovery);
        report["renameProbeCleanupDisposition"] =
            serde_json::json!(if probe_recovery_retained || probe_destination_retained {
                "pending"
            } else {
                "no retained artifacts"
            });
        let destination_manifest = serde_json::to_value(&readback)
            .map_err(|error| format!("cannot encode current ROM destination: {error}"))?;
        report["currentDestination"] = destination_manifest.clone();
        let Some(outcome) = reconciled_outcome(
            first_observation.artifact_cleanup,
            destination_matches_source,
            destination_matches_baseline,
            destination_matches_partial_union,
        ) else {
            let reason = if first_observation.artifact_cleanup == RemoteArtifactCleanup::NotCreated
            {
                "destination differs from the admitted baseline before helper publication"
            } else {
                "destination is not an exact reviewed baseline, result, or partial Copy state"
            };
            report["settlementReason"] = serde_json::json!(reason);
            return Ok(report);
        };
        let outcome_name = match outcome {
            SettledOutcome::Applied => "applied",
            SettledOutcome::NoChange => "no_change",
            SettledOutcome::Failed => "failed",
        };
        // Hash JOURNAL records instead of READY IDs; current ADB authority stays in the report.
        let evidence_digest = reconciliation_evidence_digest(&ReconciliationEvidence {
            stable_device_identity: &current_stable_identity,
            selected_root_identity: &current_root_identity,
            transaction_digest: &transaction_digest,
            first_status: &first_status,
            second_status: &second_status,
            destination_manifest: &destination_manifest,
            outcome: outcome_name,
            cleanup_name,
            recovery_cleanup_name,
            recovery_directory: &recovery_directory,
            lock_name,
        })?;

        let phase_before_reconciliation = safety
            .last_rom_phase(operation_id)
            .map_err(|error| format!("cannot read ROM phase journal: {error}"))?;
        if first_observation.artifact_cleanup == RemoteArtifactCleanup::NotCreated
            && first_observation.writer_lock_disposition == RemoteWriterLockDisposition::NotCreated
            && !safety
                .is_bootstrap_quiescence_chain(operation_id)
                .map_err(|error| {
                    format!("cannot validate bootstrap reconciliation history: {error}")
                })?
        {
            report["settlementReason"] =
                serde_json::json!("remote state is absent outside the admitted bootstrap phase");
            return Ok(report);
        }
        if phase_before_reconciliation == Some(RomPhase::RemoteArtifactsRemoved)
            && first_observation.artifact_cleanup == RemoteArtifactCleanup::Pending
        {
            report["settlementReason"] =
                serde_json::json!("local cleanup evidence conflicts with remote journal");
            return Ok(report);
        }
        if outcome == SettledOutcome::Applied {
            append_reconciled_destination_verification(
                safety,
                stored_obligation,
                phase_before_reconciliation,
                &evidence_digest,
            )?;
        }

        let phase_after_readback = safety
            .last_rom_phase(operation_id)
            .map_err(|error| format!("cannot read ROM phase journal: {error}"))?;
        if outcome == SettledOutcome::Applied
            && phase_after_readback != Some(RomPhase::DestinationVerified)
        {
            return Err("reconciled ROM destination verification was not recorded".to_owned());
        }
        match phase_after_readback {
            Some(RomPhase::RemoteArtifactsRemoved)
                if first_observation.artifact_cleanup == RemoteArtifactCleanup::Pending =>
            {
                report["settlementReason"] =
                    serde_json::json!("local cleanup evidence conflicts with the remote journal");
                return Ok(report);
            }
            Some(RomPhase::RemoteArtifactsRemoved) => {}
            Some(RomPhase::RemoteQuiescent) => {
                if first_observation.artifact_cleanup == RemoteArtifactCleanup::Cleaned {
                    safety
                        .append_rom_phase(
                            stored_obligation,
                            RomPhase::RemoteArtifactsRemoved,
                            evidence_digest.clone(),
                        )
                        .map_err(|error| format!("cannot record ROM cleanup evidence: {error}"))?;
                } else if first_observation.artifact_cleanup == RemoteArtifactCleanup::NotCreated
                    && first_observation.writer_lock_disposition
                        == RemoteWriterLockDisposition::NotCreated
                {
                    safety
                        .append_rom_phase(
                            stored_obligation,
                            RomPhase::RemoteQuiescent,
                            evidence_digest.clone(),
                        )
                        .map_err(|error| {
                            format!("cannot refresh ROM quiescence evidence: {error}")
                        })?;
                }
            }
            _ => {
                safety
                    .append_rom_phase(
                        stored_obligation,
                        RomPhase::RemoteQuiescent,
                        evidence_digest.clone(),
                    )
                    .map_err(|error| format!("cannot record ROM quiescence evidence: {error}"))?;
                if first_observation.artifact_cleanup == RemoteArtifactCleanup::Cleaned {
                    safety
                        .append_rom_phase(
                            stored_obligation,
                            RomPhase::RemoteArtifactsRemoved,
                            evidence_digest.clone(),
                        )
                        .map_err(|error| format!("cannot record ROM cleanup evidence: {error}"))?;
                }
            }
        }

        safety
            .settle_rom_verified(
                VerifiedRomTerminal::remote_journal_reconciliation_with_recovery(
                    stored_obligation.clone(),
                    outcome,
                    evidence_digest,
                    first_observation.artifact_cleanup,
                    first_observation.recovery_artifact_cleanup,
                    Some(self.snapshot.recovery_directory.clone()),
                    first_observation.writer_lock_disposition,
                ),
            )
            .map_err(|error| format!("cannot settle reconciled ROM operation: {error}"))?;
        report["settlementCompleted"] = serde_json::json!(true);
        report["settlementOutcome"] = serde_json::json!(outcome_name);
        report["localSafetyStateAfter"] = serde_json::to_value(
            safety
                .inspect_rom_operation(operation_id)
                .map_err(|error| format!("cannot inspect settled ROM operation: {error}"))?,
        )
        .map_err(|error| format!("cannot encode settled ROM state: {error}"))?;

        Ok(report)
    }

    pub(super) fn not_dispatched(
        self,
        obligation: &OperationObligation,
    ) -> (ExecutionResult, Option<CompletionEvidence>, Option<String>) {
        self.not_dispatched_with_reason(obligation, "Engine cancellation before ROM dispatch")
    }

    /// Builds terminal evidence for an execution that stopped before remote dispatch.
    fn not_dispatched_with_reason(
        self,
        obligation: &OperationObligation,
        reason: impl Into<String>,
    ) -> (ExecutionResult, Option<CompletionEvidence>, Option<String>) {
        let reason = reason.into();
        (
            ExecutionResult::NotDispatched,
            Some(CompletionEvidence::Rom(Box::new(
                VerifiedRomTerminal::not_dispatched(obligation.clone(), reason.clone()),
            ))),
            Some(reason),
        )
    }

    fn revalidate(&self) -> Result<(), String> {
        self.revalidate_cancellable(None)
    }

    fn revalidate_cancellable(
        &self,
        cancellation: Option<&CancellationToken>,
    ) -> Result<(), String> {
        self.source
            .as_ref()
            .ok_or_else(|| "reviewed ROM source tree is unavailable".to_owned())?
            .revalidate()?;
        let transport = match cancellation {
            Some(cancellation) => self
                .server
                .select_transport_for_serial_cancellable(&self.request.serial, cancellation),
            None => self
                .server
                .select_transport_for_serial(&self.request.serial),
        }
        .map_err(|error| format!("selected transport could not be revalidated: {error}"))?;
        if transport.transport_id != self.snapshot.transport_id {
            return Err("selected ADB transport changed after review".to_owned());
        }
        let volumes = inspect_device_volumes_cancellable(&self.server, &transport, cancellation)?;
        let expected_volume_identity = (!self.snapshot.selected_volume_identity_token.is_empty())
            .then_some(self.snapshot.selected_volume_identity_token.as_str());
        let expected_volume_continuity =
            (!self.snapshot.selected_volume_continuity_token.is_empty())
                .then_some(self.snapshot.selected_volume_continuity_token.as_str());
        let selected_volume = resolve_setup_location_volume(
            &self.request.setup_location,
            &volumes,
            expected_volume_identity,
            expected_volume_continuity,
        )?;
        if selected_volume.mount_root.as_deref() != Some(self.snapshot.selected_root.as_str()) {
            return Err("selected Setup Location mount root changed after review".to_owned());
        }
        let emulator_identity = inspect_emulator_identity(&self.server, &transport, cancellation)?;
        if emulator_identity != self.snapshot.emulator_identity {
            return Err("selected AVD identity changed after review".to_owned());
        }
        let device_facts = inspect_device_with_emulator_identity_cancellable(
            &self.server,
            &transport,
            &emulator_identity,
            cancellation,
        )?;
        let profile_name = require_profile_match(&self.request.profile_id, &device_facts)?;
        let destination =
            resolve_destination(&self.snapshot.selected_root, &self.request.setup_location)?;
        let recovery_directory = reviewed_recovery_directory(
            &self.snapshot.selected_root,
            &destination,
            &self.snapshot.operation_id,
        )?;
        let selected_root_identity = inspect_selected_root_cancellable(
            &self.server,
            &transport,
            &self.snapshot.selected_root,
            cancellation,
        )?;
        let source = self
            .source
            .as_ref()
            .ok_or_else(|| "ROM execution requires the reviewed source tree".to_owned())?;
        let source_entries = collect_source_entries(source)?;
        let source_bytes = total_source_bytes(&source_entries)?;
        let source_manifest_digest = digest_json(&source_entries)?;
        let destination_manifest = inspect_destination_manifest_cancellable(
            &self.server,
            &transport,
            &self.snapshot.selected_root,
            &selected_root_identity,
            &self.request.setup_location,
            cancellation,
        )?;
        let destination_entries = inspect_destination_entries(
            &self.request.setup_location,
            &source_entries,
            &destination_manifest,
        )?;
        validate_destination_filesystem_context(
            &selected_root_identity,
            &source_entries,
            &destination_manifest,
        )?;
        let current = ReviewSnapshot {
            operation_id: self.snapshot.operation_id.clone(),
            writer_owner_id: self.snapshot.writer_owner_id.clone(),
            operation: self.request.operation,
            source_root: source.root().to_string_lossy().into_owned(),
            source_manifest_digest,
            source_entries,
            source_bytes,
            profile_id: self.request.profile_id.clone(),
            profile_name,
            serial: transport.serial,
            transport_id: transport.transport_id,
            device_facts,
            emulator_identity,
            server_identity_digest: self.server.identity_digest(),
            adb_executable_path: self.snapshot.adb_executable_path.clone(),
            selected_volume_identity_token: self.snapshot.selected_volume_identity_token.clone(),
            selected_volume_continuity_token: self
                .snapshot
                .selected_volume_continuity_token
                .clone(),
            selected_root: self.snapshot.selected_root.clone(),
            selected_root_identity,
            recovery_directory,
            setup_location: self.request.setup_location.clone(),
            destination,
            destination_entries,
            destination_manifest,
        };
        if current != self.snapshot {
            return Err(
                "reviewed ROM source, destination, Profile, device, or ADB server changed"
                    .to_owned(),
            );
        }
        Ok(())
    }
}

#[cfg(test)]
fn trace_rom_execution_failure(failure: &str) {
    if std::env::var_os("EMUCHEF_TEST_TRACE_ROM_FAILURES").is_some() {
        eprintln!("ROM_EXEC_FAILURE: {failure}");
    }
}

#[cfg(any(
    all(feature = "real-execution", feature = "android-copy-commit-helper"),
    restricted_execution_copy_commit_helper
))]
fn embedded_android_helper(abi: &str) -> Result<&'static [u8], String> {
    crate::qualification_build::verified_android_helper(abi)
        .filter(|bytes| !bytes.is_empty())
        .ok_or_else(|| "the build has no verified Android helper for the selected ABI".to_owned())
}

#[cfg(not(any(
    all(feature = "real-execution", feature = "android-copy-commit-helper"),
    restricted_execution_copy_commit_helper
)))]
fn embedded_android_helper(_abi: &str) -> Result<&'static [u8], String> {
    Err("the build does not embed a verified Android mutation helper".to_owned())
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn bootstrap_command(
    remote_root: &str,
    helper_path: &str,
    stage_root: &str,
    writer_lock: &str,
    owner_id: &str,
    journal_root: &str,
    top_operation_id: &str,
    operation_id: &str,
    transaction_record: &str,
    helper_digest: &str,
    abi: &str,
) -> String {
    bootstrap_command_with_proof(
        remote_root,
        helper_path,
        stage_root,
        writer_lock,
        owner_id,
        journal_root,
        top_operation_id,
        operation_id,
        transaction_record,
        helper_digest,
        abi,
        None,
    )
}

/// Builds the helper bootstrap command from its operation, journal, owner, and proof values.
#[allow(clippy::too_many_arguments)]
fn bootstrap_command_with_proof(
    remote_root: &str,
    helper_path: &str,
    stage_root: &str,
    writer_lock: &str,
    owner_id: &str,
    journal_root: &str,
    top_operation_id: &str,
    operation_id: &str,
    transaction_record: &str,
    helper_digest: &str,
    abi: &str,
    settled_owner_proof: Option<&SettledRemoteOwnerProof>,
) -> String {
    let transaction_digest = transaction_record_digest(transaction_record);
    let lock_acquisition = writer_lock_takeover_script_with_proof(
        writer_lock,
        ROM_REMOTE_ROOT_PREFIX,
        ROM_JOURNAL_PARENT_PATH,
        top_operation_id,
        owner_id,
        &transaction_digest,
        settled_owner_proof,
    );
    let owner_dir = writer_owner_directory(writer_lock, owner_id);
    let owner_path = format!("{owner_dir}/owner.v1");
    let owner_temp = format!("{owner_path}.tmp");
    let owner_dir = shell_quote(&owner_dir);
    let owner_path = shell_quote(&owner_path);
    let owner_temp = shell_quote(&owner_temp);
    let owner_record = shell_quote(&writer_owner_record(
        top_operation_id,
        owner_id,
        &transaction_digest,
    ));
    let started_record = shell_quote(&invocation_started_record(
        top_operation_id,
        owner_id,
        &transaction_digest,
        operation_id,
        "bootstrap",
    ));
    let terminal_record = shell_quote(&invocation_terminal_record(
        top_operation_id,
        owner_id,
        &transaction_digest,
        operation_id,
    ));
    let remote_root = shell_quote(remote_root);
    let helper_path = shell_quote(helper_path);
    let stage_root = shell_quote(stage_root);
    let journal_root = shell_quote(journal_root);
    let transaction_record = shell_quote(transaction_record);
    let helper_digest = shell_quote(helper_digest);
    let abi = shell_quote(abi);
    format!(
        r#"printf 'READY {operation_id}\n'
IFS= read -r commit || exit 71
[ "$commit" = 'COMMIT {operation_id}' ] || exit 72
umask 077
: EMUCHEF_TRANSACTION_DIGEST {transaction_digest}
toybox mkdir -p {ROM_JOURNAL_PARENT_PATH} || exit 79
toybox mkdir {journal_root} || exit 80
printf '%s\n' {transaction_record} > {journal_root}/transaction.v1.tmp || exit 81
sync || exit 82
toybox mv {journal_root}/transaction.v1.tmp {journal_root}/transaction.v1 || exit 83
sync || exit 84
printf '%s\n' {started_record} > {journal_root}/invocation-{operation_id}.started.tmp || exit 85
sync || exit 86
toybox mv {journal_root}/invocation-{operation_id}.started.tmp {journal_root}/invocation-{operation_id}.started || exit 87
sync || exit 88
toybox mkdir {owner_dir} || exit 89
printf '%s\n' {owner_record} > {owner_temp} || exit 90
sync || exit 91
toybox mv {owner_temp} {owner_path} || exit 92
sync || exit 93
{lock_acquisition}
toybox mkdir {remote_root} || exit 94
toybox mkdir {stage_root} || exit 95
toybox cat > {helper_path} || exit 96
toybox chmod 700 {helper_path} || exit 97
test ! -L {helper_path} || exit 98
helper_digest=$(sha256sum {helper_path} | cut -d ' ' -f 1) || exit 99
test "$helper_digest" = {helper_digest} || exit 100
abi=$(getprop ro.product.cpu.abi) || exit 101
test "$abi" = {abi} || exit 102
identity=$(toybox stat -c '%d:%i' {remote_root}) || exit 103
printf '%s\n' {terminal_record} > {journal_root}/invocation-{operation_id}.terminal.tmp || exit 104
sync || exit 105
toybox mv {journal_root}/invocation-{operation_id}.terminal.tmp {journal_root}/invocation-{operation_id}.terminal || exit 106
sync || exit 107
printf 'BOOTSTRAP_OK {operation_id} %s\n' "$identity""#
    )
}

fn parse_bootstrap_ack(stdout: &[u8], operation_id: &str) -> Result<String, String> {
    let stdout = std::str::from_utf8(stdout)
        .map_err(|_| "Android helper bootstrap returned non-UTF-8 output".to_owned())?;
    let prefix = format!("READY {operation_id}\nBOOTSTRAP_OK {operation_id} ");
    let identity = stdout
        .strip_prefix(&prefix)
        .and_then(|value| value.strip_suffix('\n'))
        .ok_or_else(|| {
            "Android helper bootstrap returned a malformed acknowledgement".to_owned()
        })?;
    if !valid_filesystem_identity(identity) {
        return Err("Android helper bootstrap returned an invalid artifact identity".to_owned());
    }
    Ok(identity.to_owned())
}

#[allow(clippy::too_many_arguments)]
fn helper_publish_stream_command(
    helper_path: &str,
    selected_root: &str,
    selected_identity: &str,
    stage_root: &str,
    recovery_relative: &str,
    recovery_owner_id: &str,
    relative_path: &str,
    precondition: &str,
    source_digest: &str,
    operation_id: &str,
    source_length: u64,
) -> String {
    format!(
        "{} {} {} {} {} publish-stream {} {} {} {} {} {} {}",
        shell_quote(helper_path),
        shell_quote(selected_root),
        shell_quote(selected_root),
        shell_quote(selected_identity),
        shell_quote(stage_root),
        shell_quote(relative_path),
        shell_quote(precondition),
        source_digest,
        operation_id,
        source_length,
        shell_quote(recovery_relative),
        recovery_owner_id,
    )
}

fn helper_publish_directory_command(
    helper_path: &str,
    selected_root: &str,
    selected_identity: &str,
    stage_root: &str,
    relative_path: &str,
    operation_id: &str,
) -> String {
    format!(
        "{} {} {} {} {} publish-directory {} absent {}",
        shell_quote(helper_path),
        shell_quote(selected_root),
        shell_quote(selected_root),
        shell_quote(selected_identity),
        shell_quote(stage_root),
        shell_quote(relative_path),
        operation_id,
    )
}

/// Plans each remote mutation invocation under the reviewed destination root.
fn planned_cleanup_invocations(
    operation_id: &str,
    destination_root_relative_path: &str,
    source_entries: &[ReviewedSourceEntry],
    destination_entries: &[ReviewedDestinationEntry],
) -> Result<Vec<String>, String> {
    if !valid_operation_id(operation_id)
        || source_entries.len() != destination_entries.len()
        || source_entries
            .iter()
            .zip(destination_entries)
            .any(|(source, destination)| {
                destination.relative_path
                    != format!("{destination_root_relative_path}/{}", source.relative_path)
                    || source.kind != destination.kind
            })
    {
        return Err("ROM cleanup preflight received inconsistent reviewed entries".to_owned());
    }

    let mut invocation_ids = vec![format!("{operation_id}-bootstrap")];
    for (index, source) in source_entries.iter().enumerate() {
        if source.kind == CopyEntryKind::File {
            invocation_ids.push(format!("{operation_id}-f{index:06}"));
        }
    }
    let directories = ordered_directory_entries(source_entries, destination_entries);
    for (index, (_, destination)) in directories.into_iter().enumerate() {
        let file_descendant = destination_entries.iter().any(|entry| {
            entry.kind == CopyEntryKind::File
                && entry
                    .relative_path
                    .strip_prefix(&destination.relative_path)
                    .is_some_and(|suffix| suffix.starts_with('/'))
        });
        if matches!(destination.state, DestinationEntryState::Absent) && !file_descendant {
            invocation_ids.push(format!("{operation_id}-d{index:06}"));
        }
    }

    if invocation_ids
        .iter()
        .any(|invocation_id| invocation_phase(operation_id, invocation_id).is_none())
    {
        return Err("ROM operation exceeds the bounded invocation identifier range".to_owned());
    }
    Ok(invocation_ids)
}

fn preflight_cleanup_service_command(
    command: &str,
    cleanup_id: &str,
    device_facts: &DetectedDeviceFacts,
    abi: &str,
) -> Result<(), String> {
    let (encoded, _) = mutation_service_command(command, cleanup_id, device_facts, abi, None)?;
    if encoded
        .len()
        .saturating_add(CLEANUP_SERVICE_FRAME_HEADROOM_BYTES)
        > super::adb_protocol::MAX_ADB_SHELL_COMMAND_BYTES
    {
        return Err(
            "ROM cleanup service command leaves insufficient ADB frame headroom".to_owned(),
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cleanup_command(
    remote_root: &str,
    expected_identity: &str,
    operation_id: &str,
    cleanup_id: &str,
    journal_root: &str,
    writer_lock: &str,
    owner_id: &str,
    completed_invocations: &[String],
    transaction_digest: &str,
) -> String {
    let cleanup_started_record = shell_quote(&invocation_started_record(
        operation_id,
        owner_id,
        transaction_digest,
        cleanup_id,
        "cleanup",
    ));
    let cleanup_started_path =
        shell_quote(&format!("{journal_root}/invocation-{cleanup_id}.started"));
    let cleanup_started_temp = shell_quote(&format!(
        "{journal_root}/invocation-{cleanup_id}.started.tmp"
    ));
    let cleanup_terminal_path =
        shell_quote(&format!("{journal_root}/invocation-{cleanup_id}.terminal"));
    let cleanup_terminal_temp = shell_quote(&format!(
        "{journal_root}/invocation-{cleanup_id}.terminal.tmp"
    ));
    let cleanup_record = shell_quote(&format!(
        "CLEANUP_STARTED {operation_id} {owner_id} {transaction_digest}"
    ));
    let cleanup_record_path = shell_quote(&format!("{journal_root}/cleanup.started"));
    let cleanup_record_temp = shell_quote(&format!("{journal_root}/cleanup.started.tmp"));
    let journal_terminal_path = shell_quote(&format!("{journal_root}/terminal.v1"));
    let journal_terminal_temp = shell_quote(&format!("{journal_root}/terminal.v1.tmp"));
    let owner_dir_path = format!("{writer_lock}/active");
    let owner_dir = shell_quote(&owner_dir_path);
    let owner_path = shell_quote(&format!("{owner_dir_path}/owner.v1"));
    let owner_record = shell_quote(&writer_owner_record(
        operation_id,
        owner_id,
        transaction_digest,
    ));
    let release_script =
        writer_lock_release_script(writer_lock, operation_id, owner_id, transaction_digest);
    let transaction_path = shell_quote(&format!("{journal_root}/transaction.v1"));
    let remote_root = shell_quote(remote_root);
    let journal_root = shell_quote(journal_root);
    let writer_lock = shell_quote(writer_lock);
    let transaction_digest_value = transaction_digest;
    let transaction_digest = shell_quote(transaction_digest_value);
    let operation = shell_quote(operation_id);
    let owner_identity = shell_quote(owner_id);
    let expected_identity = shell_quote(expected_identity);
    let completed_invocation_checks = if completed_invocations.is_empty() {
        "exit 70;".to_owned()
    } else if completed_invocations
        .iter()
        .all(|id| invocation_phase(operation_id, id).is_some())
    {
        let invocation_records = completed_invocations
            .iter()
            .map(|id| {
                let phase = invocation_phase(operation_id, id)
                    .expect("completed invocation phase was validated");
                shell_quote(&format!("{id}:{phase}"))
            })
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "for completed_invocation in {invocation_records}; do \
             invocation_id=${{completed_invocation%%:*}}; phase=${{completed_invocation#*:}}; \
             started={journal_root}/invocation-\"$invocation_id\".started; \
             terminal={journal_root}/invocation-\"$invocation_id\".terminal; \
             test -f \"$started\" && test ! -L \"$started\" || exit 70; \
             rom_record_matches \"$started\" \"DISPATCH $rom_operation_id $rom_owner_id $rom_transaction_digest $invocation_id $phase\" || exit 72; \
             test -f \"$terminal\" && test ! -L \"$terminal\" || exit 73; \
             rom_record_matches \"$terminal\" \"TERMINAL $rom_operation_id $rom_owner_id $rom_transaction_digest $invocation_id 0\" || exit 75; \
             done;"
        )
    } else {
        "exit 70;".to_owned()
    };
    let quiescent_cleaned = shell_quote(&format!(
        "QUIESCENT {operation_id} {owner_id} {transaction_digest_value} cleaned"
    ));
    let quiescent_pending = shell_quote(&format!(
        "QUIESCENT {operation_id} {owner_id} {transaction_digest_value} pending"
    ));
    let cleanup_terminal_record = shell_quote(&format!(
        "{} lock=retained",
        invocation_terminal_record(operation_id, owner_id, transaction_digest_value, cleanup_id)
    ));
    format!(
        "rom_record_matches() {{ printf '%s\\n' \"$2\" | cmp - \"$1\" >/dev/null 2>&1; }}; \
         printf 'READY {cleanup_id}\\n'; \
         IFS= read -r commit || exit 61; \
         [ \"$commit\" = 'COMMIT {cleanup_id}' ] || exit 62; \
         test -d {writer_lock} && test ! -L {writer_lock} || exit 63; \
         test -d {owner_dir} && test ! -L {owner_dir} || exit 64; \
         test -f {owner_path} && test ! -L {owner_path} || exit 65; \
         rom_record_matches {owner_path} {owner_record} || exit 67; \
         rom_operation_id={operation}; rom_owner_id={owner_identity}; rom_transaction_digest={transaction_digest}; \
         test -d {journal_root} && test ! -L {journal_root} || exit 68; \
         test -f {transaction_path} && test ! -L {transaction_path} || exit 69; \
         recorded_digest=$(sha256sum {transaction_path} | cut -d ' ' -f 1) || exit 70; \
         [ \"$recorded_digest\" = {transaction_digest} ] || exit 71; \
         {completed_invocation_checks} \
         test ! -e {cleanup_started_path} && test ! -L {cleanup_started_path} || exit 72; \
         test ! -e {cleanup_terminal_path} && test ! -L {cleanup_terminal_path} || exit 73; \
         test ! -e {journal_terminal_path} && test ! -L {journal_terminal_path} || exit 74; \
         printf '%s\\n' {cleanup_started_record} > {cleanup_started_temp} || exit 75; \
         sync || exit 76; \
         toybox mv {cleanup_started_temp} {cleanup_started_path} || exit 77; \
         sync || exit 78; \
         printf '%s\\n' {cleanup_record} > {cleanup_record_temp} || exit 79; \
         sync || exit 80; \
         toybox mv {cleanup_record_temp} {cleanup_record_path} || exit 81; \
         sync || exit 82; \
         test -d {remote_root} && test ! -L {remote_root} || exit 83; \
         identity=$(toybox stat -c '%d:%i' {remote_root}) || exit 84; \
         [ \"$identity\" = {expected_identity} ] || exit 85; \
         if toybox rm -r {remote_root} && test ! -e {remote_root} && test ! -L {remote_root}; then cleanup=cleaned; else cleanup=pending; fi; \
         if [ \"$cleanup\" = cleaned ]; then quiescent_record={quiescent_cleaned}; else quiescent_record={quiescent_pending}; fi; \
         printf '%s\\n' \"$quiescent_record\" > {journal_terminal_temp} || exit 86; \
         sync || exit 87; \
         toybox mv {journal_terminal_temp} {journal_terminal_path} || exit 88; \
         sync || exit 89; \
         printf '%s\\n' {cleanup_terminal_record} > {cleanup_terminal_temp} || exit 90; \\
         sync || exit 91; \\
         toybox mv {cleanup_terminal_temp} {cleanup_terminal_path} || exit 92; \\
         sync || exit 93; \\
         writer_lock_disposition=retained; \\
         if [ \"$cleanup\" = cleaned ]; then {release_script}; fi; \\
         printf 'QUIESCENT %s %s %s lock=%s\\n' {operation} {owner_record} \"$cleanup\" \"$writer_lock_disposition\""    )
}

/// Accepts only an exact cleanup acknowledgment with a successful exit and empty stderr.
fn validate_cleanup_acknowledgment(
    exit_code: i32,
    stdout: &[u8],
    stderr: &[u8],
    operation_id: &str,
    cleanup_id: &str,
    owner_record: &str,
) -> Option<(RemoteArtifactCleanup, RemoteWriterLockDisposition)> {
    if exit_code != 0 || !stderr.is_empty() {
        return None;
    }

    let accepted = [
        (
            format!(
                "READY {cleanup_id}\nQUIESCENT {operation_id} {owner_record} cleaned lock=released\n"
            ),
            RemoteArtifactCleanup::Cleaned,
            RemoteWriterLockDisposition::Released,
        ),
        (
            format!(
                "READY {cleanup_id}\nQUIESCENT {operation_id} {owner_record} cleaned lock=retained\n"
            ),
            RemoteArtifactCleanup::Cleaned,
            RemoteWriterLockDisposition::Retained,
        ),
        (
            format!(
                "READY {cleanup_id}\nQUIESCENT {operation_id} {owner_record} pending lock=released\n"
            ),
            RemoteArtifactCleanup::Pending,
            RemoteWriterLockDisposition::Released,
        ),
        (
            format!(
                "READY {cleanup_id}\nQUIESCENT {operation_id} {owner_record} pending lock=retained\n"
            ),
            RemoteArtifactCleanup::Pending,
            RemoteWriterLockDisposition::Retained,
        ),
    ];
    accepted
        .into_iter()
        .find(|(expected, _, _)| stdout == expected.as_bytes())
        .map(|(_, cleanup, writer_lock)| (cleanup, writer_lock))
}

fn append_rom_phase(
    safety: &SafetyState,
    obligation: &OperationObligation,
    phase: RomPhase,
    evidence: &impl Serialize,
) -> Result<(), String> {
    let digest = digest_json(evidence)?;
    safety
        .append_rom_phase(obligation, phase, digest)
        .map_err(|error| format!("cannot persist ROM transaction phase: {error:?}"))
}

/// Records current destination readback without inferring earlier operation phases.
fn append_reconciled_destination_verification(
    safety: &SafetyState,
    obligation: &OperationObligation,
    last_phase: Option<RomPhase>,
    evidence_digest: &str,
) -> Result<(), String> {
    if last_phase == Some(RomPhase::DestinationVerified) {
        return Ok(());
    }
    if last_phase.is_none() {
        return Err("reconciled ROM application has no durable dispatch phase".to_owned());
    }
    let evidence = serde_json::json!({
        "phase": "destination_verified",
        "reconciliationEvidenceSha256": evidence_digest,
    });
    append_rom_phase(safety, obligation, RomPhase::DestinationVerified, &evidence)
}

fn destination_precondition(state: &DestinationEntryState) -> Result<String, String> {
    match state {
        DestinationEntryState::Absent => Ok("absent".to_owned()),
        DestinationEntryState::Directory { identity } => Ok(format!("directory|{identity}")),
        DestinationEntryState::File {
            identity, sha256, ..
        } => Ok(format!("file|{identity}|{sha256}")),
    }
}

#[cfg(test)]
fn verify_destination_readback(
    source_entries: &[ReviewedSourceEntry],
    destination_entries: &[ReviewedDestinationEntry],
) -> Result<(), String> {
    if source_entries.len() != destination_entries.len() {
        return Err("ROM destination readback returned a different entry count".to_owned());
    }
    for (source, destination) in source_entries.iter().zip(destination_entries) {
        if source.relative_path != destination.relative_path {
            return Err("ROM destination readback changed an entry path".to_owned());
        }
        if source.kind != destination.kind {
            return Err("ROM destination readback changed an entry type".to_owned());
        }
        match source.kind {
            CopyEntryKind::Directory
                if matches!(destination.state, DestinationEntryState::Directory { .. }) => {}
            CopyEntryKind::File => {
                let Some(expected_digest) = source.sha256.as_deref() else {
                    return Err("reviewed ROM file has no content digest".to_owned());
                };
                let Some(expected_length) = source.length else {
                    return Err("reviewed ROM file has no content length".to_owned());
                };
                match &destination.state {
                    DestinationEntryState::File { length, sha256, .. }
                        if *length == expected_length && sha256 == expected_digest => {}
                    _ => {
                        return Err("ROM destination content failed independent readback".to_owned())
                    }
                }
            }
            _ => return Err("ROM destination directory failed independent readback".to_owned()),
        }
    }
    Ok(())
}

/// Filters only operation-scoped probe files whose paths, identities, and contents match durable helper evidence.
/// It leaves those files in place for separate cleanup accounting.
struct ReconciliationDestinationVerification {
    destination_matches_source: bool,
    destination_matches_baseline: bool,
    destination_matches_partial_union: bool,
    retained_probe_paths: Vec<String>,
}

fn verify_reconciliation_destination_readback(
    setup_location_root: &Path,
    destination_baseline: &[ReviewedDestinationEntry],
    source_entries: &[ReviewedSourceEntry],
    recovery_evidence: &BTreeMap<String, RemotePublishEvidence>,
    recovered_originals: &BTreeSet<String>,
    readback: &[ReviewedDestinationEntry],
) -> Result<ReconciliationDestinationVerification, String> {
    let mut verified_readback = readback.to_vec();
    let mut retained_paths = Vec::new();

    for (invocation_id, evidence) in recovery_evidence {
        let Some(status) = evidence.status.as_ref() else {
            continue;
        };
        if status.phase != "probe_pending" {
            continue;
        }

        validate_relative_source_path(&status.relative_path)?;
        let target_parent = status
            .relative_path
            .rsplit_once('/')
            .map_or("", |(parent, _)| parent);
        let setup_root = setup_location_root
            .to_str()
            .ok_or_else(|| "ROM setup location is not valid UTF-8".to_owned())?;
        if setup_root.starts_with('/')
            || setup_root.contains('\\')
            || setup_root.chars().any(char::is_control)
        {
            return Err("ROM setup location is not a valid selected-root path".to_owned());
        }
        let mut probe_parent_components = Vec::new();
        for component in setup_root.split('/') {
            match component {
                "" | "." => continue,
                ".." => return Err("ROM setup location escapes its selected root".to_owned()),
                _ if component.contains('\\') || component.chars().any(char::is_control) => {
                    return Err("ROM setup location has an invalid path component".to_owned());
                }
                _ => probe_parent_components.push(component),
            }
        }
        if !target_parent.is_empty() {
            probe_parent_components.extend(target_parent.split('/'));
        }
        let probe_parent = probe_parent_components.join("/");

        let names = [
            (
                "exchange-source",
                format!(".rename-probe-{invocation_id}-exchange-source"),
            ),
            (
                "noreplace-source",
                format!(".rename-probe-{invocation_id}-noreplace-source"),
            ),
            (
                "occupied-source",
                format!(".rename-probe-{invocation_id}-occupied-source"),
            ),
        ];
        let mut destination_variants = BTreeMap::new();
        let mut observed_probe_identities = BTreeSet::new();
        for (role, name) in names {
            let relative_path = if probe_parent.is_empty() {
                name
            } else {
                format!("{probe_parent}/{name}")
            };
            if destination_baseline
                .iter()
                .any(|entry| entry.relative_path == relative_path)
                || source_entries
                    .iter()
                    .any(|entry| entry.relative_path == relative_path)
            {
                return Err("rename-probe path collides with reviewed ROM data".to_owned());
            }

            let matching_entries = readback
                .iter()
                .filter(|entry| entry.relative_path == relative_path)
                .collect::<Vec<_>>();
            if matching_entries.len() > 1 {
                return Err("rename-probe path is duplicated in destination readback".to_owned());
            }
            let Some(entry) = matching_entries.first() else {
                destination_variants.insert(role, None);
                continue;
            };
            let DestinationEntryState::File {
                identity,
                length,
                sha256,
            } = &entry.state
            else {
                return Err("rename-probe path is not a regular file".to_owned());
            };
            if entry.kind != CopyEntryKind::File || !valid_filesystem_identity(identity) {
                return Err("rename-probe file identity is malformed".to_owned());
            }
            if !observed_probe_identities.insert(identity.clone()) {
                return Err("rename-probe files share one observed identity".to_owned());
            }
            let variant = probe_destination_payload_variant(role, *length, sha256)
                .ok_or_else(|| "rename-probe file contents are unexpected".to_owned())?;
            destination_variants.insert(role, Some((identity.as_str(), variant)));
            retained_paths.push(relative_path);
        }

        let exchange_target = evidence
            .probe_exchange_target
            .as_ref()
            .ok_or_else(|| "rename-probe exchange recovery record is missing".to_owned())?;
        let noreplace_target = evidence
            .probe_noreplace_target
            .as_ref()
            .ok_or_else(|| "rename-probe no-replace recovery record is missing".to_owned())?;
        let exchange_recovery_variant =
            probe_recovery_payload_variant(exchange_target, "exchange-target")?;
        let noreplace_recovery_variant =
            probe_recovery_payload_variant(noreplace_target, "noreplace-target")?;
        for file in [exchange_target, noreplace_target] {
            if let RemoteRecoveryFile::Present { identity, .. } = file {
                if !observed_probe_identities.insert(identity.clone()) {
                    return Err("rename-probe files share one observed identity".to_owned());
                }
            }
        }
        if noreplace_recovery_variant.is_some_and(|variant| variant != "noreplace-source") {
            return Err("rename-probe no-replace recovery entry is unexpected".to_owned());
        }

        let exchange_destination = destination_variants
            .get("exchange-source")
            .copied()
            .flatten();
        let exchange_recovery = match exchange_target {
            RemoteRecoveryFile::Present { identity, .. } => Some((
                identity.as_str(),
                exchange_recovery_variant.ok_or_else(|| {
                    "rename-probe exchange recovery payload is missing".to_owned()
                })?,
            )),
            RemoteRecoveryFile::Absent => None,
        };
        match (exchange_destination, exchange_recovery) {
            (None, None) => {}
            (
                Some((destination_identity, destination_variant)),
                Some((recovery_identity, recovery_variant)),
            ) => {
                let is_original_pair = destination_variant == "exchange-source"
                    && recovery_variant == "exchange-target";
                let is_exchanged_pair = destination_variant == "exchange-target"
                    && recovery_variant == "exchange-source";
                if destination_identity == recovery_identity
                    || !(is_original_pair || is_exchanged_pair)
                {
                    return Err(
                        "rename-probe exchange entries do not form a valid observed pair"
                            .to_owned(),
                    );
                }
            }
            _ => return Err("rename-probe exchange evidence is incomplete".to_owned()),
        }
        if destination_variants
            .get("noreplace-source")
            .copied()
            .flatten()
            .is_some()
            && matches!(noreplace_target, RemoteRecoveryFile::Present { .. })
        {
            return Err("rename-probe no-replace source exists at both names".to_owned());
        }

        verified_readback.retain(|entry| {
            !retained_paths
                .iter()
                .any(|path| path == &entry.relative_path)
        });
    }

    let destination_matches_source =
        verify_destination_union_readback(destination_baseline, source_entries, &verified_readback)
            .is_ok();
    let destination_matches_baseline =
        verify_destination_matches_baseline(destination_baseline, &verified_readback).is_ok();
    let destination_matches_partial_union = !destination_matches_source
        && !destination_matches_baseline
        && verify_destination_matches_partial_union_with_recovery(
            destination_baseline,
            source_entries,
            &verified_readback,
            recovered_originals,
        )
        .is_ok();

    Ok(ReconciliationDestinationVerification {
        destination_matches_source,
        destination_matches_baseline,
        destination_matches_partial_union,
        retained_probe_paths: retained_paths,
    })
}

fn probe_destination_payload_variant(
    role: &str,
    length: u64,
    sha256: &str,
) -> Option<&'static str> {
    let payloads: &[(&str, &[u8])] = match role {
        "exchange-source" => &[
            ("exchange-source", b"exchange-source\n"),
            ("exchange-target", b"exchange-target\n"),
        ],
        "noreplace-source" => &[("noreplace-source", b"noreplace-source\n")],
        "occupied-source" => &[("occupied-source", b"occupied-source\n")],
        _ => return None,
    };
    payloads.iter().find_map(|(variant, payload)| {
        (length == payload.len() as u64 && sha256 == hex::encode(Sha256::digest(payload)))
            .then_some(*variant)
    })
}

fn probe_recovery_payload_variant(
    file: &RemoteRecoveryFile,
    role: &str,
) -> Result<Option<&'static str>, String> {
    let RemoteRecoveryFile::Present { length, sha256, .. } = file else {
        return Ok(None);
    };
    let role = match role {
        "exchange-target" => "exchange-source",
        "noreplace-target" => "noreplace-source",
        _ => return Err("rename-probe recovery role is unsupported".to_owned()),
    };
    probe_destination_payload_variant(role, *length, sha256)
        .map(Some)
        .ok_or_else(|| "rename-probe recovery contents are unexpected".to_owned())
}

fn remote_recovery_file_report(file: Option<&RemoteRecoveryFile>) -> serde_json::Value {
    match file {
        Some(RemoteRecoveryFile::Absent) => serde_json::json!({ "state": "absent" }),
        Some(RemoteRecoveryFile::Present {
            identity,
            length,
            sha256,
        }) => serde_json::json!({
            "state": "present",
            "identity": identity,
            "length": length,
            "sha256": sha256,
        }),
        None => serde_json::json!({ "state": "missing" }),
    }
}

fn verify_destination_union_readback(
    baseline: &[ReviewedDestinationEntry],
    source_entries: &[ReviewedSourceEntry],
    readback: &[ReviewedDestinationEntry],
) -> Result<(), String> {
    let mut expected = BTreeMap::<String, (CopyEntryKind, Option<u64>, Option<String>)>::new();
    for entry in baseline {
        let (length, sha256) = match (&entry.kind, &entry.state) {
            (CopyEntryKind::Directory, DestinationEntryState::Directory { .. }) => (None, None),
            (CopyEntryKind::File, DestinationEntryState::File { length, sha256, .. })
                if is_sha256(sha256) =>
            {
                (Some(*length), Some(sha256.clone()))
            }
            _ => return Err("reviewed ROM destination manifest is inconsistent".to_owned()),
        };
        expected.insert(entry.relative_path.clone(), (entry.kind, length, sha256));
    }

    for source in source_entries {
        let (length, sha256) = match source.kind {
            CopyEntryKind::Directory => (None, None),
            CopyEntryKind::File => {
                let length = source
                    .length
                    .ok_or_else(|| "reviewed ROM file has no content length".to_owned())?;
                let sha256 = source
                    .sha256
                    .as_ref()
                    .filter(|digest| is_sha256(digest))
                    .ok_or_else(|| "reviewed ROM file has no valid content digest".to_owned())?;
                (Some(length), Some(sha256.clone()))
            }
        };
        if expected
            .get(&source.relative_path)
            .is_some_and(|(kind, _, _)| *kind != source.kind)
        {
            return Err("reviewed ROM source conflicts with destination entry type".to_owned());
        }
        expected.insert(source.relative_path.clone(), (source.kind, length, sha256));
    }

    if expected.len() != readback.len() {
        return Err(
            "ROM destination readback differs from the reviewed destination union".to_owned(),
        );
    }
    for ((expected_path, (expected_kind, expected_length, expected_digest)), actual) in
        expected.iter().zip(readback)
    {
        if expected_path != &actual.relative_path {
            return Err("ROM destination readback contains an unexpected entry path".to_owned());
        }
        if expected_kind != &actual.kind {
            return Err("ROM destination readback changed an entry type".to_owned());
        }
        match (&actual.kind, &actual.state) {
            (CopyEntryKind::Directory, DestinationEntryState::Directory { .. }) => {}
            (CopyEntryKind::File, DestinationEntryState::File { length, sha256, .. })
                if Some(length) == expected_length.as_ref()
                    && Some(sha256) == expected_digest.as_ref() => {}
            _ => return Err("ROM destination content failed union readback".to_owned()),
        }
    }
    Ok(())
}

/// Verifies a quiescent partial Copy against only reviewed baseline and source entries.
fn verify_destination_matches_partial_union(
    baseline: &[ReviewedDestinationEntry],
    source_entries: &[ReviewedSourceEntry],
    readback: &[ReviewedDestinationEntry],
) -> Result<(), String> {
    let mut baseline_by_path = BTreeMap::new();
    for entry in baseline {
        if baseline_by_path
            .insert(entry.relative_path.as_str(), entry)
            .is_some()
        {
            return Err("reviewed ROM baseline contains a duplicate path".to_owned());
        }
    }
    let mut source_by_path = BTreeMap::new();
    for entry in source_entries {
        if source_by_path
            .insert(entry.relative_path.as_str(), entry)
            .is_some()
        {
            return Err("reviewed ROM source contains a duplicate path".to_owned());
        }
    }
    let mut actual_by_path = BTreeMap::new();
    for entry in readback {
        if actual_by_path
            .insert(entry.relative_path.as_str(), entry)
            .is_some()
        {
            return Err("ROM destination readback contains a duplicate path".to_owned());
        }
    }

    for (path, original) in &baseline_by_path {
        let actual = actual_by_path
            .get(path)
            .ok_or_else(|| format!("ROM destination lost reviewed entry {path}"))?;
        if let Some(source) = source_by_path.get(path) {
            if original.kind != source.kind {
                return Err(format!("ROM source conflicts with reviewed entry {path}"));
            }
            let matches_source = destination_matches_source_entry(source, actual);
            let matches_original = destination_matches_reviewed_entry(original, actual);
            if !matches_source && !matches_original {
                return Err(format!("ROM destination has unreviewed content at {path}"));
            }
        } else if !destination_matches_reviewed_entry(original, actual) {
            return Err(format!("ROM destination changed retained entry {path}"));
        }
    }

    for (path, source) in &source_by_path {
        if baseline_by_path.contains_key(path) {
            continue;
        }
        if let Some(actual) = actual_by_path.get(path) {
            if !destination_matches_source_entry(source, actual) {
                return Err(format!("ROM destination has unreviewed content at {path}"));
            }
        } else if source.kind == CopyEntryKind::Directory
            && actual_by_path
                .keys()
                .any(|actual_path| actual_path.starts_with(&format!("{path}/")))
        {
            return Err(format!(
                "ROM destination is missing parent directory {path}"
            ));
        }
    }

    if actual_by_path
        .keys()
        .any(|path| !baseline_by_path.contains_key(path) && !source_by_path.contains_key(path))
    {
        return Err("ROM destination contains an unreviewed entry".to_owned());
    }
    Ok(())
}

fn destination_matches_source_entry(
    source: &ReviewedSourceEntry,
    actual: &ReviewedDestinationEntry,
) -> bool {
    if source.kind != actual.kind {
        return false;
    }
    match (&source.kind, &actual.state) {
        (CopyEntryKind::Directory, DestinationEntryState::Directory { .. }) => true,
        (CopyEntryKind::File, DestinationEntryState::File { length, sha256, .. }) => {
            source.length == Some(*length) && source.sha256.as_ref() == Some(sha256)
        }
        _ => false,
    }
}

fn destination_matches_reviewed_entry(
    expected: &ReviewedDestinationEntry,
    actual: &ReviewedDestinationEntry,
) -> bool {
    if expected.relative_path != actual.relative_path || expected.kind != actual.kind {
        return false;
    }
    match (&expected.state, &actual.state) {
        (DestinationEntryState::Directory { .. }, DestinationEntryState::Directory { .. }) => true,
        (
            DestinationEntryState::File {
                length: expected_length,
                sha256: expected_digest,
                ..
            },
            DestinationEntryState::File {
                length: actual_length,
                sha256: actual_digest,
                ..
            },
        ) => expected_length == actual_length && expected_digest == actual_digest,
        _ => false,
    }
}

fn total_source_bytes(entries: &[ReviewedSourceEntry]) -> Result<u64, String> {
    entries
        .iter()
        .try_fold(0_u64, |total, entry| {
            total.checked_add(entry.length.unwrap_or_default())
        })
        .ok_or_else(|| "ROM source size exceeds the supported integer range".to_owned())
}

fn collect_source_entries(source: &ReviewedSourceTree) -> Result<Vec<ReviewedSourceEntry>, String> {
    let mut reviewed = Vec::with_capacity(source.entries().len());
    for entry in source.entries() {
        validate_relative_source_path(&entry.relative_path)?;
        let (sha256, length) = if entry.kind == CopyEntryKind::File {
            let sha256 = entry
                .sha256
                .as_ref()
                .filter(|digest| is_sha256(digest))
                .ok_or_else(|| "reviewed ROM file has no valid content digest".to_owned())?;
            let file = source.open_file(&entry.relative_path)?;
            (
                Some(sha256.clone()),
                Some(file.metadata().map_err(|error| error.to_string())?.len()),
            )
        } else {
            (None, None)
        };
        reviewed.push(ReviewedSourceEntry {
            relative_path: entry.relative_path.clone(),
            kind: entry.kind,
            sha256,
            length,
        });
    }
    Ok(reviewed)
}

fn verify_destination_matches_baseline(
    baseline: &[ReviewedDestinationEntry],
    readback: &[ReviewedDestinationEntry],
) -> Result<(), String> {
    if baseline.len() != readback.len() {
        return Err("ROM destination no longer matches its reviewed baseline".to_owned());
    }
    for (expected, actual) in baseline.iter().zip(readback) {
        if expected.relative_path != actual.relative_path || expected.kind != actual.kind {
            return Err("ROM destination baseline paths or entry types changed".to_owned());
        }
        match (&expected.kind, &expected.state, &actual.state) {
            (
                CopyEntryKind::Directory,
                DestinationEntryState::Directory { .. },
                DestinationEntryState::Directory { .. },
            ) => {}
            (
                CopyEntryKind::File,
                DestinationEntryState::File {
                    length: expected_length,
                    sha256: expected_digest,
                    ..
                },
                DestinationEntryState::File {
                    length: actual_length,
                    sha256: actual_digest,
                    ..
                },
            ) if expected_length == actual_length
                && expected_digest == actual_digest
                && is_sha256(expected_digest) => {}
            _ => return Err("ROM destination baseline content changed".to_owned()),
        }
    }
    Ok(())
}

fn validate_relative_source_path(relative: &str) -> Result<(), String> {
    if relative.is_empty()
        || relative.len() >= 256
        || relative.starts_with('/')
        || relative.contains('\\')
        || relative.chars().any(char::is_control)
        || relative
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err("ROM source path is outside the helper's reviewed path bounds".to_owned());
    }
    Ok(())
}

fn inspect_selected_root(
    server: &DirectAdbServer,
    transport: &SelectedTransport,
    selected_root: &str,
) -> Result<String, String> {
    inspect_selected_root_cancellable(server, transport, selected_root, None)
}

fn inspect_selected_root_cancellable(
    server: &DirectAdbServer,
    transport: &SelectedTransport,
    selected_root: &str,
    cancellation: Option<&CancellationToken>,
) -> Result<String, String> {
    validate_selected_root(selected_root)?;
    let command = format!(
        "if [ -d '{selected_root}' ]; then toybox stat -c '%d:%i' '{selected_root}'; else exit 41; fi"
    );
    let output = run_read_only_shell_cancellable(server, transport, &command, 1024, cancellation)?;
    parse_filesystem_identity(&output)
}

/// Maps source paths under the selected location and records their reviewed device state.
fn inspect_destination_entries(
    location: &SetupLocationRequest,
    source_entries: &[ReviewedSourceEntry],
    destination_manifest: &[ReviewedDestinationEntry],
) -> Result<Vec<ReviewedDestinationEntry>, String> {
    let location_relative = location
        .relative_path
        .to_str()
        .ok_or_else(|| "setupLocation.relativePath is not valid UTF-8".to_owned())?;
    let destination_by_path = destination_manifest
        .iter()
        .map(|entry| (entry.relative_path.as_str(), entry))
        .collect::<BTreeMap<_, _>>();
    let mut reviewed = Vec::with_capacity(source_entries.len());
    for source in source_entries {
        let relative_path = format!("{location_relative}/{}", source.relative_path);
        if relative_path.len() >= 256 {
            return Err("ROM destination path exceeds the helper's 255-byte limit".to_owned());
        }
        let parent_components = source.relative_path.split('/').count().saturating_sub(1);
        let mut parent = String::new();
        for component in source.relative_path.split('/').take(parent_components) {
            if !parent.is_empty() {
                parent.push('/');
            }
            parent.push_str(component);
            if destination_by_path
                .get(parent.as_str())
                .is_some_and(|entry| entry.kind == CopyEntryKind::File)
            {
                return Err(format!(
                    "ROM destination parent is a file: {location_relative}/{parent}"
                ));
            }
        }
        let state = destination_by_path
            .get(source.relative_path.as_str())
            .map(|entry| entry.state.clone())
            .unwrap_or(DestinationEntryState::Absent);
        match (&source.kind, &state) {
            (
                CopyEntryKind::Directory,
                DestinationEntryState::Absent | DestinationEntryState::Directory { .. },
            )
            | (
                CopyEntryKind::File,
                DestinationEntryState::Absent | DestinationEntryState::File { .. },
            ) => {}
            _ => {
                return Err(format!(
                    "ROM destination entry has an incompatible type: {relative_path}"
                ));
            }
        }
        reviewed.push(ReviewedDestinationEntry {
            relative_path,
            kind: source.kind,
            state,
        });
    }
    Ok(reviewed)
}

fn validate_destination_filesystem_context(
    selected_root_identity: &str,
    source_entries: &[ReviewedSourceEntry],
    destination_manifest: &[ReviewedDestinationEntry],
) -> Result<(), String> {
    let root_device = filesystem_device(selected_root_identity)
        .ok_or_else(|| "selected storage root has an invalid filesystem identity".to_owned())?;
    let destination_by_path = destination_manifest
        .iter()
        .map(|entry| (entry.relative_path.as_str(), entry))
        .collect::<BTreeMap<_, _>>();

    for source in source_entries
        .iter()
        .filter(|entry| entry.kind == CopyEntryKind::File)
    {
        let parent_components = source.relative_path.split('/').count().saturating_sub(1);
        let mut parent = String::new();
        for component in source.relative_path.split('/').take(parent_components) {
            if !parent.is_empty() {
                parent.push('/');
            }
            parent.push_str(component);
            if let Some(entry) = destination_by_path.get(parent.as_str()) {
                match (&entry.kind, &entry.state) {
                    (CopyEntryKind::Directory, DestinationEntryState::Directory { identity })
                        if filesystem_device(identity) == Some(root_device) => {}
                    (CopyEntryKind::Directory, DestinationEntryState::Directory { .. }) => {
                        return Err(format!(
                            "ROM destination parent crosses the selected storage filesystem at: {parent}"
                        ));
                    }
                    _ => {
                        return Err(format!(
                            "ROM destination parent has an incompatible state: {parent}"
                        ));
                    }
                }
            }
        }

        if let Some(entry) = destination_by_path.get(source.relative_path.as_str()) {
            match (&entry.kind, &entry.state) {
                (CopyEntryKind::File, DestinationEntryState::File { identity, .. })
                    if filesystem_device(identity) == Some(root_device) => {}
                (CopyEntryKind::File, DestinationEntryState::File { .. }) => {
                    return Err(format!(
                        "ROM destination file crosses the selected storage filesystem at: {}",
                        source.relative_path
                    ));
                }
                _ => {
                    return Err(format!(
                        "ROM destination file has an incompatible state: {}",
                        source.relative_path
                    ));
                }
            }
        }
    }

    Ok(())
}

/// Reads the complete destination subtree so readback can verify retained files too.
fn inspect_destination_manifest(
    server: &DirectAdbServer,
    transport: &SelectedTransport,
    selected_root: &str,
    selected_root_identity: &str,
    location: &SetupLocationRequest,
) -> Result<Vec<ReviewedDestinationEntry>, String> {
    inspect_destination_manifest_cancellable(
        server,
        transport,
        selected_root,
        selected_root_identity,
        location,
        None,
    )
}

fn inspect_destination_manifest_cancellable(
    server: &DirectAdbServer,
    transport: &SelectedTransport,
    selected_root: &str,
    selected_root_identity: &str,
    location: &SetupLocationRequest,
    cancellation: Option<&CancellationToken>,
) -> Result<Vec<ReviewedDestinationEntry>, String> {
    let root_device = filesystem_device(selected_root_identity)
        .ok_or_else(|| "selected storage root has an invalid filesystem identity".to_owned())?;
    let location_relative = location
        .relative_path
        .to_str()
        .ok_or_else(|| "setupLocation.relativePath is not valid UTF-8".to_owned())?;
    let mut prefix = String::new();
    for component in location_relative.split('/') {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(component);
        match inspect_destination_entry_cancellable(
            server,
            transport,
            selected_root,
            &prefix,
            cancellation,
        )? {
            DestinationEntryState::Directory { identity } => {
                if filesystem_device(&identity) != Some(root_device) {
                    return Err(format!(
                        "Setup Location crosses the selected storage filesystem at: {prefix}"
                    ));
                }
            }
            DestinationEntryState::Absent => return Ok(Vec::new()),
            DestinationEntryState::File { .. } => {
                return Err(format!(
                    "ROM destination path component is not a directory: {prefix}"
                ));
            }
        }
    }

    let destination = format!("{selected_root}/{location_relative}");
    let command = format!(
        "toybox find {} -mindepth 1 -exec sh -c 'for entry do \
if [ -L \"$entry\" ]; then printf \"%s\\tSYMLINK\\n\" \"$entry\"; \
elif [ -d \"$entry\" ]; then \
identity=$(toybox stat -c \"%d:%i\" \"$entry\") || exit 61; \
printf \"%s\\tDIRECTORY\\t%s\\n\" \"$entry\" \"$identity\"; \
elif [ -f \"$entry\" ]; then \
identity=$(toybox stat -c \"%d:%i\" \"$entry\") || exit 62; \
length=$(toybox stat -c \"%s\" \"$entry\") || exit 63; \
checksum=$(toybox sha256sum \"$entry\") || exit 64; \
digest=$(printf \"%s\\n\" \"$checksum\" | toybox cut -d \" \" -f 1) || exit 65; \
printf \"%s\\tFILE\\t%s\\t%s\\t%s\\n\" \"$entry\" \"$identity\" \"$length\" \"$digest\"; \
else printf \"%s\\tOTHER\\n\" \"$entry\"; fi; \
done' sh {{}} +",
        shell_quote(&destination)
    );
    let output = run_read_only_shell_cancellable(
        server,
        transport,
        &command,
        MAX_DESTINATION_MANIFEST_BYTES,
        cancellation,
    )?;
    parse_destination_manifest(&output, &destination)
}

fn inspect_destination_entry(
    server: &DirectAdbServer,
    transport: &SelectedTransport,
    selected_root: &str,
    relative_path: &str,
) -> Result<DestinationEntryState, String> {
    inspect_destination_entry_cancellable(server, transport, selected_root, relative_path, None)
}

fn inspect_destination_entry_cancellable(
    server: &DirectAdbServer,
    transport: &SelectedTransport,
    selected_root: &str,
    relative_path: &str,
    cancellation: Option<&CancellationToken>,
) -> Result<DestinationEntryState, String> {
    validate_relative_source_path(relative_path)?;
    let mut command = String::from("set -e; ");
    let mut prefix = selected_root.to_owned();
    for component in relative_path.split('/') {
        prefix.push('/');
        prefix.push_str(component);
        command.push_str(&format!(
            "if [ -L {} ]; then printf 'SYMLINK\\n'; exit 0; fi; ",
            shell_quote(&prefix)
        ));
    }
    let target = format!("{selected_root}/{relative_path}");
    let quoted_target = shell_quote(&target);
    command.push_str(&format!(
        "p={quoted_target}; \
         if [ -d \"$p\" ]; then \
           identity=$(toybox stat -c '%d:%i' \"$p\") || exit 42; \
           printf 'DIRECTORY %s\\n' \"$identity\"; \
         elif [ -f \"$p\" ]; then \
           identity=$(toybox stat -c '%d:%i' \"$p\") || exit 43; \
           length=$(toybox stat -c '%s' \"$p\") || exit 44; \
           checksum=$(toybox sha256sum \"$p\") || exit 45; \
           digest=${{checksum%% *}}; \
           printf 'FILE %s %s %s\\n' \"$identity\" \"$length\" \"$digest\"; \
         elif [ -e \"$p\" ]; then printf 'OTHER\\n'; \
         else printf 'ABSENT\\n'; fi"
    ));
    let output = run_read_only_shell_cancellable(server, transport, &command, 1024, cancellation)?;
    parse_destination_state(&output)
}

fn run_read_only_shell_cancellable(
    server: &DirectAdbServer,
    transport: &SelectedTransport,
    command: &str,
    output_limit: usize,
    cancellation: Option<&CancellationToken>,
) -> Result<String, String> {
    let output = run_read_only_shell_bytes_cancellable(
        server,
        transport,
        command,
        output_limit,
        cancellation,
    )?;
    String::from_utf8(output)
        .map_err(|_| "Android read-only inspection returned non-UTF-8 data".to_owned())
}

fn run_read_only_shell_bytes_cancellable(
    server: &DirectAdbServer,
    transport: &SelectedTransport,
    command: &str,
    output_limit: usize,
    cancellation: Option<&CancellationToken>,
) -> Result<Vec<u8>, String> {
    let output = match cancellation {
        Some(cancellation) => server.shell_v2_cancellable(
            transport.transport_id,
            command,
            output_limit,
            1024,
            cancellation,
        ),
        None => server.shell_v2(transport.transport_id, command, output_limit, 1024),
    }
    .map_err(|error| format!("direct ADB read-only command failed: {error}"))?;
    if output.exit_code != 0 || !output.stderr.is_empty() {
        return Err("Android read-only inspection failed".to_owned());
    }
    Ok(output.stdout)
}

/// Reads the current volume inventory through the selected, verified transport.
pub(super) fn inspect_device_volumes(
    server: &DirectAdbServer,
    transport: &SelectedTransport,
) -> Result<Vec<crate::device_storage::DeviceVolume>, String> {
    inspect_device_volumes_cancellable(server, transport, None)
}

fn inspect_device_volumes_cancellable(
    server: &DirectAdbServer,
    transport: &SelectedTransport,
    cancellation: Option<&CancellationToken>,
) -> Result<Vec<crate::device_storage::DeviceVolume>, String> {
    let mount_report = run_read_only_shell_cancellable(
        server,
        transport,
        "dumpsys mount",
        crate::device_storage::MAX_REPORT_BYTES,
        cancellation,
    )?;
    let shell_volume_report = run_read_only_shell_cancellable(
        server,
        transport,
        "sm list-volumes all",
        crate::device_storage::MAX_REPORT_BYTES,
        cancellation,
    )?;
    crate::device_storage::parse_device_volume_reports(&mount_report, &shell_volume_report, || {
        run_read_only_shell_cancellable(
            server,
            transport,
            crate::device_storage::SYSTEM_USER_STORAGE_ROOT_PROBE_SCRIPT,
            crate::device_storage::MAX_REPORT_BYTES,
            cancellation,
        )
        .ok()
    })
}

fn parse_destination_manifest(
    output: &str,
    destination: &str,
) -> Result<Vec<ReviewedDestinationEntry>, String> {
    if output.is_empty() {
        return Ok(Vec::new());
    }
    if !output.ends_with('\n') {
        return Err("Android destination manifest returned a truncated record".to_owned());
    }

    let destination_prefix = format!("{destination}/");
    let mut entries = Vec::new();
    for line in output.lines() {
        let fields = line.split('\t').collect::<Vec<_>>();
        let absolute_path = fields
            .first()
            .ok_or_else(|| "Android destination manifest returned malformed data".to_owned())?;
        let relative_path = absolute_path
            .strip_prefix(&destination_prefix)
            .ok_or_else(|| "Android destination manifest escaped its reviewed root".to_owned())?;
        validate_relative_source_path(relative_path)?;
        let (kind, state) = match fields.as_slice() {
            [_, "DIRECTORY", identity] if valid_filesystem_identity(identity) => (
                CopyEntryKind::Directory,
                DestinationEntryState::Directory {
                    identity: (*identity).to_owned(),
                },
            ),
            [_, "FILE", identity, length, digest]
                if valid_filesystem_identity(identity)
                    && length.parse::<u64>().is_ok()
                    && is_sha256(digest) =>
            {
                (
                    CopyEntryKind::File,
                    DestinationEntryState::File {
                        identity: (*identity).to_owned(),
                        length: length.parse().map_err(|_| {
                            "Android destination manifest has invalid length".to_owned()
                        })?,
                        sha256: (*digest).to_owned(),
                    },
                )
            }
            [_, "SYMLINK", ..] => {
                return Err("ROM destination contains symlink or reparse-like path".to_owned());
            }
            [_, "OTHER", ..] => {
                return Err("ROM destination contains an unsupported filesystem object".to_owned());
            }
            _ => return Err("Android destination manifest returned malformed data".to_owned()),
        };
        entries.push(ReviewedDestinationEntry {
            relative_path: relative_path.to_owned(),
            kind,
            state,
        });
    }

    entries.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    if entries
        .windows(2)
        .any(|pair| pair[0].relative_path == pair[1].relative_path)
    {
        return Err("Android destination manifest contains duplicate paths".to_owned());
    }
    Ok(entries)
}

fn parse_destination_state(output: &str) -> Result<DestinationEntryState, String> {
    let fields = output.split_ascii_whitespace().collect::<Vec<_>>();
    match fields.as_slice() {
        ["ABSENT"] => Ok(DestinationEntryState::Absent),
        ["DIRECTORY", identity] if valid_filesystem_identity(identity) => {
            Ok(DestinationEntryState::Directory {
                identity: (*identity).to_owned(),
            })
        }
        ["FILE", identity, length, digest]
            if valid_filesystem_identity(identity)
                && length.parse::<u64>().is_ok()
                && is_sha256(digest) =>
        {
            Ok(DestinationEntryState::File {
                identity: (*identity).to_owned(),
                length: length
                    .parse()
                    .map_err(|_| "invalid file length".to_owned())?,
                sha256: (*digest).to_owned(),
            })
        }
        ["SYMLINK"] => Err("ROM destination contains a symlink or reparse-like path".to_owned()),
        ["OTHER"] => Err("ROM destination contains an unsupported filesystem object".to_owned()),
        _ => Err("Android destination inspection returned malformed data".to_owned()),
    }
}

fn parse_filesystem_identity(output: &str) -> Result<String, String> {
    let identity = output.trim();
    if valid_filesystem_identity(identity) {
        Ok(identity.to_owned())
    } else {
        Err("Android selected-root identity was malformed".to_owned())
    }
}

/// Largest device and inode values accepted from Android's 64-bit `stat` fields.
const MAX_FILESYSTEM_IDENTITY: &str = "18446744073709551615:18446744073709551615";

/// Frame space reserved for the exact remote identity discovered after bootstrap.
const CLEANUP_SERVICE_FRAME_HEADROOM_BYTES: usize = 128;

fn valid_filesystem_identity(identity: &str) -> bool {
    let Some((device, inode)) = identity.split_once(':') else {
        return false;
    };
    !device.is_empty()
        && !inode.is_empty()
        && device.len() <= 20
        && inode.len() <= 20
        && device.bytes().all(|byte| byte.is_ascii_digit())
        && inode.bytes().all(|byte| byte.is_ascii_digit())
}

fn filesystem_device(identity: &str) -> Option<&str> {
    valid_filesystem_identity(identity)
        .then(|| identity.split_once(':').map(|(device, _)| device))
        .flatten()
}

fn is_sha256(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn operation_name(operation: RomOperation) -> &'static str {
    match operation {
        RomOperation::Add => "add",
        RomOperation::Update => "update",
    }
}

/// Returns a unique filesystem-safe identifier for one reviewed operation.
pub(super) fn next_operation_id() -> Result<String, String> {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let sequence = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let mut first = RandomState::new().build_hasher();
    first.write(b"emuchef-rom-operation-identity-a");
    first.write_u64(sequence);
    let mut second = RandomState::new().build_hasher();
    second.write(b"emuchef-rom-operation-identity-b");
    second.write_u64(sequence);
    Ok(format!(
        "rom-{:016x}{:016x}",
        first.finish(),
        second.finish()
    ))
}

/// Creates a fresh owner token in a separate namespace from the Engine operation ID.
fn next_writer_owner_id() -> Result<String, String> {
    use ring::rand::{SecureRandom, SystemRandom};

    let mut token = [0_u8; 16];
    SystemRandom::new()
        .fill(&mut token)
        .map_err(|_| "cannot generate a ROM writer owner identity".to_owned())?;
    Ok(format!("writer-{}", hex::encode(token)))
}

fn valid_writer_owner_id(value: &str) -> bool {
    let (token, valid_length) = if let Some(token) = value.strip_prefix("writer-") {
        (token, token.len() == 32 || token.len() == 64)
    } else if let Some(token) = value.strip_prefix("rom-") {
        (token, token.len() == 32)
    } else {
        return false;
    };
    valid_length
        && token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn digest_json(value: &impl Serialize) -> Result<String, String> {
    serde_json::to_vec(value)
        .map(|bytes| hex::encode(Sha256::digest(bytes)))
        .map_err(|error| format!("cannot bind the reviewed ROM data: {error}"))
}

fn inspect_device_cancellable(
    server: &DirectAdbServer,
    transport: &SelectedTransport,
    cancellation: Option<&CancellationToken>,
) -> Result<DetectedDeviceFacts, String> {
    let emulator_identity = inspect_emulator_identity(server, transport, cancellation)?;
    inspect_device_with_emulator_identity_cancellable(
        server,
        transport,
        &emulator_identity,
        cancellation,
    )
}

fn inspect_device_with_emulator_identity_cancellable(
    server: &DirectAdbServer,
    transport: &SelectedTransport,
    emulator_identity: &EmulatorIdentityObservation,
    cancellation: Option<&CancellationToken>,
) -> Result<DetectedDeviceFacts, String> {
    let uid = run_read_only_shell_bytes_cancellable(server, transport, "id -u", 64, cancellation)?;
    if trim_line(&uid)? != "2000" {
        return Err("ROM mutation requires the ordinary Android shell UID 2000".to_owned());
    }
    let output = run_read_only_shell_bytes_cancellable(
        server,
        transport,
        DEVICE_PROPERTY_COMMAND,
        4096,
        cancellation,
    )?;
    let values = parse_device_properties(&output)?;
    device_facts_from_properties(values, &transport.serial, emulator_identity)
}

fn inspect_emulator_identity(
    server: &DirectAdbServer,
    transport: &SelectedTransport,
    cancellation: Option<&CancellationToken>,
) -> Result<EmulatorIdentityObservation, String> {
    let output = run_read_only_shell_bytes_cancellable(
        server,
        transport,
        DEVICE_AVD_IDENTITY_COMMAND,
        2048,
        cancellation,
    )?;
    let output = std::str::from_utf8(&output)
        .map_err(|_| "Android emulator identity was not valid UTF-8".to_owned())?;
    let mut observation = EmulatorIdentityObservation::default();
    let mut saw_qemu = false;
    let mut saw_avd_name = false;
    for line in output.lines() {
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| "Android emulator identity was malformed".to_owned())?;
        if value.len() > 256 || value.chars().any(char::is_control) {
            return Err("Android emulator identity exceeded its bound".to_owned());
        }
        match key {
            "QEMU" if !saw_qemu => {
                observation.qemu_marker = value.to_owned();
                saw_qemu = true;
            }
            "AVD_NAME" if !saw_avd_name => {
                observation.avd_name = value.to_owned();
                saw_avd_name = true;
            }
            _ => return Err("Android emulator identity had duplicate or unknown fields".to_owned()),
        }
    }
    if !saw_qemu || !saw_avd_name {
        return Err("Android emulator identity was incomplete".to_owned());
    }
    Ok(observation)
}

fn trim_line(bytes: &[u8]) -> Result<&str, String> {
    std::str::from_utf8(bytes)
        .map(|value| value.trim_end_matches(['\r', '\n']))
        .map_err(|_| "Android shell returned non-UTF-8 identity output".to_owned())
}

fn parse_device_properties(
    bytes: &[u8],
) -> Result<std::collections::BTreeMap<String, String>, String> {
    let output = std::str::from_utf8(bytes)
        .map_err(|_| "Android device properties were not UTF-8".to_owned())?;
    let mut values = std::collections::BTreeMap::new();
    for line in output.lines() {
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| "Android device properties were malformed".to_owned())?;
        if value.len() > 1024 || value.chars().any(char::is_control) {
            return Err("Android device property exceeds its review bound".to_owned());
        }
        if values.insert(key.to_owned(), value.to_owned()).is_some() {
            return Err("Android device properties contained a duplicate key".to_owned());
        }
    }
    const REQUIRED_KEYS: [&str; 12] = [
        "SERIAL",
        "FINGERPRINT",
        "MANUFACTURER",
        "BRAND",
        "MODEL",
        "PRODUCT",
        "DEVICE",
        "BOARD",
        "HARDWARE",
        "ABIS",
        "RELEASE",
        "SDK",
    ];
    if values.len() != REQUIRED_KEYS.len()
        || REQUIRED_KEYS.iter().any(|key| !values.contains_key(*key))
    {
        return Err(
            "Android device properties did not include the complete identity set".to_owned(),
        );
    }
    Ok(values)
}

/// Builds profile facts from properties read over one selected ADB transport.
///
/// Physical devices must report the transport serial. The controlled AVD may
/// report its guest serial when its observed name and emulator transport match.
fn device_facts_from_properties(
    values: std::collections::BTreeMap<String, String>,
    expected_serial: &str,
    emulator_identity: &EmulatorIdentityObservation,
) -> Result<DetectedDeviceFacts, String> {
    let serial = values
        .get("SERIAL")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Android device serial was unavailable".to_owned())?;
    if !android_serial_matches_transport(serial, expected_serial, emulator_identity) {
        return Err("Android serial does not match the selected ADB transport".to_owned());
    }
    let firmware_build = values
        .get("FINGERPRINT")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Android build fingerprint must be available".to_owned())?;
    let release = values
        .get("RELEASE")
        .and_then(|value| {
            let digits = value.chars().take_while(char::is_ascii_digit).count();
            (digits > 0)
                .then(|| value[..digits].parse::<i64>().ok())
                .flatten()
        })
        .filter(|value| *value > 0)
        .ok_or_else(|| "Android release version is unavailable or malformed".to_owned())?;
    let api_level = values
        .get("SDK")
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| "Android API level is unavailable or malformed".to_owned())?;
    let mut abis = Vec::new();
    if let Some(value) = values.get("ABIS") {
        for abi in value
            .split(',')
            .map(str::trim)
            .filter(|abi| !abi.is_empty())
        {
            if !abis.iter().any(|known| known == abi) {
                abis.push(abi.to_owned());
            }
        }
    }
    Ok(DetectedDeviceFacts {
        serial: Some(serial.to_owned()),
        manufacturer: values
            .get("MANUFACTURER")
            .cloned()
            .filter(|value| !value.is_empty()),
        brand: values
            .get("BRAND")
            .cloned()
            .filter(|value| !value.is_empty()),
        model: values
            .get("MODEL")
            .cloned()
            .filter(|value| !value.is_empty()),
        product: values
            .get("PRODUCT")
            .cloned()
            .filter(|value| !value.is_empty()),
        device: values
            .get("DEVICE")
            .cloned()
            .filter(|value| !value.is_empty()),
        board: values
            .get("BOARD")
            .cloned()
            .filter(|value| !value.is_empty()),
        hardware: values
            .get("HARDWARE")
            .cloned()
            .filter(|value| !value.is_empty()),
        abis,
        android_version: Some(release),
        android_api_level: Some(api_level),
        firmware_build: Some(firmware_build.clone()),
        device_tags: Vec::new(),
    })
}

fn android_serial_matches_transport(
    android_serial: &str,
    transport_serial: &str,
    emulator_identity: &EmulatorIdentityObservation,
) -> bool {
    match emulator_identity.qemu_marker.as_str() {
        "1" if controlled_avd_identity_matches(Some(android_serial), emulator_identity) => {
            transport_serial == crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL
        }
        "0" if emulator_identity.avd_name.is_empty() => android_serial == transport_serial,
        _ => false,
    }
}

/// Resolve the catalog used to validate a ROM request's device profile.
///
/// macOS app bundles use `Contents/Resources/catalog`; development builds search
/// workspace ancestors. Both layouts must match the catalog digest embedded at
/// build time.
fn resolve_authored_profile_catalog_root(
    executable_path: &Path,
    working_directory: &Path,
    expected_catalog_sha256: &str,
) -> Result<PathBuf, String> {
    let matches_build_catalog = |root: &Path| {
        let Ok(metadata) = std::fs::symlink_metadata(root) else {
            return false;
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return false;
        }
        if !["apps", "device_plans", "device_profiles", "recipes"]
            .iter()
            .all(|directory| root.join(directory).is_dir())
        {
            return false;
        }
        crate::catalog_source::compute_catalog_sha256(root)
            .is_ok_and(|digest| digest.eq_ignore_ascii_case(expected_catalog_sha256))
    };

    let app_contents = executable_path
        .parent()
        .filter(|directory| directory.file_name().and_then(|name| name.to_str()) == Some("MacOS"))
        .and_then(Path::parent)
        .filter(|contents| {
            contents.file_name().and_then(|name| name.to_str()) == Some("Contents")
                && contents
                    .parent()
                    .and_then(Path::extension)
                    .and_then(|extension| extension.to_str())
                    == Some("app")
        });
    if let Some(contents) = app_contents {
        let root = contents.join("Resources/catalog");
        return if matches_build_catalog(&root) {
            Ok(root)
        } else {
            Err("packaged profile catalog does not match the Engine build identity".to_owned())
        };
    }

    for start in [executable_path, working_directory] {
        for ancestor in start.ancestors() {
            let root = ancestor.join("authored");
            let manifest = ancestor.join("crates/emuchef-rust-backend/Cargo.toml");
            if manifest.is_file() && matches_build_catalog(&root) {
                return Ok(root);
            }
        }
    }

    Err("authored profile catalog could not be resolved with the Engine build identity".to_owned())
}

fn require_profile_match(profile_id: &str, facts: &DetectedDeviceFacts) -> Result<String, String> {
    let executable_path =
        std::env::current_exe().map_err(|_| "Engine executable path is unavailable".to_owned())?;
    let working_directory = std::env::current_dir()
        .map_err(|_| "Engine working directory is unavailable".to_owned())?;
    let authored_root = resolve_authored_profile_catalog_root(
        &executable_path,
        &working_directory,
        env!("EMUCHEF_AUTHORED_CATALOG_SHA256"),
    )?;
    let snapshot = CatalogSnapshot::legacy_local(&authored_root)
        .map_err(|error| format!("authored profile catalog is unavailable: {error}"))?;
    let matches = crate::device_profile_resolution::match_device(&snapshot, facts)
        .map_err(|error| format!("device profile matching failed: {error:?}"))?;
    let profile = matches
        .get("profiles")
        .and_then(Value::as_array)
        .and_then(|profiles| {
            profiles.iter().find(|profile| {
                profile.get("profileId").and_then(Value::as_str) == Some(profile_id)
            })
        })
        .ok_or_else(|| format!("Profile {profile_id} is not present in the authored catalog"))?;
    if profile.get("generic").and_then(Value::as_bool) != Some(false)
        || profile.get("eligibility").and_then(Value::as_str) != Some("eligible")
    {
        return Err(format!(
            "Profile {profile_id} is not an eligible match for the connected device"
        ));
    }
    let profile_path = ["yaml", "yml"]
        .into_iter()
        .map(|extension| {
            snapshot
                .root()
                .join("device_profiles")
                .join(format!("{profile_id}.{extension}"))
        })
        .find(|path| path.is_file())
        .ok_or_else(|| format!("Profile {profile_id} is missing its authored definition"))?;
    let profile_bytes = std::fs::read(profile_path)
        .map_err(|error| format!("cannot read selected Profile definition: {error}"))?;
    let definition: crate::authored_models::DeviceProfileV1 =
        serde_yaml::from_slice(&profile_bytes)
            .map_err(|error| format!("selected Profile definition is invalid: {error}"))?;
    if definition.id != profile_id {
        return Err("selected Profile identifier does not match its authored file".to_owned());
    }
    if !definition.capability_defaults.adb_available
        || !definition.capability_defaults.shell_command
    {
        return Err(format!(
            "Profile {profile_id} does not enable the required ADB shell capability"
        ));
    }
    if !definition.capability_defaults.shared_storage_write {
        return Err(format!(
            "Profile {profile_id} disables shared storage write capability"
        ));
    }
    profile
        .get("profileName")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "matched profile has no display name".to_owned())
}

fn resolve_setup_location_volume<'a>(
    location: &SetupLocationRequest,
    volumes: &'a [crate::device_storage::DeviceVolume],
    expected_identity: Option<&str>,
    expected_continuity: Option<&str>,
) -> Result<&'a crate::device_storage::DeviceVolume, String> {
    let requested_kind = match location.volume_kind {
        VolumeKind::InternalShared => crate::device_storage::VolumeKind::InternalShared,
        VolumeKind::Removable => crate::device_storage::VolumeKind::RemovableSd,
    };
    if expected_identity.is_some()
        && location
            .volume_identity_token
            .as_deref()
            .is_some_and(|identity| Some(identity) != expected_identity)
    {
        return Err("selected Setup Location volume identity changed".to_owned());
    }
    let identity = expected_identity.or(location.volume_identity_token.as_deref());
    let mut candidates = volumes
        .iter()
        .filter(|volume| {
            volume.status == crate::device_storage::VolumeStatus::Available
                && volume.setup_location_kind == Some(requested_kind)
                && volume.mount_root.is_some()
                && !volume.identity_token.is_empty()
                && !volume.continuity_token.is_empty()
                && identity.is_none_or(|identity| volume.identity_token == identity)
        })
        .collect::<Vec<_>>();
    if candidates.len() != 1 {
        return Err(if candidates.is_empty() {
            "selected Setup Location volume is unavailable or no longer matches".to_owned()
        } else {
            "multiple Setup Location volumes match; select a volume identity".to_owned()
        });
    }
    let volume = candidates.remove(0);
    if expected_continuity.is_some_and(|continuity| volume.continuity_token != continuity) {
        return Err("selected Setup Location volume continuity changed".to_owned());
    }
    validate_selected_root(
        volume.mount_root.as_deref().ok_or_else(|| {
            "selected Setup Location volume has no verified mount root".to_owned()
        })?,
    )?;
    Ok(volume)
}

fn validate_selected_root(root: &str) -> Result<(), String> {
    let Some(relative) = root.strip_prefix('/') else {
        return Err("selected Setup Location mount root must be absolute".to_owned());
    };
    if relative.is_empty()
        || relative.split('/').any(|component| {
            component.is_empty()
                || component == "."
                || component == ".."
                || !component
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || "._-".contains(character))
        })
    {
        return Err("selected Setup Location mount root is malformed".to_owned());
    }
    Ok(())
}

fn resolve_destination(
    selected_root: &str,
    location: &SetupLocationRequest,
) -> Result<String, String> {
    validate_selected_root(selected_root)?;
    let relative = location
        .relative_path
        .to_str()
        .ok_or_else(|| "setupLocation.relativePath is not valid UTF-8".to_owned())?;
    if relative
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == ".." || part.contains('\\'))
        || relative.chars().any(char::is_control)
    {
        return Err("setupLocation.relativePath contains an unsafe component".to_owned());
    }
    Ok(format!("{selected_root}/{relative}"))
}

fn build_guided_request(
    operation: RomOperation,
    source: Option<&Path>,
    adb_path: Option<PathBuf>,
    progress: &mut Vec<Value>,
    reporter: &ProgressReporter,
    cancellation: &CancellationToken,
) -> Result<RomRequest, String> {
    ensure_not_cancelled(cancellation)?;
    let source = source.ok_or_else(|| "guided setup requires --source PATH".to_owned())?;
    if !source.is_absolute() {
        return Err("ROM source directory must be an absolute path".to_owned());
    }
    let server = DirectAdbServer::connect(adb_path.as_deref())
        .map_err(|error| format!("cannot use pinned ADB server: {error}"))?;
    ensure_not_cancelled(cancellation)?;
    reporter.emit("deviceDiscovery", "started", serde_json::json!({}));
    let serials = online_device_serials_cancellable(&server, cancellation)?;
    progress.push(serde_json::json!({
        "sequence": progress.len() + 1,
        "phase": "deviceDiscovery",
        "state": "completed",
        "availableDevices": serials.len(),
    }));
    reporter.emit(
        "deviceDiscovery",
        "completed",
        serde_json::json!({ "availableDevices": serials.len() }),
    );
    reporter.emit("deviceSelection", "started", serde_json::json!({}));
    let serial_index = choose_guided_choice_cancellable(
        "Choose a connected Android device",
        &serials,
        cancellation,
    )?;
    let serial = serials[serial_index].clone();
    let transport = server
        .select_transport_for_serial_cancellable(&serial, cancellation)
        .map_err(|error| format!("selected transport is unavailable: {error}"))?;
    reporter.emit("deviceSelection", "completed", serde_json::json!({}));
    let facts = inspect_device_cancellable(&server, &transport, Some(cancellation))?;
    let profiles = eligible_guided_profiles(&facts)?;
    let profile_choices = profiles
        .iter()
        .map(|(profile_id, profile_name)| format!("{profile_name} ({profile_id})"))
        .collect::<Vec<_>>();
    reporter.emit("profileSelection", "started", serde_json::json!({}));
    let profile_index = choose_guided_choice_cancellable(
        "Choose an eligible Device Profile",
        &profile_choices,
        cancellation,
    )?;
    let profile_id = profiles[profile_index].0.clone();
    progress.push(serde_json::json!({
        "sequence": progress.len() + 1,
        "phase": "profileSelection",
        "state": "completed",
        "profileId": profile_id,
    }));
    reporter.emit(
        "profileSelection",
        "completed",
        serde_json::json!({ "profileId": profile_id }),
    );

    reporter.emit("setupLocationDiscovery", "started", serde_json::json!({}));
    let volumes = inspect_device_volumes_cancellable(&server, &transport, Some(cancellation))?;
    reporter.emit("setupLocationDiscovery", "completed", serde_json::json!({}));
    let eligible_volumes = volumes
        .iter()
        .filter(|volume| {
            volume.status == crate::device_storage::VolumeStatus::Available
                && volume.setup_location_kind.is_some()
                && volume
                    .mount_root
                    .as_deref()
                    .is_some_and(|root| validate_selected_root(root).is_ok())
                && !volume.identity_token.is_empty()
                && !volume.continuity_token.is_empty()
        })
        .collect::<Vec<_>>();
    let volume_choices = eligible_volumes
        .iter()
        .map(|volume| {
            format!(
                "{:?} at {} ({})",
                volume
                    .setup_location_kind
                    .expect("eligible volume has a Setup Location kind"),
                volume.mount_root.as_deref().unwrap_or_default(),
                volume.identity_token
            )
        })
        .collect::<Vec<_>>();
    reporter.emit("setupLocationSelection", "started", serde_json::json!({}));
    let volume_index = choose_guided_choice_cancellable(
        "Choose a Setup Location volume",
        &volume_choices,
        cancellation,
    )?;
    let selected_volume = eligible_volumes[volume_index];
    let volume_identity_token = selected_volume.identity_token.clone();
    let volume_continuity_token = selected_volume.continuity_token.clone();
    let (volume_kind, setup_name, setup_id) = match selected_volume
        .setup_location_kind
        .ok_or_else(|| "selected volume has no supported Setup Location kind".to_owned())?
    {
        crate::device_storage::VolumeKind::InternalShared => (
            VolumeKind::InternalShared,
            "Internal shared storage".to_owned(),
            "internal".to_owned(),
        ),
        crate::device_storage::VolumeKind::RemovableSd => (
            VolumeKind::Removable,
            "Removable SD storage".to_owned(),
            format!("removable:{volume_identity_token}"),
        ),
        _ => return Err("selected volume is not a supported Setup Location".to_owned()),
    };
    let relative_path = prompt_setup_location_path_cancellable(cancellation)?;
    let setup_location = SetupLocationRequest {
        id: setup_id,
        name: setup_name,
        volume_kind,
        volume_identity_token: Some(volume_identity_token.clone()),
        relative_path,
    };
    let selected_volume = resolve_setup_location_volume(
        &setup_location,
        &volumes,
        Some(&volume_identity_token),
        Some(&volume_continuity_token),
    )?;
    let selected_root = selected_volume
        .mount_root
        .as_deref()
        .ok_or_else(|| "selected Setup Location volume has no verified mount root".to_owned())?;
    let _ = resolve_destination(selected_root, &setup_location)?;
    ensure_not_cancelled(cancellation)?;
    progress.push(serde_json::json!({
        "sequence": progress.len() + 1,
        "phase": "setupLocationSelection",
        "state": "completed",
        "volumeIdentityToken": volume_identity_token,
        "mountRoot": selected_root,
    }));
    reporter.emit(
        "setupLocationSelection",
        "completed",
        serde_json::json!({
            "volumeIdentityToken": volume_identity_token,
            "mountRoot": selected_root,
        }),
    );
    Ok(RomRequest {
        schema_version: 1,
        operation,
        source: source.to_path_buf(),
        serial,
        profile_id,
        setup_location,
        adb_path,
    })
}

fn online_device_serials_cancellable(
    server: &DirectAdbServer,
    cancellation: &CancellationToken,
) -> Result<Vec<String>, String> {
    ensure_not_cancelled(cancellation)?;
    let listing = server
        .devices_cancellable(cancellation)
        .map_err(|error| format!("cannot discover ADB transports: {error}"))?;
    ensure_not_cancelled(cancellation)?;
    parse_online_device_serials(&listing)
}

fn parse_online_device_serials(listing: &[u8]) -> Result<Vec<String>, String> {
    let mut serials = parse_device_listing(listing)
        .map_err(|error| format!("ADB device listing is invalid: {error}"))?
        .into_iter()
        .filter(|entry| entry.state == "device")
        .map(|entry| entry.serial)
        .collect::<Vec<_>>();
    serials.sort();
    if serials.is_empty() {
        return Err("no online Android devices are available".to_owned());
    }
    Ok(serials)
}

fn ensure_not_cancelled(cancellation: &CancellationToken) -> Result<(), String> {
    if cancellation.is_requested() {
        Err("ROM CLI operation was cancelled".to_owned())
    } else {
        Ok(())
    }
}

fn eligible_guided_profiles(facts: &DetectedDeviceFacts) -> Result<Vec<(String, String)>, String> {
    let executable_path =
        std::env::current_exe().map_err(|_| "Engine executable path is unavailable".to_owned())?;
    let working_directory = std::env::current_dir()
        .map_err(|_| "Engine working directory is unavailable".to_owned())?;
    let authored_root = resolve_authored_profile_catalog_root(
        &executable_path,
        &working_directory,
        env!("EMUCHEF_AUTHORED_CATALOG_SHA256"),
    )?;
    let snapshot = CatalogSnapshot::legacy_local(&authored_root)
        .map_err(|error| format!("authored profile catalog is unavailable: {error}"))?;
    let matches = crate::device_profile_resolution::match_device(&snapshot, facts)
        .map_err(|error| format!("device profile matching failed: {error:?}"))?;
    let mut profiles = matches
        .get("profiles")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|profile| {
            profile.get("generic").and_then(Value::as_bool) == Some(false)
                && profile.get("eligibility").and_then(Value::as_str) == Some("eligible")
        })
        .filter_map(|profile| {
            let id = profile.get("profileId")?.as_str()?.to_owned();
            let name = profile.get("profileName")?.as_str()?.to_owned();
            Some((id, name))
        })
        .filter(|(id, _)| require_profile_match(id, facts).is_ok())
        .collect::<Vec<_>>();
    profiles.sort_by(|left, right| left.0.cmp(&right.0));
    profiles.dedup_by(|left, right| left.0 == right.0);
    if profiles.is_empty() {
        return Err("no eligible Device Profiles match the connected device".to_owned());
    }
    Ok(profiles)
}

fn choose_guided_choice(prompt: &str, choices: &[String]) -> Result<usize, String> {
    if choices.is_empty() {
        return Err("guided setup has no eligible choices".to_owned());
    }
    eprintln!("{prompt}");
    for (index, choice) in choices.iter().enumerate() {
        eprintln!("  {}. {choice}", index + 1);
    }
    eprintln!("Enter one number from 1 to {}:", choices.len());
    let mut response = String::new();
    if std::io::stdin()
        .lock()
        .read_line(&mut response)
        .map_err(|error| format!("cannot read guided selection: {error}"))?
        == 0
    {
        return Err("guided setup input ended before a selection was made".to_owned());
    }
    let selected = response
        .trim()
        .parse::<usize>()
        .map_err(|_| "guided selection must be a number".to_owned())?;
    if selected == 0 || selected > choices.len() {
        return Err("guided selection is outside the listed choices".to_owned());
    }
    Ok(selected - 1)
}

fn choose_guided_choice_cancellable(
    prompt: &str,
    choices: &[String],
    cancellation: &CancellationToken,
) -> Result<usize, String> {
    ensure_not_cancelled(cancellation)?;
    let selected = choose_guided_choice(prompt, choices)?;
    ensure_not_cancelled(cancellation)?;
    Ok(selected)
}

fn prompt_setup_location_path() -> Result<PathBuf, String> {
    eprintln!("Enter the Setup Location folder under the selected volume [EmuChef]:");
    let mut response = String::new();
    if std::io::stdin()
        .lock()
        .read_line(&mut response)
        .map_err(|error| format!("cannot read Setup Location path: {error}"))?
        == 0
    {
        return Err("guided setup input ended before a Setup Location was entered".to_owned());
    }
    let response = response.trim();
    Ok(PathBuf::from(if response.is_empty() {
        "EmuChef"
    } else {
        response
    }))
}

fn prompt_setup_location_path_cancellable(
    cancellation: &CancellationToken,
) -> Result<PathBuf, String> {
    ensure_not_cancelled(cancellation)?;
    let path = prompt_setup_location_path()?;
    ensure_not_cancelled(cancellation)?;
    Ok(path)
}

fn parse_cli_options(args: &[String]) -> Result<RomCliOptions, String> {
    let mut options = RomCliOptions::default();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--request" | "--source" | "--adb" | "--operation-id" | "--approve-review"
            | "--export-evidence" | "--runtime-root" | "--cache-root" | "--legacy-root" => {
                let option = args[index].as_str();
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| format!("{option} requires one argument"))?;
                if value.is_empty()
                    && matches!(option, "--runtime-root" | "--cache-root" | "--legacy-root")
                {
                    return Err(format!("{option} requires a non-empty path"));
                }
                match option {
                    "--request" if options.request.is_none() => {
                        options.request = Some(PathBuf::from(value));
                    }
                    "--source" if options.source.is_none() => {
                        options.source = Some(PathBuf::from(value));
                    }
                    "--adb" if options.adb_path.is_none() => {
                        options.adb_path = Some(PathBuf::from(value));
                    }
                    "--runtime-root" if options.runtime_root.is_none() => {
                        options.runtime_root = Some(PathBuf::from(value));
                    }
                    "--cache-root" if options.cache_root.is_none() => {
                        options.cache_root = Some(PathBuf::from(value));
                    }
                    "--legacy-root" => {
                        if options.legacy_roots.len() == MAX_ADDITIONAL_LEGACY_ROOTS {
                            return Err(format!(
                                "at most {MAX_ADDITIONAL_LEGACY_ROOTS} --legacy-root values may be supplied"
                            ));
                        }
                        options.legacy_roots.push(PathBuf::from(value));
                    }
                    "--operation-id" if options.operation_id.is_none() => {
                        if !valid_operation_id(value) {
                            return Err(
                                "--operation-id must be a safe operation identifier".to_owned()
                            );
                        }
                        options.operation_id = Some(value.clone());
                    }
                    "--approve-review" if options.approved_review.is_none() => {
                        options.approved_review = Some(value.clone());
                    }
                    "--export-evidence" if options.evidence_path.is_none() => {
                        options.evidence_path = Some(PathBuf::from(value));
                    }
                    _ => return Err(format!("{option} may be supplied only once")),
                }
            }
            "--guided" if !options.guided => options.guided = true,
            "--review-only" if !options.review_only => options.review_only = true,
            value => return Err(format!("unexpected argument {value}")),
        }
        index += 1;
    }
    Ok(options)
}

fn read_request(path: &Path, command_operation: RomOperation) -> Result<RomRequest, String> {
    let metadata = std::fs::metadata(path).map_err(|error| error.to_string())?;
    if metadata.len() > MAX_REQUEST_BYTES {
        return Err("request exceeds the 64 KiB limit".to_owned());
    }
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    let request: RomRequest = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    validate_request(&request, command_operation)?;
    Ok(request)
}

fn validate_request(request: &RomRequest, command_operation: RomOperation) -> Result<(), String> {
    if request.schema_version != 1 {
        return Err(format!(
            "unsupported schemaVersion {}; expected 1",
            request.schema_version
        ));
    }
    if request.operation != command_operation {
        return Err("request operation does not match the CLI command".to_owned());
    }
    if !request.source.is_absolute() {
        return Err("source must be an absolute directory path".to_owned());
    }
    if request.serial.is_empty()
        || request.serial.len() > 512
        || request.serial.chars().any(char::is_control)
    {
        return Err("serial must contain 1 to 512 non-control characters".to_owned());
    }
    if !valid_profile_id(&request.profile_id) {
        return Err("profileId is invalid".to_owned());
    }
    validate_setup_location(&request.setup_location)?;
    if request
        .adb_path
        .as_ref()
        .is_some_and(|path| !path.is_absolute())
    {
        return Err("adbPath must be an absolute path when supplied".to_owned());
    }
    Ok(())
}

fn validate_setup_location(location: &SetupLocationRequest) -> Result<(), String> {
    if location.id.is_empty()
        || location.id.len() > 128
        || location.name.is_empty()
        || location.name.len() > 256
        || location.id.chars().any(char::is_control)
        || location.name.chars().any(char::is_control)
    {
        return Err("setupLocation id and name must be bounded and nonempty".to_owned());
    }
    if location.relative_path.as_os_str().is_empty()
        || location.relative_path.is_absolute()
        || location
            .relative_path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(
            "setupLocation.relativePath must contain only normal path components".to_owned(),
        );
    }
    let _volume_kind = location.volume_kind;
    Ok(())
}

fn valid_profile_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn valid_operation_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn engine_usage() -> &'static str {
    "usage: emuchef engine rom {add,update,inspect,reconcile} ... | engine setup ... | engine config apply --request PATH --adb PATH [--review-only | --approve-review DIGEST]"
}

fn rom_usage() -> &'static str {
    "usage: emuchef engine rom add|update --request PATH [--runtime-root PATH] [--cache-root PATH] [--legacy-root PATH ...] [--review-only] [--approve-review DIGEST] [--export-evidence PATH] | add|update --guided --source PATH [--adb PATH] [--runtime-root PATH] [--cache-root PATH] [--legacy-root PATH ...] [--review-only] [--approve-review DIGEST] [--export-evidence PATH]; inspect --operation-id ID; reconcile --operation-id ID\nConfigured roots extend the legacy-marker scan only; Engine storage is unchanged."
}

#[cfg(test)]
pub(super) fn run_cancellation_test_child() {
    tests::run_cancellation_test_child();
}

#[cfg(test)]
pub(super) fn run_revalidation_cancellation_test_child() {
    tests::run_revalidation_cancellation_test_child();
}

#[cfg(test)]
mod tests {
    #[test]
    fn reconciliation_transaction_identity_preserves_stored_snapshot_encoding() {
        let snapshot = super::ReviewSnapshot {
            operation_id: "rom-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
            writer_owner_id: Some(format!("writer-{}", "b".repeat(32))),
            operation: super::RomOperation::Add,
            source_root: "/source".to_owned(),
            source_manifest_digest: "c".repeat(64),
            source_entries: Vec::new(),
            source_bytes: 0,
            profile_id: "profile".to_owned(),
            profile_name: "Profile".to_owned(),
            serial: crate::qualification_build::CONTROLLED_ROM_ANDROID_SERIAL.to_owned(),
            transport_id: 1,
            device_facts: crate::device_probe::DetectedDeviceFacts {
                serial: Some(crate::qualification_build::CONTROLLED_ROM_ANDROID_SERIAL.to_owned()),
                ..crate::device_probe::DetectedDeviceFacts::default()
            },
            emulator_identity: super::EmulatorIdentityObservation {
                qemu_marker: "1".to_owned(),
                avd_name: crate::qualification_build::CONTROLLED_ROM_AVD_NAME.to_owned(),
            },
            server_identity_digest: "d".repeat(64),
            adb_executable_path: None,
            selected_volume_identity_token: String::new(),
            selected_volume_continuity_token: String::new(),
            selected_root: "/storage/emulated/0".to_owned(),
            selected_root_identity: "1:2".to_owned(),
            recovery_directory: String::new(),
            setup_location: super::SetupLocationRequest {
                id: "internal".to_owned(),
                name: "Internal shared storage".to_owned(),
                volume_kind: super::VolumeKind::InternalShared,
                volume_identity_token: None,
                relative_path: std::path::PathBuf::from("roms"),
            },
            destination: "/storage/emulated/0/roms".to_owned(),
            destination_entries: Vec::new(),
            destination_manifest: Vec::new(),
        };
        let helper_abi = "arm64-v8a";
        let helper_sha256 = "e".repeat(64);
        let serialized = serde_json::to_value(&snapshot).unwrap();
        let mut persisted_object = serde_json::Map::new();
        for (key, value) in serialized.as_object().unwrap().iter().rev() {
            persisted_object.insert(key.clone(), value.clone());
        }
        let persisted_snapshot = serde_json::Value::Object(persisted_object);
        let persisted_snapshot_json = serde_json::to_string(&persisted_snapshot).unwrap();
        let mut persisted_snapshot: serde_json::Value =
            serde_json::from_str(&persisted_snapshot_json).unwrap();
        let persisted_snapshot_digest = {
            let object = persisted_snapshot.as_object_mut().unwrap();
            object.remove("recovery_directory");
            super::digest_json(&persisted_snapshot).unwrap()
        };
        assert_ne!(
            persisted_snapshot_digest,
            super::recovery_snapshot_digest(&snapshot).unwrap(),
            "the fixture must distinguish stored field order from the current model"
        );

        let expected_record =
            super::remote_transaction_record(&snapshot, helper_abi, &helper_sha256).unwrap();
        let mut expected_record: serde_json::Value =
            serde_json::from_str(&expected_record).unwrap();
        expected_record["recoveryEvidenceSha256"] = serde_json::json!(persisted_snapshot_digest);
        let expected_digest =
            super::transaction_record_digest(&serde_json::to_string(&expected_record).unwrap());
        let persisted_recovery_evidence = serde_json::json!({
            "snapshot": persisted_snapshot,
        });

        // Keep the stored field order when validating an older transaction.
        let actual_digest = super::remote_transaction_record_digest(
            &snapshot,
            helper_abi,
            &helper_sha256,
            &persisted_recovery_evidence,
        )
        .unwrap();
        assert_eq!(actual_digest, expected_digest);
    }

    #[test]
    fn settled_reconciliation_with_retained_mutex_exits_successfully() {
        let report = serde_json::json!({
        "settlementCompleted": true,
        "remoteWriterLockDisposition": "retained",
        "remoteArtifactCleanup": "not_created",
        });
        assert_eq!(super::reconciliation_exit_code(&report), 0);
    }
    #[test]
    fn ordinary_feature_builds_retain_the_restricted_candidate_gate() {
        let reason = super::RomEffect::mutation_build_ineligibility_reason();
        if cfg!(restricted_execution_copy_commit_helper) && !cfg!(target_os = "windows") {
            assert!(
                reason.is_none(),
                "restricted candidate build gate: {reason:?}"
            );
        } else {
            assert!(reason.is_some(), "ordinary build passed the candidate gate");
        }
    }

    #[test]
    fn mutation_service_authority_binds_the_controlled_avd_on_each_connection() {
        let facts = crate::device_probe::DetectedDeviceFacts::default();
        let operation_id = format!("rom-{}", "a".repeat(32));
        let (command, authority) =
            super::mutation_service_command("true", &operation_id, &facts, "arm64-v8a", None)
                .expect("bounded mutation service command");
        let authority = String::from_utf8(authority).unwrap();

        assert!(command.contains("getprop ro.kernel.qemu"));
        assert!(command.contains("getprop ro.boot.qemu.avd_name"));
        assert!(authority.contains(&format!(
            "\nQEMU=1\nAVD_NAME={}\n",
            crate::qualification_build::CONTROLLED_ROM_AVD_NAME
        )));
    }

    #[test]
    fn stable_target_identity_rejects_uncontrolled_qemu_observations() {
        let facts = crate::device_probe::DetectedDeviceFacts {
            serial: Some(crate::qualification_build::CONTROLLED_ROM_ANDROID_SERIAL.to_owned()),
            ..crate::device_probe::DetectedDeviceFacts::default()
        };
        let physical = super::EmulatorIdentityObservation {
            qemu_marker: "0".to_owned(),
            ..super::EmulatorIdentityObservation::default()
        };
        let controlled = super::EmulatorIdentityObservation {
            qemu_marker: "1".to_owned(),
            avd_name: crate::qualification_build::CONTROLLED_ROM_AVD_NAME.to_owned(),
        };
        let substituted = super::EmulatorIdentityObservation {
            avd_name: "another-avd".to_owned(),
            ..controlled.clone()
        };

        assert_eq!(
            super::stable_target_identity_digest(&facts, &physical).unwrap(),
            super::stable_device_identity_digest(&facts)
        );
        assert!(controlled.is_controlled_fixture());
        assert!(!substituted.is_controlled_fixture());
        assert_ne!(
            super::stable_target_identity_digest(&facts, &physical).unwrap(),
            super::stable_target_identity_digest(&facts, &controlled).unwrap()
        );
        assert!(super::stable_target_identity_digest(&facts, &substituted).is_err());
        assert!(super::stable_target_identity_digest(
            &facts,
            &super::EmulatorIdentityObservation::default()
        )
        .is_err());
    }

    #[cfg(restricted_execution_copy_commit_helper)]
    #[test]
    fn restricted_candidate_uses_its_embedded_android_helpers() {
        assert!(super::embedded_android_helper("arm64-v8a").is_ok());
        assert!(super::embedded_android_helper("x86_64").is_ok());
        assert!(super::embedded_android_helper("unsupported-abi").is_err());
    }

    #[test]
    fn oversized_recovery_evidence_is_reported_as_review_ineligibility() {
        assert!(super::recovery_evidence_ineligibility_reason(
            super::MAX_ROM_RECOVERY_EVIDENCE_BYTES
        )
        .is_none());
        assert_eq!(
            super::recovery_evidence_ineligibility_reason(
                super::MAX_ROM_RECOVERY_EVIDENCE_BYTES + 1
            ),
            Some(format!(
                "the reviewed ROM recovery evidence exceeds the {} MiB limit",
                super::MAX_ROM_RECOVERY_EVIDENCE_BYTES / (1024 * 1024)
            ))
        );
    }

    #[test]
    fn recovery_invocation_ids_include_dispatched_helpers_and_cleanup() {
        let snapshot = super::ReviewSnapshot {
            operation_id: "rom-operation-17".to_owned(),
            writer_owner_id: None,
            operation: super::RomOperation::Add,
            source_root: String::new(),
            source_manifest_digest: String::new(),
            source_entries: vec![
                super::ReviewedSourceEntry {
                    relative_path: "assets".to_owned(),
                    kind: super::CopyEntryKind::Directory,
                    sha256: None,
                    length: None,
                },
                super::ReviewedSourceEntry {
                    relative_path: "assets/empty".to_owned(),
                    kind: super::CopyEntryKind::Directory,
                    sha256: None,
                    length: None,
                },
                super::ReviewedSourceEntry {
                    relative_path: "assets/subdir".to_owned(),
                    kind: super::CopyEntryKind::Directory,
                    sha256: None,
                    length: None,
                },
                super::ReviewedSourceEntry {
                    relative_path: "assets/subdir/art.bin".to_owned(),
                    kind: super::CopyEntryKind::File,
                    sha256: Some("a".repeat(64)),
                    length: Some(1),
                },
                super::ReviewedSourceEntry {
                    relative_path: "game.rom".to_owned(),
                    kind: super::CopyEntryKind::File,
                    sha256: Some("b".repeat(64)),
                    length: Some(1),
                },
            ],
            source_bytes: 2,
            profile_id: String::new(),
            profile_name: String::new(),
            serial: String::new(),
            transport_id: 0,
            device_facts: crate::device_probe::DetectedDeviceFacts::default(),
            emulator_identity: super::EmulatorIdentityObservation::default(),
            server_identity_digest: String::new(),
            adb_executable_path: None,
            selected_volume_identity_token: String::new(),
            selected_volume_continuity_token: String::new(),
            selected_root: String::new(),
            selected_root_identity: String::new(),
            recovery_directory: String::new(),
            setup_location: super::SetupLocationRequest {
                id: String::new(),
                name: String::new(),
                volume_kind: super::VolumeKind::InternalShared,
                volume_identity_token: None,
                relative_path: std::path::PathBuf::new(),
            },
            destination: String::new(),
            destination_entries: vec![
                super::ReviewedDestinationEntry {
                    relative_path: "assets".to_owned(),
                    kind: super::CopyEntryKind::Directory,
                    state: super::DestinationEntryState::Directory {
                        identity: "8:100".to_owned(),
                    },
                },
                super::ReviewedDestinationEntry {
                    relative_path: "assets/empty".to_owned(),
                    kind: super::CopyEntryKind::Directory,
                    state: super::DestinationEntryState::Absent,
                },
                super::ReviewedDestinationEntry {
                    relative_path: "assets/subdir".to_owned(),
                    kind: super::CopyEntryKind::Directory,
                    state: super::DestinationEntryState::Absent,
                },
                super::ReviewedDestinationEntry {
                    relative_path: "assets/subdir/art.bin".to_owned(),
                    kind: super::CopyEntryKind::File,
                    state: super::DestinationEntryState::Absent,
                },
                super::ReviewedDestinationEntry {
                    relative_path: "game.rom".to_owned(),
                    kind: super::CopyEntryKind::File,
                    state: super::DestinationEntryState::Absent,
                },
            ],
            destination_manifest: Vec::new(),
        };

        let invocation_ids = super::recovery_invocation_ids(&snapshot).unwrap();
        assert_eq!(
            invocation_ids,
            vec![
                "rom-operation-17-bootstrap",
                "rom-operation-17-f000003",
                "rom-operation-17-f000004",
                "rom-operation-17-d000001",
                "rom-operation-17-cleanup"
            ]
        );
        let status = super::remote_journal_status_command(
            "rom-operation-17",
            "writer-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "reconcile-17",
            &"a".repeat(64),
            &"b".repeat(64),
            "/data/local/tmp/.emuchef-rom-journals/rom-operation-17",
            "/data/local/tmp/emuchef-rom-rom-operation-17",
            "/storage/emulated/0",
            "1:2",
            "/storage/emulated/0/.emuchef-rom-recovery/rom-operation-17",
            &invocation_ids,
        )
        .unwrap();
        assert!(status.contains("'cleanup'"));
        assert!(status.contains("for invocation_suffix in $expanded_invocation_suffixes; do"));
        assert!(status.contains(
            r#"invocation_started_path="$journal_root/invocation-$invocation_id.started""#
        ));
        assert!(status.contains(
            r#"invocation_terminal_path="$journal_root/invocation-$invocation_id.terminal""#
        ));

        let mut legacy_snapshot_value = serde_json::to_value(&snapshot).unwrap();
        legacy_snapshot_value
            .as_object_mut()
            .unwrap()
            .remove("recovery_directory");
        assert_eq!(
            super::recovery_snapshot_digest(&snapshot).unwrap(),
            super::digest_json(&legacy_snapshot_value).unwrap(),
            "older durable obligations must retain their original evidence digest"
        );
        let mut current_snapshot = snapshot.clone();
        current_snapshot.recovery_directory =
            "/storage/emulated/0/.emuchef-rom-recovery/rom-operation-17".to_owned();
        assert_eq!(
            super::recovery_snapshot_digest(&current_snapshot).unwrap(),
            super::digest_json(&current_snapshot).unwrap()
        );
    }

    #[test]
    fn oversized_review_evidence_is_omitted_without_failing_review() {
        let evidence = serde_json::json!({"source": "fixture"});
        let encoded_bytes = serde_json::to_vec(&evidence).unwrap().len();

        assert_eq!(
            super::bounded_review_recovery_evidence(&evidence, encoded_bytes - 1).unwrap(),
            None
        );
        assert_eq!(
            super::bounded_review_recovery_evidence(&evidence, encoded_bytes).unwrap(),
            Some(evidence)
        );
    }

    #[test]
    fn cli_root_options_collect_configured_roots_with_a_fixed_bound() {
        let args = [
            "--runtime-root",
            "/configured/runtime",
            "--cache-root",
            "/configured/cache",
            "--legacy-root",
            "/historical/one",
            "--legacy-root",
            "/historical/two",
        ]
        .map(str::to_owned);
        let options = super::parse_cli_options(&args).expect("parse root inventory options");

        assert_eq!(
            options.runtime_root.as_deref(),
            Some(std::path::Path::new("/configured/runtime"))
        );
        assert_eq!(
            options.cache_root.as_deref(),
            Some(std::path::Path::new("/configured/cache"))
        );
        assert_eq!(
            options.legacy_roots,
            [
                std::path::PathBuf::from("/historical/one"),
                std::path::PathBuf::from("/historical/two"),
            ]
        );

        let too_many = (0..=super::MAX_ADDITIONAL_LEGACY_ROOTS)
            .flat_map(|_| ["--legacy-root", "/historical/custom"])
            .map(str::to_owned)
            .collect::<Vec<_>>();
        assert!(super::parse_cli_options(&too_many).is_err());
    }

    #[test]
    fn mutation_build_gate_requires_restricted_candidate_and_supported_host() {
        let restricted_candidate =
            cfg!(all(
                restricted_execution_copy_commit_helper,
                not(target_os = "windows"),
                any(target_os = "macos", target_os = "linux"),
                any(target_arch = "aarch64", target_arch = "x86_64"),
                target_pointer_width = "64"
            )) && option_env!("EMU_CHEF_RESTRICTED_EXECUTION_BUILD_IDENTITY")
                .is_some_and(RomEffect::restricted_candidate_identity_is_valid);

        assert_eq!(
            RomEffect::mutation_build_ineligibility_reason().is_none(),
            restricted_candidate,
            "only the supported restricted candidate may pass the build gate"
        );
    }

    #[test]
    fn remote_writer_mutex_requires_android_toybox_flock_support() {
        assert!(!super::android_writer_mutex_supported(None));
        assert!(!super::android_writer_mutex_supported(Some(27)));
        assert!(super::android_writer_mutex_supported(Some(28)));
        assert!(super::android_writer_mutex_supported(Some(35)));
    }

    #[test]
    fn first_use_writer_mutex_creation_is_exclusive_and_identity_checked() {
        let mutex_preamble = super::remote_writer_mutex_preamble();
        let exclusive_create = mutex_preamble
            .find("(set -C; : >")
            .expect("first use must create the mutex without clobbering an existing path");
        let existing_file_check = mutex_preamble
            .find("test -f")
            .expect("validate the permanent mutex after the exclusive create attempt");
        let descriptor_open = mutex_preamble
            .find("exec 9<")
            .expect("open the validated mutex without truncation");
        let lock = mutex_preamble
            .find("toybox flock -n -x 9 9<&9")
            .expect("acquire the mutex nonblocking");
        let path_recheck = mutex_preamble
            .find("mutex_path_identity_after_lock")
            .expect("verify the path still names the locked inode");

        assert!(exclusive_create < existing_file_check);
        assert!(existing_file_check < descriptor_open);
        assert!(descriptor_open < lock && lock < path_recheck);
        assert!(mutex_preamble.contains("test ! -L"));
        assert!(mutex_preamble.contains("*:2000:600"));
        assert!(mutex_preamble.contains("toybox stat -L -c"));
        assert!(mutex_preamble.contains("mutex_fd_identity"));
    }

    #[test]
    fn operation_owner_identities_are_fresh_and_pid_independent() {
        let first = super::next_operation_id().expect("generate first operation identity");
        let second = super::next_operation_id().expect("generate second operation identity");

        assert_ne!(first, second);
        for identity in [&first, &second] {
            let token = identity
                .strip_prefix("rom-")
                .expect("operation identity uses its fixed prefix");
            assert_eq!(token.len(), 32);
            assert!(token.bytes().all(|byte| byte.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn writer_owner_identity_is_fresh_and_independent_of_operation_and_process_ids() {
        let first_operation = super::next_operation_id().expect("generate operation identity");
        let second_operation = super::next_operation_id().expect("generate operation identity");
        let first_owner = super::next_writer_owner_id().expect("generate writer owner identity");
        let second_owner = super::next_writer_owner_id().expect("generate writer owner identity");

        assert_ne!(first_owner, second_owner);
        assert_ne!(first_owner, first_operation);
        assert_ne!(second_owner, second_operation);
        assert!(super::valid_writer_owner_id(&first_owner));
        assert!(super::valid_writer_owner_id(&second_owner));
        assert!(!super::valid_writer_owner_id(&format!(
            "writer-pid-{}",
            std::process::id()
        )));
    }

    #[test]
    fn writer_records_bind_operation_owner_invocation_and_terminal_identity() {
        let operation_id = "rom-operation-a";
        let owner_id = "writer-owner-a";
        let digest = "a".repeat(64);
        let invocation_id = "rom-operation-a-cleanup";

        assert_eq!(
            super::writer_owner_record(operation_id, owner_id, &digest),
            format!("OWNER {operation_id} {owner_id} {digest}")
        );
        assert_eq!(
            super::invocation_started_record(
                operation_id,
                owner_id,
                &digest,
                invocation_id,
                "cleanup"
            ),
            format!("DISPATCH {operation_id} {owner_id} {digest} {invocation_id} cleanup")
        );
        assert_eq!(
            super::invocation_terminal_record(operation_id, owner_id, &digest, invocation_id),
            format!("TERMINAL {operation_id} {owner_id} {digest} {invocation_id} 0")
        );
    }

    #[cfg(unix)]
    #[test]
    fn prepared_owner_directory_is_published_as_one_lock_transition() {
        let temporary = tempfile::tempdir().expect("create lock fixture");
        let lock_root = temporary.path().join("writer-lock");
        let journal_parent = temporary.path().join("journal");
        let remote_root_prefix = temporary.path().join("remote-helper-");
        let operation_id = format!("rom-{}", "a".repeat(32));
        let owner_id = format!("writer-{}", "b".repeat(64));
        let transaction = serde_json::json!({
            "operationId": operation_id,
            "writerOwnerId": owner_id,
        })
        .to_string();
        let digest = super::transaction_record_digest(&transaction);
        let journal = journal_parent.join(&operation_id);
        std::fs::create_dir_all(&journal).expect("prepare operation journal");
        std::fs::write(journal.join("transaction.v1"), format!("{transaction}\n"))
            .expect("write admitted transaction");
        let bootstrap_id = format!("{operation_id}-bootstrap");
        std::fs::write(
            journal.join(format!("invocation-{bootstrap_id}.started")),
            format!(
                "{}\n",
                super::invocation_started_record(
                    &operation_id,
                    &owner_id,
                    &digest,
                    &bootstrap_id,
                    "bootstrap",
                )
            ),
        )
        .expect("write bootstrap dispatch evidence");
        let owner_dir = super::writer_owner_directory(&lock_root.to_string_lossy(), &owner_id);
        std::fs::create_dir_all(&owner_dir).expect("prepare complete owner directory");
        std::fs::write(
            std::path::Path::new(&owner_dir).join("owner.v1"),
            format!(
                "{}\n",
                super::writer_owner_record(&operation_id, &owner_id, &digest)
            ),
        )
        .expect("write owner identity before publication");
        let foreign_operation_id = format!("rom-{}", "c".repeat(32));
        let foreign_owner_id = format!("writer-{}", "c".repeat(64));
        let foreign_transaction = serde_json::json!({
            "operationId": foreign_operation_id,
            "writerOwnerId": foreign_owner_id,
        })
        .to_string();
        let foreign_digest = super::transaction_record_digest(&foreign_transaction);
        let foreign_owner_dir =
            super::writer_owner_directory(&lock_root.to_string_lossy(), &foreign_owner_id);
        std::fs::create_dir_all(&foreign_owner_dir).expect("prepare competing staged owner");
        std::fs::write(
            std::path::Path::new(&foreign_owner_dir).join("owner.v1"),
            format!(
                "{}\n",
                super::writer_owner_record(
                    &foreign_operation_id,
                    &foreign_owner_id,
                    &foreign_digest
                )
            ),
        )
        .expect("write competing owner identity");

        let script = super::writer_lock_takeover_script(
            &lock_root.to_string_lossy(),
            &remote_root_prefix.to_string_lossy(),
            &journal_parent.to_string_lossy(),
            &operation_id,
            &owner_id,
            &digest,
        );
        let command = format!(
            "toybox() {{ if [ \"$1\" = sha256sum ]; then shift; command sha256sum \"$@\"; else command \"$@\"; fi; }}\n{script}"
        );
        let blocked = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&command)
            .output()
            .expect("run owner publication with competing staged owner");
        assert!(
            !blocked.status.success(),
            "a foreign staged owner did not block lock acquisition"
        );
        assert!(!lock_root.join("active").exists());
        assert!(std::path::Path::new(&owner_dir).exists());
        assert!(std::path::Path::new(&foreign_owner_dir).exists());

        let foreign_journal = journal_parent.join(&foreign_operation_id);
        std::fs::create_dir_all(&foreign_journal).expect("prepare abandoned operation journal");
        std::fs::write(
            foreign_journal.join("transaction.v1"),
            format!("{foreign_transaction}\n"),
        )
        .expect("write abandoned transaction");
        let foreign_bootstrap_id = format!("{foreign_operation_id}-bootstrap");
        std::fs::write(
            foreign_journal.join(format!("invocation-{foreign_bootstrap_id}.started")),
            format!(
                "{}\n",
                super::invocation_started_record(
                    &foreign_operation_id,
                    &foreign_owner_id,
                    &foreign_digest,
                    &foreign_bootstrap_id,
                    "bootstrap",
                )
            ),
        )
        .expect("write abandoned bootstrap dispatch");
        let active_owner_dir = lock_root.join("active");
        let active_operation_id = format!("rom-{}", "d".repeat(32));
        let active_owner_id = format!("writer-{}", "e".repeat(64));
        let active_digest = "f".repeat(64);
        std::fs::create_dir_all(&active_owner_dir).expect("prepare unvalidated active owner");
        std::fs::write(
            active_owner_dir.join("owner.v1"),
            super::writer_owner_record(&active_operation_id, &active_owner_id, &active_digest),
        )
        .expect("write unvalidated active owner identity");

        let failed_takeover = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&command)
            .output()
            .expect("run takeover with an unvalidated active owner");
        assert!(!failed_takeover.status.success());
        assert!(
            std::path::Path::new(&foreign_owner_dir).exists(),
            "failed takeover retired another owner's stage"
        );
        assert!(
            !lock_root
                .join(format!("retired-owner-{foreign_owner_id}"))
                .exists(),
            "failed takeover published a retired record before validating the active owner"
        );
        assert_eq!(
            std::fs::read_to_string(active_owner_dir.join("owner.v1")).unwrap(),
            super::writer_owner_record(&active_operation_id, &active_owner_id, &active_digest)
        );

        std::fs::remove_dir_all(&active_owner_dir).expect("remove invalid active owner fixture");
        std::fs::remove_dir_all(&foreign_owner_dir).expect("remove isolated competing fixture");

        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(command)
            .output()
            .expect("run prepared owner publication");

        assert!(
            output.status.success(),
            "prepared owner was not published (status {:?}): {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        let active_owner = lock_root.join("active");
        assert_eq!(
            std::fs::read_to_string(active_owner.join("owner.v1"))
                .expect("active owner identity is complete"),
            format!(
                "{}\n",
                super::writer_owner_record(&operation_id, &owner_id, &digest)
            )
        );
        assert!(!std::path::Path::new(&owner_dir).exists());
    }

    #[cfg(unix)]
    #[test]
    fn connection_loss_after_lock_publication_keeps_reconciliation_unresolved() {
        let temporary = tempfile::tempdir().expect("create acquisition fixture");
        let lock_root = temporary.path().join("writer-lock");
        let journal_parent = temporary.path().join("journal");
        let remote_root_prefix = temporary.path().join("remote-helper-");
        let operation_id = format!("rom-{}", "e".repeat(32));
        let owner_id = format!("writer-{}", "f".repeat(64));
        let transaction = serde_json::json!({
            "operationId": operation_id,
            "writerOwnerId": owner_id,
        })
        .to_string();
        let digest = super::transaction_record_digest(&transaction);
        let journal = journal_parent.join(&operation_id);
        std::fs::create_dir_all(&journal).expect("create operation journal");
        std::fs::write(journal.join("transaction.v1"), format!("{transaction}\n"))
            .expect("write transaction evidence");
        let bootstrap_id = format!("{operation_id}-bootstrap");
        std::fs::write(
            journal.join(format!("invocation-{bootstrap_id}.started")),
            format!(
                "{}\n",
                super::invocation_started_record(
                    &operation_id,
                    &owner_id,
                    &digest,
                    &bootstrap_id,
                    "bootstrap",
                )
            ),
        )
        .expect("write dispatch evidence");
        let staged_owner_dir =
            super::writer_owner_directory(&lock_root.to_string_lossy(), &owner_id);
        std::fs::create_dir_all(&staged_owner_dir).expect("prepare owner directory");
        std::fs::write(
            std::path::Path::new(&staged_owner_dir).join("owner.v1"),
            format!(
                "{}\n",
                super::writer_owner_record(&operation_id, &owner_id, &digest)
            ),
        )
        .expect("write owner identity");

        let script = super::writer_lock_takeover_script(
            &lock_root.to_string_lossy(),
            &remote_root_prefix.to_string_lossy(),
            &journal_parent.to_string_lossy(),
            &operation_id,
            &owner_id,
            &digest,
        );
        let command = format!(
        "toybox() {{ if [ \"$1\" = mv ]; then shift; command mv \"$@\"; return 1; else command \"$@\"; fi; }}\n{script}"
    );
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(command)
            .output()
            .expect("run acquisition with lost acknowledgment");

        assert!(
            !output.status.success(),
            "lost acknowledgment looked successful"
        );
        assert_eq!(
            std::fs::read_to_string(lock_root.join("active/owner.v1"))
                .expect("atomic publication leaves the complete owner record"),
            format!(
                "{}\n",
                super::writer_owner_record(&operation_id, &owner_id, &digest)
            )
        );
        let uncertain_status = format!(
        "READY query-1\nJOURNAL {operation_id} owner={owner_id} lock=owned writer=idle terminal=missing helpers=incomplete cleanupInvocation=incomplete cleanupLock=unknown helperRoot=absent helperArtifacts=absent foreignStagedOwners=none transaction={digest}\n"
    );
        assert_eq!(
            super::parse_remote_journal_status(
                &uncertain_status,
                "query-1",
                &operation_id,
                &owner_id,
                &digest,
            )
            .unwrap(),
            None,
            "publication without terminal evidence cannot settle the obligation"
        );
    }

    #[cfg(unix)]
    #[test]
    fn delayed_owner_release_preserves_a_replacement_owners_directory() {
        let temporary = tempfile::tempdir().expect("create lock fixture");
        let lock_root = temporary.path().join("writer-lock");
        let owner_a = "writer-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let owner_b = "writer-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let operation_a = "rom-operation-a";
        let operation_b = "rom-operation-b";
        let digest_a = "a".repeat(64);
        let digest_b = "b".repeat(64);
        let owner_b_directory = lock_root.join("active");
        std::fs::create_dir_all(&owner_b_directory).expect("create replacement owner");
        std::fs::write(
            std::path::Path::new(&owner_b_directory).join("owner.v1"),
            format!(
                "{}\n",
                super::writer_owner_record(operation_b, owner_b, &digest_b)
            ),
        )
        .expect("write replacement owner record");

        let script = super::writer_lock_release_script(
            &lock_root.to_string_lossy(),
            operation_a,
            owner_a,
            &digest_a,
        );
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("toybox() {{ command \"$@\"; }}\n{script}"))
            .output()
            .expect("run owner-scoped release script");

        assert!(
            output.status.success(),
            "release failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(std::path::Path::new(&owner_b_directory).join("owner.v1"))
                .expect("replacement owner remains present"),
            format!(
                "{}\n",
                super::writer_owner_record(operation_b, owner_b, &digest_b)
            )
        );
        assert!(!temporary
            .path()
            .join("writer-lock.retired-owner-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .exists());
    }

    #[cfg(unix)]
    #[test]
    fn owner_release_retains_a_matching_record_with_extra_newlines() {
        let temporary = tempfile::tempdir().expect("create lock fixture");
        let lock_root = temporary.path().join("writer-lock");
        let owner_id = "writer-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let operation_id = "rom-operation-a";
        let digest = "a".repeat(64);
        let active_owner_dir = lock_root.join("active");
        let retired_owner_dir = temporary
            .path()
            .join(format!("writer-lock.retired-owner-{owner_id}"));
        std::fs::create_dir_all(&active_owner_dir).expect("create active owner");
        let owner_path = active_owner_dir.join("owner.v1");
        let owner_bytes = format!(
            "{}\n\n",
            super::writer_owner_record(operation_id, owner_id, &digest)
        );
        std::fs::write(&owner_path, &owner_bytes).expect("write malformed owner record");

        let script = super::writer_lock_release_script(
            &lock_root.to_string_lossy(),
            operation_id,
            owner_id,
            &digest,
        );
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!(
                "toybox() {{ command \"$@\"; }}\n{script}\nprintf 'RESULT %s\\n' \"$writer_lock_disposition\""
            ))
            .output()
            .expect("run owner-scoped release script");

        assert!(output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("RESULT retained"),
            "malformed owner evidence must keep the lock: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(
            std::fs::read(&owner_path).expect("active owner remains"),
            owner_bytes.as_bytes()
        );
        assert!(!retired_owner_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn crash_after_release_rename_retains_interpretable_owner_evidence() {
        let temporary = tempfile::tempdir().expect("create release fixture");
        let lock_root = temporary.path().join("writer-lock");
        let active_owner_dir = lock_root.join("active");
        let owner_id = format!("writer-{}", "1".repeat(64));
        let operation_id = format!("rom-{}", "2".repeat(32));
        let digest = "a".repeat(64);
        std::fs::create_dir_all(&active_owner_dir).expect("create active owner");
        std::fs::write(
            active_owner_dir.join("owner.v1"),
            format!(
                "{}\n",
                super::writer_owner_record(&operation_id, &owner_id, &digest)
            ),
        )
        .expect("write active owner record");

        let journal = temporary.path().join("journal").join(&operation_id);
        std::fs::create_dir_all(&journal).expect("create operation journal");
        std::fs::write(
            journal.join("terminal.v1"),
            format!("QUIESCENT {operation_id} {owner_id} {digest} cleaned\n"),
        )
        .expect("write durable quiescence evidence");
        let cleanup_id = format!("{operation_id}-cleanup");
        std::fs::write(
            journal.join(format!("invocation-{cleanup_id}.terminal")),
            format!(
                "{} lock=retained",
                super::invocation_terminal_record(&operation_id, &owner_id, &digest, &cleanup_id)
            ),
        )
        .expect("write durable cleanup evidence");

        let script = super::writer_lock_release_script(
            &lock_root.to_string_lossy(),
            &operation_id,
            &owner_id,
            &digest,
        );
        let command = format!(
        "toybox() {{ if [ \"$1\" = mv ]; then shift; command mv \"$@\"; return 1; else command \"$@\"; fi; }}\n{script}\nprintf '%s' \"$writer_lock_disposition\""
    );
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(command)
            .output()
            .expect("run release after simulated acknowledgment loss");
        assert!(output.status.success());
        assert_eq!(output.stdout, b"retained");
        assert!(!active_owner_dir.exists());

        let retired_owner_dir = temporary
            .path()
            .join(format!("writer-lock.retired-owner-{owner_id}"));
        assert_eq!(
            std::fs::read_to_string(retired_owner_dir.join("owner.v1"))
                .expect("retired owner record remains readable"),
            format!(
                "{}\n",
                super::writer_owner_record(&operation_id, &owner_id, &digest)
            )
        );
        assert_eq!(
            std::fs::read_to_string(journal.join("terminal.v1"))
                .expect("quiescence evidence remains"),
            format!("QUIESCENT {operation_id} {owner_id} {digest} cleaned\n")
        );

        let released_status = format!(
        "READY query-2\nJOURNAL {operation_id} owner={owner_id} lock=retired writer=idle terminal=cleaned helpers=complete cleanupInvocation=complete cleanupLock=retained helperRoot=absent helperArtifacts=absent foreignStagedOwners=none transaction={digest}\n"
    );
        assert_eq!(
            super::parse_remote_journal_status(
                &released_status,
                "query-2",
                &operation_id,
                &owner_id,
                &digest,
            )
            .unwrap(),
            Some(super::RemoteJournalObservation {
                artifact_cleanup: super::RemoteArtifactCleanup::Cleaned,
                recovery_artifact_cleanup: super::RemoteRecoveryArtifactCleanup::NotCreated,
                writer_lock_disposition: super::RemoteWriterLockDisposition::Released,
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn writer_lock_takeover_rejects_extra_newline_in_new_staged_owner() {
        let temporary = tempfile::tempdir().expect("create staged owner fixture");
        let lock_root = temporary.path().join("writer-lock");
        let journal_parent = temporary.path().join("journal");
        let remote_root_prefix = temporary.path().join("remote-helper-");
        let operation_id = format!("rom-{}", "a".repeat(32));
        let owner_id = format!("writer-{}", "b".repeat(64));
        let transaction = serde_json::json!({
            "operationId": operation_id,
            "writerOwnerId": owner_id,
        })
        .to_string();
        let digest = super::transaction_record_digest(&transaction);
        let journal = journal_parent.join(&operation_id);
        std::fs::create_dir_all(&journal).expect("create operation journal");
        std::fs::write(journal.join("transaction.v1"), format!("{transaction}\n"))
            .expect("write admitted transaction");
        let bootstrap_id = format!("{operation_id}-bootstrap");
        let bootstrap_record = super::invocation_started_record(
            &operation_id,
            &owner_id,
            &digest,
            &bootstrap_id,
            "bootstrap",
        );
        std::fs::write(
            journal.join(format!("invocation-{bootstrap_id}.started")),
            format!("{bootstrap_record}\n"),
        )
        .expect("write bootstrap dispatch record");
        let staged_owner = super::writer_owner_directory(&lock_root.to_string_lossy(), &owner_id);
        std::fs::create_dir_all(&staged_owner).expect("create staged owner");
        let staged_owner_path = std::path::Path::new(&staged_owner).join("owner.v1");
        let staged_owner_bytes = format!(
            "{}\n\n",
            super::writer_owner_record(&operation_id, &owner_id, &digest)
        );
        std::fs::write(&staged_owner_path, &staged_owner_bytes)
            .expect("write malformed staged owner");

        let script = super::writer_lock_takeover_script(
            &lock_root.to_string_lossy(),
            &remote_root_prefix.to_string_lossy(),
            &journal_parent.to_string_lossy(),
            &operation_id,
            &owner_id,
            &digest,
        );
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("toybox() {{ command \"$@\"; }}\n{script}"))
            .output()
            .expect("run owner takeover script");

        assert!(
            !output.status.success(),
            "takeover accepted an owner record with extra trailing newlines"
        );
        assert!(!lock_root.join("active").exists());
        assert_eq!(
            std::fs::read(&staged_owner_path).expect("staged owner remains intact"),
            staged_owner_bytes.as_bytes()
        );
    }

    #[cfg(unix)]
    #[test]
    fn quiescent_pre_cleanup_owner_takeover_preserves_remote_evidence() {
        let temporary = tempfile::tempdir().expect("create local takeover fixture");
        let lock_root = temporary.path().join("writer-lock");
        let journal_parent = temporary.path().join("journal");
        let remote_root_prefix = temporary.path().join("remote-helper-");
        let operation_id = format!("rom-{}", "a".repeat(32));
        let stale_owner_id = format!("writer-{}", "b".repeat(64));
        let replacement_operation_id = format!("rom-{}", "d".repeat(32));
        let replacement_owner_id = format!("writer-{}", "c".repeat(64));
        let stale_remote_root = temporary
            .path()
            .join(format!("remote-helper-{operation_id}"));
        let transaction = serde_json::json!({
            "operationId": operation_id,
            "writerOwnerId": stale_owner_id,
        })
        .to_string();
        let digest = super::transaction_record_digest(&transaction);
        let journal = journal_parent.join(&operation_id);
        let active_owner_dir = lock_root.join("active");
        let retired_owner_dir = temporary
            .path()
            .join(format!("writer-lock.retired-owner-{stale_owner_id}"));
        std::fs::create_dir_all(&active_owner_dir).expect("create active stale owner");
        std::fs::create_dir_all(&journal).expect("create stale owner journal");
        std::fs::write(
            active_owner_dir.join("owner.v1"),
            format!(
                "{}\n",
                super::writer_owner_record(&operation_id, &stale_owner_id, &digest)
            ),
        )
        .expect("write stale owner identity");
        std::fs::write(journal.join("transaction.v1"), format!("{transaction}\n"))
            .expect("write admitted transaction");

        let bootstrap_id = format!("{operation_id}-bootstrap");
        let publication_id = format!("{operation_id}-f000001");
        for (invocation_id, phase) in [
            (&bootstrap_id, "bootstrap"),
            (&publication_id, "publish-file"),
        ] {
            std::fs::write(
                journal.join(format!("invocation-{invocation_id}.started")),
                format!(
                    "{}\n",
                    super::invocation_started_record(
                        &operation_id,
                        &stale_owner_id,
                        &digest,
                        invocation_id,
                        phase,
                    )
                ),
            )
            .expect("write completed invocation dispatch evidence");
            std::fs::write(
                journal.join(format!("invocation-{invocation_id}.terminal")),
                format!(
                    "{}\n",
                    super::invocation_terminal_record(
                        &operation_id,
                        &stale_owner_id,
                        &digest,
                        invocation_id,
                    )
                ),
            )
            .expect("write completed invocation terminal evidence");
        }
        let retained_artifact = stale_remote_root.join("published-file");
        std::fs::create_dir_all(&stale_remote_root).expect("create retained helper root");
        std::fs::write(&retained_artifact, b"retain until separate cleanup")
            .expect("write retained remote artifact");

        let abandoned_operation_id = format!("rom-{}", "e".repeat(32));
        let abandoned_owner_id = format!("writer-{}", "f".repeat(64));
        let abandoned_retired_owner_dir = temporary
            .path()
            .join(format!("writer-lock.retired-owner-{abandoned_owner_id}"));
        let abandoned_transaction = serde_json::json!({
            "operationId": abandoned_operation_id,
            "writerOwnerId": abandoned_owner_id,
        })
        .to_string();
        let abandoned_digest = super::transaction_record_digest(&abandoned_transaction);
        let abandoned_journal = journal_parent.join(&abandoned_operation_id);
        std::fs::create_dir_all(&abandoned_journal).expect("create interrupted takeover journal");
        std::fs::write(
            abandoned_journal.join("transaction.v1"),
            format!("{abandoned_transaction}\\n"),
        )
        .expect("write interrupted takeover transaction");
        let abandoned_bootstrap_id = format!("{abandoned_operation_id}-bootstrap");
        std::fs::write(
            abandoned_journal.join(format!("invocation-{abandoned_bootstrap_id}.started")),
            format!(
                "{}\\n",
                super::invocation_started_record(
                    &abandoned_operation_id,
                    &abandoned_owner_id,
                    &abandoned_digest,
                    &abandoned_bootstrap_id,
                    "bootstrap",
                )
            ),
        )
        .expect("write interrupted bootstrap dispatch evidence");
        let abandoned_stage =
            super::writer_owner_directory(&lock_root.to_string_lossy(), &abandoned_owner_id);
        std::fs::create_dir_all(&abandoned_stage)
            .expect("create staged owner left by failed takeover");
        std::fs::write(
            std::path::Path::new(&abandoned_stage).join("owner.v1"),
            format!(
                "{}\\n",
                super::writer_owner_record(
                    &abandoned_operation_id,
                    &abandoned_owner_id,
                    &abandoned_digest,
                )
            ),
        )
        .expect("write interrupted staged owner identity");

        let replacement_transaction = serde_json::json!({
            "operationId": replacement_operation_id,
            "writerOwnerId": replacement_owner_id,
        })
        .to_string();
        let replacement_digest = super::transaction_record_digest(&replacement_transaction);
        let replacement_journal = journal_parent.join(&replacement_operation_id);
        std::fs::create_dir_all(&replacement_journal)
            .expect("create replacement operation journal");
        std::fs::write(
            replacement_journal.join("transaction.v1"),
            format!("{replacement_transaction}\n"),
        )
        .expect("write replacement transaction");
        let replacement_bootstrap_id = format!("{replacement_operation_id}-bootstrap");
        std::fs::write(
            replacement_journal.join(format!("invocation-{replacement_bootstrap_id}.started")),
            format!(
                "{}\n",
                super::invocation_started_record(
                    &replacement_operation_id,
                    &replacement_owner_id,
                    &replacement_digest,
                    &replacement_bootstrap_id,
                    "bootstrap",
                )
            ),
        )
        .expect("write replacement bootstrap dispatch evidence");
        let replacement_stage =
            super::writer_owner_directory(&lock_root.to_string_lossy(), &replacement_owner_id);
        std::fs::create_dir_all(&replacement_stage).expect("prepare replacement owner directory");
        std::fs::write(
            std::path::Path::new(&replacement_stage).join("owner.v1"),
            format!(
                "{}\n",
                super::writer_owner_record(
                    &replacement_operation_id,
                    &replacement_owner_id,
                    &replacement_digest,
                )
            ),
        )
        .expect("write replacement owner identity");

        let script = super::writer_lock_takeover_script(
            &lock_root.to_string_lossy(),
            &remote_root_prefix.to_string_lossy(),
            &journal_parent.to_string_lossy(),
            &replacement_operation_id,
            &replacement_owner_id,
            &replacement_digest,
        );
        let command = format!(
            "toybox() {{ if [ \"$1\" = sha256sum ]; then shift; command sha256sum \"$@\"; else command \"$@\"; fi; }}\n{script}"
        );
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(command)
            .output()
            .expect("run owner transition under local fixture");

        assert!(
            output.status.success(),
            "quiescent pre-cleanup owner was not retired (status {:?}): {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(lock_root.join("active/owner.v1"))
                .expect("replacement owner active"),
            format!(
                "{}\n",
                super::writer_owner_record(
                    &replacement_operation_id,
                    &replacement_owner_id,
                    &replacement_digest,
                )
            )
        );
        assert_eq!(
            std::fs::read_to_string(retired_owner_dir.join("owner.v1"))
                .expect("stale owner evidence remains interpretable"),
            format!(
                "{}\n",
                super::writer_owner_record(&operation_id, &stale_owner_id, &digest)
            )
        );
        assert_eq!(
            std::fs::read_to_string(abandoned_retired_owner_dir.join("owner.v1"))
                .expect("abandoned stage evidence remains interpretable"),
            format!(
                "{}\\n",
                super::writer_owner_record(
                    &abandoned_operation_id,
                    &abandoned_owner_id,
                    &abandoned_digest,
                )
            )
        );
        assert!(abandoned_journal
            .join(format!("invocation-{abandoned_bootstrap_id}.started"))
            .exists());
        assert!(!abandoned_journal
            .join(format!("invocation-{abandoned_bootstrap_id}.terminal"))
            .exists());
        assert!(!std::path::Path::new(&abandoned_stage).exists());
        assert_eq!(
            std::fs::read(&retained_artifact).expect("remote artifacts remain untouched"),
            b"retain until separate cleanup"
        );
        assert!(!journal.join("terminal.v1").exists());
        assert!(!journal.join("cleanup.started").exists());
        assert!(!std::path::Path::new(&replacement_stage).exists());
    }

    #[cfg(unix)]
    #[test]
    fn remote_writer_owner_probe_parses_one_exact_record_without_mutating_remote_state() {
        let operation_id = format!("rom-{}", "a".repeat(32));
        let owner_id = format!("writer-{}", "b".repeat(64));
        let transaction_digest = "c".repeat(64);
        let command = super::remote_writer_owner_probe_command("/data/local/tmp/writer-lock");
        assert!(
            super::super::adb_protocol::host_service_frame(&format!("shell,v2,raw:{command}"))
                .is_ok(),
            "owner probe must fit in a valid ADB service frame"
        );
        assert!(command.contains("cat '/data/local/tmp/writer-lock/active/owner.v1'"));
        assert!(!command.contains("mkdir"));
        assert!(!command.contains("rm "));
        assert!(!command.contains("mv "));

        assert_eq!(super::parse_remote_writer_owner("NONE\n").unwrap(), None);
        assert_eq!(
            super::parse_remote_writer_owner(&format!(
                "OWNER {operation_id} {owner_id} {transaction_digest}\n"
            ))
            .unwrap(),
            Some(super::RemoteWriterOwner {
                operation_id: operation_id.clone(),
                owner_id: owner_id.clone(),
                transaction_digest: transaction_digest.clone(),
            })
        );
        assert!(super::parse_remote_writer_owner(&format!(
            "OWNER {operation_id} {owner_id} {transaction_digest}\nextra\n"
        ))
        .is_err());
        assert!(super::parse_remote_writer_owner(&format!(
            "OWNER {operation_id}  {owner_id} {transaction_digest}\n"
        ))
        .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn stale_owner_takeover_preserves_a_settled_interrupted_publish() {
        let temporary = tempfile::tempdir().expect("create interrupted-owner fixture");
        let lock_root = temporary.path().join("writer-lock");
        let journal_parent = temporary.path().join("journal");
        let remote_root_prefix = temporary.path().join("remote-helper-");
        let operation_id = format!("rom-{}", "a".repeat(32));
        let owner_id = format!("writer-{}", "b".repeat(64));
        let replacement_operation_id = format!("rom-{}", "c".repeat(32));
        let replacement_owner_id = format!("writer-{}", "d".repeat(64));
        let transaction = serde_json::json!({
            "operationId": operation_id,
            "writerOwnerId": owner_id,
        })
        .to_string();
        let digest = super::transaction_record_digest(&transaction);
        let journal = journal_parent.join(&operation_id);
        let active_owner = lock_root.join("active");
        std::fs::create_dir_all(&active_owner).expect("create retained owner");
        std::fs::create_dir_all(&journal).expect("create retained journal");
        std::fs::write(
            active_owner.join("owner.v1"),
            format!(
                "{}\n",
                super::writer_owner_record(&operation_id, &owner_id, &digest)
            ),
        )
        .expect("write retained owner record");
        std::fs::write(journal.join("transaction.v1"), format!("{transaction}\n"))
            .expect("write retained transaction");
        let bootstrap_id = format!("{operation_id}-bootstrap");
        let id = &bootstrap_id;
        let phase = "bootstrap";
        std::fs::write(
            journal.join(format!("invocation-{id}.started")),
            format!(
                "{}\n",
                super::invocation_started_record(&operation_id, &owner_id, &digest, id, phase)
            ),
        )
        .expect("write bootstrap dispatch record");
        std::fs::write(
            journal.join(format!("invocation-{id}.terminal")),
            format!(
                "{}\n",
                super::invocation_terminal_record(&operation_id, &owner_id, &digest, id)
            ),
        )
        .expect("write bootstrap terminal record");
        let interrupted_id = format!("{operation_id}-f000000");
        std::fs::write(
            journal.join(format!("invocation-{interrupted_id}.started")),
            format!(
                "{}\n",
                super::invocation_started_record(
                    &operation_id,
                    &owner_id,
                    &digest,
                    &interrupted_id,
                    "publish-file",
                )
            ),
        )
        .expect("write interrupted publish intent");
        let historical_transaction_record =
            std::fs::read(journal.join("transaction.v1")).expect("read historical transaction");
        let historical_publish_intent =
            std::fs::read(journal.join(format!("invocation-{interrupted_id}.started")))
                .expect("read historical publish intent");

        let replacement_transaction = serde_json::json!({
            "operationId": replacement_operation_id,
            "writerOwnerId": replacement_owner_id,
        })
        .to_string();
        let replacement_digest = super::transaction_record_digest(&replacement_transaction);
        let replacement_journal = journal_parent.join(&replacement_operation_id);
        std::fs::create_dir_all(&replacement_journal).expect("create replacement journal");
        std::fs::write(
            replacement_journal.join("transaction.v1"),
            format!("{replacement_transaction}\n"),
        )
        .expect("write replacement transaction");
        let replacement_bootstrap_id = format!("{replacement_operation_id}-bootstrap");
        std::fs::write(
            replacement_journal.join(format!("invocation-{replacement_bootstrap_id}.started")),
            format!(
                "{}\n",
                super::invocation_started_record(
                    &replacement_operation_id,
                    &replacement_owner_id,
                    &replacement_digest,
                    &replacement_bootstrap_id,
                    "bootstrap",
                )
            ),
        )
        .expect("write replacement bootstrap dispatch");
        let staged_owner =
            super::writer_owner_directory(&lock_root.to_string_lossy(), &replacement_owner_id);
        std::fs::create_dir_all(&staged_owner).expect("stage replacement owner");
        std::fs::write(
            std::path::Path::new(&staged_owner).join("owner.v1"),
            format!(
                "{}\n",
                super::writer_owner_record(
                    &replacement_operation_id,
                    &replacement_owner_id,
                    &replacement_digest,
                )
            ),
        )
        .expect("write replacement owner record");

        let run_script = |script: String| {
            let command = format!(
                "toybox() {{ if [ \"$1\" = sha256sum ]; then shift; command -v sha256sum >/dev/null 2>&1; command sha256sum \"$@\"; else command \"$@\"; fi; }}\n{script}"
            );
            std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(command)
                .output()
                .expect("run owner transition fixture")
        };
        let script_without_proof = super::writer_lock_takeover_script(
            &lock_root.to_string_lossy(),
            &remote_root_prefix.to_string_lossy(),
            &journal_parent.to_string_lossy(),
            &replacement_operation_id,
            &replacement_owner_id,
            &replacement_digest,
        );
        let refused = run_script(script_without_proof);
        assert_eq!(refused.status.code(), Some(157));
        assert!(active_owner.join("owner.v1").exists());

        for mismatched_proof in [
            super::SettledRemoteOwnerProof {
                operation_id: format!("rom-{}", "e".repeat(32)),
                owner_id: owner_id.clone(),
                transaction_digest: digest.clone(),
            },
            super::SettledRemoteOwnerProof {
                operation_id: operation_id.clone(),
                owner_id: format!("writer-{}", "e".repeat(64)),
                transaction_digest: digest.clone(),
            },
            super::SettledRemoteOwnerProof {
                operation_id: operation_id.clone(),
                owner_id: owner_id.clone(),
                transaction_digest: "e".repeat(64),
            },
        ] {
            let mismatched_script = super::writer_lock_takeover_script_with_proof(
                &lock_root.to_string_lossy(),
                &remote_root_prefix.to_string_lossy(),
                &journal_parent.to_string_lossy(),
                &replacement_operation_id,
                &replacement_owner_id,
                &replacement_digest,
                Some(&mismatched_proof),
            );
            assert_eq!(run_script(mismatched_script).status.code(), Some(157));
            assert!(active_owner.join("owner.v1").exists());
        }

        let settled_proof = super::SettledRemoteOwnerProof {
            operation_id: operation_id.clone(),
            owner_id: owner_id.clone(),
            transaction_digest: digest.clone(),
        };
        let script = super::writer_lock_takeover_script_with_proof(
            &lock_root.to_string_lossy(),
            &remote_root_prefix.to_string_lossy(),
            &journal_parent.to_string_lossy(),
            &replacement_operation_id,
            &replacement_owner_id,
            &replacement_digest,
            Some(&settled_proof),
        );
        let output = run_script(script);

        assert!(
            output.status.success(),
            "a settled interrupted publish should permit stale-owner retirement: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            temporary
                .path()
                .join(format!("writer-lock.retired-owner-{owner_id}"))
                .join("owner.v1")
                .exists(),
            "the prior owner evidence must remain available"
        );
        assert!(journal
            .join(format!("invocation-{interrupted_id}.started"))
            .exists());
        assert_eq!(
            std::fs::read(journal.join("transaction.v1"))
                .expect("historical transaction remains available"),
            historical_transaction_record
        );
        assert_eq!(
            std::fs::read(journal.join(format!("invocation-{interrupted_id}.started")))
                .expect("historical publish intent remains available"),
            historical_publish_intent
        );
        assert!(
            !journal
                .join(format!("invocation-{interrupted_id}.terminal"))
                .exists(),
            "takeover must not fabricate an invocation terminal"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stale_owner_takeover_requires_complete_evidence_and_moves_only_that_owner() {
        for (
            complete_evidence,
            artifact_outcome,
            stale_root_reappeared,
            unexpected_entry,
            legacy_encoding,
            mixed_legacy_later_records,
            extra_owner_newline,
            extra_transaction_newline,
            missing_transaction_newline,
            publish_terminal_tail,
        ) in [
            (
                true,
                "cleaned",
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                Some("1"),
            ),
            (
                true,
                "cleaned",
                false,
                false,
                true,
                false,
                false,
                false,
                false,
                Some("1"),
            ),
            (
                true,
                "cleaned",
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                Some("256"),
            ),
            (
                true,
                "cleaned",
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                Some("1 lock=retained"),
            ),
            (
                true,
                "cleaned",
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                Some("1 lock=released"),
            ),
            (
                true, "cleaned", false, false, false, false, false, false, false, None,
            ),
            (
                true, "pending", false, false, false, false, false, false, false, None,
            ),
            (
                false, "cleaned", false, false, false, false, false, false, false, None,
            ),
            (
                false, "pending", false, false, false, false, false, false, false, None,
            ),
            (
                true, "cleaned", true, false, false, false, false, false, false, None,
            ),
            (
                true, "cleaned", false, true, false, false, false, false, false, None,
            ),
            (
                true, "cleaned", false, false, true, false, false, false, false, None,
            ),
            (
                true, "cleaned", false, false, true, false, true, false, false, None,
            ),
            (
                true, "cleaned", false, false, true, true, false, false, false, None,
            ),
            (
                true, "cleaned", false, false, false, false, false, true, false, None,
            ),
            (
                true, "cleaned", false, false, false, false, false, false, true, None,
            ),
        ] {
            let persisted = |record: &str, use_legacy_encoding: bool| {
                if use_legacy_encoding {
                    format!("{record}\\n")
                } else {
                    format!("{record}\n")
                }
            };
            let legacy_later_records = legacy_encoding && !mixed_legacy_later_records;
            let temporary = tempfile::tempdir().expect("create local takeover fixture");
            let lock_root = temporary.path().join("writer-lock");
            let journal_parent = temporary.path().join("journal");
            let remote_root_prefix = temporary.path().join("remote-helper-");
            let operation_id = format!("rom-{}", "a".repeat(32));
            let stale_owner_id = format!("writer-{}", "b".repeat(64));
            let replacement_operation_id = format!("rom-{}", "d".repeat(32));
            let replacement_owner_id = format!("writer-{}", "c".repeat(64));
            let stale_remote_root = temporary
                .path()
                .join(format!("remote-helper-{operation_id}"));
            let transaction = serde_json::json!({
                "operationId": operation_id,
                "writerOwnerId": stale_owner_id,
            })
            .to_string();
            let transaction_bytes = if legacy_encoding {
                persisted(&transaction, true)
            } else if extra_transaction_newline {
                format!("{transaction}\n\n")
            } else if missing_transaction_newline {
                transaction.clone()
            } else {
                format!("{transaction}\n")
            };
            let digest = if legacy_encoding {
                super::transaction_record_digest(&transaction)
            } else {
                hex::encode(Sha256::digest(transaction_bytes.as_bytes()))
            };
            let journal = journal_parent.join(&operation_id);
            let active_owner_dir = lock_root.join("active");
            std::fs::create_dir_all(&active_owner_dir).expect("create active stale owner");
            std::fs::create_dir_all(&journal).expect("create stale owner journal");
            let mut stale_owner_bytes = persisted(
                &super::writer_owner_record(&operation_id, &stale_owner_id, &digest),
                legacy_encoding,
            );
            if extra_owner_newline {
                stale_owner_bytes.push('\n');
            }
            std::fs::write(active_owner_dir.join("owner.v1"), &stale_owner_bytes)
                .expect("write stale owner identity");
            std::fs::write(journal.join("transaction.v1"), transaction_bytes)
                .expect("write admitted transaction");
            std::fs::write(
                journal.join("terminal.v1"),
                persisted(
                    &format!(
                        "QUIESCENT {operation_id} {stale_owner_id} {digest} {artifact_outcome}"
                    ),
                    legacy_later_records,
                ),
            )
            .expect("write transaction terminal");
            let retained_artifact = stale_remote_root.join("unresolved-publication");
            if artifact_outcome == "pending" || stale_root_reappeared {
                std::fs::create_dir_all(&stale_remote_root)
                    .expect("create retained remote artifacts");
                std::fs::write(&retained_artifact, b"preserve until separately reviewed")
                    .expect("write retained remote artifact");
            }

            let bootstrap_id = format!("{operation_id}-bootstrap");
            let cleanup_id = format!("{operation_id}-cleanup");
            std::fs::write(
                journal.join(format!("invocation-{bootstrap_id}.started")),
                persisted(
                    &super::invocation_started_record(
                        &operation_id,
                        &stale_owner_id,
                        &digest,
                        &bootstrap_id,
                        "bootstrap",
                    ),
                    legacy_later_records,
                ),
            )
            .expect("write bootstrap dispatch evidence");
            std::fs::write(
                journal.join(format!("invocation-{bootstrap_id}.terminal")),
                persisted(
                    &super::invocation_terminal_record(
                        &operation_id,
                        &stale_owner_id,
                        &digest,
                        &bootstrap_id,
                    ),
                    legacy_later_records,
                ),
            )
            .expect("write bootstrap terminal evidence");

            if let Some(terminal_tail) = publish_terminal_tail {
                let publish_id = format!("{operation_id}-f000001");
                std::fs::write(
                    journal.join(format!("invocation-{publish_id}.started")),
                    persisted(
                        &super::invocation_started_record(
                            &operation_id,
                            &stale_owner_id,
                            &digest,
                            &publish_id,
                            "publish-file",
                        ),
                        legacy_later_records,
                    ),
                )
                .expect("write publish dispatch evidence");
                std::fs::write(
                    journal.join(format!("invocation-{publish_id}.terminal")),
                    persisted(
                        &format!(
                            "TERMINAL {operation_id} {stale_owner_id} {digest} {publish_id} {terminal_tail}"
                        ),
                        legacy_later_records,
                    ),
                )
                .expect("write publish terminal evidence");
            }

            if complete_evidence {
                std::fs::write(
                    journal.join("cleanup.started"),
                    persisted(
                        &format!("CLEANUP_STARTED {operation_id} {stale_owner_id} {digest}"),
                        legacy_later_records,
                    ),
                )
                .expect("write cleanup evidence");
                std::fs::write(
                    journal.join(format!("invocation-{cleanup_id}.started")),
                    persisted(
                        &super::invocation_started_record(
                            &operation_id,
                            &stale_owner_id,
                            &digest,
                            &cleanup_id,
                            "cleanup",
                        ),
                        legacy_later_records,
                    ),
                )
                .expect("write cleanup dispatch evidence");
                std::fs::write(
                    journal.join(format!("invocation-{cleanup_id}.terminal")),
                    persisted(
                        &format!(
                            "{} lock=released",
                            super::invocation_terminal_record(
                                &operation_id,
                                &stale_owner_id,
                                &digest,
                                &cleanup_id,
                            )
                        ),
                        legacy_later_records,
                    ),
                )
                .expect("write cleanup terminal evidence");
            }

            if unexpected_entry {
                std::fs::write(
                    journal.join("invocation-unexpected.temporary"),
                    b"unrecognized",
                )
                .expect("write unexpected journal record");
            }
            let replacement_transaction = serde_json::json!({
                "operationId": replacement_operation_id,
                "writerOwnerId": replacement_owner_id,
            })
            .to_string();
            let replacement_digest = super::transaction_record_digest(&replacement_transaction);
            let replacement_journal = journal_parent.join(&replacement_operation_id);
            std::fs::create_dir_all(&replacement_journal)
                .expect("create replacement operation journal");
            std::fs::write(
                replacement_journal.join("transaction.v1"),
                format!("{replacement_transaction}\n"),
            )
            .expect("write replacement transaction");
            let replacement_bootstrap_id = format!("{replacement_operation_id}-bootstrap");
            std::fs::write(
                replacement_journal.join(format!("invocation-{replacement_bootstrap_id}.started")),
                format!(
                    "{}\n",
                    super::invocation_started_record(
                        &replacement_operation_id,
                        &replacement_owner_id,
                        &replacement_digest,
                        &replacement_bootstrap_id,
                        "bootstrap",
                    )
                ),
            )
            .expect("write replacement bootstrap dispatch evidence");
            let replacement_stage =
                super::writer_owner_directory(&lock_root.to_string_lossy(), &replacement_owner_id);
            std::fs::create_dir_all(&replacement_stage)
                .expect("prepare replacement owner directory");
            std::fs::write(
                std::path::Path::new(&replacement_stage).join("owner.v1"),
                format!(
                    "{}\n",
                    super::writer_owner_record(
                        &replacement_operation_id,
                        &replacement_owner_id,
                        &replacement_digest,
                    )
                ),
            )
            .expect("write replacement owner identity");

            let script = super::writer_lock_takeover_script(
                &lock_root.to_string_lossy(),
                &remote_root_prefix.to_string_lossy(),
                &journal_parent.to_string_lossy(),
                &replacement_operation_id,
                &replacement_owner_id,
                &replacement_digest,
            );
            let command = format!(
            "toybox() {{ if [ \"$1\" = sha256sum ]; then shift; if command -v sha256sum >/dev/null 2>&1; then command sha256sum \"$@\"; else shasum -a 256 \"$@\"; fi; else command \"$@\"; fi; }}\n{script}"
        );
            let output = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(command)
                .output()
                .expect("run owner transition under local fixture");

            let retired_owner_dir = temporary
                .path()
                .join(format!("writer-lock.retired-owner-{stale_owner_id}"));
            let publish_status_is_valid = publish_terminal_tail.is_none_or(|tail| {
                matches!(tail.parse::<u16>(), Ok(code) if code <= 255 && tail == code.to_string())
            });
            if complete_evidence
                && !stale_root_reappeared
                && !unexpected_entry
                && !extra_owner_newline
                && !extra_transaction_newline
                && !missing_transaction_newline
                && publish_status_is_valid
            {
                assert!(
                    output.status.success(),
                    "complete evidence did not permit owner transition (status {:?}): {}",
                    output.status.code(),
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(
                    std::fs::read_to_string(lock_root.join("active/owner.v1"))
                        .expect("replacement owner is active"),
                    format!(
                        "{}\n",
                        super::writer_owner_record(
                            &replacement_operation_id,
                            &replacement_owner_id,
                            &replacement_digest,
                        )
                    )
                );
                assert_eq!(
                    std::fs::read_to_string(retired_owner_dir.join("owner.v1"))
                        .expect("stale owner evidence remains interpretable"),
                    persisted(
                        &super::writer_owner_record(&operation_id, &stale_owner_id, &digest),
                        legacy_encoding
                    )
                );
                assert!(!std::path::Path::new(&replacement_stage).exists());
                if artifact_outcome == "pending" {
                    assert_eq!(
                        std::fs::read(&retained_artifact)
                            .expect("stale artifact remains untouched"),
                        b"preserve until separately reviewed"
                    );
                } else {
                    assert!(
                        !stale_remote_root.exists(),
                        "cleaned outcome retains no stale helper root"
                    );
                }
                let helper_root = if artifact_outcome == "pending" {
                    "present"
                } else {
                    "absent"
                };
                let helper_artifacts = if helper_root == "present" {
                    "complete"
                } else {
                    "absent"
                };
                let status = format!(
            "READY query-stale\nJOURNAL {operation_id} owner={stale_owner_id} lock=retired writer=idle terminal={artifact_outcome} helpers=complete cleanupInvocation=complete cleanupLock=retained helperRoot={helper_root} helperArtifacts={helper_artifacts} foreignStagedOwners=none transaction={digest}\n"
        );
                let artifact_cleanup = if artifact_outcome == "pending" {
                    super::RemoteArtifactCleanup::Pending
                } else {
                    super::RemoteArtifactCleanup::Cleaned
                };
                assert_eq!(
                    super::parse_remote_journal_status(
                        &status,
                        "query-stale",
                        &operation_id,
                        &stale_owner_id,
                        &digest,
                    )
                    .unwrap(),
                    Some(super::RemoteJournalObservation {
                        artifact_cleanup,
                        recovery_artifact_cleanup: super::RemoteRecoveryArtifactCleanup::NotCreated,
                        writer_lock_disposition: super::RemoteWriterLockDisposition::Released,
                    }),
                    "settled device outcome and retained artifacts remain separate"
                );
            } else {
                assert!(
                    !output.status.success(),
                    "incomplete journal authorized takeover (extra transaction newline={extra_transaction_newline}, missing transaction newline={missing_transaction_newline}, extra owner newline={extra_owner_newline})"
                );
                assert_eq!(
                    std::fs::read(active_owner_dir.join("owner.v1"))
                        .expect("stale owner remains active after rejected takeover"),
                    stale_owner_bytes.as_bytes().to_vec()
                );
                assert!(!retired_owner_dir.exists());
                assert!(std::path::Path::new(&replacement_stage).exists());
                if artifact_outcome == "pending" || stale_root_reappeared {
                    assert_eq!(
                        std::fs::read(&retained_artifact)
                            .expect("rejected takeover preserves uncertain remote artifact"),
                        b"preserve until separately reviewed"
                    );
                }
            }
        }
    }

    #[test]
    fn settled_reconciliation_requires_durable_writer_lock_release_proof() {
        let without_release_proof = serde_json::json!({
            "settlementCompleted": true,
            "alreadySettled": true,
            "remoteReconciliationLockReleased": true,
            "remoteArtifactCleanup": "cleaned",
        });
        assert_eq!(super::reconciliation_exit_code(&without_release_proof), 1);

        let with_release_proof = serde_json::json!({
            "settlementCompleted": true,
            "alreadySettled": true,
            "remoteReconciliationLockReleased": true,
            "remoteWriterLockDisposition": "released",
            "remoteArtifactCleanup": "cleaned",
        });
        assert_eq!(super::reconciliation_exit_code(&with_release_proof), 0);

        let no_lock_was_created = serde_json::json!({
            "settlementCompleted": true,
            "alreadySettled": true,
            "remoteWriterLockDisposition": "not_created",
            "remoteArtifactCleanup": "not_created",
        });
        assert_eq!(super::reconciliation_exit_code(&no_lock_was_created), 0);
    }

    #[test]
    fn restricted_candidate_identity_requires_qualification_provenance() {
        let valid = r#"{"appVersion":"1.0.0","gitCommit":"0123456789abcdef0123456789abcdef01234567","materialBuildDigest":"sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","realExecutionEnabled":true,"qualificationContract":1}"#;
        assert!(RomEffect::restricted_candidate_identity_is_valid(valid));
        assert!(!RomEffect::restricted_candidate_identity_is_valid("{}"));
        assert!(!RomEffect::restricted_candidate_identity_is_valid(
            &valid.replace(
                "\"realExecutionEnabled\":true",
                "\"realExecutionEnabled\":false"
            )
        ));
        assert!(!RomEffect::restricted_candidate_identity_is_valid(
            &valid.replace("\"qualificationContract\":1", "\"qualificationContract\":2")
        ));
        assert!(!RomEffect::restricted_candidate_identity_is_valid(
            &valid.replace("0123456789abcdef0123456789abcdef01234567", "not-a-commit")
        ));
    }

    use super::cli_test_server::{FakeAdbServer, ServerBehavior};
    use super::*;

    fn copy_catalog_tree(source: &Path, destination: &Path) {
        std::fs::create_dir_all(destination).unwrap();
        for entry in std::fs::read_dir(source).unwrap() {
            let entry = entry.unwrap();
            let source_path = entry.path();
            let destination_path = destination.join(entry.file_name());
            let metadata = std::fs::symlink_metadata(&source_path).unwrap();
            assert!(!metadata.file_type().is_symlink());
            if metadata.is_dir() {
                copy_catalog_tree(&source_path, &destination_path);
            } else {
                std::fs::copy(source_path, destination_path).unwrap();
            }
        }
    }

    fn catalog_source_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../authored")
    }

    #[test]
    fn build_profile_catalog_digest_matches_runtime_catalog_digest() {
        let expected = env!("EMUCHEF_AUTHORED_CATALOG_SHA256");
        let actual = crate::catalog_source::compute_catalog_sha256(&catalog_source_root()).unwrap();

        assert_eq!(expected, actual);
    }

    #[test]
    fn development_profile_catalog_is_resolved_from_build_workspace() {
        let temporary = tempfile::tempdir().unwrap();
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        let executable = workspace.join("target/release/emuchef");

        let resolved = resolve_authored_profile_catalog_root(
            &executable,
            temporary.path(),
            env!("EMUCHEF_AUTHORED_CATALOG_SHA256"),
        )
        .unwrap();

        assert_eq!(resolved, workspace.join("authored"));
    }

    #[test]
    fn packaged_profile_catalog_is_bound_to_build_digest() {
        let temporary = tempfile::tempdir().unwrap();
        let app_contents = temporary.path().join("EmuChef.app/Contents");
        let executable = app_contents.join("MacOS/emuchef");
        let packaged_catalog = app_contents.join("Resources/catalog");
        copy_catalog_tree(&catalog_source_root(), &packaged_catalog);

        let resolved = resolve_authored_profile_catalog_root(
            &executable,
            temporary.path(),
            env!("EMUCHEF_AUTHORED_CATALOG_SHA256"),
        )
        .unwrap();

        assert_eq!(resolved, packaged_catalog);
    }

    #[test]
    fn packaged_profile_catalog_digest_mismatch_fails_without_workspace_fallback() {
        let temporary = tempfile::tempdir().unwrap();
        let app_contents = temporary.path().join("EmuChef.app/Contents");
        let executable = app_contents.join("MacOS/emuchef");
        let packaged_catalog = app_contents.join("Resources/catalog");
        copy_catalog_tree(&catalog_source_root(), &packaged_catalog);
        let profile = packaged_catalog.join("device_profiles/konkr.pocket_advance.yaml");
        let mut contents = std::fs::read(&profile).unwrap();
        contents.push(b'\n');
        std::fs::write(profile, contents).unwrap();

        let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        assert!(resolve_authored_profile_catalog_root(
            &executable,
            &workspace,
            env!("EMUCHEF_AUTHORED_CATALOG_SHA256"),
        )
        .is_err());
    }

    #[test]
    fn development_profile_catalog_resolution_rejects_changed_content() {
        let temporary = tempfile::tempdir().unwrap();
        let workspace = temporary.path().join("workspace");
        let authored = workspace.join("authored");
        copy_catalog_tree(&catalog_source_root(), &authored);
        let crate_directory = workspace.join("crates/emuchef-rust-backend");
        std::fs::create_dir_all(&crate_directory).unwrap();
        std::fs::write(crate_directory.join("Cargo.toml"), "[package]\n").unwrap();
        let profile = authored.join("device_profiles/konkr.pocket_advance.yaml");
        let mut contents = std::fs::read(&profile).unwrap();
        contents.push(b'\n');
        std::fs::write(profile, contents).unwrap();
        let executable = workspace.join("target/release/emuchef");

        assert!(resolve_authored_profile_catalog_root(
            &executable,
            &workspace,
            env!("EMUCHEF_AUTHORED_CATALOG_SHA256"),
        )
        .is_err());
    }

    #[test]
    fn operation_inspection_options_accept_only_safe_ids() {
        let options = parse_cli_options(&["--operation-id".to_owned(), "rom-op_1".to_owned()])
            .expect("valid operation id");
        assert_eq!(options.operation_id.as_deref(), Some("rom-op_1"));
        assert!(parse_cli_options(&["--operation-id".to_owned(), "../rom".to_owned()]).is_err());
    }

    #[test]
    fn helper_bootstrap_waits_for_the_exact_commit_before_device_writes() {
        let command = bootstrap_command(
            "/data/local/tmp/emuchef-rom-op",
            "/data/local/tmp/emuchef-rom-op/copy-commit",
            "/data/local/tmp/emuchef-rom-op/journal",
            ROM_WRITER_LOCK_PATH,
            "writer-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "/data/local/tmp/.emuchef-rom-journals/op",
            "op",
            "op-bootstrap",
            r#"{"operationId":"op","sourceManifestSha256":"abc"}"#,
            &"a".repeat(64),
            "arm64-v8a",
        );
        let ready = command.find("READY op-bootstrap").unwrap();
        let read = command.find("IFS= read -r commit").unwrap();
        let check = command.find("COMMIT op-bootstrap").unwrap();
        let create = command.find("toybox mkdir").unwrap();
        let write = command.find("toybox cat >").unwrap();

        assert!(ready < read && read < check && check < create && create < write);
    }

    #[test]
    fn helper_bootstrap_persists_newline_delimited_recovery_records() {
        let command = bootstrap_command(
            "/data/local/tmp/emuchef-rom-op",
            "/data/local/tmp/emuchef-rom-op/copy-commit",
            "/data/local/tmp/emuchef-rom-op/journal",
            ROM_WRITER_LOCK_PATH,
            "writer-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "/data/local/tmp/.emuchef-rom-journals/op",
            "op",
            "op-bootstrap",
            r#"{"operationId":"op","sourceManifestSha256":"abc"}"#,
            &"a".repeat(64),
            "arm64-v8a",
        );

        for record_path in [
            "transaction.v1.tmp",
            "invocation-op-bootstrap.started.tmp",
            "owner.v1.tmp",
            "invocation-op-bootstrap.terminal.tmp",
        ] {
            let record_write = command
                .lines()
                .find(|line| line.contains(record_path))
                .unwrap_or_else(|| panic!("bootstrap command must write {record_path}"));
            assert!(
                record_write.starts_with("printf '%s\\n' "),
                "bootstrap record {record_path} must be written with a real newline delimiter"
            );
        }
        assert!(
            !command.contains("printf '%s\\\\n'"),
            "the generated shell must not print literal backslash-n bytes"
        );
    }

    #[test]
    fn helper_bootstrap_reports_staged_owner_mismatch() {
        let command = writer_lock_takeover_script(
            ROM_WRITER_LOCK_PATH,
            ROM_REMOTE_ROOT_PREFIX,
            ROM_JOURNAL_PARENT_PATH,
            "rom-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "writer-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            &"c".repeat(64),
        );

        assert!(
            command.contains("staged owner record mismatch before lock publication"),
            "non-test execution should explain why bootstrap stopped"
        );
    }

    #[test]
    fn helper_bootstrap_ack_requires_a_valid_root_identity() {
        assert_eq!(
            parse_bootstrap_ack(
                b"READY op-bootstrap\nBOOTSTRAP_OK op-bootstrap 8:91\n",
                "op-bootstrap"
            )
            .unwrap(),
            "8:91"
        );
        assert!(parse_bootstrap_ack(
            b"READY op-bootstrap\nBOOTSTRAP_OK op-bootstrap ../91\n",
            "op-bootstrap"
        )
        .is_err());
    }

    #[test]
    fn device_properties_separate_android_release_from_api_level() {
        let values = parse_device_properties(
            b"SERIAL=device-1\nFINGERPRINT=vendor/device/build\nMANUFACTURER=Vendor\nBRAND=Vendor\nMODEL=Handheld\nPRODUCT=handheld\nDEVICE=handheld\nBOARD=board\nHARDWARE=hardware\nABIS=arm64-v8a\nRELEASE=13.0\nSDK=33\n",
        )
        .unwrap();

        let physical_identity = EmulatorIdentityObservation {
            qemu_marker: "0".to_owned(),
            ..EmulatorIdentityObservation::default()
        };
        let facts = device_facts_from_properties(values, "device-1", &physical_identity).unwrap();

        assert_eq!(facts.android_version, Some(13));
        assert_eq!(facts.android_api_level, Some(33));
    }

    #[test]
    fn device_properties_must_match_selected_transport_serial() {
        let values = parse_device_properties(
            b"SERIAL=other-device\nFINGERPRINT=vendor/device/build\nMANUFACTURER=Vendor\nBRAND=Vendor\nMODEL=Handheld\nPRODUCT=handheld\nDEVICE=handheld\nBOARD=board\nHARDWARE=hardware\nABIS=arm64-v8a\nRELEASE=13\nSDK=33\n",
        )
        .unwrap();

        let physical_identity = EmulatorIdentityObservation {
            qemu_marker: "0".to_owned(),
            ..EmulatorIdentityObservation::default()
        };
        let error =
            device_facts_from_properties(values, "device-1", &physical_identity).unwrap_err();

        assert!(error.contains("serial"), "{error}");
    }

    #[test]
    fn physical_device_requires_explicit_qemu_zero_identity() {
        let response = device_property_response("16", "36", "arm64-v8a");
        let values = parse_device_properties(response.as_bytes()).unwrap();
        assert!(device_facts_from_properties(
            values,
            "device-1",
            &EmulatorIdentityObservation::default()
        )
        .is_err());

        let values = parse_device_properties(response.as_bytes()).unwrap();
        let physical_identity = EmulatorIdentityObservation {
            qemu_marker: "0".to_owned(),
            ..EmulatorIdentityObservation::default()
        };
        assert!(device_facts_from_properties(values, "device-1", &physical_identity).is_ok());
    }

    #[test]
    fn controlled_avd_stable_identity_binds_android_serial_and_avd() {
        let android_serial = "EMULATOR37X3X10X0";
        let response = device_property_response("16", "36", "arm64-v8a")
            .replace("SERIAL=device-1", &format!("SERIAL={android_serial}"));
        let values = parse_device_properties(response.as_bytes()).unwrap();
        let emulator_identity = EmulatorIdentityObservation {
            qemu_marker: "1".to_owned(),
            avd_name: crate::qualification_build::CONTROLLED_ROM_AVD_NAME.to_owned(),
        };

        let facts =
            device_facts_from_properties(values, "emulator-5554", &emulator_identity).unwrap();
        assert_eq!(facts.serial.as_deref(), Some(android_serial));

        let reviewed_identity = stable_target_identity_digest(&facts, &emulator_identity).unwrap();
        let mut substituted_android_identity = facts.clone();
        substituted_android_identity.serial = Some("DIFFERENT-ANDROID-SERIAL".to_owned());
        assert!(reviewed_identity.len() == 64);
        assert!(
            stable_target_identity_digest(&substituted_android_identity, &emulator_identity)
                .is_err()
        );
    }

    #[test]
    fn controlled_avd_requires_exact_fixture_serial_pair() {
        let controlled = EmulatorIdentityObservation {
            qemu_marker: "1".to_owned(),
            avd_name: crate::qualification_build::CONTROLLED_ROM_AVD_NAME.to_owned(),
        };
        let other_avd = EmulatorIdentityObservation {
            avd_name: "another-avd".to_owned(),
            ..controlled.clone()
        };
        let expected_response = device_property_response("16", "36", "arm64-v8a").replace(
            "SERIAL=device-1",
            &format!(
                "SERIAL={}",
                crate::qualification_build::CONTROLLED_ROM_ANDROID_SERIAL
            ),
        );
        let values = parse_device_properties(expected_response.as_bytes()).unwrap();
        assert!(device_facts_from_properties(
            values,
            crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL,
            &controlled
        )
        .is_ok());

        let invalid_pairs = [
            (
                crate::qualification_build::CONTROLLED_ROM_ANDROID_SERIAL,
                "emulator-5556",
                controlled.clone(),
            ),
            (
                "DIFFERENT-ANDROID-SERIAL",
                crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL,
                controlled.clone(),
            ),
            (
                crate::qualification_build::CONTROLLED_ROM_ANDROID_SERIAL,
                crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL,
                other_avd,
            ),
            (
                "device-1",
                "device-1",
                EmulatorIdentityObservation {
                    qemu_marker: "1".to_owned(),
                    avd_name: "unrecognized-avd".to_owned(),
                },
            ),
            (
                crate::qualification_build::CONTROLLED_ROM_ANDROID_SERIAL,
                "device-1",
                controlled.clone(),
            ),
            (
                crate::qualification_build::CONTROLLED_ROM_ANDROID_SERIAL,
                crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL,
                EmulatorIdentityObservation::default(),
            ),
        ];
        for (android_serial, transport_serial, identity) in invalid_pairs {
            let response = device_property_response("16", "36", "arm64-v8a")
                .replace("SERIAL=device-1", &format!("SERIAL={android_serial}"));
            let values = parse_device_properties(response.as_bytes()).unwrap();
            assert!(
                device_facts_from_properties(values, transport_serial, &identity).is_err(),
                "unattested serial pair accepted for {android_serial} / {transport_serial}"
            );
        }
    }

    #[test]
    fn profile_match_does_not_override_disabled_shared_storage_write_capability() {
        let facts = DetectedDeviceFacts {
            serial: Some("device-1".to_owned()),
            manufacturer: Some("ARBOR".to_owned()),
            model: Some("GT78-VN".to_owned()),
            android_version: Some(34),
            ..DetectedDeviceFacts::default()
        };

        let error = require_profile_match("konkr.pocket_advance", &facts).unwrap_err();

        assert!(error.contains("shared storage write"), "{error}");
    }

    fn valid_request() -> RomRequest {
        RomRequest {
            schema_version: 1,
            operation: RomOperation::Add,
            source: std::env::temp_dir(),
            serial: "device-1".to_owned(),
            profile_id: "konkr.pocket_advance".to_owned(),
            setup_location: SetupLocationRequest {
                id: "internal".to_owned(),
                name: "Internal storage".to_owned(),
                volume_kind: VolumeKind::InternalShared,
                volume_identity_token: None,
                relative_path: PathBuf::from("EmuChef"),
            },
            adb_path: None,
        }
    }

    fn test_device_volume(
        identity_token: &str,
        continuity_token: &str,
        kind: crate::device_storage::VolumeKind,
        mount_root: &str,
    ) -> crate::device_storage::DeviceVolume {
        crate::device_storage::DeviceVolume {
            identity_token: identity_token.to_owned(),
            continuity_token: continuity_token.to_owned(),
            kind,
            status: crate::device_storage::VolumeStatus::Available,
            mount_state: crate::device_storage::VolumeMountState::MountedRw,
            setup_location_kind: Some(kind),
            mount_root: Some(mount_root.to_owned()),
            reasons: Vec::new(),
        }
    }

    struct IsolatedCli {
        temporary: tempfile::TempDir,
        home: PathBuf,
        local_app_data: PathBuf,
        xdg_state_home: PathBuf,
        result_path: PathBuf,
    }

    impl IsolatedCli {
        fn new() -> Self {
            let temporary = tempfile::tempdir().unwrap();
            let home = temporary.path().join("home");
            let local_app_data = temporary.path().join("local-app-data");
            let xdg_state_home = temporary.path().join("safety-state");
            let result_path = temporary.path().join("rom-cli-result.json");
            for directory in [&home, &local_app_data, &xdg_state_home] {
                std::fs::create_dir_all(directory).unwrap();
            }
            Self {
                temporary,
                home,
                local_app_data,
                xdg_state_home,
                result_path,
            }
        }

        #[cfg(all(restricted_execution_copy_commit_helper, not(target_os = "windows")))]
        fn runner_sharing_safety_state(&self) -> Self {
            let temporary = tempfile::tempdir().unwrap();
            let result_path = temporary.path().join("rom-cli-result.json");
            Self {
                temporary,
                home: self.home.clone(),
                local_app_data: self.local_app_data.clone(),
                xdg_state_home: self.xdg_state_home.clone(),
                result_path,
            }
        }

        #[cfg(not(target_os = "windows"))]
        fn engine_state_root(&self) -> PathBuf {
            #[cfg(target_os = "linux")]
            {
                self.xdg_state_home.join("emuchef/engine")
            }
            #[cfg(target_os = "macos")]
            {
                self.home.join("Library/Application Support/EmuChef/Engine")
            }
        }
        fn root(&self) -> &Path {
            self.temporary.path()
        }

        fn run(&self, args: &[String], endpoint: Option<std::net::SocketAddr>) -> Value {
            self.run_with_input(args, endpoint, None)
        }

        fn run_with_input(
            &self,
            args: &[String],
            endpoint: Option<std::net::SocketAddr>,
            input: Option<&str>,
        ) -> Value {
            let _ = std::fs::remove_file(&self.result_path);
            let mut child = super::super::test_support::make_child_command(
                &self.home,
                &self.local_app_data,
                &self.xdg_state_home,
            );
            child.stderr(std::process::Stdio::piped());
            child
                .env(super::super::test_support::CHILD_MODE, "rom-cli")
                .env(
                    super::super::test_support::ROM_CLI_ARGS,
                    serde_json::to_string(args).unwrap(),
                )
                .env(super::super::test_support::RESULT_PATH, &self.result_path)
                .env_remove(super::super::test_support::ROM_CLI_TEST_ADB_ENDPOINT)
                .env_remove(super::super::test_support::ROM_CLI_TEST_ADB_SERVER_PID)
                .env_remove(super::super::test_support::ROM_CLI_TEST_ADB_SERVER_EXECUTABLE);
            if let Some(endpoint) = endpoint {
                child
                    .env(
                        super::super::test_support::ROM_CLI_TEST_ADB_ENDPOINT,
                        endpoint.to_string(),
                    )
                    .env(
                        super::super::test_support::ROM_CLI_TEST_ADB_SERVER_PID,
                        std::process::id().to_string(),
                    )
                    .env(
                        super::super::test_support::ROM_CLI_TEST_ADB_SERVER_EXECUTABLE,
                        test_adb_path(),
                    );
            }
            if input.is_some() {
                child.stdin(std::process::Stdio::piped());
            }
            let mut child = child.spawn().unwrap();
            let mut process_stderr = child.stderr.take().expect("ROM CLI stderr is piped");
            let stderr_reader = std::thread::spawn(move || {
                let mut captured = Vec::new();
                std::io::Read::read_to_end(&mut process_stderr, &mut captured)
                    .expect("read ROM CLI process stderr");
                captured
            });
            if let Some(input) = input {
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(input.as_bytes())
                    .unwrap();
            }
            super::super::test_support::wait_for_exit(&mut child);
            child.wait().expect("collect ROM CLI process status");
            let process_stderr = stderr_reader.join().expect("join ROM CLI stderr reader");
            let mut result: Value =
                serde_json::from_slice(&std::fs::read(&self.result_path).unwrap()).unwrap();
            result["processStderr"] =
                serde_json::json!(String::from_utf8_lossy(&process_stderr).into_owned());
            result
        }

        #[cfg(unix)]
        fn install_owner_approval(&self, review: &Value, operation: RomOperation) {
            let path = super::super::rom_approval::test_approval_path(&self.home).unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let record = serde_json::json!({
                "schemaVersion": 1,
                "cliSha256": review["candidateApproval"]["cliSha256"],
                "targetStableIdentitySha256": review["candidateApproval"]["targetStableIdentitySha256"],
                "allowedOperations": [operation_name(operation)],
            });
            std::fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();
        }
    }
    fn run_isolated_cli(args: &[String]) -> Value {
        IsolatedCli::new().run(args, None)
    }

    #[cfg(unix)]
    fn approved_cli_review(
        cli: &IsolatedCli,
        args: &[String],
        endpoint: std::net::SocketAddr,
        input: Option<&str>,
        operation: RomOperation,
    ) -> Value {
        let discovery_result = cli.run_with_input(args, Some(endpoint), input);
        assert_eq!(
            discovery_result["exitCode"], 0,
            "read-only discovery failed: {discovery_result}"
        );
        let discovery: Value =
            serde_json::from_str(discovery_result["stdout"].as_str().unwrap()).unwrap();
        cli.install_owner_approval(&discovery, operation);

        let review_result = cli.run_with_input(args, Some(endpoint), input);
        assert_eq!(
            review_result["exitCode"], 0,
            "approved review failed: {review_result}"
        );
        serde_json::from_str(review_result["stdout"].as_str().unwrap()).unwrap()
    }

    fn write_cli_request(
        cli: &IsolatedCli,
        operation: RomOperation,
        serial: &str,
        adb_path: PathBuf,
    ) -> PathBuf {
        let source = cli.root().join("rom-source");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("game.rom"), b"reviewed ROM bytes").unwrap();

        let mut request = valid_request();
        request.operation = operation;
        request.source = source;
        request.serial = serial.to_owned();
        request.profile_id = "ayaneo.pocket_s_mini".to_owned();
        request.adb_path = Some(adb_path);
        let request_path = cli.root().join("rom-request.json");
        std::fs::write(&request_path, serde_json::to_vec(&request).unwrap()).unwrap();
        request_path
    }

    fn cli_rom_args(operation: RomOperation, request_path: &Path) -> Vec<String> {
        vec![
            "rom".to_owned(),
            operation_name(operation).to_owned(),
            "--request".to_owned(),
            request_path.to_string_lossy().into_owned(),
        ]
    }

    #[cfg(unix)]
    fn run_reviewed_cli_mutation(
        cli: &IsolatedCli,
        server: &FakeAdbServer,
        operation: RomOperation,
        serial: &str,
    ) -> (Value, Value) {
        let request = write_cli_request(cli, operation, serial, test_adb_path());
        run_reviewed_cli_request(cli, server, operation, &request)
    }

    #[cfg(unix)]
    fn run_reviewed_cli_request(
        cli: &IsolatedCli,
        server: &FakeAdbServer,
        operation: RomOperation,
        request: &Path,
    ) -> (Value, Value) {
        let mut review_args = cli_rom_args(operation, request);
        review_args.push("--review-only".to_owned());
        let review = approved_cli_review(cli, &review_args, server.endpoint(), None, operation);
        assert_eq!(
            review["mutationEligible"],
            cfg!(restricted_execution_copy_commit_helper)
        );

        let mut mutation_args = cli_rom_args(operation, request);
        mutation_args.extend([
            "--approve-review".to_owned(),
            review["reviewDigest"].as_str().unwrap().to_owned(),
        ]);
        let mutation = cli.run(&mutation_args, Some(server.endpoint()));
        let outcome: Value = serde_json::from_str(mutation["stdout"].as_str().unwrap()).unwrap();
        (mutation, outcome)
    }

    fn test_adb_path() -> PathBuf {
        std::env::current_exe().unwrap()
    }

    pub(super) fn run_cancellation_test_child() {
        let source =
            super::super::test_support::fixture_directory().join("rom-cancellation-source");
        std::fs::create_dir_all(source.join("assets/subdir")).unwrap();
        std::fs::write(source.join("game.rom"), b"cancelled ROM bytes").unwrap();
        std::fs::write(source.join("assets/subdir/art.bin"), b"cancelled asset").unwrap();
        let serial = crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL;
        let server = FakeAdbServer::start(
            serial,
            ServerBehavior::CancelAfterFirstFilePayload,
            Vec::new(),
        );
        super::super::adb_server::install_test_server(
            server.endpoint(),
            std::process::id(),
            &test_adb_path(),
        )
        .unwrap();

        let mut request = valid_request();
        request.source = source.clone();
        request.serial = serial.to_owned();
        request.profile_id = "ayaneo.pocket_s_mini".to_owned();
        request.adb_path = Some(test_adb_path());
        let reviewed_source =
            crate::executor::copy_commit::ReviewedSourceTree::open(&source).unwrap();
        let effect = RomEffect::prepare_for_operation(
            request,
            reviewed_source,
            next_operation_id().unwrap(),
        )
        .unwrap();
        install_test_approval_for_effect(&effect);

        let mut engine = Engine::open().unwrap();
        let cancellation = engine.cancellation_token();
        server.set_cancellation_token(cancellation.clone());
        let review = engine
            .review_effect(super::super::reviewed::Effect::Rom(Box::new(effect)))
            .unwrap();
        let operation_id = review.operation().operation_id().to_owned();
        let mut consent = engine.consent_to(review).unwrap();
        let finished = engine.admit_reviewed(&mut consent).unwrap();
        assert_eq!(finished.outcome(), ExecutionResult::Unresolved);
        assert!(cancellation.is_requested());

        let inspection = engine.inspect_rom_operation(&operation_id).unwrap();
        let observed = server.snapshot();
        let file_service_connections = observed
            .shell_commands
            .iter()
            .filter(|command| command.contains("publish-stream"))
            .count();
        let later_mutation_dispatched =
            super::cli_test_server::later_mutation_dispatched_after_first_file(
                &observed.shell_commands,
            );
        assert_eq!(observed.publish_dispatches, 1);
        assert_eq!(file_service_connections, 1);
        assert!(observed.remote_writer_lock_owner.is_some());
        let result = serde_json::json!({
            "outcome": finished.outcome(),
            "inspection": inspection,
            "publishDispatches": observed.publish_dispatches,
            "remoteWriterLockRetained": observed.remote_writer_lock_owner.is_some(),
            "laterMutationDispatched": later_mutation_dispatched,
        });
        std::fs::write(
            super::super::test_support::result_path(),
            serde_json::to_vec(&result).unwrap(),
        )
        .unwrap();
    }

    pub(super) fn run_revalidation_cancellation_test_child() {
        let source = super::super::test_support::fixture_directory()
            .join("rom-revalidation-cancellation-source");
        std::fs::create_dir_all(source.join("assets/subdir")).unwrap();
        std::fs::write(source.join("game.rom"), b"cancel before ROM dispatch").unwrap();
        std::fs::write(source.join("assets/subdir/art.bin"), b"reviewed asset").unwrap();
        let serial = crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL;
        let server = FakeAdbServer::start(serial, ServerBehavior::Stable, Vec::new());
        super::super::adb_server::install_test_server(
            server.endpoint(),
            std::process::id(),
            &test_adb_path(),
        )
        .unwrap();
        let mut request = valid_request();
        request.source = source.clone();
        request.serial = serial.to_owned();
        request.profile_id = "ayaneo.pocket_s_mini".to_owned();
        request.adb_path = Some(test_adb_path());
        let reviewed_source =
            crate::executor::copy_commit::ReviewedSourceTree::open(&source).unwrap();
        let effect = RomEffect::prepare_for_operation(
            request,
            reviewed_source,
            next_operation_id().unwrap(),
        )
        .unwrap();
        install_test_approval_for_effect(&effect);
        let mut engine = Engine::open().unwrap();
        let cancellation = engine.cancellation_token();
        server.set_cancellation_token(cancellation.clone());
        let review = engine
            .review_effect(super::super::reviewed::Effect::Rom(Box::new(effect)))
            .unwrap();
        let operation_id = review.operation().operation_id().to_owned();
        let mut consent = engine.consent_to(review).unwrap();
        server.cancel_after_next_host_request();
        let finished = engine.admit_reviewed(&mut consent).unwrap();
        let inspection = engine.inspect_rom_operation(&operation_id).unwrap();
        let observed = server.snapshot();
        let result = serde_json::json!({
            "outcome": finished.outcome(),
            "inspection": inspection,
            "publishDispatches": observed.publish_dispatches,
            "helperPayloadBytes": observed.helper_payload_bytes,
            "remoteWriterLockOwner": observed.remote_writer_lock_owner,
            "cancellationRequested": cancellation.is_requested(),
        });
        std::fs::write(
            super::super::test_support::result_path(),
            serde_json::to_vec(&result).unwrap(),
        )
        .unwrap();
    }

    /// Installs isolated approval so child-process fixtures exercise real Engine admission.
    #[cfg(test)]
    fn install_test_approval_for_effect(effect: &RomEffect) {
        let home = std::env::var_os("EMUCHEF_ENGINE_TEST_ACCOUNT_HOME")
            .map(PathBuf::from)
            .expect("child fixture supplies an isolated Engine account home");
        let path = super::super::rom_approval::test_approval_path(&home)
            .expect("resolve isolated test approval path");
        std::fs::create_dir_all(path.parent().expect("approval path parent"))
            .expect("create isolated approval directory");
        let record = serde_json::json!({
            "schemaVersion": 1,
            "cliSha256": current_executable_sha256().expect("hash test harness executable"),
            "targetStableIdentitySha256": stable_target_identity_digest(
                &effect.snapshot.device_facts,
                &effect.snapshot.emulator_identity,
            )
            .expect("compute isolated test approval target identity"),
            "allowedOperations": [operation_name(effect.snapshot.operation)],
        });
        std::fs::write(
            path,
            serde_json::to_vec(&record).expect("encode test approval"),
        )
        .expect("write isolated test approval");
    }

    #[cfg(unix)]
    fn create_mismatched_adb_path(cli: &IsolatedCli) -> PathBuf {
        #[cfg(windows)]
        let path = cli.root().join("different-adb.exe");
        #[cfg(not(windows))]
        let path = cli.root().join("different-adb");
        std::fs::write(&path, b"not the process serving the test endpoint").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&path, permissions).unwrap();
        }
        path
    }

    fn assert_request_error(request: &RomRequest, command_operation: RomOperation, expected: &str) {
        let error = validate_request(request, command_operation).unwrap_err();
        assert!(error.contains(expected), "{error}");
    }

    fn reviewed_source_file(length: u64, sha256: &str) -> ReviewedSourceEntry {
        ReviewedSourceEntry {
            relative_path: "game.rom".to_owned(),
            kind: CopyEntryKind::File,
            sha256: Some(sha256.to_owned()),
            length: Some(length),
        }
    }

    fn reviewed_destination_file(length: u64, sha256: &str) -> ReviewedDestinationEntry {
        ReviewedDestinationEntry {
            relative_path: "game.rom".to_owned(),
            kind: CopyEntryKind::File,
            state: DestinationEntryState::File {
                identity: "1:2".to_owned(),
                length,
                sha256: sha256.to_owned(),
            },
        }
    }

    fn device_property_response(release: &str, sdk: &str, abis: &str) -> String {
        format!(
            "SERIAL=device-1\nFINGERPRINT=vendor/device/build\nMANUFACTURER=AYANEO\nBRAND=AYANEO\nMODEL=Pocket S2\nPRODUCT=pocket_s2\nDEVICE=pocket_s2\nBOARD=board\nHARDWARE=hardware\nABIS={abis}\nRELEASE={release}\nSDK={sdk}\n"
        )
    }

    #[test]
    fn request_validation_accepts_add_and_update() {
        for operation in [RomOperation::Add, RomOperation::Update] {
            let mut request = valid_request();
            request.operation = operation;
            validate_request(&request, operation).unwrap();
        }
    }

    #[test]
    fn request_validation_rejects_unsupported_schema_and_operation_mismatch() {
        let mut request = valid_request();
        request.schema_version = 2;
        assert_request_error(&request, RomOperation::Add, "unsupported schemaVersion");

        let request = valid_request();
        assert_request_error(
            &request,
            RomOperation::Update,
            "does not match the CLI command",
        );
    }

    #[test]
    fn request_validation_rejects_relative_source_and_adb_paths() {
        let mut request = valid_request();
        request.source = PathBuf::from("roms");
        assert_request_error(&request, RomOperation::Add, "source must be an absolute");

        let mut request = valid_request();
        request.adb_path = Some(PathBuf::from("adb"));
        assert_request_error(&request, RomOperation::Add, "adbPath must be an absolute");
    }

    #[test]
    fn request_validation_rejects_invalid_serial_and_profile_id() {
        for serial in [String::new(), "x".repeat(513), "device\n1".to_owned()] {
            let mut request = valid_request();
            request.serial = serial;
            assert_request_error(&request, RomOperation::Add, "serial must contain");
        }

        for profile_id in [String::new(), "bad/profile".to_owned(), "x".repeat(129)] {
            let mut request = valid_request();
            request.profile_id = profile_id;
            assert_request_error(&request, RomOperation::Add, "profileId is invalid");
        }
    }

    #[test]
    fn request_validation_rejects_invalid_setup_location() {
        for (id, name, relative_path) in [
            (
                String::new(),
                "Internal".to_owned(),
                PathBuf::from("EmuChef"),
            ),
            (
                "internal".to_owned(),
                "x".repeat(257),
                PathBuf::from("EmuChef"),
            ),
            (
                "internal".to_owned(),
                "Internal".to_owned(),
                PathBuf::from("../outside"),
            ),
            (
                "internal".to_owned(),
                "Internal".to_owned(),
                PathBuf::from("/absolute/path"),
            ),
        ] {
            let mut request = valid_request();
            request.setup_location.id = id;
            request.setup_location.name = name;
            request.setup_location.relative_path = relative_path;
            assert_request_error(&request, RomOperation::Add, "setupLocation");
        }
    }

    #[test]
    fn cli_options_parse_supported_values_and_reject_malformed_arguments() {
        let parsed = parse_cli_options(&[
            "--request".to_owned(),
            "request.json".to_owned(),
            "--review-only".to_owned(),
            "--approve-review".to_owned(),
            "a".repeat(64),
            "--export-evidence".to_owned(),
            "evidence.json".to_owned(),
        ])
        .unwrap();
        assert_eq!(parsed.request, Some(PathBuf::from("request.json")));
        assert!(parsed.review_only);
        assert_eq!(
            parsed.approved_review.as_deref(),
            Some("a".repeat(64).as_str())
        );
        assert_eq!(parsed.evidence_path, Some(PathBuf::from("evidence.json")));

        for (args, expected) in [
            (vec!["--request"], "requires one argument"),
            (
                vec!["--request", "one.json", "--request", "two.json"],
                "may be supplied only once",
            ),
            (
                vec!["--operation-id", "../unsafe"],
                "safe operation identifier",
            ),
            (vec!["--unknown"], "unexpected argument"),
            (
                vec!["--review-only", "--review-only"],
                "unexpected argument",
            ),
        ] {
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            let error = parse_cli_options(&args).unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn destination_state_parser_accepts_absent_directory_and_file() {
        let digest = "a".repeat(64);
        assert_eq!(
            parse_destination_state("ABSENT").unwrap(),
            DestinationEntryState::Absent
        );
        assert_eq!(
            parse_destination_state("DIRECTORY 1:2").unwrap(),
            DestinationEntryState::Directory {
                identity: "1:2".to_owned()
            }
        );
        assert_eq!(
            parse_destination_state(&format!("FILE 1:2 42 {digest}")).unwrap(),
            DestinationEntryState::File {
                identity: "1:2".to_owned(),
                length: 42,
                sha256: digest,
            }
        );
    }

    #[test]
    fn destination_state_parser_rejects_links_unsupported_objects_and_bad_records() {
        let digest = "a".repeat(64);
        for (record, expected) in [
            ("SYMLINK".to_owned(), "symlink"),
            ("OTHER".to_owned(), "unsupported filesystem object"),
            ("DIRECTORY x:2".to_owned(), "malformed data"),
            (format!("FILE 1:2 nope {digest}"), "malformed data"),
            (format!("FILE 1:2 42 {}", "A".repeat(64)), "malformed data"),
            (format!("FILE 1:2 42 {digest} extra"), "malformed data"),
        ] {
            let error = parse_destination_state(&record).unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn destination_manifest_parser_sorts_files_and_directories_under_the_reviewed_root() {
        let destination = "/storage/emulated/0/Games/roms";
        let digest = "a".repeat(64);
        let output = format!(
            "{destination}/ps1\tDIRECTORY\t1:2\n{destination}/old.rom\tFILE\t1:3\t4\t{digest}\n"
        );

        let manifest = parse_destination_manifest(&output, destination).unwrap();

        assert_eq!(manifest.len(), 2);
        assert_eq!(manifest[0].relative_path, "old.rom");
        assert_eq!(manifest[0].kind, CopyEntryKind::File);
        assert_eq!(manifest[1].relative_path, "ps1");
        assert_eq!(manifest[1].kind, CopyEntryKind::Directory);
    }

    #[test]
    fn destination_manifest_parser_rejects_unsafe_or_incomplete_records() {
        let destination = "/storage/emulated/0/Games/roms";
        for (output, expected) in [
            (format!("{destination}/link\tSYMLINK\n"), "symlink"),
            (
                format!("{destination}/socket\tOTHER\n"),
                "unsupported filesystem object",
            ),
            (
                format!("{destination}evil/file\tFILE\t1:2\t1\t{}\n", "a".repeat(64)),
                "escaped its reviewed root",
            ),
            (
                format!("{destination}/bad\tFILE\t1:2\t1\t{}", "a".repeat(64)),
                "truncated record",
            ),
            (
                format!("{destination}/bad\tDIRECTORY\tx:2\n"),
                "malformed data",
            ),
        ] {
            let error = parse_destination_manifest(&output, destination).unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn destination_readback_accepts_matching_file_and_directory_entries() {
        let digest = "b".repeat(64);
        let sources = vec![
            ReviewedSourceEntry {
                relative_path: "roms".to_owned(),
                kind: CopyEntryKind::Directory,
                sha256: None,
                length: None,
            },
            reviewed_source_file(42, &digest),
        ];
        let destinations = vec![
            ReviewedDestinationEntry {
                relative_path: "roms".to_owned(),
                kind: CopyEntryKind::Directory,
                state: DestinationEntryState::Directory {
                    identity: "1:3".to_owned(),
                },
            },
            reviewed_destination_file(42, &digest),
        ];

        verify_destination_readback(&sources, &destinations).unwrap();
    }

    #[test]
    fn destination_union_readback_preserves_baseline_entries_and_lets_source_win() {
        let baseline_digest = "a".repeat(64);
        let source_digest = "b".repeat(64);
        let retained_digest = "c".repeat(64);
        let sources = vec![reviewed_source_file(42, &source_digest)];
        let mut baseline_replacement = reviewed_destination_file(17, &baseline_digest);
        baseline_replacement.relative_path = "game.rom".to_owned();
        let mut destination_only = reviewed_destination_file(8, &retained_digest);
        destination_only.relative_path = "old.rom".to_owned();
        let baseline = vec![baseline_replacement, destination_only.clone()];
        let mut source_result = reviewed_destination_file(42, &source_digest);
        source_result.relative_path = "game.rom".to_owned();
        let readback = vec![source_result, destination_only];

        verify_destination_union_readback(&baseline, &sources, &readback).unwrap();
    }

    #[test]
    fn partial_union_readback_accepts_only_reviewed_source_or_baseline_contents() {
        let original_digest = "a".repeat(64);
        let source_digest = "b".repeat(64);
        let retained_digest = "c".repeat(64);
        let new_digest = "d".repeat(64);

        let mut original_overlap = reviewed_destination_file(8, &original_digest);
        original_overlap.relative_path = "overlap.gb".to_owned();
        let mut destination_only = reviewed_destination_file(9, &retained_digest);
        destination_only.relative_path = "destination-only.gb".to_owned();
        let mut sentinel = reviewed_destination_file(10, &retained_digest);
        sentinel.relative_path = "sentinel.txt".to_owned();
        let baseline = vec![original_overlap, destination_only, sentinel];

        let mut source_overlap = reviewed_source_file(11, &source_digest);
        source_overlap.relative_path = "overlap.gb".to_owned();
        let mut source_only = reviewed_source_file(12, &new_digest);
        source_only.relative_path = "source-only.gb".to_owned();
        let sources = vec![source_overlap, source_only];

        let mut applied_overlap = reviewed_destination_file(11, &source_digest);
        applied_overlap.relative_path = "overlap.gb".to_owned();
        let readback = vec![applied_overlap, baseline[1].clone(), baseline[2].clone()];

        verify_destination_matches_partial_union(&baseline, &sources, &readback).unwrap();
        assert!(verify_destination_union_readback(&baseline, &sources, &readback).is_err());
        assert!(verify_destination_matches_baseline(&baseline, &readback).is_err());

        let mut unexpected = reviewed_destination_file(1, &"e".repeat(64));
        unexpected.relative_path = "unexpected.gb".to_owned();
        let mut invalid_readback = readback;
        invalid_readback.push(unexpected);
        assert!(
            verify_destination_matches_partial_union(&baseline, &sources, &invalid_readback)
                .is_err()
        );
    }

    #[test]
    fn destination_preconditions_come_from_the_reviewed_tree_manifest() {
        let digest = "a".repeat(64);
        let source = reviewed_source_file(42, &digest);
        let baseline = vec![reviewed_destination_file(42, &digest)];
        let location = valid_request().setup_location;

        let entries = inspect_destination_entries(&location, &[source], &baseline).unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].relative_path, "EmuChef/game.rom");
        assert_eq!(
            entries[0].state,
            DestinationEntryState::File {
                identity: "1:2".to_owned(),
                length: 42,
                sha256: digest,
            }
        );
    }

    #[test]
    fn recovery_directory_is_bound_as_a_sibling_of_the_rom_tree() {
        let recovery = reviewed_recovery_directory(
            "/storage/emulated/0",
            "/storage/emulated/0/RetroArch/roms",
            "rom-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .unwrap();

        assert_eq!(
            recovery,
            "/storage/emulated/0/RetroArch/.emuchef-rom-recovery/rom-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );
        assert!(recovery_directory_is_operation_scoped(
            "/storage/emulated/0",
            &recovery,
            "rom-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ));
        assert!(!recovery_directory_is_operation_scoped(
            "/storage/emulated/0",
            &recovery,
            "rom-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        ));
        assert!(reviewed_recovery_directory(
            "/storage/emulated/0",
            "/storage/emulated/0/../private/roms",
            "rom-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .is_err());
    }

    #[test]
    fn recovery_directory_relative_uses_android_posix_components() {
        let operation_id = "rom-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let selected_root = "/storage/emulated/0";
        let destination = "/storage/emulated/0/RetroArch/roms";
        let recovery_directory =
            reviewed_recovery_directory(selected_root, destination, operation_id).unwrap();
        let snapshot = super::ReviewSnapshot {
            operation_id: operation_id.to_owned(),
            writer_owner_id: None,
            operation: super::RomOperation::Add,
            source_root: "/source".to_owned(),
            source_manifest_digest: "a".repeat(64),
            source_entries: Vec::new(),
            source_bytes: 0,
            profile_id: "profile".to_owned(),
            profile_name: "Profile".to_owned(),
            serial: "emulator-5554".to_owned(),
            transport_id: 12,
            device_facts: crate::device_probe::DetectedDeviceFacts::default(),
            emulator_identity: super::EmulatorIdentityObservation::default(),
            server_identity_digest: "b".repeat(64),
            adb_executable_path: None,
            selected_volume_identity_token: String::new(),
            selected_volume_continuity_token: String::new(),
            selected_root: selected_root.to_owned(),
            selected_root_identity: "1:2".to_owned(),
            recovery_directory,
            setup_location: super::SetupLocationRequest {
                id: "internal".to_owned(),
                name: "Internal shared storage".to_owned(),
                volume_kind: super::VolumeKind::InternalShared,
                volume_identity_token: None,
                relative_path: std::path::PathBuf::from("RetroArch/roms"),
            },
            destination: destination.to_owned(),
            destination_entries: Vec::new(),
            destination_manifest: Vec::new(),
        };

        assert_eq!(
            recovery_directory_relative(&snapshot).unwrap(),
            format!("RetroArch/.emuchef-rom-recovery/{operation_id}")
        );
    }

    #[test]
    fn destination_preconditions_reject_a_file_in_a_source_parent_path() {
        let mut source = reviewed_source_file(42, &"a".repeat(64));
        source.relative_path = "nested/game.rom".to_owned();
        let mut parent = reviewed_destination_file(1, &"b".repeat(64));
        parent.relative_path = "nested".to_owned();
        let location = valid_request().setup_location;

        let error = inspect_destination_entries(&location, &[source], &[parent]).unwrap_err();

        assert_eq!(error, "ROM destination parent is a file: EmuChef/nested");
    }

    #[test]
    fn destination_filesystem_gate_checks_source_paths_before_publication() {
        let digest = "a".repeat(64);
        let mut source = reviewed_source_file(42, &digest);
        source.relative_path = "nested/game.rom".to_owned();
        let mut nested = ReviewedDestinationEntry {
            relative_path: "nested".to_owned(),
            kind: CopyEntryKind::Directory,
            state: DestinationEntryState::Directory {
                identity: "1:3".to_owned(),
            },
        };
        let mut overlap = reviewed_destination_file(42, &digest);
        overlap.relative_path = source.relative_path.clone();
        let unrelated = ReviewedDestinationEntry {
            relative_path: "archive".to_owned(),
            kind: CopyEntryKind::Directory,
            state: DestinationEntryState::Directory {
                identity: "2:9".to_owned(),
            },
        };

        validate_destination_filesystem_context(
            "1:1",
            std::slice::from_ref(&source),
            &[nested.clone(), overlap.clone(), unrelated.clone()],
        )
        .expect("unrelated destination-only filesystem does not block publication");

        nested.state = DestinationEntryState::Directory {
            identity: "2:3".to_owned(),
        };
        assert!(validate_destination_filesystem_context(
            "1:1",
            std::slice::from_ref(&source),
            &[nested.clone(), overlap.clone(), unrelated.clone()],
        )
        .is_err());

        nested.state = DestinationEntryState::Directory {
            identity: "1:3".to_owned(),
        };
        if let DestinationEntryState::File { identity, .. } = &mut overlap.state {
            *identity = "2:4".to_owned();
        }
        assert!(validate_destination_filesystem_context(
            "1:1",
            std::slice::from_ref(&source),
            &[nested, overlap, unrelated],
        )
        .is_err());
    }

    #[test]
    fn destination_union_readback_rejects_missing_or_unexpected_entries() {
        let source_digest = "b".repeat(64);
        let retained_digest = "c".repeat(64);
        let sources = vec![reviewed_source_file(42, &source_digest)];
        let mut retained = reviewed_destination_file(8, &retained_digest);
        retained.relative_path = "old.rom".to_owned();
        let baseline = vec![retained.clone()];
        let source_result = reviewed_destination_file(42, &source_digest);

        assert!(verify_destination_union_readback(
            &baseline,
            &sources,
            std::slice::from_ref(&source_result),
        )
        .is_err());

        let mut unexpected = reviewed_destination_file(5, &"d".repeat(64));
        unexpected.relative_path = "unexpected.rom".to_owned();
        let readback = vec![source_result, retained, unexpected];
        assert!(verify_destination_union_readback(&baseline, &sources, &readback).is_err());
    }

    #[test]
    fn destination_union_readback_rejects_changed_destination_only_content() {
        let source_digest = "b".repeat(64);
        let retained_digest = "c".repeat(64);
        let sources = vec![reviewed_source_file(42, &source_digest)];
        let mut baseline_retained = reviewed_destination_file(8, &retained_digest);
        baseline_retained.relative_path = "old.rom".to_owned();
        let baseline = vec![baseline_retained];
        let mut actual_retained = reviewed_destination_file(8, &"d".repeat(64));
        actual_retained.relative_path = "old.rom".to_owned();
        let source_result = reviewed_destination_file(42, &source_digest);
        let readback = vec![source_result, actual_retained];

        assert!(verify_destination_union_readback(&baseline, &sources, &readback).is_err());
    }

    #[test]
    fn destination_readback_rejects_a_different_relative_path() {
        let digest = "b".repeat(64);
        let source = reviewed_source_file(42, &digest);
        let mut destination = reviewed_destination_file(42, &digest);
        destination.relative_path = "other.rom".to_owned();

        assert!(verify_destination_readback(&[source], &[destination]).is_err());
    }

    #[test]
    fn destination_readback_rejects_count_type_length_and_digest_mismatches() {
        let digest = "c".repeat(64);
        let source = reviewed_source_file(42, &digest);
        let matching = reviewed_destination_file(42, &digest);
        assert!(verify_destination_readback(std::slice::from_ref(&source), &[]).is_err());

        let mut wrong_kind = matching.clone();
        wrong_kind.kind = CopyEntryKind::Directory;
        assert!(verify_destination_readback(std::slice::from_ref(&source), &[wrong_kind]).is_err());

        for destination in [
            reviewed_destination_file(43, &digest),
            reviewed_destination_file(42, &"d".repeat(64)),
            ReviewedDestinationEntry {
                relative_path: "game.rom".to_owned(),
                kind: CopyEntryKind::File,
                state: DestinationEntryState::Directory {
                    identity: "1:2".to_owned(),
                },
            },
        ] {
            assert!(
                verify_destination_readback(std::slice::from_ref(&source), &[destination]).is_err()
            );
        }
    }

    #[test]
    fn destination_readback_rejects_missing_source_file_metadata() {
        let source = ReviewedSourceEntry {
            relative_path: "game.rom".to_owned(),
            kind: CopyEntryKind::File,
            sha256: None,
            length: None,
        };
        let destination = reviewed_destination_file(42, &"e".repeat(64));
        let error = verify_destination_readback(&[source], &[destination]).unwrap_err();
        assert!(error.contains("no content digest"), "{error}");

        let mut source = reviewed_source_file(42, &"e".repeat(64));
        source.length = None;
        let destination = reviewed_destination_file(42, &"e".repeat(64));
        let error = verify_destination_readback(&[source], &[destination]).unwrap_err();
        assert!(error.contains("no content length"), "{error}");
    }

    #[test]
    fn source_size_sums_files_and_rejects_overflow() {
        let mut entries = vec![reviewed_source_file(42, &"f".repeat(64))];
        entries.push(ReviewedSourceEntry {
            relative_path: "roms".to_owned(),
            kind: CopyEntryKind::Directory,
            sha256: None,
            length: None,
        });
        assert_eq!(total_source_bytes(&entries).unwrap(), 42);

        entries[0].length = Some(u64::MAX);
        entries[1].length = Some(1);
        assert!(total_source_bytes(&entries).is_err());
    }

    #[test]
    fn json_digest_is_stable_lowercase_sha256() {
        let value = serde_json::json!({"a": 1});
        assert_eq!(
            digest_json(&value).unwrap(),
            "015abd7f5cc57a2dd94b7590f04ad8084273905ee33ec5cebeae62276a97f862"
        );
    }

    #[test]
    fn destination_precondition_binds_absent_directory_and_file_states() {
        assert_eq!(
            destination_precondition(&DestinationEntryState::Absent).unwrap(),
            "absent"
        );
        assert_eq!(
            destination_precondition(&DestinationEntryState::Directory {
                identity: "1:2".to_owned(),
            })
            .unwrap(),
            "directory|1:2"
        );
        assert_eq!(
            destination_precondition(&DestinationEntryState::File {
                identity: "1:3".to_owned(),
                length: 42,
                sha256: "a".repeat(64),
            })
            .unwrap(),
            format!("file|1:3|{}", "a".repeat(64))
        );
    }

    #[test]
    fn relative_source_paths_reject_traversal_and_nonportable_components() {
        validate_relative_source_path("roms/ps1/game.rom").unwrap();
        for path in [
            "",
            "/outside.rom",
            "../outside.rom",
            "roms/../outside.rom",
            "roms//game.rom",
            "roms\\game.rom",
            "roms/game\n.rom",
        ] {
            assert!(validate_relative_source_path(path).is_err(), "{path:?}");
        }
        assert!(validate_relative_source_path(&"x".repeat(256)).is_err());
    }

    #[test]
    fn selected_root_identity_parser_requires_two_numeric_components() {
        assert_eq!(parse_filesystem_identity(" 12:34\n").unwrap(), "12:34");
        assert_eq!(
            parse_filesystem_identity("18446744073709551615:18446744073709551615\n").unwrap(),
            "18446744073709551615:18446744073709551615"
        );
        for identity in [
            "",
            "12",
            "12:x",
            ":34",
            "12:34:56",
            "123456789012345678901:1",
            "1:123456789012345678901",
        ] {
            assert!(parse_filesystem_identity(identity).is_err(), "{identity:?}");
        }
    }

    #[test]
    fn setup_location_resolution_uses_the_selected_volume_mount_root() {
        let mut location = valid_request().setup_location;
        assert_eq!(
            resolve_destination("/storage/emulated/0", &location).unwrap(),
            "/storage/emulated/0/EmuChef"
        );

        location.volume_kind = VolumeKind::Removable;
        assert_eq!(
            resolve_destination("/storage/5E6F-7A8B", &location).unwrap(),
            "/storage/5E6F-7A8B/EmuChef"
        );

        location.volume_kind = VolumeKind::InternalShared;
        location.relative_path = PathBuf::from("../outside");
        assert!(resolve_destination("/storage/emulated/0", &location)
            .unwrap_err()
            .contains("unsafe component"));
    }

    #[test]
    fn setup_location_selection_binds_to_a_unique_current_volume() {
        use crate::device_storage::VolumeKind as StorageVolumeKind;

        let mut location = valid_request().setup_location;
        let volumes = vec![
            test_device_volume(
                "internal-identity",
                "internal-continuity",
                StorageVolumeKind::InternalShared,
                "/storage/emulated/0",
            ),
            test_device_volume(
                "card-one",
                "card-one-continuity",
                StorageVolumeKind::RemovableSd,
                "/storage/1111-2222",
            ),
            test_device_volume(
                "card-two",
                "card-two-continuity",
                StorageVolumeKind::RemovableSd,
                "/storage/3333-4444",
            ),
        ];

        let internal = resolve_setup_location_volume(&location, &volumes, None, None).unwrap();
        assert_eq!(internal.identity_token, "internal-identity");
        assert_eq!(internal.mount_root.as_deref(), Some("/storage/emulated/0"));

        location.volume_kind = VolumeKind::Removable;
        assert!(
            resolve_setup_location_volume(&location, &volumes, None, None)
                .unwrap_err()
                .contains("select a volume identity")
        );

        location.volume_identity_token = Some("card-two".to_owned());
        let card = resolve_setup_location_volume(&location, &volumes, None, None).unwrap();
        assert_eq!(card.continuity_token, "card-two-continuity");
        assert!(resolve_setup_location_volume(
            &location,
            &volumes,
            Some("card-two"),
            Some("changed-continuity"),
        )
        .is_err());
        assert!(
            resolve_setup_location_volume(&location, &volumes, Some("card-one"), None).is_err()
        );
    }

    #[test]
    fn explicit_review_approval_must_match_the_current_digest() {
        let digest = "a".repeat(64);
        let review = super::super::reviewed::Review::with_test_digest(digest.clone());
        confirm_review(&review, Some(&digest)).unwrap();
        assert!(confirm_review(&review, Some(&"b".repeat(64))).is_err());
        assert!(confirm_review(&review, Some(&"A".repeat(64))).is_err());
        if !std::io::stdin().is_terminal() {
            assert!(confirm_review(&review, None)
                .unwrap_err()
                .contains("noninteractive ROM mutation"));
        }
    }

    #[test]
    fn helper_acknowledgement_rejects_malformed_and_non_utf8_output() {
        assert!(
            parse_bootstrap_ack(b"READY other\nBOOTSTRAP_OK other 1:2\n", "expected")
                .unwrap_err()
                .contains("malformed acknowledgement")
        );
        assert!(parse_bootstrap_ack(&[0xff], "expected")
            .unwrap_err()
            .contains("non-UTF-8"));
    }

    #[test]
    fn helper_lookup_rejects_an_unsupported_abi() {
        assert!(embedded_android_helper("unsupported-abi").is_err());
    }

    #[test]
    fn reconciliation_journal_status_requires_quiescent_owner_bound_evidence() {
        let query_id = "reconcile-query-1";
        let operation_id = "rom-operation-1";
        let owner_id = "writer-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let transaction_digest = "a".repeat(64);
        let status = format!(
        "READY {query_id}\nJOURNAL {operation_id} owner={owner_id} lock=owned writer=idle terminal=cleaned helpers=complete cleanupInvocation=complete cleanupLock=retained helperRoot=absent helperArtifacts=absent foreignStagedOwners=none transaction={transaction_digest}\n"
        );

        assert_eq!(
            super::parse_remote_journal_status(
                &status,
                query_id,
                operation_id,
                owner_id,
                &transaction_digest,
            )
            .unwrap(),
            Some(super::RemoteJournalObservation {
                artifact_cleanup: super::RemoteArtifactCleanup::Cleaned,
                recovery_artifact_cleanup: super::RemoteRecoveryArtifactCleanup::NotCreated,
                writer_lock_disposition: super::RemoteWriterLockDisposition::Retained,
            })
        );
        assert_eq!(
            super::parse_remote_journal_status(
                &status.replace(&format!("owner={owner_id}"), "owner=other-operation"),
                query_id,
                operation_id,
                owner_id,
                &transaction_digest,
            )
            .unwrap(),
            None
        );
        assert!(super::parse_remote_journal_status(
            &status,
            "reconcile-other-query",
            operation_id,
            owner_id,
            &transaction_digest,
        )
        .unwrap_err()
        .contains("readiness identity"));
        assert!(super::parse_remote_journal_status(
            &status.replacen("JOURNAL", "\nJOURNAL", 1),
            query_id,
            operation_id,
            owner_id,
            &transaction_digest,
        )
        .is_err());
        let reused_process_owner = format!("stale-owner-pid-{}", std::process::id());
        assert_eq!(
            super::parse_remote_journal_status(
                &status.replace(
                    &format!("owner={owner_id}"),
                    &format!("owner={reused_process_owner}"),
                ),
                query_id,
                operation_id,
                owner_id,
                &transaction_digest,
            )
            .unwrap(),
            None,
            "a reused process ID cannot impersonate the reviewed owner"
        );
        assert_eq!(
            super::parse_remote_journal_status(
                &status.replace("writer=idle", "writer=busy"),
                query_id,
                operation_id,
                owner_id,
                &transaction_digest,
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn reconciliation_status_is_read_only_and_never_takes_over_a_lock() {
        let operation_id = "rom-operation-17";
        let owner_id = "writer-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let query_id = "reconciliation-atomic";
        let invocation_ids = vec!["rom-operation-17-bootstrap".to_owned()];
        let transaction_digest = "a".repeat(64);
        let status = super::remote_journal_status_command(
            operation_id,
            owner_id,
            query_id,
            &transaction_digest,
            &"c".repeat(64),
            &format!("{}/{}", super::ROM_JOURNAL_PARENT_PATH, operation_id),
            &format!("{ROM_REMOTE_ROOT_PREFIX}{operation_id}"),
            "/storage/emulated/0",
            "1:2",
            &format!("/storage/emulated/0/.emuchef-rom-recovery/{operation_id}"),
            &invocation_ids,
        )
        .unwrap();

        for forbidden in [
            "toybox mkdir",
            "toybox rm",
            "toybox rmdir",
            "toybox ln",
            "sync",
            "mv",
        ] {
            assert!(
                !status.contains(forbidden),
                "read-only status contains {forbidden}"
            );
        }
        assert!(!status.contains("/proc/locks"));
        assert!(status.contains("exec 9<"));
        assert!(!status.contains("exec 9<>"));
        assert!(status.contains("toybox flock -n -x 9 9<&9"));
        assert!(status.contains("lock="));
        assert!(status.contains("writer="));
        assert!(status.contains("foreign_staged_owner=0"));
        assert!(status.contains("for staged_entry in "));
        assert!(status.contains("for retired_entry in "));
        #[cfg(unix)]
        {
            let syntax = std::process::Command::new("sh")
                .args(["-n", "-c"])
                .arg(&status)
                .output()
                .expect("system shell available for status syntax validation");
            assert!(
                syntax.status.success(),
                "read-only journal status script has invalid shell syntax: {}",
                String::from_utf8_lossy(&syntax.stderr)
            );
        }
    }

    #[test]
    fn bootstrap_and_cleanup_use_owner_scoped_directory_lock() {
        let operation_id = "rom-operation-17";
        let owner_id = "writer-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let lock_path = super::shell_quote(super::ROM_WRITER_LOCK_PATH);
        let active_owner_dir =
            super::shell_quote(&format!("{}/active", super::ROM_WRITER_LOCK_PATH));
        let active_owner_path =
            super::shell_quote(&format!("{}/active/owner.v1", super::ROM_WRITER_LOCK_PATH));
        let staged_owner_dir = super::shell_quote(&super::writer_owner_directory(
            super::ROM_WRITER_LOCK_PATH,
            owner_id,
        ));
        let staged_owner_path = super::shell_quote(&format!(
            "{}/owner.v1",
            super::writer_owner_directory(super::ROM_WRITER_LOCK_PATH, owner_id)
        ));
        let helper_digest = "a".repeat(64);
        let transaction_record =
            format!("{{\"operationId\":\"{operation_id}\",\"writerOwnerId\":\"{owner_id}\"}}");
        let transaction_digest = super::transaction_record_digest(&transaction_record);
        let mutex_preamble = crate::engine::rom::remote_writer_mutex_preamble();
        assert!(
            mutex_preamble.contains("toybox flock -n -x 9 9<&9"),
            "writer lock must be acquired nonblocking with its descriptor inherited"
        );
        assert!(
            mutex_preamble.contains("(set -C; : >"),
            "first use must create the permanent mutex with no-clobber semantics"
        );
        let exclusive_create = mutex_preamble
            .find("(set -C; : >")
            .expect("exclusive first-use create");
        let existing_file_check = mutex_preamble
            .find("test -f")
            .expect("existing mutex validation");
        assert!(exclusive_create < existing_file_check);
        let writer_lock = mutex_preamble
            .find("toybox flock -n -x 9 9<&9")
            .expect("writer lock command");
        let post_lock_identity = mutex_preamble
            .find("mutex_path_identity_after_lock")
            .expect("mutex path recheck after acquisition");
        assert!(writer_lock < post_lock_identity);
        let retired_lock_path = super::shell_quote(&format!(
            "{}.retired-owner-{owner_id}",
            super::ROM_WRITER_LOCK_PATH
        ));
        let lock_script = super::writer_lock_takeover_script(
            super::ROM_WRITER_LOCK_PATH,
            super::ROM_REMOTE_ROOT_PREFIX,
            super::ROM_JOURNAL_PARENT_PATH,
            operation_id,
            owner_id,
            &transaction_digest,
        );
        assert!(lock_script.contains(&format!("toybox mkdir -p {lock_path}")));
        assert!(lock_script.contains(&format!("toybox mv {staged_owner_dir} {active_owner_dir}")));
        assert!(lock_script
            .contains("QUIESCENT $stale_operation_id $stale_owner $stale_digest cleaned"));
        assert!(lock_script
            .contains("stale_remote_root='/data/local/tmp/emuchef-rom-'$stale_operation_id"));
        assert!(lock_script
            .contains("test ! -e \"$stale_remote_root\" && test ! -L \"$stale_remote_root\""));
        assert!(lock_script.contains("invocation-*.started"));
        assert!(lock_script.contains(&format!(
            "toybox mv {active_owner_dir} \"$retired_owner_dir\""
        )));
        assert!(!lock_script.contains("toybox rmdir"));
        #[cfg(unix)]
        {
            let syntax = std::process::Command::new("sh")
                .args(["-n", "-c"])
                .arg(&lock_script)
                .output()
                .expect("system shell is available for syntax validation");
            assert!(
                syntax.status.success(),
                "stale owner script is invalid shell syntax: {}",
                String::from_utf8_lossy(&syntax.stderr)
            );
        }

        let bootstrap = super::bootstrap_command(
            "/data/local/tmp/remote",
            "/data/local/tmp/remote/copy-commit",
            "/data/local/tmp/remote/stage",
            super::ROM_WRITER_LOCK_PATH,
            owner_id,
            "/data/local/tmp/.emuchef-rom-journal/rom-operation-17",
            operation_id,
            "rom-operation-17-bootstrap",
            &transaction_record,
            &helper_digest,
            "arm64-v8a",
        );
        let (bootstrap_service, _) = super::mutation_service_command(
            &bootstrap,
            "rom-operation-17-bootstrap",
            &DetectedDeviceFacts::default(),
            "arm64-v8a",
            Some(("/data/local/tmp/remote/copy-commit", &helper_digest)),
        )
        .expect("bootstrap mutation command has valid service authority");
        let bootstrap_service = format!("shell,v2,raw:{bootstrap_service}");
        assert!(bootstrap_service.contains("EMUCHEF_COMPRESSED_SCRIPT_V1"));
        assert!(bootstrap_service.is_ascii());
        assert!(
            bootstrap_service.len() <= 16 * 1024 + "shell,v2,raw:".len(),
            "bootstrap service frame is too large: {} bytes",
            bootstrap_service.len()
        );
        assert!(!bootstrap_service
            .bytes()
            .any(|byte| matches!(byte, b'\r' | b'\n' | 0)));
        super::super::adb_protocol::host_service_frame(&bootstrap_service)
            .expect("bootstrap command fits an ADB service frame");
        assert!(bootstrap.contains(&format!("toybox mkdir {staged_owner_dir}")));
        assert!(bootstrap.contains(&staged_owner_path));
        assert!(bootstrap.contains(&format!("{active_owner_dir}/owner.v1")));
        assert!(bootstrap.contains(&transaction_digest));
        assert!(!bootstrap.contains("toybox ln -T"));

        let cleanup = super::cleanup_command(
            "/data/local/tmp/remote",
            "1:2",
            operation_id,
            "rom-operation-17-cleanup",
            "/data/local/tmp/.emuchef-rom-journal/rom-operation-17",
            super::ROM_WRITER_LOCK_PATH,
            owner_id,
            &["rom-operation-17-bootstrap".to_owned()],
            &transaction_digest,
        );
        assert!(cleanup.contains(&format!(
        "DISPATCH {operation_id} {owner_id} {transaction_digest} rom-operation-17-cleanup cleanup"
    )));
        assert!(cleanup.contains("invocation-rom-operation-17-cleanup.started"));
        assert!(cleanup.contains(&format!("toybox mv {active_owner_dir} {retired_lock_path}")));
        assert!(!cleanup.contains(&format!("toybox rm {active_owner_path}")));
        assert!(!cleanup.contains(&format!("toybox rmdir {active_owner_dir}")));
        assert!(!cleanup.contains(&format!("toybox rmdir {lock_path}")));
        assert!(!cleanup.contains(&format!("toybox rm -r {lock_path}")));
        let owner_release = cleanup
            .find(&format!("toybox mv {active_owner_dir} {retired_lock_path}"))
            .unwrap();
        let quiescence_publication = cleanup.find("terminal.v1.tmp").unwrap();
        let cleanup_terminal = cleanup
            .find("invocation-rom-operation-17-cleanup.terminal.tmp")
            .unwrap();
        assert!(quiescence_publication < cleanup_terminal);
        assert!(cleanup_terminal < owner_release);
        assert!(!cleanup.contains(&format!("toybox mv {lock_path}")));
        assert!(cleanup.contains("writer_lock_disposition=retained"));
    }

    #[test]
    fn cleanup_refuses_to_run_without_completed_invocation_evidence() {
        let operation_id = "rom-operation-17";
        let transaction_digest = "a".repeat(64);
        let command = super::cleanup_command(
            "/data/local/tmp/remote",
            "1:2",
            operation_id,
            "rom-operation-17-cleanup",
            "/data/local/tmp/.emuchef-rom-journals/rom-operation-17",
            super::ROM_WRITER_LOCK_PATH,
            "writer-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            &[],
            &transaction_digest,
        );
        let fail_closed = command
            .find("exit 70; test ! -e")
            .expect("empty invocation evidence must stop cleanup before mutation");
        let remote_cleanup = command
            .find("toybox rm -r")
            .expect("cleanup command includes destination removal");
        assert!(fail_closed < remote_cleanup);
        #[cfg(unix)]
        {
            let syntax = std::process::Command::new("sh")
                .args(["-n", "-c", &command])
                .output()
                .expect("system shell is available for cleanup syntax validation");
            assert!(
                syntax.status.success(),
                "cleanup script has invalid shell syntax: {}",
                String::from_utf8_lossy(&syntax.stderr)
            );
        }
    }
    #[test]
    fn planned_cleanup_invocations_match_successful_mutation_phases() {
        let sources = vec![
            super::ReviewedSourceEntry {
                relative_path: "parent/game.rom".to_owned(),
                kind: super::CopyEntryKind::File,
                sha256: Some("a".repeat(64)),
                length: Some(1),
            },
            super::ReviewedSourceEntry {
                relative_path: "parent".to_owned(),
                kind: super::CopyEntryKind::Directory,
                sha256: None,
                length: None,
            },
            super::ReviewedSourceEntry {
                relative_path: "standalone".to_owned(),
                kind: super::CopyEntryKind::Directory,
                sha256: None,
                length: None,
            },
            super::ReviewedSourceEntry {
                relative_path: "existing".to_owned(),
                kind: super::CopyEntryKind::Directory,
                sha256: None,
                length: None,
            },
        ];
        let destinations = vec![
            super::ReviewedDestinationEntry {
                relative_path: "EmuChef/parent/game.rom".to_owned(),
                kind: super::CopyEntryKind::File,
                state: super::DestinationEntryState::Absent,
            },
            super::ReviewedDestinationEntry {
                relative_path: "EmuChef/parent".to_owned(),
                kind: super::CopyEntryKind::Directory,
                state: super::DestinationEntryState::Absent,
            },
            super::ReviewedDestinationEntry {
                relative_path: "EmuChef/standalone".to_owned(),
                kind: super::CopyEntryKind::Directory,
                state: super::DestinationEntryState::Absent,
            },
            super::ReviewedDestinationEntry {
                relative_path: "EmuChef/existing".to_owned(),
                kind: super::CopyEntryKind::Directory,
                state: super::DestinationEntryState::Directory {
                    identity: "8:7".to_owned(),
                },
            },
        ];

        assert_eq!(
            super::planned_cleanup_invocations("rom-operation", "EmuChef", &sources, &destinations)
                .expect("plan cleanup invocation evidence"),
            vec![
                "rom-operation-bootstrap",
                "rom-operation-f000000",
                "rom-operation-d000002",
            ]
        );
        assert!(super::planned_cleanup_invocations(
            "rom-operation",
            "OtherLocation",
            &sources,
            &destinations,
        )
        .is_err());
    }

    #[test]
    fn planned_cleanup_directory_ids_ignore_preceding_file_entries() {
        let sources = vec![
            super::ReviewedSourceEntry {
                relative_path: "game.rom".to_owned(),
                kind: super::CopyEntryKind::File,
                sha256: Some("a".repeat(64)),
                length: Some(1),
            },
            super::ReviewedSourceEntry {
                relative_path: "empty".to_owned(),
                kind: super::CopyEntryKind::Directory,
                sha256: None,
                length: None,
            },
        ];
        let destinations = vec![
            super::ReviewedDestinationEntry {
                relative_path: "EmuChef/game.rom".to_owned(),
                kind: super::CopyEntryKind::File,
                state: super::DestinationEntryState::Absent,
            },
            super::ReviewedDestinationEntry {
                relative_path: "EmuChef/empty".to_owned(),
                kind: super::CopyEntryKind::Directory,
                state: super::DestinationEntryState::Absent,
            },
        ];

        assert_eq!(
            super::planned_cleanup_invocations("rom-operation", "EmuChef", &sources, &destinations)
                .expect("plan cleanup invocation evidence"),
            vec![
                "rom-operation-bootstrap",
                "rom-operation-f000000",
                "rom-operation-d000000",
            ]
        );
    }

    #[test]
    fn cleanup_service_frame_fits_with_completed_helper_invocations() {
        let operation_id = "rom-0123456789abcdef0123456789abcdef";
        let owner_id = "writer-0123456789abcdef0123456789abcdef";
        let transaction_digest = "a".repeat(64);
        let cleanup_id = format!("{operation_id}-cleanup");
        let completed_invocations = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-f000000"),
            format!("{operation_id}-f000001"),
            format!("{operation_id}-d000000"),
        ];
        let command = super::cleanup_command(
            &format!("{ROM_REMOTE_ROOT_PREFIX}{operation_id}"),
            "8:90",
            operation_id,
            &cleanup_id,
            &format!("{}/{}", super::ROM_JOURNAL_PARENT_PATH, operation_id),
            super::ROM_WRITER_LOCK_PATH,
            owner_id,
            &completed_invocations,
            &transaction_digest,
        );
        let facts = DetectedDeviceFacts {
            serial: Some("device-success".to_owned()),
            manufacturer: Some("AYANEO".to_owned()),
            brand: Some("AYANEO".to_owned()),
            model: Some("AYANEO Pocket S mini".to_owned()),
            product: Some("pocket_s_mini".to_owned()),
            device: Some("pocket_s_mini".to_owned()),
            board: Some("handheld".to_owned()),
            hardware: Some("handheld".to_owned()),
            abis: vec!["arm64-v8a".to_owned()],
            android_version: Some(13),
            android_api_level: Some(33),
            firmware_build: Some("AYANEO/pocket_s_mini/test".to_owned()),
            device_tags: Vec::new(),
        };
        let (encoded, _) =
            super::mutation_service_command(&command, &cleanup_id, &facts, "arm64-v8a", None)
                .expect("cleanup service command fits the bounded ADB frame");
        assert!(encoded.len() <= super::super::adb_protocol::MAX_ADB_SHELL_COMMAND_BYTES);
        super::super::adb_protocol::host_service_frame(&format!("shell,v2,raw:{encoded}"))
            .expect("cleanup service frame is valid");
        super::preflight_cleanup_service_command(&command, &cleanup_id, &facts, "arm64-v8a")
            .expect("small cleanup frame passes preflight");

        let mut oversized_invocations = vec![format!("{operation_id}-bootstrap")];
        oversized_invocations.extend(
            (0..8_192)
                .map(|index| format!("{operation_id}-f{:06}", (index * 137 + 19) % 1_000_000)),
        );
        let oversized_command = super::cleanup_command(
            &format!("{ROM_REMOTE_ROOT_PREFIX}{operation_id}"),
            "8:90",
            operation_id,
            &cleanup_id,
            &format!("{}/{}", super::ROM_JOURNAL_PARENT_PATH, operation_id),
            super::ROM_WRITER_LOCK_PATH,
            owner_id,
            &oversized_invocations,
            &transaction_digest,
        );
        assert!(super::preflight_cleanup_service_command(
            &oversized_command,
            &cleanup_id,
            &facts,
            "arm64-v8a",
        )
        .is_err());
        #[cfg(unix)]
        {
            let syntax = std::process::Command::new("sh")
                .args(["-n", "-c", &command])
                .output()
                .expect("system shell is available for cleanup syntax validation");
            assert!(
                syntax.status.success(),
                "cleanup script has invalid shell syntax: {}",
                String::from_utf8_lossy(&syntax.stderr)
            );
        }
    }
    #[cfg(unix)]
    #[test]
    fn adb_service_command_encoding_preserves_shell_quotes_and_backslashes() {
        let script = r#"printf '%s' "double: \"quoted\"; slash: \\; apostrophe: '";
printf '\n';
printf '%s' 'literal\slash café'"#;
        let encoded = super::encode_adb_service_command(script).unwrap();
        let service = format!("shell,v2,raw:{encoded}");
        assert!(service.is_ascii());
        assert!(!service
            .bytes()
            .any(|byte| matches!(byte, b'\r' | b'\n' | 0)));
        super::super::adb_protocol::host_service_frame(&service)
            .expect("encoded command fits an ADB service frame");
        let output = std::process::Command::new("sh")
            .args(["-c", &encoded])
            .output()
            .expect("system shell is available for encoded command validation");

        assert!(
            output.status.success(),
            "encoded command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            output.stdout,
            "double: \"quoted\"; slash: \\; apostrophe: '\nliteral\\slash café".as_bytes()
        );
    }

    #[cfg(unix)]
    #[test]
    fn adb_service_command_encoding_keeps_large_multiline_script_within_frame_bound() {
        let line = "printf x;".repeat(8);
        let script = format!("{line}\n").repeat(180);
        assert!(script.len() > 12 * 1024);

        let encoded = super::encode_adb_service_command(&script)
            .expect("large reviewed script fits the bounded ADB command frame");
        assert!(encoded.len() <= super::super::adb_protocol::MAX_ADB_SHELL_COMMAND_BYTES);
        assert!(!encoded
            .bytes()
            .any(|byte| matches!(byte, b'\r' | b'\n' | 0)));
        let service = format!("shell,v2,raw:{encoded}");
        super::super::adb_protocol::host_service_frame(&service)
            .expect("large script fits the bounded ADB service frame");

        let output = std::process::Command::new("sh")
            .args(["-c", &encoded])
            .output()
            .expect("system shell is available for large command validation");
        assert!(
            output.status.success(),
            "encoded command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, b"x".repeat(8 * 180));
    }

    #[test]
    fn journaled_mutation_requires_the_exact_operation_owner_and_transaction() {
        let transaction_digest = "b".repeat(64);
        let owner_id = "writer-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let command = super::journaled_mutation_command(
            "true",
            "rom-operation-17",
            owner_id,
            "rom-operation-17-file-1",
            "publish-file",
            &transaction_digest,
        )
        .unwrap();
        let lock_path = super::shell_quote(super::ROM_WRITER_LOCK_PATH);
        let owner_record =
            super::shell_quote(&format!("{}/active/owner.v1", super::ROM_WRITER_LOCK_PATH));
        assert!(command.contains(&format!("test -d {lock_path} && test ! -L {lock_path}")));
        assert!(command.contains(&format!("cat {owner_record}")));
        assert!(command.contains(&transaction_digest));
        assert!(command.contains("printf 'TERMINAL %s %s %s %s %s\\n'"));
        assert!(command.contains(&format!("'rom-operation-17' '{owner_id}'")));
        assert!(command.contains("'rom-operation-17-file-1'"));
    }

    #[test]
    fn interrupted_publish_without_terminal_is_quiescent_only_with_matching_owner_and_idle_writer()
    {
        let query_id = "reconcile-query-interrupted-publish";
        let operation_id = "rom-operation-interrupted-publish";
        let owner_id = "writer-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let transaction_digest = "a".repeat(64);
        let interrupted = format!(
        "READY {query_id}\nJOURNAL {operation_id} owner={owner_id} lock=owned writer=idle terminal=missing helpers=incomplete cleanupInvocation=not_started cleanupLock=not_applicable helperRoot=present helperArtifacts=complete foreignStagedOwners=none transaction={transaction_digest}\n"
    );

        let observation = super::parse_remote_journal_status(
            &interrupted,
            query_id,
            operation_id,
            owner_id,
            &transaction_digest,
        )
        .expect("parse interrupted but otherwise bounded journal evidence");

        assert_eq!(
            observation,
            Some(super::RemoteJournalObservation {
                artifact_cleanup: super::RemoteArtifactCleanup::Pending,
                recovery_artifact_cleanup: super::RemoteRecoveryArtifactCleanup::NotCreated,
                writer_lock_disposition: super::RemoteWriterLockDisposition::Retained,
            })
        );
        assert_eq!(
            super::reconciled_outcome(super::RemoteArtifactCleanup::Pending, false, false, true,),
            Some(super::SettledOutcome::Failed)
        );

        for unresolved in [
            interrupted.replace("writer=idle", "writer=busy"),
            interrupted.replace("lock=owned", "lock=ambiguous"),
            interrupted.replace(
                "owner=writer-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "owner=other",
            ),
            interrupted.replace(
                "cleanupInvocation=not_started",
                "cleanupInvocation=incomplete",
            ),
            interrupted.replace("helperArtifacts=complete", "helperArtifacts=invalid"),
        ] {
            assert_eq!(
                super::parse_remote_journal_status(
                    &unresolved,
                    query_id,
                    operation_id,
                    owner_id,
                    &transaction_digest,
                )
                .expect("parse non-settleable interrupted journal"),
                None
            );
        }
    }

    #[test]
    fn legacy_v1_publish_status_preserves_reviewed_transfer_evidence() {
        let invocation_id = "rom-0123456789abcdef0123456789abcdef-f000001";
        let status_line = format!(
            "STATUS 1 {invocation_id} publish failed RetroArch/roms/qualification/overlap.gb 477ad4d1374a7b4c6c76b3176f4369356073cbe2dfc26a578054652fe481e55d 32768 04f9670bd875ed73c5bd9983db1c2f778dafe603933db8f1b17eaeb498c6f82c 32768 unknown 0 unknown unknown"
        );

        let status = parse_remote_publish_status(&status_line, invocation_id)
            .expect("the retained v1 helper status is valid recovery evidence");

        assert_eq!(status.protocol_version, 1);
        assert_eq!(status.phase, "failed");
        assert_eq!(
            status.relative_path,
            "RetroArch/roms/qualification/overlap.gb"
        );
        assert_eq!(
            status.source_sha256,
            "477ad4d1374a7b4c6c76b3176f4369356073cbe2dfc26a578054652fe481e55d"
        );
        assert_eq!(status.source_length, 32768);
        assert_eq!(
            status.original_sha256,
            "04f9670bd875ed73c5bd9983db1c2f778dafe603933db8f1b17eaeb498c6f82c"
        );
        assert_eq!(status.original_length, 32768);
        assert_eq!(status.result_sha256, "unknown");
        assert_eq!(status.write_state, "unknown");
        assert_eq!(status.flush_state, "unknown");
        assert!(status.recovery_path.is_none());
        assert!(status.staged_identity.is_none());
        assert!(status.original_identity.is_none());

        let completed_line = format!(
            "STATUS 1 {invocation_id} publish complete RetroArch/roms/qualification/overlap.gb 477ad4d1374a7b4c6c76b3176f4369356073cbe2dfc26a578054652fe481e55d 32768 absent 0 477ad4d1374a7b4c6c76b3176f4369356073cbe2dfc26a578054652fe481e55d 32768 complete complete"
        );
        let completed_status = parse_remote_publish_status(&completed_line, invocation_id)
            .expect("a v1 completion must include durable matching result data");
        assert_eq!(completed_status.phase, "complete");
        assert_eq!(completed_status.protocol_version, 1);

        let unsafe_path_line =
            status_line.replace("RetroArch/roms/qualification/overlap.gb", "../overlap.gb");
        assert!(parse_remote_publish_status(&unsafe_path_line, invocation_id).is_err());
    }

    #[test]
    fn interrupted_publish_status_binds_staged_and_displaced_file_evidence() {
        let query_id = "reconcile-query-interrupted-publish";
        let operation_id = "rom-operation-interrupted-publish";
        let invocation_id = format!("{operation_id}-f000000");
        let owner_id = "writer-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let transaction_digest = "a".repeat(64);
        let source_sha256 = "b".repeat(64);
        let original_sha256 = "c".repeat(64);
        let relative_path = hex::encode(b"library/game.gb");
        let recovery_path = hex::encode(format!(".emuchef-rom-recovery/{operation_id}").as_bytes());
        let status = format!(
        "STATUS 2 {invocation_id} publish prepared {relative_path} {recovery_path} {source_sha256} 9 {original_sha256} 8 .stage-{invocation_id} 100:200 .original-{invocation_id} 100:199 unknown 0 none none exchange=0"
    );
        let output = format!(
        "READY {query_id}\nJOURNAL {operation_id} owner={owner_id} lock=owned writer=idle terminal=missing helpers=incomplete cleanupInvocation=not_started cleanupLock=not_applicable helperRoot=present helperArtifacts=complete foreignStagedOwners=none transaction={transaction_digest}\nPUBLISH_STATUS {invocation_id} {status}\nRECOVERY_ROOT {invocation_id} present\nRECOVERY_FILE {invocation_id} stage 100:200 9 {source_sha256}\nRECOVERY_FILE {invocation_id} original 100:199 8 {original_sha256}\n"
    );

        let observation = parse_remote_journal_status(
            &output,
            query_id,
            operation_id,
            owner_id,
            &transaction_digest,
        )
        .expect("parse interrupted publish and recovery evidence");
        assert!(observation.is_some());
        let evidence = parse_remote_publish_evidence(&output, operation_id).unwrap();
        let publish = &evidence[&invocation_id];
        let status = publish.status.as_ref().unwrap();
        assert_eq!(status.protocol_version, 2);
        assert_eq!(status.phase, "prepared");
        assert_eq!(status.relative_path, "library/game.gb");
        let expected_recovery_path = format!(".emuchef-rom-recovery/{operation_id}");
        assert_eq!(
            status.recovery_path.as_deref(),
            Some(expected_recovery_path.as_str())
        );
        assert!(matches!(
            publish.staged_file,
            RemoteRecoveryFile::Present { ref identity, ref sha256, .. }
                if identity == "100:200" && sha256 == &source_sha256
        ));
        assert!(matches!(
            publish.original_file,
            RemoteRecoveryFile::Present { ref identity, ref sha256, .. }
                if identity == "100:199" && sha256 == &original_sha256
        ));

        let malformed = output.replace("100:199 8", "100:200 8");
        assert!(parse_remote_journal_status(
            &malformed,
            query_id,
            operation_id,
            owner_id,
            &transaction_digest,
        )
        .is_err());
        let missing_recovery = output.replace(
            &format!("RECOVERY_FILE {invocation_id} original 100:199 8 {original_sha256}\n"),
            "",
        );
        assert!(parse_remote_journal_status(
            &missing_recovery,
            query_id,
            operation_id,
            owner_id,
            &transaction_digest,
        )
        .is_err());
    }

    #[test]
    fn exact_recovery_original_allows_partial_settlement_without_restoring_the_destination() {
        let operation_id = "rom-operation-interrupted-publish";
        let invocation_id = format!("{operation_id}-f000000");
        let source_sha256 = "b".repeat(64);
        let original_sha256 = "c".repeat(64);
        let relative_path = hex::encode(b"library/game.gb");
        let recovery_path = hex::encode(format!(".emuchef-rom-recovery/{operation_id}").as_bytes());
        let status = format!(
        "STATUS 2 {invocation_id} publish prepared {relative_path} {recovery_path} {source_sha256} 9 {original_sha256} 8 .stage-{invocation_id} 100:200 .original-{invocation_id} 100:199 unknown 0 none none exchange=0"
    );
        let records = [
            format!("PUBLISH_STATUS {invocation_id} {status}"),
            format!("RECOVERY_ROOT {invocation_id} present"),
            format!("RECOVERY_FILE {invocation_id} stage 100:200 9 {source_sha256}"),
            format!("RECOVERY_FILE {invocation_id} original 100:199 8 {original_sha256}"),
        ];
        let records = records.iter().map(String::as_str).collect::<Vec<_>>();
        let evidence =
            parse_remote_publish_evidence_records(&records, operation_id, false).unwrap();
        let source = ReviewedSourceEntry {
            relative_path: "library/game.gb".to_owned(),
            kind: CopyEntryKind::File,
            sha256: Some(source_sha256.clone()),
            length: Some(9),
        };
        let baseline = ReviewedDestinationEntry {
            relative_path: "library/game.gb".to_owned(),
            kind: CopyEntryKind::File,
            state: DestinationEntryState::File {
                identity: "100:199".to_owned(),
                length: 8,
                sha256: original_sha256,
            },
        };
        let readback = Vec::new();
        let recovered_originals = verified_recovery_original_paths_for_review(
            operation_id,
            &format!(".emuchef-rom-recovery/{operation_id}"),
            "",
            std::slice::from_ref(&source),
            std::slice::from_ref(&baseline),
            &evidence,
            &readback,
            false,
        )
        .unwrap();
        assert_eq!(
            recovered_originals,
            BTreeSet::from(["library/game.gb".to_owned()])
        );
        assert!(verify_destination_matches_partial_union_with_recovery(
            std::slice::from_ref(&baseline),
            std::slice::from_ref(&source),
            &readback,
            &recovered_originals,
        )
        .is_ok());
        assert!(
            verify_destination_matches_partial_union(&[baseline], &[source], &readback).is_err()
        );
    }

    fn interrupted_probe_records(invocation_id: &str) -> Vec<String> {
        let source_sha256 = hex::encode(Sha256::digest(b"source bytes"));
        let original_sha256 = hex::encode(Sha256::digest(b"original bytes"));
        let target_path = hex::encode(b"library/overlap.gb");
        let recovery_path = hex::encode(format!(".emuchef/recovery/{invocation_id}").as_bytes());
        let status = format!(
            "STATUS 2 {invocation_id} publish probe_pending {target_path} {recovery_path} {source_sha256} 12 {original_sha256} 14 .stage-{invocation_id} 1:200 .original-{invocation_id} 1:199 unknown 0 none none exchange=1"
        );
        vec![
            format!("PUBLISH_STATUS {invocation_id} {status}"),
            format!("RECOVERY_ROOT {invocation_id} present"),
            format!("RECOVERY_FILE {invocation_id} stage absent"),
            format!("RECOVERY_FILE {invocation_id} original absent"),
            format!(
                "RECOVERY_FILE {invocation_id} probe-exchange-target 1:300 16 {}",
                hex::encode(Sha256::digest(b"exchange-source\n"))
            ),
            format!(
                "RECOVERY_FILE {invocation_id} probe-noreplace-target 1:301 17 {}",
                hex::encode(Sha256::digest(b"noreplace-source\n"))
            ),
        ]
    }

    #[test]
    fn interrupted_probe_evidence_requires_exact_phase_and_payloads() {
        let operation_id = "rom-operation-17";
        let invocation_id = "rom-operation-17-f000003";
        let records = interrupted_probe_records(invocation_id);
        let record_refs = records.iter().map(String::as_str).collect::<Vec<_>>();
        let evidence =
            super::parse_remote_publish_evidence_records(&record_refs, operation_id, false)
                .unwrap();
        let publish = evidence.get(invocation_id).unwrap();
        assert_eq!(publish.status.as_ref().unwrap().phase, "probe_pending");
        assert!(matches!(
            publish.probe_exchange_target,
            Some(super::RemoteRecoveryFile::Present { .. })
        ));

        let mut tampered = records.clone();
        tampered[4] = tampered[4].replace(
            &hex::encode(Sha256::digest(b"exchange-source\n")),
            &"f".repeat(64),
        );
        let tampered_refs = tampered.iter().map(String::as_str).collect::<Vec<_>>();
        assert!(
            super::parse_remote_publish_evidence_records(&tampered_refs, operation_id, false,)
                .is_err()
        );

        let mut wrong_phase = records;
        wrong_phase[0] = wrong_phase[0].replace("probe_pending", "prepared");
        let wrong_phase_refs = wrong_phase.iter().map(String::as_str).collect::<Vec<_>>();
        assert!(super::parse_remote_publish_evidence_records(
            &wrong_phase_refs,
            operation_id,
            false,
        )
        .is_err());

        let mut malformed_status = interrupted_probe_records(invocation_id);
        malformed_status[0] = format!("PUBLISH_STATUS {invocation_id} invalid");
        let malformed_status_refs = malformed_status
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        assert!(super::parse_remote_publish_evidence_records(
            &malformed_status_refs,
            operation_id,
            false,
        )
        .is_err());
    }

    #[test]
    fn reconciliation_filters_only_exact_interrupted_probe_entries() {
        let operation_id = "rom-operation-17";
        let invocation_id = "rom-operation-17-f000003";
        let records = interrupted_probe_records(invocation_id);
        let record_refs = records.iter().map(String::as_str).collect::<Vec<_>>();
        let evidence =
            super::parse_remote_publish_evidence_records(&record_refs, operation_id, false)
                .unwrap();
        let digest = |bytes: &[u8]| hex::encode(Sha256::digest(bytes));
        let readback = vec![
            super::ReviewedDestinationEntry {
                relative_path: format!(
                    "roms/library/.rename-probe-{invocation_id}-exchange-source"
                ),
                kind: super::CopyEntryKind::File,
                state: super::DestinationEntryState::File {
                    identity: "1:302".to_owned(),
                    length: 16,
                    sha256: digest(b"exchange-target\n"),
                },
            },
            super::ReviewedDestinationEntry {
                relative_path: format!(
                    "roms/library/.rename-probe-{invocation_id}-occupied-source"
                ),
                kind: super::CopyEntryKind::File,
                state: super::DestinationEntryState::File {
                    identity: "1:303".to_owned(),
                    length: 16,
                    sha256: digest(b"occupied-source\n"),
                },
            },
            super::ReviewedDestinationEntry {
                relative_path: "roms/library/.rename-probe-other-exchange-source".to_owned(),
                kind: super::CopyEntryKind::File,
                state: super::DestinationEntryState::File {
                    identity: "1:304".to_owned(),
                    length: 5,
                    sha256: digest(b"other"),
                },
            },
        ];
        let verification = super::verify_reconciliation_destination_readback(
            std::path::Path::new("roms"),
            &[],
            &[],
            &evidence,
            &std::collections::BTreeSet::new(),
            &readback,
        )
        .unwrap();

        assert_eq!(verification.retained_probe_paths.len(), 2);
        assert!(!verification.destination_matches_source);
        assert!(!verification.destination_matches_baseline);
        assert!(!verification.destination_matches_partial_union);

        let operation_probe_files = &readback[..2];
        let verification = super::verify_reconciliation_destination_readback(
            std::path::Path::new("roms"),
            &[],
            &[],
            &evidence,
            &std::collections::BTreeSet::new(),
            operation_probe_files,
        )
        .unwrap();
        assert_eq!(verification.retained_probe_paths.len(), 2);
        assert!(verification.destination_matches_source);
        assert!(verification.destination_matches_baseline);

        let mut missing_exchange_recovery = records.clone();
        missing_exchange_recovery[4] =
            format!("RECOVERY_FILE {invocation_id} probe-exchange-target absent");
        let missing_exchange_recovery = missing_exchange_recovery
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let incomplete_evidence = super::parse_remote_publish_evidence_records(
            &missing_exchange_recovery,
            operation_id,
            false,
        )
        .unwrap();
        assert!(super::verify_reconciliation_destination_readback(
            std::path::Path::new("roms"),
            &[],
            &[],
            &incomplete_evidence,
            &std::collections::BTreeSet::new(),
            operation_probe_files,
        )
        .is_err());

        assert!(super::verify_reconciliation_destination_readback(
            std::path::Path::new("roms"),
            &[],
            &[],
            &evidence,
            &std::collections::BTreeSet::new(),
            &readback[1..2],
        )
        .is_err());
    }

    #[test]
    fn reconciliation_uses_android_path_separators_for_probe_locations() {
        let operation_id = "rom-operation-18";
        let invocation_id = "rom-operation-18-f000003";
        let mut records = interrupted_probe_records(invocation_id);
        records[0] = records[0].replace(
            &hex::encode(b"library/overlap.gb"),
            &hex::encode(b"C:/library/overlap.gb"),
        );
        let record_refs = records.iter().map(String::as_str).collect::<Vec<_>>();
        let evidence =
            super::parse_remote_publish_evidence_records(&record_refs, operation_id, false)
                .unwrap();
        let digest = |bytes: &[u8]| hex::encode(Sha256::digest(bytes));
        let readback = vec![
            super::ReviewedDestinationEntry {
                relative_path: format!(
                    "roms/C:/library/.rename-probe-{invocation_id}-exchange-source"
                ),
                kind: super::CopyEntryKind::File,
                state: super::DestinationEntryState::File {
                    identity: "1:402".to_owned(),
                    length: 16,
                    sha256: digest(b"exchange-target\n"),
                },
            },
            super::ReviewedDestinationEntry {
                relative_path: format!(
                    "roms/C:/library/.rename-probe-{invocation_id}-occupied-source"
                ),
                kind: super::CopyEntryKind::File,
                state: super::DestinationEntryState::File {
                    identity: "1:403".to_owned(),
                    length: 16,
                    sha256: digest(b"occupied-source\n"),
                },
            },
        ];

        let verification = super::verify_reconciliation_destination_readback(
            std::path::Path::new("roms"),
            &[],
            &[],
            &evidence,
            &std::collections::BTreeSet::new(),
            &readback,
        )
        .unwrap();
        assert!(verification.destination_matches_source);
        assert!(verification.destination_matches_baseline);
        assert_eq!(verification.retained_probe_paths.len(), 2);
    }

    #[test]
    fn quiescent_missing_status_uses_exact_partial_recovery_evidence() {
        let operation_id = "rom-operation-cleanup-status-missing";
        let invocation_id = format!("{operation_id}-f000000");
        let source_sha256 = "b".repeat(64);
        let original_sha256 = "c".repeat(64);
        let records = [
            format!("PUBLISH_STATUS {invocation_id} missing"),
            format!("RECOVERY_ROOT {invocation_id} present"),
            format!("RECOVERY_FILE {invocation_id} stage 100:200 9 {source_sha256}"),
            format!("RECOVERY_FILE {invocation_id} original 100:199 8 {original_sha256}"),
        ];
        let records = records.iter().map(String::as_str).collect::<Vec<_>>();
        assert!(parse_remote_publish_evidence_records(&records, operation_id, false).is_err());
        let evidence = parse_remote_publish_evidence_records(&records, operation_id, true).unwrap();
        assert!(evidence[&invocation_id].status.is_none());

        let source = ReviewedSourceEntry {
            relative_path: "library/game.gb".to_owned(),
            kind: CopyEntryKind::File,
            sha256: Some(source_sha256.clone()),
            length: Some(9),
        };
        let baseline = ReviewedDestinationEntry {
            relative_path: "library/game.gb".to_owned(),
            kind: CopyEntryKind::File,
            state: DestinationEntryState::File {
                identity: "100:199".to_owned(),
                length: 8,
                sha256: original_sha256,
            },
        };
        let destination = ReviewedDestinationEntry {
            relative_path: "EmuChef/library/game.gb".to_owned(),
            kind: CopyEntryKind::File,
            state: baseline.state.clone(),
        };
        let readback = vec![ReviewedDestinationEntry {
            relative_path: "library/game.gb".to_owned(),
            kind: CopyEntryKind::File,
            state: DestinationEntryState::File {
                identity: "100:200".to_owned(),
                length: 9,
                sha256: source_sha256.clone(),
            },
        }];
        let recovery_path = format!(".emuchef-rom-recovery/{operation_id}");
        let recovered_originals = verified_recovery_original_paths_for_review(
            operation_id,
            &recovery_path,
            "EmuChef",
            std::slice::from_ref(&source),
            std::slice::from_ref(&destination),
            &evidence,
            &readback,
            true,
        )
        .unwrap();
        assert!(recovered_originals.contains("library/game.gb"));
        assert!(verify_destination_matches_partial_union_with_recovery(
            std::slice::from_ref(&baseline),
            std::slice::from_ref(&source),
            &readback,
            &recovered_originals,
        )
        .is_ok());

        let mut wrong_original = evidence.clone();
        let RemoteRecoveryFile::Present { identity, .. } = &mut wrong_original
            .get_mut(&invocation_id)
            .unwrap()
            .original_file
        else {
            panic!("test fixture must retain the displaced original");
        };
        *identity = "100:201".to_owned();
        assert!(verified_recovery_original_paths_for_review(
            operation_id,
            &recovery_path,
            "EmuChef",
            &[source],
            &[destination],
            &wrong_original,
            &readback,
            true,
        )
        .is_err());
    }

    #[test]
    fn remote_journal_status_requires_quiescence_and_matching_transaction() {
        let query_id = "reconcile-query-17";
        let operation_id = "rom-operation-17";
        let owner_id = "writer-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let transaction_digest = "a".repeat(64);
        let cleaned = format!(
        "READY {query_id}\nJOURNAL {operation_id} owner=none lock=absent writer=idle terminal=cleaned helpers=complete cleanupInvocation=complete cleanupLock=released helperRoot=absent helperArtifacts=absent foreignStagedOwners=none transaction={transaction_digest}\n"
        );
        assert_eq!(
            super::parse_remote_journal_status(
                &cleaned,
                query_id,
                operation_id,
                owner_id,
                &transaction_digest
            )
            .expect("parse complete remote journal status"),
            Some(super::RemoteJournalObservation {
                artifact_cleanup: super::RemoteArtifactCleanup::Cleaned,
                recovery_artifact_cleanup: super::RemoteRecoveryArtifactCleanup::NotCreated,
                writer_lock_disposition: super::RemoteWriterLockDisposition::Released,
            })
        );

        let pending = format!(
    "READY {query_id}\nJOURNAL {operation_id} owner={owner_id} lock=owned writer=idle terminal=pending helpers=complete cleanupInvocation=complete cleanupLock=retained helperRoot=present helperArtifacts=complete foreignStagedOwners=none transaction={transaction_digest}\n"
        );
        assert_eq!(
            super::parse_remote_journal_status(
                &pending,
                query_id,
                operation_id,
                owner_id,
                &transaction_digest,
            )
            .expect("parse quiescent journal with retained artifacts"),
            Some(super::RemoteJournalObservation {
                artifact_cleanup: super::RemoteArtifactCleanup::Pending,
                recovery_artifact_cleanup: super::RemoteRecoveryArtifactCleanup::NotCreated,
                writer_lock_disposition: super::RemoteWriterLockDisposition::Retained,
            })
        );

        let quiescent_before_cleanup = format!(
            "READY {query_id}\nJOURNAL {operation_id} owner={owner_id} lock=owned writer=idle terminal=missing helpers=complete cleanupInvocation=not_started cleanupLock=not_applicable helperRoot=present helperArtifacts=complete foreignStagedOwners=none transaction={transaction_digest}\n"
        );
        assert_eq!(
            super::parse_remote_journal_status(
                &quiescent_before_cleanup,
                query_id,
                operation_id,
                owner_id,
                &transaction_digest,
            )
            .expect("parse a quiescent transaction before cleanup dispatch"),
            Some(super::RemoteJournalObservation {
                artifact_cleanup: super::RemoteArtifactCleanup::Pending,
                recovery_artifact_cleanup: super::RemoteRecoveryArtifactCleanup::NotCreated,
                writer_lock_disposition: super::RemoteWriterLockDisposition::Retained,
            })
        );
        for unresolved in [
            format!("JOURNAL {operation_id} owner=other-operation lock=owned writer=idle terminal=cleaned helpers=complete cleanupInvocation=incomplete cleanupLock=unknown helperRoot=absent helperArtifacts=absent foreignStagedOwners=none transaction={transaction_digest}"),
            format!("JOURNAL {operation_id} owner=none lock=absent writer=busy terminal=cleaned helpers=complete cleanupInvocation=complete cleanupLock=released helperRoot=absent helperArtifacts=absent foreignStagedOwners=none transaction={transaction_digest}"),
            format!("JOURNAL {operation_id} owner=none lock=absent writer=idle terminal=cleaned helpers=incomplete cleanupInvocation=complete cleanupLock=released helperRoot=absent helperArtifacts=absent foreignStagedOwners=none transaction={transaction_digest}"),
format!("JOURNAL {operation_id} owner={owner_id} lock=owned writer=idle terminal=pending helpers=complete cleanupInvocation=incomplete cleanupLock=unknown helperRoot=present helperArtifacts=complete foreignStagedOwners=none transaction={transaction_digest}"),
format!("JOURNAL {operation_id} owner=invalid lock=ambiguous writer=idle terminal=cleaned helpers=complete cleanupInvocation=complete cleanupLock=released helperRoot=absent helperArtifacts=absent foreignStagedOwners=none transaction={transaction_digest}"),
            format!("JOURNAL {operation_id} owner=none lock=absent writer=idle terminal=cleaned helpers=complete cleanupInvocation=complete cleanupLock=released helperRoot=absent helperArtifacts=absent foreignStagedOwners=none transaction={}", "b".repeat(64)),
        ] {
        let status = format!("READY {query_id}\n{unresolved}");
            assert_eq!(
                super::parse_remote_journal_status(
                &status,
                query_id,
                    operation_id,
                    owner_id,
                    &transaction_digest,
                )
                    .expect("parse non-quiescent or mismatched journal status"),
                None
            );
        }
    }

    #[cfg(unix)]
    #[derive(Default)]
    pub(super) struct RemoteJournalStatusFixtureOptions {
        pub(super) unexpected_entry: bool,
        pub(super) competing_owner: bool,
        pub(super) foreign_active_owner_legacy: bool,
        pub(super) foreign_active_owner_extra_trailing_newline: bool,
        pub(super) foreign_active_owner_missing_final_newline: bool,
        pub(super) foreign_active_transaction_legacy: bool,
        pub(super) foreign_active_transaction_extra_trailing_newline: bool,
        pub(super) foreign_active_transaction_missing_final_newline: bool,
        pub(super) foreign_active_transaction_digest_mismatch: bool,
        pub(super) foreign_active_owner_invalid: bool,
        pub(super) foreign_staged_owner: bool,
        pub(super) valid_foreign_staged_owner: bool,
        pub(super) pre_cleanup: bool,
        pub(super) failed_file_invocation_terminal: bool,
        pub(super) pre_cleanup_owner_retired: bool,
        pub(super) staged_bootstrap_failure: bool,
        pub(super) bootstrap_owner_not_published: bool,
        pub(super) legacy_escaped_bootstrap_newlines: bool,
        pub(super) legacy_bootstrap_terminal: bool,
        pub(super) legacy_escaped_later_newlines: bool,
        pub(super) canonical_owner_with_legacy_transaction: bool,
        pub(super) legacy_transaction_extra_trailing_newline: bool,
        pub(super) owner_record_extra_trailing_newline: bool,
        pub(super) started_record_extra_trailing_newline: bool,
        pub(super) retired_staged_bootstrap_owner: bool,
        pub(super) staged_bootstrap_later_dispatch: bool,
        pub(super) writer_busy: bool,
        pub(super) helper_root_present: bool,
        pub(super) cleanup_record_invalid: bool,
        pub(super) cleanup_marker_without_invocation: bool,
        pub(super) terminal_symlink: bool,
        pub(super) helper_root_symlink: bool,
        pub(super) helper_root_file: bool,
        pub(super) helper_file_missing: bool,
        pub(super) helper_digest_mismatch: bool,
        pub(super) helper_journal_missing: bool,
        pub(super) remote_state_absent: bool,
        pub(super) mutex_missing: bool,
        pub(super) cleanup_record_extra_trailing_newline: bool,
    }

    #[cfg(unix)]
    #[test]
    fn authenticated_bootstrap_exit_before_ready_proves_no_remote_dispatch() {
        let failure =
            RomExecutionFailure::bootstrap(AdbProtocolError::RemoteCommandExitedBeforeReady {
                exit_code: 121,
                stderr: b"flock: Bad file descriptor".to_vec(),
            });
        assert!(failure.is_proven_not_dispatched());
        assert!(failure.diagnostic().contains("exit status 121"));
        assert!(failure.diagnostic().contains("flock: Bad file descriptor"));
        let authority_mismatch =
            RomExecutionFailure::bootstrap(AdbProtocolError::MutationAuthorityMismatch);
        assert!(!authority_mismatch.is_proven_not_dispatched());

        let before_authority =
            RomExecutionFailure::bootstrap(AdbProtocolError::RemoteCommandExitedBeforeAuthority {
                exit_code: 121,
                stderr: b"flock: Bad file descriptor".to_vec(),
            });
        assert!(!before_authority.is_proven_not_dispatched());
        assert!(before_authority
            .diagnostic()
            .contains("flock: Bad file descriptor"));
        let uncertain = RomExecutionFailure::bootstrap(AdbProtocolError::MalformedProtocol);
        assert!(!uncertain.is_proven_not_dispatched());
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_or_present_phase_never_proves_no_remote_dispatch() {
        assert!(super::phase_proves_no_remote_dispatch::<&str>(Ok(None)));
        assert!(!super::phase_proves_no_remote_dispatch::<&str>(Ok(Some(
            super::RomPhase::BootstrapStarted,
        ))));
        assert!(!super::phase_proves_no_remote_dispatch::<&str>(Err(
            "phase evidence unreadable",
        )));
    }

    #[test]
    fn remote_journal_observation_equality_covers_state_and_ignores_query_nonce() {
        let operation_id = "rom-operation-17";
        let owner_id = "writer-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let transaction_digest = "a".repeat(64);
        let first_query = "reconcile-query-17";
        let second_query = "reconcile-query-18";
        let first_status = format!(
            "READY {first_query}\nJOURNAL {operation_id} owner={owner_id} lock=owned writer=idle terminal=pending helpers=complete cleanupInvocation=complete cleanupLock=retained helperRoot=present helperArtifacts=complete foreignStagedOwners=none transaction={transaction_digest}\n"
        );
        let same_state_with_new_query = format!(
            "READY {second_query}\nJOURNAL {operation_id} owner={owner_id} lock=owned writer=idle terminal=pending helpers=complete cleanupInvocation=complete cleanupLock=retained helperRoot=present helperArtifacts=complete foreignStagedOwners=none transaction={transaction_digest}\n"
        );
        let changed_state = format!(
            "READY {second_query}\nJOURNAL {operation_id} owner={owner_id} lock=owned writer=idle terminal=missing helpers=complete cleanupInvocation=not_started cleanupLock=not_applicable helperRoot=present helperArtifacts=complete foreignStagedOwners=none transaction={transaction_digest}\n"
        );
        let first = super::parse_remote_journal_status(
            &first_status,
            first_query,
            operation_id,
            owner_id,
            &transaction_digest,
        )
        .unwrap()
        .unwrap();
        let repeated = super::parse_remote_journal_status(
            &same_state_with_new_query,
            second_query,
            operation_id,
            owner_id,
            &transaction_digest,
        )
        .unwrap()
        .unwrap();
        let changed = super::parse_remote_journal_status(
            &changed_state,
            second_query,
            operation_id,
            owner_id,
            &transaction_digest,
        )
        .unwrap()
        .unwrap();

        assert_eq!(
            first, repeated,
            "query correlation IDs are not journal state"
        );
        assert_eq!(
            first, changed,
            "these records intentionally share the coarse cleanup and lock summaries"
        );
        assert_eq!(
            super::remote_journal_record_line(&first_status),
            super::remote_journal_record_line(&same_state_with_new_query),
            "query correlation IDs are not journal state"
        );
        let stable_identity = "c".repeat(64);
        let selected_root_identity = "d".repeat(64);
        let destination_manifest = serde_json::json!({"files": []});
        let evidence_digest_for = |second_status| {
            super::reconciliation_evidence_digest(&super::ReconciliationEvidence {
                stable_device_identity: &stable_identity,
                selected_root_identity: &selected_root_identity,
                transaction_digest: &transaction_digest,
                first_status: &first_status,
                second_status,
                destination_manifest: &destination_manifest,
                outcome: "no_change",
                cleanup_name: "not_created",
                recovery_cleanup_name: "not_created",
                recovery_directory: "",
                lock_name: "not_created",
            })
        };
        let first_evidence_digest = evidence_digest_for(&same_state_with_new_query).unwrap();
        let repeated_evidence_digest = evidence_digest_for(&same_state_with_new_query).unwrap();
        assert_eq!(
            first_evidence_digest, repeated_evidence_digest,
            "fresh query nonces must not consume another durable phase"
        );
        let changed_evidence_digest = evidence_digest_for(&changed_state).unwrap();
        assert_ne!(
            first_evidence_digest, changed_evidence_digest,
            "a changed journal record must change settlement evidence"
        );
        assert_ne!(
            super::remote_journal_record_line(&first_status),
            super::remote_journal_record_line(&changed_state),
            "different journal records must prevent reconciliation settlement"
        );
    }

    #[test]
    fn reconciliation_evidence_digest_binds_helper_status_and_recovery_inventory() {
        let operation_id = "rom-operation-20";
        let invocation_id = "rom-operation-20-f000000";
        let owner_id = "writer-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let transaction_digest = "e".repeat(64);
        let source_digest = "a".repeat(64);
        let original_digest = "b".repeat(64);
        let journal = format!(
        "JOURNAL {operation_id} owner={owner_id} lock=owned writer=idle terminal=missing helpers=incomplete cleanupInvocation=not_started cleanupLock=not_applicable helperRoot=present helperArtifacts=complete foreignStagedOwners=none transaction={transaction_digest}"
    );
        let status = format!(
        "READY query-before\nPUBLISH_STATUS {invocation_id} STATUS 2 {invocation_id} publish\nRECOVERY_ROOT {invocation_id} present\nRECOVERY_FILE {invocation_id} stage 1:42 123 {source_digest}\nRECOVERY_FILE {invocation_id} original 1:41 99 {original_digest}\n{journal}\n"
    );
        let same_evidence_with_new_query = status.replace("query-before", "query-after");
        let changed_publish_status = status.replace(
            &format!("PUBLISH_STATUS {invocation_id} STATUS 2"),
            &format!("PUBLISH_STATUS {invocation_id} STATUS 3"),
        );
        let changed_recovery_identity = status.replace("1:41 99", "1:43 99");
        let journal_first = format!(
        "READY query-before\n{journal}\nPUBLISH_STATUS {invocation_id} STATUS 2 {invocation_id} publish\nRECOVERY_ROOT {invocation_id} present\nRECOVERY_FILE {invocation_id} stage 1:42 123 {source_digest}\nRECOVERY_FILE {invocation_id} original 1:41 99 {original_digest}\n"
    );
        let stable_identity = "c".repeat(64);
        let selected_root_identity = "d:17";
        let destination_manifest = serde_json::json!({"files": []});
        let digest_for = |first_status: &str, second_status: &str| {
            super::reconciliation_evidence_digest(&super::ReconciliationEvidence {
                stable_device_identity: &stable_identity,
                selected_root_identity,
                transaction_digest: &transaction_digest,
                first_status,
                second_status,
                destination_manifest: &destination_manifest,
                outcome: "failed",
                cleanup_name: "retained",
                recovery_cleanup_name: "pending",
                recovery_directory: "/storage/emulated/0/RetroArch/roms/.emuchef-rom-recovery/test",
                lock_name: "retained",
            })
            .unwrap()
        };

        let baseline = digest_for(&status, &same_evidence_with_new_query);
        assert_eq!(baseline, digest_for(&same_evidence_with_new_query, &status));
        assert_eq!(baseline, digest_for(&journal_first, &status));
        assert_ne!(baseline, digest_for(&changed_publish_status, &status));
        assert_ne!(baseline, digest_for(&changed_recovery_identity, &status));
    }

    #[test]
    fn ambiguous_mutex_probe_response_cannot_settle_an_obligation() {
        let query_id = "reconcile-query-19";
        let operation_id = "rom-operation-19";
        let owner_id = "writer-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let transaction_digest = "b".repeat(64);
        let status = format!(
            "READY {query_id}\nJOURNAL {operation_id} owner=unknown lock=unknown writer=busy terminal=unknown helpers=incomplete cleanupInvocation=unknown cleanupLock=unknown helperRoot=unknown helperArtifacts=invalid foreignStagedOwners=unknown transaction={transaction_digest}\n"
        );

        let parsed = super::parse_remote_journal_status(
            &status,
            query_id,
            operation_id,
            owner_id,
            &transaction_digest,
        );

        if let Ok(Some(observation)) = parsed {
            assert_eq!(observation.artifact_cleanup, RemoteArtifactCleanup::Pending);
            assert_eq!(
                observation.writer_lock_disposition,
                RemoteWriterLockDisposition::Retained
            );
            assert!(
                super::reconciled_outcome(observation.artifact_cleanup, false, true, false)
                    .is_none()
            );
        }

        let possible_settlement = super::parse_remote_journal_status(
            &status,
            query_id,
            operation_id,
            owner_id,
            &transaction_digest,
        )
        .ok()
        .flatten()
        .and_then(|observation| {
            super::reconciled_outcome(observation.artifact_cleanup, false, true, false)
        });
        assert!(
            possible_settlement.is_none(),
            "an ambiguous mutex probe response must not settle an obligation"
        );
    }

    #[cfg(unix)]
    #[test]
    fn many_publish_invocation_records_fit_the_reconciliation_response_bound() {
        let operation_id = "rom-operation-many-statuses";
        let owner_id = format!("writer-{}", "a".repeat(32));
        let transaction_digest = "b".repeat(64);
        let mut invocation_ids = vec![format!("{operation_id}-bootstrap")];
        invocation_ids.extend((0..80).map(|index| format!("{operation_id}-f{index:06}")));
        invocation_ids.push(format!("{operation_id}-cleanup"));
        let batches =
            super::reconciliation_status_invocation_batches(operation_id, &invocation_ids)
                .expect("partition recovery invocations into bounded pages");
        assert_eq!(batches.len(), 5);

        let expected_files = invocation_ids
            .iter()
            .filter(|id| super::invocation_phase(operation_id, id) == Some("publish-file"))
            .cloned()
            .collect::<BTreeSet<_>>();
        let mut observed_files = BTreeSet::new();
        let mut stable_journal_record = None;
        let mut status_pages = Vec::new();
        let mut recovery_evidence = BTreeMap::new();
        for (page_index, batch) in batches.iter().enumerate() {
            let file_ids = batch
                .iter()
                .filter(|id| super::invocation_phase(operation_id, id) == Some("publish-file"))
                .collect::<Vec<_>>();
            assert!(file_ids.len() <= super::REMOTE_JOURNAL_STATUS_PAGE_INVOCATIONS);
            assert!(batch.contains(&format!("{operation_id}-bootstrap")));
            assert!(batch.contains(&format!("{operation_id}-cleanup")));
            for id in file_ids {
                assert!(
                    observed_files.insert(id.clone()),
                    "duplicate file page: {id}"
                );
            }

            let query_id = format!("reconcile-many-statuses-{page_index:02}");
            let status = run_remote_journal_status_fixture(
                &query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
                batch,
                RemoteJournalStatusFixtureOptions::default(),
            );
            assert!(
                status.len() <= super::MAX_REMOTE_JOURNAL_STATUS_PAGE_BYTES,
                "reconciliation status page exceeded its bound: {}",
                status.len()
            );
            assert!(super::parse_remote_journal_status(
                &status,
                &query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
            )
            .unwrap()
            .is_some());
            let journal_record = super::remote_journal_record_line(&status)
                .expect("status page includes a journal record")
                .to_owned();
            if let Some(stable) = &stable_journal_record {
                assert_eq!(stable, &journal_record);
            } else {
                stable_journal_record = Some(journal_record);
            }
            for (id, evidence) in
                super::parse_remote_publish_evidence(&status, operation_id).unwrap()
            {
                assert!(recovery_evidence.insert(id.clone(), evidence).is_none());
            }
            status_pages.push(status.trim_end().to_owned());
        }

        assert_eq!(observed_files, expected_files);
        assert_eq!(recovery_evidence.len(), expected_files.len());
        let combined_status = status_pages.join("\n");
        assert!(
            combined_status.len() > super::MAX_REMOTE_JOURNAL_STATUS_PAGE_BYTES,
            "fixture must exceed one bounded status response"
        );
        let records = super::remote_status_evidence_records(&combined_status)
            .expect("combined status pages retain normalized evidence");
        assert_eq!(
            records
                .iter()
                .filter(|record| record.starts_with("JOURNAL "))
                .count(),
            1,
            "matching page journals normalize to one shared record"
        );
        assert_eq!(
            records
                .iter()
                .filter(|record| record.starts_with("PUBLISH_STATUS "))
                .count(),
            expected_files.len()
        );
    }

    #[cfg(unix)]
    pub(super) fn run_remote_journal_status_fixture(
        query_id: &str,
        operation_id: &str,
        owner_id: &str,
        transaction_digest: &str,
        invocation_ids: &[String],
        options: RemoteJournalStatusFixtureOptions,
    ) -> String {
        use std::{
            io::Write,
            os::unix::fs::{symlink, PermissionsExt},
            path::Path,
            process::{Command, Stdio},
        };

        let root = tempfile::tempdir().expect("create isolated journal fixture");
        let journal_root = root.path().join("journal");
        let remote_root = root.path().join(format!("remote-{operation_id}"));
        let helper_digest = "d".repeat(64);
        let writer_lock = root.path().join("writer-lock");
        let mutex_path = root.path().join("writer-lock.mutex");
        std::fs::create_dir_all(&journal_root).expect("create journal root");
        let transaction_record: &[u8] = if options.legacy_escaped_bootstrap_newlines {
            if options.legacy_transaction_extra_trailing_newline {
                b"transaction\\n\n"
            } else {
                b"transaction\\n"
            }
        } else {
            b"transaction\n"
        };
        std::fs::write(journal_root.join("transaction.v1"), transaction_record)
            .expect("write transaction evidence");
        if options.terminal_symlink {
            symlink("transaction.v1", journal_root.join("terminal.v1"))
                .expect("write symlinked terminal evidence");
        } else if !options.pre_cleanup && !options.staged_bootstrap_failure {
            let terminal_record =
                format!("QUIESCENT {operation_id} {owner_id} {transaction_digest} cleaned");
            let terminal_record = if options.legacy_escaped_later_newlines {
                format!("{terminal_record}\\n")
            } else {
                format!("{terminal_record}\n")
            };
            std::fs::write(journal_root.join("terminal.v1"), terminal_record)
                .expect("write terminal evidence");
        }
        if (!options.pre_cleanup && !options.staged_bootstrap_failure)
            || options.cleanup_marker_without_invocation
        {
            let cleanup_record = if options.cleanup_record_invalid {
                format!("CLEANUP_STARTED {operation_id} other-owner {transaction_digest}")
            } else {
                format!("CLEANUP_STARTED {operation_id} {owner_id} {transaction_digest}")
            };
            let cleanup_record = if options.legacy_escaped_later_newlines {
                format!("{cleanup_record}\\n")
            } else {
                format!("{cleanup_record}\n")
            };
            let cleanup_record = if options.cleanup_record_extra_trailing_newline {
                format!("{cleanup_record}\n")
            } else {
                cleanup_record
            };
            std::fs::write(journal_root.join("cleanup.started"), cleanup_record)
                .expect("write cleanup evidence");
        }
        for invocation_id in invocation_ids {
            let phase = super::invocation_phase(operation_id, invocation_id)
                .expect("fixture invocation has a known phase");
            if options.pre_cleanup && phase == "cleanup" {
                continue;
            }
            if options.staged_bootstrap_failure
                && phase != "bootstrap"
                && !options.staged_bootstrap_later_dispatch
            {
                continue;
            }
            let started_record = super::invocation_started_record(
                operation_id,
                owner_id,
                transaction_digest,
                invocation_id,
                phase,
            );
            let started_record = if options.legacy_escaped_later_newlines
                || (phase == "bootstrap" && options.legacy_escaped_bootstrap_newlines)
            {
                format!("{started_record}\\n")
            } else {
                format!("{started_record}\n")
            };
            let started_record =
                if phase == "bootstrap" && options.started_record_extra_trailing_newline {
                    format!("{started_record}\n")
                } else {
                    started_record
                };
            std::fs::write(
                journal_root.join(format!("invocation-{invocation_id}.started")),
                started_record,
            )
            .expect("write invocation start evidence");
            if options.staged_bootstrap_failure {
                continue;
            }
            let terminal = if options.failed_file_invocation_terminal && phase == "publish-file" {
                format!("TERMINAL {operation_id} {owner_id} {transaction_digest} {invocation_id} 1")
            } else {
                super::invocation_terminal_record(
                    operation_id,
                    owner_id,
                    transaction_digest,
                    invocation_id,
                )
            };
            let terminal = if phase == "cleanup" {
                format!("{terminal} lock=released")
            } else {
                terminal
            };
            let terminal = if options.legacy_escaped_later_newlines
                || (phase == "bootstrap" && options.legacy_bootstrap_terminal)
            {
                format!("{terminal}\\n")
            } else {
                format!("{terminal}\n")
            };
            std::fs::write(
                journal_root.join(format!("invocation-{invocation_id}.terminal")),
                terminal,
            )
            .expect("write invocation terminal evidence");
        }
        if options.unexpected_entry {
            std::fs::write(
                journal_root.join("invocation-unexpected.temporary"),
                b"partial",
            )
            .expect("write unexpected temporary record");
        }

        if options.staged_bootstrap_failure && options.bootstrap_owner_not_published {
            std::fs::create_dir_all(&writer_lock).expect("create empty writer-lock root");
        } else if options.staged_bootstrap_failure {
            let owner_artifact = if options.retired_staged_bootstrap_owner {
                std::path::PathBuf::from(format!(
                    "{}.retired-owner-{owner_id}",
                    writer_lock.display()
                ))
            } else {
                std::path::PathBuf::from(format!(
                    "{}.staged-owner-{owner_id}",
                    writer_lock.display()
                ))
            };
            std::fs::create_dir_all(&owner_artifact).expect("create staged owner record");
            let owner_record =
                super::writer_owner_record(operation_id, owner_id, transaction_digest);
            let owner_record = if options.legacy_escaped_bootstrap_newlines
                && !options.canonical_owner_with_legacy_transaction
            {
                format!("{owner_record}\\n")
            } else {
                format!("{owner_record}\n")
            };
            let owner_record = if options.owner_record_extra_trailing_newline {
                format!("{owner_record}\n")
            } else {
                owner_record
            };
            std::fs::write(owner_artifact.join("owner.v1"), owner_record)
                .expect("write staged owner identity");
        } else if options.pre_cleanup && !options.pre_cleanup_owner_retired {
            let active_owner = writer_lock.join("active");
            std::fs::create_dir_all(&active_owner).expect("create active owner record");
            let owner_record =
                super::writer_owner_record(operation_id, owner_id, transaction_digest);
            let owner_record = if options.legacy_escaped_bootstrap_newlines
                && !options.canonical_owner_with_legacy_transaction
            {
                format!("{owner_record}\\n")
            } else {
                format!("{owner_record}\n")
            };
            std::fs::write(active_owner.join("owner.v1"), owner_record)
                .expect("write active owner identity");
        } else {
            let retired_owner = std::path::PathBuf::from(format!(
                "{}.retired-owner-{owner_id}",
                writer_lock.display()
            ));
            std::fs::create_dir_all(&retired_owner).expect("create retired owner record");
            let owner_record =
                super::writer_owner_record(operation_id, owner_id, transaction_digest);
            let owner_record = if options.legacy_escaped_bootstrap_newlines
                && !options.canonical_owner_with_legacy_transaction
            {
                format!("{owner_record}\\n")
            } else {
                format!("{owner_record}\n")
            };
            std::fs::write(retired_owner.join("owner.v1"), owner_record)
                .expect("write retired owner identity");
        }
        let other_operation_id = format!("rom-{}", "b".repeat(32));
        let other_owner = format!("writer-{}", "b".repeat(64));
        let foreign_transaction_record =
            format!(r#"{{"operationId":"{other_operation_id}","writerOwnerId":"{other_owner}"}}"#);
        let foreign_transaction = if options.foreign_active_transaction_legacy {
            format!("{foreign_transaction_record}\\n")
        } else if options.foreign_active_transaction_missing_final_newline {
            foreign_transaction_record.clone()
        } else if options.foreign_active_transaction_extra_trailing_newline {
            format!("{foreign_transaction_record}\n\n")
        } else {
            format!("{foreign_transaction_record}\n")
        };
        let other_digest = if options.foreign_active_transaction_legacy {
            super::transaction_record_digest(&foreign_transaction_record)
        } else {
            hex::encode(Sha256::digest(foreign_transaction.as_bytes()))
        };
        let foreign_journal = root.path().join(&other_operation_id);
        if options.competing_owner {
            std::fs::create_dir_all(&foreign_journal).expect("create competing journal");
            std::fs::write(
                foreign_journal.join("transaction.v1"),
                foreign_transaction.clone(),
            )
            .expect("write competing transaction");
            let active_owner = writer_lock.join("active");
            std::fs::create_dir_all(&active_owner).expect("create competing active owner");
            let owner_record =
                super::writer_owner_record(&other_operation_id, &other_owner, &other_digest);
            let mut owner_record = if options.foreign_active_owner_legacy {
                format!("{owner_record}\\n")
            } else {
                format!("{owner_record}\n")
            };
            if options.foreign_active_owner_missing_final_newline {
                owner_record.pop();
            }
            if options.foreign_active_owner_extra_trailing_newline {
                owner_record.push('\n');
            }
            std::fs::write(active_owner.join("owner.v1"), owner_record)
                .expect("write competing owner identity");
        }
        let foreign_staged_owner_id = if options.valid_foreign_staged_owner {
            other_owner.clone()
        } else {
            format!("writer-{}", "d".repeat(64))
        };
        let foreign_staged_owner_dir = std::path::PathBuf::from(format!(
            "{}.staged-owner-{foreign_staged_owner_id}",
            writer_lock.display()
        ));
        if options.foreign_staged_owner {
            std::fs::create_dir_all(&foreign_staged_owner_dir)
                .expect("create another staged owner");
            std::fs::write(
                foreign_staged_owner_dir.join("owner.v1"),
                super::writer_owner_record(
                    &format!("rom-{}", "d".repeat(32)),
                    &foreign_staged_owner_id,
                    &"e".repeat(64),
                ),
            )
            .expect("write another staged owner identity");
        } else if options.valid_foreign_staged_owner {
            std::fs::create_dir_all(&foreign_journal)
                .expect("create quiescent foreign bootstrap journal");
            std::fs::write(
                foreign_journal.join("transaction.v1"),
                foreign_transaction.clone(),
            )
            .expect("write legacy foreign transaction");
            let foreign_bootstrap_id = format!("{other_operation_id}-bootstrap");
            std::fs::write(
                foreign_journal.join(format!("invocation-{foreign_bootstrap_id}.started")),
                format!(
                    "{}{}",
                    super::invocation_started_record(
                        &other_operation_id,
                        &other_owner,
                        &other_digest,
                        &foreign_bootstrap_id,
                        "bootstrap",
                    ),
                    if options.foreign_active_transaction_legacy {
                        "\\n"
                    } else {
                        "\n"
                    }
                ),
            )
            .expect("write legacy foreign bootstrap record");
            std::fs::create_dir_all(&foreign_staged_owner_dir)
                .expect("create valid foreign staged owner");
            std::fs::write(
                foreign_staged_owner_dir.join("owner.v1"),
                format!(
                    "{}{}",
                    super::writer_owner_record(&other_operation_id, &other_owner, &other_digest,),
                    if options.foreign_active_transaction_legacy {
                        "\\n"
                    } else {
                        "\n"
                    }
                ),
            )
            .expect("write legacy foreign staged owner record");
        }
        if options.helper_root_symlink {
            let target = root.path().join("helper-root-target");
            std::fs::create_dir_all(&target).expect("create helper-root target");
            symlink(target, &remote_root).expect("create helper-root symlink");
        } else if options.helper_root_file {
            std::fs::write(&remote_root, b"not a directory").expect("create helper-root file");
        } else if options.pre_cleanup || options.helper_root_present {
            std::fs::create_dir_all(&remote_root).expect("create helper root");
            if !options.helper_file_missing {
                let helper = remote_root.join("copy-commit");
                let helper_script = "#!/bin/sh\nprintf 'missing\\n'\n";
                std::fs::write(&helper, helper_script).expect("write fixture helper");
                let mut permissions = std::fs::metadata(&helper)
                    .expect("read fixture helper permissions")
                    .permissions();
                permissions.set_mode(0o755);
                std::fs::set_permissions(&helper, permissions)
                    .expect("make fixture helper executable");
            }
            if !options.helper_journal_missing {
                let helper_journal = remote_root.join("journal");
                std::fs::create_dir(&helper_journal).expect("create helper journal");
                if options.pre_cleanup_owner_retired {
                    let source_sha256 =
                        "5c61932dc2faccf73281674e8894719a170129799be5a15a69e3531759bf8a57";
                    for invocation_id in invocation_ids {
                        if super::invocation_phase(operation_id, invocation_id)
                            == Some("publish-file")
                        {
                            let status = format!(
                                "STATUS 1 {invocation_id} publish complete roms/fixture.rom {source_sha256} 11 absent 0 {source_sha256} 11 complete complete\n"
                            );
                            std::fs::write(
                                helper_journal.join(format!(".operation-{invocation_id}.v1")),
                                status,
                            )
                            .expect("write completed helper invocation status");
                        }
                    }
                }
            }
        }
        if options.remote_state_absent {
            for path in [&journal_root, &remote_root, &writer_lock] {
                if path.exists() {
                    std::fs::remove_dir_all(path).expect("remove isolated remote evidence");
                }
            }
            for path in [
                std::path::PathBuf::from(format!(
                    "{}.staged-owner-{owner_id}",
                    writer_lock.display()
                )),
                std::path::PathBuf::from(format!(
                    "{}.retired-owner-{owner_id}",
                    writer_lock.display()
                )),
            ] {
                if path.exists() {
                    std::fs::remove_dir_all(path).expect("remove isolated owner evidence");
                }
            }
        }
        if !options.mutex_missing {
            std::fs::write(&mutex_path, b"mutex").expect("create isolated writer mutex");
        }
        let mutex_bytes_before = (!options.mutex_missing)
            .then(|| std::fs::read(&mutex_path).expect("read isolated writer mutex"));

        let staged_owner_dir =
            std::path::PathBuf::from(format!("{}.staged-owner-{owner_id}", writer_lock.display()));
        let retired_owner_dir = std::path::PathBuf::from(format!(
            "{}.retired-owner-{owner_id}",
            writer_lock.display()
        ));
        let owner_artifact_dir =
            if options.retired_staged_bootstrap_owner || options.pre_cleanup_owner_retired {
                &retired_owner_dir
            } else {
                &staged_owner_dir
            };
        let owner_evidence_before = (options.staged_bootstrap_failure
            && !options.bootstrap_owner_not_published
            || options.pre_cleanup_owner_retired)
            .then(|| std::fs::read(owner_artifact_dir.join("owner.v1")).unwrap());
        let active_owner_path = writer_lock.join("active/owner.v1");
        let active_owner_before = options
            .competing_owner
            .then(|| std::fs::read(&active_owner_path).unwrap());
        let foreign_staged_owner_before = (options.foreign_staged_owner
            || options.valid_foreign_staged_owner)
            .then(|| std::fs::read(foreign_staged_owner_dir.join("owner.v1")).unwrap());
        let foreign_staged_encoding = if options.foreign_active_transaction_legacy {
            "legacy"
        } else {
            "canonical"
        };
        let foreign_staged_evidence = if options.valid_foreign_staged_owner {
            format!(
                "{other_operation_id},{other_owner},{other_digest},{foreign_staged_encoding},{foreign_staged_encoding},{foreign_staged_encoding};"
            )
        } else {
            String::new()
        };
        let foreign_staged_evidence_digest =
            hex::encode(Sha256::digest(foreign_staged_evidence.as_bytes()));
        let foreign_staged_journal_before = options.valid_foreign_staged_owner.then(|| {
            let mut entries = std::fs::read_dir(&foreign_journal)
                .expect("read foreign staged-owner journal before status")
                .map(|entry| {
                    let entry = entry.expect("read foreign staged-owner journal entry");
                    (
                        entry.file_name(),
                        std::fs::read(entry.path()).expect("read foreign journal record"),
                    )
                })
                .collect::<Vec<_>>();
            entries.sort_by_key(|(name, _)| name.clone());
            entries
        });
        let foreign_remote_root = std::path::PathBuf::from(format!(
            "{}{}",
            remote_root
                .to_string_lossy()
                .strip_suffix(operation_id)
                .expect("fixture remote root ends with its operation ID"),
            other_operation_id
        ));
        let foreign_remote_root_existed_before = foreign_remote_root.exists();
        let writer_lock_root_existed_before = writer_lock.exists();
        let helper_root_existed_before = remote_root.exists();
        let helper_artifacts_before = options.pre_cleanup_owner_retired.then(|| {
            let helper = std::fs::read(remote_root.join("copy-commit"))
                .expect("read fixture helper before status query");
            let mut journal = std::fs::read_dir(remote_root.join("journal"))
                .expect("read helper journal before status query")
                .map(|entry| {
                    let entry = entry.expect("read helper journal entry");
                    (
                        entry.file_name(),
                        std::fs::read(entry.path()).expect("read helper journal record"),
                    )
                })
                .collect::<Vec<_>>();
            journal.sort_by_key(|(name, _)| name.clone());
            assert!(
                journal.iter().any(|(_, record)| {
                    let line = String::from_utf8_lossy(record);
                    let fields = line.split_ascii_whitespace().collect::<Vec<_>>();
                    fields.len() == 14
                        && fields[0] == "STATUS"
                        && fields[1] == "1"
                        && invocation_ids.iter().any(|id| id == fields[2])
                        && fields[3] == "publish"
                        && fields[4] == "complete"
                        && fields[5] == "roms/fixture.rom"
                        && super::is_sha256(fields[6])
                        && fields[7] == "11"
                        && fields[8] == "absent"
                        && fields[9] == "0"
                        && fields[10] == fields[6]
                        && fields[11] == "11"
                        && fields[12] == "complete"
                        && fields[13] == "complete"
                }),
                "pre-cleanup fixture must contain a complete helper journal record"
            );
            (helper, journal)
        });
        let journal_before =
            if options.staged_bootstrap_failure || options.pre_cleanup_owner_retired {
                let mut entries = std::fs::read_dir(&journal_root)
                    .expect("read journal fixture before status query")
                    .map(|entry| {
                        let entry = entry.expect("read journal fixture entry");
                        (
                            entry.file_name(),
                            std::fs::read(entry.path()).expect("read journal fixture record"),
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_by_key(|(name, _)| name.clone());
                Some(entries)
            } else {
                None
            };

        let bin = root.path().join("bin");
        std::fs::create_dir_all(&bin).expect("create fake command directory");
        let write_executable = |path: &Path, contents: &str| {
            std::fs::write(path, contents).expect("write fake command");
            let mut permissions = std::fs::metadata(path)
                .expect("read fake command permissions")
                .permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(path, permissions).expect("make fake command executable");
        };
        write_executable(
            &bin.join("toybox"),
            "#!/bin/sh\nif [ \"$1\" = stat ]; then\n shift\n if [ \"$1\" = -L ]; then shift; fi\n [ \"$1\" = -c ] || exit 2\n case \"$2\" in\n '%d:%i:%u:%a') printf '0:4242:2000:600\\n' ;;\n *) exit 2 ;;\n esac\nelif [ \"$1\" = grep ]; then\n shift\n grep \"$@\"\nelif [ \"$1\" = flock ]; then\n [ \"$TEST_WRITER_BUSY\" = 1 ] && exit 1\n exit 0\nelse\n exit 2\nfi\n",
        );
        write_executable(
            &bin.join("sha256sum"),
            "#!/bin/sh\nif [ -z \"$1\" ]; then\n  normalized_record=$(cat) || exit 1\n  if [ \"$normalized_record\" = transaction ]; then printf '%s  -\\n' \"$TEST_NORMALIZED_TRANSACTION_DIGEST\";\n  elif [ \"$normalized_record\" = \"$TEST_FOREIGN_TRANSACTION_RECORD\" ]; then printf '%s  -\\n' \"$TEST_FOREIGN_TRANSACTION_DIGEST\";\n  elif [ \"$normalized_record\" = \"$TEST_FOREIGN_STAGED_EVIDENCE\" ]; then printf '%s  -\\n' \"$TEST_FOREIGN_STAGED_EVIDENCE_DIGEST\";\n  else exit 1; fi\n  exit 0\nfi\ncase \"$1\" in\n  */copy-commit)\n    if [ \"$TEST_HELPER_DIGEST_MISMATCH\" = 1 ]; then printf '%s  %s\\n' \"$TEST_MISMATCH_DIGEST\" \"$1\"; else printf '%s  %s\\n' \"$TEST_HELPER_DIGEST\" \"$1\"; fi\n    ;;\n  */$TEST_FOREIGN_OPERATION_ID/transaction.v1)\n    if [ \"$TEST_FOREIGN_TRANSACTION_DIGEST_MISMATCH\" = 1 ]; then printf '%s  %s\\n' \"$TEST_MISMATCH_DIGEST\" \"$1\";\n    elif [ \"$TEST_FOREIGN_TRANSACTION_LEGACY\" = 1 ]; then printf '%s  %s\\n' \"$TEST_FOREIGN_RAW_TRANSACTION_DIGEST\" \"$1\";\n    else printf '%s  %s\\n' \"$TEST_FOREIGN_TRANSACTION_DIGEST\" \"$1\"; fi\n    ;;\n  *)\n    if [ \"$TEST_LEGACY_ESCAPED_BOOTSTRAP\" = 1 ]; then printf '%s  %s\\n' \"$TEST_RAW_TRANSACTION_DIGEST\" \"$1\"; else printf '%s  %s\\n' \"$TEST_TRANSACTION_DIGEST\" \"$1\"; fi\n    ;;\nesac\n",
        );

        let path = std::env::var_os("PATH").unwrap_or_default();
        let path = std::iter::once(bin.clone()).chain(std::env::split_paths(&path));
        let path = std::env::join_paths(path).expect("build isolated command path");
        let mut command = super::remote_journal_status_command(
            operation_id,
            owner_id,
            query_id,
            transaction_digest,
            &helper_digest,
            &journal_root.to_string_lossy(),
            &remote_root.to_string_lossy(),
            "/storage/emulated/0",
            "1:2",
            &format!("/storage/emulated/0/.emuchef-rom-recovery/{operation_id}"),
            invocation_ids,
        )
        .expect("build remote status command");
        command = command
            .replace(super::ROM_WRITER_LOCK_PATH, &writer_lock.to_string_lossy())
            .replace(super::ROM_WRITER_MUTEX_PATH, &mutex_path.to_string_lossy());
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(command)
            .env("PATH", path)
            .env("TEST_TRANSACTION_DIGEST", transaction_digest)
            .env("TEST_FOREIGN_OPERATION_ID", &other_operation_id)
            .env(
                "TEST_FOREIGN_TRANSACTION_RECORD",
                &foreign_transaction_record,
            )
            .env("TEST_FOREIGN_TRANSACTION_DIGEST", &other_digest)
            .env("TEST_FOREIGN_STAGED_EVIDENCE", &foreign_staged_evidence)
            .env(
                "TEST_FOREIGN_STAGED_EVIDENCE_DIGEST",
                &foreign_staged_evidence_digest,
            )
            .env("TEST_FOREIGN_RAW_TRANSACTION_DIGEST", "f".repeat(64))
            .env(
                "TEST_FOREIGN_TRANSACTION_LEGACY",
                if options.foreign_active_transaction_legacy {
                    "1"
                } else {
                    "0"
                },
            )
            .env(
                "TEST_FOREIGN_TRANSACTION_DIGEST_MISMATCH",
                if options.foreign_active_transaction_digest_mismatch {
                    "1"
                } else {
                    "0"
                },
            )
            .env(
                "TEST_LEGACY_ESCAPED_BOOTSTRAP",
                if options.legacy_escaped_bootstrap_newlines {
                    "1"
                } else {
                    "0"
                },
            )
            .env(
                "TEST_RAW_TRANSACTION_DIGEST",
                hex::encode(Sha256::digest(b"transaction\\n")),
            )
            .env(
                "TEST_NORMALIZED_TRANSACTION_DIGEST",
                super::transaction_record_digest("transaction"),
            )
            .env("TEST_HELPER_DIGEST", &helper_digest)
            .env(
                "TEST_WRITER_BUSY",
                if options.writer_busy { "1" } else { "0" },
            )
            .env(
                "TEST_HELPER_DIGEST_MISMATCH",
                if options.helper_digest_mismatch {
                    "1"
                } else {
                    "0"
                },
            )
            .env("TEST_MISMATCH_DIGEST", "e".repeat(64))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run generated status command");
        writeln!(
            child.stdin.as_mut().expect("open status command input"),
            "COMMIT {query_id}"
        )
        .expect("send status command commit");
        let output = child.wait_with_output().expect("wait for status command");
        if options.mutex_missing || options.foreign_active_owner_invalid {
            assert!(
                !output.status.success(),
                "invalid recovery evidence must fail closed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                !String::from_utf8_lossy(&output.stdout).contains("JOURNAL"),
                "invalid evidence must not produce quiescence evidence"
            );
        } else {
            assert!(
                output.status.success(),
                "status command failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        if let Some(bytes_before) = mutex_bytes_before {
            assert_eq!(
                std::fs::read(&mutex_path).expect("read writer mutex after observation"),
                bytes_before,
                "read-only reconciliation changed the mutex file"
            );
        } else {
            assert!(
                !mutex_path.exists(),
                "read-only reconciliation created a missing mutex"
            );
        }
        if let Some(owner_record) = owner_evidence_before {
            assert_eq!(
                std::fs::read(owner_artifact_dir.join("owner.v1"))
                    .expect("read owner evidence after status query"),
                owner_record,
                "read-only reconciliation changed owner evidence"
            );
            if let Some(active_record) = active_owner_before {
                assert_eq!(
                    std::fs::read(&active_owner_path)
                        .expect("read active owner after status query"),
                    active_record,
                    "read-only reconciliation changed active ownership"
                );
            } else {
                assert!(
                    !writer_lock.join("active").exists(),
                    "read-only reconciliation created active ownership"
                );
            }
            assert_eq!(
                writer_lock.exists(),
                writer_lock_root_existed_before,
                "read-only reconciliation changed writer-lock root presence"
            );
            let mut entries = std::fs::read_dir(&journal_root)
                .expect("read journal fixture after status query")
                .map(|entry| {
                    let entry = entry.expect("read journal fixture entry");
                    (
                        entry.file_name(),
                        std::fs::read(entry.path()).expect("read journal fixture record"),
                    )
                })
                .collect::<Vec<_>>();
            entries.sort_by_key(|(name, _)| name.clone());
            assert_eq!(
                Some(entries),
                journal_before,
                "read-only reconciliation changed durable journal evidence"
            );
            if options.retired_staged_bootstrap_owner || options.pre_cleanup_owner_retired {
                assert!(
                    !staged_owner_dir.exists(),
                    "read-only reconciliation recreated a staged owner"
                );
            } else {
                assert!(
                    !retired_owner_dir.exists(),
                    "read-only reconciliation retired the staged owner"
                );
            }
            assert_eq!(
                remote_root.exists(),
                helper_root_existed_before,
                "read-only reconciliation changed helper-root presence"
            );
            if let Some((helper_before, journal_before)) = helper_artifacts_before {
                assert_eq!(
                    std::fs::read(remote_root.join("copy-commit"))
                        .expect("read fixture helper after status query"),
                    helper_before,
                    "read-only reconciliation changed the helper binary"
                );
                let mut journal_after = std::fs::read_dir(remote_root.join("journal"))
                    .expect("read helper journal after status query")
                    .map(|entry| {
                        let entry = entry.expect("read helper journal entry");
                        (
                            entry.file_name(),
                            std::fs::read(entry.path()).expect("read helper journal record"),
                        )
                    })
                    .collect::<Vec<_>>();
                journal_after.sort_by_key(|(name, _)| name.clone());
                assert_eq!(
                    journal_after, journal_before,
                    "read-only reconciliation changed helper journal contents"
                );
            }
        }
        if let Some(owner_record) = foreign_staged_owner_before {
            assert_eq!(
                std::fs::read(foreign_staged_owner_dir.join("owner.v1"))
                    .expect("read other staged owner after status query"),
                owner_record,
                "read-only reconciliation changed another owner's staged record"
            );
        }
        if let Some(journal_before) = foreign_staged_journal_before {
            let mut journal_after = std::fs::read_dir(&foreign_journal)
                .expect("read foreign staged-owner journal after status")
                .map(|entry| {
                    let entry = entry.expect("read foreign staged-owner journal entry");
                    (
                        entry.file_name(),
                        std::fs::read(entry.path()).expect("read foreign journal record"),
                    )
                })
                .collect::<Vec<_>>();
            journal_after.sort_by_key(|(name, _)| name.clone());
            assert_eq!(
                journal_after, journal_before,
                "read-only reconciliation changed foreign bootstrap evidence"
            );
            assert_eq!(
                foreign_remote_root.exists(),
                foreign_remote_root_existed_before,
                "read-only reconciliation changed foreign helper artifacts"
            );
        }
        String::from_utf8(output.stdout).expect("status command output is UTF-8")
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_expands_compact_index_range() {
        let query_id = "reconcile-query-21";
        let operation_id = "rom-operation-21";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = "b".repeat(64);
        let mut invocation_ids = vec![format!("{operation_id}-bootstrap")];
        invocation_ids.extend((0..254).map(|index| format!("{operation_id}-f{index:06}")));
        invocation_ids.push(format!("{operation_id}-cleanup"));

        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions::default(),
        );
        assert!(output.contains("helpers=complete"), "{output}");
        assert!(
            output.contains("cleanupInvocation=complete cleanupLock=released"),
            "{output}"
        );
        assert!(
            super::parse_remote_journal_status(
                &output,
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
            )
            .expect("parse status after expanding compact range")
            .is_some(),
            "{output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_rejects_unexpected_journal_records() {
        let query_id = "reconcile-query-18";
        let operation_id = "rom-operation-18";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = "a".repeat(64);
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-cleanup"),
        ];
        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                unexpected_entry: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert!(output.contains("helpers=incomplete"), "{output}");
        assert_eq!(
            super::parse_remote_journal_status(
                &output,
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
            )
            .expect("parse journal status with an unexpected record"),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_rejects_mismatched_cleanup_record() {
        let query_id = "reconcile-query-cleanup";
        let operation_id = "rom-operation-cleanup";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = "a".repeat(64);
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-cleanup"),
        ];
        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                cleanup_record_invalid: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );
        assert!(output.contains("terminal=invalid"), "{output}");
        assert!(output.contains("helpers=incomplete"), "{output}");
        assert_eq!(
            super::parse_remote_journal_status(
                &output,
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
            )
            .expect("parse status with mismatched cleanup record"),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_rejects_cleanup_marker_without_invocation_records() {
        let query_id = "reconcile-query-cleanup-marker";
        let operation_id = "rom-operation-cleanup-marker";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = "a".repeat(64);
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-cleanup"),
        ];
        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                pre_cleanup: true,
                cleanup_marker_without_invocation: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert!(output.contains("helpers=incomplete"), "{output}");
        assert_eq!(
            super::parse_remote_journal_status(
                &output,
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
            )
            .expect("parse status with a cleanup marker but no invocation record"),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_rejects_retired_owner_while_another_is_active() {
        let query_id = "reconcile-query-19";
        let operation_id = "rom-operation-19";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = "a".repeat(64);
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-cleanup"),
        ];
        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                competing_owner: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert_eq!(
            super::parse_remote_journal_status(
                &output,
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
            )
            .expect("parse journal status with a newer active owner"),
            None,
            "{output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_rejects_symlinked_terminal_evidence() {
        let query_id = "reconcile-query-20";
        let operation_id = "rom-operation-20";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = "a".repeat(64);
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-cleanup"),
        ];
        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                pre_cleanup: true,
                terminal_symlink: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert!(output.contains("terminal=invalid"), "{output}");
        assert_eq!(
            super::parse_remote_journal_status(
                &output,
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
            )
            .expect("parse journal status with a symlinked terminal record"),
            None,
            "{output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_rejects_non_directory_helper_roots() {
        let query_id = "reconcile-query-21";
        let operation_id = "rom-operation-21";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = "a".repeat(64);
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-cleanup"),
        ];

        for (helper_root_symlink, helper_root_file) in [(true, false), (false, true)] {
            let output = run_remote_journal_status_fixture(
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
                &invocation_ids,
                RemoteJournalStatusFixtureOptions {
                    pre_cleanup: true,
                    helper_root_symlink,
                    helper_root_file,
                    ..RemoteJournalStatusFixtureOptions::default()
                },
            );
            assert!(output.contains("helperRoot=invalid"), "{output}");
            assert_eq!(
                super::parse_remote_journal_status(
                    &output,
                    query_id,
                    operation_id,
                    &owner_id,
                    &transaction_digest,
                )
                .expect("parse journal status with invalid helper-root type"),
                None,
                "{output}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_rejects_extra_newline_in_completed_invocation_evidence() {
        use std::io::Write;

        let temporary = tempfile::tempdir().expect("create cleanup fixture");
        let operation_id = format!("rom-{}", "a".repeat(32));
        let owner_id = format!("writer-{}", "b".repeat(64));
        let transaction = serde_json::json!({
            "operationId": operation_id,
            "writerOwnerId": owner_id,
        })
        .to_string();
        let digest = super::transaction_record_digest(&transaction);
        let journal = temporary.path().join("journal").join(&operation_id);
        let writer_lock = temporary.path().join("writer-lock");
        let active_owner = writer_lock.join("active");
        let remote_root = temporary.path().join("remote");
        std::fs::create_dir_all(&journal).expect("create operation journal");
        std::fs::create_dir_all(&active_owner).expect("create active owner");
        std::fs::create_dir_all(&remote_root).expect("create remote helper root");
        std::fs::write(journal.join("transaction.v1"), format!("{transaction}\n"))
            .expect("write transaction record");
        std::fs::write(
            active_owner.join("owner.v1"),
            format!(
                "{}\n",
                super::writer_owner_record(&operation_id, &owner_id, &digest)
            ),
        )
        .expect("write owner record");
        let bootstrap_id = format!("{operation_id}-bootstrap");
        let started = super::invocation_started_record(
            &operation_id,
            &owner_id,
            &digest,
            &bootstrap_id,
            "bootstrap",
        );
        std::fs::write(
            journal.join(format!("invocation-{bootstrap_id}.started")),
            format!("{started}\n\n"),
        )
        .expect("write malformed dispatch record");
        std::fs::write(
            journal.join(format!("invocation-{bootstrap_id}.terminal")),
            format!(
                "{}\n",
                super::invocation_terminal_record(&operation_id, &owner_id, &digest, &bootstrap_id,)
            ),
        )
        .expect("write terminal record");

        let command = super::cleanup_command(
            &remote_root.to_string_lossy(),
            "1:2",
            &operation_id,
            &format!("{operation_id}-cleanup"),
            &journal.to_string_lossy(),
            &writer_lock.to_string_lossy(),
            &owner_id,
            &[bootstrap_id],
            &digest,
        );
        let command = format!(
            "toybox() {{ if [ \"$1\" = stat ]; then printf '1:2\\n'; else command \"$@\"; fi; }}\n{command}"
        );
        let mut child = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(command)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("run cleanup command");
        writeln!(
            child.stdin.as_mut().expect("open cleanup command input"),
            "COMMIT {operation_id}-cleanup"
        )
        .expect("send cleanup command commit");
        let output = child.wait_with_output().expect("wait for cleanup command");

        assert!(
            !output.status.success(),
            "cleanup accepted a dispatch record with extra trailing newlines"
        );
        assert!(
            remote_root.exists(),
            "cleanup changed the remote helper root"
        );
        assert!(!journal.join("cleanup.started").exists());
        assert!(active_owner.join("owner.v1").exists());
    }

    #[cfg(unix)]
    #[test]
    fn generated_cleanup_command_emits_host_validated_owner_acknowledgment() {
        use std::io::Write;

        let temporary = tempfile::tempdir().expect("create cleanup fixture");
        let operation_id = format!("rom-{}", "a".repeat(32));
        let owner_id = format!("writer-{}", "b".repeat(64));
        let cleanup_id = format!("{operation_id}-cleanup");
        let transaction = serde_json::json!({
            "operationId": operation_id,
            "writerOwnerId": owner_id,
        })
        .to_string();
        let transaction_digest = super::transaction_record_digest(&transaction);
        let journal = temporary.path().join("journal").join(&operation_id);
        let writer_lock = temporary.path().join("writer-lock");
        let active_owner = writer_lock.join("active");
        let remote_root = temporary.path().join("remote");
        std::fs::create_dir_all(&journal).expect("create operation journal");
        std::fs::create_dir_all(&active_owner).expect("create active owner");
        std::fs::create_dir_all(&remote_root).expect("create helper root");
        std::fs::write(journal.join("transaction.v1"), format!("{transaction}\n"))
            .expect("write transaction record");
        let owner_record =
            super::writer_owner_record(&operation_id, &owner_id, &transaction_digest);
        std::fs::write(active_owner.join("owner.v1"), format!("{owner_record}\n"))
            .expect("write owner record");
        std::fs::write(remote_root.join("helper.sh"), "verified helper")
            .expect("write helper fixture");

        let bootstrap_id = format!("{operation_id}-bootstrap");
        std::fs::write(
            journal.join(format!("invocation-{bootstrap_id}.started")),
            format!(
                "{}\n",
                super::invocation_started_record(
                    &operation_id,
                    &owner_id,
                    &transaction_digest,
                    &bootstrap_id,
                    "bootstrap",
                )
            ),
        )
        .expect("write bootstrap start record");
        std::fs::write(
            journal.join(format!("invocation-{bootstrap_id}.terminal")),
            format!(
                "{}\n",
                super::invocation_terminal_record(
                    &operation_id,
                    &owner_id,
                    &transaction_digest,
                    &bootstrap_id,
                )
            ),
        )
        .expect("write bootstrap terminal record");

        let generated = super::cleanup_command(
            &remote_root.to_string_lossy(),
            "1:2",
            &operation_id,
            &cleanup_id,
            &journal.to_string_lossy(),
            &writer_lock.to_string_lossy(),
            &owner_id,
            &[bootstrap_id],
            &transaction_digest,
        );
        let command = format!(
            "toybox() {{ if [ \"$1\" = stat ]; then printf '1:2\\n'; else command \"$@\"; fi; }}\n\
             sha256sum() {{ if command -v shasum >/dev/null 2>&1; then command shasum -a 256 \"$@\"; else command sha256sum \"$@\"; fi; }}\n\
             {generated}"
        );
        let mut child = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(command)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("run generated cleanup command");
        writeln!(
            child.stdin.as_mut().expect("open cleanup command input"),
            "COMMIT {cleanup_id}"
        )
        .expect("send cleanup commit");
        let output = child
            .wait_with_output()
            .expect("wait for generated cleanup command");
        let expected = format!(
            "READY {cleanup_id}\nQUIESCENT {operation_id} {owner_record} cleaned lock=released\n"
        );

        assert!(
            output.status.success(),
            "cleanup exited {:?}; stdout: {:?}; stderr: {:?}",
            output.status.code(),
            output.stdout,
            output.stderr
        );
        assert_eq!(output.stdout, expected.as_bytes());
        assert!(matches!(
            super::validate_cleanup_acknowledgment(
                output.status.code().unwrap_or(-1),
                &output.stdout,
                &output.stderr,
                &operation_id,
                &cleanup_id,
                &owner_record,
            ),
            Some((
                super::RemoteArtifactCleanup::Cleaned,
                super::RemoteWriterLockDisposition::Released,
            ))
        ));
        let other_owner_record = format!(
            "OWNER {operation_id} writer-{} {transaction_digest}",
            "c".repeat(64)
        );
        assert!(super::validate_cleanup_acknowledgment(
            0,
            &output.stdout,
            &[],
            &operation_id,
            &cleanup_id,
            &other_owner_record,
        )
        .is_none());
        assert!(super::validate_cleanup_acknowledgment(
            0,
            &output.stdout,
            b"unexpected stderr",
            &operation_id,
            &cleanup_id,
            &owner_record,
        )
        .is_none());
        assert!(super::validate_cleanup_acknowledgment(
            1,
            &output.stdout,
            &[],
            &operation_id,
            &cleanup_id,
            &owner_record,
        )
        .is_none());
        assert!(!remote_root.exists(), "cleanup did not remove helper root");
        assert!(
            writer_lock
                .with_file_name(format!("writer-lock.retired-owner-{owner_id}"))
                .join("owner.v1")
                .is_file(),
            "cleanup did not retire the exact owner record"
        );
    }

    #[test]
    fn destination_baseline_comparison_uses_paths_and_content_not_inode_numbers() {
        let baseline = vec![super::ReviewedDestinationEntry {
            relative_path: "game.rom".to_owned(),
            kind: super::CopyEntryKind::File,
            state: super::DestinationEntryState::File {
                identity: "8:101".to_owned(),
                length: 4,
                sha256: "a".repeat(64),
            },
        }];
        let same_contents = vec![super::ReviewedDestinationEntry {
            relative_path: "game.rom".to_owned(),
            kind: super::CopyEntryKind::File,
            state: super::DestinationEntryState::File {
                identity: "8:202".to_owned(),
                length: 4,
                sha256: "a".repeat(64),
            },
        }];
        assert!(super::verify_destination_matches_baseline(&baseline, &same_contents).is_ok());

        let changed_contents = vec![super::ReviewedDestinationEntry {
            relative_path: "game.rom".to_owned(),
            kind: super::CopyEntryKind::File,
            state: super::DestinationEntryState::File {
                identity: "8:202".to_owned(),
                length: 4,
                sha256: "b".repeat(64),
            },
        }];
        assert!(super::verify_destination_matches_baseline(&baseline, &changed_contents).is_err());
    }

    #[test]
    fn helper_commands_bind_reviewed_paths_and_cleanup_identity() {
        let digest = "a".repeat(64);
        assert_eq!(
            helper_publish_stream_command(
                "/tmp/helper",
                "/storage/emulated/0",
                "1:2",
                "/tmp/stage",
            ".emuchef-rom-recovery/op-1",
            "op-1",
                "roms/game.rom",
                "absent",
                &digest,
                "op-1",
                42,
            ),
            format!(
            "'/tmp/helper' '/storage/emulated/0' '/storage/emulated/0' '1:2' '/tmp/stage' publish-stream 'roms/game.rom' 'absent' {digest} op-1 42 '.emuchef-rom-recovery/op-1' op-1"
            )
        );
        assert_eq!(
            helper_publish_directory_command(
                "/tmp/helper",
                "/storage/emulated/0",
                "1:2",
                "/tmp/stage",
                "roms",
                "op-1",
            ),
            "'/tmp/helper' '/storage/emulated/0' '/storage/emulated/0' '1:2' '/tmp/stage' publish-directory 'roms' absent op-1"
        );

        let completed_invocations = vec!["op-1-bootstrap".to_owned(), "op-1-f000000".to_owned()];
        let transaction_digest = "a".repeat(64);
        let cleanup = cleanup_command(
            "/tmp/remote",
            "1:2",
            "op-1",
            "op-1-cleanup",
            "/data/local/tmp/.emuchef-rom-journals/op-1",
            ROM_WRITER_LOCK_PATH,
            "op-1",
            &completed_invocations,
            &transaction_digest,
        );
        let ready = cleanup.find("READY op-1-cleanup").unwrap();
        let commit = cleanup.find("COMMIT op-1-cleanup").unwrap();
        let remove = cleanup.find("toybox rm -r").unwrap();
        assert!(ready < commit && commit < remove);
        assert!(cleanup.contains("test ! -L '/tmp/remote'"));
        assert!(cleanup.contains("[ \"$identity\" = '1:2' ]"));
        assert!(cleanup.contains("toybox rm -r '/tmp/remote'"));
        assert!(cleanup.contains("QUIESCENT %s %s %s lock=%s"));
        assert!(!cleanup.contains("set -- $owner"));
        let expected_owner_record =
            shell_quote(&writer_owner_record("op-1", "op-1", &transaction_digest));
        assert!(cleanup.contains(&format!(
            "printf 'QUIESCENT %s %s %s lock=%s\\n' 'op-1' {expected_owner_record} \"$cleanup\""
        )));
        assert!(!cleanup.contains("\"$owner\""));
        assert!(cleanup.contains(
            "for completed_invocation in 'op-1-bootstrap:bootstrap' 'op-1-f000000:publish-file';"
        ));
        assert!(cleanup.contains("invocation-\"$invocation_id\".terminal"));
        assert!(cleanup.contains(
        "DISPATCH $rom_operation_id $rom_owner_id $rom_transaction_digest $invocation_id $phase"
    ));
        assert!(cleanup.contains(
            "TERMINAL $rom_operation_id $rom_owner_id $rom_transaction_digest $invocation_id 0"
        ));
        assert!(cleanup.contains(
        "toybox mv '/data/local/tmp/.emuchef-rom-writer/active' '/data/local/tmp/.emuchef-rom-writer.retired-owner-op-1'"
    ));
        assert!(
            !cleanup.contains("toybox rm '/data/local/tmp/.emuchef-rom-writer/active/owner.v1'")
        );
        assert!(!cleanup.contains("toybox rmdir '/data/local/tmp/.emuchef-rom-writer'"));
        assert!(!cleanup.contains("toybox rm -r '/data/local/tmp/.emuchef-rom-writer'"));
    }

    #[cfg(unix)]
    #[test]
    fn source_collection_records_file_digest_length_and_directories() {
        let temporary = tempfile::tempdir().unwrap();
        let rom_directory = temporary.path().join("roms");
        std::fs::create_dir(&rom_directory).unwrap();
        std::fs::write(rom_directory.join("game.rom"), b"ROM!").unwrap();
        let source = ReviewedSourceTree::open(temporary.path()).unwrap();

        let entries = collect_source_entries(&source).unwrap();
        let directory = entries
            .iter()
            .find(|entry| entry.relative_path == "roms")
            .unwrap();
        assert_eq!(directory.kind, CopyEntryKind::Directory);
        assert_eq!(directory.sha256, None);
        assert_eq!(directory.length, None);

        let file = entries
            .iter()
            .find(|entry| entry.relative_path == "roms/game.rom")
            .unwrap();
        assert_eq!(file.kind, CopyEntryKind::File);
        assert_eq!(file.length, Some(4));
        assert!(file.sha256.as_deref().is_some_and(is_sha256));
    }

    #[cfg(windows)]
    #[test]
    fn windows_reviewed_source_fails_closed_without_file_identity() {
        let temporary = tempfile::tempdir().unwrap();
        let source_directory = temporary.path().join("roms");
        std::fs::create_dir(&source_directory).unwrap();
        std::fs::write(source_directory.join("game.rom"), b"ROM!").unwrap();

        let error = match ReviewedSourceTree::open(&source_directory) {
            Ok(_) => panic!("reviewed source should reject missing Windows file identity"),
            Err(error) => error,
        };
        assert!(
            error.contains("reviewed ROM source file identity changed"),
            "{error}"
        );
    }

    #[test]
    fn device_property_parser_rejects_incomplete_duplicate_malformed_and_unbounded_data() {
        let valid = device_property_response("14.0", "34", "arm64-v8a");
        let cases = [
            (valid.replace("SDK=34\n", ""), "complete identity set"),
            (format!("{valid}EXTRA=value\n"), "complete identity set"),
            (format!("{valid}SDK=34\n"), "duplicate key"),
            (valid.replace("SDK=34\n", "not-a-property\n"), "malformed"),
            (
                valid.replace(
                    "MODEL=Pocket S2\n",
                    &format!("MODEL={}\n", "x".repeat(1025)),
                ),
                "review bound",
            ),
            (
                valid.replace("MODEL=Pocket S2\n", "MODEL=bad\tmodel\n"),
                "review bound",
            ),
        ];
        for (response, expected) in cases {
            let error = parse_device_properties(response.as_bytes()).unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
        assert!(parse_device_properties(&[0xff])
            .unwrap_err()
            .contains("not UTF-8"));
    }

    #[test]
    fn device_facts_validate_release_and_api_level_and_deduplicate_abis() {
        let physical_identity = EmulatorIdentityObservation {
            qemu_marker: "0".to_owned(),
            ..EmulatorIdentityObservation::default()
        };
        let values = parse_device_properties(
            device_property_response("14.0", "34", "arm64-v8a,arm64-v8a,x86_64").as_bytes(),
        )
        .unwrap();
        let facts = device_facts_from_properties(values, "device-1", &physical_identity).unwrap();
        assert_eq!(facts.android_version, Some(14));
        assert_eq!(facts.android_api_level, Some(34));
        assert_eq!(
            facts.abis,
            vec!["arm64-v8a".to_owned(), "x86_64".to_owned()]
        );

        for (release, sdk, expected) in [
            ("unknown", "34", "release version"),
            ("0", "34", "release version"),
            ("14", "bad", "API level"),
            ("14", "0", "API level"),
        ] {
            let values = parse_device_properties(
                device_property_response(release, sdk, "arm64-v8a").as_bytes(),
            )
            .unwrap();
            let error =
                device_facts_from_properties(values, "device-1", &physical_identity).unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn shell_identity_lines_trim_terminators_and_reject_non_utf8() {
        assert_eq!(trim_line(b"2000\r\n").unwrap(), "2000");
        assert!(trim_line(&[0xff])
            .unwrap_err()
            .contains("non-UTF-8 identity output"));
    }

    #[test]
    fn profile_match_accepts_an_eligible_profile_and_rejects_unknown_selection() {
        let facts = DetectedDeviceFacts {
            serial: Some("device-1".to_owned()),
            manufacturer: Some("AYANEO".to_owned()),
            brand: Some("AYANEO".to_owned()),
            model: Some("Pocket S2".to_owned()),
            android_version: Some(14),
            ..DetectedDeviceFacts::default()
        };
        assert_eq!(
            require_profile_match("ayaneo.pocket_s2", &facts).unwrap(),
            "AYANEO Pocket S2"
        );
        assert!(require_profile_match("ayaneo.generic", &facts)
            .unwrap_err()
            .contains("not an eligible match"));
        assert!(require_profile_match("unknown.profile", &facts)
            .unwrap_err()
            .contains("not present in the authored catalog"));
    }

    #[test]
    fn json_output_preserves_exit_code_and_emits_one_json_document() {
        let value = serde_json::json!({"result":"ok"});
        let output = json_output(value.clone(), 7);
        assert_eq!(output.exit_code, 7);
        assert_eq!(
            serde_json::from_str::<Value>(&output.stdout).unwrap(),
            value
        );
        assert!(output.stderr.is_empty());
    }

    #[test]
    fn operation_names_match_the_cli_add_update_commands() {
        assert_eq!(operation_name(RomOperation::Add), "add");
        assert_eq!(operation_name(RomOperation::Update), "update");
    }

    #[test]
    fn cli_reports_usage_for_missing_or_unknown_rom_commands() {
        let output = run_cli(&[]);
        assert_eq!(output.exit_code, 2);
        assert!(output.stderr.contains(engine_usage()));

        for args in [vec!["rom"], vec!["rom", "unknown"]] {
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            let output = run_cli(&args);
            assert_eq!(output.exit_code, 2);
            assert!(output.stderr.contains(rom_usage()));
        }
    }

    #[test]
    fn inspect_and_reconcile_reject_mutation_options_before_engine_access() {
        let inspect = run_inspect(&[]);
        assert_eq!(inspect.exit_code, 2);
        assert!(inspect.stderr.contains("inspect requires --operation-id"));

        let inspect = run_inspect(&["--request".to_owned(), "request.json".to_owned()]);
        assert_eq!(inspect.exit_code, 2);
        assert!(inspect
            .stderr
            .contains("inspect accepts only --operation-id"));

        let reconcile = run_reconcile(&[]);
        assert_eq!(reconcile.exit_code, 2);
        assert!(reconcile
            .stderr
            .contains("reconcile requires --operation-id"));

        let reconcile = run_reconcile(&[
            "--operation-id".to_owned(),
            "rom-op-1".to_owned(),
            "--request".to_owned(),
            "request.json".to_owned(),
        ]);
        assert_eq!(reconcile.exit_code, 2);
        assert!(reconcile
            .stderr
            .contains("reconcile accepts only --operation-id"));

        let reconcile = run_reconcile(&[
            "--operation-id".to_owned(),
            "rom-op-1".to_owned(),
            "--review-only".to_owned(),
        ]);
        assert_eq!(reconcile.exit_code, 2);
        assert!(reconcile
            .stderr
            .contains("reconcile accepts only --operation-id"));
    }

    #[test]
    fn reconcile_rejects_all_legacy_roots_before_opening_the_engine() {
        let cli = IsolatedCli::new();
        for root_flag in ["--legacy-root", "--runtime-root", "--cache-root"] {
            let root = cli.root().join(root_flag.trim_start_matches("--"));
            std::fs::create_dir_all(&root).unwrap();
            let result = cli.run(
                &[
                    "rom".to_owned(),
                    "reconcile".to_owned(),
                    "--operation-id".to_owned(),
                    "rom-op-1".to_owned(),
                    root_flag.to_owned(),
                    root.to_string_lossy().into_owned(),
                ],
                None,
            );
            assert_eq!(result["exitCode"], 2, "{root_flag}: {result}");
            assert!(result["stderr"]
                .as_str()
                .unwrap()
                .contains("reconcile accepts only --operation-id"));
            assert_eq!(
                std::fs::read_dir(&cli.xdg_state_home).unwrap().count(),
                0,
                "{root_flag} opened Engine safety state"
            );
        }
    }

    #[test]
    fn inspect_and_reconcile_cli_open_an_isolated_engine_without_device_access() {
        let inspect = run_isolated_cli(&[
            "rom".to_owned(),
            "inspect".to_owned(),
            "--operation-id".to_owned(),
            "rom-op-1".to_owned(),
        ]);
        assert_eq!(inspect["exitCode"], 1, "inspect output: {inspect}");
        assert!(inspect["stderr"]
            .as_str()
            .unwrap()
            .contains("cannot inspect ROM operation"));

        let reconcile = run_isolated_cli(&[
            "rom".to_owned(),
            "reconcile".to_owned(),
            "--operation-id".to_owned(),
            "rom-op-1".to_owned(),
        ]);
        assert_eq!(reconcile["exitCode"], 1, "reconcile output: {reconcile}");
        assert!(reconcile["stderr"]
            .as_str()
            .unwrap()
            .contains("ROM reconciliation could not be completed"));
    }

    // Windows source and process identity eligibility remains unestablished.
    #[cfg(not(target_os = "windows"))]
    #[test]
    fn cli_rejects_a_test_server_whose_process_identity_does_not_match_adb_path() {
        let cli = IsolatedCli::new();
        let server = FakeAdbServer::start(
            "device-identity-mismatch",
            ServerBehavior::Stable,
            Vec::new(),
        );
        let request = write_cli_request(
            &cli,
            RomOperation::Add,
            "device-identity-mismatch",
            create_mismatched_adb_path(&cli),
        );
        let args = {
            let mut args = cli_rom_args(RomOperation::Add, &request);
            args.push("--review-only".to_owned());
            args
        };

        let result = cli.run(&args, Some(server.endpoint()));
        assert_ne!(
            result["exitCode"], 0,
            "CLI unexpectedly accepted the server: {result}"
        );
        assert!(result["stderr"]
            .as_str()
            .unwrap()
            .contains("cannot use pinned ADB server"));
        let observed = server.snapshot();
        assert!(observed.host_requests.is_empty());
        assert_eq!(observed.publish_dispatches, 0);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn cli_rejects_a_transport_id_that_changes_during_review() {
        let cli = IsolatedCli::new();
        let server = FakeAdbServer::start(
            "device-transport-change",
            ServerBehavior::ChangeTransportAfterFirstListing,
            Vec::new(),
        );
        let request = write_cli_request(
            &cli,
            RomOperation::Add,
            "device-transport-change",
            test_adb_path(),
        );
        let mut args = cli_rom_args(RomOperation::Add, &request);
        args.push("--review-only".to_owned());

        let result = cli.run(&args, Some(server.endpoint()));
        let observed = server.snapshot();
        assert_ne!(
            result["exitCode"], 0,
            "CLI unexpectedly accepted the changed transport: {result}; fake ADB: {observed:?}"
        );
        assert!(observed.transport_listing_requests >= 2);
        assert_eq!(observed.publish_dispatches, 0);
        assert!(!observed
            .shell_commands
            .iter()
            .any(|command| command.contains("publish-stream")));
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn cli_rejects_transport_drift_after_a_successful_review() {
        let cli = IsolatedCli::new();
        let serial = "device-transport-drift-after-review";
        let server = FakeAdbServer::start(serial, ServerBehavior::Stable, Vec::new());
        let request = write_cli_request(&cli, RomOperation::Add, serial, test_adb_path());
        let mut review_args = cli_rom_args(RomOperation::Add, &request);
        review_args.push("--review-only".to_owned());
        let review = approved_cli_review(
            &cli,
            &review_args,
            server.endpoint(),
            None,
            RomOperation::Add,
        );

        server.set_behavior(ServerBehavior::ChangeTransportAfterFirstListing);
        let mut execution_args = cli_rom_args(RomOperation::Add, &request);
        execution_args.extend([
            "--approve-review".to_owned(),
            review["reviewDigest"].as_str().unwrap().to_owned(),
        ]);
        let execution_result = cli.run(&execution_args, Some(server.endpoint()));
        assert_ne!(
            execution_result["exitCode"], 0,
            "CLI accepted a transport changed after review: {execution_result}"
        );
        let observed = server.snapshot();
        assert!(observed.transport_listing_requests >= 2);
        assert_eq!(observed.publish_dispatches, 0);
        assert_eq!(observed.remote_writer_lock_owner, None);
        assert!(!observed
            .shell_commands
            .iter()
            .any(|command| command.contains("publish-stream")));
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn cli_review_digest_is_stable_across_fresh_invocation_ids() {
        let cli = IsolatedCli::new();
        let serial = "device-review-digest";
        let server = FakeAdbServer::start(serial, ServerBehavior::Stable, Vec::new());
        let request = write_cli_request(&cli, RomOperation::Add, serial, test_adb_path());
        let mut review_args = cli_rom_args(RomOperation::Add, &request);
        review_args.push("--review-only".to_owned());

        let first_result = cli.run(&review_args, Some(server.endpoint()));
        let second_result = cli.run(&review_args, Some(server.endpoint()));
        assert_eq!(
            first_result["exitCode"], 0,
            "first review failed: {first_result}"
        );
        assert_eq!(
            second_result["exitCode"], 0,
            "second review failed: {second_result}"
        );
        let first: Value = serde_json::from_str(first_result["stdout"].as_str().unwrap()).unwrap();
        let second: Value =
            serde_json::from_str(second_result["stdout"].as_str().unwrap()).unwrap();

        assert_ne!(
            first["operationObligation"]["operationId"],
            second["operationObligation"]["operationId"]
        );
        assert_ne!(
            first["operationObligation"]["reviewedInputDigest"],
            second["operationObligation"]["reviewedInputDigest"]
        );
        let first_recovery_directory = first["recoveryDirectory"].as_str().unwrap();
        let second_recovery_directory = second["recoveryDirectory"].as_str().unwrap();
        assert_ne!(first_recovery_directory, second_recovery_directory);
        assert_eq!(
            Path::new(first_recovery_directory).parent(),
            Path::new(second_recovery_directory).parent()
        );
        assert_eq!(
            first["reviewSnapshotSha256"],
            second["reviewSnapshotSha256"]
        );
        assert_eq!(
        first["reviewDigest"], second["reviewDigest"],
        "fresh invocation identity changed canonical review bounds:\nfirst={first:#}\nsecond={second:#}"
    );
        assert_eq!(server.snapshot().publish_dispatches, 0);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn cli_add_and_update_admit_transfer_verify_settle_and_export_evidence() {
        for operation in [RomOperation::Add, RomOperation::Update] {
            let cli = IsolatedCli::new();
            let serial = crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL;
            let mut initial_files = vec![("EmuChef/keep.bin".to_owned(), b"keep me".to_vec())];
            if operation == RomOperation::Update {
                initial_files.push(("EmuChef/game.rom".to_owned(), b"old ROM bytes".to_vec()));
            }
            let server = FakeAdbServer::start(serial, ServerBehavior::Stable, initial_files);
            assert_ne!(server.endpoint().port(), 5037);
            let request = write_cli_request(&cli, operation, serial, test_adb_path());
            let source = cli.root().join("rom-source");
            std::fs::create_dir_all(source.join("assets/subdir")).unwrap();
            std::fs::create_dir_all(source.join("assets/empty")).unwrap();
            std::fs::write(source.join("assets/subdir/art.bin"), b"reviewed asset").unwrap();

            let mut review_args = cli_rom_args(operation, &request);
            review_args.push("--review-only".to_owned());
            let discovery_result = cli.run(&review_args, Some(server.endpoint()));
            assert_eq!(
                discovery_result["exitCode"],
                0,
                "read-only discovery failed: {discovery_result}; fake ADB: {:?}",
                server.snapshot()
            );
            let discovery: Value =
                serde_json::from_str(discovery_result["stdout"].as_str().unwrap()).unwrap();
            assert_eq!(discovery["mutationEligible"], false);
            assert!(discovery["candidateApproval"]["cliSha256"].is_string());
            assert!(discovery["candidateApproval"]["targetStableIdentitySha256"].is_string());
            assert_eq!(discovery["device"]["emulatorIdentity"]["qemuMarker"], "1");
            assert_eq!(
                discovery["device"]["emulatorIdentity"]["avdName"],
                crate::qualification_build::CONTROLLED_ROM_AVD_NAME
            );
            cli.install_owner_approval(&discovery, operation);

            let review_result = cli.run(&review_args, Some(server.endpoint()));
            assert_eq!(
                review_result["exitCode"],
                0,
                "approved review failed: {review_result}; fake ADB: {:?}",
                server.snapshot()
            );
            let review: Value =
                serde_json::from_str(review_result["stdout"].as_str().unwrap()).unwrap();
            let expected_adb_path = std::fs::canonicalize(test_adb_path()).unwrap();
            assert_eq!(
                review["operationObligation"]["rom"]["recoveryEvidence"]["snapshot"]
                    ["adb_executable_path"]
                    .as_str(),
                Some(expected_adb_path.to_string_lossy().as_ref())
            );
            let reviewed_operation_id = review["operationObligation"]["operationId"]
                .as_str()
                .unwrap()
                .to_owned();
            let restricted_candidate = cfg!(restricted_execution_copy_commit_helper);
            assert_eq!(
                review["mutationEligible"], restricted_candidate,
                "review eligibility must match the restricted candidate identity: {review}"
            );
            let review_digest = review["reviewDigest"].as_str().unwrap();

            let evidence_path = cli.root().join("qualification-evidence.json");
            let mut mutation_args = cli_rom_args(operation, &request);
            mutation_args.extend([
                "--approve-review".to_owned(),
                review_digest.to_owned(),
                "--export-evidence".to_owned(),
                evidence_path.to_string_lossy().into_owned(),
            ]);
            let mutation_result = cli.run(&mutation_args, Some(server.endpoint()));
            let progress_events = mutation_result["processStderr"]
                .as_str()
                .unwrap()
                .lines()
                .filter_map(|line| line.strip_prefix("ROM_PROGRESS "))
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .collect::<Vec<_>>();
            assert!(
                progress_events.iter().any(|event| {
                    event["phase"] == "engineReview" && event["state"] == "started"
                }),
                "CLI subprocess omitted live Engine review progress: {mutation_result}"
            );
            if !restricted_candidate {
                assert_ne!(
                    mutation_result["exitCode"], 0,
                    "an ordinary feature configuration admitted mutation: {mutation_result}"
                );
                assert_eq!(server.snapshot().publish_dispatches, 0);
                assert!(!evidence_path.exists());
                continue;
            }
            assert_eq!(
                mutation_result["exitCode"],
                0,
                "approved CLI workflow failed: {mutation_result}; fake ADB: {:?}",
                server.snapshot()
            );
            let outcome: Value =
                serde_json::from_str(mutation_result["stdout"].as_str().unwrap()).unwrap();
            assert!(
                progress_events
                    .iter()
                    .any(|event| event["phase"] == "engineExecution" && event["state"] == "started"),
                "the CLI must report execution before Engine admission returns: {progress_events:?}"
            );
            assert!(
                progress_events
                    .iter()
                    .any(|event| event["phase"] == "payloadTransfer"
                        && event["bytesSent"].as_u64().is_some()),
                "the CLI must report bytes while transferring a payload: {progress_events:?}"
            );
            assert_eq!(outcome["outcome"], "settled");
            assert_eq!(outcome["transferOutcome"], "applied");
            assert_eq!(outcome["remoteArtifactCleanup"], "cleaned");
            assert_eq!(outcome["reviewDigest"], review_digest);
            assert_eq!(outcome["evidenceExported"], true);
            assert!(evidence_path.is_file());
            let exported: Value =
                serde_json::from_slice(&std::fs::read(&evidence_path).unwrap()).unwrap();
            assert_eq!(exported["transferOutcome"], "applied");
            assert_eq!(exported["remoteArtifactCleanup"], "cleaned");
            let execution_operation_id = outcome["operation"]["operationId"]
                .as_str()
                .unwrap()
                .to_owned();
            assert_ne!(reviewed_operation_id, execution_operation_id);

            let inspection = cli.run(
                &[
                    "rom".to_owned(),
                    "inspect".to_owned(),
                    "--operation-id".to_owned(),
                    execution_operation_id,
                ],
                None,
            );
            assert_eq!(inspection["exitCode"], 0, "inspect failed: {inspection}");
            let inspection: Value =
                serde_json::from_str(inspection["stdout"].as_str().unwrap()).unwrap();
            assert_eq!(inspection["status"], "settled");
            assert!(inspection["receipt"].is_object());

            let observed = server.snapshot();
            assert!(observed.failures.is_empty(), "{:?}", observed.failures);
            assert_eq!(observed.publish_dispatches, 2);
            assert_eq!(observed.directory_dispatches, 1);
            assert!(observed.directories.contains_key("EmuChef/assets/subdir"));
            assert!(observed.directories.contains_key("EmuChef/assets/empty"));
            assert_eq!(observed.published_payloads.len(), 2);
            assert!(observed
                .published_payloads
                .contains(&b"reviewed ROM bytes".to_vec()));
            assert!(observed
                .published_payloads
                .contains(&b"reviewed asset".to_vec()));
            assert!(observed.helper_payload_bytes > 0);
            assert_eq!(
                observed.files.get("EmuChef/game.rom").map(Vec::as_slice),
                Some(b"reviewed ROM bytes".as_slice())
            );
            assert_eq!(
                observed.files.get("EmuChef/keep.bin").map(Vec::as_slice),
                Some(b"keep me".as_slice())
            );
            assert_eq!(
                observed
                    .files
                    .get("EmuChef/assets/subdir/art.bin")
                    .map(Vec::as_slice),
                Some(b"reviewed asset".as_slice())
            );
            assert!(observed
                .shell_commands
                .iter()
                .any(|command| command.contains("publish-directory")));
        }
    }

    #[cfg(all(restricted_execution_copy_commit_helper, not(target_os = "windows")))]
    #[test]
    fn cli_reports_remote_file_helper_command_and_output_on_failed_acknowledgement() {
        let cli = IsolatedCli::new();
        let serial = crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL;
        let server = FakeAdbServer::start(
            serial,
            ServerBehavior::FileHelperResponseMismatch,
            Vec::new(),
        );
        assert_ne!(server.endpoint().port(), 5037);
        let request = write_cli_request(&cli, RomOperation::Add, serial, test_adb_path());

        let mut review_args = cli_rom_args(RomOperation::Add, &request);
        review_args.push("--review-only".to_owned());
        let discovery_result = cli.run(&review_args, Some(server.endpoint()));
        assert_eq!(discovery_result["exitCode"], 0, "{discovery_result}");
        let discovery: Value =
            serde_json::from_str(discovery_result["stdout"].as_str().unwrap()).unwrap();
        cli.install_owner_approval(&discovery, RomOperation::Add);

        let review_result = cli.run(&review_args, Some(server.endpoint()));
        assert_eq!(review_result["exitCode"], 0, "{review_result}");
        let review: Value =
            serde_json::from_str(review_result["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(review["mutationEligible"], true);
        let review_digest = review["reviewDigest"].as_str().unwrap();
        let evidence_path = cli.root().join("failed-helper-evidence.json");
        let mut mutation_args = cli_rom_args(RomOperation::Add, &request);
        mutation_args.extend([
            "--approve-review".to_owned(),
            review_digest.to_owned(),
            "--export-evidence".to_owned(),
            evidence_path.to_string_lossy().into_owned(),
        ]);

        let mutation_result = cli.run(&mutation_args, Some(server.endpoint()));
        assert_ne!(mutation_result["exitCode"], 0, "{mutation_result}");
        let diagnostic = format!(
            "{}{}",
            mutation_result["stderr"].as_str().unwrap_or_default(),
            mutation_result["processStderr"]
                .as_str()
                .unwrap_or_default()
        );
        let exact_remote_command_was_reported = server
            .snapshot()
            .shell_service_commands
            .iter()
            .filter(|command| command.contains("publish-stream"))
            .any(|command| diagnostic.contains(&format!("command={command:?}")));
        assert!(
            exact_remote_command_was_reported,
            "CLI diagnostic omitted the exact generated remote command: {diagnostic}"
        );
        assert!(diagnostic.contains("exit_code=37"), "{diagnostic}");
        assert!(diagnostic.contains("stdout=\"READY "), "{diagnostic}");
        assert!(
            diagnostic.contains("HELPER_STDOUT_MARKER\"; stderr=\"HELPER_STDERR_MARKER\""),
            "{diagnostic}"
        );
    }

    #[cfg(all(restricted_execution_copy_commit_helper, not(target_os = "windows")))]
    #[test]
    fn cli_blocks_mutation_when_configured_runtime_root_has_a_legacy_marker() {
        let cli = IsolatedCli::new();
        let serial = crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL;
        let server = FakeAdbServer::start(serial, ServerBehavior::Stable, Vec::new());
        let runtime_root = cli.root().join("configured-runtime");
        std::fs::create_dir_all(&runtime_root).unwrap();
        let marker = runtime_root.join("active-device-operation.marker");
        let request = write_cli_request(&cli, RomOperation::Add, serial, test_adb_path());

        let mut review_args = cli_rom_args(RomOperation::Add, &request);
        review_args.extend([
            "--runtime-root".to_owned(),
            runtime_root.to_string_lossy().into_owned(),
            "--review-only".to_owned(),
        ]);
        let review = approved_cli_review(
            &cli,
            &review_args,
            server.endpoint(),
            None,
            RomOperation::Add,
        );
        std::fs::write(&marker, b"retained legacy operation").unwrap();

        let mut execution_args = cli_rom_args(RomOperation::Add, &request);
        execution_args.extend([
            "--runtime-root".to_owned(),
            runtime_root.to_string_lossy().into_owned(),
            "--approve-review".to_owned(),
            review["reviewDigest"].as_str().unwrap().to_owned(),
        ]);
        let execution_result = cli.run(&execution_args, Some(server.endpoint()));

        assert_ne!(execution_result["exitCode"], 0);
        assert!(execution_result["stderr"]
            .as_str()
            .unwrap()
            .contains(&format!(
                "legacy operation marker remains at {}",
                marker.display()
            )));
        assert_eq!(server.snapshot().publish_dispatches, 0);
        assert_eq!(server.snapshot().directory_dispatches, 0);
        assert_eq!(server.snapshot().helper_payload_bytes, 0);
        assert_eq!(
            std::fs::read(&marker).unwrap(),
            b"retained legacy operation"
        );
    }

    #[cfg(all(restricted_execution_copy_commit_helper, not(target_os = "windows")))]
    #[test]
    fn cli_reports_verified_transfer_when_remote_cleanup_remains_pending() {
        let cli = IsolatedCli::new();
        let serial = crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL;
        let server =
            FakeAdbServer::start(serial, ServerBehavior::CleanupRemainsPending, Vec::new());
        let request = write_cli_request(&cli, RomOperation::Add, serial, test_adb_path());

        let mut review_args = cli_rom_args(RomOperation::Add, &request);
        review_args.push("--review-only".to_owned());
        let review = approved_cli_review(
            &cli,
            &review_args,
            server.endpoint(),
            None,
            RomOperation::Add,
        );

        let evidence_path = cli.root().join("cleanup-pending-evidence.json");
        let mut mutation_args = cli_rom_args(RomOperation::Add, &request);
        mutation_args.extend([
            "--approve-review".to_owned(),
            review["reviewDigest"].as_str().unwrap().to_owned(),
            "--export-evidence".to_owned(),
            evidence_path.to_string_lossy().into_owned(),
        ]);
        let mutation_result = cli.run(&mutation_args, Some(server.endpoint()));
        assert_eq!(mutation_result["exitCode"], 1, "result: {mutation_result}");
        assert!(mutation_result["stderr"]
            .as_str()
            .unwrap()
            .contains("transfer was verified, but remote artifact cleanup is pending"));

        let outcome: Value =
            serde_json::from_str(mutation_result["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(outcome["outcome"], "settled");
        assert_eq!(outcome["transferOutcome"], "applied");
        assert_eq!(outcome["remoteArtifactCleanup"], "pending");
        assert_eq!(outcome["remoteRecoveryArtifactCleanup"], "pending");
        assert_eq!(outcome["evidenceExported"], true);
        let progress = outcome["progress"].as_array().unwrap();
        let transfer_verification = progress
            .iter()
            .find(|event| event["phase"] == "transferVerification")
            .expect("transfer verification progress is reported");
        assert_eq!(transfer_verification["state"], "verified");
        let cleanup = progress
            .iter()
            .find(|event| event["phase"] == "remoteArtifactCleanup")
            .expect("remote cleanup progress is reported");
        assert_eq!(cleanup["state"], "pending");
        let recovery_cleanup = progress
            .iter()
            .find(|event| event["phase"] == "recoveryArtifactCleanup")
            .expect("recovery cleanup progress is reported separately");
        assert_eq!(recovery_cleanup["state"], "pending");
        let operation_id = outcome["operation"]["operationId"].as_str().unwrap();
        assert!(recovery_cleanup["recoveryDirectory"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/.emuchef-rom-recovery/{operation_id}")));

        let evidence: Value =
            serde_json::from_slice(&std::fs::read(&evidence_path).unwrap()).unwrap();
        assert_eq!(evidence["transferOutcome"], "applied");
        assert_eq!(evidence["remoteArtifactCleanup"], "pending");
        assert_eq!(evidence["remoteRecoveryArtifactCleanup"], "pending");
        assert!(server.snapshot().files.contains_key("EmuChef/game.rom"));
        let operation_id = outcome["operation"]["operationId"]
            .as_str()
            .expect("settled operation ID is recorded")
            .to_owned();
        let reconciliation = cli.run(
            &[
                "rom".to_owned(),
                "reconcile".to_owned(),
                "--operation-id".to_owned(),
                operation_id,
            ],
            None,
        );
        assert_eq!(
            reconciliation["exitCode"], 1,
            "pending cleanup was reported as complete: {reconciliation}"
        );
        let reconciliation_report: Value =
            serde_json::from_str(reconciliation["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(reconciliation_report["alreadySettled"], true);
        assert_eq!(reconciliation_report["settlementCompleted"], true);
        assert_eq!(reconciliation_report["remoteArtifactCleanup"], "pending");
    }

    #[cfg(all(restricted_execution_copy_commit_helper, not(target_os = "windows")))]
    #[test]
    fn cli_reconciles_quiescent_pre_cleanup_disconnect_and_retains_remote_artifacts() {
        let cli = IsolatedCli::new();
        let serial = crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL;
        let server = FakeAdbServer::start(
            serial,
            ServerBehavior::DisconnectBeforeCleanupJournalStart,
            Vec::new(),
        );
        let (mutation, outcome) =
            run_reviewed_cli_mutation(&cli, &server, RomOperation::Add, serial);
        assert_eq!(
            mutation["exitCode"], 1,
            "disconnect before cleanup evidence was treated as settled: {mutation}"
        );
        assert_eq!(outcome["outcome"], "unresolved");
        let operation_id = outcome["operation"]["operationId"]
            .as_str()
            .expect("unresolved operation identity is recorded")
            .to_owned();
        let after_mutation = server.snapshot();
        assert_eq!(
            after_mutation
                .files
                .get("EmuChef/game.rom")
                .map(Vec::as_slice),
            Some(b"reviewed ROM bytes".as_slice())
        );
        assert!(!after_mutation.remote_writer_active);
        assert!(after_mutation.remote_writer_lock_root_exists);
        assert!(after_mutation.remote_writer_lock_owner.is_some());
        assert!(after_mutation.helper_root_exists);
        assert!(!after_mutation
            .remote_journal_terminals
            .contains_key(&operation_id));

        let source = cli.root().join("rom-source");
        std::fs::remove_dir_all(&source).expect("remove original source tree");
        assert!(!source.exists());

        let command_count_before_reconciliation = after_mutation.shell_commands.len();
        let reconciliation = cli.run(
            &[
                "rom".to_owned(),
                "reconcile".to_owned(),
                "--operation-id".to_owned(),
                operation_id.clone(),
            ],
            Some(server.endpoint()),
        );
        assert_eq!(
            reconciliation["exitCode"], 1,
            "pending remote artifacts should remain visible in the exit status: {reconciliation}"
        );
        let report: Value =
            serde_json::from_str(reconciliation["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(report["settlementCompleted"], true);
        assert_eq!(report["settlementOutcome"], "applied");
        assert_eq!(report["destinationMatchesSource"], true);
        assert_eq!(report["remoteArtifactCleanup"], "pending");
        assert_eq!(report["remoteWriterLockDisposition"], "retained");
        let status = report["remoteJournalStatus"].as_str().unwrap();
        assert!(status.contains("writer=idle"));
        assert!(status.contains("terminal=missing"));
        assert!(status.contains("helpers=complete"));
        assert!(status.contains("cleanupInvocation=not_started"));

        let after_reconciliation = server.snapshot();
        assert!(!after_reconciliation.remote_writer_active);
        assert!(after_reconciliation.remote_writer_lock_root_exists);
        assert!(after_reconciliation.remote_writer_lock_owner.is_some());
        assert!(after_reconciliation.helper_root_exists);
        assert!(!after_reconciliation
            .remote_journal_terminals
            .contains_key(&operation_id));
        let reconciliation_commands =
            after_reconciliation.shell_commands[command_count_before_reconciliation..].join("\n");
        assert!(!reconciliation_commands.contains("toybox mkdir"));
        assert!(!reconciliation_commands.contains("toybox mv"));
        assert!(!reconciliation_commands.contains("rm -"));
        assert!(!reconciliation_commands.contains("rmdir "));
    }

    #[cfg(all(restricted_execution_copy_commit_helper, not(target_os = "windows")))]
    #[test]
    fn cli_preserves_malformed_remote_journal_status_without_settling() {
        let cli = IsolatedCli::new();
        let serial = crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL;
        let server = FakeAdbServer::start(
            serial,
            ServerBehavior::DisconnectBeforeCleanupThenMalformedJournalStatus,
            Vec::new(),
        );
        let (mutation, outcome) =
            run_reviewed_cli_mutation(&cli, &server, RomOperation::Add, serial);
        assert_eq!(mutation["exitCode"], 1);
        assert_eq!(outcome["outcome"], "unresolved");
        let operation_id = outcome["operation"]["operationId"]
            .as_str()
            .expect("unresolved operation identity is recorded")
            .to_owned();

        let inspect_args = || {
            vec![
                "rom".to_owned(),
                "inspect".to_owned(),
                "--operation-id".to_owned(),
                operation_id.clone(),
            ]
        };
        let before = cli.run(&inspect_args(), None);
        assert_eq!(before["exitCode"], 0, "inspect failed: {before}");
        let before: Value = serde_json::from_str(before["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(before["status"], "unresolved");
        assert!(before["receipt"].is_null());
        assert!(!before["phases"].as_array().unwrap().is_empty());

        let reconciliation = cli.run(
            &[
                "rom".to_owned(),
                "reconcile".to_owned(),
                "--operation-id".to_owned(),
                operation_id.clone(),
            ],
            Some(server.endpoint()),
        );
        assert_eq!(reconciliation["exitCode"], 1);
        let report: Value =
            serde_json::from_str(reconciliation["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(report["settlementCompleted"], false);
        let status = report["remoteJournalStatus"].as_str().unwrap();
        assert!(status.starts_with("READY "));
        assert!(status.ends_with("\nMALFORMED JOURNAL STATUS"));

        let after = cli.run(&inspect_args(), None);
        assert_eq!(after["exitCode"], 0, "inspect failed: {after}");
        let after: Value = serde_json::from_str(after["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(after["status"], "unresolved");
        assert!(after["receipt"].is_null());
        assert_eq!(after["phases"], before["phases"]);
    }

    #[cfg(all(restricted_execution_copy_commit_helper, not(target_os = "windows")))]
    #[test]
    fn cli_rejects_cleanup_acknowledgment_from_another_owner() {
        let cli = IsolatedCli::new();
        let serial = crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL;
        let server = FakeAdbServer::start(serial, ServerBehavior::CleanupOwnerMismatch, Vec::new());
        let (mutation, outcome) =
            run_reviewed_cli_mutation(&cli, &server, RomOperation::Add, serial);

        assert_eq!(
            mutation["exitCode"], 1,
            "cleanup with a mismatched owner acknowledgment was accepted: {mutation}"
        );
        assert_eq!(outcome["outcome"], "unresolved");

        let operation_id = outcome["operation"]["operationId"]
            .as_str()
            .expect("operation identity recorded")
            .to_owned();
        let snapshot = server.snapshot();
        assert_eq!(snapshot.remote_writer_lock_owner, None);
        assert!(!snapshot.remote_writer_lock_root_exists);
        assert!(!snapshot.remote_writer_active);
        assert_eq!(
            snapshot
                .remote_journal_terminals
                .get(&operation_id)
                .map(String::as_str),
            Some("cleaned"),
            "remote terminal evidence remains available to later read-only reconciliation"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cli_guided_review_discovers_device_profile_and_setup_location() {
        let cli = IsolatedCli::new();
        let source = cli.root().join("guided-roms");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("game.rom"), b"ROM bytes").unwrap();
        let server = FakeAdbServer::start("emulator-5554", ServerBehavior::Stable, Vec::new());
        let mixed_listing = [
            include_bytes!("../../tests/fixtures/adb-37-host-devices-l.txt").as_slice(),
            b"physical-test-serial\tdevice product:test model:test transport_id:7\n".as_slice(),
        ]
        .concat();
        server.set_device_listing(mixed_listing);
        let args = vec![
            "rom".to_owned(),
            "add".to_owned(),
            "--guided".to_owned(),
            "--source".to_owned(),
            source.to_string_lossy().into_owned(),
            "--adb".to_owned(),
            test_adb_path().to_string_lossy().into_owned(),
            "--review-only".to_owned(),
        ];
        let output = cli.run_with_input(&args, Some(server.endpoint()), Some("1\n1\n1\nEmuChef\n"));
        assert_eq!(output["exitCode"], 0, "guided review failed: {output}");
        let review: Value = serde_json::from_str(output["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(review["outcome"], "reviewed");
        assert_eq!(review["device"]["emulatorIdentity"]["qemuMarker"], "1");
        assert_eq!(
            review["device"]["emulatorIdentity"]["avdName"],
            crate::qualification_build::CONTROLLED_ROM_AVD_NAME
        );
        assert_eq!(review["progress"][0]["phase"], "deviceDiscovery");
        assert_eq!(review["progress"][1]["phase"], "profileSelection");
        assert_eq!(review["progress"][2]["phase"], "setupLocationSelection");
        assert!(!review["device"]["selectedVolumeIdentityToken"]
            .as_str()
            .unwrap_or_default()
            .is_empty());
        let shell_commands = server.snapshot().shell_commands;
        assert!(shell_commands
            .iter()
            .any(|command| command == "dumpsys mount"));
        assert!(shell_commands
            .iter()
            .any(|command| command == "sm list-volumes all"));
        let host_requests = server.snapshot().host_requests;
        assert!(host_requests
            .iter()
            .any(|request| request == "host:transport-id:2"));
        assert!(!host_requests
            .iter()
            .any(|request| request == "host:transport-id:7"));
    }

    #[test]
    fn cli_review_fails_closed_when_avd_identity_read_is_incomplete() {
        for serial in [
            crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL,
            "device-identity",
        ] {
            let cli = IsolatedCli::new();
            let server = FakeAdbServer::start(
                serial,
                ServerBehavior::IdentityObservationIncomplete,
                Vec::new(),
            );
            let request = write_cli_request(&cli, RomOperation::Add, serial, test_adb_path());
            std::fs::remove_file(cli.root().join("rom-source/game.rom")).unwrap();
            let mut args = cli_rom_args(RomOperation::Add, &request);
            args.push("--review-only".to_owned());

            let output = cli.run(&args, Some(server.endpoint()));
            assert_ne!(
                output["exitCode"], 0,
                "incomplete AVD identity was reviewed for {serial}: {output}"
            );
            assert!(
                output["stderr"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("Android emulator identity was incomplete"),
                "review failed for an unexpected reason on {serial}: {output}"
            );
            assert!(server
                .snapshot()
                .shell_commands
                .iter()
                .any(|command| command == super::DEVICE_AVD_IDENTITY_COMMAND));
        }
    }

    #[test]
    fn guided_preflight_stops_before_device_discovery_after_cancellation() {
        let cancellation = CancellationToken::new();
        cancellation.request();
        let progress = super::ProgressReporter::default();
        let mut recorded_progress = Vec::new();
        let source = std::env::temp_dir();

        let error = super::build_guided_request(
            RomOperation::Add,
            Some(&source),
            None,
            &mut recorded_progress,
            &progress,
            &cancellation,
        )
        .expect_err("cancelled guided preflight must stop before connecting to ADB");

        assert!(error.contains("cancelled"), "{error}");
        assert!(recorded_progress.is_empty());
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn cli_guided_workflow_reports_terminal_outcome_and_exports_evidence() {
        let cli = IsolatedCli::new();
        let source = cli.root().join("guided-source");
        std::fs::create_dir_all(source.join("assets/subdir")).unwrap();
        std::fs::create_dir_all(source.join("assets/empty")).unwrap();
        std::fs::write(source.join("game.rom"), b"guided ROM bytes").unwrap();
        std::fs::write(source.join("assets/subdir/art.bin"), b"guided asset").unwrap();
        let server = FakeAdbServer::start(
            crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL,
            ServerBehavior::Stable,
            Vec::new(),
        );
        let guided_args = || {
            vec![
                "rom".to_owned(),
                "add".to_owned(),
                "--guided".to_owned(),
                "--source".to_owned(),
                source.to_string_lossy().into_owned(),
                "--adb".to_owned(),
                test_adb_path().to_string_lossy().into_owned(),
            ]
        };
        let selections = "1\n1\n1\nEmuChef\n";

        let mut review_args = guided_args();
        review_args.push("--review-only".to_owned());
        let review = approved_cli_review(
            &cli,
            &review_args,
            server.endpoint(),
            Some(selections),
            RomOperation::Add,
        );
        let restricted_candidate = cfg!(restricted_execution_copy_commit_helper);
        assert_eq!(review["mutationEligible"], restricted_candidate);

        let evidence_path = cli.root().join("guided-evidence.json");
        let mut execution_args = guided_args();
        execution_args.extend([
            "--approve-review".to_owned(),
            review["reviewDigest"].as_str().unwrap().to_owned(),
            "--export-evidence".to_owned(),
            evidence_path.to_string_lossy().into_owned(),
        ]);
        let execution_result =
            cli.run_with_input(&execution_args, Some(server.endpoint()), Some(selections));
        if !restricted_candidate {
            assert_ne!(execution_result["exitCode"], 0);
            assert_eq!(server.snapshot().publish_dispatches, 0);
            assert_eq!(server.snapshot().helper_payload_bytes, 0);
            assert!(!evidence_path.exists());
            return;
        }

        assert_eq!(
            execution_result["exitCode"], 0,
            "execution failed: {execution_result}"
        );
        let outcome: Value =
            serde_json::from_str(execution_result["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(outcome["outcome"], "settled");
        assert_eq!(outcome["transferOutcome"], "applied");
        assert_eq!(outcome["remoteArtifactCleanup"], "cleaned");
        assert_eq!(outcome["evidenceExported"], true);
        assert_ne!(
            review["operationObligation"]["operationId"],
            outcome["operation"]["operationId"]
        );
        assert!(outcome["progress"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["phase"] == "profileSelection"));
        assert!(outcome["progress"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["phase"] == "remoteArtifactCleanup" && event["state"] == "cleaned"));
        let evidence: Value =
            serde_json::from_slice(&std::fs::read(&evidence_path).unwrap()).unwrap();
        assert_eq!(evidence["transferOutcome"], "applied");
        assert_eq!(evidence["remoteArtifactCleanup"], "cleaned");
        let observed = server.snapshot();
        let bootstrap_command = observed
            .shell_commands
            .iter()
            .find(|command| command.contains("BOOTSTRAP_OK"))
            .expect("fresh-device bootstrap service command");
        let authority = bootstrap_command
            .find("AUTH-END")
            .expect("bootstrap verifies mutation authority");
        let first_use_create = bootstrap_command
            .find("(set -C; : >")
            .expect("bootstrap creates a missing permanent mutex without clobbering");
        let mutex_lock = bootstrap_command
            .find("toybox flock -n -x 9 9<&9")
            .expect("bootstrap acquires the permanent mutex");
        let ready = bootstrap_command
            .find("printf 'READY ")
            .expect("bootstrap sends READY only after acquiring the mutex");
        let commit = bootstrap_command
            .find("COMMIT ")
            .expect("bootstrap waits for COMMIT");
        let preparation = bootstrap_command
            .find(": EMUCHEF_TRANSACTION_DIGEST ")
            .expect("bootstrap preparation starts after COMMIT");
        assert!(authority < first_use_create);
        assert!(first_use_create < mutex_lock && mutex_lock < ready);
        assert!(ready < commit && commit < preparation);
        assert!(observed.failures.is_empty(), "{:?}", observed.failures);
        assert_eq!(observed.publish_dispatches, 2);
        assert_eq!(observed.directory_dispatches, 1);
        assert!(observed.directories.contains_key("EmuChef/assets/subdir"));
        assert!(observed.directories.contains_key("EmuChef/assets/empty"));
        assert!(observed.helper_payload_bytes > 0);
        assert!(observed.files.contains_key("EmuChef/game.rom"));
        assert!(observed.files.contains_key("EmuChef/assets/subdir/art.bin"));
        assert!(observed
            .shell_commands
            .iter()
            .any(|command| command.contains("publish-directory")));
    }

    #[cfg(all(restricted_execution_copy_commit_helper, not(target_os = "windows")))]
    #[test]
    fn engine_cancellation_during_file_transfer_stops_later_mutation_dispatch() {
        let temporary = tempfile::tempdir().unwrap();
        let home = temporary.path().join("home");
        let local_app_data = temporary.path().join("local-app-data");
        let safety_state = temporary.path().join("safety-state");
        let result_path = temporary.path().join("cancellation-result.json");
        for directory in [&home, &local_app_data, &safety_state] {
            std::fs::create_dir_all(directory).unwrap();
        }

        let mut child =
            super::super::test_support::make_child_command(&home, &local_app_data, &safety_state)
                .env(super::super::test_support::CHILD_MODE, "rom-cancellation")
                .env(super::super::test_support::RESULT_PATH, &result_path)
                .spawn()
                .unwrap();
        let status = child.wait().unwrap();
        assert!(status.success(), "cancellation child failed: {status}");

        let result: Value = serde_json::from_slice(&std::fs::read(result_path).unwrap()).unwrap();
        assert_eq!(result["outcome"], "unresolved");
        assert_eq!(result["inspection"]["status"], "unresolved");
        assert_eq!(result["publishDispatches"], 1);
        assert_eq!(result["remoteWriterLockRetained"], true);
        assert_eq!(result["laterMutationDispatched"], false);
    }

    #[cfg(all(restricted_execution_copy_commit_helper, not(target_os = "windows")))]
    #[test]
    fn engine_cancellation_during_revalidation_is_not_dispatched() {
        let temporary = tempfile::tempdir().unwrap();
        let home = temporary.path().join("home");
        let local_app_data = temporary.path().join("local-app-data");
        let safety_state = temporary.path().join("safety-state");
        let result_path = temporary
            .path()
            .join("revalidation-cancellation-result.json");
        for directory in [&home, &local_app_data, &safety_state] {
            std::fs::create_dir_all(directory).unwrap();
        }

        let mut child =
            super::super::test_support::make_child_command(&home, &local_app_data, &safety_state)
                .env(
                    super::super::test_support::CHILD_MODE,
                    "rom-revalidation-cancellation",
                )
                .env(super::super::test_support::RESULT_PATH, &result_path)
                .spawn()
                .unwrap();
        let status = child.wait().unwrap();
        assert!(
            status.success(),
            "revalidation cancellation child failed: {status}"
        );

        let result: Value = serde_json::from_slice(&std::fs::read(result_path).unwrap()).unwrap();
        assert_eq!(result["outcome"], "not_dispatched");
        assert_eq!(result["inspection"]["status"], "settled");
        assert!(result["inspection"]["phases"]
            .as_array()
            .unwrap()
            .is_empty());
        assert_eq!(result["publishDispatches"], 0);
        assert_eq!(result["helperPayloadBytes"], 0);
        assert_eq!(result["remoteWriterLockOwner"], Value::Null);
        assert_eq!(result["cancellationRequested"], true);
    }

    #[cfg(all(restricted_execution_copy_commit_helper, not(target_os = "windows")))]
    #[test]
    fn cli_refuses_mutation_when_service_authority_changes_at_each_stage() {
        for behavior in [
            ServerBehavior::DeviceIdentityChangesBeforeMutation,
            ServerBehavior::AvdIdentityChangesBeforeMutation,
            ServerBehavior::ShellAuthorityChangesBeforeMutation,
            ServerBehavior::HelperChangesAfterReview,
            ServerBehavior::AbiChangesBeforeHelperExecution,
            ServerBehavior::DeviceIdentityChangesBeforeDirectory,
            ServerBehavior::ShellAuthorityChangesBeforeCleanup,
        ] {
            let cli = IsolatedCli::new();
            let serial = crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL;
            let server = FakeAdbServer::start(serial, behavior, Vec::new());
            let request = write_cli_request(&cli, RomOperation::Add, serial, test_adb_path());
            let source = cli.root().join("rom-source");
            std::fs::create_dir_all(source.join("assets/subdir")).unwrap();
            std::fs::create_dir_all(source.join("assets/empty")).unwrap();
            std::fs::write(source.join("assets/subdir/art.bin"), b"reviewed asset").unwrap();
            let mut review_args = cli_rom_args(RomOperation::Add, &request);
            review_args.push("--review-only".to_owned());
            let review = approved_cli_review(
                &cli,
                &review_args,
                server.endpoint(),
                None,
                RomOperation::Add,
            );
            assert_eq!(review["mutationEligible"], true, "review: {review}");
            let reviewed_operation_id = review["operationObligation"]["operationId"]
                .as_str()
                .unwrap()
                .to_owned();

            let mut mutation_args = cli_rom_args(RomOperation::Add, &request);
            mutation_args.extend([
                "--approve-review".to_owned(),
                review["reviewDigest"].as_str().unwrap().to_owned(),
            ]);
            let mutation_result = cli.run(&mutation_args, Some(server.endpoint()));
            assert_eq!(
                mutation_result["exitCode"], 1,
                "mutation result for {behavior:?}: {mutation_result}"
            );
            let outcome: Value =
                serde_json::from_str(mutation_result["stdout"].as_str().unwrap()).unwrap();
            assert_eq!(outcome["outcome"], "unresolved", "behavior: {behavior:?}");
            let execution_operation_id = outcome["operation"]["operationId"]
                .as_str()
                .unwrap()
                .to_owned();
            assert_ne!(reviewed_operation_id, execution_operation_id);

            let observed = server.snapshot();
            let expected_file_dispatches = match behavior {
                ServerBehavior::DeviceIdentityChangesBeforeDirectory
                | ServerBehavior::ShellAuthorityChangesBeforeCleanup => 2,
                _ => 0,
            };
            let expected_directory_dispatches =
                if behavior == ServerBehavior::ShellAuthorityChangesBeforeCleanup {
                    1
                } else {
                    0
                };
            assert_eq!(
                observed.publish_dispatches, expected_file_dispatches,
                "behavior: {behavior:?}"
            );
            assert_eq!(
                observed.directory_dispatches, expected_directory_dispatches,
                "behavior: {behavior:?}"
            );
            if expected_file_dispatches == 0 {
                assert!(!observed.files.contains_key("EmuChef/game.rom"));
            } else {
                assert!(observed.files.contains_key("EmuChef/game.rom"));
                assert!(observed.files.contains_key("EmuChef/assets/subdir/art.bin"));
            }
            if behavior == ServerBehavior::DeviceIdentityChangesBeforeMutation
                || behavior == ServerBehavior::AvdIdentityChangesBeforeMutation
                || behavior == ServerBehavior::ShellAuthorityChangesBeforeMutation
            {
                assert_eq!(observed.helper_payload_bytes, 0, "behavior: {behavior:?}");
            } else {
                assert!(observed.helper_payload_bytes > 0);
            }
            if behavior == ServerBehavior::HelperChangesAfterReview {
                assert_eq!(observed.helper_replacements, 1);
            }
            assert_eq!(
                observed.remote_writer_lock_owner.is_some(),
                !matches!(
                    behavior,
                    ServerBehavior::DeviceIdentityChangesBeforeMutation
                        | ServerBehavior::AvdIdentityChangesBeforeMutation
                        | ServerBehavior::ShellAuthorityChangesBeforeMutation
                ),
                "behavior: {behavior:?}"
            );
            assert!(observed.remote_journal_terminals.is_empty());

            let inspection = cli.run(
                &[
                    "rom".to_owned(),
                    "inspect".to_owned(),
                    "--operation-id".to_owned(),
                    execution_operation_id,
                ],
                None,
            );
            assert_eq!(inspection["exitCode"], 0, "inspection: {inspection}");
            let inspection: Value =
                serde_json::from_str(inspection["stdout"].as_str().unwrap()).unwrap();
            assert_eq!(inspection["status"], "unresolved", "behavior: {behavior:?}");
        }
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn cli_reports_pre_authority_bootstrap_failure_and_keeps_obligation_unresolved() {
        let cli = IsolatedCli::new();
        let serial = crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL;
        let server = FakeAdbServer::start(
            serial,
            ServerBehavior::BootstrapExitBeforeAuthority,
            vec![("EmuChef/keep.bin".to_owned(), b"keep me".to_vec())],
        );
        let (mutation, outcome) =
            run_reviewed_cli_mutation(&cli, &server, RomOperation::Add, serial);

        if RomEffect::mutation_build_ineligibility_reason().is_some() {
            assert_ne!(mutation["exitCode"], 0);
            assert_eq!(server.snapshot().publish_dispatches, 0);
            return;
        }

        assert_eq!(mutation["exitCode"], 1, "{mutation}");
        assert_eq!(outcome["outcome"], "unresolved");
        let stderr = mutation["stderr"].as_str().unwrap();
        assert!(stderr.contains("ADB mutation service exited before proving authority"));
        assert!(stderr.contains("exit status 121"));
        assert!(stderr.contains("flock: Bad file descriptor"));
        let snapshot = server.snapshot();
        assert_eq!(snapshot.publish_dispatches, 0);
        assert_eq!(snapshot.helper_payload_bytes, 0);
        assert!(snapshot.remote_journal_owner_ids.is_empty());
        assert!(!snapshot.helper_root_exists);
    }

    #[cfg(all(restricted_execution_copy_commit_helper, not(target_os = "windows")))]
    #[test]
    fn cli_settles_authenticated_pre_ready_exit_and_admits_a_following_operation() {
        let cli = IsolatedCli::new();
        let serial = crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL;
        let failed_server = FakeAdbServer::start(
            serial,
            ServerBehavior::BootstrapExitAfterAuthorityBeforeReady,
            vec![("EmuChef/keep.bin".to_owned(), b"keep me".to_vec())],
        );
        let (mutation, outcome) =
            run_reviewed_cli_mutation(&cli, &failed_server, RomOperation::Add, serial);

        assert_eq!(mutation["exitCode"], 1, "{mutation}");
        assert_eq!(outcome["outcome"], "not_dispatched", "{outcome}");
        let failed_snapshot = failed_server.snapshot();
        assert_eq!(failed_snapshot.publish_dispatches, 0);
        assert!(
            failed_snapshot.failures.is_empty(),
            "the client sent input before READY: {:?}",
            failed_snapshot.failures
        );

        let operation_id = outcome["operation"]["operationId"]
            .as_str()
            .expect("admitted operation identity")
            .to_owned();
        let safety_root = cli.engine_state_root();
        let safety = super::super::safety_state::SafetyState::open_existing(&safety_root)
            .expect("open durable Engine state after pre-READY exit");
        assert_eq!(
            safety
                .last_rom_phase(&operation_id)
                .expect("read retained phase evidence"),
            Some(RomPhase::BootstrapStarted)
        );
        let receipt_path = safety_root
            .join("receipts")
            .join(format!("{operation_id}.json"));
        let receipt: Value = serde_json::from_slice(
            &std::fs::read(&receipt_path).expect("read durable NotDispatched receipt"),
        )
        .expect("parse durable NotDispatched receipt");
        assert!(receipt["phaseChainDigest"].as_str().is_some());
        safety
            .ensure_admission_clear()
            .expect("validated receipt clears the prior obligation");
        drop(safety);

        let next_server = FakeAdbServer::start(serial, ServerBehavior::Stable, Vec::new());
        let (next_mutation, next_outcome) =
            run_reviewed_cli_mutation(&cli, &next_server, RomOperation::Add, serial);
        assert_eq!(next_mutation["exitCode"], 0, "{next_mutation}");
        assert_eq!(next_outcome["outcome"], "settled", "{next_outcome}");
        assert!(next_server.snapshot().publish_dispatches > 0);
    }

    #[cfg(all(restricted_execution_copy_commit_helper, not(target_os = "windows")))]
    fn assert_partial_add_settlement_and_fresh_admission(
        behavior: ServerBehavior,
        legacy_v1_status: bool,
    ) {
        let cli = IsolatedCli::new();
        let serial = crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL;
        let mut initial_files = vec![(
            "EmuChef/keep.bin".to_owned(),
            b"preserve destination-only data".to_vec(),
        )];
        if legacy_v1_status {
            initial_files.push((
                "EmuChef/second.rom".to_owned(),
                b"previous second ROM bytes".to_vec(),
            ));
        }
        let server = FakeAdbServer::start(serial, behavior, initial_files);
        let request = write_cli_request(&cli, RomOperation::Add, serial, test_adb_path());
        std::fs::write(
            cli.root().join("rom-source/second.rom"),
            b"second reviewed ROM bytes",
        )
        .expect("add a second reviewed source file");

        let (failed_mutation, failed_outcome) =
            run_reviewed_cli_request(&cli, &server, RomOperation::Add, &request);
        assert_eq!(failed_mutation["exitCode"], 1, "{failed_mutation}");
        assert_eq!(failed_outcome["outcome"], "unresolved", "{failed_outcome}");
        let failed_operation_id = failed_outcome["operation"]["operationId"]
            .as_str()
            .expect("admitted partial Add identity")
            .to_owned();

        let partial = server.snapshot();
        assert!(!partial.remote_writer_active);
        assert!(partial.remote_writer_lock_root_exists);
        assert!(partial.remote_writer_lock_owner.is_some());
        assert!(!partial
            .remote_journal_terminals
            .contains_key(&failed_operation_id));
        assert_eq!(
            partial.files.get("EmuChef/game.rom").map(Vec::as_slice),
            Some(b"reviewed ROM bytes".as_slice())
        );
        assert_eq!(
            partial.files.get("EmuChef/keep.bin").map(Vec::as_slice),
            Some(b"preserve destination-only data".as_slice())
        );
        if legacy_v1_status {
            assert_eq!(
                partial.files.get("EmuChef/second.rom").map(Vec::as_slice),
                Some(b"previous second ROM bytes".as_slice())
            );
        } else {
            assert!(!partial.files.contains_key("EmuChef/second.rom"));
        }

        let reconciliation = cli.run(
            &[
                "rom".to_owned(),
                "reconcile".to_owned(),
                "--operation-id".to_owned(),
                failed_operation_id.clone(),
            ],
            Some(server.endpoint()),
        );
        assert_eq!(reconciliation["exitCode"], 1, "{reconciliation}");
        let report: Value =
            serde_json::from_str(reconciliation["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(report["settlementCompleted"], true, "{report}");
        assert_eq!(report["settlementOutcome"], "failed", "{report}");
        assert_eq!(report["destinationMatchesPartialUnion"], true, "{report}");
        assert_eq!(report["remoteRecoveryArtifactCleanup"], "pending");
        assert!(report["recoveryDirectory"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/.emuchef-rom-recovery/{failed_operation_id}")));
        let recovery_status = report["remoteJournalStatus"]
            .as_str()
            .expect("reconciliation returns the observed recovery evidence");
        let first_publish = format!("{failed_operation_id}-f000000");
        if legacy_v1_status {
            let second_publish = format!("{failed_operation_id}-f000001");
            assert!(
                recovery_status.contains(&format!(
                    "PUBLISH_STATUS {first_publish} STATUS 1 {first_publish} publish complete EmuChef/game.rom"
                )),
                "{recovery_status}"
            );
            assert!(
                recovery_status.contains(&format!(
                    "PUBLISH_STATUS {second_publish} STATUS 1 {second_publish} publish failed EmuChef/second.rom"
                )),
                "{recovery_status}"
            );
            assert!(
                recovery_status.contains(&format!("RECOVERY_ROOT {first_publish} present")),
                "{recovery_status}"
            );
            assert!(
                recovery_status.contains(&format!("RECOVERY_ROOT {second_publish} present")),
                "{recovery_status}"
            );
        } else {
            assert!(
                recovery_status.contains(&format!("PUBLISH_STATUS {first_publish} missing")),
                "{recovery_status}"
            );
            assert!(
                recovery_status.contains(&format!("RECOVERY_ROOT {first_publish} present")),
                "{recovery_status}"
            );
            assert!(
                recovery_status.contains(&format!("RECOVERY_FILE {first_publish} stage absent")),
                "{recovery_status}"
            );
            assert!(
                recovery_status.contains(&format!("RECOVERY_FILE {first_publish} original absent")),
                "{recovery_status}"
            );
        }
        assert_eq!(
            report["remoteWriterLockDisposition"], "retained",
            "{report}"
        );

        let safety_root = cli.engine_state_root();
        let safety = super::super::safety_state::SafetyState::open_existing(&safety_root)
            .expect("open durable Engine state after partial settlement");
        let receipt_path = safety_root
            .join("receipts")
            .join(format!("{failed_operation_id}.json"));
        let historical_receipt =
            std::fs::read(&receipt_path).expect("read failed settlement receipt");
        let receipt: Value =
            serde_json::from_slice(&historical_receipt).expect("parse failed settlement receipt");
        assert_eq!(receipt["operationId"], failed_operation_id);
        assert!(receipt["phaseChainDigest"].as_str().is_some());
        assert_eq!(receipt["version"], 6);
        assert_eq!(receipt["remoteRecoveryArtifactCleanup"], "pending");
        safety
            .ensure_admission_clear()
            .expect("durable Failed settlement clears ordinary Engine admission");
        let failed_owner = server.snapshot().remote_journal_owner_ids[&failed_operation_id].clone();
        drop(safety);

        let (next_mutation, next_outcome) =
            run_reviewed_cli_mutation(&cli, &server, RomOperation::Add, serial);
        assert_eq!(next_mutation["exitCode"], 0, "{next_mutation}");
        assert_eq!(next_outcome["outcome"], "settled", "{next_outcome}");
        assert_eq!(next_outcome["transferOutcome"], "applied", "{next_outcome}");
        assert_eq!(next_outcome["remoteRecoveryArtifactCleanup"], "pending");
        assert_eq!(
            std::fs::read(&receipt_path).expect("historical receipt remains available"),
            historical_receipt,
            "stale-owner retirement must not revise the settled operation's evidence"
        );

        let completed = server.snapshot();
        assert_eq!(
            completed.files.len(),
            3,
            "unexpected destination union: {completed:?}"
        );
        assert_eq!(
            completed.files.get("EmuChef/game.rom").map(Vec::as_slice),
            Some(b"reviewed ROM bytes".as_slice())
        );
        assert_eq!(
            completed.files.get("EmuChef/second.rom").map(Vec::as_slice),
            Some(b"second reviewed ROM bytes".as_slice())
        );
        assert_eq!(
            completed.files.get("EmuChef/keep.bin").map(Vec::as_slice),
            Some(b"preserve destination-only data".as_slice())
        );
        assert!(completed.retired_writer_lock_owners.contains(&failed_owner));
        assert!(!completed.remote_writer_active);
        assert!(!completed.remote_writer_lock_root_exists);
        assert!(completed.failures.is_empty(), "{completed:?}");
    }

    #[cfg(all(restricted_execution_copy_commit_helper, not(target_os = "windows")))]
    #[test]
    fn cli_settles_quiescent_partial_add_and_admits_a_fresh_add() {
        assert_partial_add_settlement_and_fresh_admission(
            ServerBehavior::PartialPublishFailureAfterWrite,
            false,
        );
    }

    #[cfg(all(restricted_execution_copy_commit_helper, not(target_os = "windows")))]
    #[test]
    fn cli_settles_legacy_v1_partial_add_and_admits_a_fresh_add() {
        assert_partial_add_settlement_and_fresh_admission(
            ServerBehavior::LegacyV1PartialPublishFailureOnSecondDispatch,
            true,
        );
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn cli_retries_bootstrap_quiescence_with_fresh_evidence() {
        let cli = IsolatedCli::new();
        let serial = crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL;
        let destination = vec![("EmuChef/keep.bin".to_owned(), b"keep me".to_vec())];
        let bootstrap_server = FakeAdbServer::start(
            serial,
            ServerBehavior::BootstrapExitBeforeAuthority,
            destination.clone(),
        );
        let (mutation, outcome) =
            run_reviewed_cli_mutation(&cli, &bootstrap_server, RomOperation::Add, serial);
        if RomEffect::mutation_build_ineligibility_reason().is_some() {
            assert_ne!(mutation["exitCode"], 0);
            return;
        }
        assert_eq!(mutation["exitCode"], 1, "{mutation}");
        assert_eq!(outcome["outcome"], "unresolved");
        let operation_id = outcome["operation"]["operationId"]
            .as_str()
            .expect("unresolved operation identity")
            .to_owned();

        let engine_state = cli.engine_state_root();
        let safety = super::super::safety_state::SafetyState::open_existing(&engine_state)
            .expect("open isolated Engine safety state");
        let obligation = safety
            .rom_obligation(&operation_id)
            .expect("read admitted bootstrap obligation");
        safety
            .append_rom_phase(&obligation, RomPhase::RemoteQuiescent, "d".repeat(64))
            .expect("simulate durable quiescence evidence before interrupted settlement");

        let reconciliation_server =
            FakeAdbServer::start(serial, ServerBehavior::Stable, destination);
        let foreign_staged_owners_digest = "e".repeat(64);
        reconciliation_server
            .set_foreign_staged_owners_digest(Some(foreign_staged_owners_digest.clone()));
        let reconciliation = cli.run(
            &[
                "rom".to_owned(),
                "reconcile".to_owned(),
                "--operation-id".to_owned(),
                operation_id.clone(),
            ],
            Some(reconciliation_server.endpoint()),
        );
        assert_eq!(reconciliation["exitCode"], 0, "{reconciliation}");
        let report: Value =
            serde_json::from_str(reconciliation["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(report["settlementCompleted"], true);
        assert_eq!(report["settlementOutcome"], "no_change");
        assert_eq!(report["remoteArtifactCleanup"], "not_created");
        assert_eq!(
            reconciliation_server
                .snapshot()
                .foreign_staged_owners_digest
                .as_deref(),
            Some(foreign_staged_owners_digest.as_str())
        );

        let inspection = cli.run(
            &[
                "rom".to_owned(),
                "inspect".to_owned(),
                "--operation-id".to_owned(),
                operation_id,
            ],
            None,
        );
        assert_eq!(inspection["exitCode"], 0, "{inspection}");
        let inspection: Value =
            serde_json::from_str(inspection["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(inspection["status"], "settled");
        let phases = inspection["phases"].as_array().expect("ROM phase evidence");
        assert_eq!(
            phases.len(),
            3,
            "retry evidence was not appended: {phases:?}"
        );
        assert_ne!(phases[1]["evidenceDigest"], phases[2]["evidenceDigest"]);
        assert_eq!(
            phases[2]["evidenceDigest"],
            inspection["receipt"]["evidence"]["evidence_digest"]
        );
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn cli_retains_an_unresolved_obligation_after_disconnect_post_dispatch() {
        let cli = IsolatedCli::new();
        let serial = crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL;
        let server = FakeAdbServer::start(
            serial,
            ServerBehavior::RemoteWriterContinuesAfterHostDisconnect,
            vec![("EmuChef/keep.bin".to_owned(), b"keep me".to_vec())],
        );
        let foreign_staged_owners_digest = "c".repeat(64);
        server.set_foreign_staged_owners_digest(Some(foreign_staged_owners_digest.clone()));
        let request = write_cli_request(&cli, RomOperation::Add, serial, test_adb_path());
        let mut review_args = cli_rom_args(RomOperation::Add, &request);
        review_args.push("--review-only".to_owned());
        let review = approved_cli_review(
            &cli,
            &review_args,
            server.endpoint(),
            None,
            RomOperation::Add,
        );
        let restricted_candidate = RomEffect::mutation_build_ineligibility_reason().is_none();
        assert_eq!(review["mutationEligible"], restricted_candidate);
        let reviewed_operation_id = review["operationObligation"]["operationId"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut mutation_args = cli_rom_args(RomOperation::Add, &request);
        mutation_args.extend([
            "--approve-review".to_owned(),
            review["reviewDigest"].as_str().unwrap().to_owned(),
        ]);

        let mutation_result = cli.run(&mutation_args, Some(server.endpoint()));
        if !restricted_candidate {
            assert_ne!(
                mutation_result["exitCode"], 0,
                "ordinary binary admitted ROM mutation: {mutation_result}"
            );
            assert_eq!(server.snapshot().publish_dispatches, 0);
            return;
        }
        assert_eq!(
            mutation_result["exitCode"],
            1,
            "disconnect was treated as settled: {mutation_result}; fake ADB: {:?}",
            server.snapshot()
        );
        let outcome: Value =
            serde_json::from_str(mutation_result["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(outcome["outcome"], "unresolved");
        assert!(!mutation_result["stderr"].as_str().unwrap().is_empty());
        let execution_operation_id = outcome["operation"]["operationId"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(reviewed_operation_id, execution_operation_id);
        assert!(server.snapshot().remote_writer_active);
        assert_eq!(
            server.snapshot().foreign_staged_owners_digest.as_deref(),
            Some(foreign_staged_owners_digest.as_str())
        );

        let inspection = cli.run(
            &[
                "rom".to_owned(),
                "inspect".to_owned(),
                "--operation-id".to_owned(),
                execution_operation_id.clone(),
            ],
            None,
        );
        assert_eq!(inspection["exitCode"], 0, "inspect failed: {inspection}");
        let inspection: Value =
            serde_json::from_str(inspection["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(inspection["status"], "unresolved");
        assert!(inspection["receipt"].is_null());
        assert!(!inspection["phases"].as_array().unwrap().is_empty());
        let observed = server.snapshot();
        assert_eq!(observed.publish_dispatches, 1);
        assert_eq!(
            observed.files.get("EmuChef/game.rom").map(Vec::as_slice),
            Some(b"reviewed ROM bytes".as_slice())
        );

        let active_writer_reconciliation = cli.run(
            &[
                "rom".to_owned(),
                "reconcile".to_owned(),
                "--operation-id".to_owned(),
                execution_operation_id.clone(),
            ],
            Some(server.endpoint()),
        );
        assert_eq!(active_writer_reconciliation["exitCode"], 1);
        let active_writer_report: Value =
            serde_json::from_str(active_writer_reconciliation["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(active_writer_report["settlementCompleted"], false);
        let active_journal_status = active_writer_report["remoteJournalStatus"]
            .as_str()
            .expect("active writer journal status is recorded");
        assert!(active_journal_status.contains("writer=busy"));
        assert!(active_journal_status.contains("foreignStagedOwners=unknown"));
        assert!(server.snapshot().remote_writer_active);
        assert_eq!(
            server.snapshot().foreign_staged_owners_digest.as_deref(),
            Some(foreign_staged_owners_digest.as_str())
        );

        let source = cli.root().join("rom-source");
        std::fs::remove_dir_all(&source).unwrap();
        assert!(!source.exists());
        server.set_behavior(ServerBehavior::ChangeTransportAfterFirstListing);
        let command_count_before_identity_only = server.snapshot().shell_commands.len();
        let identity_only = cli.run(
            &[
                "rom".to_owned(),
                "reconcile".to_owned(),
                "--operation-id".to_owned(),
                execution_operation_id.clone(),
            ],
            Some(server.endpoint()),
        );
        assert_eq!(identity_only["exitCode"], 1, "result: {identity_only}");
        let identity_output = identity_only["stdout"].as_str().unwrap_or_default();
        assert!(
            !identity_output.is_empty(),
            "reconciliation omitted its structured result: {identity_only}"
        );
        let identity_only: Value = serde_json::from_str(identity_output).unwrap();
        assert_eq!(identity_only["stableDeviceIdentityMatches"], true);
        assert_eq!(identity_only["transportAuthorityChanged"], true);
        assert_eq!(identity_only["authorityChanged"], true);
        assert_eq!(identity_only["settlementCompleted"], false);
        assert!(!identity_only["settlementReason"]
            .as_str()
            .unwrap_or_default()
            .is_empty());
        let identity_only_commands =
            server.snapshot().shell_commands[command_count_before_identity_only..].join("\n");
        assert!(!identity_only_commands.contains("toybox mkdir"));
        assert!(!identity_only_commands.contains("rm -"));
        assert!(!identity_only_commands.contains("rmdir "));

        server
            .mark_remote_quiescent(&execution_operation_id, true, true)
            .expect("record durable quiescence in the fake remote journal");
        let command_count_before_reconciliation = server.snapshot().shell_commands.len();
        let reconciliation = cli.run(
            &[
                "rom".to_owned(),
                "reconcile".to_owned(),
                "--operation-id".to_owned(),
                execution_operation_id.clone(),
            ],
            Some(server.endpoint()),
        );
        assert_eq!(
            reconciliation["exitCode"],
            0,
            "reconciliation failed: {reconciliation}; fake ADB: {:?}",
            server.snapshot()
        );
        let reconciliation: Value =
            serde_json::from_str(reconciliation["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(reconciliation["reconciliationIdentityMatches"], true);
        assert_eq!(reconciliation["stableDeviceIdentityMatches"], true);
        assert_eq!(reconciliation["transportAuthorityChanged"], true);
        assert_eq!(reconciliation["settlementCompleted"], true);
        assert_eq!(reconciliation["settlementOutcome"], "applied");
        assert_eq!(reconciliation["remoteArtifactCleanup"], "cleaned");
        assert_eq!(reconciliation["remoteWriterLockDisposition"], "released");
        assert!(reconciliation["remoteJournalStatus"]
            .as_str()
            .expect("remote journal status is recorded")
            .contains("writer=idle"));
        assert!(reconciliation["remoteJournalStatus"]
            .as_str()
            .expect("remote journal status is recorded")
            .contains(&format!(
                "foreignStagedOwners={foreign_staged_owners_digest}"
            )));
        assert_eq!(reconciliation["destinationMatchesSource"], true);
        let remote_state = server.snapshot();
        assert_eq!(remote_state.remote_writer_lock_owner, None);
        assert!(!remote_state.remote_writer_lock_root_exists);
        assert!(!remote_state.remote_writer_active);
        assert_eq!(
            remote_state.foreign_staged_owners_digest.as_deref(),
            Some(foreign_staged_owners_digest.as_str())
        );
        let reconciliation_commands =
            remote_state.shell_commands[command_count_before_reconciliation..].join("\n");
        assert!(!reconciliation_commands.contains("toybox mkdir"));
        assert!(!reconciliation_commands.contains("rm -"));
        assert!(!reconciliation_commands.contains("rmdir "));
        assert!(!reconciliation_commands.contains("toybox mv"));

        let settled = cli.run(
            &[
                "rom".to_owned(),
                "inspect".to_owned(),
                "--operation-id".to_owned(),
                execution_operation_id.clone(),
            ],
            None,
        );
        let settled: Value = serde_json::from_str(settled["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(settled["status"], "settled");
        assert!(settled["receipt"].is_object());

        let repeated_reconciliation = cli.run(
            &[
                "rom".to_owned(),
                "reconcile".to_owned(),
                "--operation-id".to_owned(),
                execution_operation_id.clone(),
            ],
            None,
        );
        assert_eq!(
            repeated_reconciliation["exitCode"], 0,
            "settled operation could not be reconciled again: {repeated_reconciliation}"
        );
        let repeated_report: Value =
            serde_json::from_str(repeated_reconciliation["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(repeated_report["alreadySettled"], true);
        assert_eq!(repeated_report["remoteArtifactCleanup"], "cleaned");
    }

    #[cfg(all(restricted_execution_copy_commit_helper, not(target_os = "windows")))]
    #[test]
    fn cli_excludes_competing_reconciliation_and_recovers_a_quiescent_stale_owner() {
        assert!(RomEffect::mutation_build_ineligibility_reason().is_none());
        let cli = IsolatedCli::new();
        let serial = crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL;
        let server =
            FakeAdbServer::start(serial, ServerBehavior::CrashDuringLockRelease, Vec::new());
        let first_request = write_cli_request(&cli, RomOperation::Add, serial, test_adb_path());
        let mut first_review_args = cli_rom_args(RomOperation::Add, &first_request);
        first_review_args.push("--review-only".to_owned());
        let first_review = approved_cli_review(
            &cli,
            &first_review_args,
            server.endpoint(),
            None,
            RomOperation::Add,
        );

        let mut first_mutation_args = cli_rom_args(RomOperation::Add, &first_request);
        first_mutation_args.extend([
            "--approve-review".to_owned(),
            first_review["reviewDigest"].as_str().unwrap().to_owned(),
        ]);
        let first_mutation = cli.run(&first_mutation_args, Some(server.endpoint()));
        assert_eq!(
            first_mutation["exitCode"], 1,
            "release crash was treated as complete: {first_mutation}"
        );
        let first_outcome: Value =
            serde_json::from_str(first_mutation["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(first_outcome["outcome"], "unresolved");
        let first_operation_id = first_outcome["operation"]["operationId"]
            .as_str()
            .expect("first operation identity is recorded")
            .to_owned();
        let after_crash = server.snapshot();
        let first_owner_id = after_crash
            .remote_writer_lock_owner
            .clone()
            .expect("crashed release retains its owner identity");
        assert_ne!(first_owner_id, first_operation_id);
        assert_eq!(
            after_crash.remote_writer_lock_owner.as_deref(),
            Some(first_owner_id.as_str())
        );
        assert!(after_crash.remote_writer_lock_root_exists);
        assert!(!after_crash.remote_writer_active);

        let reconcile_args = [
            "rom".to_owned(),
            "reconcile".to_owned(),
            "--operation-id".to_owned(),
            first_operation_id.clone(),
        ];
        let command_count_before_reconciliation = server.snapshot().shell_commands.len();
        let first_runner = cli.runner_sharing_safety_state();
        let second_runner = cli.runner_sharing_safety_state();
        let first_endpoint = server.endpoint();
        let second_endpoint = first_endpoint;
        let first_args = reconcile_args.clone();
        let second_args = reconcile_args;
        let first_reconciliation =
            std::thread::spawn(move || first_runner.run(&first_args, Some(first_endpoint)));
        let second_reconciliation =
            std::thread::spawn(move || second_runner.run(&second_args, Some(second_endpoint)));
        let first_reconciliation = first_reconciliation.join().unwrap();
        let second_reconciliation = second_reconciliation.join().unwrap();

        let mut retained_reports = Vec::new();
        for result in [&first_reconciliation, &second_reconciliation] {
            let stdout = result["stdout"].as_str().unwrap_or_default();
            if stdout.is_empty() {
                assert_eq!(result["exitCode"], 1);
                assert!(
                    result["stderr"]
                        .as_str()
                        .unwrap_or_default()
                        .contains("another process holds the Engine lock"),
                    "competing reconciliation did not fail under Engine exclusion: {result}"
                );
                continue;
            }
            assert_eq!(
                result["exitCode"], 0,
                "completed settlement reported failure: {result}"
            );
            let report: Value = serde_json::from_str(stdout).unwrap();
            assert_eq!(report["settlementCompleted"], true);
            assert!(
                report["settlementOutcome"] == "applied" || report["alreadySettled"] == true,
                "reconciliation neither settled nor observed an existing settlement: {report}"
            );
            assert_eq!(report["remoteArtifactCleanup"], "cleaned");
            assert_eq!(report["remoteWriterLockDisposition"], "retained");
            retained_reports.push(report);
        }
        assert!(
            !retained_reports.is_empty(),
            "no competing reconciliation established the quiescent result"
        );
        assert_eq!(
            retained_reports
                .iter()
                .filter(|report| report["settlementOutcome"] == "applied")
                .count(),
            1,
            "competing reconciliation settled the same obligation more than once"
        );
        let after_reconciliation = server.snapshot();
        assert_eq!(
            after_reconciliation.remote_writer_lock_owner.as_deref(),
            Some(first_owner_id.as_str())
        );
        assert!(after_reconciliation.remote_writer_lock_root_exists);
        assert!(!after_reconciliation.remote_writer_active);
        let reconciliation_commands =
            after_reconciliation.shell_commands[command_count_before_reconciliation..].join("\n");
        assert!(!reconciliation_commands.contains("toybox mkdir"));
        assert!(!reconciliation_commands.contains("toybox mv"));
        assert!(!reconciliation_commands.contains("rm -"));
        assert!(!reconciliation_commands.contains("rmdir "));

        let settled = cli.run(
            &[
                "rom".to_owned(),
                "inspect".to_owned(),
                "--operation-id".to_owned(),
                first_operation_id.clone(),
            ],
            None,
        );
        let settled: Value = serde_json::from_str(settled["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(settled["status"], "settled");
        assert_eq!(
            settled["receipt"]["remoteWriterLockDisposition"],
            "retained"
        );

        server.set_behavior(ServerBehavior::Stable);
        let second_request = write_cli_request(&cli, RomOperation::Update, serial, test_adb_path());
        let mut second_review_args = cli_rom_args(RomOperation::Update, &second_request);
        second_review_args.push("--review-only".to_owned());
        let second_review = approved_cli_review(
            &cli,
            &second_review_args,
            server.endpoint(),
            None,
            RomOperation::Update,
        );
        let mut second_mutation_args = cli_rom_args(RomOperation::Update, &second_request);
        second_mutation_args.extend([
            "--approve-review".to_owned(),
            second_review["reviewDigest"].as_str().unwrap().to_owned(),
        ]);
        let second_mutation = cli.run(&second_mutation_args, Some(server.endpoint()));
        assert_eq!(
            second_mutation["exitCode"], 0,
            "quiescent stale owner blocked the next mutation: {second_mutation}"
        );
        let second_outcome: Value =
            serde_json::from_str(second_mutation["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(second_outcome["outcome"], "settled");
        let second_operation_id = second_outcome["operation"]["operationId"]
            .as_str()
            .expect("second operation identity is recorded");
        let final_remote_state = server.snapshot();
        let second_owner_id = final_remote_state
            .remote_journal_owner_ids
            .get(second_operation_id)
            .expect("second journal binds its owner identity");
        assert_ne!(first_operation_id, second_operation_id);
        assert!(final_remote_state
            .retired_writer_lock_owners
            .contains(&first_owner_id));
        assert!(final_remote_state
            .retired_writer_lock_owners
            .contains(second_owner_id));
        assert!(!final_remote_state.remote_writer_lock_root_exists);
        assert_eq!(final_remote_state.remote_writer_lock_owner, None);
        assert!(retained_reports
            .iter()
            .all(|report| report["settlementCompleted"] == true));
    }

    #[cfg(all(restricted_execution_copy_commit_helper, not(target_os = "windows")))]
    #[test]
    fn cli_keeps_obligations_unresolved_when_lock_or_terminal_evidence_is_ambiguous() {
        let scenarios = [
            (
                crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL,
                ServerBehavior::ConnectionLossDuringLockAcquisition,
            ),
            (
                crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL,
                ServerBehavior::TerminalEvidencePublicationFails,
            ),
        ];
        for (serial, behavior) in scenarios {
            let cli = IsolatedCli::new();
            let server = FakeAdbServer::start(serial, behavior, Vec::new());
            let (mutation, outcome) =
                run_reviewed_cli_mutation(&cli, &server, RomOperation::Add, serial);
            assert_eq!(
                mutation["exitCode"], 1,
                "uncertain mutation was treated as complete: {mutation}"
            );
            assert_eq!(outcome["outcome"], "unresolved");
            let operation_id = outcome["operation"]["operationId"]
                .as_str()
                .expect("operation identity is recorded")
                .to_owned();
            let before_reconciliation = server.snapshot();
            assert!(before_reconciliation.remote_writer_lock_root_exists);
            match behavior {
                ServerBehavior::ConnectionLossDuringLockAcquisition => {
                    assert_eq!(before_reconciliation.remote_writer_lock_owner, None);
                    assert!(before_reconciliation.remote_writer_active);
                }
                ServerBehavior::TerminalEvidencePublicationFails => {
                    let owner_id = before_reconciliation
                        .remote_journal_owner_ids
                        .get(&operation_id)
                        .expect("journal records the invocation owner");
                    assert_eq!(
                        before_reconciliation.remote_writer_lock_owner.as_deref(),
                        Some(owner_id.as_str())
                    );
                    assert!(before_reconciliation.remote_writer_active);
                    assert!(!before_reconciliation
                        .remote_journal_terminals
                        .contains_key(&operation_id));
                }
                _ => unreachable!(),
            }

            let command_count = before_reconciliation.shell_commands.len();
            let reconciliation = cli.run(
                &[
                    "rom".to_owned(),
                    "reconcile".to_owned(),
                    "--operation-id".to_owned(),
                    operation_id.clone(),
                ],
                Some(server.endpoint()),
            );
            assert_eq!(reconciliation["exitCode"], 1);
            let stdout = reconciliation["stdout"].as_str().unwrap_or_default();
            assert!(
                !stdout.is_empty(),
                "reconciliation result missing: {reconciliation}"
            );
            let report: Value = serde_json::from_str(stdout).unwrap();
            assert_eq!(report["settlementCompleted"], false);
            let after_reconciliation = server.snapshot();
            let commands = after_reconciliation.shell_commands[command_count..].join("\n");
            assert!(!commands.contains("toybox mkdir"));
            assert!(!commands.contains("toybox mv"));
            assert!(!commands.contains("rm -"));
            assert!(!commands.contains("rmdir "));
        }
    }

    #[cfg(all(restricted_execution_copy_commit_helper, not(target_os = "windows")))]
    #[test]
    fn cli_preserves_replacement_owner_and_rejects_reused_process_identity() {
        let cli = IsolatedCli::new();
        let serial = crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL;
        let server = FakeAdbServer::start(serial, ServerBehavior::Stable, Vec::new());
        let (first_mutation, first_outcome) =
            run_reviewed_cli_mutation(&cli, &server, RomOperation::Add, serial);
        assert_eq!(
            first_mutation["exitCode"],
            0,
            "{first_mutation}\nserver={:?}",
            server.snapshot()
        );
        let first_operation_id = first_outcome["operation"]["operationId"]
            .as_str()
            .unwrap()
            .to_owned();
        let first_owner = server
            .snapshot()
            .remote_journal_owner_ids
            .get(&first_operation_id)
            .cloned()
            .expect("first journal binds its distinct owner identity");

        server.set_behavior(ServerBehavior::DelayedReleaseAfterOwnershipChanges);
        let (replacement_mutation, replacement_outcome) =
            run_reviewed_cli_mutation(&cli, &server, RomOperation::Update, serial);
        assert_eq!(replacement_mutation["exitCode"], 0);
        let replacement_operation_id = replacement_outcome["operation"]["operationId"]
            .as_str()
            .unwrap()
            .to_owned();
        let replacement_owner = server
            .snapshot()
            .remote_journal_owner_ids
            .get(&replacement_operation_id)
            .cloned()
            .expect("replacement journal binds its distinct owner identity");
        assert_ne!(first_owner, replacement_owner);
        let delayed_release = server.snapshot();
        assert_eq!(
            delayed_release.delayed_release_attempted_owner.as_deref(),
            Some(first_owner.as_str())
        );
        assert_eq!(
            delayed_release.delayed_release_preserved_owner.as_deref(),
            Some(replacement_owner.as_str())
        );

        let cli = IsolatedCli::new();
        let serial = crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL;
        let server = FakeAdbServer::start(serial, ServerBehavior::Stable, Vec::new());
        let (first_mutation, first_outcome) =
            run_reviewed_cli_mutation(&cli, &server, RomOperation::Add, serial);
        assert_eq!(first_mutation["exitCode"], 0);
        let prior_operation_id = first_outcome["operation"]["operationId"]
            .as_str()
            .unwrap()
            .to_owned();
        let prior_owner = server
            .snapshot()
            .remote_journal_owner_ids
            .get(&prior_operation_id)
            .cloned()
            .expect("previous journal binds its distinct owner identity");
        let previous_dispatches = server.snapshot().publish_dispatches;
        server.set_behavior(ServerBehavior::ProcessIdReusedByNewOwner);
        let (mutation, outcome) =
            run_reviewed_cli_mutation(&cli, &server, RomOperation::Update, serial);
        assert_eq!(
            mutation["exitCode"], 1,
            "PID reuse authorized stale ownership: {mutation}"
        );
        assert_eq!(outcome["outcome"], "unresolved");
        let operation_id = outcome["operation"]["operationId"]
            .as_str()
            .expect("rejected operation identity is recorded");
        assert_ne!(prior_owner, operation_id);
        let stale_owner = format!("stale-owner-pid-{}", std::process::id());
        let stale_state = server.snapshot();
        assert_eq!(
            stale_state.remote_writer_lock_owner.as_deref(),
            Some(stale_owner.as_str())
        );
        assert_eq!(stale_state.publish_dispatches, previous_dispatches);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn concurrent_cli_harnesses_use_distinct_loopback_endpoints_and_state() {
        let left_cli = IsolatedCli::new();
        let right_cli = IsolatedCli::new();
        assert_ne!(left_cli.xdg_state_home, right_cli.xdg_state_home);
        let left_server =
            FakeAdbServer::start("device-concurrent-left", ServerBehavior::Stable, Vec::new());
        let right_server = FakeAdbServer::start(
            "device-concurrent-right",
            ServerBehavior::Stable,
            Vec::new(),
        );
        let left_endpoint = left_server.endpoint();
        let right_endpoint = right_server.endpoint();
        assert_ne!(left_endpoint, right_endpoint);
        assert_ne!(left_endpoint.port(), 5037);
        assert_ne!(right_endpoint.port(), 5037);
        let left_request = write_cli_request(
            &left_cli,
            RomOperation::Add,
            "device-concurrent-left",
            test_adb_path(),
        );
        let right_request = write_cli_request(
            &right_cli,
            RomOperation::Add,
            "device-concurrent-right",
            test_adb_path(),
        );
        let mut left_args = cli_rom_args(RomOperation::Add, &left_request);
        left_args.push("--review-only".to_owned());
        let mut right_args = cli_rom_args(RomOperation::Add, &right_request);
        right_args.push("--review-only".to_owned());

        let left = std::thread::spawn(move || left_cli.run(&left_args, Some(left_endpoint)));
        let right = std::thread::spawn(move || right_cli.run(&right_args, Some(right_endpoint)));
        let left_result = left.join().unwrap();
        let right_result = right.join().unwrap();
        assert_eq!(left_result["exitCode"], 0, "left CLI failed: {left_result}");
        assert_eq!(
            right_result["exitCode"], 0,
            "right CLI failed: {right_result}"
        );
        let left_review: Value =
            serde_json::from_str(left_result["stdout"].as_str().unwrap()).unwrap();
        let right_review: Value =
            serde_json::from_str(right_result["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(left_review["device"]["serial"], "device-concurrent-left");
        assert_eq!(right_review["device"]["serial"], "device-concurrent-right");
        assert!(left_server.snapshot().failures.is_empty());
        assert!(right_server.snapshot().failures.is_empty());
    }
    #[cfg(unix)]
    #[test]
    fn remote_journal_status_requires_verified_helper_artifacts_before_cleanup() {
        let query_id = "reconcile-query-helper";
        let operation_id = "rom-operation-helper";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = "b".repeat(64);
        let invocation_ids = vec![format!("{operation_id}-bootstrap")];
        let cases = [
            RemoteJournalStatusFixtureOptions {
                pre_cleanup: true,
                helper_file_missing: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
            RemoteJournalStatusFixtureOptions {
                pre_cleanup: true,
                helper_digest_mismatch: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
            RemoteJournalStatusFixtureOptions {
                pre_cleanup: true,
                helper_journal_missing: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        ];

        for options in cases {
            let output = run_remote_journal_status_fixture(
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
                &invocation_ids,
                options,
            );
            let observation = super::parse_remote_journal_status(
                &output,
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
            )
            .expect("parse remote journal status");
            assert_eq!(
                observation, None,
                "pre-cleanup settlement must require the reviewed helper and journal: {output}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_settles_exact_legacy_escaped_bootstrap_records() {
        let query_id = "reconcile-query-legacy-escaped-bootstrap";
        let operation_id = "rom-operation-legacy-escaped-bootstrap";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = super::transaction_record_digest("transaction");
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-f000000"),
            format!("{operation_id}-cleanup"),
        ];

        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                legacy_escaped_bootstrap_newlines: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert!(
            output.contains(&format!("owner={owner_id} lock=staged")),
            "{output}"
        );
        assert!(output.contains("writer=idle"), "{output}");
        assert!(output.contains("terminal=missing"), "{output}");
        assert!(output.contains("helperRoot=absent"), "{output}");
        assert_eq!(
            super::parse_remote_journal_status(
                &output,
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
            )
            .expect("parse exact legacy escaped bootstrap status"),
            Some(super::RemoteJournalObservation {
                artifact_cleanup: super::RemoteArtifactCleanup::NotCreated,
                recovery_artifact_cleanup: super::RemoteRecoveryArtifactCleanup::NotCreated,
                writer_lock_disposition: super::RemoteWriterLockDisposition::Retained,
            }),
            "{output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_rejects_legacy_owner_record_with_extra_trailing_newline() {
        let query_id = "reconcile-query-legacy-owner-extra-newline";
        let operation_id = "rom-operation-legacy-owner-extra-newline";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = super::transaction_record_digest("transaction");
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-f000000"),
            format!("{operation_id}-cleanup"),
        ];
        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                legacy_escaped_bootstrap_newlines: true,
                owner_record_extra_trailing_newline: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert_eq!(
            super::parse_remote_journal_status(
                &output,
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
            )
            .expect("parse journal with extra owner-record newline"),
            None,
            "an extra byte after the exact legacy owner record must prevent settlement: {output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_rejects_legacy_started_record_with_extra_trailing_newline() {
        let query_id = "reconcile-query-legacy-started-extra-newline";
        let operation_id = "rom-operation-legacy-started-extra-newline";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = super::transaction_record_digest("transaction");
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-f000000"),
            format!("{operation_id}-cleanup"),
        ];
        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                legacy_escaped_bootstrap_newlines: true,
                started_record_extra_trailing_newline: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert_eq!(
        super::parse_remote_journal_status(
            &output,
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
        )
        .expect("parse journal with extra bootstrap-start newline"),
        None,
        "an extra byte after the exact legacy BootstrapStarted record must prevent settlement: {output}"
    );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_rejects_canonical_owner_record_with_extra_trailing_newline() {
        let query_id = "reconcile-query-canonical-owner-extra-newline";
        let operation_id = "rom-operation-canonical-owner-extra-newline";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = super::transaction_record_digest("transaction");
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-f000000"),
            format!("{operation_id}-cleanup"),
        ];
        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                owner_record_extra_trailing_newline: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert_eq!(
            super::parse_remote_journal_status(
                &output,
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
            )
            .expect("parse journal with extra canonical owner newline"),
            None,
            "extra bytes after a canonical owner record must prevent settlement: {output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_rejects_canonical_started_record_with_extra_trailing_newline() {
        let query_id = "reconcile-query-canonical-started-extra-newline";
        let operation_id = "rom-operation-canonical-started-extra-newline";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = super::transaction_record_digest("transaction");
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-f000000"),
            format!("{operation_id}-cleanup"),
        ];
        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                started_record_extra_trailing_newline: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert_eq!(
        super::parse_remote_journal_status(
            &output,
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
        )
        .expect("parse journal with extra canonical BootstrapStarted newline"),
        None,
        "extra bytes after a canonical BootstrapStarted record must prevent settlement: {output}"
    );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_rejects_legacy_transaction_with_extra_trailing_newline() {
        let query_id = "reconcile-query-legacy-transaction-extra-newline";
        let operation_id = "rom-operation-legacy-transaction-extra-newline";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = super::transaction_record_digest("transaction");
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-f000000"),
            format!("{operation_id}-cleanup"),
        ];
        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                legacy_escaped_bootstrap_newlines: true,
                legacy_transaction_extra_trailing_newline: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert_eq!(
        super::parse_remote_journal_status(
            &output,
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
        )
        .expect("parse journal with extra transaction newline"),
        None,
        "an extra byte after the exact escaped transaction record must prevent settlement: {output}"
    );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_rejects_cleanup_record_with_extra_trailing_newline() {
        let query_id = "reconcile-query-cleanup-record-extra-newline";
        let operation_id = "rom-operation-cleanup-record-extra-newline";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = super::transaction_record_digest("transaction");
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-f000000"),
            format!("{operation_id}-cleanup"),
        ];
        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                cleanup_record_extra_trailing_newline: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert_eq!(
            super::parse_remote_journal_status(
                &output,
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
            )
            .expect("parse journal with extra cleanup-record newline"),
            None,
            "extra bytes after a cleanup record must prevent settlement: {output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_accepts_exact_legacy_retired_bootstrap_owner() {
        let query_id = "reconcile-query-legacy-retired-bootstrap";
        let operation_id = "rom-operation-legacy-retired-bootstrap";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = super::transaction_record_digest("transaction");
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-f000000"),
            format!("{operation_id}-cleanup"),
        ];
        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                legacy_escaped_bootstrap_newlines: true,
                retired_staged_bootstrap_owner: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert!(
            output.contains(&format!("owner={owner_id} lock=retired")),
            "{output}"
        );
        assert_eq!(
            super::parse_remote_journal_status(
                &output,
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
            )
            .expect("parse exact retired legacy owner status"),
            Some(super::RemoteJournalObservation {
                artifact_cleanup: super::RemoteArtifactCleanup::NotCreated,
                recovery_artifact_cleanup: super::RemoteRecoveryArtifactCleanup::NotCreated,
                writer_lock_disposition: super::RemoteWriterLockDisposition::Retained,
            }),
            "{output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_rejects_extra_bytes_in_legacy_retired_owner() {
        let query_id = "reconcile-query-legacy-retired-extra-bytes";
        let operation_id = "rom-operation-legacy-retired-extra-bytes";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = super::transaction_record_digest("transaction");
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-f000000"),
            format!("{operation_id}-cleanup"),
        ];
        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                legacy_escaped_bootstrap_newlines: true,
                retired_staged_bootstrap_owner: true,
                owner_record_extra_trailing_newline: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert!(
            !output.contains(&format!("owner={owner_id} lock=retired")),
            "extra owner bytes must prevent accepting the retired record: {output}"
        );
        assert!(
            super::parse_remote_journal_status(
                &output,
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
            )
            .expect("parse malformed retired legacy owner status")
            .is_none(),
            "malformed retired owner evidence must not settle: {output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_rejects_legacy_bootstrap_with_mismatched_transaction_digest() {
        let query_id = "reconcile-query-legacy-digest-mismatch";
        let operation_id = "rom-operation-legacy-digest-mismatch";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = "e".repeat(64);
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-f000000"),
            format!("{operation_id}-cleanup"),
        ];

        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                legacy_escaped_bootstrap_newlines: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert!(output.contains("owner=invalid lock=ambiguous"), "{output}");
        assert!(output.contains("writer=idle"), "{output}");
        assert!(output.contains("helperRoot=absent"), "{output}");
        assert_eq!(
            super::parse_remote_journal_status(
                &output,
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
            )
            .expect("parse mismatched legacy bootstrap status"),
            None,
            "mismatched transaction evidence must remain unresolved: {output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_accepts_completed_legacy_bootstrap_records() {
        let query_id = "reconcile-query-legacy-bootstrap-complete";
        let operation_id = "rom-operation-legacy-bootstrap-complete";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = "489c47f8a3ba3293737ac7bdbaa4e1f0e71c0211ece5d5093091a92fa358c851";
        let invocation_ids = vec![format!("{operation_id}-bootstrap")];

        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                pre_cleanup: true,
                legacy_escaped_bootstrap_newlines: true,
                legacy_bootstrap_terminal: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert_eq!(
            super::parse_remote_journal_status(
                &output,
                query_id,
                operation_id,
                &owner_id,
                transaction_digest,
            )
            .expect("parse completed legacy bootstrap status"),
            Some(super::RemoteJournalObservation {
                artifact_cleanup: super::RemoteArtifactCleanup::Pending,
                recovery_artifact_cleanup: super::RemoteRecoveryArtifactCleanup::NotCreated,
                writer_lock_disposition: super::RemoteWriterLockDisposition::Retained,
            }),
            "exact legacy bootstrap start and terminal records must remain interpretable: {output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_accepts_quiescent_staged_bootstrap_failure() {
        let query_id = "reconcile-query-staged-bootstrap";
        let operation_id = "rom-operation-staged-bootstrap";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = "b".repeat(64);
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-f000000"),
            format!("{operation_id}-cleanup"),
        ];

        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert!(
            output.contains(&format!("owner={owner_id} lock=staged")),
            "{output}"
        );
        assert!(output.contains("writer=idle"), "{output}");
        assert!(output.contains("terminal=missing"), "{output}");
        assert!(output.contains("helperRoot=absent"), "{output}");
        assert_eq!(
            super::parse_remote_journal_status(
                &output,
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
            )
            .expect("parse staged bootstrap status"),
            Some(super::RemoteJournalObservation {
                artifact_cleanup: super::RemoteArtifactCleanup::NotCreated,
                recovery_artifact_cleanup: super::RemoteRecoveryArtifactCleanup::NotCreated,
                writer_lock_disposition: super::RemoteWriterLockDisposition::Retained,
            }),
            "{output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_accepts_staged_bootstrap_with_quiescent_foreign_owner() {
        let query_id = "reconcile-query-staged-bootstrap-foreign-owner";
        let operation_id = "rom-operation-staged-bootstrap-foreign-owner";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = "b".repeat(64);
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-f000000"),
            format!("{operation_id}-cleanup"),
        ];

        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                competing_owner: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert!(
            output.contains(&format!("owner={owner_id} lock=staged_foreign")),
            "{output}"
        );
        assert!(output.contains("writer=idle"), "{output}");
        assert_eq!(
            super::parse_remote_journal_status(
                &output,
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
            )
            .expect("parse staged bootstrap status with a foreign owner"),
            Some(super::RemoteJournalObservation {
                artifact_cleanup: super::RemoteArtifactCleanup::NotCreated,
                recovery_artifact_cleanup: super::RemoteRecoveryArtifactCleanup::NotCreated,
                writer_lock_disposition: super::RemoteWriterLockDisposition::Retained,
            }),
            "{output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_accepts_valid_legacy_foreign_staged_bootstrap_owner() {
        use sha2::Digest;

        let query_id = "reconcile-query-legacy-foreign-staged-owner";
        let operation_id = "rom-operation-legacy-foreign-staged-owner";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = super::transaction_record_digest("transaction");
        let invocation_ids = vec![format!("{operation_id}-bootstrap")];

        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                legacy_escaped_bootstrap_newlines: true,
                foreign_active_transaction_legacy: true,
                valid_foreign_staged_owner: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert!(
            output.contains(&format!("owner={owner_id} lock=staged")),
            "a transaction-bound foreign bootstrap artifact must not hide this staged owner: {output}"
        );
        let foreign_operation_id = format!("rom-{}", "b".repeat(32));
        let foreign_owner_id = format!("writer-{}", "b".repeat(64));
        let foreign_transaction = serde_json::json!({
            "operationId": foreign_operation_id,
            "writerOwnerId": foreign_owner_id,
        })
        .to_string();
        let foreign_digest = super::transaction_record_digest(&foreign_transaction);
        let foreign_identity = format!(
            "{foreign_operation_id},{foreign_owner_id},{foreign_digest},legacy,legacy,legacy;"
        );
        let foreign_identity_digest =
            hex::encode(sha2::Sha256::digest(foreign_identity.as_bytes()));
        assert!(
            output.contains(&format!("foreignStagedOwners={foreign_identity_digest}")),
            "both status observations can bind the exact foreign owner evidence: {output}"
        );
        assert_eq!(
            super::parse_remote_journal_status(
                &output,
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
            )
            .expect("parse status with an exact legacy foreign staged owner"),
            Some(super::RemoteJournalObservation {
                artifact_cleanup: RemoteArtifactCleanup::NotCreated,
                recovery_artifact_cleanup: super::RemoteRecoveryArtifactCleanup::NotCreated,
                writer_lock_disposition: RemoteWriterLockDisposition::Retained,
            }),
            "settlement retains the current staged owner and reports no operation artifact cleanup"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_rejects_foreign_owner_without_bound_transaction() {
        let query_id = "reconcile-query-foreign-owner-transaction-binding";
        let operation_id = "rom-operation-foreign-owner-transaction-binding";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = "b".repeat(64);
        let invocation_ids = vec![format!("{operation_id}-bootstrap")];
        let cases = [
            (
                "legacy owner with canonical transaction",
                RemoteJournalStatusFixtureOptions {
                    staged_bootstrap_failure: true,
                    competing_owner: true,
                    foreign_active_owner_legacy: true,
                    foreign_active_owner_invalid: true,
                    ..RemoteJournalStatusFixtureOptions::default()
                },
            ),
            (
                "owner digest not bound to transaction",
                RemoteJournalStatusFixtureOptions {
                    staged_bootstrap_failure: true,
                    competing_owner: true,
                    foreign_active_transaction_digest_mismatch: true,
                    foreign_active_owner_invalid: true,
                    ..RemoteJournalStatusFixtureOptions::default()
                },
            ),
            (
                "canonical owner with extra trailing newline",
                RemoteJournalStatusFixtureOptions {
                    staged_bootstrap_failure: true,
                    competing_owner: true,
                    foreign_active_owner_extra_trailing_newline: true,
                    foreign_active_owner_invalid: true,
                    ..RemoteJournalStatusFixtureOptions::default()
                },
            ),
            (
                "canonical owner missing its final newline",
                RemoteJournalStatusFixtureOptions {
                    staged_bootstrap_failure: true,
                    competing_owner: true,
                    foreign_active_owner_missing_final_newline: true,
                    foreign_active_owner_invalid: true,
                    ..RemoteJournalStatusFixtureOptions::default()
                },
            ),
            (
                "canonical transaction with extra trailing newline",
                RemoteJournalStatusFixtureOptions {
                    staged_bootstrap_failure: true,
                    competing_owner: true,
                    foreign_active_transaction_extra_trailing_newline: true,
                    foreign_active_owner_invalid: true,
                    ..RemoteJournalStatusFixtureOptions::default()
                },
            ),
            (
                "canonical transaction missing its final newline",
                RemoteJournalStatusFixtureOptions {
                    staged_bootstrap_failure: true,
                    competing_owner: true,
                    foreign_active_transaction_missing_final_newline: true,
                    foreign_active_owner_invalid: true,
                    ..RemoteJournalStatusFixtureOptions::default()
                },
            ),
        ];

        for (description, options) in cases {
            let output = run_remote_journal_status_fixture(
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
                &invocation_ids,
                options,
            );
            assert!(
                !output.contains("JOURNAL"),
                "{description} must not produce settlement evidence: {output}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_accepts_matching_legacy_foreign_owner_transaction() {
        let query_id = "reconcile-query-legacy-foreign-owner-transaction";
        let operation_id = "rom-operation-legacy-foreign-owner-transaction";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = "b".repeat(64);
        let invocation_ids = vec![format!("{operation_id}-bootstrap")];

        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                competing_owner: true,
                foreign_active_owner_legacy: true,
                foreign_active_transaction_legacy: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert!(
            output.contains("lock=staged_foreign"),
            "matching legacy foreign owner remains observable: {output}"
        );
        assert_eq!(
            parse_remote_journal_status(
                &output,
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
            )
            .expect("parse matching legacy foreign owner"),
            Some(RemoteJournalObservation {
                artifact_cleanup: RemoteArtifactCleanup::NotCreated,
                recovery_artifact_cleanup: super::RemoteRecoveryArtifactCleanup::NotCreated,
                writer_lock_disposition: RemoteWriterLockDisposition::Retained,
            }),
            "exact matching legacy transaction and owner framing remain valid"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_accepts_retired_bootstrap_with_quiescent_foreign_owner() {
        let query_id = "reconcile-query-retired-bootstrap-foreign-owner";
        let operation_id = "rom-operation-retired-bootstrap-foreign-owner";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = "b".repeat(64);
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-f000000"),
            format!("{operation_id}-cleanup"),
        ];

        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                retired_staged_bootstrap_owner: true,
                competing_owner: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert!(
            output.contains(&format!("owner={owner_id} lock=retired_foreign")),
            "{output}"
        );
        assert!(output.contains("writer=idle"), "{output}");
        assert_eq!(
            super::parse_remote_journal_status(
                &output,
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
            )
            .expect("parse retired bootstrap status with a foreign owner"),
            Some(super::RemoteJournalObservation {
                artifact_cleanup: super::RemoteArtifactCleanup::NotCreated,
                recovery_artifact_cleanup: super::RemoteRecoveryArtifactCleanup::NotCreated,
                writer_lock_disposition: super::RemoteWriterLockDisposition::Retained,
            }),
            "{output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_accepts_pre_cleanup_retired_owner() {
        let query_id = "reconcile-query-pre-cleanup-retired-owner";
        let operation_id = "rom-operation-pre-cleanup-retired-owner";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = "b".repeat(64);
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-f000000"),
            format!("{operation_id}-cleanup"),
        ];

        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                pre_cleanup: true,
                pre_cleanup_owner_retired: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert!(
            output.contains(&format!("owner={owner_id} lock=retired")),
            "{output}"
        );
        assert!(output.contains("writer=idle"), "{output}");
        let parsed = super::parse_remote_journal_status(
            &output,
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
        )
        .unwrap_or_else(|error| {
            panic!("parse pre-cleanup status for a retired owner: {error}; output={output:?}")
        });
        assert_eq!(
            parsed,
            Some(super::RemoteJournalObservation {
                artifact_cleanup: super::RemoteArtifactCleanup::Pending,
                recovery_artifact_cleanup: super::RemoteRecoveryArtifactCleanup::NotCreated,
                writer_lock_disposition: super::RemoteWriterLockDisposition::Released,
            }),
            "{output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_accepts_terminal_file_failure_for_reconciliation() {
        let query_id = "reconcile-query-pre-cleanup-failed-file";
        let operation_id = "rom-operation-pre-cleanup-failed-file";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = "b".repeat(64);
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-f000000"),
            format!("{operation_id}-cleanup"),
        ];

        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                pre_cleanup: true,
                failed_file_invocation_terminal: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert!(output.contains("writer=idle"), "{output}");
        assert!(output.contains("helpers=complete"), "{output}");
        let observation = super::parse_remote_journal_status(
            &output,
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
        )
        .expect("parse terminal file failure with an idle writer")
        .expect("retain quiescent helper evidence for reconciliation");
        assert_eq!(
            observation,
            super::RemoteJournalObservation {
                artifact_cleanup: super::RemoteArtifactCleanup::Pending,
                recovery_artifact_cleanup: super::RemoteRecoveryArtifactCleanup::NotCreated,
                writer_lock_disposition: super::RemoteWriterLockDisposition::Retained,
            }
        );
        assert_eq!(
            super::reconciled_outcome(observation.artifact_cleanup, false, true, false),
            Some(super::SettledOutcome::NoChange),
            "a baseline readback can settle a quiescent failed invocation as no change"
        );
        assert!(
            super::reconciled_outcome(observation.artifact_cleanup, false, false, false).is_none(),
            "unverified partial effects must remain unresolved"
        );
        assert_eq!(
            super::reconciled_outcome(observation.artifact_cleanup, false, false, true),
            Some(super::SettledOutcome::Failed),
            "an exact reviewed partial Copy state settles as failed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_rejects_pre_cleanup_retired_owner_with_active_foreign_owner() {
        let query_id = "reconcile-query-pre-cleanup-retired-active-foreign-owner";
        let operation_id = "rom-operation-pre-cleanup-retired-active-foreign-owner";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = "b".repeat(64);
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-f000000"),
            format!("{operation_id}-cleanup"),
        ];

        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                pre_cleanup: true,
                pre_cleanup_owner_retired: true,
                competing_owner: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert!(
            output.contains(&format!("owner={owner_id} lock=retired_foreign")),
            "{output}"
        );
        assert!(output.contains("writer=idle"), "{output}");
        assert!(
            super::parse_remote_journal_status(
                &output,
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
            )
            .expect("parse pre-cleanup status with a foreign active owner")
            .is_none(),
            "pre-cleanup settlement must be refused while another owner can mutate: {output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_rejects_ambiguous_staged_bootstrap_failures() {
        let query_id = "reconcile-query-staged-bootstrap-unsafe";
        let operation_id = "rom-operation-staged-bootstrap-unsafe";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = "b".repeat(64);
        let invocation_ids = vec![
            format!("{operation_id}-bootstrap"),
            format!("{operation_id}-f000000"),
            format!("{operation_id}-cleanup"),
        ];
        let cases = [
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                writer_busy: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                bootstrap_owner_not_published: true,
                writer_busy: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                competing_owner: true,
                writer_busy: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                foreign_staged_owner: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                staged_bootstrap_later_dispatch: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                bootstrap_owner_not_published: true,
                staged_bootstrap_later_dispatch: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                helper_root_present: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                bootstrap_owner_not_published: true,
                helper_root_present: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                cleanup_marker_without_invocation: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                bootstrap_owner_not_published: true,
                unexpected_entry: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                bootstrap_owner_not_published: true,
                competing_owner: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        ];

        for options in cases {
            let output = run_remote_journal_status_fixture(
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
                &invocation_ids,
                options,
            );
            assert_eq!(
                super::parse_remote_journal_status(
                    &output,
                    query_id,
                    operation_id,
                    &owner_id,
                    &transaction_digest,
                )
                .expect("parse ambiguous staged bootstrap status"),
                None,
                "ambiguous staged bootstrap must remain unresolved: {output}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn remote_journal_status_accepts_quiescent_bootstrap_without_published_owner() {
        let query_id = "reconcile-query-unowned-bootstrap";
        let operation_id = "rom-operation-unowned-bootstrap";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let transaction_digest = super::transaction_record_digest("transaction");
        let invocation_ids = vec![format!("{operation_id}-bootstrap")];

        let output = run_remote_journal_status_fixture(
            query_id,
            operation_id,
            &owner_id,
            &transaction_digest,
            &invocation_ids,
            RemoteJournalStatusFixtureOptions {
                staged_bootstrap_failure: true,
                bootstrap_owner_not_published: true,
                ..RemoteJournalStatusFixtureOptions::default()
            },
        );

        assert!(
            output.contains("owner=none lock=empty writer=idle terminal=missing helpers=complete"),
            "only a verified, ownerless bootstrap may settle: {output}"
        );
        assert_eq!(
            super::parse_remote_journal_status(
                &output,
                query_id,
                operation_id,
                &owner_id,
                &transaction_digest,
            )
            .expect("parse ownerless bootstrap status"),
            Some(super::RemoteJournalObservation {
                artifact_cleanup: super::RemoteArtifactCleanup::NotCreated,
                recovery_artifact_cleanup: super::RemoteRecoveryArtifactCleanup::NotCreated,
                writer_lock_disposition: super::RemoteWriterLockDisposition::NotCreated,
            }),
            "the idle mutex and complete bootstrap-only journal prove no ROM dispatch"
        );
    }

    #[test]
    fn reconciliation_does_not_claim_transfer_before_helper_publication() {
        assert_eq!(
            super::reconciled_outcome(super::RemoteArtifactCleanup::NotCreated, true, false, false,),
            None,
            "matching source bytes alone cannot prove a transfer before bootstrap completed"
        );
        assert_eq!(
            super::reconciled_outcome(super::RemoteArtifactCleanup::NotCreated, true, true, false,),
            Some(super::SettledOutcome::NoChange),
            "an unchanged destination settles as no change even if it matches the source"
        );
        assert_eq!(
            super::reconciled_outcome(super::RemoteArtifactCleanup::Cleaned, true, false, false,),
            Some(super::SettledOutcome::Applied)
        );
    }
}

#[test]
fn remote_journal_status_captures_exact_interrupted_publish_artifacts() {
    let operation_id = "rom-operation-recovery-query";
    let invocation_ids = vec![
        format!("{operation_id}-bootstrap"),
        format!("{operation_id}-f000000"),
    ];
    let command = remote_journal_status_command(
        operation_id,
        "writer-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "reconcile-recovery-query",
        &"a".repeat(64),
        &"b".repeat(64),
        &format!("{ROM_JOURNAL_PARENT_PATH}/{operation_id}"),
        &format!("{ROM_REMOTE_ROOT_PREFIX}{operation_id}"),
        "/storage/emulated/0",
        "1:2",
        &format!("/storage/emulated/0/RetroArch/roms/.emuchef-rom-recovery/{operation_id}"),
        &invocation_ids,
    )
    .unwrap();
    assert!(command.contains(&format!(
        "recovery_directory='/storage/emulated/0/RetroArch/roms/.emuchef-rom-recovery/{operation_id}'"
    )));
    assert!(command.contains("operation-status \"$invocation_id\" v2 2>&1"));
    assert!(command.contains("operation-status \"$invocation_id\" v1 2>&1"));
    assert!(command.contains("\"STATUS 1 $invocation_id publish \"*|missing) ;;"));
    assert!(command
        .contains("selected-root helper unsupported operation status version: Invalid argument"));
    assert!(command.contains("STATUS 1 $invocation_id publish "));
    assert!(command.contains("*) publish_status=invalid ;;"));
    assert!(command.contains("if [ \"$phase\" = publish-file ]; then\n          if test ! -e "));
    assert!(command.contains("publish_status=$("));
    assert!(command.contains("RECOVERY_ROOT %s %s"));
    assert!(command.contains("RECOVERY_FILE %s %s %s %s %s"));
    assert!(command.contains("STATUS 2 $invocation_id publish probe_pending"));
    assert!(command.contains(".rename-probe-$invocation_id-$probe_role"));
    assert!(command.contains("probe-$probe_role"));
    assert!(command.contains("$recovery_directory/.owner.v1"));
    assert!(!command.contains("$recovery_directory/owner.v1"));
    assert!(command.contains("for recovery_role in stage original"));
    assert!(command.contains("/.$recovery_role-$invocation_id"));

    use std::io::Write as _;

    let mut syntax_checker = std::process::Command::new("sh")
        .arg("-n")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("shell syntax checker should start");
    syntax_checker
        .stdin
        .take()
        .expect("shell syntax checker should accept stdin")
        .write_all(command.as_bytes())
        .expect("shell syntax checker should receive the generated command");
    let syntax = syntax_checker
        .wait()
        .expect("shell syntax checker should finish");
    assert!(
        syntax.success(),
        "generated recovery query shell must parse"
    );
}

#[test]
fn remote_journal_status_uses_a_read_only_nonblocking_mutex_probe() {
    let operation_id = format!("rom-{}", "a".repeat(32));
    let query_id = "reconcile-query-mutex-probe";
    let owner_id = format!("writer-{}", "b".repeat(64));
    let invocation_ids = vec![
        format!("{operation_id}-bootstrap"),
        format!("{operation_id}-cleanup"),
    ];
    let command = crate::engine::rom::remote_journal_status_command(
        &operation_id,
        &owner_id,
        query_id,
        &"c".repeat(64),
        &"d".repeat(64),
        &format!("/data/local/tmp/.emuchef-rom-journals/{operation_id}"),
        &format!("/data/local/tmp/emuchef-rom-{operation_id}"),
        "/storage/emulated/0",
        "1:2",
        &format!("/storage/emulated/0/.emuchef-rom-recovery/{operation_id}"),
        &invocation_ids,
    )
    .expect("build remote journal status command");

    assert!(
        !command.contains("/proc/locks"),
        "lock status must not depend on /proc/locks"
    );
    let ready = command.find("printf 'READY").expect("READY handshake");
    let commit = command
        .find("COMMIT reconcile-query-mutex-probe")
        .expect("COMMIT check");
    let open = command.find("exec 9<").expect("read-only mutex open");
    let probe = command
        .find("toybox flock -n -x 9 9<&9")
        .expect("inherited nonblocking mutex probe");
    let journal = command
        .find(": JOURNAL_STATUS")
        .expect("journal observation");
    assert!(ready < commit && commit < open && open < probe && probe < journal);
}

#[test]
fn remote_journal_status_rejects_unbound_recovery_directory() {
    let operation_id = "rom-operation-recovery-query";
    let invocation_ids = vec![format!("{operation_id}-bootstrap")];
    let status = remote_journal_status_command(
        operation_id,
        "writer-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "reconcile-recovery-query",
        &"a".repeat(64),
        &"b".repeat(64),
        &format!("{ROM_JOURNAL_PARENT_PATH}/{operation_id}"),
        &format!("{ROM_REMOTE_ROOT_PREFIX}{operation_id}"),
        "/storage/emulated/0",
        "1:2",
        "/storage/emulated/0/RetroArch/roms/recovery/rom-operation-recovery-query",
        &invocation_ids,
    );

    assert!(status.is_err(), "unbound recovery storage must fail closed");
}

#[test]
fn mutation_authority_precedes_mutex_and_remote_preparation() {
    let operation_id = format!("rom-{}", "e".repeat(32));
    let remote_command = format!(
        "printf 'READY {operation_id}\\n'; \
         IFS= read -r commit || exit 201; \
         [ \"$commit\" = 'COMMIT {operation_id}' ] || exit 202; \
         toybox mkdir -p /data/local/tmp/engine-preparation"
    );
    let (service_command, _) = crate::engine::rom::authorized_service_command(
        &remote_command,
        &operation_id,
        &crate::device_probe::DetectedDeviceFacts::default(),
        "arm64-v8a",
        None,
        true,
    )
    .expect("build authorized mutation service");

    let identity = service_command
        .find("AUTH-END")
        .expect("identity authorization terminator");
    let mutex_initialization = service_command
        .find("(set -C; : >")
        .expect("first-use mutex creation after authorization");
    let mutex = service_command
        .find("toybox flock -n -x 9 9<&9")
        .expect("nonblocking writer mutex");
    let ready = service_command
        .find(&format!("READY {operation_id}"))
        .expect("READY handshake");
    let commit = service_command
        .find(&format!("COMMIT {operation_id}"))
        .expect("COMMIT gate");
    let preparation = service_command
        .find("toybox mkdir -p /data/local/tmp/engine-preparation")
        .expect("remote preparation write");
    assert!(
        identity < mutex_initialization
            && mutex_initialization < mutex
            && mutex < ready
            && ready < commit
            && commit < preparation
    );
}

#[cfg(unix)]
#[test]
fn writer_lock_takeover_accepts_exact_legacy_staged_owner_records() {
    let temporary = tempfile::tempdir().expect("create legacy staged-owner fixture");
    let lock_root = temporary.path().join("writer-lock");
    let journal_parent = temporary.path().join("journal");
    let remote_root_prefix = temporary.path().join("remote-helper-");
    let operation_id = format!("rom-{}", "a".repeat(32));
    let owner_id = format!("writer-{}", "b".repeat(64));
    let transaction = serde_json::json!({
        "operationId": operation_id,
        "writerOwnerId": owner_id,
    })
    .to_string();
    let digest = crate::engine::rom::transaction_record_digest(&transaction);
    let journal = journal_parent.join(&operation_id);
    std::fs::create_dir_all(&journal).expect("create operation journal");
    std::fs::write(journal.join("transaction.v1"), format!("{transaction}\\n"))
        .expect("write exact legacy transaction record");
    let bootstrap_id = format!("{operation_id}-bootstrap");
    std::fs::write(
        journal.join(format!("invocation-{bootstrap_id}.started")),
        format!(
            "{}\\n",
            crate::engine::rom::invocation_started_record(
                &operation_id,
                &owner_id,
                &digest,
                &bootstrap_id,
                "bootstrap",
            )
        ),
    )
    .expect("write exact legacy bootstrap record");
    let staged_owner =
        crate::engine::rom::writer_owner_directory(&lock_root.to_string_lossy(), &owner_id);
    std::fs::create_dir_all(&staged_owner).expect("create staged owner directory");
    let staged_owner_record = format!(
        "{}\\n",
        crate::engine::rom::writer_owner_record(&operation_id, &owner_id, &digest)
    );
    std::fs::write(
        std::path::Path::new(&staged_owner).join("owner.v1"),
        &staged_owner_record,
    )
    .expect("write exact legacy owner record");

    let script = crate::engine::rom::writer_lock_takeover_script(
        &lock_root.to_string_lossy(),
        &remote_root_prefix.to_string_lossy(),
        &journal_parent.to_string_lossy(),
        &operation_id,
        &owner_id,
        &digest,
    );
    let command = format!(
        "toybox() {{ if [ \"$1\" = sha256sum ]; then shift; command sha256sum \"$@\"; else command \"$@\"; fi; }}\n{script}"
    );
    let output = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(command)
        .output()
        .expect("run takeover with legacy owner evidence");

    assert!(
        output.status.success(),
        "exact transaction-bound legacy evidence must permit ownership publication: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!std::path::Path::new(&staged_owner).exists());
    assert_eq!(
        std::fs::read_to_string(lock_root.join("active/owner.v1"))
            .expect("published owner record remains byte-identical"),
        staged_owner_record
    );
}

#[cfg(unix)]
#[test]
fn remote_journal_status_accepts_exact_escaped_later_records_for_legacy_transaction() {
    let query_id = "reconcile-query-legacy-later-records";
    let operation_id = "rom-operation-legacy-later-records";
    let owner_id = format!("writer-{}", "a".repeat(64));
    let transaction_digest = "489c47f8a3ba3293737ac7bdbaa4e1f0e71c0211ece5d5093091a92fa358c851";
    let invocation_ids = vec![
        format!("{operation_id}-bootstrap"),
        format!("{operation_id}-f000000"),
        format!("{operation_id}-cleanup"),
    ];

    let output = crate::engine::rom::tests::run_remote_journal_status_fixture(
        query_id,
        operation_id,
        &owner_id,
        transaction_digest,
        &invocation_ids,
        crate::engine::rom::tests::RemoteJournalStatusFixtureOptions {
            legacy_escaped_bootstrap_newlines: true,
            legacy_bootstrap_terminal: true,
            legacy_escaped_later_newlines: true,
            ..crate::engine::rom::tests::RemoteJournalStatusFixtureOptions::default()
        },
    );

    let observation = parse_remote_journal_status(
        &output,
        query_id,
        operation_id,
        &owner_id,
        transaction_digest,
    )
    .expect("parse escaped later phase records");

    assert_eq!(
        observation,
        Some(RemoteJournalObservation {
            artifact_cleanup: RemoteArtifactCleanup::Cleaned,
            recovery_artifact_cleanup: RemoteRecoveryArtifactCleanup::NotCreated,
            writer_lock_disposition: RemoteWriterLockDisposition::Released,
        }),
        "exact escaped later records remain valid under a legacy transaction: {output}"
    );
}

#[cfg(unix)]
#[test]
fn remote_journal_status_rejects_escaped_later_records_for_canonical_transaction() {
    let query_id = "reconcile-query-escaped-later-canonical-transaction";
    let operation_id = "rom-operation-escaped-later-canonical-transaction";
    let owner_id = format!("writer-{}", "a".repeat(64));
    let transaction_digest = "489c47f8a3ba3293737ac7bdbaa4e1f0e71c0211ece5d5093091a92fa358c851";
    let invocation_ids = vec![
        format!("{operation_id}-bootstrap"),
        format!("{operation_id}-f000000"),
        format!("{operation_id}-cleanup"),
    ];

    let output = crate::engine::rom::tests::run_remote_journal_status_fixture(
        query_id,
        operation_id,
        &owner_id,
        transaction_digest,
        &invocation_ids,
        crate::engine::rom::tests::RemoteJournalStatusFixtureOptions {
            legacy_escaped_later_newlines: true,
            ..crate::engine::rom::tests::RemoteJournalStatusFixtureOptions::default()
        },
    );

    assert_eq!(
        parse_remote_journal_status(
            &output,
            query_id,
            operation_id,
            &owner_id,
            transaction_digest,
        )
        .expect("parse status with unsupported escaped framing"),
        None,
        "escaped later records require matching legacy transaction evidence: {output}"
    );
}

#[cfg(unix)]
#[test]
fn remote_journal_status_rejects_extra_newline_after_escaped_later_cleanup_record() {
    let query_id = "reconcile-query-escaped-later-extra-cleanup-byte";
    let operation_id = "rom-operation-escaped-later-extra-cleanup-byte";
    let owner_id = format!("writer-{}", "a".repeat(64));
    let transaction_digest = "489c47f8a3ba3293737ac7bdbaa4e1f0e71c0211ece5d5093091a92fa358c851";
    let invocation_ids = vec![
        format!("{operation_id}-bootstrap"),
        format!("{operation_id}-f000000"),
        format!("{operation_id}-cleanup"),
    ];

    let output = crate::engine::rom::tests::run_remote_journal_status_fixture(
        query_id,
        operation_id,
        &owner_id,
        transaction_digest,
        &invocation_ids,
        crate::engine::rom::tests::RemoteJournalStatusFixtureOptions {
            legacy_escaped_bootstrap_newlines: true,
            legacy_bootstrap_terminal: true,
            legacy_escaped_later_newlines: true,
            cleanup_record_extra_trailing_newline: true,
            ..crate::engine::rom::tests::RemoteJournalStatusFixtureOptions::default()
        },
    );

    assert_eq!(
        parse_remote_journal_status(
            &output,
            query_id,
            operation_id,
            &owner_id,
            transaction_digest,
        )
        .expect("parse status with extra cleanup byte"),
        None,
        "an extra physical newline after escaped framing must stay invalid: {output}"
    );
}
#[cfg(unix)]
#[test]
fn remote_journal_status_accepts_legacy_transaction_with_canonical_later_records() {
    let query_id = "reconcile-query-legacy-transaction-canonical-later";
    let operation_id = "rom-operation-legacy-transaction-canonical-later";
    let owner_id = format!("writer-{}", "a".repeat(64));
    let transaction_digest = "489c47f8a3ba3293737ac7bdbaa4e1f0e71c0211ece5d5093091a92fa358c851";
    let invocation_ids = vec![
        format!("{operation_id}-bootstrap"),
        format!("{operation_id}-f000000"),
        format!("{operation_id}-cleanup"),
    ];

    let output = crate::engine::rom::tests::run_remote_journal_status_fixture(
        query_id,
        operation_id,
        &owner_id,
        transaction_digest,
        &invocation_ids,
        crate::engine::rom::tests::RemoteJournalStatusFixtureOptions {
            legacy_escaped_bootstrap_newlines: true,
            ..crate::engine::rom::tests::RemoteJournalStatusFixtureOptions::default()
        },
    );

    let observation = parse_remote_journal_status(
        &output,
        query_id,
        operation_id,
        &owner_id,
        transaction_digest,
    )
    .expect("parse canonical later records");

    assert_eq!(
        observation,
        Some(RemoteJournalObservation {
            artifact_cleanup: RemoteArtifactCleanup::Cleaned,
            recovery_artifact_cleanup: RemoteRecoveryArtifactCleanup::NotCreated,
            writer_lock_disposition: RemoteWriterLockDisposition::Released,
        }),
        "canonical later records remain valid under a legacy transaction: {output}"
    );
}

#[cfg(unix)]
#[test]
fn remote_journal_status_rejects_canonical_owner_with_legacy_transaction() {
    let query_id = "reconcile-query-canonical-owner-legacy-transaction";
    let operation_id = "rom-operation-canonical-owner-legacy-transaction";
    let owner_id = format!("writer-{}", "a".repeat(64));
    let transaction_digest = "489c47f8a3ba3293737ac7bdbaa4e1f0e71c0211ece5d5093091a92fa358c851";
    let invocation_ids = vec![format!("{operation_id}-bootstrap")];

    let output = crate::engine::rom::tests::run_remote_journal_status_fixture(
        query_id,
        operation_id,
        &owner_id,
        transaction_digest,
        &invocation_ids,
        crate::engine::rom::tests::RemoteJournalStatusFixtureOptions {
            pre_cleanup: true,
            legacy_escaped_bootstrap_newlines: true,
            legacy_bootstrap_terminal: true,
            canonical_owner_with_legacy_transaction: true,
            ..crate::engine::rom::tests::RemoteJournalStatusFixtureOptions::default()
        },
    );

    assert_eq!(
        parse_remote_journal_status(
            &output,
            query_id,
            operation_id,
            &owner_id,
            transaction_digest,
        )
        .expect("parse status with mismatched owner framing"),
        None,
        "canonical ownership bytes must not be reconciled against a legacy transaction: {output}"
    );
}

#[cfg(unix)]
#[test]
fn remote_journal_status_accepts_quiescent_absent_bootstrap_state() {
    let query_id = "reconcile-query-empty-bootstrap";
    let operation_id = format!("rom-{}", "a".repeat(32));
    let owner_id = format!("writer-{}", "b".repeat(64));
    let transaction_digest = "c".repeat(64);
    let invocation_ids = vec![
        format!("{operation_id}-bootstrap"),
        format!("{operation_id}-cleanup"),
    ];
    let output = crate::engine::rom::tests::run_remote_journal_status_fixture(
        query_id,
        &operation_id,
        &owner_id,
        &transaction_digest,
        &invocation_ids,
        crate::engine::rom::tests::RemoteJournalStatusFixtureOptions {
            remote_state_absent: true,
            ..crate::engine::rom::tests::RemoteJournalStatusFixtureOptions::default()
        },
    );
    let observation = parse_remote_journal_status(
        &output,
        query_id,
        &operation_id,
        &owner_id,
        &transaction_digest,
    )
    .expect("parse absent pre-dispatch journal status")
    .expect("idle mutex and absent operation artifacts prove no remote dispatch");

    assert_eq!(
        observation.artifact_cleanup,
        RemoteArtifactCleanup::NotCreated
    );
    assert_eq!(
        observation.writer_lock_disposition,
        RemoteWriterLockDisposition::NotCreated
    );
}

#[cfg(unix)]
#[test]
fn remote_journal_status_does_not_create_a_missing_mutex() {
    let query_id = "reconcile-query-missing-mutex";
    let operation_id = format!("rom-{}", "a".repeat(32));
    let owner_id = format!("writer-{}", "b".repeat(64));
    let transaction_digest = "c".repeat(64);
    let invocation_ids = vec![format!("{operation_id}-bootstrap")];
    let output = crate::engine::rom::tests::run_remote_journal_status_fixture(
        query_id,
        &operation_id,
        &owner_id,
        &transaction_digest,
        &invocation_ids,
        crate::engine::rom::tests::RemoteJournalStatusFixtureOptions {
            remote_state_absent: true,
            mutex_missing: true,
            ..crate::engine::rom::tests::RemoteJournalStatusFixtureOptions::default()
        },
    );

    assert!(output.contains(&format!("READY {query_id}")));
    assert!(!output.contains("JOURNAL"));
    assert!(parse_remote_journal_status(
        &output,
        query_id,
        &operation_id,
        &owner_id,
        &transaction_digest,
    )
    .is_err());
}
