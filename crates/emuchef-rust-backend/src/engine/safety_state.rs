use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const FORMAT_VERSION: u8 = 1;
const RECEIPT_VERSION: u8 = 2;
const CONFIGURATION_RECEIPT_VERSION: u8 = 7;
// Version 3 remains readable for recovery, but carries no durable lock disposition.
const ROM_RECEIPT_VERSION_WITHOUT_WRITER_LOCK_DISPOSITION: u8 = 3;
// Version 4 records only locks released by the operation.
const ROM_RECEIPT_VERSION_WITH_RELEASED_LOCK: u8 = 4;
// Version 5 can record a safely retained stale lock separately from device settlement.
const ROM_RECEIPT_VERSION_WITHOUT_RECOVERY_ARTIFACT_CLEANUP: u8 = 5;
const ROM_RECEIPT_VERSION: u8 = 6;
const PHASE_VERSION: u8 = 1;
/// Keeps complete ROM manifests available for reconciliation after restart.
pub(super) const MAX_ROM_RECOVERY_EVIDENCE_BYTES: usize = 128 * 1024 * 1024;

const MAX_RECORD_BYTES: u64 = 64 * 1024;
/// Leaves room for the operation descriptor beside its bounded recovery evidence.
const MAX_ROM_OBLIGATION_RECORD_BYTES: u64 = MAX_ROM_RECOVERY_EVIDENCE_BYTES as u64 + 64 * 1024;

fn rom_recovery_evidence_fits(encoded_bytes: usize) -> bool {
    encoded_bytes <= MAX_ROM_RECOVERY_EVIDENCE_BYTES
}

fn valid_operation_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}
const MAX_ROM_PHASES: usize = 16;
const FORMAT_FILE: &str = "state-format.json";
const OBLIGATIONS_DIR: &str = "obligations";
const RECEIPTS_DIR: &str = "receipts";
const PHASES_DIR: &str = "phases";
const CONFIGURATION_FENCE_SUFFIX: &str = ".configuration-fence.json";
const ALLOWED_QUIESCENCE_SOURCES: [&str; 3] = [
    "helper_terminal_ack",
    "transport_quiescence_ack",
    "remote_journal_reconciliation",
];

/// An immutable record published before a device mutation is dispatched.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
/// Durable identity for the reviewed inputs and target of a mutation.
pub struct OperationObligation {
    operation_id: String,
    reviewed_input_digest: String,
    target_identity_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rom: Option<RomOperationDescriptor>,
}

/// Reviewed identities needed to revalidate one ROM copy after restart.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct RomOperationDescriptor {
    operation: String,
    profile_id: String,
    source_root: String,
    source_manifest_digest: String,
    destination: String,
    device_identity_digest: String,
    stable_device_identity_digest: String,
    transport_id: u64,
    #[serde(default)]
    recovery_evidence: Option<serde_json::Value>,
}

impl RomOperationDescriptor {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        operation: impl Into<String>,
        profile_id: impl Into<String>,
        source_root: impl Into<String>,
        source_manifest_digest: impl Into<String>,
        destination: impl Into<String>,
        device_identity_digest: impl Into<String>,
        stable_device_identity_digest: impl Into<String>,
        transport_id: u64,
    ) -> Result<Self, SafetyStateError> {
        let descriptor = Self {
            operation: operation.into(),
            profile_id: profile_id.into(),
            source_root: source_root.into(),
            source_manifest_digest: source_manifest_digest.into(),
            destination: destination.into(),
            device_identity_digest: device_identity_digest.into(),
            stable_device_identity_digest: stable_device_identity_digest.into(),
            transport_id,
            recovery_evidence: None,
        };
        descriptor.validate()?;
        Ok(descriptor)
    }

    pub(super) fn with_recovery_evidence(
        mut self,
        evidence: serde_json::Value,
    ) -> Result<Self, SafetyStateError> {
        let encoded = serde_json::to_vec(&evidence).map_err(|error| {
            SafetyStateError::InvalidState(format!("cannot encode ROM recovery evidence: {error}"))
        })?;
        if !rom_recovery_evidence_fits(encoded.len()) {
            return Err(SafetyStateError::InvalidState(format!(
                "ROM recovery evidence exceeds the {MAX_ROM_RECOVERY_EVIDENCE_BYTES}-byte limit"
            )));
        }
        self.recovery_evidence = Some(evidence);
        self.validate()?;
        Ok(self)
    }

    pub(super) fn recovery_evidence(&self) -> Option<&serde_json::Value> {
        self.recovery_evidence.as_ref()
    }

    /// Compares every stored identity field with the recovered operation evidence.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn matches_recovery_snapshot(
        &self,
        operation_id: &str,
        operation: &str,
        profile_id: &str,
        source_root: &str,
        source_manifest_digest: &str,
        destination: &str,
        target_authority_digest: &str,
        stable_device_identity_digest: &str,
        transport_id: u64,
    ) -> bool {
        self.operation == operation
            && self.profile_id == profile_id
            && self.source_root == source_root
            && self.source_manifest_digest == source_manifest_digest
            && self.destination == destination
            && self.device_identity_digest == target_authority_digest
            && self.stable_device_identity_digest == stable_device_identity_digest
            && self.transport_id == transport_id
            && valid_operation_id(operation_id)
    }

    #[cfg(test)]
    pub(super) fn matches_reconciliation_identity(&self, observed: &Self) -> bool {
        self.operation == observed.operation
            && self.profile_id == observed.profile_id
            && self.source_root == observed.source_root
            && self.source_manifest_digest == observed.source_manifest_digest
            && self.destination == observed.destination
            && self.stable_device_identity_digest == observed.stable_device_identity_digest
    }

    fn validate(&self) -> Result<(), SafetyStateError> {
        if !matches!(self.operation.as_str(), "add" | "update") {
            return Err(SafetyStateError::InvalidState(
                "ROM operation must be add or update".to_owned(),
            ));
        }
        if !valid_profile_identifier(&self.profile_id) {
            return Err(SafetyStateError::InvalidState(
                "ROM Profile identifier is invalid".to_owned(),
            ));
        }
        if self.source_root.len() > 4096 || !Path::new(&self.source_root).is_absolute() {
            return Err(SafetyStateError::InvalidState(
                "ROM source root must be an absolute bounded path".to_owned(),
            ));
        }
        if self.destination.len() > 4096
            || !self.destination.starts_with('/')
            || self.destination.contains('\\')
            || self
                .destination
                .split('/')
                .any(|part| part == "." || part == "..")
            || self.destination.chars().any(char::is_control)
        {
            return Err(SafetyStateError::InvalidState(
                "ROM destination must be a safe absolute device path".to_owned(),
            ));
        }
        if self.transport_id == 0 {
            return Err(SafetyStateError::InvalidState(
                "ROM transport identifier must be nonzero".to_owned(),
            ));
        }
        validate_digest(&self.source_manifest_digest, "ROM source manifest")?;
        validate_digest(&self.device_identity_digest, "ROM device identity")?;
        validate_digest(
            &self.stable_device_identity_digest,
            "ROM stable device identity",
        )?;
        if let Some(evidence) = &self.recovery_evidence {
            let encoded = serde_json::to_vec(evidence).map_err(|error| {
                SafetyStateError::InvalidState(format!(
                    "cannot encode ROM recovery evidence: {error}"
                ))
            })?;
            if !rom_recovery_evidence_fits(encoded.len()) {
                return Err(SafetyStateError::InvalidState(format!(
                    "ROM recovery evidence exceeds the {MAX_ROM_RECOVERY_EVIDENCE_BYTES}-byte limit"
                )));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RomPhase {
    BootstrapStarted,
    HelperReady,
    TransactionStarted,
    PayloadApplied,
    DestinationVerified,
    RemoteQuiescent,
    RemoteArtifactsRemoved,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
/// Records whether bootstrap published or removed the remote helper artifacts.
pub(super) enum RemoteArtifactCleanup {
    /// The operation stopped before the helper artifacts were published.
    NotCreated,
    Pending,
    Cleaned,
}

/// Records whether operation-owned recovery files remain beside the ROM tree.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RemoteRecoveryArtifactCleanup {
    NotCreated,
    Pending,
}

/// Records the durable disposition of a ROM transaction's remote writer lock.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RemoteWriterLockDisposition {
    NotCreated,
    Released,
    Retained,
}

impl OperationObligation {
    /// Validates and creates an obligation record before a reviewed operation is dispatched.
    pub(super) fn new(
        operation_id: impl Into<String>,
        reviewed_input_digest: impl Into<String>,
        target_identity_digest: impl Into<String>,
    ) -> Result<Self, SafetyStateError> {
        let obligation = Self {
            operation_id: operation_id.into(),
            reviewed_input_digest: reviewed_input_digest.into(),
            target_identity_digest: target_identity_digest.into(),
            rom: None,
        };
        obligation.validate()?;
        Ok(obligation)
    }

    pub(super) fn operation_id(&self) -> &str {
        &self.operation_id
    }

    pub(super) fn new_rom(
        operation_id: impl Into<String>,
        rom: RomOperationDescriptor,
    ) -> Result<Self, SafetyStateError> {
        rom.validate()?;
        let reviewed_input_digest = digest_hex(&canonical_json(&rom)?);
        let obligation = Self {
            operation_id: operation_id.into(),
            reviewed_input_digest,
            target_identity_digest: rom.device_identity_digest.clone(),
            rom: Some(rom),
        };
        obligation.validate()?;
        Ok(obligation)
    }

    pub(super) fn rom_descriptor(&self) -> Option<&RomOperationDescriptor> {
        self.rom.as_ref()
    }

    fn validate(&self) -> Result<(), SafetyStateError> {
        if !valid_identifier(&self.operation_id) {
            return Err(SafetyStateError::InvalidState(
                "operation identifier is not a safe file name".to_owned(),
            ));
        }
        validate_digest(&self.reviewed_input_digest, "reviewed input")?;
        validate_digest(&self.target_identity_digest, "target identity")?;
        if let Some(rom) = &self.rom {
            rom.validate()?;
            if digest_hex(&canonical_json(rom)?) != self.reviewed_input_digest
                || rom.device_identity_digest != self.target_identity_digest
            {
                return Err(SafetyStateError::InvalidState(
                    "ROM descriptor does not match its reviewed digests".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

/// Evidence required before an obligation can stop blocking later mutations.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, tag = "kind")]
/// Evidence that permits an admitted operation to stop blocking later work.
pub(super) enum SettlementEvidence {
    /// Evidence that the operation never reached external dispatch.
    NotDispatched { reason: String },
    /// Evidence that remote work is quiescent and local cleanup has a known result.
    RemoteQuiescent {
        outcome: SettledOutcome,
        source: String,
        evidence_digest: String,
        host_cleanup_complete: bool,
    },
    ControlledTerminal {
        outcome: SettledOutcome,
        evidence_digest: String,
    },
    /// Exact configuration bytes observed after a completed guarded write.
    ConfigurationReadback {
        operation: String,
        sha256: String,
        byte_length: u64,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
/// Terminal outcome recorded after an operation has quiesced.
pub enum SettledOutcome {
    /// The requested device operation completed.
    Applied,
    /// The requested device operation ended without applying its intended change.
    Failed,
    NoChange,
}

impl SettlementEvidence {
    fn validate(&self) -> Result<(), SafetyStateError> {
        match self {
            Self::NotDispatched { reason } if reason.trim().is_empty() => {
                Err(SafetyStateError::InvalidEvidence(
                    "a pre-dispatch settlement needs a reason".to_owned(),
                ))
            }
            Self::NotDispatched { .. } => Ok(()),
            Self::ControlledTerminal {
                evidence_digest, ..
            } => validate_digest(evidence_digest, "controlled terminal evidence"),
            Self::RemoteQuiescent {
                outcome: _,
                source,
                evidence_digest,
                host_cleanup_complete,
            } => {
                if !ALLOWED_QUIESCENCE_SOURCES.contains(&source.as_str()) {
                    return Err(SafetyStateError::InvalidEvidence(
                        "local process status cannot establish remote quiescence".to_owned(),
                    ));
                }
                if !host_cleanup_complete {
                    return Err(SafetyStateError::InvalidEvidence(
                        "host-side cleanup is incomplete".to_owned(),
                    ));
                }
                validate_digest(evidence_digest, "quiescence evidence").map_err(|error| match error
                {
                    SafetyStateError::InvalidState(message) => {
                        SafetyStateError::InvalidEvidence(message)
                    }
                    other => other,
                })
            }
            Self::ConfigurationReadback {
                operation,
                sha256,
                byte_length,
            } => {
                if !matches!(operation.as_str(), "create" | "replace") {
                    return Err(SafetyStateError::InvalidEvidence(
                        "configuration readback operation is unsupported".to_owned(),
                    ));
                }
                validate_digest(sha256, "configuration readback").map_err(|error| match error {
                    SafetyStateError::InvalidState(message) => {
                        SafetyStateError::InvalidEvidence(message)
                    }
                    other => other,
                })?;
                if *byte_length > 2 * 1024 * 1024 {
                    return Err(SafetyStateError::InvalidEvidence(
                        "configuration readback exceeds the supported byte limit".to_owned(),
                    ));
                }
                Ok(())
            }
        }
    }
}

/// Errors that keep Engine admission closed until the underlying state is understood.
#[derive(Debug)]
/// Failure to admit, validate, or settle durable Engine safety state.
pub enum SafetyStateError {
    AlreadySettled(String),
    InvalidEvidence(String),
    InvalidState(String),
    Io(io::Error),
    UnresolvedOperation(String),
}

impl std::fmt::Display for SafetyStateError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadySettled(id) => write!(formatter, "operation {id} already has a receipt"),
            Self::InvalidEvidence(message) => {
                write!(formatter, "invalid settlement evidence: {message}")
            }
            Self::InvalidState(message) => {
                write!(formatter, "invalid Engine safety state: {message}")
            }
            Self::Io(error) => write!(formatter, "Engine safety-state I/O failed: {error}"),
            Self::UnresolvedOperation(id) => write!(formatter, "operation {id} remains unresolved"),
        }
    }
}

impl std::error::Error for SafetyStateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for SafetyStateError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredObligation {
    version: u8,
    operation_id: String,
    reviewed_input_digest: String,
    target_identity_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rom: Option<RomOperationDescriptor>,
}

impl From<OperationObligation> for StoredObligation {
    fn from(obligation: OperationObligation) -> Self {
        Self {
            version: FORMAT_VERSION,
            operation_id: obligation.operation_id,
            reviewed_input_digest: obligation.reviewed_input_digest,
            target_identity_digest: obligation.target_identity_digest,
            rom: obligation.rom,
        }
    }
}

impl StoredObligation {
    fn operation_obligation(&self) -> OperationObligation {
        OperationObligation {
            operation_id: self.operation_id.clone(),
            reviewed_input_digest: self.reviewed_input_digest.clone(),
            target_identity_digest: self.target_identity_digest.clone(),
            rom: self.rom.clone(),
        }
    }

    fn validate(&self, file_id: &str) -> Result<(), SafetyStateError> {
        if self.version != FORMAT_VERSION || self.operation_id != file_id {
            return Err(SafetyStateError::InvalidState(
                "obligation version or file identity does not match".to_owned(),
            ));
        }
        self.operation_obligation().validate()
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredReceipt {
    version: u8,
    operation_id: String,
    obligation_digest: String,
    evidence: SettlementEvidence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    phase_chain_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remote_artifact_cleanup: Option<RemoteArtifactCleanup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remote_recovery_artifact_cleanup: Option<RemoteRecoveryArtifactCleanup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remote_writer_lock_disposition: Option<RemoteWriterLockDisposition>,
}

impl StoredReceipt {
    fn validate(
        &self,
        obligation: &StoredObligation,
        file_id: &str,
        phase_chain: &RomPhaseChain,
    ) -> Result<(), SafetyStateError> {
        if self.operation_id != file_id {
            return Err(SafetyStateError::InvalidState(
                "receipt version or file identity does not match".to_owned(),
            ));
        }
        validate_digest(&self.obligation_digest, "obligation")?;
        let obligation_bytes = canonical_json(obligation)?;
        if digest_hex(&obligation_bytes) != self.obligation_digest {
            return Err(SafetyStateError::InvalidState(
                "receipt does not bind the stored obligation".to_owned(),
            ));
        }
        self.evidence.validate()?;
        if self.version != ROM_RECEIPT_VERSION && self.remote_recovery_artifact_cleanup.is_some() {
            return Err(SafetyStateError::InvalidState(
                "legacy receipt contains recovery artifact cleanup status".to_owned(),
            ));
        }
        match self.version {
            RECEIPT_VERSION if obligation.rom.is_none() => {
                if matches!(
                    &self.evidence,
                    SettlementEvidence::ConfigurationReadback { .. }
                ) {
                    return Err(SafetyStateError::InvalidState(
                        "configuration readback requires a version 7 receipt".to_owned(),
                    ));
                }
                if !phase_chain.records.is_empty()
                    || self.phase_chain_digest.is_some()
                    || self.remote_artifact_cleanup.is_some()
                    || self.remote_recovery_artifact_cleanup.is_some()
                    || self.remote_writer_lock_disposition.is_some()
                {
                    return Err(SafetyStateError::InvalidState(
                        "legacy receipt contains ROM phase evidence".to_owned(),
                    ));
                }
            }
            CONFIGURATION_RECEIPT_VERSION if obligation.rom.is_none() => {
                if !matches!(
                    self.evidence,
                    SettlementEvidence::ConfigurationReadback { .. }
                ) || !phase_chain.records.is_empty()
                    || self.phase_chain_digest.is_some()
                    || self.remote_artifact_cleanup.is_some()
                    || self.remote_recovery_artifact_cleanup.is_some()
                    || self.remote_writer_lock_disposition.is_some()
                {
                    return Err(SafetyStateError::InvalidState(
                        "configuration receipt contains incompatible evidence".to_owned(),
                    ));
                }
            }
            ROM_RECEIPT_VERSION_WITHOUT_WRITER_LOCK_DISPOSITION
                if obligation.rom.is_some() && self.remote_writer_lock_disposition.is_none() =>
            {
                self.validate_rom_fields(phase_chain)?;
            }
            ROM_RECEIPT_VERSION_WITH_RELEASED_LOCK if obligation.rom.is_some() => {
                let disposition_matches_evidence = matches!(
                    (&self.evidence, self.remote_writer_lock_disposition),
                    (
                        SettlementEvidence::NotDispatched { .. },
                        Some(RemoteWriterLockDisposition::NotCreated)
                    ) | (
                        SettlementEvidence::RemoteQuiescent { .. },
                        Some(RemoteWriterLockDisposition::Released)
                    )
                );
                if !disposition_matches_evidence {
                    return Err(SafetyStateError::InvalidState(
                        "ROM receipt writer lock disposition conflicts with its terminal evidence"
                            .to_owned(),
                    ));
                }
                self.validate_rom_fields(phase_chain)?;
            }
            ROM_RECEIPT_VERSION_WITHOUT_RECOVERY_ARTIFACT_CLEANUP if obligation.rom.is_some() => {
                let disposition_matches_evidence = self
                    .remote_artifact_cleanup
                    .zip(self.remote_writer_lock_disposition)
                    .is_some_and(|(cleanup, disposition)| {
                        rom_writer_lock_disposition_matches_terminal_evidence(
                            &self.evidence,
                            cleanup,
                            disposition,
                            phase_chain,
                        )
                    });
                if !disposition_matches_evidence {
                    return Err(SafetyStateError::InvalidState(
                        "ROM receipt writer-lock disposition conflicts with its terminal evidence"
                            .to_owned(),
                    ));
                }
                self.validate_rom_fields(phase_chain)?;
            }
            ROM_RECEIPT_VERSION if obligation.rom.is_some() => {
                let disposition_matches_evidence = self
                    .remote_artifact_cleanup
                    .zip(self.remote_writer_lock_disposition)
                    .is_some_and(|(cleanup, disposition)| {
                        rom_writer_lock_disposition_matches_terminal_evidence(
                            &self.evidence,
                            cleanup,
                            disposition,
                            phase_chain,
                        )
                    });
                if !disposition_matches_evidence {
                    return Err(SafetyStateError::InvalidState(
                        "ROM receipt writer-lock disposition conflicts with terminal evidence"
                            .to_owned(),
                    ));
                }
                self.validate_rom_fields(phase_chain)?;
                let recovery_cleanup = self.remote_recovery_artifact_cleanup.ok_or_else(|| {
                    SafetyStateError::InvalidState(
                        "ROM receipt is missing recovery artifact cleanup status".to_owned(),
                    )
                })?;
                if matches!(self.evidence, SettlementEvidence::NotDispatched { .. })
                    && recovery_cleanup != RemoteRecoveryArtifactCleanup::NotCreated
                {
                    return Err(SafetyStateError::InvalidState(
                        "non-dispatched ROM receipt reports recovery artifacts".to_owned(),
                    ));
                }
            }
            _ => {
                return Err(SafetyStateError::InvalidState(
                    "receipt version does not match its obligation".to_owned(),
                ));
            }
        }
        Ok(())
    }

    fn validate_rom_fields(&self, phase_chain: &RomPhaseChain) -> Result<(), SafetyStateError> {
        validate_digest(
            self.phase_chain_digest.as_deref().unwrap_or_default(),
            "ROM phase chain",
        )?;
        if self.phase_chain_digest.as_deref() != Some(phase_chain.digest.as_str()) {
            return Err(SafetyStateError::InvalidState(
                "ROM receipt does not bind its phase chain".to_owned(),
            ));
        }
        let cleanup = self.remote_artifact_cleanup.ok_or_else(|| {
            SafetyStateError::InvalidState(
                "ROM receipt is missing remote artifact cleanup status".to_owned(),
            )
        })?;
        validate_rom_terminal(&self.evidence, cleanup, phase_chain)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredPhase {
    version: u8,
    operation_id: String,
    sequence: u8,
    phase: RomPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_digest: Option<String>,
    evidence_digest: String,
}

impl StoredPhase {
    fn digest(&self) -> Result<String, SafetyStateError> {
        Ok(digest_hex(&canonical_json(self)?))
    }

    fn validate(&self, operation_id: &str, sequence: u8) -> Result<(), SafetyStateError> {
        if self.version != PHASE_VERSION
            || self.operation_id != operation_id
            || self.sequence != sequence
        {
            return Err(SafetyStateError::InvalidState(
                "ROM phase version, operation, or sequence is invalid".to_owned(),
            ));
        }
        validate_digest(&self.evidence_digest, "ROM phase evidence")?;
        if let Some(previous) = &self.previous_digest {
            validate_digest(previous, "previous ROM phase")?;
        }
        Ok(())
    }
}

struct RomPhaseChain {
    records: Vec<StoredPhase>,
    digest: String,
}

impl RomPhaseChain {
    fn empty() -> Result<Self, SafetyStateError> {
        Self::from_records(Vec::new())
    }

    fn from_records(records: Vec<StoredPhase>) -> Result<Self, SafetyStateError> {
        let digest = digest_hex(&canonical_json(&records)?);
        Ok(Self { records, digest })
    }

    fn last(&self) -> Option<RomPhase> {
        self.records.last().map(|record| record.phase)
    }

    fn contains(&self, phase: RomPhase) -> bool {
        self.records.iter().any(|record| record.phase == phase)
    }
}

/// Durable obligations and receipts required for safe mutation admission.
pub(crate) struct SafetyState {
    root: PathBuf,
    #[cfg(test)]
    fail_next_obligation_directory_sync: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    fail_next_receipt_directory_sync: std::sync::atomic::AtomicBool,
}

impl SafetyState {
    pub(super) fn root_path(&self) -> &Path {
        &self.root
    }

    /// Creates the initial record layout before the account anchor is marked initialized.
    pub(crate) fn initialize(root: &Path) -> Result<Self, SafetyStateError> {
        create_directory_tree_durably(root)?;
        let root = root.to_path_buf();
        let format_path = root.join(FORMAT_FILE);
        if format_path.exists() {
            return Self::open_existing(&root);
        }

        create_child_directory(&root, OBLIGATIONS_DIR)?;
        create_child_directory(&root, RECEIPTS_DIR)?;
        create_child_directory(&root, PHASES_DIR)?;
        sync_directory(&root)?;
        let format = StateFormat {
            version: FORMAT_VERSION,
        };
        write_immutable(&format_path, &canonical_json(&format)?, false)?;
        sync_directory(&root)?;
        Self::open_existing(&root)
    }

    /// Opens an already bound state directory without repairing missing safety data.
    pub(crate) fn open_existing(root: &Path) -> Result<Self, SafetyStateError> {
        require_directory(root, "bound safety-state directory")?;
        let format_path = root.join(FORMAT_FILE);
        let format: StateFormat = read_canonical_json(&format_path)?;
        if format.version != FORMAT_VERSION {
            return Err(SafetyStateError::InvalidState(
                "unsupported safety-state format version".to_owned(),
            ));
        }
        require_directory(&root.join(OBLIGATIONS_DIR), "obligations directory")?;
        require_directory(&root.join(RECEIPTS_DIR), "receipts directory")?;
        if let Err(error) = fs::symlink_metadata(root.join(PHASES_DIR)) {
            if error.kind() != io::ErrorKind::NotFound {
                return Err(SafetyStateError::Io(error));
            }
        } else {
            require_directory(&root.join(PHASES_DIR), "ROM phases directory")?;
        }
        Ok(Self {
            root: root.to_path_buf(),
            #[cfg(test)]
            fail_next_obligation_directory_sync: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_next_receipt_directory_sync: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Publishes a pre-dispatch obligation and refuses to proceed over unresolved work.
    #[cfg(test)]
    pub(crate) fn admit(&self, obligation: OperationObligation) -> Result<(), SafetyStateError> {
        self.ensure_admission_clear()?;
        self.publish_obligation(obligation)
    }

    /// Writes the obligation after the locked caller checks outstanding work and revalidates review.
    pub(super) fn publish_obligation(
        &self,
        obligation: OperationObligation,
    ) -> Result<(), SafetyStateError> {
        obligation.validate()?;
        if obligation.rom.is_some() {
            create_child_directory(&self.root, PHASES_DIR)?;
        }
        let stored = StoredObligation::from(obligation);
        let bytes = canonical_json(&stored)?;
        let record_limit = if stored
            .rom
            .as_ref()
            .and_then(RomOperationDescriptor::recovery_evidence)
            .is_some()
        {
            MAX_ROM_OBLIGATION_RECORD_BYTES
        } else {
            MAX_RECORD_BYTES
        };
        if bytes.len() as u64 > record_limit {
            return Err(SafetyStateError::InvalidState(
                "safety-state record exceeds size limit".to_owned(),
            ));
        }
        let path = self.obligation_path(&stored.operation_id);
        let fail_parent_sync = self.take_obligation_sync_failure();
        match write_immutable(&path, &bytes, fail_parent_sync) {
            Ok(()) => Ok(()),
            Err(SafetyStateError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {
                Err(SafetyStateError::InvalidState(
                    "operation identifier already has an obligation".to_owned(),
                ))
            }
            Err(error) => Err(error),
        }
    }

    /// Publishes a settlement receipt without replacing prior evidence.
    pub(super) fn settle_verified(
        &self,
        proof: super::reviewed::VerifiedTerminal,
    ) -> Result<(), SafetyStateError> {
        let (obligation, evidence) = proof.into_record();
        if obligation.rom.is_some() {
            return Err(SafetyStateError::InvalidEvidence(
                "ROM operations require a version 4 receipt".to_owned(),
            ));
        }
        self.write_receipt(&obligation.operation_id, evidence, Some(&obligation))
    }

    pub(super) fn settle_configuration_verified(
        &self,
        proof: super::reviewed::VerifiedConfigurationTerminal,
    ) -> Result<(), SafetyStateError> {
        let (obligation, evidence) = proof.into_record();
        if obligation.rom.is_some()
            || !matches!(&evidence, SettlementEvidence::ConfigurationReadback { .. })
        {
            return Err(SafetyStateError::InvalidEvidence(
                "configuration settlement requires an exact readback proof".to_owned(),
            ));
        }
        self.write_configuration_receipt(&obligation, evidence)
    }

    pub(super) fn configuration_fence_path(
        &self,
        operation_id: &str,
    ) -> Result<PathBuf, SafetyStateError> {
        if !valid_identifier(operation_id) {
            return Err(SafetyStateError::InvalidState(
                "operation identifier is not a safe file name".to_owned(),
            ));
        }
        Ok(self
            .root
            .join(OBLIGATIONS_DIR)
            .join(format!("{operation_id}.configuration-fence.json")))
    }

    pub(super) fn append_rom_phase(
        &self,
        obligation: &OperationObligation,
        phase: RomPhase,
        evidence_digest: String,
    ) -> Result<(), SafetyStateError> {
        obligation.validate()?;
        if obligation.rom.is_none() {
            return Err(SafetyStateError::InvalidEvidence(
                "ROM phase evidence requires a ROM obligation".to_owned(),
            ));
        }
        let stored = read_stored_obligation(&self.obligation_path(&obligation.operation_id))?;
        stored.validate(&obligation.operation_id)?;
        if stored != StoredObligation::from(obligation.clone()) {
            return Err(SafetyStateError::InvalidEvidence(
                "ROM phase evidence does not match its obligation".to_owned(),
            ));
        }
        if self.receipt_path(&obligation.operation_id).exists() {
            return Err(SafetyStateError::AlreadySettled(
                obligation.operation_id.clone(),
            ));
        }
        validate_digest(&evidence_digest, "ROM phase evidence")?;
        create_child_directory(&self.root, PHASES_DIR)?;
        let phase_root = self.root.join(PHASES_DIR);
        create_child_directory(&phase_root, &obligation.operation_id)?;
        let chain = read_phase_chain(&self.root, &obligation.operation_id)?;
        // Reuse a matching observation already recorded during bootstrap reconciliation.
        if phase == RomPhase::RemoteQuiescent
            && chain.last() == Some(RomPhase::RemoteQuiescent)
            && is_bootstrap_quiescence_prefix(&chain.records)
            && chain.records.iter().any(|record| {
                record.phase == RomPhase::RemoteQuiescent
                    && record.evidence_digest.as_str() == evidence_digest.as_str()
            })
        {
            return Ok(());
        }
        if chain.records.len() >= MAX_ROM_PHASES {
            return Err(SafetyStateError::InvalidEvidence(
                "ROM phase limit has been reached".to_owned(),
            ));
        }
        validate_phase_append(&chain.records, phase)?;
        let sequence = u8::try_from(chain.records.len() + 1).map_err(|_| {
            SafetyStateError::InvalidEvidence("ROM phase sequence overflow".to_owned())
        })?;
        let record = StoredPhase {
            version: PHASE_VERSION,
            operation_id: obligation.operation_id.clone(),
            sequence,
            phase,
            previous_digest: chain.records.last().map(StoredPhase::digest).transpose()?,
            evidence_digest,
        };
        record.validate(&obligation.operation_id, sequence)?;
        let path = phase_root
            .join(&obligation.operation_id)
            .join(format!("{sequence:06}.json"));
        write_immutable(&path, &canonical_json(&record)?, false)
    }

    pub(super) fn last_rom_phase(
        &self,
        operation_id: &str,
    ) -> Result<Option<RomPhase>, SafetyStateError> {
        if !valid_operation_id(operation_id) {
            return Err(SafetyStateError::InvalidState(
                "ROM phase lookup identity is malformed".to_owned(),
            ));
        }
        Ok(read_phase_chain(&self.root, operation_id)?.last())
    }
    /// Reports whether the phase history excludes helper and transaction execution.
    pub(super) fn is_bootstrap_quiescence_chain(
        &self,
        operation_id: &str,
    ) -> Result<bool, SafetyStateError> {
        if !valid_operation_id(operation_id) {
            return Err(SafetyStateError::InvalidState(
                "ROM phase lookup identity malformed".to_owned(),
            ));
        }
        let chain = read_phase_chain(&self.root, operation_id)?;
        Ok(is_bootstrap_quiescence_prefix(&chain.records))
    }

    pub(super) fn settle_rom_verified(
        &self,
        proof: super::reviewed::VerifiedRomTerminal,
    ) -> Result<(), SafetyStateError> {
        let (
            obligation,
            evidence,
            remote_artifact_cleanup,
            remote_recovery_artifact_cleanup,
            _remote_recovery_directory,
            writer_lock_disposition,
        ) = proof.into_record();
        self.write_rom_receipt(
            &obligation,
            evidence,
            remote_artifact_cleanup,
            remote_recovery_artifact_cleanup,
            writer_lock_disposition,
        )
    }

    #[cfg(test)]
    pub(super) fn settle(
        &self,
        operation_id: &str,
        evidence: SettlementEvidence,
    ) -> Result<(), SafetyStateError> {
        self.write_receipt(operation_id, evidence, None)
    }

    fn write_receipt(
        &self,
        operation_id: &str,
        evidence: SettlementEvidence,
        expected_obligation: Option<&OperationObligation>,
    ) -> Result<(), SafetyStateError> {
        if !valid_identifier(operation_id) {
            return Err(SafetyStateError::InvalidState(
                "operation identifier is not a safe file name".to_owned(),
            ));
        }
        evidence.validate()?;
        let obligation_path = self.obligation_path(operation_id);
        let obligation = read_stored_obligation(&obligation_path)?;
        obligation.validate(operation_id)?;
        if let Some(expected) = expected_obligation {
            if obligation != StoredObligation::from(expected.clone()) {
                return Err(SafetyStateError::InvalidEvidence(
                    "terminal observation does not bind the admitted operation".to_owned(),
                ));
            }
        }
        if obligation.rom.is_some() {
            return Err(SafetyStateError::InvalidEvidence(
                "ROM operations require a version 4 receipt".to_owned(),
            ));
        }
        let receipt_path = self.receipt_path(operation_id);
        if receipt_path.exists() {
            return Err(SafetyStateError::AlreadySettled(operation_id.to_owned()));
        }
        let receipt = StoredReceipt {
            version: RECEIPT_VERSION,
            operation_id: operation_id.to_owned(),
            obligation_digest: digest_hex(&canonical_json(&obligation)?),
            evidence,
            phase_chain_digest: None,
            remote_artifact_cleanup: None,
            remote_recovery_artifact_cleanup: None,
            remote_writer_lock_disposition: None,
        };
        let bytes = canonical_json(&receipt)?;
        let fail_parent_sync = self.take_receipt_sync_failure();
        write_immutable(&receipt_path, &bytes, fail_parent_sync)
    }

    fn write_configuration_receipt(
        &self,
        expected_obligation: &OperationObligation,
        evidence: SettlementEvidence,
    ) -> Result<(), SafetyStateError> {
        let operation_id = &expected_obligation.operation_id;
        if !valid_identifier(operation_id) {
            return Err(SafetyStateError::InvalidState(
                "operation identifier is not a safe file name".to_owned(),
            ));
        }
        evidence.validate()?;
        let obligation = read_stored_obligation(&self.obligation_path(operation_id))?;
        obligation.validate(operation_id)?;
        if obligation != StoredObligation::from(expected_obligation.clone())
            || obligation.rom.is_some()
        {
            return Err(SafetyStateError::InvalidEvidence(
                "configuration readback does not bind the admitted operation".to_owned(),
            ));
        }
        let receipt_path = self.receipt_path(operation_id);
        if receipt_path.exists() {
            return Err(SafetyStateError::AlreadySettled(operation_id.to_owned()));
        }
        let receipt = StoredReceipt {
            version: CONFIGURATION_RECEIPT_VERSION,
            operation_id: operation_id.to_owned(),
            obligation_digest: digest_hex(&canonical_json(&obligation)?),
            evidence,
            phase_chain_digest: None,
            remote_artifact_cleanup: None,
            remote_recovery_artifact_cleanup: None,
            remote_writer_lock_disposition: None,
        };
        let bytes = canonical_json(&receipt)?;
        let fail_parent_sync = self.take_receipt_sync_failure();
        write_immutable(&receipt_path, &bytes, fail_parent_sync)
    }

    fn write_rom_receipt(
        &self,
        expected_obligation: &OperationObligation,
        evidence: SettlementEvidence,
        remote_artifact_cleanup: RemoteArtifactCleanup,
        remote_recovery_artifact_cleanup: RemoteRecoveryArtifactCleanup,
        remote_writer_lock_disposition: RemoteWriterLockDisposition,
    ) -> Result<(), SafetyStateError> {
        expected_obligation.validate()?;
        if expected_obligation.rom.is_none() {
            return Err(SafetyStateError::InvalidEvidence(
                "version 4 receipt requires a ROM obligation".to_owned(),
            ));
        }
        evidence.validate()?;
        let operation_id = &expected_obligation.operation_id;
        let obligation_path = self.obligation_path(operation_id);
        let obligation = read_stored_obligation(&obligation_path)?;
        obligation.validate(operation_id)?;
        if obligation != StoredObligation::from(expected_obligation.clone()) {
            return Err(SafetyStateError::InvalidEvidence(
                "terminal observation does not bind the admitted ROM operation".to_owned(),
            ));
        }
        let phase_chain = read_phase_chain(&self.root, operation_id)?;
        validate_rom_terminal(&evidence, remote_artifact_cleanup, &phase_chain)?;
        if matches!(evidence, SettlementEvidence::NotDispatched { .. })
            && remote_recovery_artifact_cleanup != RemoteRecoveryArtifactCleanup::NotCreated
        {
            return Err(SafetyStateError::InvalidEvidence(
                "non-dispatched ROM terminal reports recovery artifacts".to_owned(),
            ));
        }
        if !rom_writer_lock_disposition_matches_terminal_evidence(
            &evidence,
            remote_artifact_cleanup,
            remote_writer_lock_disposition,
            &phase_chain,
        ) {
            return Err(SafetyStateError::InvalidEvidence(
                "ROM writer-lock disposition conflicts with its terminal evidence".to_owned(),
            ));
        }
        let receipt_path = self.receipt_path(operation_id);
        if receipt_path.exists() {
            return Err(SafetyStateError::AlreadySettled(operation_id.clone()));
        }
        let receipt = StoredReceipt {
            version: ROM_RECEIPT_VERSION,
            operation_id: operation_id.clone(),
            obligation_digest: digest_hex(&canonical_json(&obligation)?),
            evidence,
            phase_chain_digest: Some(phase_chain.digest),
            remote_artifact_cleanup: Some(remote_artifact_cleanup),
            remote_recovery_artifact_cleanup: Some(remote_recovery_artifact_cleanup),
            remote_writer_lock_disposition: Some(remote_writer_lock_disposition),
        };
        let bytes = canonical_json(&receipt)?;
        let fail_parent_sync = self.take_receipt_sync_failure();
        write_immutable(&receipt_path, &bytes, fail_parent_sync)
    }

    /// Revalidates and synchronizes every visible obligation and receipt on each admission.
    pub(crate) fn ensure_admission_clear(&self) -> Result<(), SafetyStateError> {
        let obligations_path = self.root.join(OBLIGATIONS_DIR);
        let receipts_path = self.root.join(RECEIPTS_DIR);
        require_directory(&obligations_path, "obligations directory")?;
        require_directory(&receipts_path, "receipts directory")?;

        let mut ids = read_record_ids(&obligations_path, true)?;
        ids.sort();
        let configuration_fence_ids = read_configuration_fence_ids(&obligations_path)?;
        if configuration_fence_ids
            .iter()
            .any(|fence_id| !ids.contains(fence_id))
        {
            return Err(SafetyStateError::InvalidState(
                "configuration fence has no matching immutable obligation".to_owned(),
            ));
        }
        let receipt_ids = read_record_ids(&receipts_path, false)?;
        let phase_ids = read_phase_operation_ids(&self.root)?;
        if phase_ids.iter().any(|phase_id| !ids.contains(phase_id)) {
            return Err(SafetyStateError::InvalidState(
                "ROM phase directory has no matching immutable obligation".to_owned(),
            ));
        }
        if receipt_ids
            .iter()
            .any(|receipt_id| !ids.contains(receipt_id))
        {
            return Err(SafetyStateError::InvalidState(
                "receipt has no matching immutable obligation".to_owned(),
            ));
        }
        for id in ids {
            let obligation_path = self.obligation_path(&id);
            let (obligation, obligation_bytes) =
                read_stored_obligation_with_bytes(&obligation_path)?;
            obligation.validate(&id)?;
            sync_record_file(&obligation_path)?;

            let phase_chain = read_phase_chain(&self.root, &id)?;
            if obligation.rom.is_none() && phase_ids.contains(&id) {
                return Err(SafetyStateError::InvalidState(
                    "non-ROM obligation contains ROM phase evidence".to_owned(),
                ));
            }
            if !phase_chain.records.is_empty() && obligation.rom.is_none() {
                return Err(SafetyStateError::InvalidState(
                    "non-ROM obligation contains ROM phase evidence".to_owned(),
                ));
            }

            let receipt_path = self.receipt_path(&id);
            if !receipt_path.exists() {
                return Err(SafetyStateError::UnresolvedOperation(id));
            }
            let (receipt, _) = read_canonical_json_with_bytes::<StoredReceipt>(&receipt_path)?;
            receipt.validate(&obligation, &id, &phase_chain)?;
            if digest_hex(&obligation_bytes) != receipt.obligation_digest {
                return Err(SafetyStateError::InvalidState(
                    "receipt obligation digest changed during validation".to_owned(),
                ));
            }
            sync_record_file(&receipt_path)?;
        }
        sync_directory(&obligations_path)?;
        if !phase_ids.is_empty() {
            sync_directory(&self.root.join(PHASES_DIR))?;
        }
        if !receipt_ids.is_empty() {
            sync_directory(&receipts_path)?;
        }
        Ok(())
    }

    /// Returns one ROM obligation, its immutable phases, and any terminal receipt.
    ///
    /// This inspection reads the durable records without synchronizing, repairing,
    /// settling, or otherwise changing the safety store.
    pub(super) fn inspect_rom_operation(
        &self,
        operation_id: &str,
    ) -> Result<serde_json::Value, SafetyStateError> {
        if !valid_identifier(operation_id) {
            return Err(SafetyStateError::InvalidState(
                "ROM operation identifier is invalid".to_owned(),
            ));
        }
        let obligation = read_stored_obligation(&self.obligation_path(operation_id))?;
        obligation.validate(operation_id)?;
        if obligation.rom.is_none() {
            return Err(SafetyStateError::InvalidState(
                "operation does not contain a ROM obligation".to_owned(),
            ));
        }
        let phase_chain = read_phase_chain(&self.root, operation_id)?;
        let receipt_path = self.receipt_path(operation_id);
        let receipt = match fs::symlink_metadata(&receipt_path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(SafetyStateError::Io(error)),
            Ok(metadata) if !metadata.file_type().is_file() => {
                return Err(SafetyStateError::InvalidState(
                    "ROM receipt is not a regular file".to_owned(),
                ));
            }
            Ok(_) => {
                let receipt: StoredReceipt = read_canonical_json(&receipt_path)?;
                receipt.validate(&obligation, operation_id, &phase_chain)?;
                Some(receipt)
            }
        };
        Ok(serde_json::json!({
            "schemaVersion": 1,
            "operationId": operation_id,
            "status": if receipt.is_some() { "settled" } else { "unresolved" },
            "obligation": obligation,
            "phases": phase_chain.records,
            "receipt": receipt,
        }))
    }

    /// Loads a validated ROM obligation as its domain type for reconciliation.
    /// Returns the ROM obligation after validating its receipt and confirming remote journal reconciliation.
    pub(super) fn settled_remote_journal_rom_obligation(
        &self,
        operation_id: &str,
    ) -> Result<Option<OperationObligation>, SafetyStateError> {
        if !valid_identifier(operation_id) {
            return Err(SafetyStateError::InvalidState(
                "ROM operation identifier invalid".to_owned(),
            ));
        }
        let obligation = read_stored_obligation(&self.obligation_path(operation_id))?;
        obligation.validate(operation_id)?;
        if obligation.rom.is_none() {
            return Err(SafetyStateError::InvalidState(
                "operation does not contain ROM obligation".to_owned(),
            ));
        }
        let phase_chain = read_phase_chain(&self.root, operation_id)?;
        let receipt_path = self.receipt_path(operation_id);
        let receipt = match fs::symlink_metadata(&receipt_path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(SafetyStateError::Io(error)),
            Ok(metadata) if !metadata.file_type().is_file() => {
                return Err(SafetyStateError::InvalidState(
                    "ROM receipt is not a regular file".to_owned(),
                ));
            }
            Ok(_) => read_canonical_json::<StoredReceipt>(&receipt_path)?,
        };
        receipt.validate(&obligation, operation_id, &phase_chain)?;
        match &receipt.evidence {
            SettlementEvidence::RemoteQuiescent {
                source,
                host_cleanup_complete: true,
                ..
            } if source == "remote_journal_reconciliation" => {
                Ok(Some(obligation.operation_obligation()))
            }
            _ => Ok(None),
        }
    }
    pub(super) fn rom_obligation(
        &self,
        operation_id: &str,
    ) -> Result<OperationObligation, SafetyStateError> {
        if !valid_identifier(operation_id) {
            return Err(SafetyStateError::InvalidState(
                "ROM operation identifier invalid".to_owned(),
            ));
        }
        let stored = read_stored_obligation(&self.obligation_path(operation_id))?;
        stored.validate(operation_id)?;
        let obligation = stored.operation_obligation();
        if obligation.rom.is_none() {
            return Err(SafetyStateError::InvalidState(
                "operation does not contain ROM obligation".to_owned(),
            ));
        }
        Ok(obligation)
    }

    #[cfg(test)]
    fn take_obligation_sync_failure(&self) -> bool {
        self.fail_next_obligation_directory_sync
            .swap(false, std::sync::atomic::Ordering::SeqCst)
    }

    #[cfg(not(test))]
    fn take_obligation_sync_failure(&self) -> bool {
        false
    }

    #[cfg(test)]
    fn take_receipt_sync_failure(&self) -> bool {
        self.fail_next_receipt_directory_sync
            .swap(false, std::sync::atomic::Ordering::SeqCst)
    }

    #[cfg(not(test))]
    fn take_receipt_sync_failure(&self) -> bool {
        false
    }

    #[cfg(test)]
    pub(super) fn fail_next_obligation_directory_sync(&self) {
        self.fail_next_obligation_directory_sync
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(super) fn fail_next_receipt_directory_sync(&self) {
        self.fail_next_receipt_directory_sync
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn obligation_path(&self, operation_id: &str) -> PathBuf {
        self.root
            .join(OBLIGATIONS_DIR)
            .join(format!("{operation_id}.json"))
    }

    fn receipt_path(&self, operation_id: &str) -> PathBuf {
        self.root
            .join(RECEIPTS_DIR)
            .join(format!("{operation_id}.json"))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StateFormat {
    version: u8,
}

fn valid_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 96
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// Accepts catalog profile IDs with nonempty dot-separated namespace parts.
fn valid_profile_identifier(value: &str) -> bool {
    value.len() <= 96 && value.split('.').all(valid_identifier)
}

fn validate_phase_transition(
    previous: Option<RomPhase>,
    next: RomPhase,
) -> Result<(), SafetyStateError> {
    let allowed = matches!(
        (previous, next),
        (None, RomPhase::BootstrapStarted)
            | (Some(RomPhase::BootstrapStarted), RomPhase::HelperReady)
            | (Some(RomPhase::BootstrapStarted), RomPhase::RemoteQuiescent)
            | (Some(RomPhase::HelperReady), RomPhase::TransactionStarted)
            | (Some(RomPhase::HelperReady), RomPhase::RemoteQuiescent)
            | (Some(RomPhase::TransactionStarted), RomPhase::PayloadApplied)
            | (
                Some(RomPhase::TransactionStarted),
                RomPhase::RemoteQuiescent
            )
        // Destination verification is recorded from current readback, including in recovery.
        | (
                Some(RomPhase::PayloadApplied),
                RomPhase::DestinationVerified
            )
            | (Some(RomPhase::PayloadApplied), RomPhase::RemoteQuiescent)
            | (
                Some(RomPhase::DestinationVerified),
                RomPhase::RemoteQuiescent
            )
        | (
            Some(RomPhase::RemoteQuiescent),
            RomPhase::RemoteArtifactsRemoved
        )
        | (
            Some(RomPhase::RemoteQuiescent),
            RomPhase::DestinationVerified
        )
        | (
            Some(RomPhase::RemoteArtifactsRemoved),
            RomPhase::DestinationVerified
        )
        | (
            Some(
                RomPhase::BootstrapStarted
                | RomPhase::HelperReady
                | RomPhase::TransactionStarted
            ),
            RomPhase::DestinationVerified
        )
    );
    if allowed {
        Ok(())
    } else {
        Err(SafetyStateError::InvalidEvidence(
            "ROM phase is out of order or follows a terminal phase".to_owned(),
        ))
    }
}
fn is_bootstrap_quiescence_prefix(records: &[StoredPhase]) -> bool {
    records
        .first()
        .is_some_and(|record| record.phase == RomPhase::BootstrapStarted)
        && records
            .iter()
            .skip(1)
            .all(|record| record.phase == RomPhase::RemoteQuiescent)
}
fn validate_phase_append(records: &[StoredPhase], next: RomPhase) -> Result<(), SafetyStateError> {
    let previous = records.last().map(|record| record.phase);
    if previous == Some(RomPhase::RemoteQuiescent) && next == RomPhase::RemoteQuiescent {
        // A bootstrap reconciliation may need a fresh observation after settlement was interrupted.
        if is_bootstrap_quiescence_prefix(records) {
            return Ok(());
        }
        return Err(SafetyStateError::InvalidEvidence(
            "ROM quiescence evidence can only refresh a bootstrap-only phase chain".to_owned(),
        ));
    }
    validate_phase_transition(previous, next)
}

fn validate_rom_terminal(
    evidence: &SettlementEvidence,
    cleanup: RemoteArtifactCleanup,
    chain: &RomPhaseChain,
) -> Result<(), SafetyStateError> {
    match evidence {
        SettlementEvidence::NotDispatched { .. }
            if (chain.records.is_empty()
                || (chain.records.len() == 1
                    && chain.last() == Some(RomPhase::BootstrapStarted)))
                && cleanup == RemoteArtifactCleanup::NotCreated =>
        {
            // An authenticated pre-READY exit retains BootstrapStarted and cannot have later phases.
            Ok(())
        }
        SettlementEvidence::RemoteQuiescent { outcome, .. } => {
            let expected_phase = match cleanup {
                RemoteArtifactCleanup::Pending => RomPhase::RemoteQuiescent,
                RemoteArtifactCleanup::Cleaned => RomPhase::RemoteArtifactsRemoved,
                RemoteArtifactCleanup::NotCreated => RomPhase::RemoteQuiescent,
            };
            if chain.last() != Some(expected_phase) {
                return Err(SafetyStateError::InvalidEvidence(
                    "ROM terminal evidence does not match the last durable phase".to_owned(),
                ));
            }
            if *outcome == SettledOutcome::Applied && !chain.contains(RomPhase::DestinationVerified)
            {
                return Err(SafetyStateError::InvalidEvidence(
                    "applied ROM work lacks independent destination verification".to_owned(),
                ));
            }
            Ok(())
        }
        SettlementEvidence::NotDispatched { .. } => Err(SafetyStateError::InvalidEvidence(
            "pre-dispatch settlement cannot follow a remote ROM phase".to_owned(),
        )),
        SettlementEvidence::ControlledTerminal { .. } => Err(SafetyStateError::InvalidEvidence(
            "controlled test evidence cannot settle ROM work".to_owned(),
        )),
        SettlementEvidence::ConfigurationReadback { .. } => Err(SafetyStateError::InvalidEvidence(
            "configuration readback cannot settle ROM work".to_owned(),
        )),
    }
}

/// Validates the bootstrap settlement exception when no remote writer lock was created.
fn rom_writer_lock_disposition_matches_terminal_evidence(
    evidence: &SettlementEvidence,
    cleanup: RemoteArtifactCleanup,
    disposition: RemoteWriterLockDisposition,
    chain: &RomPhaseChain,
) -> bool {
    match (evidence, disposition) {
        (SettlementEvidence::NotDispatched { .. }, RemoteWriterLockDisposition::NotCreated) => true,
        (
            SettlementEvidence::RemoteQuiescent { .. },
            RemoteWriterLockDisposition::Released | RemoteWriterLockDisposition::Retained,
        ) => true,
        (
            SettlementEvidence::RemoteQuiescent {
                outcome: SettledOutcome::NoChange,
                source,
                evidence_digest,
                host_cleanup_complete: true,
                ..
            },
            RemoteWriterLockDisposition::NotCreated,
        ) => {
            source == "remote_journal_reconciliation"
                && cleanup == RemoteArtifactCleanup::NotCreated
                && chain.records.len() >= 2
                && is_bootstrap_quiescence_prefix(&chain.records)
                && chain.records.iter().skip(1).any(|record| {
                    record.phase == RomPhase::RemoteQuiescent
                        && record.evidence_digest.as_str() == evidence_digest.as_str()
                })
        }
        _ => false,
    }
}

fn read_phase_operation_ids(root: &Path) -> Result<Vec<String>, SafetyStateError> {
    let phases = root.join(PHASES_DIR);
    match fs::symlink_metadata(&phases) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(SafetyStateError::Io(error)),
        Ok(metadata) if !metadata.file_type().is_dir() => {
            return Err(SafetyStateError::InvalidState(
                "ROM phases path is not a directory".to_owned(),
            ));
        }
        Ok(_) => {}
    }
    let mut ids = Vec::new();
    for entry in fs::read_dir(&phases)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(SafetyStateError::InvalidState(
                "ROM phase directory name is not UTF-8".to_owned(),
            ));
        };
        if !valid_identifier(name) || !entry.file_type()?.is_dir() {
            return Err(SafetyStateError::InvalidState(
                "ROM phase entry is not an operation directory".to_owned(),
            ));
        }
        ids.push(name.to_owned());
    }
    ids.sort();
    Ok(ids)
}

fn read_phase_chain(root: &Path, operation_id: &str) -> Result<RomPhaseChain, SafetyStateError> {
    let operation_directory = root.join(PHASES_DIR).join(operation_id);
    match fs::symlink_metadata(&operation_directory) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return RomPhaseChain::empty(),
        Err(error) => return Err(SafetyStateError::Io(error)),
        Ok(metadata) if !metadata.file_type().is_dir() => {
            return Err(SafetyStateError::InvalidState(
                "ROM phase operation path is not a directory".to_owned(),
            ));
        }
        Ok(_) => {}
    }

    let mut files = Vec::new();
    for entry in fs::read_dir(&operation_directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(SafetyStateError::InvalidState(
                "ROM phase filename is not UTF-8".to_owned(),
            ));
        };
        let Some(stem) = name.strip_suffix(".json") else {
            return Err(SafetyStateError::InvalidState(
                "unexpected file in ROM phase directory".to_owned(),
            ));
        };
        if stem.len() != 6
            || !stem.bytes().all(|byte| byte.is_ascii_digit())
            || !entry.file_type()?.is_file()
        {
            return Err(SafetyStateError::InvalidState(
                "ROM phase entry is not a numbered regular record".to_owned(),
            ));
        }
        let sequence = stem.parse::<u8>().map_err(|_| {
            SafetyStateError::InvalidState("ROM phase sequence is invalid".to_owned())
        })?;
        files.push((sequence, entry.path()));
    }
    files.sort_by_key(|(sequence, _)| *sequence);
    if files.len() > MAX_ROM_PHASES {
        return Err(SafetyStateError::InvalidState(
            "ROM phase chain exceeds the record limit".to_owned(),
        ));
    }

    let mut records: Vec<StoredPhase> = Vec::with_capacity(files.len());
    for (index, (sequence, path)) in files.into_iter().enumerate() {
        let expected = u8::try_from(index + 1).map_err(|_| {
            SafetyStateError::InvalidState("ROM phase sequence overflow".to_owned())
        })?;
        if sequence != expected {
            return Err(SafetyStateError::InvalidState(
                "ROM phase chain is missing a record".to_owned(),
            ));
        }
        let (record, _) = read_canonical_json_with_bytes::<StoredPhase>(&path)?;
        record.validate(operation_id, sequence)?;
        let expected_previous = records.last().map(StoredPhase::digest).transpose()?;
        if record.previous_digest != expected_previous {
            return Err(SafetyStateError::InvalidState(
                "ROM phase chain digest does not link to its predecessor".to_owned(),
            ));
        }
        validate_phase_append(&records, record.phase).map_err(|_| {
            SafetyStateError::InvalidState("ROM phase chain is out of order".to_owned())
        })?;
        sync_record_file(&path)?;
        records.push(record);
    }
    sync_directory(&operation_directory)?;
    RomPhaseChain::from_records(records)
}

fn validate_digest(value: &str, label: &str) -> Result<(), SafetyStateError> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(SafetyStateError::InvalidState(format!(
            "{label} digest is not canonical SHA-256 hex"
        )));
    }
    Ok(())
}

fn digest_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn canonical_json<T: Serialize>(value: &T) -> Result<Vec<u8>, SafetyStateError> {
    serde_json::to_vec(value).map_err(|error| {
        SafetyStateError::InvalidState(format!("record serialization failed: {error}"))
    })
}

fn read_canonical_json<T: for<'de> Deserialize<'de> + Serialize>(
    path: &Path,
) -> Result<T, SafetyStateError> {
    read_canonical_json_with_bytes(path).map(|(value, _)| value)
}

fn read_canonical_json_with_bytes<T: for<'de> Deserialize<'de> + Serialize>(
    path: &Path,
) -> Result<(T, Vec<u8>), SafetyStateError> {
    read_canonical_json_with_bytes_limit(path, MAX_RECORD_BYTES)
}

fn read_canonical_json_with_bytes_limit<T: for<'de> Deserialize<'de> + Serialize>(
    path: &Path,
    maximum_bytes: u64,
) -> Result<(T, Vec<u8>), SafetyStateError> {
    require_regular_file(path, "safety-state record")?;
    let mut file = File::open(path)?;
    let metadata = file.metadata()?;
    if metadata.len() > maximum_bytes {
        return Err(SafetyStateError::InvalidState(
            "safety-state record exceeds the size limit".to_owned(),
        ));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.read_to_end(&mut bytes)?;
    let value: T = serde_json::from_slice(&bytes).map_err(|error| {
        SafetyStateError::InvalidState(format!("safety-state record is invalid: {error}"))
    })?;
    if canonical_json(&value)? != bytes {
        return Err(SafetyStateError::InvalidState(
            "safety-state record is not in canonical form".to_owned(),
        ));
    }
    Ok((value, bytes))
}

fn read_stored_obligation(path: &Path) -> Result<StoredObligation, SafetyStateError> {
    read_stored_obligation_with_bytes(path).map(|(obligation, _)| obligation)
}

fn read_stored_obligation_with_bytes(
    path: &Path,
) -> Result<(StoredObligation, Vec<u8>), SafetyStateError> {
    require_regular_file(path, "safety-state obligation")?;
    let file_bytes = fs::metadata(path)?.len();
    let (obligation, bytes) = match read_canonical_json_with_bytes_limit::<StoredObligation>(
        path,
        MAX_ROM_OBLIGATION_RECORD_BYTES,
    ) {
        Ok(record) => record,
        Err(_) if file_bytes > MAX_RECORD_BYTES => {
            return Err(SafetyStateError::InvalidState(
                "safety-state record exceeds the size limit".to_owned(),
            ));
        }
        Err(error) => return Err(error),
    };
    let has_recovery_evidence = obligation
        .rom
        .as_ref()
        .and_then(RomOperationDescriptor::recovery_evidence)
        .is_some();
    if file_bytes > MAX_RECORD_BYTES && !has_recovery_evidence {
        return Err(SafetyStateError::InvalidState(
            "safety-state record exceeds the size limit".to_owned(),
        ));
    }
    Ok((obligation, bytes))
}

fn read_record_ids(
    directory: &Path,
    allow_configuration_fence_sidecars: bool,
) -> Result<Vec<String>, SafetyStateError> {
    let mut ids = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(SafetyStateError::InvalidState(
                "safety-state filename is not UTF-8".to_owned(),
            ));
        };
        if let Some(id) = name.strip_suffix(CONFIGURATION_FENCE_SUFFIX) {
            if !allow_configuration_fence_sidecars {
                return Err(SafetyStateError::InvalidState(
                    "unexpected file in receipts directory".to_owned(),
                ));
            }
            if !valid_identifier(id) || !entry.file_type()?.is_file() {
                return Err(SafetyStateError::InvalidState(
                    "configuration fence entry is not a regular record file".to_owned(),
                ));
            }
            continue;
        }
        let Some(id) = name.strip_suffix(".json") else {
            return Err(SafetyStateError::InvalidState(
                "unexpected file in obligations directory".to_owned(),
            ));
        };
        if !valid_identifier(id) || !entry.file_type()?.is_file() {
            return Err(SafetyStateError::InvalidState(
                "obligation entry is not a regular record file".to_owned(),
            ));
        }
        ids.push(id.to_owned());
    }
    Ok(ids)
}

fn read_configuration_fence_ids(directory: &Path) -> Result<Vec<String>, SafetyStateError> {
    let mut ids = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(SafetyStateError::InvalidState(
                "safety-state filename is not UTF-8".to_owned(),
            ));
        };
        let Some(id) = name.strip_suffix(CONFIGURATION_FENCE_SUFFIX) else {
            continue;
        };
        if !valid_identifier(id) || !entry.file_type()?.is_file() {
            return Err(SafetyStateError::InvalidState(
                "configuration fence entry is not a regular record file".to_owned(),
            ));
        }
        let record = crate::operation_fence::read(&entry.path()).map_err(|error| {
            SafetyStateError::InvalidState(format!("configuration fence is invalid: {error}"))
        })?;
        if record.operation_id != id {
            return Err(SafetyStateError::InvalidState(
                "configuration fence identity does not match its filename".to_owned(),
            ));
        }
        ids.push(id.to_owned());
    }
    Ok(ids)
}

fn write_immutable(
    path: &Path,
    bytes: &[u8],
    fail_parent_sync: bool,
) -> Result<(), SafetyStateError> {
    let parent = path.parent().ok_or_else(|| {
        SafetyStateError::InvalidState("safety-state record has no parent".to_owned())
    })?;
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    if fail_parent_sync {
        return Err(SafetyStateError::Io(io::Error::other(
            "injected directory synchronization failure",
        )));
    }
    sync_directory(parent)?;
    Ok(())
}

fn create_child_directory(parent: &Path, name: &str) -> Result<(), SafetyStateError> {
    let path = parent.join(name);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_dir() => Ok(()),
        Ok(_) => Err(SafetyStateError::InvalidState(format!(
            "{} is not a directory",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(&path)?;
            sync_directory(parent)?;
            Ok(())
        }
        Err(error) => Err(SafetyStateError::Io(error)),
    }
}

fn create_directory_tree_durably(path: &Path) -> Result<(), SafetyStateError> {
    if path.exists() {
        return require_directory(path, "safety-state directory");
    }
    let mut missing = Vec::new();
    let mut cursor = path;
    while !cursor.exists() {
        missing.push(cursor.to_path_buf());
        cursor = cursor.parent().ok_or_else(|| {
            SafetyStateError::InvalidState("safety-state path has no existing ancestor".to_owned())
        })?;
    }
    require_directory(cursor, "safety-state parent")?;
    for directory in missing.iter().rev() {
        fs::create_dir(directory)?;
        sync_directory(directory.parent().expect("new directory has a parent"))?;
    }
    Ok(())
}

fn require_directory(path: &Path, label: &str) -> Result<(), SafetyStateError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() => Ok(()),
        Ok(_) => Err(SafetyStateError::InvalidState(format!(
            "{label} is not a directory"
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(
            SafetyStateError::InvalidState(format!("{label} is missing")),
        ),
        Err(error) => Err(SafetyStateError::Io(error)),
    }
}

fn require_regular_file(path: &Path, label: &str) -> Result<(), SafetyStateError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(()),
        Ok(_) => Err(SafetyStateError::InvalidState(format!(
            "{label} is not a regular file"
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(
            SafetyStateError::InvalidState(format!("{label} is missing")),
        ),
        Err(error) => Err(SafetyStateError::Io(error)),
    }
}

fn sync_record_file(path: &Path) -> io::Result<()> {
    // Windows requires write access to flush a file handle, even if no bytes change.
    OpenOptions::new()
        .read(true)
        .write(cfg!(windows))
        .open(path)?
        .sync_all()
}

fn sync_directory(path: &Path) -> Result<(), SafetyStateError> {
    #[cfg(unix)]
    {
        File::open(path)?.sync_all()?;
        Ok(())
    }
    #[cfg(windows)]
    {
        sync_windows_directory(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(SafetyStateError::Io(io::Error::new(
            io::ErrorKind::Unsupported,
            "directory synchronization is not implemented for this platform",
        )))
    }
}

#[cfg(windows)]
fn sync_windows_directory(path: &Path) -> Result<(), SafetyStateError> {
    super::platform_sync::sync_windows_directory(
        path,
        super::platform_sync::DirectoryFlushMode::WriteThrough,
    )
    .map_err(SafetyStateError::Io)
}

#[cfg(test)]
mod tests {
    use super::{valid_identifier, valid_profile_identifier, RomOperationDescriptor, RomPhase};

    fn test_source_root() -> String {
        std::env::temp_dir()
            .join("EmuChef-reviewed-source")
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn reconciliation_identity_uses_stable_device_identity_not_transport_authority() {
        let stored = RomOperationDescriptor::new(
            "add",
            "ayaneo.pocket_s_mini",
            test_source_root(),
            "a".repeat(64),
            "/storage/EmuChef",
            "b".repeat(64),
            "c".repeat(64),
            17,
        )
        .expect("stored ROM descriptor");
        let observed = RomOperationDescriptor::new(
            "add",
            "ayaneo.pocket_s_mini",
            test_source_root(),
            "a".repeat(64),
            "/storage/EmuChef",
            "d".repeat(64),
            "c".repeat(64),
            23,
        )
        .expect("observed ROM descriptor");

        assert!(stored.matches_reconciliation_identity(&observed));

        let different_device = RomOperationDescriptor::new(
            "add",
            "ayaneo.pocket_s_mini",
            test_source_root(),
            "a".repeat(64),
            "/storage/EmuChef",
            "e".repeat(64),
            "f".repeat(64),
            23,
        )
        .expect("different device descriptor");
        assert!(!stored.matches_reconciliation_identity(&different_device));
    }

    #[test]
    fn recovery_evidence_limit_is_inclusive_and_legacy_descriptors_remain_readable() {
        let descriptor = RomOperationDescriptor::new(
            "add",
            "ayaneo.pocket_s_mini",
            test_source_root(),
            "a".repeat(64),
            "/storage/EmuChef",
            "b".repeat(64),
            "c".repeat(64),
            17,
        )
        .expect("create a valid ROM operation descriptor");

        assert!(super::rom_recovery_evidence_fits(
            super::MAX_ROM_RECOVERY_EVIDENCE_BYTES
        ));
        assert!(!super::rom_recovery_evidence_fits(
            super::MAX_ROM_RECOVERY_EVIDENCE_BYTES + 1
        ));

        let mut legacy_value =
            serde_json::to_value(descriptor).expect("serialize a ROM operation descriptor");
        legacy_value
            .as_object_mut()
            .expect("descriptor serializes as an object")
            .remove("recoveryEvidence");
        let restored: RomOperationDescriptor = serde_json::from_value(legacy_value)
            .expect("read a descriptor written before recovery evidence was added");
        assert!(restored.recovery_evidence().is_none());
    }

    #[test]
    fn recovery_snapshot_matching_rejects_unsafe_operation_ids() {
        let descriptor = RomOperationDescriptor::new(
            "add",
            "ayaneo.pocket_s_mini",
            test_source_root(),
            "a".repeat(64),
            "/storage/EmuChef",
            "b".repeat(64),
            "c".repeat(64),
            17,
        )
        .expect("create a valid ROM operation descriptor");

        assert!(!descriptor.matches_recovery_snapshot(
            "../rom-operation-17",
            "add",
            "ayaneo.pocket_s_mini",
            &test_source_root(),
            &"a".repeat(64),
            "/storage/EmuChef",
            &"b".repeat(64),
            &"c".repeat(64),
            17,
        ));
    }

    #[test]
    fn profile_ids_allow_catalog_namespaces_without_loosening_other_identifiers() {
        assert!(valid_profile_identifier("ayaneo.pocket_s_mini"));
        assert!(!valid_profile_identifier(".pocket_s_mini"));
        assert!(!valid_profile_identifier("ayaneo..pocket_s_mini"));
        assert!(!valid_profile_identifier("../pocket_s_mini"));
        assert!(!valid_identifier("rom.operation"));
        assert!(valid_identifier("rom-operation"));
    }

    #[test]
    fn reconciliation_can_record_destination_verification_from_durable_phases() {
        assert!(super::validate_phase_transition(None, RomPhase::DestinationVerified).is_err());
        assert!(super::validate_phase_transition(
            Some(RomPhase::BootstrapStarted),
            RomPhase::DestinationVerified,
        )
        .is_ok());
        assert!(super::validate_phase_transition(
            Some(RomPhase::HelperReady),
            RomPhase::DestinationVerified,
        )
        .is_ok());
        assert!(super::validate_phase_transition(
            Some(RomPhase::TransactionStarted),
            RomPhase::DestinationVerified,
        )
        .is_ok());
        assert!(super::validate_phase_transition(
            Some(RomPhase::PayloadApplied),
            RomPhase::DestinationVerified,
        )
        .is_ok());
        assert!(super::validate_phase_transition(
            Some(RomPhase::RemoteQuiescent),
            RomPhase::DestinationVerified,
        )
        .is_ok());
        assert!(super::validate_phase_transition(
            Some(RomPhase::RemoteArtifactsRemoved),
            RomPhase::DestinationVerified,
        )
        .is_ok());
        assert!(super::validate_phase_transition(
            Some(RomPhase::DestinationVerified),
            RomPhase::RemoteQuiescent,
        )
        .is_ok());
    }
}
