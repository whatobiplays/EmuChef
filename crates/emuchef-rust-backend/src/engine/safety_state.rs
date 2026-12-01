use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const FORMAT_VERSION: u8 = 1;
const RECEIPT_VERSION: u8 = 2;
const MAX_RECORD_BYTES: u64 = 64 * 1024;
const FORMAT_FILE: &str = "state-format.json";
const OBLIGATIONS_DIR: &str = "obligations";
const RECEIPTS_DIR: &str = "receipts";
const ALLOWED_QUIESCENCE_SOURCES: [&str; 2] = ["helper_terminal_ack", "transport_quiescence_ack"];

/// An immutable record published before a device mutation is dispatched.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
/// Durable identity for the reviewed inputs and target of a mutation.
pub struct OperationObligation {
    operation_id: String,
    reviewed_input_digest: String,
    target_identity_digest: String,
}

impl OperationObligation {
    /// Validates and creates an obligation record before any mutation is dispatched.
    pub fn new(
        operation_id: impl Into<String>,
        reviewed_input_digest: impl Into<String>,
        target_identity_digest: impl Into<String>,
    ) -> Result<Self, SafetyStateError> {
        let obligation = Self {
            operation_id: operation_id.into(),
            reviewed_input_digest: reviewed_input_digest.into(),
            target_identity_digest: target_identity_digest.into(),
        };
        obligation.validate()?;
        Ok(obligation)
    }

    fn validate(&self) -> Result<(), SafetyStateError> {
        if !valid_identifier(&self.operation_id) {
            return Err(SafetyStateError::InvalidState(
                "operation identifier is not a safe file name".to_owned(),
            ));
        }
        validate_digest(&self.reviewed_input_digest, "reviewed input")?;
        validate_digest(&self.target_identity_digest, "target identity")?;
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
}

impl From<OperationObligation> for StoredObligation {
    fn from(obligation: OperationObligation) -> Self {
        Self {
            version: FORMAT_VERSION,
            operation_id: obligation.operation_id,
            reviewed_input_digest: obligation.reviewed_input_digest,
            target_identity_digest: obligation.target_identity_digest,
        }
    }
}

impl StoredObligation {
    fn validate(&self, file_id: &str) -> Result<(), SafetyStateError> {
        if self.version != FORMAT_VERSION || self.operation_id != file_id {
            return Err(SafetyStateError::InvalidState(
                "obligation version or file identity does not match".to_owned(),
            ));
        }
        OperationObligation {
            operation_id: self.operation_id.clone(),
            reviewed_input_digest: self.reviewed_input_digest.clone(),
            target_identity_digest: self.target_identity_digest.clone(),
        }
        .validate()
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredReceipt {
    version: u8,
    operation_id: String,
    obligation_digest: String,
    evidence: SettlementEvidence,
}

impl StoredReceipt {
    fn validate(
        &self,
        obligation: &StoredObligation,
        file_id: &str,
    ) -> Result<(), SafetyStateError> {
        if self.version != RECEIPT_VERSION || self.operation_id != file_id {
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
        self.evidence.validate()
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
        let stored = StoredObligation::from(obligation);
        let bytes = canonical_json(&stored)?;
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
        self.write_receipt(&obligation.operation_id, evidence, Some(&obligation))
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
        let obligation: StoredObligation = read_canonical_json(&obligation_path)?;
        obligation.validate(operation_id)?;
        if let Some(expected) = expected_obligation {
            if obligation != StoredObligation::from(expected.clone()) {
                return Err(SafetyStateError::InvalidEvidence(
                    "terminal observation does not bind the admitted operation".to_owned(),
                ));
            }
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

        let mut ids = read_record_ids(&obligations_path)?;
        ids.sort();
        let receipt_ids = read_record_ids(&receipts_path)?;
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
                read_canonical_json_with_bytes::<StoredObligation>(&obligation_path)?;
            obligation.validate(&id)?;
            sync_record_file(&obligation_path)?;

            let receipt_path = self.receipt_path(&id);
            if !receipt_path.exists() {
                return Err(SafetyStateError::UnresolvedOperation(id));
            }
            let (receipt, _) = read_canonical_json_with_bytes::<StoredReceipt>(&receipt_path)?;
            receipt.validate(&obligation, &id)?;
            if digest_hex(&obligation_bytes) != receipt.obligation_digest {
                return Err(SafetyStateError::InvalidState(
                    "receipt obligation digest changed during validation".to_owned(),
                ));
            }
            sync_record_file(&receipt_path)?;
        }
        sync_directory(&obligations_path)?;
        if !receipt_ids.is_empty() {
            sync_directory(&receipts_path)?;
        }
        Ok(())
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
    require_regular_file(path, "safety-state record")?;
    let mut file = File::open(path)?;
    let metadata = file.metadata()?;
    if metadata.len() > MAX_RECORD_BYTES {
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

fn read_record_ids(directory: &Path) -> Result<Vec<String>, SafetyStateError> {
    let mut ids = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(SafetyStateError::InvalidState(
                "safety-state filename is not UTF-8".to_owned(),
            ));
        };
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
        return Err(SafetyStateError::Io(io::Error::new(
            io::ErrorKind::Other,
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
