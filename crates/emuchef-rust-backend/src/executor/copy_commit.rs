//! Reviewed copy operations for a single selected directory boundary.
//!
//! A commit request binds one host source tree to one selected destination
//! identity. Adapter implementations validate the captured manifests before
//! mutation and report the resulting tree and explicit deletions.

use std::collections::{BTreeMap, HashMap, HashSet};
#[cfg(unix)]
use std::ffi::CString;
use std::fmt;
use std::fs::{self, File};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::owned_process::ProcessCleanup;
use crate::storage_targets::{
    SetupDestinationPrecondition, SetupLocationMutationLease, StorageTargetBinding,
};

mod ordered;
#[cfg(test)]
#[path = "copy_commit_source_tests.rs"]
mod source_tests;
#[cfg(all(test, windows))]
#[path = "copy_commit_windows_tests.rs"]
mod windows_tests;
#[cfg(test)]
pub(super) use ordered::ordered_runtime_destination_state;
pub(super) use ordered::{
    current_copy_destination_manifest, prepare_ordered_copy_projections,
    reviewed_destination_manifest_for_execution, validate_ordered_copy_commit_result,
    validate_ordered_copy_snapshot_links, validate_ordered_writer_preconditions,
};

/// One copy policy with semantics defined for a selected directory tree.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CopyCommitOperation {
    AddUpdate,
    Replace,
    Mirror,
}

#[cfg(test)]
mod setup_location_lease_tests {
    use std::sync::Arc;

    use crate::storage_targets::{SetupLocationExecutionLease, SetupLocationMutationLease};

    fn lease() -> Arc<SetupLocationMutationLease> {
        Arc::new(SetupLocationMutationLease::new(
            SetupLocationExecutionLease {
                attempt_sequence: 1,
                device_handle: "device-1".to_string(),
                session_epoch: 4,
                runtime_generation: 7,
                plan_id: "plan-1".to_string(),
                plan_digest: "a".repeat(64),
            },
        ))
    }

    #[test]
    fn revoked_setup_location_lease_denies_new_mutation_permits() {
        let lease = lease();
        let mut permit = lease.acquire().expect("current session may mutate");

        lease.revoke().unwrap();

        assert!(lease.acquire().is_err());
        permit.confirm_terminal();
        drop(permit);
        lease
            .wait_for_idle()
            .expect("revocation drains prior mutation");
    }

    #[test]
    fn revocation_waiter_finishes_after_the_active_mutation_releases_its_permit() {
        let lease = lease();
        let mut permit = lease.acquire().expect("current session may mutate");
        lease.revoke().expect("revocation closes the mutation gate");
        let waiter_lease = Arc::clone(&lease);
        let waiter = std::thread::spawn(move || waiter_lease.wait_for_idle());

        permit.confirm_terminal();
        drop(permit);

        waiter
            .join()
            .expect("revocation waiter should not panic")
            .expect("revocation should finish after active mutation");
        assert!(lease.acquire().is_err());
    }
}

impl CopyCommitOperation {
    /// Maps the legacy recipe values only where their directory semantics are
    /// equivalent to the reviewed operation.
    pub fn from_legacy_directory_policy(policy: &str) -> Result<Self, CopyCommitError> {
        match policy {
            "merge" => Ok(Self::AddUpdate),
            "replace" => Ok(Self::Replace),
            "sync" => Ok(Self::Mirror),
            other => Err(CopyCommitError::Rejected(format!(
                "unsupported directory copy policy {other:?}"
            ))),
        }
    }
}

/// An entry in a deterministic source or destination tree manifest.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyManifestEntry {
    pub relative_path: String,
    pub kind: CopyEntryKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Stable filesystem identity used to recheck each destination entry at mutation time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_identity: Option<String>,
}

/// Supported filesystem object kinds for a selected copy tree.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CopyEntryKind {
    Directory,
    File,
}

/// Identifies whether a reviewed destination is app-private or shared device storage.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CopyCommitDestinationKind {
    #[default]
    AppTarget,
    SharedDevicePath,
    /// A trusted, volume-bound Setup Location selected by typed Recipe input.
    SetupLocation,
}

/// Immutable intent captured before a selected-tree mutation begins.
#[derive(Clone, Debug)]
pub struct CopyCommitRequest {
    pub operation: CopyCommitOperation,
    pub destination_kind: CopyCommitDestinationKind,
    pub source_root: PathBuf,
    pub destination_identity: String,
    pub fake_device_root: PathBuf,
    pub selected_root: PathBuf,
    pub source_manifest: Vec<CopyManifestEntry>,
    pub destination_manifest: Vec<CopyManifestEntry>,
    pub reviewed_deletion_set: Vec<String>,
    /// Device-side canonical path and parent/selected-directory identity
    /// captured before staging. Fake requests use the host filesystem binding.
    pub destination_binding: Option<String>,
    /// Trusted volume binding for a typed Setup Location destination.
    pub setup_location_binding: Option<StorageTargetBinding>,
    /// Reviewed confinement and directory-creation precondition.
    pub setup_destination_precondition: Option<SetupDestinationPrecondition>,
    /// Runtime-only gate supplied by Tauri for each real destination mutation.
    pub(crate) setup_location_lease: Option<Arc<SetupLocationMutationLease>>,
}

impl CopyCommitRequest {
    /// Captures the source and destination identities and the exact deletion
    /// set disclosed for this operation before the adapter mutates anything.
    pub fn reviewed_directory(
        source_root: &Path,
        fake_device_root: &Path,
        destination_identity: &str,
        operation: CopyCommitOperation,
    ) -> Result<Self, CopyCommitError> {
        let source_metadata = fs::symlink_metadata(source_root)
            .map_err(|error| CopyCommitError::Rejected(format!("inspect source: {error}")))?;
        if metadata_is_link_or_reparse(&source_metadata) || !source_metadata.is_dir() {
            return Err(CopyCommitError::Rejected(
                "copy source must be a non-symlink directory".to_string(),
            ));
        }
        let source_root = fs::canonicalize(source_root)
            .map_err(|error| CopyCommitError::Rejected(format!("resolve source: {error}")))?;
        let fake_root_metadata = fs::symlink_metadata(fake_device_root)
            .map_err(|error| CopyCommitError::Rejected(format!("inspect fake root: {error}")))?;
        if metadata_is_link_or_reparse(&fake_root_metadata) || !fake_root_metadata.is_dir() {
            return Err(CopyCommitError::Rejected(
                "fake device root must be a non-symlink directory".to_string(),
            ));
        }
        let fake_device_root = fs::canonicalize(fake_device_root)
            .map_err(|error| CopyCommitError::Rejected(format!("resolve fake root: {error}")))?;
        let selected_root = selected_path(&fake_device_root, destination_identity)?;
        validate_path_binding(&fake_device_root, &selected_root)?;

        let source_manifest = scan_tree(&source_root)?;
        let destination_manifest = scan_tree(&selected_root)?;
        let reviewed_deletion_set =
            reviewed_deletions(operation, &source_manifest, &destination_manifest)?;

        Ok(Self {
            operation,
            destination_kind: CopyCommitDestinationKind::AppTarget,
            source_root,
            destination_identity: destination_identity.to_string(),
            fake_device_root,
            selected_root,
            source_manifest,
            destination_manifest,
            reviewed_deletion_set,
            destination_binding: None,
            setup_location_binding: None,
            setup_destination_precondition: None,
            setup_location_lease: None,
        })
    }

    /// Captures a shared-device destination without changing its reviewed spelling.
    pub fn reviewed_shared_directory(
        source_root: &Path,
        fake_device_root: &Path,
        destination_identity: &str,
        operation: CopyCommitOperation,
    ) -> Result<Self, CopyCommitError> {
        let mut request = Self::reviewed_directory(
            source_root,
            fake_device_root,
            destination_identity,
            operation,
        )?;
        request.destination_kind = CopyCommitDestinationKind::SharedDevicePath;
        Ok(request)
    }

    /// Binds a real-device request to the destination manifest and path
    /// identity observed by the adapter before payload staging begins.
    pub fn reviewed_android_directory(
        source_root: &Path,
        fake_device_root: &Path,
        destination_identity: &str,
        operation: CopyCommitOperation,
        destination_manifest: Vec<CopyManifestEntry>,
        destination_binding: String,
    ) -> Result<Self, CopyCommitError> {
        let mut request = Self::reviewed_directory(
            source_root,
            fake_device_root,
            destination_identity,
            operation,
        )?;
        validate_manifest(&destination_manifest)?;
        request.destination_manifest = destination_manifest;
        request
            .destination_manifest
            .sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
        request.reviewed_deletion_set = reviewed_deletions(
            request.operation,
            &request.source_manifest,
            &request.destination_manifest,
        )?;
        request.destination_binding = Some(destination_binding);
        Ok(request)
    }

    /// Captures a shared Android destination while retaining the authored path identity.
    pub fn reviewed_android_shared_directory(
        source_root: &Path,
        fake_device_root: &Path,
        destination_identity: &str,
        operation: CopyCommitOperation,
        destination_manifest: Vec<CopyManifestEntry>,
        destination_binding: String,
    ) -> Result<Self, CopyCommitError> {
        let mut request = Self::reviewed_android_directory(
            source_root,
            fake_device_root,
            destination_identity,
            operation,
            destination_manifest,
            destination_binding,
        )?;
        request.destination_kind = CopyCommitDestinationKind::SharedDevicePath;
        Ok(request)
    }

    /// Captures a Setup Location directory using its trusted volume binding
    /// and the exact destination state observed before review.
    pub(crate) fn reviewed_setup_directory(
        source_root: &Path,
        fake_device_root: &Path,
        binding: StorageTargetBinding,
        precondition: SetupDestinationPrecondition,
        operation: CopyCommitOperation,
        destination_manifest: Vec<CopyManifestEntry>,
    ) -> Result<Self, CopyCommitError> {
        binding.validate().map_err(CopyCommitError::Rejected)?;
        let source_metadata = fs::symlink_metadata(source_root)
            .map_err(|error| CopyCommitError::Rejected(format!("inspect source: {error}")))?;
        if metadata_is_link_or_reparse(&source_metadata) || !source_metadata.is_dir() {
            return Err(CopyCommitError::Rejected(
                "copy source must be a non-symlink directory".to_string(),
            ));
        }
        let source_root = fs::canonicalize(source_root)
            .map_err(|error| CopyCommitError::Rejected(format!("resolve source: {error}")))?;
        let fake_root_metadata = fs::symlink_metadata(fake_device_root)
            .map_err(|error| CopyCommitError::Rejected(format!("inspect fake root: {error}")))?;
        if metadata_is_link_or_reparse(&fake_root_metadata) || !fake_root_metadata.is_dir() {
            return Err(CopyCommitError::Rejected(
                "fake device root must be a non-symlink directory".to_string(),
            ));
        }
        let fake_device_root = fs::canonicalize(fake_device_root)
            .map_err(|error| CopyCommitError::Rejected(format!("resolve fake root: {error}")))?;
        let destination_identity = binding
            .destination_path()
            .map_err(CopyCommitError::Rejected)?;
        let selected_root = selected_path(&fake_device_root, &destination_identity)?;
        let source_manifest = scan_tree(&source_root)?;
        validate_manifest(&destination_manifest)?;
        let mut destination_manifest = destination_manifest;
        destination_manifest.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
        let reviewed_deletion_set =
            reviewed_deletions(operation, &source_manifest, &destination_manifest)?;

        Ok(Self {
            operation,
            destination_kind: CopyCommitDestinationKind::SetupLocation,
            source_root,
            destination_identity,
            fake_device_root,
            selected_root,
            source_manifest,
            destination_manifest,
            reviewed_deletion_set,
            destination_binding: None,
            setup_location_binding: Some(binding),
            setup_destination_precondition: Some(precondition),
            setup_location_lease: None,
        })
    }

    /// Builds a sandbox-only Setup Location request for dry-run and fake
    /// executor tests. The simulated volume root stays beneath `fake_root`.
    pub(crate) fn reviewed_fake_setup_directory(
        source_root: &Path,
        fake_root: &Path,
        binding: StorageTargetBinding,
        operation: CopyCommitOperation,
    ) -> Result<Self, CopyCommitError> {
        binding.validate().map_err(CopyCommitError::Rejected)?;
        let fake_root_metadata = fs::symlink_metadata(fake_root)
            .map_err(|error| CopyCommitError::Rejected(format!("inspect fake root: {error}")))?;
        if fake_root_metadata.file_type().is_symlink() || !fake_root_metadata.is_dir() {
            return Err(CopyCommitError::Rejected(
                "fake device root must be a non-symlink directory".to_string(),
            ));
        }
        let fake_root = fs::canonicalize(fake_root)
            .map_err(|error| CopyCommitError::Rejected(format!("resolve fake root: {error}")))?;
        let mount_root = selected_path(&fake_root, &binding.mount_root)?;
        ensure_fake_directory_under_root(&fake_root, &mount_root)?;
        let destination_identity = binding
            .destination_path()
            .map_err(CopyCommitError::Rejected)?;
        let selected_root = selected_path(&fake_root, &destination_identity)?;
        let canonical_root = fs::canonicalize(&mount_root).map_err(|error| {
            CopyCommitError::Rejected(format!("resolve fake volume root: {error}"))
        })?;
        let canonical_scope = fake_setup_device_scope(&fake_root, &canonical_root, &binding)?;
        let mut fake_path = mount_root.clone();
        let mut existing_anchor_path = mount_root.to_string_lossy().into_owned();
        let mut existing_anchor_binding = fake_setup_path_binding(&mount_root)?;
        let mut missing_components = Vec::new();
        let mut found_missing = false;
        for component in binding.relative_path.split('/') {
            fake_path.push(component);
            match fs::symlink_metadata(&fake_path) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(CopyCommitError::Rejected(
                        "fake Setup Location destination contains a symbolic link".to_string(),
                    ));
                }
                Ok(metadata) if found_missing || !metadata.is_dir() => {
                    return Err(CopyCommitError::Rejected(
                        "fake Setup Location destination is not a continuous directory path"
                            .to_string(),
                    ));
                }
                Ok(_) => {
                    existing_anchor_path = fake_path.to_string_lossy().into_owned();
                    existing_anchor_binding = fake_setup_path_binding(&fake_path)?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    found_missing = true;
                    missing_components.push(component.to_string());
                }
                Err(error) => {
                    return Err(CopyCommitError::Rejected(format!(
                        "inspect fake Setup Location destination: {error}"
                    )));
                }
            }
        }
        let precondition = SetupDestinationPrecondition {
            canonical_scope,
            existing_anchor_path,
            existing_anchor_binding,
            missing_components,
        };
        let destination_manifest = if precondition.missing_components.is_empty() {
            scan_tree(&selected_root)?
        } else {
            Vec::new()
        };
        Self::reviewed_setup_directory(
            source_root,
            &fake_root,
            binding,
            precondition,
            operation,
            destination_manifest,
        )
    }
}

/// Copy state captured before review and reused unchanged during execution.
///
/// The snapshot binds the source tree and selected destination to one copy
/// operation. Its manifests, digests, destination binding, and deletion list
/// are part of the serialized execution plan so the reviewed intent can be
/// compared with the state observed immediately before mutation.
#[derive(Clone, Debug, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionCopyCommitSnapshot {
    /// Execution step whose App Target copy is covered by this snapshot.
    pub(crate) step_id: String,
    /// Add/update, replace, or mirror semantics selected for the copy.
    pub(crate) operation: CopyCommitOperation,
    /// Destination class whose adapter authority was reviewed.
    #[serde(default)]
    pub(crate) destination_kind: CopyCommitDestinationKind,
    /// The source path supplied by the planned host input.
    pub(crate) source_path: PathBuf,
    /// The canonical source root scanned while preparing the review.
    pub(crate) source_root: PathBuf,
    /// Deterministic entries and file digests observed in the source tree.
    pub(crate) source_manifest: Vec<CopyManifestEntry>,
    /// SHA-256 digest of the serialized source manifest.
    pub(crate) source_digest_sha256: String,
    /// Resolved device path of the selected App Target.
    pub(crate) destination_identity: String,
    /// Canonical local device root used to bind the selected tree path.
    pub(crate) fake_device_root: PathBuf,
    /// Selected tree path under the local device root.
    pub(crate) selected_root: PathBuf,
    /// Android path and parent identity captured by the device adapter.
    pub(crate) destination_binding: Option<String>,
    /// Trusted volume identity and relative destination captured for this step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) setup_location_binding: Option<StorageTargetBinding>,
    /// Reviewed destination existence and safe-creation effects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) setup_destination_precondition: Option<SetupDestinationPrecondition>,
    /// Deterministic entries and file digests observed before the copy.
    pub(crate) destination_before_manifest: Vec<CopyManifestEntry>,
    /// SHA-256 digest of the serialized destination-before manifest.
    pub(crate) destination_before_digest_sha256: String,
    /// Destination state observed during the initial review, before ordered
    /// Recipe writes are projected into later snapshots.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) destination_initial_manifest: Vec<CopyManifestEntry>,
    /// Digest of the initial destination state, including an empty tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) destination_initial_digest_sha256: Option<String>,
    /// Earlier reviewed copy steps whose destination scopes overlap this one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) ordered_predecessor_step_ids: Vec<String>,
    /// Expected destination state after this operation, with unknown future
    /// filesystem identities omitted for entries written by the operation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) projected_destination_after_manifest: Vec<CopyManifestEntry>,
    /// Digest proving that the resulting projection has not changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) projected_destination_after_digest_sha256: Option<String>,
    /// Exact relative paths that the selected operation is allowed to remove.
    pub(crate) reviewed_deletion_set: Vec<String>,
}

impl ExecutionCopyCommitSnapshot {
    #[allow(dead_code)]
    pub(crate) fn from_request(
        step_id: &str,
        source_path: &Path,
        request: &CopyCommitRequest,
    ) -> Self {
        Self {
            step_id: step_id.to_string(),
            operation: request.operation,
            destination_kind: request.destination_kind,
            source_path: source_path.to_path_buf(),
            source_root: request.source_root.clone(),
            source_manifest: request.source_manifest.clone(),
            source_digest_sha256: manifest_digest(&request.source_manifest),
            destination_identity: request.destination_identity.clone(),
            fake_device_root: request.fake_device_root.clone(),
            selected_root: request.selected_root.clone(),
            destination_binding: request.destination_binding.clone(),
            setup_location_binding: request.setup_location_binding.clone(),
            setup_destination_precondition: request.setup_destination_precondition.clone(),
            destination_before_manifest: request.destination_manifest.clone(),
            destination_before_digest_sha256: manifest_digest(&request.destination_manifest),
            destination_initial_manifest: request.destination_manifest.clone(),
            destination_initial_digest_sha256: Some(manifest_digest(&request.destination_manifest)),
            ordered_predecessor_step_ids: Vec::new(),
            projected_destination_after_manifest: Vec::new(),
            projected_destination_after_digest_sha256: None,
            reviewed_deletion_set: request.reviewed_deletion_set.clone(),
        }
    }

    /// Binds this operation to the state produced by earlier reviewed writes.
    pub(crate) fn set_ordered_projection(
        &mut self,
        destination_before_manifest: Vec<CopyManifestEntry>,
        predecessor_step_ids: Vec<String>,
    ) -> Result<(), CopyCommitError> {
        let (reviewed_deletion_set, projected_after) = project_copy_destination(
            self.operation,
            &self.source_manifest,
            &destination_before_manifest,
        )?;
        self.destination_before_digest_sha256 = manifest_digest(&destination_before_manifest);
        self.destination_before_manifest = destination_before_manifest;
        self.reviewed_deletion_set = reviewed_deletion_set;
        self.ordered_predecessor_step_ids = predecessor_step_ids;
        self.projected_destination_after_digest_sha256 = Some(manifest_digest(&projected_after));
        self.projected_destination_after_manifest = projected_after;
        Ok(())
    }

    pub(crate) fn has_ordered_projection(&self) -> bool {
        self.projected_destination_after_digest_sha256.is_some()
    }

    pub(crate) fn validate_ordered_projection(&self) -> Result<(), CopyCommitError> {
        let Some(initial_digest) = self.destination_initial_digest_sha256.as_deref() else {
            if self.has_ordered_projection() || !self.ordered_predecessor_step_ids.is_empty() {
                return Err(CopyCommitError::Rejected(
                    "ordered copy snapshot is missing its initial destination digest".to_string(),
                ));
            }
            return Ok(());
        };
        if manifest_digest(&self.destination_initial_manifest) != initial_digest {
            return Err(CopyCommitError::Rejected(
                "initial destination digest does not match its reviewed snapshot".to_string(),
            ));
        }
        let Some(projected_digest) = self.projected_destination_after_digest_sha256.as_deref()
        else {
            return Err(CopyCommitError::Rejected(
                "ordered copy snapshot is missing its resulting destination digest".to_string(),
            ));
        };
        if manifest_digest(&self.destination_before_manifest)
            != self.destination_before_digest_sha256
        {
            return Err(CopyCommitError::Rejected(
                "projected destination-before digest does not match its reviewed snapshot"
                    .to_string(),
            ));
        }
        let (deletions, projected_after) = project_copy_destination(
            self.operation,
            &self.source_manifest,
            &self.destination_before_manifest,
        )?;
        if deletions != self.reviewed_deletion_set
            || projected_after != self.projected_destination_after_manifest
            || manifest_digest(&projected_after) != projected_digest
        {
            return Err(CopyCommitError::Rejected(
                "ordered copy projection does not match its reviewed operation".to_string(),
            ));
        }
        Ok(())
    }

    /// Rebuild the adapter request from the reviewed bytes, rejecting any
    /// internally inconsistent snapshot before the adapter can mutate a tree.
    /// Checks that a reviewed host source tree still has the captured files and bytes.
    pub(crate) fn validate_source_unchanged(&self) -> Result<(), CopyCommitError> {
        let current_root = fs::canonicalize(&self.source_path).map_err(|error| {
            CopyCommitError::Stale(format!(
                "reviewed copy source is no longer available: {error}"
            ))
        })?;
        if current_root != self.source_root {
            return Err(CopyCommitError::Stale(
                "copy source path no longer identifies the reviewed tree".to_string(),
            ));
        }
        let current_manifest = scan_tree(&self.source_root)?;
        if manifest_digest(&current_manifest) != self.source_digest_sha256 {
            return Err(CopyCommitError::Stale(
                "copy source tree changed after review".to_string(),
            ));
        }
        Ok(())
    }

    pub(crate) fn request_for_execution(
        &self,
        step_id: &str,
        source_path: &Path,
        fake_device_root: &Path,
        destination_identity: &str,
        destination_kind: CopyCommitDestinationKind,
        operation: CopyCommitOperation,
    ) -> Result<CopyCommitRequest, CopyCommitError> {
        self.validate_ordered_projection()?;
        let expected_destination_reference =
            if self.destination_kind == CopyCommitDestinationKind::SetupLocation {
                self.setup_location_binding
                    .as_ref()
                    .map(|binding| binding.id.as_str())
                    .ok_or_else(|| {
                        CopyCommitError::Rejected(
                            "reviewed Setup Location snapshot is missing its binding".to_string(),
                        )
                    })?
            } else {
                self.destination_identity.as_str()
            };
        if self.step_id != step_id
            || self.source_path != source_path
            || expected_destination_reference != destination_identity
            || self.destination_kind != destination_kind
            || self.operation != operation
        {
            return Err(CopyCommitError::Stale(
                "copy step no longer matches its reviewed snapshot".to_string(),
            ));
        }
        let current_source = fs::canonicalize(source_path)
            .map_err(|error| CopyCommitError::Rejected(format!("resolve source: {error}")))?;
        if current_source != self.source_root {
            return Err(CopyCommitError::Stale(
                "source path no longer identifies the reviewed source tree".to_string(),
            ));
        }
        let current_fake_root = fs::canonicalize(fake_device_root)
            .map_err(|error| CopyCommitError::Rejected(format!("resolve fake root: {error}")))?;
        let reviewed_selected_relative = self
            .selected_root
            .strip_prefix(&self.fake_device_root)
            .map_err(|_| {
                CopyCommitError::Rejected(
                    "reviewed selected destination is outside its fake device root".to_string(),
                )
            })?;
        let selected_destination =
            if self.destination_kind == CopyCommitDestinationKind::SetupLocation {
                self.destination_identity.as_str()
            } else {
                destination_identity
            };
        let current_selected_root = selected_path(&current_fake_root, selected_destination)?;
        let current_selected_relative = current_selected_root
            .strip_prefix(&current_fake_root)
            .map_err(|_| {
                CopyCommitError::Rejected(
                    "selected destination is outside its fake device root".to_string(),
                )
            })?;
        if current_selected_relative != reviewed_selected_relative {
            return Err(CopyCommitError::Stale(
                "selected destination no longer identifies the reviewed tree".to_string(),
            ));
        }
        if manifest_digest(&self.source_manifest) != self.source_digest_sha256
            || manifest_digest(&self.destination_before_manifest)
                != self.destination_before_digest_sha256
        {
            return Err(CopyCommitError::Rejected(
                "reviewed copy manifest digest does not match its snapshot".to_string(),
            ));
        }
        let expected_deletions = reviewed_deletions(
            self.operation,
            &self.source_manifest,
            &self.destination_before_manifest,
        )?;
        if expected_deletions != self.reviewed_deletion_set {
            return Err(CopyCommitError::Rejected(
                "reviewed deletion set does not match the selected operation".to_string(),
            ));
        }
        Ok(CopyCommitRequest {
            operation: self.operation,
            destination_kind: self.destination_kind,
            source_root: self.source_root.clone(),
            destination_identity: self.destination_identity.clone(),
            fake_device_root: current_fake_root,
            selected_root: current_selected_root,
            source_manifest: self.source_manifest.clone(),
            destination_manifest: self.destination_before_manifest.clone(),
            reviewed_deletion_set: self.reviewed_deletion_set.clone(),
            destination_binding: self.destination_binding.clone(),
            setup_location_binding: self.setup_location_binding.clone(),
            setup_destination_precondition: self.setup_destination_precondition.clone(),
            setup_location_lease: None,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn request_for_execution_with_destination(
        &self,
        step_id: &str,
        source_path: &Path,
        fake_device_root: &Path,
        destination_identity: &str,
        destination_kind: CopyCommitDestinationKind,
        operation: CopyCommitOperation,
        current_destination_manifest: Vec<CopyManifestEntry>,
    ) -> Result<CopyCommitRequest, CopyCommitError> {
        let mut request = self.request_for_execution(
            step_id,
            source_path,
            fake_device_root,
            destination_identity,
            destination_kind,
            operation,
        )?;
        let expected_deletions = reviewed_deletions(
            self.operation,
            &self.source_manifest,
            &current_destination_manifest,
        )?;
        if expected_deletions != self.reviewed_deletion_set {
            return Err(CopyCommitError::Stale(
                "current destination changes the reviewed deletion set".to_string(),
            ));
        }
        if self.has_ordered_projection() {
            if !manifest_matches_projection(
                &self.destination_before_manifest,
                &current_destination_manifest,
            ) {
                return Err(CopyCommitError::Stale(
                    "current destination does not match the ordered reviewed projection"
                        .to_string(),
                ));
            }
        } else if self.destination_before_manifest != current_destination_manifest {
            return Err(CopyCommitError::Stale(
                "selected destination changed after review".to_string(),
            ));
        }
        request.destination_manifest = current_destination_manifest;
        request.reviewed_deletion_set = expected_deletions;
        Ok(request)
    }

    /// Builds an isolated simulation request from a real reviewed destination snapshot.
    ///
    /// The simulation tree contains empty files with the reviewed paths and kinds. Its
    /// deletion set must still match the real review, so the fake adapter never treats
    /// an unrelated empty destination as the reviewed baseline.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn simulation_request_for_execution(
        &self,
        step_id: &str,
        source_path: &Path,
        fake_device_root: &Path,
        destination_identity: &str,
        destination_kind: CopyCommitDestinationKind,
        operation: CopyCommitOperation,
        current_destination_manifest: Vec<CopyManifestEntry>,
    ) -> Result<CopyCommitRequest, CopyCommitError> {
        let reviewed_request = self.request_for_execution_with_destination(
            step_id,
            source_path,
            fake_device_root,
            destination_identity,
            destination_kind,
            operation,
            current_destination_manifest,
        )?;
        materialize_simulation_destination(&reviewed_request)?;

        let simulation_request = match destination_kind {
            CopyCommitDestinationKind::AppTarget => CopyCommitRequest::reviewed_directory(
                source_path,
                fake_device_root,
                destination_identity,
                operation,
            )?,
            CopyCommitDestinationKind::SharedDevicePath => {
                CopyCommitRequest::reviewed_shared_directory(
                    source_path,
                    fake_device_root,
                    destination_identity,
                    operation,
                )?
            }
            CopyCommitDestinationKind::SetupLocation => {
                CopyCommitRequest::reviewed_fake_setup_directory(
                    source_path,
                    fake_device_root,
                    self.setup_location_binding.clone().ok_or_else(|| {
                        CopyCommitError::Rejected(
                            "reviewed Setup Location binding is missing".to_string(),
                        )
                    })?,
                    operation,
                )?
            }
        };
        if manifest_digest(&simulation_request.source_manifest) != self.source_digest_sha256 {
            return Err(CopyCommitError::Stale(
                "source tree changed after its reviewed manifest was captured".to_string(),
            ));
        }
        if simulation_request.reviewed_deletion_set != self.reviewed_deletion_set {
            return Err(CopyCommitError::Rejected(
                "simulation baseline does not preserve the reviewed deletion set".to_string(),
            ));
        }
        Ok(simulation_request)
    }
}

/// The observable result of a selected-tree copy commit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyCommitReport {
    pub operation: CopyCommitOperation,
    pub destination_identity: String,
    pub succeeded: bool,
    pub outcome: CopyCommitOutcome,
    pub before_paths: Vec<String>,
    pub before_manifest: Vec<CopyManifestEntry>,
    pub after_paths: Vec<String>,
    /// Destination contents observed after mutation, when inspection succeeds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_manifest: Option<Vec<CopyManifestEntry>>,
    pub reviewed_deletion_set: Vec<String>,
    pub deleted_paths: Vec<String>,
    pub copied_paths: Vec<String>,
    pub staged_paths: Vec<String>,
    pub staging_verified: bool,
    pub destination_binding_verified: bool,
    /// Setup Location mutation attempt state; absent on legacy destination reports.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination_mutation_attempted: Option<bool>,
    /// Setup Location scope directories created before copy entries were applied.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub created_directories: Vec<String>,
    pub source_digest_sha256: String,
    /// A pending cleanup message includes the exact stage path and failure reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub staging_cleanup_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Detailed failure context retained internally and omitted from reports.
    #[serde(skip)]
    pub(crate) internal_error: Option<String>,
    /// Typed device failure retained for executor fail-stop classification.
    #[serde(skip)]
    pub(crate) internal_device_error: Option<super::DeviceOperationError>,
}

/// Describes the observable destination result after a selected-tree attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CopyCommitOutcome {
    Succeeded,
    NoChange,
    Partial,
    Uncertain,
}

/// Errors that occur before a commit can safely begin.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CopyCommitError {
    Rejected(String),
    Stale(String),
    Io(String),
    DeviceOperation(super::DeviceOperationError),
}

impl fmt::Display for CopyCommitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (class, message) = match self {
            Self::Rejected(message) => ("rejected", message),
            Self::Stale(message) => ("stale", message),
            Self::Io(message) => ("I/O failure", message),
            Self::DeviceOperation(error) => ("device operation failed", &error.message),
        };
        write!(formatter, "copy commit {class}: {message}")
    }
}

impl From<super::DeviceOperationError> for CopyCommitError {
    fn from(error: super::DeviceOperationError) -> Self {
        Self::DeviceOperation(error)
    }
}

impl std::error::Error for CopyCommitError {}

/// Narrow adapter contract for committing an already reviewed tree request.
pub trait CopyCommitAdapter {
    fn commit(&mut self, request: &CopyCommitRequest) -> Result<CopyCommitReport, CopyCommitError>;
}

/// Operations required to stage and publish one reviewed tree on Android.
/// Implementations expose typed filesystem actions rather than shell strings.
pub(crate) trait AndroidCopyCommitDevice {
    fn inspect_tree(
        &mut self,
        root: &str,
    ) -> Result<Vec<CopyManifestEntry>, super::DeviceOperationError>;
    fn path_binding(&mut self, path: &str) -> Result<String, super::DeviceOperationError>;
    fn path_exists(&mut self, _path: &str) -> Result<bool, super::DeviceOperationError> {
        Err(super::DeviceOperationError::other(
            "adapter cannot verify Setup Location path existence",
        ))
    }
    fn path_is_dir(&mut self, _path: &str) -> Result<bool, super::DeviceOperationError> {
        Err(super::DeviceOperationError::other(
            "adapter cannot verify Setup Location directory state",
        ))
    }
    fn path_is_symlink(&mut self, _path: &str) -> Result<bool, super::DeviceOperationError> {
        Err(super::DeviceOperationError::other(
            "adapter cannot verify Setup Location symbolic-link state",
        ))
    }
    /// Re-observes T04 volume identity, continuity, root, state, and access.
    fn verify_setup_location(
        &mut self,
        _binding: &StorageTargetBinding,
    ) -> Result<(), super::DeviceOperationError> {
        Err(super::DeviceOperationError::other(
            "adapter cannot revalidate Setup Location volume continuity and access",
        ))
    }
    /// Verifies that the reviewed anchor remains bound and every missing
    /// component remains absent immediately before safe creation.
    fn verify_setup_destination_precondition(
        &mut self,
        binding: &StorageTargetBinding,
        precondition: &SetupDestinationPrecondition,
    ) -> Result<(), super::DeviceOperationError> {
        self.verify_setup_location(binding)?;
        let relative_components = binding.relative_path.split('/').collect::<Vec<_>>();
        if precondition.missing_components.len() > relative_components.len() {
            return Err(super::DeviceOperationError::other(
                "Setup Location creation precondition is inconsistent",
            ));
        }
        let existing_count = relative_components.len() - precondition.missing_components.len();
        if relative_components[existing_count..]
            .iter()
            .copied()
            .ne(precondition.missing_components.iter().map(String::as_str))
        {
            return Err(super::DeviceOperationError::other(
                "Setup Location missing components do not match the reviewed destination",
            ));
        }
        let expected_anchor = if existing_count == 0 {
            binding.mount_root.clone()
        } else {
            android_child(
                &binding.mount_root,
                &relative_components[..existing_count].join("/"),
            )
            .map_err(|_| {
                super::DeviceOperationError::other(
                    "Setup Location creation precondition is inconsistent",
                )
            })?
        };
        if expected_anchor != precondition.existing_anchor_path {
            return Err(super::DeviceOperationError::other(
                "Setup Location creation anchor changed after review",
            ));
        }
        if !self.path_is_dir(&precondition.existing_anchor_path)? {
            return Err(super::DeviceOperationError::other(
                "Setup Location creation anchor is no longer a directory",
            ));
        }
        if precondition.existing_anchor_path != binding.mount_root
            && self.path_is_symlink(&precondition.existing_anchor_path)?
        {
            return Err(super::DeviceOperationError::other(
                "Setup Location creation anchor became a symbolic link",
            ));
        }
        if self.path_binding(&precondition.existing_anchor_path)?
            != precondition.existing_anchor_binding
        {
            return Err(super::DeviceOperationError::other(
                "Setup Location creation anchor identity changed after review",
            ));
        }
        let root_binding = self.path_binding(&binding.mount_root)?;
        let canonical_root =
            super::canonical_android_path_from_binding(&root_binding).map_err(|_| {
                super::DeviceOperationError::other(
                    "Setup Location volume root identity is unavailable",
                )
            })?;
        let canonical_scope =
            android_child(&canonical_root, &binding.relative_path).map_err(|_| {
                super::DeviceOperationError::other(
                    "Setup Location canonical destination changed after review",
                )
            })?;
        if canonical_scope != precondition.canonical_scope {
            return Err(super::DeviceOperationError::other(
                "Setup Location canonical destination changed after review",
            ));
        }
        let mut missing_path = precondition.existing_anchor_path.clone();
        for component in &precondition.missing_components {
            missing_path = android_child(&missing_path, component).map_err(|_| {
                super::DeviceOperationError::other(
                    "Setup Location destination creation precondition changed after review",
                )
            })?;
            if self.path_exists(&missing_path)? || self.path_is_symlink(&missing_path)? {
                return Err(super::DeviceOperationError::other(
                    "Setup Location destination creation precondition changed after review",
                ));
            }
        }
        Ok(())
    }
    fn create_directory(&mut self, path: &str) -> Result<(), super::DeviceOperationError>;
    fn mkdir_p(&mut self, path: &str) -> Result<(), super::DeviceOperationError>;
    fn push_file(
        &mut self,
        source: &Path,
        destination: &str,
    ) -> Result<(), super::DeviceOperationError>;
    fn copy_file(
        &mut self,
        source: &str,
        destination: &str,
    ) -> Result<(), super::DeviceOperationError>;
    fn remove_file(&mut self, path: &str) -> Result<(), super::DeviceOperationError>;
    fn remove_empty_directory(&mut self, path: &str) -> Result<(), super::DeviceOperationError>;

    /// Installs the one-shot helper used for selected-root-relative mutations.
    /// In-memory and contract-test devices may use the default path operations.
    fn prepare_mutation_helper(
        &mut self,
        _stage_root: &str,
    ) -> Result<String, super::DeviceOperationError> {
        Ok(String::new())
    }

    /// Applies exactly one operation derived from the reviewed copy manifest.
    fn apply_selected_root_mutation(
        &mut self,
        selected_root: &str,
        destination_binding: &str,
        stage_root: &str,
        helper_path: &str,
        expected_entry: &str,
        mutation: &CopyCommitMutation,
    ) -> Result<(), super::DeviceOperationError> {
        let _ = destination_binding;
        let _ = expected_entry;
        match mutation {
            CopyCommitMutation::EnsureDirectory { relative_path } => {
                let destination = android_child(selected_root, relative_path)
                    .map_err(|error| super::DeviceOperationError::other(error.to_string()))?;
                self.mkdir_p(&destination)
            }
            CopyCommitMutation::RemoveFile { relative_path } => {
                let destination = android_child(selected_root, relative_path)
                    .map_err(|error| super::DeviceOperationError::other(error.to_string()))?;
                self.remove_file(&destination)
            }
            CopyCommitMutation::RemoveDirectory { relative_path } => {
                let destination = android_child(selected_root, relative_path)
                    .map_err(|error| super::DeviceOperationError::other(error.to_string()))?;
                self.remove_empty_directory(&destination)
            }
            CopyCommitMutation::PublishFile { relative_path, .. } => {
                let source = android_child(stage_root, relative_path)
                    .map_err(|error| super::DeviceOperationError::other(error.to_string()))?;
                let destination = android_child(selected_root, relative_path)
                    .map_err(|error| super::DeviceOperationError::other(error.to_string()))?;
                let _ = helper_path;
                self.copy_file(&source, &destination)
            }
        }
    }

    /// Removes the helper artifact after selected-root mutations complete.
    fn cleanup_mutation_helper(
        &mut self,
        _helper_path: &str,
    ) -> Result<(), super::DeviceOperationError> {
        Ok(())
    }
}

/// One bounded mutation derived from the reviewed source or deletion manifest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum CopyCommitMutation {
    EnsureDirectory {
        relative_path: String,
    },
    RemoveFile {
        relative_path: String,
    },
    RemoveDirectory {
        relative_path: String,
    },
    PublishFile {
        relative_path: String,
        expected_source_sha256: String,
    },
}

impl<D: super::ExecutorDevice> AndroidCopyCommitDevice for D {
    fn inspect_tree(
        &mut self,
        root: &str,
    ) -> Result<Vec<CopyManifestEntry>, super::DeviceOperationError> {
        self.copy_commit_tree_manifest(root)
    }

    fn path_binding(&mut self, path: &str) -> Result<String, super::DeviceOperationError> {
        self.copy_commit_path_binding(path)
    }

    fn path_exists(&mut self, path: &str) -> Result<bool, super::DeviceOperationError> {
        self.copy_commit_path_exists(path)
    }

    fn path_is_dir(&mut self, path: &str) -> Result<bool, super::DeviceOperationError> {
        super::ExecutorDevice::path_is_dir(self, path)
    }

    fn path_is_symlink(&mut self, path: &str) -> Result<bool, super::DeviceOperationError> {
        self.copy_commit_path_is_symlink(path)
    }

    fn verify_setup_location(
        &mut self,
        binding: &StorageTargetBinding,
    ) -> Result<(), super::DeviceOperationError> {
        self.copy_commit_verify_setup_location(binding)
    }

    fn create_directory(&mut self, path: &str) -> Result<(), super::DeviceOperationError> {
        self.copy_commit_create_directory(path)
    }

    fn mkdir_p(&mut self, path: &str) -> Result<(), super::DeviceOperationError> {
        super::ExecutorDevice::mkdir_p(self, path)
    }

    fn push_file(
        &mut self,
        source: &Path,
        destination: &str,
    ) -> Result<(), super::DeviceOperationError> {
        super::ExecutorDevice::push(self, source, destination, false)
    }

    fn copy_file(
        &mut self,
        source: &str,
        destination: &str,
    ) -> Result<(), super::DeviceOperationError> {
        super::ExecutorDevice::copy_on_device(self, source, destination, false, true)
    }

    fn remove_file(&mut self, path: &str) -> Result<(), super::DeviceOperationError> {
        super::ExecutorDevice::remove_file(self, path)
    }

    fn remove_empty_directory(&mut self, path: &str) -> Result<(), super::DeviceOperationError> {
        self.copy_commit_remove_empty_directory(path)
    }

    fn prepare_mutation_helper(
        &mut self,
        stage_root: &str,
    ) -> Result<String, super::DeviceOperationError> {
        let helper_path = format!("{stage_root}-helper");
        self.copy_commit_prepare_mutation_helper(stage_root, &helper_path)?;
        Ok(helper_path)
    }

    fn apply_selected_root_mutation(
        &mut self,
        selected_root: &str,
        destination_binding: &str,
        stage_root: &str,
        helper_path: &str,
        expected_entry: &str,
        mutation: &CopyCommitMutation,
    ) -> Result<(), super::DeviceOperationError> {
        self.copy_commit_apply_selected_root_mutation(
            selected_root,
            destination_binding,
            stage_root,
            helper_path,
            expected_entry,
            mutation,
        )
    }

    fn cleanup_mutation_helper(
        &mut self,
        helper_path: &str,
    ) -> Result<(), super::DeviceOperationError> {
        self.copy_commit_cleanup_mutation_helper(helper_path)
    }
}

/// Android adapter for a reviewed selected-tree operation. It stages the full
/// manifest, checks the staged tree, revalidates source and destination state,
/// applies only explicit file and empty-directory operations, and verifies the
/// observable result. It does not claim multi-file atomicity or rollback.
struct CopyCommitAttemptFailure {
    message: String,
    device_error: Option<super::DeviceOperationError>,
}

impl CopyCommitAttemptFailure {
    fn message(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            device_error: None,
        }
    }

    fn device(message: impl Into<String>, error: super::DeviceOperationError) -> Self {
        Self {
            message: message.into(),
            device_error: Some(error),
        }
    }
}

pub(crate) struct AndroidCopyCommitAdapter<'a, D: AndroidCopyCommitDevice> {
    device: &'a mut D,
}

impl<'a, D: AndroidCopyCommitDevice> AndroidCopyCommitAdapter<'a, D> {
    pub(crate) fn new(device: &'a mut D) -> Self {
        Self { device }
    }

    fn observe_after(
        &mut self,
        request: &CopyCommitRequest,
        stage_root: &str,
        copied_paths: &[String],
        deleted_paths: &[String],
        staging_verified: bool,
        failure: CopyCommitAttemptFailure,
    ) -> CopyCommitReport {
        let CopyCommitAttemptFailure {
            message: error,
            device_error,
        } = failure;
        let (binding_verified, binding_error) = match request.destination_binding.as_ref() {
            Some(expected) => match self.device.path_binding(&request.destination_identity) {
                Ok(actual) => (actual == *expected, None),
                Err(error) => (false, Some(error)),
            },
            None => (false, None),
        };
        let mut internal_device_error = device_error.or(binding_error);
        let (after_manifest, outcome, report_error, internal_error) = if request.destination_kind
            == CopyCommitDestinationKind::SetupLocation
        {
            // Setup Location partial reports use the guarded path above; the staged-error fallback
            // must not inspect a destination whose reviewed binding may not have been acquired.
            (
            None,
            CopyCommitOutcome::Uncertain,
            "copy result could not be verified after mutation".to_string(),
            Some(format!(
                "{error}; Setup Location destination inspection skipped because the failed request has no review-bound destination identity"
            )),
        )
        } else {
            match self.device.inspect_tree(&request.destination_identity) {
                Ok(manifest) => {
                    let outcome = if binding_verified {
                        CopyCommitOutcome::Partial
                    } else {
                        CopyCommitOutcome::Uncertain
                    };
                    (Some(manifest), outcome, error, None)
                }
                Err(inspection_error) => {
                    if internal_device_error.is_none() {
                        internal_device_error = Some(inspection_error.clone());
                    }
                    (
                        None,
                        CopyCommitOutcome::Uncertain,
                        "copy result could not be verified after mutation".to_string(),
                        Some(format!(
                            "{error}; post-mutation destination inspection failed: {}",
                            inspection_error.message
                        )),
                    )
                }
            }
        };
        let after_paths = after_manifest
            .as_ref()
            .map(|manifest| manifest_paths(manifest))
            .unwrap_or_default();
        let staged_paths = if staging_verified {
            manifest_paths(&request.source_manifest)
        } else {
            Vec::new()
        };
        let _ = stage_root;
        CopyCommitReport {
            operation: request.operation,
            destination_identity: request.destination_identity.clone(),
            succeeded: false,
            outcome,
            before_paths: manifest_paths(&request.destination_manifest),
            before_manifest: request.destination_manifest.clone(),
            after_paths,
            after_manifest,
            reviewed_deletion_set: request.reviewed_deletion_set.clone(),
            deleted_paths: deleted_paths.to_vec(),
            copied_paths: copied_paths.to_vec(),
            staged_paths,
            staging_verified,
            destination_binding_verified: binding_verified,
            destination_mutation_attempted: (request.destination_kind
                == CopyCommitDestinationKind::SetupLocation)
                .then_some(false),
            created_directories: Vec::new(),
            source_digest_sha256: manifest_digest(&request.source_manifest),
            staging_cleanup_error: None,
            error: Some(report_error),
            internal_error,
            internal_device_error,
        }
    }

    /// Cleans the created stage after every later result and preserves its failure.
    fn finish_staged_result(
        &mut self,
        request: &CopyCommitRequest,
        stage_root: &str,
        helper_path: Option<&str>,
        result: Result<CopyCommitReport, CopyCommitError>,
    ) -> Result<CopyCommitReport, CopyCommitError> {
        let mut cleanup_errors = Vec::new();
        if let Some(helper_path) = helper_path.filter(|path| !path.is_empty()) {
            if let Err(error) = self.device.cleanup_mutation_helper(helper_path) {
                cleanup_errors.push((
                    format!("helper {helper_path}: {}", error.message),
                    Some(error),
                ));
            }
        }
        if let Err(error) = cleanup_staged_tree(self.device, stage_root, &request.source_manifest) {
            let device_error = match &error {
                CopyCommitError::DeviceOperation(error) => Some(error.clone()),
                _ => None,
            };
            cleanup_errors.push((error.to_string(), device_error));
        }

        if cleanup_errors.is_empty() {
            return result;
        }

        let cleanup_message = format!(
            "cleanup pending for staging path {stage_root}: {}",
            cleanup_errors
                .iter()
                .map(|(message, _)| message.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        );
        let cleanup_remote_completion_uncertain = cleanup_errors.iter().any(|(_, device_error)| {
            device_error.as_ref().is_some_and(|error| {
                error.cleanup == Some(crate::owned_process::ProcessCleanup::Uncertain)
                    || error.kind.may_have_unconfirmed_remote_completion()
            })
        });
        let cleanup_device_error = cleanup_errors
            .iter()
            .filter_map(|(_, device_error)| device_error.as_ref())
            .find(|error| {
                error.cleanup == Some(crate::owned_process::ProcessCleanup::Uncertain)
                    || error.kind.may_have_unconfirmed_remote_completion()
            })
            .cloned()
            .or_else(|| {
                cleanup_errors
                    .into_iter()
                    .find_map(|(_, device_error)| device_error)
            });

        match result {
            Ok(mut report) if report.succeeded => {
                // Preserve a verified destination while exposing cleanup uncertainty.
                report.staging_cleanup_error = Some(cleanup_message);
                if request.destination_kind == CopyCommitDestinationKind::SetupLocation
                    && cleanup_remote_completion_uncertain
                {
                    report.succeeded = false;
                    report.outcome = CopyCommitOutcome::Uncertain;
                    report.error = report.staging_cleanup_error.clone();
                    report.internal_device_error = cleanup_device_error;
                    if let Some(lease) = request.setup_location_lease.as_ref() {
                        lease.mark_uncertain();
                    }
                }
                Ok(report)
            }
            Ok(mut report) => {
                report.succeeded = false;
                if request.destination_kind != CopyCommitDestinationKind::SetupLocation
                    || report.destination_mutation_attempted != Some(true)
                    || report.outcome != CopyCommitOutcome::Partial
                    || cleanup_remote_completion_uncertain
                {
                    report.outcome = CopyCommitOutcome::Uncertain;
                }
                report.staging_cleanup_error = Some(cleanup_message.clone());
                if report.error.is_none() {
                    report.error = Some(cleanup_message);
                }
                if request.destination_kind == CopyCommitDestinationKind::SetupLocation
                    && cleanup_remote_completion_uncertain
                {
                    report.internal_device_error = cleanup_device_error;
                    if let Some(lease) = request.setup_location_lease.as_ref() {
                        lease.mark_uncertain();
                    }
                } else if report.internal_device_error.is_none() {
                    report.internal_device_error = cleanup_device_error;
                }
                Ok(report)
            }
            Err(original_error) => {
                let original_message = original_error.to_string();
                let device_error = match original_error {
                    CopyCommitError::DeviceOperation(error) => Some(error),
                    _ => cleanup_device_error,
                };
                let mut report = self.observe_after(
                    request,
                    stage_root,
                    &[],
                    &[],
                    false,
                    CopyCommitAttemptFailure {
                        message: original_message.clone(),
                        device_error,
                    },
                );
                report.outcome = CopyCommitOutcome::Uncertain;
                report.staging_cleanup_error = Some(cleanup_message);
                report.error = Some(original_message);
                Ok(report)
            }
        }
    }

    fn setup_failure_before_destination_mutation(
        request: &CopyCommitRequest,
        staged_manifest: &[CopyManifestEntry],
        failure: CopyCommitAttemptFailure,
    ) -> CopyCommitReport {
        CopyCommitReport {
            operation: request.operation,
            destination_identity: request.destination_identity.clone(),
            succeeded: false,
            outcome: CopyCommitOutcome::NoChange,
            before_paths: manifest_paths(&request.destination_manifest),
            before_manifest: request.destination_manifest.clone(),
            after_paths: Vec::new(),
            after_manifest: None,
            reviewed_deletion_set: request.reviewed_deletion_set.clone(),
            deleted_paths: Vec::new(),
            copied_paths: Vec::new(),
            staged_paths: manifest_paths(staged_manifest),
            staging_verified: true,
            destination_binding_verified: false,
            destination_mutation_attempted: Some(false),
            created_directories: Vec::new(),
            source_digest_sha256: manifest_digest(&request.source_manifest),
            staging_cleanup_error: None,
            error: Some(failure.message),
            internal_error: None,
            internal_device_error: failure.device_error,
        }
    }

    fn setup_failure_after_destination_mutation(
        &mut self,
        request: &CopyCommitRequest,
        expected_destination_binding: Option<&str>,
        created_directories: &[String],
        destination_mutation_attempted: bool,
        failure: CopyCommitAttemptFailure,
    ) -> CopyCommitReport {
        let (message, device_error) = (failure.message, failure.device_error);
        let mut internal_device_error = device_error;
        let binding_verified = match (
            request.setup_location_binding.as_ref(),
            expected_destination_binding,
        ) {
            (Some(binding), Some(expected)) => {
                let fresh = self.device.verify_setup_location(binding).is_ok();
                match self.device.path_binding(&request.destination_identity) {
                    Ok(actual) => fresh && actual == expected,
                    Err(error) => {
                        if internal_device_error.is_none() {
                            internal_device_error = Some(error);
                        }
                        false
                    }
                }
            }
            _ => false,
        };
        let after_manifest = if binding_verified {
            match self.device.inspect_tree(&request.destination_identity) {
                Ok(manifest) => Some(manifest),
                Err(error) => {
                    if internal_device_error.is_none() {
                        internal_device_error = Some(error);
                    }
                    None
                }
            }
        } else {
            None
        };
        let cleanup_uncertain = internal_device_error
            .as_ref()
            .is_some_and(|error| error.cleanup == Some(ProcessCleanup::Uncertain));
        let remote_completion_uncertain = request.destination_kind
            == CopyCommitDestinationKind::SetupLocation
            && destination_mutation_attempted
            && internal_device_error
                .as_ref()
                .is_some_and(|error| error.kind.may_have_unconfirmed_remote_completion());
        let outcome = if cleanup_uncertain || remote_completion_uncertain {
            CopyCommitOutcome::Uncertain
        } else if destination_mutation_attempted
            && created_directories.is_empty()
            && binding_verified
            && after_manifest
                .as_deref()
                .is_some_and(|manifest| manifest == request.destination_manifest.as_slice())
        {
            CopyCommitOutcome::NoChange
        } else if destination_mutation_attempted
            && ((binding_verified && after_manifest.is_some()) || !created_directories.is_empty())
        {
            CopyCommitOutcome::Partial
        } else {
            CopyCommitOutcome::Uncertain
        };
        let after_paths = after_manifest
            .as_deref()
            .map(manifest_paths)
            .unwrap_or_default();
        CopyCommitReport {
            operation: request.operation,
            destination_identity: request.destination_identity.clone(),
            succeeded: false,
            outcome,
            before_paths: manifest_paths(&request.destination_manifest),
            before_manifest: request.destination_manifest.clone(),
            after_paths,
            after_manifest,
            reviewed_deletion_set: request.reviewed_deletion_set.clone(),
            deleted_paths: Vec::new(),
            copied_paths: Vec::new(),
            staged_paths: manifest_paths(&request.source_manifest),
            staging_verified: true,
            destination_binding_verified: binding_verified,
            destination_mutation_attempted: Some(destination_mutation_attempted),
            created_directories: created_directories.to_vec(),
            source_digest_sha256: manifest_digest(&request.source_manifest),
            staging_cleanup_error: None,
            error: Some(message),
            internal_error: None,
            internal_device_error,
        }
    }

    fn commit_setup_location(
        &mut self,
        request: &CopyCommitRequest,
    ) -> Result<CopyCommitReport, CopyCommitError> {
        let mutation_lease = request.setup_location_lease.as_ref().ok_or_else(|| {
            CopyCommitError::Rejected(
                "Setup Location copy requires live Tauri session authority".to_string(),
            )
        })?;
        validate_android_destination(&request.destination_identity)?;
        validate_manifest(&request.source_manifest)?;
        validate_manifest(&request.destination_manifest)?;
        let binding = request.setup_location_binding.as_ref().ok_or_else(|| {
            CopyCommitError::Rejected(
                "Setup Location copy is missing its trusted volume binding".to_string(),
            )
        })?;
        let reviewed_precondition =
            request
                .setup_destination_precondition
                .as_ref()
                .ok_or_else(|| {
                    CopyCommitError::Rejected(
                        "Setup Location copy is missing its destination precondition".to_string(),
                    )
                })?;
        let expected_destination = binding
            .destination_path()
            .map_err(CopyCommitError::Rejected)?;
        if expected_destination != request.destination_identity {
            return Err(CopyCommitError::Rejected(
                "Setup Location binding does not match the reviewed destination".to_string(),
            ));
        }
        if !request.destination_manifest.is_empty()
            && !reviewed_precondition.missing_components.is_empty()
        {
            return Err(CopyCommitError::Rejected(
                "a missing Setup Location destination cannot have a reviewed tree".to_string(),
            ));
        }
        self.device
            .verify_setup_destination_precondition(binding, reviewed_precondition)
            .map_err(CopyCommitError::from)?;
        let initial_manifest = if reviewed_precondition.missing_components.is_empty() {
            self.device
                .inspect_tree(&request.destination_identity)
                .map_err(CopyCommitError::from)?
        } else {
            Vec::new()
        };
        if initial_manifest != request.destination_manifest {
            return Err(CopyCommitError::Stale(
                "Setup Location destination changed after review".to_string(),
            ));
        }
        let expected_deletions = reviewed_deletions(
            request.operation,
            &request.source_manifest,
            &request.destination_manifest,
        )?;
        if expected_deletions != request.reviewed_deletion_set {
            return Err(CopyCommitError::Rejected(
                "reviewed deletion set does not match selected Setup Location operation"
                    .to_string(),
            ));
        }
        let source_tree = SourceTreeReader::open(&request.source_root)?;
        if scan_tree(&request.source_root)? != request.source_manifest {
            return Err(CopyCommitError::Stale(
                "source tree changed after review".to_string(),
            ));
        }

        let stage_root = unique_stage_root();
        let (stage_parent, _) = stage_root
            .rsplit_once('/')
            .expect("unique staging root has a parent");
        self.device
            .mkdir_p(stage_parent)
            .map_err(CopyCommitError::from)?;
        let actions = android_stage_actions(request, &stage_root)?;
        if !matches!(
            actions.first(),
            Some(AndroidStageAction::CreateDirectory(path)) if path == &stage_root
        ) {
            return Err(CopyCommitError::Rejected(
                "Android staging plan did not begin by creating its unique root".to_string(),
            ));
        }
        self.device
            .create_directory(&stage_root)
            .map_err(CopyCommitError::from)?;
        let expected_helper_path = format!("{stage_root}-helper");
        let mut helper_path_for_cleanup = Some(expected_helper_path.clone());
        let staged_result: Result<CopyCommitReport, CopyCommitError> = (|| {
            for action in actions.iter().skip(1) {
                match action {
                    AndroidStageAction::CreateDirectory(path) => {
                        self.device.mkdir_p(path).map_err(CopyCommitError::from)?
                    }
                    AndroidStageAction::PushFile {
                        relative_path,
                        expected_sha256,
                        destination,
                    } => {
                        let staged_source = stage_reviewed_source_file(
                            &source_tree,
                            relative_path,
                            expected_sha256,
                        )?;
                        self.device
                            .push_file(staged_source.path(), destination)
                            .map_err(CopyCommitError::from)?;
                    }
                }
            }
            let staged_manifest = self
                .device
                .inspect_tree(&stage_root)
                .map_err(CopyCommitError::from)?;
            if !manifest_content_matches(&staged_manifest, &request.source_manifest) {
                return Err(CopyCommitError::Stale(
                    "staged Android tree does not match the reviewed source manifest".to_string(),
                ));
            }

            if scan_tree(&request.source_root)? != request.source_manifest {
                return Ok(Self::setup_failure_before_destination_mutation(
                    request,
                    &staged_manifest,
                    CopyCommitAttemptFailure::message("source tree changed before mutation"),
                ));
            }
            if let Err(error) = self
                .device
                .verify_setup_destination_precondition(binding, reviewed_precondition)
            {
                return Ok(Self::setup_failure_before_destination_mutation(
                    request,
                    &staged_manifest,
                    CopyCommitAttemptFailure::device(
                        "Setup Location verification failed before destination mutation",
                        error,
                    ),
                ));
            }
            if reviewed_precondition.missing_components.is_empty()
                && self
                    .device
                    .inspect_tree(&request.destination_identity)
                    .map_err(CopyCommitError::from)?
                    != request.destination_manifest
            {
                return Ok(Self::setup_failure_before_destination_mutation(
                    request,
                    &staged_manifest,
                    CopyCommitAttemptFailure::message(
                        "Setup Location destination tree changed before mutation",
                    ),
                ));
            }

            let prepared_helper_path = match self.device.prepare_mutation_helper(&stage_root) {
                Ok(path) if path == expected_helper_path => path,
                Ok(_) => {
                    return Ok(Self::setup_failure_before_destination_mutation(
                        request,
                        &staged_manifest,
                        CopyCommitAttemptFailure::message(
                            "Setup Location no-follow mutation helper was not bound to its stage",
                        ),
                    ));
                }
                Err(error) => {
                    return Ok(Self::setup_failure_before_destination_mutation(
                        request,
                        &staged_manifest,
                        CopyCommitAttemptFailure::device(
                            "Setup Location no-follow mutation helper is unavailable",
                            error,
                        ),
                    ));
                }
            };
            helper_path_for_cleanup = Some(prepared_helper_path.clone());

            let mut current_precondition = reviewed_precondition.clone();
            let mut created_directories = Vec::new();
            let mut destination_mutation_attempted = false;
            while let Some(component) = current_precondition.missing_components.first().cloned() {
                if let Err(error) = self
                    .device
                    .verify_setup_destination_precondition(binding, &current_precondition)
                {
                    let report = if destination_mutation_attempted {
                        self.setup_failure_after_destination_mutation(
                            request,
                            None,
                            &created_directories,
                            true,
                            CopyCommitAttemptFailure::device(
                                "Setup Location verification failed during destination creation",
                                error,
                            ),
                        )
                    } else {
                        Self::setup_failure_before_destination_mutation(
                            request,
                            &staged_manifest,
                            CopyCommitAttemptFailure::device(
                                "Setup Location verification failed before destination mutation",
                                error,
                            ),
                        )
                    };
                    return Ok(report);
                }
                let anchor = current_precondition.existing_anchor_path.clone();
                let anchor_binding = current_precondition.existing_anchor_binding.clone();
                let mutation = CopyCommitMutation::EnsureDirectory {
                    relative_path: component.clone(),
                };
                let mut mutation_permit = match mutation_lease.acquire() {
                    Ok(permit) => permit,
                    Err(_) => {
                        let failure = CopyCommitAttemptFailure::message(
                            "Setup Location session authority expired before mutation",
                        );
                        let mut report = if destination_mutation_attempted {
                            self.setup_failure_after_destination_mutation(
                                request,
                                None,
                                &created_directories,
                                true,
                                failure,
                            )
                        } else {
                            Self::setup_failure_before_destination_mutation(
                                request,
                                &staged_manifest,
                                failure,
                            )
                        };
                        report.staged_paths = manifest_paths(&staged_manifest);
                        report.staging_verified = true;
                        return Ok(report);
                    }
                };
                destination_mutation_attempted = true;
                if let Err(error) = self.device.apply_selected_root_mutation(
                    &anchor,
                    &anchor_binding,
                    &stage_root,
                    &prepared_helper_path,
                    "absent",
                    &mutation,
                ) {
                    if error.cleanup == Some(ProcessCleanup::Uncertain)
                        || error.kind.may_have_unconfirmed_remote_completion()
                    {
                        mutation_permit.mark_uncertain();
                    } else {
                        mutation_permit.confirm_terminal();
                    }
                    let mut report = self.setup_failure_after_destination_mutation(
                        request,
                        None,
                        &created_directories,
                        true,
                        CopyCommitAttemptFailure::device(
                            "Setup Location destination directory creation failed",
                            error,
                        ),
                    );
                    report.staged_paths = manifest_paths(&staged_manifest);
                    report.staging_verified = true;
                    return Ok(report);
                }
                mutation_permit.confirm_terminal();
                let created_anchor_string = match android_child(&anchor, &component) {
                    Ok(path) => path,
                    Err(error) => {
                        let mut report = self.setup_failure_after_destination_mutation(
                            request,
                            None,
                            &created_directories,
                            true,
                            CopyCommitAttemptFailure::message(format!(
                                "Setup Location created directory path could not be resolved: {error}"
                            )),
                        );
                        report.staged_paths = manifest_paths(&staged_manifest);
                        report.staging_verified = true;
                        return Ok(report);
                    }
                };
                let Some(created_directory) = setup_location_created_directory_prefix(
                    &binding.relative_path,
                    &current_precondition.missing_components,
                ) else {
                    let mut report = self.setup_failure_after_destination_mutation(
                        request,
                        None,
                        &created_directories,
                        true,
                        CopyCommitAttemptFailure::message(
                            "Setup Location created directory does not match the reviewed destination",
                        ),
                    );
                    report.staged_paths = manifest_paths(&staged_manifest);
                    report.staging_verified = true;
                    return Ok(report);
                };
                created_directories.push(created_directory);
                let created_binding = match self.device.path_binding(&created_anchor_string) {
                    Ok(binding) => binding,
                    Err(error) => {
                        let mut report = self.setup_failure_after_destination_mutation(
                            request,
                            None,
                            &created_directories,
                            true,
                            CopyCommitAttemptFailure::device(
                                "Setup Location created directory could not be rebound",
                                error,
                            ),
                        );
                        report.staged_paths = manifest_paths(&staged_manifest);
                        report.staging_verified = true;
                        return Ok(report);
                    }
                };
                current_precondition.existing_anchor_path = created_anchor_string;
                current_precondition.existing_anchor_binding = created_binding;
                current_precondition.missing_components.remove(0);
            }

            if let Err(error) = self
                .device
                .verify_setup_destination_precondition(binding, &current_precondition)
            {
                let failure = CopyCommitAttemptFailure::device(
                    "Setup Location verification failed after destination creation",
                    error,
                );
                let mut report = if destination_mutation_attempted {
                    self.setup_failure_after_destination_mutation(
                        request,
                        None,
                        &created_directories,
                        true,
                        failure,
                    )
                } else {
                    Self::setup_failure_before_destination_mutation(
                        request,
                        &staged_manifest,
                        failure,
                    )
                };
                report.staged_paths = manifest_paths(&staged_manifest);
                report.staging_verified = true;
                return Ok(report);
            }

            let mut active_request = request.clone();
            let destination_binding = match self.device.path_binding(&request.destination_identity)
            {
                Ok(binding) => binding,
                Err(error) if destination_mutation_attempted => {
                    let mut report = self.setup_failure_after_destination_mutation(
                        request,
                        None,
                        &created_directories,
                        true,
                        CopyCommitAttemptFailure::device(
                            "Setup Location destination could not be bound after creation",
                            error,
                        ),
                    );
                    report.staged_paths = manifest_paths(&staged_manifest);
                    report.staging_verified = true;
                    return Ok(report);
                }
                Err(error) => {
                    return Ok(Self::setup_failure_before_destination_mutation(
                        request,
                        &staged_manifest,
                        CopyCommitAttemptFailure::device(
                            "Setup Location destination binding could not be verified",
                            error,
                        ),
                    ));
                }
            };
            active_request.destination_binding = Some(destination_binding.clone());
            let mut current_manifest = match self.device.inspect_tree(&request.destination_identity)
            {
                Ok(manifest) => manifest,
                Err(error) => {
                    let mut report = self.setup_failure_after_destination_mutation(
                        &active_request,
                        Some(&destination_binding),
                        &created_directories,
                        destination_mutation_attempted,
                        CopyCommitAttemptFailure::device(
                            "Setup Location destination could not be inspected after creation",
                            error,
                        ),
                    );
                    report.staged_paths = manifest_paths(&staged_manifest);
                    report.staging_verified = true;
                    return Ok(report);
                }
            };
            if current_manifest != request.destination_manifest {
                if destination_mutation_attempted {
                    let mut report = self.setup_failure_after_destination_mutation(
                        &active_request,
                        Some(&destination_binding),
                        &created_directories,
                        true,
                        CopyCommitAttemptFailure::message(
                            "Setup Location destination differs from its reviewed tree after creation",
                        ),
                    );
                    report.staged_paths = manifest_paths(&staged_manifest);
                    report.staging_verified = true;
                    return Ok(report);
                }
                return Ok(Self::setup_failure_before_destination_mutation(
                    request,
                    &staged_manifest,
                    CopyCommitAttemptFailure::message(
                        "Setup Location destination tree changed before mutation",
                    ),
                ));
            }

            let expected_after = match expected_manifest(request) {
                Ok(manifest) => manifest,
                Err(error) => {
                    let mut report = self.setup_failure_after_destination_mutation(
                        &active_request,
                        None,
                        &created_directories,
                        destination_mutation_attempted,
                        CopyCommitAttemptFailure::message(format!(
                            "could not calculate expected Setup Location result: {error}"
                        )),
                    );
                    report.staged_paths = manifest_paths(&staged_manifest);
                    report.staging_verified = true;
                    return Ok(report);
                }
            };
            let mut deleted_paths = Vec::new();
            let mut copied_paths = Vec::new();
            let run_mutation = |device: &mut D,
                                path: &str,
                                expected_binding: &str,
                                mutation: &CopyCommitMutation,
                                expected_entry: &str,
                                stage_root: &str,
                                helper_path: &str|
             -> Result<(), (super::DeviceOperationError, bool)> {
                device
                    .verify_setup_location(binding)
                    .map_err(|error| (error, false))?;
                if device.path_binding(path).map_err(|error| (error, false))? != expected_binding {
                    return Err((super::DeviceOperationError::other(
                        "Setup Location destination identity changed immediately before mutation",
                    ), false));
                }
                // Keep the permit alive through the destination command. Uncertain
                // child cleanup marks the lease before the permit is released.
                let mut mutation_permit = request
                    .setup_location_lease
                    .as_ref()
                    .ok_or_else(|| {
                        (
                            super::DeviceOperationError::other(
                                "Tauri session authority is unavailable",
                            ),
                            false,
                        )
                    })?
                    .acquire()
                    .map_err(|_| {
                        (
                            super::DeviceOperationError::other(
                                "Tauri session authority expired before mutation",
                            ),
                            false,
                        )
                    })?;
                let result = device.apply_selected_root_mutation(
                    path,
                    expected_binding,
                    stage_root,
                    helper_path,
                    expected_entry,
                    mutation,
                );
                if result.as_ref().err().is_some_and(|error| {
                    error.cleanup == Some(ProcessCleanup::Uncertain)
                        || error.kind.may_have_unconfirmed_remote_completion()
                }) {
                    mutation_permit.mark_uncertain();
                } else {
                    mutation_permit.confirm_terminal();
                }
                result.map_err(|error| (error, true))
            };

            let mut deletion_order = request.reviewed_deletion_set.clone();
            deletion_order
                .sort_by_key(|path| (std::cmp::Reverse(path.matches('/').count()), path.clone()));
            for relative_path in &deletion_order {
                let kind = request
                    .destination_manifest
                    .iter()
                    .find(|entry| entry.relative_path == *relative_path)
                    .map(|entry| entry.kind)
                    .ok_or_else(|| {
                        CopyCommitError::Rejected(format!(
                            "reviewed deletion is absent from its manifest: {relative_path}"
                        ))
                    })?;
                let mutation = match kind {
                    CopyEntryKind::File => CopyCommitMutation::RemoveFile {
                        relative_path: relative_path.clone(),
                    },
                    CopyEntryKind::Directory => CopyCommitMutation::RemoveDirectory {
                        relative_path: relative_path.clone(),
                    },
                };
                let expected_entry =
                    match mutation_entry_precondition(&current_manifest, relative_path) {
                        Ok(expected_entry) => expected_entry,
                        Err(error) => {
                            let mut report = self.setup_failure_after_destination_mutation(
                                &active_request,
                                Some(&destination_binding),
                                &created_directories,
                                destination_mutation_attempted,
                                CopyCommitAttemptFailure::message(format!(
                                    "could not verify reviewed Setup Location deletion: {error}"
                                )),
                            );
                            report.copied_paths = copied_paths;
                            report.deleted_paths = deleted_paths;
                            report.staged_paths = manifest_paths(&staged_manifest);
                            report.staging_verified = true;
                            return Ok(report);
                        }
                    };
                if let Err(error) = run_mutation(
                    self.device,
                    &request.destination_identity,
                    &destination_binding,
                    &mutation,
                    &expected_entry,
                    &stage_root,
                    &prepared_helper_path,
                ) {
                    let (error, mutation_attempted) = error;
                    let attempted = destination_mutation_attempted || mutation_attempted;
                    let failure = CopyCommitAttemptFailure::device(
                        "reviewed Setup Location deletion failed",
                        error,
                    );
                    let mut report = if attempted {
                        self.setup_failure_after_destination_mutation(
                            &active_request,
                            mutation_attempted.then_some(destination_binding.as_str()),
                            &created_directories,
                            attempted,
                            failure,
                        )
                    } else {
                        Self::setup_failure_before_destination_mutation(
                            request,
                            &staged_manifest,
                            failure,
                        )
                    };
                    report.copied_paths = copied_paths;
                    report.deleted_paths = deleted_paths;
                    report.staged_paths = manifest_paths(&staged_manifest);
                    report.staging_verified = true;
                    return Ok(report);
                }
                destination_mutation_attempted = true;
                if let Err(error) = apply_manifest_mutation(
                    &mut current_manifest,
                    &request.source_manifest,
                    &mutation,
                ) {
                    deleted_paths.push(relative_path.clone());
                    let mut report = self.setup_failure_after_destination_mutation(
                        &active_request,
                        None,
                        &created_directories,
                        destination_mutation_attempted,
                        CopyCommitAttemptFailure::message(format!(
                            "could not record completed Setup Location deletion: {error}"
                        )),
                    );
                    report.copied_paths = copied_paths;
                    report.deleted_paths = deleted_paths;
                    report.staged_paths = manifest_paths(&staged_manifest);
                    report.staging_verified = true;
                    return Ok(report);
                }
                deleted_paths.push(relative_path.clone());
            }

            for entry in request
                .source_manifest
                .iter()
                .filter(|entry| entry.kind == CopyEntryKind::Directory)
            {
                let mutation = CopyCommitMutation::EnsureDirectory {
                    relative_path: entry.relative_path.clone(),
                };
                let expected_entry =
                    match mutation_entry_precondition(&current_manifest, &entry.relative_path) {
                        Ok(expected_entry) => expected_entry,
                        Err(error) => {
                            let mut report = self.setup_failure_after_destination_mutation(
                                &active_request,
                                Some(&destination_binding),
                                &created_directories,
                                destination_mutation_attempted,
                                CopyCommitAttemptFailure::message(format!(
                                    "could not verify reviewed Setup Location directory: {error}"
                                )),
                            );
                            report.copied_paths = copied_paths;
                            report.deleted_paths = deleted_paths;
                            report.staged_paths = manifest_paths(&staged_manifest);
                            report.staging_verified = true;
                            return Ok(report);
                        }
                    };
                if let Err(error) = run_mutation(
                    self.device,
                    &request.destination_identity,
                    &destination_binding,
                    &mutation,
                    &expected_entry,
                    &stage_root,
                    &prepared_helper_path,
                ) {
                    let (error, mutation_attempted) = error;
                    let attempted = destination_mutation_attempted || mutation_attempted;
                    let failure = CopyCommitAttemptFailure::device(
                        "reviewed Setup Location directory creation failed",
                        error,
                    );
                    let mut report = if attempted {
                        self.setup_failure_after_destination_mutation(
                            &active_request,
                            mutation_attempted.then_some(destination_binding.as_str()),
                            &created_directories,
                            attempted,
                            failure,
                        )
                    } else {
                        Self::setup_failure_before_destination_mutation(
                            request,
                            &staged_manifest,
                            failure,
                        )
                    };
                    report.copied_paths = copied_paths;
                    report.deleted_paths = deleted_paths;
                    report.staged_paths = manifest_paths(&staged_manifest);
                    report.staging_verified = true;
                    return Ok(report);
                }
                destination_mutation_attempted = true;
                if let Err(error) = apply_manifest_mutation(
                    &mut current_manifest,
                    &request.source_manifest,
                    &mutation,
                ) {
                    let mut report = self.setup_failure_after_destination_mutation(
                        &active_request,
                        None,
                        &created_directories,
                        destination_mutation_attempted,
                        CopyCommitAttemptFailure::message(format!(
                            "could not record completed Setup Location directory creation: {error}"
                        )),
                    );
                    report.copied_paths = copied_paths;
                    report.deleted_paths = deleted_paths;
                    report.staged_paths = manifest_paths(&staged_manifest);
                    report.staging_verified = true;
                    return Ok(report);
                }
            }

            for entry in request
                .source_manifest
                .iter()
                .filter(|entry| entry.kind == CopyEntryKind::File)
            {
                let mutation = CopyCommitMutation::PublishFile {
                    relative_path: entry.relative_path.clone(),
                    expected_source_sha256: entry.sha256.clone().ok_or_else(|| {
                        CopyCommitError::Rejected(format!(
                            "reviewed file lacks a digest: {}",
                            entry.relative_path
                        ))
                    })?,
                };
                let expected_entry =
                    match mutation_entry_precondition(&current_manifest, &entry.relative_path) {
                        Ok(expected_entry) => expected_entry,
                        Err(error) => {
                            let mut report = self.setup_failure_after_destination_mutation(
                                &active_request,
                                Some(&destination_binding),
                                &created_directories,
                                destination_mutation_attempted,
                                CopyCommitAttemptFailure::message(format!(
                                    "could not verify reviewed Setup Location file: {error}"
                                )),
                            );
                            report.copied_paths = copied_paths;
                            report.deleted_paths = deleted_paths;
                            report.staged_paths = manifest_paths(&staged_manifest);
                            report.staging_verified = true;
                            return Ok(report);
                        }
                    };
                if let Err(error) = run_mutation(
                    self.device,
                    &request.destination_identity,
                    &destination_binding,
                    &mutation,
                    &expected_entry,
                    &stage_root,
                    &prepared_helper_path,
                ) {
                    let (error, mutation_attempted) = error;
                    let attempted = destination_mutation_attempted || mutation_attempted;
                    let failure = CopyCommitAttemptFailure::device(
                        "reviewed Setup Location file publication failed",
                        error,
                    );
                    let mut report = if attempted {
                        self.setup_failure_after_destination_mutation(
                            &active_request,
                            mutation_attempted.then_some(destination_binding.as_str()),
                            &created_directories,
                            attempted,
                            failure,
                        )
                    } else {
                        Self::setup_failure_before_destination_mutation(
                            request,
                            &staged_manifest,
                            failure,
                        )
                    };
                    report.copied_paths = copied_paths;
                    report.deleted_paths = deleted_paths;
                    report.staged_paths = manifest_paths(&staged_manifest);
                    report.staging_verified = true;
                    return Ok(report);
                }
                destination_mutation_attempted = true;
                if let Err(error) = apply_manifest_mutation(
                    &mut current_manifest,
                    &request.source_manifest,
                    &mutation,
                ) {
                    copied_paths.push(entry.relative_path.clone());
                    let mut report = self.setup_failure_after_destination_mutation(
                        &active_request,
                        Some(&destination_binding),
                        &created_directories,
                        destination_mutation_attempted,
                        CopyCommitAttemptFailure::message(format!(
                            "could not record completed Setup Location file publication: {error}"
                        )),
                    );
                    report.copied_paths = copied_paths;
                    report.deleted_paths = deleted_paths;
                    report.staged_paths = manifest_paths(&staged_manifest);
                    report.staging_verified = true;
                    return Ok(report);
                }
                copied_paths.push(entry.relative_path.clone());
            }
            copied_paths.sort();
            deleted_paths.sort();

            if let Err(error) = self.device.verify_setup_location(binding) {
                let mut report = self.setup_failure_after_destination_mutation(
                    &active_request,
                    None,
                    &created_directories,
                    destination_mutation_attempted,
                    CopyCommitAttemptFailure::device(
                        "Setup Location volume verification failed after mutation",
                        error,
                    ),
                );
                report.copied_paths = copied_paths;
                report.deleted_paths = deleted_paths;
                report.staged_paths = manifest_paths(&staged_manifest);
                report.staging_verified = true;
                return Ok(report);
            }
            let final_binding = match self.device.path_binding(&request.destination_identity) {
                Ok(binding) => binding,
                Err(error) => {
                    let mut report = self.setup_failure_after_destination_mutation(
                        &active_request,
                        None,
                        &created_directories,
                        destination_mutation_attempted,
                        CopyCommitAttemptFailure::device(
                            "Setup Location destination could not be rebound after mutation",
                            error,
                        ),
                    );
                    report.copied_paths = copied_paths;
                    report.deleted_paths = deleted_paths;
                    report.staged_paths = manifest_paths(&staged_manifest);
                    report.staging_verified = true;
                    return Ok(report);
                }
            };
            if final_binding != destination_binding {
                let mut report = self.setup_failure_after_destination_mutation(
                    &active_request,
                    None,
                    &created_directories,
                    destination_mutation_attempted,
                    CopyCommitAttemptFailure::message(
                        "Setup Location destination identity changed after mutation",
                    ),
                );
                report.copied_paths = copied_paths;
                report.deleted_paths = deleted_paths;
                report.staged_paths = manifest_paths(&staged_manifest);
                report.staging_verified = true;
                return Ok(report);
            }
            if let Err(error) = self.device.verify_setup_location(binding) {
                let mut report = self.setup_failure_after_destination_mutation(
                    &active_request,
                    None,
                    &created_directories,
                    destination_mutation_attempted,
                    CopyCommitAttemptFailure::device(
                        "Setup Location volume verification failed before final inspection",
                        error,
                    ),
                );
                report.copied_paths = copied_paths;
                report.deleted_paths = deleted_paths;
                report.staged_paths = manifest_paths(&staged_manifest);
                report.staging_verified = true;
                return Ok(report);
            }
            let after_manifest = match self.device.inspect_tree(&request.destination_identity) {
                Ok(manifest) => manifest,
                Err(error) => {
                    let mut report = self.setup_failure_after_destination_mutation(
                        &active_request,
                        Some(&destination_binding),
                        &created_directories,
                        destination_mutation_attempted,
                        CopyCommitAttemptFailure::device(
                            "Setup Location destination could not be inspected after mutation",
                            error,
                        ),
                    );
                    report.copied_paths = copied_paths;
                    report.deleted_paths = deleted_paths;
                    report.staged_paths = manifest_paths(&staged_manifest);
                    report.staging_verified = true;
                    return Ok(report);
                }
            };
            if !manifest_content_matches(&after_manifest, &expected_after) {
                let mut report = self.setup_failure_after_destination_mutation(
                    &active_request,
                    Some(&destination_binding),
                    &created_directories,
                    destination_mutation_attempted,
                    CopyCommitAttemptFailure::message(
                        "Setup Location destination differs from the reviewed expected tree",
                    ),
                );
                report.copied_paths = copied_paths;
                report.deleted_paths = deleted_paths;
                return Ok(report);
            }

            Ok(CopyCommitReport {
                operation: request.operation,
                destination_identity: request.destination_identity.clone(),
                succeeded: true,
                outcome: CopyCommitOutcome::Succeeded,
                before_paths: manifest_paths(&request.destination_manifest),
                before_manifest: request.destination_manifest.clone(),
                after_paths: manifest_paths(&after_manifest),
                after_manifest: Some(after_manifest),
                reviewed_deletion_set: request.reviewed_deletion_set.clone(),
                deleted_paths,
                copied_paths,
                staged_paths: manifest_paths(&staged_manifest),
                staging_verified: true,
                destination_binding_verified: true,
                destination_mutation_attempted: Some(destination_mutation_attempted),
                created_directories,
                source_digest_sha256: manifest_digest(&request.source_manifest),
                staging_cleanup_error: None,
                error: None,
                internal_error: None,
                internal_device_error: None,
            })
        })();
        self.finish_staged_result(
            request,
            &stage_root,
            helper_path_for_cleanup.as_deref(),
            staged_result,
        )
    }
}

impl<D: AndroidCopyCommitDevice> CopyCommitAdapter for AndroidCopyCommitAdapter<'_, D> {
    fn commit(&mut self, request: &CopyCommitRequest) -> Result<CopyCommitReport, CopyCommitError> {
        if request.destination_kind == CopyCommitDestinationKind::SetupLocation {
            return self.commit_setup_location(request);
        }
        validate_android_destination(&request.destination_identity)?;
        validate_manifest(&request.source_manifest)?;
        validate_manifest(&request.destination_manifest)?;
        let reviewed_binding = request.destination_binding.as_ref().ok_or_else(|| {
            CopyCommitError::Rejected(
                "Android copy commit requires a reviewed destination binding".to_string(),
            )
        })?;
        let expected_deletions = reviewed_deletions(
            request.operation,
            &request.source_manifest,
            &request.destination_manifest,
        )?;
        if expected_deletions != request.reviewed_deletion_set {
            return Err(CopyCommitError::Rejected(
                "reviewed deletion set does not match the selected operation".to_string(),
            ));
        }

        let initial_binding = self
            .device
            .path_binding(&request.destination_identity)
            .map_err(CopyCommitError::from)?;
        if initial_binding != *reviewed_binding {
            return Err(CopyCommitError::Stale(
                "selected destination identity changed after review".to_string(),
            ));
        }
        let initial_manifest = self
            .device
            .inspect_tree(&request.destination_identity)
            .map_err(CopyCommitError::from)?;
        if initial_manifest != request.destination_manifest {
            return Err(CopyCommitError::Stale(
                "selected destination changed after review".to_string(),
            ));
        }
        let source_tree = SourceTreeReader::open(&request.source_root)?;
        if scan_tree(&request.source_root)? != request.source_manifest {
            return Err(CopyCommitError::Stale(
                "source tree changed after review".to_string(),
            ));
        }

        let stage_root = unique_stage_root();
        let (stage_parent, _) = stage_root
            .rsplit_once('/')
            .expect("unique staging root has a parent");
        self.device
            .mkdir_p(stage_parent)
            .map_err(CopyCommitError::from)?;
        let actions = android_stage_actions(request, &stage_root)?;
        if !matches!(
            actions.first(),
            Some(AndroidStageAction::CreateDirectory(path)) if path == &stage_root
        ) {
            return Err(CopyCommitError::Rejected(
                "Android staging plan did not begin by creating its unique root".to_string(),
            ));
        }
        self.device
            .create_directory(&stage_root)
            .map_err(CopyCommitError::from)?;
        let mut helper_path_for_cleanup = None;
        let staged_result: Result<CopyCommitReport, CopyCommitError> = (|| {
            for action in actions.iter().skip(1) {
                match action {
                    AndroidStageAction::CreateDirectory(path) => {
                        self.device.mkdir_p(path).map_err(CopyCommitError::from)?
                    }
                    AndroidStageAction::PushFile {
                        relative_path,
                        expected_sha256,
                        destination,
                    } => {
                        let staged_source = stage_reviewed_source_file(
                            &source_tree,
                            relative_path,
                            expected_sha256,
                        )?;
                        self.device
                            .push_file(staged_source.path(), destination)
                            .map_err(CopyCommitError::from)?;
                    }
                }
            }
            let staged_manifest = self
                .device
                .inspect_tree(&stage_root)
                .map_err(CopyCommitError::from)?;
            if !manifest_content_matches(&staged_manifest, &request.source_manifest) {
                return Err(CopyCommitError::Stale(
                    "staged Android tree does not match the reviewed source manifest".to_string(),
                ));
            }

            // Recheck immediately before the first selected-destination mutation.
            if scan_tree(&request.source_root)? != request.source_manifest
                || self
                    .device
                    .path_binding(&request.destination_identity)
                    .map_err(CopyCommitError::from)?
                    != *reviewed_binding
                || self
                    .device
                    .inspect_tree(&request.destination_identity)
                    .map_err(CopyCommitError::from)?
                    != request.destination_manifest
            {
                return Err(CopyCommitError::Stale(
                "source, selected destination identity, or destination tree changed before mutation".to_string(),
            ));
            }

            let expected_helper_path = format!("{stage_root}-helper");
            helper_path_for_cleanup = Some(expected_helper_path.clone());
            let prepared_helper_path = self
                .device
                .prepare_mutation_helper(&stage_root)
                .map_err(CopyCommitError::from)?;
            let helper_path = if prepared_helper_path.is_empty() {
                expected_helper_path
            } else {
                prepared_helper_path
            };
            helper_path_for_cleanup = Some(helper_path.clone());

            let expected_after = expected_manifest(request)?;
            let mut deleted_paths = Vec::new();
            let mut copied_paths = Vec::new();
            let mut current_manifest = request.destination_manifest.clone();
            let mut deletion_order = request.reviewed_deletion_set.clone();
            deletion_order
                .sort_by_key(|path| (std::cmp::Reverse(path.matches('/').count()), path.clone()));
            for relative_path in &deletion_order {
                let kind = request
                    .destination_manifest
                    .iter()
                    .find(|entry| entry.relative_path == *relative_path)
                    .map(|entry| entry.kind)
                    .ok_or_else(|| {
                        CopyCommitError::Rejected(format!(
                            "reviewed deletion is absent from its manifest: {relative_path}"
                        ))
                    })?;
                let mutation = match kind {
                    CopyEntryKind::File => CopyCommitMutation::RemoveFile {
                        relative_path: relative_path.clone(),
                    },
                    CopyEntryKind::Directory => CopyCommitMutation::RemoveDirectory {
                        relative_path: relative_path.clone(),
                    },
                };
                let expected_entry = mutation_entry_precondition(&current_manifest, relative_path)?;
                if let Err(error) = self.device.apply_selected_root_mutation(
                    &request.destination_identity,
                    reviewed_binding,
                    &stage_root,
                    &helper_path,
                    &expected_entry,
                    &mutation,
                ) {
                    return Ok(self.observe_after(
                        request,
                        &stage_root,
                        &copied_paths,
                        &deleted_paths,
                        true,
                        CopyCommitAttemptFailure::device(
                            format!(
                                "reviewed deletion {relative_path} failed: {}",
                                error.message
                            ),
                            error,
                        ),
                    ));
                }
                apply_manifest_mutation(
                    &mut current_manifest,
                    &request.source_manifest,
                    &mutation,
                )?;
                deleted_paths.push(relative_path.clone());
            }
            deleted_paths.sort();

            for entry in &request.source_manifest {
                if entry.kind == CopyEntryKind::Directory {
                    let mutation = CopyCommitMutation::EnsureDirectory {
                        relative_path: entry.relative_path.clone(),
                    };
                    let expected_entry =
                        mutation_entry_precondition(&current_manifest, &entry.relative_path)?;
                    if let Err(error) = self.device.apply_selected_root_mutation(
                        &request.destination_identity,
                        reviewed_binding,
                        &stage_root,
                        &helper_path,
                        &expected_entry,
                        &mutation,
                    ) {
                        return Ok(self.observe_after(
                            request,
                            &stage_root,
                            &copied_paths,
                            &deleted_paths,
                            true,
                            CopyCommitAttemptFailure::device(
                                format!(
                                    "create reviewed directory {} failed: {}",
                                    entry.relative_path, error.message
                                ),
                                error,
                            ),
                        ));
                    }
                    apply_manifest_mutation(
                        &mut current_manifest,
                        &request.source_manifest,
                        &mutation,
                    )?;
                }
            }
            for entry in request
                .source_manifest
                .iter()
                .filter(|entry| entry.kind == CopyEntryKind::File)
            {
                let mutation = CopyCommitMutation::PublishFile {
                    relative_path: entry.relative_path.clone(),
                    expected_source_sha256: entry.sha256.clone().ok_or_else(|| {
                        CopyCommitError::Rejected(format!(
                            "reviewed file lacks a digest: {}",
                            entry.relative_path
                        ))
                    })?,
                };
                let expected_entry =
                    mutation_entry_precondition(&current_manifest, &entry.relative_path)?;
                if let Err(error) = self.device.apply_selected_root_mutation(
                    &request.destination_identity,
                    reviewed_binding,
                    &stage_root,
                    &helper_path,
                    &expected_entry,
                    &mutation,
                ) {
                    return Ok(self.observe_after(
                        request,
                        &stage_root,
                        &copied_paths,
                        &deleted_paths,
                        true,
                        CopyCommitAttemptFailure::device(
                            format!(
                                "publish reviewed file {} failed: {}",
                                entry.relative_path, error.message
                            ),
                            error,
                        ),
                    ));
                }
                apply_manifest_mutation(
                    &mut current_manifest,
                    &request.source_manifest,
                    &mutation,
                )?;
                copied_paths.push(entry.relative_path.clone());
            }
            copied_paths.sort();

            let final_binding = match self.device.path_binding(&request.destination_identity) {
                Ok(binding) => binding,
                Err(error) => {
                    return Ok(self.observe_after(
                        request,
                        &stage_root,
                        &copied_paths,
                        &deleted_paths,
                        true,
                        CopyCommitAttemptFailure::device(
                            "selected destination binding could not be verified after mutation",
                            error,
                        ),
                    ));
                }
            };
            let after_manifest = match self.device.inspect_tree(&request.destination_identity) {
                Ok(manifest) => manifest,
                Err(error) => {
                    return Ok(self.observe_after(
                        request,
                        &stage_root,
                        &copied_paths,
                        &deleted_paths,
                        true,
                        CopyCommitAttemptFailure::device(
                            "selected destination could not be inspected after mutation",
                            error,
                        ),
                    ));
                }
            };
            if final_binding != *reviewed_binding {
                return Ok(self.observe_after(
                request,
                &stage_root,
                &copied_paths,
                &deleted_paths,
                true,
                    CopyCommitAttemptFailure::message(
                        "selected destination path no longer names the reviewed directory after mutation",
                    ),
            ));
            }
            if !manifest_content_matches(&after_manifest, &expected_after) {
                return Ok(self.observe_after(
                    request,
                    &stage_root,
                    &copied_paths,
                    &deleted_paths,
                    true,
                    CopyCommitAttemptFailure::message(
                        "selected destination manifest differs from the reviewed expected tree",
                    ),
                ));
            }

            Ok(CopyCommitReport {
                operation: request.operation,
                destination_identity: request.destination_identity.clone(),
                succeeded: true,
                outcome: CopyCommitOutcome::Succeeded,
                before_paths: manifest_paths(&request.destination_manifest),
                before_manifest: request.destination_manifest.clone(),
                after_paths: manifest_paths(&after_manifest),
                after_manifest: Some(after_manifest),
                reviewed_deletion_set: request.reviewed_deletion_set.clone(),
                deleted_paths,
                copied_paths,
                staged_paths: manifest_paths(&staged_manifest),
                staging_verified: true,
                destination_binding_verified: true,
                destination_mutation_attempted: None,
                created_directories: Vec::new(),
                source_digest_sha256: manifest_digest(&request.source_manifest),
                staging_cleanup_error: None,
                error: None,
                internal_error: None,
                internal_device_error: None,
            })
        })();
        self.finish_staged_result(
            request,
            &stage_root,
            helper_path_for_cleanup.as_deref(),
            staged_result,
        )
    }
}

fn unique_stage_root() -> String {
    static NEXT_STAGE_ID: AtomicU64 = AtomicU64::new(0);
    let sequence = NEXT_STAGE_ID.fetch_add(1, Ordering::Relaxed);
    format!(
        "/data/local/tmp/emuchef/t03-copy-{}-{sequence}",
        std::process::id()
    )
}

fn setup_location_created_directory_prefix(
    relative_path: &str,
    missing_components: &[String],
) -> Option<String> {
    if missing_components.is_empty() || !is_portable_copy_path(relative_path) {
        return None;
    }
    let components = relative_path.split('/').collect::<Vec<_>>();
    let first_missing = components.len().checked_sub(missing_components.len())?;
    if components[first_missing..]
        .iter()
        .copied()
        .ne(missing_components.iter().map(String::as_str))
    {
        return None;
    }
    Some(components.get(..=first_missing)?.join("/"))
}

fn android_destination_components(
    path: &str,
) -> Result<impl Iterator<Item = &str>, CopyCommitError> {
    let relative = path.strip_prefix('/').ok_or_else(|| {
        CopyCommitError::Rejected("Android destination must be absolute".to_string())
    })?;
    if !is_portable_copy_path(relative) {
        return Err(CopyCommitError::Rejected(
            "Android destination must be a non-root path with safe components".to_string(),
        ));
    }
    Ok(relative.split('/'))
}

fn is_portable_copy_path(relative: &str) -> bool {
    !relative.contains(['\\', ':'])
        && !relative.chars().any(char::is_control)
        && relative
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
}

pub(crate) fn validate_android_destination(path: &str) -> Result<(), CopyCommitError> {
    android_destination_components(path).map(|_| ())
}

pub(crate) fn android_child(root: &str, relative: &str) -> Result<String, CopyCommitError> {
    validate_android_destination(root)?;
    if !is_portable_copy_path(relative) {
        return Err(CopyCommitError::Rejected(
            "unsafe reviewed relative path".into(),
        ));
    }
    Ok(format!("{root}/{relative}"))
}

fn cleanup_stage<D: AndroidCopyCommitDevice>(
    device: &mut D,
    stage_root: &str,
    manifest: &[CopyManifestEntry],
) -> Result<(), CopyCommitError> {
    if device.inspect_tree(stage_root)? != manifest {
        return Err(CopyCommitError::Stale(
            "staging tree changed; explicit cleanup was skipped".to_string(),
        ));
    }
    let mut entries = manifest.to_vec();
    entries.sort_by_key(|entry| {
        (
            std::cmp::Reverse(entry.relative_path.matches('/').count()),
            entry.relative_path.clone(),
        )
    });
    for entry in entries
        .iter()
        .filter(|entry| entry.kind == CopyEntryKind::File)
    {
        let path = android_child(stage_root, &entry.relative_path)?;
        device.remove_file(&path).map_err(CopyCommitError::from)?;
    }
    for entry in entries
        .iter()
        .filter(|entry| entry.kind == CopyEntryKind::Directory)
    {
        let path = android_child(stage_root, &entry.relative_path)?;
        device
            .remove_empty_directory(&path)
            .map_err(CopyCommitError::from)?;
    }
    device
        .remove_empty_directory(stage_root)
        .map_err(CopyCommitError::from)
}

/// Removes only validated entries from the reviewed tree beneath the exact stage root.
fn cleanup_staged_tree<D: AndroidCopyCommitDevice>(
    device: &mut D,
    stage_root: &str,
    reviewed_manifest: &[CopyManifestEntry],
) -> Result<(), CopyCommitError> {
    let manifest = device.inspect_tree(stage_root)?;
    validate_manifest(&manifest).map_err(|error| {
        CopyCommitError::Rejected(format!("staging tree is not safe to clean up: {error}"))
    })?;
    let reviewed_entries = reviewed_manifest
        .iter()
        .map(|entry| (entry.relative_path.as_str(), entry.kind))
        .collect::<BTreeMap<_, _>>();
    if manifest
        .iter()
        .any(|entry| reviewed_entries.get(entry.relative_path.as_str()) != Some(&entry.kind))
    {
        return Err(CopyCommitError::Rejected(
            "staging tree contains entries outside the reviewed source manifest; cleanup was skipped"
                .to_string(),
        ));
    }
    cleanup_stage(device, stage_root, &manifest)
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum AndroidStageAction {
    CreateDirectory(String),
    PushFile {
        relative_path: String,
        expected_sha256: String,
        destination: String,
    },
}

fn android_stage_actions(
    request: &CopyCommitRequest,
    stage_root: &str,
) -> Result<Vec<AndroidStageAction>, CopyCommitError> {
    validate_android_destination(stage_root)?;
    let mut actions = vec![AndroidStageAction::CreateDirectory(stage_root.to_owned())];
    let mut directories = request
        .source_manifest
        .iter()
        .filter(|entry| entry.kind == CopyEntryKind::Directory)
        .collect::<Vec<_>>();
    directories.sort_by_key(|entry| {
        (
            entry.relative_path.matches('/').count(),
            entry.relative_path.clone(),
        )
    });
    for entry in directories {
        let destination = android_child(stage_root, &entry.relative_path)?;
        actions.push(AndroidStageAction::CreateDirectory(destination));
    }

    let mut files = request
        .source_manifest
        .iter()
        .filter(|entry| entry.kind == CopyEntryKind::File)
        .collect::<Vec<_>>();
    files.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    for entry in files {
        let destination = android_child(stage_root, &entry.relative_path)?;
        actions.push(AndroidStageAction::PushFile {
            relative_path: entry.relative_path.clone(),
            expected_sha256: entry.sha256.clone().ok_or_else(|| {
                CopyCommitError::Rejected(format!(
                    "reviewed file lacks a digest: {}",
                    entry.relative_path
                ))
            })?,
            destination,
        });
    }
    Ok(actions)
}

fn stage_reviewed_source_file(
    source_tree: &SourceTreeReader,
    relative_path: &str,
    expected_sha256: &str,
) -> Result<tempfile::NamedTempFile, CopyCommitError> {
    let mut source = source_tree.open_file(relative_path)?;
    let permissions = source
        .metadata()
        .map_err(|error| CopyCommitError::Io(format!("inspect source entry: {error}")))?
        .permissions();
    let mut staged = tempfile::NamedTempFile::new()
        .map_err(|error| CopyCommitError::Io(format!("create local staging file: {error}")))?;
    copy_reviewed_file(
        &mut source,
        staged.as_file_mut(),
        expected_sha256,
        relative_path,
    )?;
    staged
        .as_file()
        .set_permissions(permissions)
        .map_err(|error| CopyCommitError::Io(format!("set local staging permissions: {error}")))?;
    staged
        .as_file()
        .sync_all()
        .map_err(|error| CopyCommitError::Io(format!("flush local staging file: {error}")))?;
    Ok(staged)
}

/// Filesystem-backed fake adapter used by trusted executor tests.
#[derive(Clone, Copy, Debug, Default)]
pub struct FakeFilesystemCopyCommitAdapter;

#[allow(clippy::too_many_arguments)]
fn fake_post_mutation_report(
    request: &CopyCommitRequest,
    selected: &SelectedRootMutator,
    mut deleted_paths: Vec<String>,
    mut copied_paths: Vec<String>,
    destination_mutation_attempted: bool,
    created_directories: &[String],
    created_directories_verified: bool,
    error: CopyCommitError,
) -> CopyCommitReport {
    deleted_paths.sort();
    copied_paths.sort();
    let binding_error = validate_path_binding(&request.fake_device_root, &request.selected_root)
        .err()
        .map(|error| error.to_string());
    let after_result = selected.scan_tree();
    let internal_error = match (&binding_error, &after_result) {
        (Some(binding), Err(inspection)) => Some(format!(
            "destination binding check failed: {binding}; post-mutation inspection failed: {inspection}"
        )),
        (Some(binding), Ok(_)) => Some(format!("destination binding check failed: {binding}")),
        (None, Err(inspection)) => {
            Some(format!("post-mutation destination inspection failed: {inspection}"))
        }
        (None, Ok(_)) => None,
    };
    let after_manifest = after_result.ok();
    let binding_verified = binding_error.is_none();
    let observed_destination_change = !created_directories.is_empty()
        || after_manifest
            .as_deref()
            .is_some_and(|manifest| manifest != request.destination_manifest.as_slice());
    let verified_no_change = binding_verified
        && created_directories_verified
        && after_manifest.as_deref() == Some(request.destination_manifest.as_slice())
        && created_directories.is_empty();
    let outcome = if binding_verified && observed_destination_change {
        CopyCommitOutcome::Partial
    } else if verified_no_change {
        CopyCommitOutcome::NoChange
    } else {
        CopyCommitOutcome::Uncertain
    };
    let after_paths = after_manifest
        .as_deref()
        .map(manifest_paths)
        .unwrap_or_default();

    CopyCommitReport {
        operation: request.operation,
        destination_identity: request.destination_identity.clone(),
        succeeded: false,
        outcome,
        before_paths: manifest_paths(&request.destination_manifest),
        before_manifest: request.destination_manifest.clone(),
        after_paths,
        after_manifest,
        reviewed_deletion_set: request.reviewed_deletion_set.clone(),
        deleted_paths,
        copied_paths,
        staged_paths: Vec::new(),
        staging_verified: false,
        destination_binding_verified: binding_verified,
        destination_mutation_attempted: (request.destination_kind
            == CopyCommitDestinationKind::SetupLocation)
            .then_some(destination_mutation_attempted),
        created_directories: created_directories.to_vec(),
        source_digest_sha256: manifest_digest(&request.source_manifest),
        staging_cleanup_error: None,
        error: Some(error.to_string()),
        internal_error,
        internal_device_error: None,
    }
}

fn setup_location_created_directories(request: &CopyCommitRequest) -> Vec<String> {
    let (Some(binding), Some(precondition)) = (
        request.setup_location_binding.as_ref(),
        request.setup_destination_precondition.as_ref(),
    ) else {
        return Vec::new();
    };
    let components = binding.relative_path.split('/').collect::<Vec<_>>();
    let start = components
        .len()
        .saturating_sub(precondition.missing_components.len());
    (start..components.len())
        .map(|end| components[..=end].join("/"))
        .collect()
}

fn fake_observed_setup_location_created_directories(
    request: &CopyCommitRequest,
) -> (Vec<String>, bool) {
    let Some(binding) = request.setup_location_binding.as_ref() else {
        return (Vec::new(), true);
    };
    let Ok(fake_root) = fs::canonicalize(&request.fake_device_root) else {
        return (Vec::new(), false);
    };
    let mut created = Vec::new();
    let mut verified = true;
    for relative in setup_location_created_directories(request) {
        let Ok(device_path) = android_child(&binding.mount_root, &relative) else {
            verified = false;
            continue;
        };
        let Ok(fake_path) = selected_path(&fake_root, &device_path) else {
            verified = false;
            continue;
        };
        if validate_path_binding(&fake_root, &fake_path).is_err() {
            verified = false;
            continue;
        }
        match fs::symlink_metadata(&fake_path) {
            Ok(metadata) if metadata_is_link_or_reparse(&metadata) || !metadata.is_dir() => {
                verified = false;
            }
            Ok(_) => created.push(relative),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => verified = false,
        }
    }
    (created, verified)
}

fn fake_setup_location_open_failure_report(
    request: &CopyCommitRequest,
    destination_mutation_attempted: bool,
    error: CopyCommitError,
) -> CopyCommitReport {
    let (created_directories, created_directories_verified) =
        fake_observed_setup_location_created_directories(request);
    let destination_binding_verified =
        validate_path_binding(&request.fake_device_root, &request.selected_root).is_ok();
    let after_result = if destination_binding_verified {
        scan_tree(&request.selected_root)
    } else {
        Err(CopyCommitError::Rejected(
            "fake Setup Location destination binding could not be verified".to_string(),
        ))
    };
    let after_manifest = after_result.as_ref().ok().cloned();
    let verified_no_change = created_directories_verified
        && created_directories.is_empty()
        && destination_binding_verified
        && after_manifest.as_deref() == Some(request.destination_manifest.as_slice());
    let outcome = if verified_no_change {
        CopyCommitOutcome::NoChange
    } else if created_directories_verified && !created_directories.is_empty() {
        CopyCommitOutcome::Partial
    } else {
        CopyCommitOutcome::Uncertain
    };
    let after_paths = after_manifest
        .as_deref()
        .map(manifest_paths)
        .unwrap_or_default();
    let internal_error = after_result
        .err()
        .map(|after_error| after_error.to_string())
        .or_else(|| {
            (!created_directories_verified)
                .then(|| "fake Setup Location creation effects could not be verified".to_string())
        });

    CopyCommitReport {
        operation: request.operation,
        destination_identity: request.destination_identity.clone(),
        succeeded: false,
        outcome,
        before_paths: manifest_paths(&request.destination_manifest),
        before_manifest: request.destination_manifest.clone(),
        after_paths,
        after_manifest,
        reviewed_deletion_set: request.reviewed_deletion_set.clone(),
        deleted_paths: Vec::new(),
        copied_paths: Vec::new(),
        staged_paths: Vec::new(),
        staging_verified: false,
        destination_binding_verified,
        destination_mutation_attempted: Some(destination_mutation_attempted),
        created_directories,
        source_digest_sha256: manifest_digest(&request.source_manifest),
        staging_cleanup_error: None,
        error: Some(error.to_string()),
        internal_error,
        internal_device_error: None,
    }
}

impl CopyCommitAdapter for FakeFilesystemCopyCommitAdapter {
    fn commit(&mut self, request: &CopyCommitRequest) -> Result<CopyCommitReport, CopyCommitError> {
        if request.destination_kind == CopyCommitDestinationKind::SetupLocation {
            validate_fake_setup_precondition(request)?;
        }
        if selected_path(&request.fake_device_root, &request.destination_identity)?
            != request.selected_root
        {
            return Err(CopyCommitError::Rejected(
                "selected path no longer matches its reviewed destination identity".to_string(),
            ));
        }
        validate_path_binding(&request.fake_device_root, &request.selected_root)?;
        let source_tree = SourceTreeReader::open(&request.source_root)?;
        let current_source = scan_tree(&request.source_root)?;
        let current_destination = scan_tree(&request.selected_root)?;
        if current_source != request.source_manifest {
            return Err(CopyCommitError::Stale(
                "source tree changed after its reviewed manifest was captured".to_string(),
            ));
        }
        if current_destination != request.destination_manifest {
            return Err(CopyCommitError::Stale(
                "selected destination changed after its reviewed manifest was captured".to_string(),
            ));
        }

        let expected_deletions = reviewed_deletions(
            request.operation,
            &request.source_manifest,
            &request.destination_manifest,
        )?;
        if expected_deletions != request.reviewed_deletion_set {
            return Err(CopyCommitError::Rejected(
                "reviewed deletion set does not match the selected operation".to_string(),
            ));
        }
        let expected_after = expected_manifest(request)?;
        let before_paths = manifest_paths(&request.destination_manifest);
        let source_digest_sha256 = manifest_digest(&request.source_manifest);
        let mut deleted_paths = Vec::new();
        let mut copied_paths = Vec::new();
        let created_directories =
            if request.destination_kind == CopyCommitDestinationKind::SetupLocation {
                setup_location_created_directories(request)
            } else {
                Vec::new()
            };
        // Opening an initially absent Setup Location uses mkdirat for each
        // selected-root component, so its reviewed creation effects count as
        // destination mutation even if a later copy operation fails.
        let mut destination_mutation_attempted = !created_directories.is_empty();

        let selected = match SelectedRootMutator::open_or_create(
            &request.fake_device_root,
            &request.selected_root,
        ) {
            Ok(selected) => selected,
            Err(error) if request.destination_kind == CopyCommitDestinationKind::SetupLocation => {
                return Ok(fake_setup_location_open_failure_report(
                    request,
                    destination_mutation_attempted,
                    error,
                ));
            }
            Err(error) => return Err(error),
        };
        let pre_mutation_check = (|| {
            validate_path_binding(&request.fake_device_root, &request.selected_root)?;
            if scan_tree(&request.source_root)? != request.source_manifest
                || selected.scan_tree()? != request.destination_manifest
            {
                return Err(CopyCommitError::Stale(
                    "source or selected destination changed before mutation".to_string(),
                ));
            }
            Ok(())
        })();
        if let Err(error) = pre_mutation_check {
            if request.destination_kind == CopyCommitDestinationKind::SetupLocation
                && destination_mutation_attempted
            {
                let (created_directories, created_directories_verified) =
                    fake_observed_setup_location_created_directories(request);
                return Ok(fake_post_mutation_report(
                    request,
                    &selected,
                    Vec::new(),
                    Vec::new(),
                    destination_mutation_attempted,
                    &created_directories,
                    created_directories_verified,
                    error,
                ));
            }
            return Err(error);
        }
        let mutation_result = (|| {
            let mut deletion_order = request.reviewed_deletion_set.clone();
            deletion_order
                .sort_by_key(|path| (std::cmp::Reverse(path.matches('/').count()), path.clone()));
            let mut current_manifest = request.destination_manifest.clone();
            for relative_path in &deletion_order {
                let kind = request
                    .destination_manifest
                    .iter()
                    .find(|entry| entry.relative_path == *relative_path)
                    .map(|entry| entry.kind)
                    .ok_or_else(|| {
                        CopyCommitError::Rejected(format!(
                            "reviewed deletion is absent from its manifest: {relative_path}"
                        ))
                    })?;
                validate_path_binding(&request.fake_device_root, &request.selected_root)?;
                verify_selected_entry(&selected, &current_manifest, relative_path)?;
                destination_mutation_attempted = true;
                match kind {
                    CopyEntryKind::File => selected.remove_file(relative_path)?,
                    CopyEntryKind::Directory => selected.remove_directory(relative_path)?,
                }
                apply_manifest_mutation(
                    &mut current_manifest,
                    &request.source_manifest,
                    &match kind {
                        CopyEntryKind::File => CopyCommitMutation::RemoveFile {
                            relative_path: relative_path.clone(),
                        },
                        CopyEntryKind::Directory => CopyCommitMutation::RemoveDirectory {
                            relative_path: relative_path.clone(),
                        },
                    },
                )?;
                deleted_paths.push(relative_path.clone());
            }

            for entry in &request.source_manifest {
                validate_path_binding(&request.fake_device_root, &request.selected_root)?;
                verify_selected_entry(&selected, &current_manifest, &entry.relative_path)?;
                let mutation = match entry.kind {
                    CopyEntryKind::Directory => CopyCommitMutation::EnsureDirectory {
                        relative_path: entry.relative_path.clone(),
                    },
                    CopyEntryKind::File => CopyCommitMutation::PublishFile {
                        relative_path: entry.relative_path.clone(),
                        expected_source_sha256: entry.sha256.clone().ok_or_else(|| {
                            CopyCommitError::Rejected(format!(
                                "reviewed file lacks a digest: {}",
                                entry.relative_path
                            ))
                        })?,
                    },
                };
                match entry.kind {
                    CopyEntryKind::Directory => {
                        destination_mutation_attempted = true;
                        selected.ensure_directory(&entry.relative_path)?;
                    }
                    CopyEntryKind::File => {
                        let expected_sha256 = entry.sha256.as_deref().ok_or_else(|| {
                            CopyCommitError::Rejected(format!(
                                "reviewed file lacks a digest: {}",
                                entry.relative_path
                            ))
                        })?;
                        destination_mutation_attempted = true;
                        selected
                            .publish_file(&source_tree, &entry.relative_path, expected_sha256)
                            .map_err(|error| {
                                CopyCommitError::Io(format!(
                                    "publish selected file {}: {error}",
                                    entry.relative_path
                                ))
                            })?;
                        copied_paths.push(entry.relative_path.clone());
                    }
                }
                apply_manifest_mutation(
                    &mut current_manifest,
                    &request.source_manifest,
                    &mutation,
                )?;
            }

            validate_path_binding(&request.fake_device_root, &request.selected_root)?;
            let after_manifest = selected.scan_tree()?;
            if !manifest_content_matches(&after_manifest, &expected_after) {
                return Err(CopyCommitError::Stale(
                    "selected destination did not match the expected post-commit manifest"
                        .to_string(),
                ));
            }
            Ok(after_manifest)
        })();
        let after_manifest = match mutation_result {
            Ok(manifest) => manifest,
            Err(error) => {
                let (created_directories, created_directories_verified) =
                    if request.destination_kind == CopyCommitDestinationKind::SetupLocation {
                        fake_observed_setup_location_created_directories(request)
                    } else {
                        (Vec::new(), true)
                    };
                return Ok(fake_post_mutation_report(
                    request,
                    &selected,
                    deleted_paths,
                    copied_paths,
                    destination_mutation_attempted,
                    &created_directories,
                    created_directories_verified,
                    error,
                ));
            }
        };
        deleted_paths.sort();
        copied_paths.sort();

        Ok(CopyCommitReport {
            operation: request.operation,
            destination_identity: request.destination_identity.clone(),
            succeeded: true,
            outcome: CopyCommitOutcome::Succeeded,
            before_paths,
            before_manifest: request.destination_manifest.clone(),
            after_paths: manifest_paths(&after_manifest),
            after_manifest: Some(after_manifest),
            reviewed_deletion_set: request.reviewed_deletion_set.clone(),
            deleted_paths,
            copied_paths,
            staged_paths: Vec::new(),
            staging_verified: false,
            destination_binding_verified: true,
            destination_mutation_attempted: (request.destination_kind
                == CopyCommitDestinationKind::SetupLocation)
                .then_some(destination_mutation_attempted),
            created_directories,
            source_digest_sha256,
            staging_cleanup_error: None,
            error: None,
            internal_error: None,
            internal_device_error: None,
        })
    }
}

/// Ordered copies use the volume's path inside the simulated device. The
/// fake adapter retains the native anchor path and identity for revalidation.
fn fake_setup_device_scope(
    fake_root: &Path,
    canonical_mount: &Path,
    binding: &StorageTargetBinding,
) -> Result<String, CopyCommitError> {
    let mount = canonical_mount.strip_prefix(fake_root).map_err(|_| {
        CopyCommitError::Rejected("fake Setup Location volume escaped its sandbox root".to_string())
    })?;
    let device_mount = format!("/{}", checked_relative(mount)?);
    android_child(&device_mount, &binding.relative_path)
}

fn validate_fake_setup_precondition(request: &CopyCommitRequest) -> Result<(), CopyCommitError> {
    let binding = request.setup_location_binding.as_ref().ok_or_else(|| {
        CopyCommitError::Rejected("fake Setup Location binding is missing".to_string())
    })?;
    binding.validate().map_err(CopyCommitError::Rejected)?;
    let precondition = request
        .setup_destination_precondition
        .as_ref()
        .ok_or_else(|| {
            CopyCommitError::Rejected("fake Setup Location precondition is missing".to_string())
        })?;
    if binding
        .destination_path()
        .map_err(CopyCommitError::Rejected)?
        != request.destination_identity
    {
        return Err(CopyCommitError::Rejected(
            "fake Setup Location destination no longer matches its binding".to_string(),
        ));
    }
    validate_fake_setup_paths(
        &request.fake_device_root,
        &request.selected_root,
        binding,
        precondition,
    )
}

/// Rechecks a public dry-run review against the destination beneath the manager's sandbox.
pub(crate) fn validate_fake_setup_review(
    fake_root: &Path,
    binding: &StorageTargetBinding,
    precondition: &SetupDestinationPrecondition,
) -> Result<(), CopyCommitError> {
    let destination = binding
        .destination_path()
        .map_err(CopyCommitError::Rejected)?;
    let selected_root = selected_path(fake_root, &destination)?;
    validate_path_binding(fake_root, &selected_root)?;
    validate_fake_setup_paths(fake_root, &selected_root, binding, precondition)
}

fn validate_fake_setup_paths(
    fake_root: &Path,
    selected_root: &Path,
    binding: &StorageTargetBinding,
    precondition: &SetupDestinationPrecondition,
) -> Result<(), CopyCommitError> {
    let fake_root = fs::canonicalize(fake_root)
        .map_err(|error| CopyCommitError::Io(format!("resolve fake device root: {error}")))?;
    let mount_root = selected_path(&fake_root, &binding.mount_root)?;
    let canonical_root = fs::canonicalize(&mount_root)
        .map_err(|error| CopyCommitError::Stale(format!("fake volume root changed: {error}")))?;
    let components = binding.relative_path.split('/').collect::<Vec<_>>();
    if precondition.missing_components.len() > components.len() {
        return Err(CopyCommitError::Rejected(
            "fake Setup Location precondition is inconsistent".to_string(),
        ));
    }
    let existing_count = components.len() - precondition.missing_components.len();
    if components[existing_count..]
        != precondition
            .missing_components
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
    {
        return Err(CopyCommitError::Rejected(
            "fake Setup Location missing components do not match the reviewed binding".to_string(),
        ));
    }
    let expected_anchor =
        components[..existing_count]
            .iter()
            .fold(mount_root.clone(), |mut path, component| {
                path.push(component);
                path
            });
    if expected_anchor.to_string_lossy() != precondition.existing_anchor_path
        || fake_setup_path_binding(&expected_anchor)? != precondition.existing_anchor_binding
    {
        return Err(CopyCommitError::Stale(
            "fake Setup Location anchor changed after review".to_string(),
        ));
    }
    if fake_setup_device_scope(&fake_root, &canonical_root, binding)?
        != precondition.canonical_scope
    {
        return Err(CopyCommitError::Stale(
            "fake Setup Location canonical scope changed after review".to_string(),
        ));
    }
    let mut missing = expected_anchor;
    for component in &precondition.missing_components {
        missing.push(component);
        match fs::symlink_metadata(&missing) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => {
                return Err(CopyCommitError::Stale(
                    "fake Setup Location creation precondition changed after review".to_string(),
                ));
            }
            Err(error) => {
                return Err(CopyCommitError::Io(format!(
                    "inspect fake Setup Location precondition: {error}"
                )));
            }
        }
    }
    if precondition.missing_components.is_empty() {
        let metadata = fs::symlink_metadata(selected_root).map_err(|error| {
            CopyCommitError::Stale(format!("fake Setup Location destination changed: {error}"))
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(CopyCommitError::Stale(
                "fake Setup Location destination is no longer a directory".to_string(),
            ));
        }
    } else {
        match fs::symlink_metadata(selected_root) {
            Ok(_) => {
                return Err(CopyCommitError::Stale(
                    "fake Setup Location destination unexpectedly exists".to_string(),
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(CopyCommitError::Io(format!(
                    "inspect fake Setup Location destination precondition: {error}"
                )));
            }
        }
    }
    Ok(())
}

/// Holds the reviewed source root open and resolves files beneath its
/// descriptor without following symbolic links.
struct SourceTreeReader {
    #[cfg(unix)]
    root: File,
    #[cfg(windows)]
    root: File,
}

fn metadata_is_link_or_reparse(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        metadata.file_type().is_symlink()
            || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

#[cfg(windows)]
fn open_absolute_directory_nofollow_windows(path: &Path) -> Result<File, CopyCommitError> {
    use std::os::windows::fs::OpenOptionsExt;

    if !path.is_absolute() {
        return Err(CopyCommitError::Rejected(
            "reviewed directory root must be absolute".to_string(),
        ));
    }
    let mut volume_root = PathBuf::new();
    let mut root_seen = false;
    for component in path.components() {
        match component {
            Component::Prefix(prefix) if !root_seen => volume_root.push(prefix.as_os_str()),
            Component::RootDir if !root_seen => {
                volume_root.push(component.as_os_str());
                root_seen = true;
                break;
            }
            Component::Normal(_) => break,
            _ => {
                return Err(CopyCommitError::Rejected(
                    "reviewed directory root contains an invalid prefix".to_string(),
                ));
            }
        }
    }
    if !root_seen {
        return Err(CopyCommitError::Rejected(
            "reviewed directory root has no volume root".to_string(),
        ));
    }

    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let mut options = std::fs::OpenOptions::new();
    options
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    let mut current = options
        .open(&volume_root)
        .map_err(|error| CopyCommitError::Io(format!("open reviewed volume root: {error}")))?;
    if windows_handle_is_reparse_or_wrong_type(&current, true)
        .map_err(|error| CopyCommitError::Io(format!("inspect reviewed volume root: {error}")))?
    {
        return Err(CopyCommitError::Rejected(
            "reviewed volume root is a reparse point".to_string(),
        ));
    }

    let relative = path.strip_prefix(&volume_root).map_err(|_| {
        CopyCommitError::Rejected("reviewed directory escaped its volume root".to_string())
    })?;
    for component in normal_components(relative)? {
        current = open_child_directory_windows(&current, component).map_err(|error| {
            CopyCommitError::Rejected(format!(
                "reviewed directory crosses a reparse point or changed component: {error}"
            ))
        })?;
    }
    Ok(current)
}

#[cfg(windows)]
fn open_child_directory_windows(
    parent: &File,
    component: &std::ffi::OsStr,
) -> std::io::Result<File> {
    let child = cap_primitives::fs::open_dir_nofollow(parent, Path::new(component))?;
    if windows_handle_is_reparse_or_wrong_type(&child, true)? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "directory component is a reparse point or not a directory",
        ));
    }
    Ok(child)
}

#[cfg(windows)]
fn open_child_file_windows(
    parent: &File,
    component: &std::ffi::OsStr,
) -> Result<File, CopyCommitError> {
    let mut options = cap_primitives::fs::OpenOptions::new();
    options.read(true);
    use cap_fs_ext::OpenOptionsFollowExt;
    options.follow(cap_primitives::fs::FollowSymlinks::No);
    let file = cap_primitives::fs::open(parent, Path::new(component), &options)
        .map_err(|error| CopyCommitError::Io(format!("open no-reparse source file: {error}")))?;
    if windows_handle_is_reparse_or_wrong_type(&file, false)
        .map_err(|error| CopyCommitError::Io(format!("inspect source file handle: {error}")))?
    {
        return Err(CopyCommitError::Rejected(
            "source entry is a reparse point or not a regular file".to_string(),
        ));
    }
    Ok(file)
}

#[cfg(windows)]
fn windows_handle_is_reparse_or_wrong_type(file: &File, directory: bool) -> std::io::Result<bool> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    let metadata = file.metadata()?;
    Ok(
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || if directory {
                !metadata.is_dir()
            } else {
                !metadata.is_file()
            },
    )
}

#[cfg(windows)]
fn windows_file_identity(file: &File) -> Result<String, CopyCommitError> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut information = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    let result =
        unsafe { GetFileInformationByHandle(file.as_raw_handle(), information.as_mut_ptr()) };
    if result == 0 {
        return Err(CopyCommitError::Io(format!(
            "read Windows file identity: {}",
            std::io::Error::last_os_error()
        )));
    }
    let information = unsafe { information.assume_init() };
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    if information.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(CopyCommitError::Rejected(
            "reviewed source contains a reparse point".to_string(),
        ));
    }
    let volume = information.dwVolumeSerialNumber;
    let file_index =
        (u64::from(information.nFileIndexHigh) << 32) | u64::from(information.nFileIndexLow);
    Ok(format!("{volume:08x}:{file_index:016x}"))
}

impl SourceTreeReader {
    fn open(source_root: &Path) -> Result<Self, CopyCommitError> {
        #[cfg(unix)]
        {
            let metadata = fs::symlink_metadata(source_root).map_err(|error| {
                CopyCommitError::Io(format!("inspect reviewed source root: {error}"))
            })?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(CopyCommitError::Stale(
                    "reviewed source root is no longer a regular directory".to_string(),
                ));
            }
            let canonical_root = fs::canonicalize(source_root).map_err(|error| {
                CopyCommitError::Io(format!("resolve reviewed source root: {error}"))
            })?;
            Ok(Self {
                root: open_absolute_directory_nofollow(&canonical_root)?,
            })
        }
        #[cfg(not(unix))]
        {
            #[cfg(windows)]
            {
                let root = open_absolute_directory_nofollow_windows(source_root)?;
                Ok(Self { root })
            }
            #[cfg(not(windows))]
            {
                let _ = source_root;
                Err(no_follow_unavailable())
            }
        }
    }

    fn open_file(&self, relative_path: &str) -> Result<File, CopyCommitError> {
        #[cfg(unix)]
        {
            let components = relative_components(relative_path)?;
            let (leaf, parents) = components.split_last().ok_or_else(|| {
                CopyCommitError::Rejected(format!(
                    "unsafe reviewed source relative path {relative_path:?}"
                ))
            })?;
            let mut parent = self
                .root
                .try_clone()
                .map_err(|error| CopyCommitError::Io(format!("duplicate source root: {error}")))?;
            for component in parents {
                let name = component_cstring(component)?;
                parent = open_child_directory(parent.as_raw_fd(), &name).map_err(|error| {
                    CopyCommitError::Stale(format!(
                        "reviewed source parent changed for {relative_path}: {error}"
                    ))
                })?;
            }
            let name = component_cstring(leaf)?;
            let file = open_child_file(parent.as_raw_fd(), &name).map_err(|error| {
                CopyCommitError::Stale(format!(
                    "reviewed source entry changed for {relative_path}: {error}"
                ))
            })?;
            if !file
                .metadata()
                .map_err(|error| CopyCommitError::Io(format!("inspect source entry: {error}")))?
                .is_file()
            {
                return Err(CopyCommitError::Stale(format!(
                    "reviewed source entry is no longer a regular file: {relative_path}"
                )));
            }
            Ok(file)
        }
        #[cfg(not(unix))]
        {
            #[cfg(windows)]
            {
                let components = relative_components(relative_path)?;
                let (leaf, parents) = components.split_last().ok_or_else(|| {
                    CopyCommitError::Rejected(format!(
                        "unsafe reviewed source relative path {relative_path:?}"
                    ))
                })?;
                let mut parent = self.root.try_clone().map_err(|error| {
                    CopyCommitError::Io(format!("duplicate source root: {error}"))
                })?;
                for component in parents {
                    parent = open_child_directory_windows(&parent, component).map_err(|error| {
                        CopyCommitError::Stale(format!(
                            "reviewed source parent changed for {relative_path}: {error}"
                        ))
                    })?;
                }
                open_child_file_windows(&parent, leaf).map_err(|error| {
                    CopyCommitError::Stale(format!(
                        "reviewed source entry changed for {relative_path}: {error}"
                    ))
                })
            }
            #[cfg(not(windows))]
            {
                let _ = (self, relative_path);
                Err(no_follow_unavailable())
            }
        }
    }
}

/// Holds the selected directory open and applies child operations through its
/// descriptor. Each child component is opened without following symbolic links.
pub(crate) struct ReviewedSourceTree {
    root: PathBuf,
    root_identity: String,
    reader: SourceTreeReader,
    entries: Vec<CopyManifestEntry>,
}

impl ReviewedSourceTree {
    pub(crate) fn open(root: &Path) -> Result<Self, String> {
        if !root.is_absolute() {
            return Err("ROM source directory must be absolute".to_string());
        }
        let metadata = fs::symlink_metadata(root)
            .map_err(|error| format!("inspect ROM source directory: {error}"))?;
        if metadata_is_link_or_reparse(&metadata) || !metadata.is_dir() {
            return Err("ROM source directory must be a regular directory".to_string());
        }
        let reader = SourceTreeReader::open(root).map_err(|error| error.to_string())?;
        let root_identity =
            source_directory_identity(&reader.root).map_err(|error| error.to_string())?;
        let root = root
            .canonicalize()
            .map_err(|error| format!("resolve ROM source directory: {error}"))?;
        let entries = scan_tree(&root).map_err(|error| error.to_string())?;
        let reopened = SourceTreeReader::open(&root).map_err(|error| error.to_string())?;
        if source_directory_identity(&reopened.root).map_err(|error| error.to_string())?
            != root_identity
        {
            return Err("ROM source directory changed during review".to_string());
        }
        let reviewed = Self {
            root,
            root_identity,
            reader,
            entries,
        };
        reviewed.revalidate()?;
        Ok(reviewed)
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn entries(&self) -> &[CopyManifestEntry] {
        &self.entries
    }

    pub(crate) fn revalidate(&self) -> Result<(), String> {
        let current = SourceTreeReader::open(&self.root)
            .map_err(|error| format!("reopen reviewed ROM source: {error}"))?;
        if source_directory_identity(&current.root).map_err(|error| error.to_string())?
            != self.root_identity
            || scan_tree(&self.root).map_err(|error| error.to_string())? != self.entries
        {
            return Err("reviewed ROM source changed after review".to_string());
        }
        for entry in self
            .entries
            .iter()
            .filter(|entry| entry.kind == CopyEntryKind::File)
        {
            let mut file = self
                .reader
                .open_file(&entry.relative_path)
                .map_err(|error| error.to_string())?;
            verify_source_file(&mut file, entry)?;
        }
        Ok(())
    }

    pub(crate) fn open_file(&self, relative_path: &str) -> Result<File, String> {
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.relative_path == relative_path)
            .filter(|entry| entry.kind == CopyEntryKind::File)
            .ok_or_else(|| "ROM source entry is not in the reviewed manifest".to_string())?;
        let mut file = self
            .reader
            .open_file(relative_path)
            .map_err(|error| error.to_string())?;
        verify_source_file(&mut file, entry)?;
        Ok(file)
    }
}

fn source_directory_identity(file: &File) -> Result<String, CopyCommitError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file
            .metadata()
            .map_err(|error| CopyCommitError::Io(format!("inspect ROM source handle: {error}")))?;
        Ok(format!("{}:{}", metadata.dev(), metadata.ino()))
    }
    #[cfg(windows)]
    {
        windows_file_identity(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Err(no_follow_unavailable())
    }
}

fn source_file_identity(file: &File) -> Result<String, CopyCommitError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file
            .metadata()
            .map_err(|error| CopyCommitError::Io(format!("inspect ROM source file: {error}")))?;
        Ok(format!("{}:{}", metadata.dev(), metadata.ino()))
    }
    #[cfg(windows)]
    {
        windows_file_identity(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Err(no_follow_unavailable())
    }
}

fn verify_source_file(file: &mut File, entry: &CopyManifestEntry) -> Result<(), String> {
    let metadata = file
        .metadata()
        .map_err(|error| format!("inspect reviewed ROM source file: {error}"))?;
    if !metadata.is_file() {
        return Err("reviewed ROM source entry is no longer a regular file".to_string());
    }
    let identity = source_file_identity(file).map_err(|error| error.to_string())?;
    if entry.entry_identity.as_deref() != Some(identity.as_str()) {
        return Err("reviewed ROM source file identity changed".to_string());
    }
    let expected_digest = entry
        .sha256
        .as_deref()
        .ok_or_else(|| "reviewed ROM source file has no content digest".to_string())?;
    let cloned = file
        .try_clone()
        .map_err(|error| format!("duplicate reviewed ROM source file: {error}"))?;
    let actual_digest = hash_open_file(cloned).map_err(|error| error.to_string())?;
    if actual_digest != expected_digest {
        return Err("reviewed ROM source content changed".to_string());
    }
    use std::io::Seek;
    file.seek(std::io::SeekFrom::Start(0))
        .map_err(|error| format!("rewind reviewed ROM source file: {error}"))?;
    Ok(())
}

#[cfg(unix)]
struct SelectedRootMutator {
    root: std::fs::File,
}

#[cfg(unix)]
impl SelectedRootMutator {
    #[cfg(test)]
    fn open(selected_root: &Path) -> Result<Self, CopyCommitError> {
        let canonical = fs::canonicalize(selected_root)
            .map_err(|error| CopyCommitError::Io(format!("resolve selected root: {error}")))?;
        Ok(Self {
            root: open_absolute_directory_nofollow(&canonical)?,
        })
    }

    fn open_or_create(fake_root: &Path, selected_root: &Path) -> Result<Self, CopyCommitError> {
        let relative = selected_root.strip_prefix(fake_root).map_err(|_| {
            CopyCommitError::Rejected("selected root escaped the fake device root".to_string())
        })?;
        let components = normal_components(relative)?;
        if components.is_empty() {
            return Err(CopyCommitError::Rejected(
                "selected root cannot be the fake device root".to_string(),
            ));
        }

        let canonical_fake_root = fs::canonicalize(fake_root)
            .map_err(|error| CopyCommitError::Io(format!("resolve fake device root: {error}")))?;
        let mut current = open_absolute_directory_nofollow(&canonical_fake_root)?;
        for component in components {
            let name = component_cstring(component)?;
            let mkdir_result = unsafe { libc::mkdirat(current.as_raw_fd(), name.as_ptr(), 0o755) };
            if mkdir_result != 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(CopyCommitError::Io(format!(
                        "create selected-root component: {error}"
                    )));
                }
            }
            let next = open_child_directory(current.as_raw_fd(), &name).map_err(|error| {
                CopyCommitError::Rejected(format!(
                    "selected-root component is not a no-follow directory: {error}"
                ))
            })?;
            current = next;
        }
        Ok(Self { root: current })
    }

    fn scan_tree(&self) -> Result<Vec<CopyManifestEntry>, CopyCommitError> {
        fn visit(
            directory_fd: std::os::fd::RawFd,
            prefix: &str,
            entries: &mut Vec<CopyManifestEntry>,
        ) -> Result<(), CopyCommitError> {
            // openat(".") creates an independent directory stream offset.
            let duplicate = unsafe {
                libc::openat(
                    directory_fd,
                    c".".as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if duplicate < 0 {
                return Err(CopyCommitError::Io(format!(
                    "duplicate selected-root directory: {}",
                    std::io::Error::last_os_error()
                )));
            }
            let stream = unsafe { libc::fdopendir(duplicate) };
            if stream.is_null() {
                unsafe { libc::close(duplicate) };
                return Err(CopyCommitError::Io(format!(
                    "read selected-root directory: {}",
                    std::io::Error::last_os_error()
                )));
            }

            let mut children = Vec::new();
            loop {
                unsafe { *errno_location() = 0 };
                let entry = unsafe { libc::readdir(stream) };
                if entry.is_null() {
                    let error = std::io::Error::last_os_error();
                    if error.raw_os_error().is_some_and(|code| code != 0) {
                        unsafe { libc::closedir(stream) };
                        return Err(CopyCommitError::Io(format!(
                            "read selected-root directory entry: {error}"
                        )));
                    }
                    break;
                }
                let name_bytes =
                    unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()).to_bytes() };
                if name_bytes == b"." || name_bytes == b".." {
                    continue;
                }
                let name = match std::str::from_utf8(name_bytes) {
                    Ok(name) => name,
                    Err(_) => {
                        unsafe { libc::closedir(stream) };
                        return Err(CopyCommitError::Rejected(
                            "selected tree contains a non-UTF-8 path component".to_string(),
                        ));
                    }
                };
                children.push(name.to_string());
            }
            unsafe { libc::closedir(stream) };
            children.sort();

            for name in children {
                let component = component_cstring(std::ffi::OsStr::new(&name))?;
                let mut metadata = unsafe { std::mem::zeroed::<libc::stat>() };
                if unsafe {
                    libc::fstatat(
                        directory_fd,
                        component.as_ptr(),
                        &mut metadata,
                        libc::AT_SYMLINK_NOFOLLOW,
                    )
                } != 0
                {
                    return Err(CopyCommitError::Stale(format!(
                        "selected entry changed during inspection: {}",
                        std::io::Error::last_os_error()
                    )));
                }
                let relative = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}/{name}")
                };
                if metadata.st_mode & libc::S_IFMT == libc::S_IFLNK {
                    return Err(CopyCommitError::Rejected(format!(
                        "selected tree contains a symbolic link: {relative}"
                    )));
                }
                if metadata.st_mode & libc::S_IFMT == libc::S_IFDIR {
                    entries.push(CopyManifestEntry {
                        relative_path: relative.clone(),
                        kind: CopyEntryKind::Directory,
                        sha256: None,
                        entry_identity: Some(format!("{}:{}", metadata.st_dev, metadata.st_ino)),
                    });
                    let child =
                        open_child_directory(directory_fd, &component).map_err(|error| {
                            CopyCommitError::Stale(format!(
                                "selected directory changed during inspection: {error}"
                            ))
                        })?;
                    visit(child.as_raw_fd(), &relative, entries)?;
                } else if metadata.st_mode & libc::S_IFMT == libc::S_IFREG {
                    let file = open_child_file(directory_fd, &component).map_err(|error| {
                        CopyCommitError::Stale(format!(
                            "selected file changed during inspection: {error}"
                        ))
                    })?;
                    entries.push(CopyManifestEntry {
                        relative_path: relative,
                        kind: CopyEntryKind::File,
                        sha256: Some(hash_open_file(file)?),
                        entry_identity: Some(format!("{}:{}", metadata.st_dev, metadata.st_ino)),
                    });
                } else {
                    return Err(CopyCommitError::Rejected(format!(
                        "selected tree contains an unsupported object: {relative}"
                    )));
                }
            }
            Ok(())
        }

        let mut entries = Vec::new();
        visit(self.root.as_raw_fd(), "", &mut entries)?;
        entries.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
        Ok(entries)
    }

    fn ensure_directory(&self, relative_path: &str) -> Result<(), CopyCommitError> {
        let parts = relative_components(relative_path)?;
        let mut current = self
            .root
            .try_clone()
            .map_err(|error| CopyCommitError::Io(format!("duplicate selected root: {error}")))?;
        for component in parts {
            let name = component_cstring(component)?;
            let result = unsafe { libc::mkdirat(current.as_raw_fd(), name.as_ptr(), 0o755) };
            if result != 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(CopyCommitError::Io(format!(
                        "create selected directory {relative_path}: {error}"
                    )));
                }
            }
            current = open_child_directory(current.as_raw_fd(), &name).map_err(|error| {
                CopyCommitError::Stale(format!(
                    "selected directory {relative_path} is not a no-follow directory: {error}"
                ))
            })?;
        }
        Ok(())
    }

    fn remove_file(&self, relative_path: &str) -> Result<(), CopyCommitError> {
        self.remove_entry(relative_path, false)
    }

    fn remove_directory(&self, relative_path: &str) -> Result<(), CopyCommitError> {
        self.remove_entry(relative_path, true)
    }

    fn remove_entry(&self, relative_path: &str, directory: bool) -> Result<(), CopyCommitError> {
        let (parent, name) = self.open_parent(relative_path)?;
        let mut metadata = unsafe { std::mem::zeroed::<libc::stat>() };
        if unsafe {
            libc::fstatat(
                parent.as_raw_fd(),
                name.as_ptr(),
                &mut metadata,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(CopyCommitError::Stale(format!(
                "reviewed deletion {relative_path}: {}",
                std::io::Error::last_os_error()
            )));
        }
        let expected_type = if directory {
            libc::S_IFDIR
        } else {
            libc::S_IFREG
        };
        if metadata.st_mode & libc::S_IFMT != expected_type {
            return Err(CopyCommitError::Stale(format!(
                "reviewed deletion changed type: {relative_path}"
            )));
        }
        let flags = if directory { libc::AT_REMOVEDIR } else { 0 };
        if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), flags) } != 0 {
            return Err(CopyCommitError::Io(format!(
                "remove reviewed entry {relative_path}: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(())
    }

    fn publish_file(
        &self,
        source_tree: &SourceTreeReader,
        relative_path: &str,
        expected_sha256: &str,
    ) -> Result<(), std::io::Error> {
        let (parent, name) = self
            .open_parent(relative_path)
            .map_err(copy_commit_error_to_io)?;
        let mut source_file = source_tree
            .open_file(relative_path)
            .map_err(copy_commit_error_to_io)?;
        let mut target = None;
        let mut temporary_name = None;
        for attempt in 0..32u32 {
            let candidate = CString::new(format!(".emuchef-copy-{}-{attempt}", std::process::id()))
                .map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid temp name")
                })?;
            let descriptor = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    candidate.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600,
                )
            };
            if descriptor >= 0 {
                target = Some(unsafe { std::fs::File::from_raw_fd(descriptor) });
                temporary_name = Some(candidate);
                break;
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(error);
            }
        }
        let mut target = target.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "temporary name exhausted",
            )
        })?;
        let temporary_name = temporary_name.expect("temporary name accompanies open file");
        let copy_result = copy_reviewed_file(
            &mut source_file,
            &mut target,
            expected_sha256,
            relative_path,
        )
        .map_err(copy_commit_error_to_io)
        .and_then(|_| target.sync_all());
        if let Err(error) = copy_result {
            unsafe { libc::unlinkat(parent.as_raw_fd(), temporary_name.as_ptr(), 0) };
            return Err(error);
        }
        drop(target);
        if unsafe {
            libc::renameat(
                parent.as_raw_fd(),
                temporary_name.as_ptr(),
                parent.as_raw_fd(),
                name.as_ptr(),
            )
        } != 0
        {
            let error = std::io::Error::last_os_error();
            unsafe { libc::unlinkat(parent.as_raw_fd(), temporary_name.as_ptr(), 0) };
            return Err(error);
        }
        if unsafe { libc::fsync(parent.as_raw_fd()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn open_parent(
        &self,
        relative_path: &str,
    ) -> Result<(std::fs::File, CString), CopyCommitError> {
        let components = relative_components(relative_path)?;
        let (leaf, parents) = components.split_last().ok_or_else(|| {
            CopyCommitError::Rejected(format!("unsafe selected relative path {relative_path:?}"))
        })?;
        let mut current = self
            .root
            .try_clone()
            .map_err(|error| CopyCommitError::Io(format!("duplicate selected root: {error}")))?;
        for component in parents {
            let name = component_cstring(component)?;
            current = open_child_directory(current.as_raw_fd(), &name).map_err(|error| {
                CopyCommitError::Stale(format!(
                    "selected path parent changed for {relative_path}: {error}"
                ))
            })?;
        }
        Ok((current, component_cstring(leaf)?))
    }
}

#[cfg(unix)]
fn open_absolute_directory_nofollow(path: &Path) -> Result<std::fs::File, CopyCommitError> {
    use std::os::fd::{AsRawFd, FromRawFd};

    if !path.is_absolute() {
        return Err(CopyCommitError::Rejected(
            "selected root must be absolute".to_string(),
        ));
    }
    let root = CString::new("/").expect("root path has no NUL");
    let root_descriptor = unsafe {
        libc::open(
            root.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_descriptor < 0 {
        return Err(CopyCommitError::Io(format!(
            "open filesystem root: {}",
            std::io::Error::last_os_error()
        )));
    }
    let mut current = unsafe { std::fs::File::from_raw_fd(root_descriptor) };
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => {
                let name = component_cstring(name)?;
                current = open_child_directory(current.as_raw_fd(), &name).map_err(|error| {
                    CopyCommitError::Rejected(format!(
                        "selected root crosses a non-directory or symbolic link: {error}"
                    ))
                })?;
            }
            _ => {
                return Err(CopyCommitError::Rejected(
                    "selected root contains a non-normal component".to_string(),
                ));
            }
        }
    }
    Ok(current)
}

#[cfg(unix)]
fn open_child_directory(
    parent: std::os::fd::RawFd,
    name: &CString,
) -> std::io::Result<std::fs::File> {
    use std::os::fd::FromRawFd;

    let descriptor = unsafe {
        libc::openat(
            parent,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if descriptor < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(unsafe { std::fs::File::from_raw_fd(descriptor) })
    }
}

#[cfg(unix)]
fn open_child_file(parent: std::os::fd::RawFd, name: &CString) -> std::io::Result<std::fs::File> {
    use std::os::fd::FromRawFd;

    let descriptor = unsafe {
        libc::openat(
            parent,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if descriptor < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(unsafe { std::fs::File::from_raw_fd(descriptor) })
    }
}

#[cfg(any(unix, windows))]
fn relative_components(path: &str) -> Result<Vec<&std::ffi::OsStr>, CopyCommitError> {
    let path = Path::new(path);
    normal_components(path)
}

#[cfg(any(unix, windows))]
fn normal_components(path: &Path) -> Result<Vec<&std::ffi::OsStr>, CopyCommitError> {
    let mut components = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => components.push(name),
            _ => {
                return Err(CopyCommitError::Rejected(
                    "selected-root-relative path contains a non-normal component".to_string(),
                ));
            }
        }
    }
    Ok(components)
}

#[cfg(unix)]
fn component_cstring(component: &std::ffi::OsStr) -> Result<CString, CopyCommitError> {
    use std::os::unix::ffi::OsStrExt;
    CString::new(component.as_bytes())
        .map_err(|_| CopyCommitError::Rejected("selected path contains a NUL byte".to_string()))
}

fn hash_open_file(mut file: std::fs::File) -> Result<String, CopyCommitError> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|error| CopyCommitError::Io(format!("read selected file: {error}")))?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(hex_digest(&hasher.finalize()))
}

fn copy_commit_error_to_io(error: CopyCommitError) -> std::io::Error {
    std::io::Error::other(error.to_string())
}

#[cfg(all(unix, any(target_os = "linux", target_os = "android")))]
unsafe fn errno_location() -> *mut libc::c_int {
    libc::__errno_location()
}

#[cfg(target_os = "macos")]
unsafe fn errno_location() -> *mut libc::c_int {
    libc::__error()
}

#[cfg(windows)]
struct SelectedRootMutator {
    root: File,
}

#[cfg(windows)]
impl SelectedRootMutator {
    #[cfg(test)]
    fn open(selected_root: &Path) -> Result<Self, CopyCommitError> {
        Ok(Self {
            root: open_absolute_directory_nofollow_windows(selected_root)?,
        })
    }

    fn open_or_create(fake_root: &Path, selected_root: &Path) -> Result<Self, CopyCommitError> {
        let relative = selected_root.strip_prefix(fake_root).map_err(|_| {
            CopyCommitError::Rejected("selected root escaped the fake device root".to_string())
        })?;
        let components = normal_components(relative)?;
        if components.is_empty() {
            return Err(CopyCommitError::Rejected(
                "selected root cannot be the fake device root".to_string(),
            ));
        }
        let mut current = open_absolute_directory_nofollow_windows(fake_root)?;
        for component in components {
            match cap_primitives::fs::create_dir(
                &current,
                Path::new(component),
                &cap_primitives::fs::DirOptions::new(),
            ) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(CopyCommitError::Io(format!(
                        "create selected-root component: {error}"
                    )));
                }
            }
            current = open_child_directory_windows(&current, component).map_err(|error| {
                CopyCommitError::Rejected(format!(
                    "selected-root component is not a no-reparse directory: {error}"
                ))
            })?;
        }
        Ok(Self { root: current })
    }

    fn scan_tree(&self) -> Result<Vec<CopyManifestEntry>, CopyCommitError> {
        fn visit(
            directory: &File,
            prefix: &str,
            entries: &mut Vec<CopyManifestEntry>,
        ) -> Result<(), CopyCommitError> {
            let mut names = Vec::new();
            for entry in cap_primitives::fs::read_base_dir(directory).map_err(|error| {
                CopyCommitError::Io(format!("read selected-root directory: {error}"))
            })? {
                let entry = entry.map_err(|error| {
                    CopyCommitError::Io(format!("read selected-root directory entry: {error}"))
                })?;
                let name = entry.file_name();
                let name_text = name.to_str().map(str::to_owned).ok_or_else(|| {
                    CopyCommitError::Rejected(
                        "selected tree contains a non-UTF-8 path component".to_string(),
                    )
                })?;
                names.push((
                    name,
                    name_text,
                    entry.file_type().map_err(|error| {
                        CopyCommitError::Io(format!("inspect selected-root entry: {error}"))
                    })?,
                ));
            }
            names.sort_by(|left, right| left.1.cmp(&right.1));

            for (name, name_text, file_type) in names {
                if file_type.is_symlink() {
                    return Err(CopyCommitError::Rejected(format!(
                        "selected tree contains a reparse point: {prefix}{name_text}"
                    )));
                }
                let relative = if prefix.is_empty() {
                    name_text.clone()
                } else {
                    format!("{prefix}/{name_text}")
                };
                if file_type.is_dir() {
                    let child = open_child_directory_windows(directory, &name).map_err(|error| {
                        CopyCommitError::Rejected(format!(
                            "selected directory is a reparse point or changed during inspection: {relative}: {error}"
                        ))
                    })?;
                    entries.push(CopyManifestEntry {
                        relative_path: relative.clone(),
                        kind: CopyEntryKind::Directory,
                        sha256: None,
                        entry_identity: Some(windows_file_identity(&child)?),
                    });
                    visit(&child, &relative, entries)?;
                } else if file_type.is_file() {
                    let file = open_child_file_windows(directory, &name).map_err(|error| {
                        CopyCommitError::Rejected(format!(
                            "selected file is a reparse point or changed during inspection: {relative}: {error}"
                        ))
                    })?;
                    entries.push(CopyManifestEntry {
                        relative_path: relative,
                        kind: CopyEntryKind::File,
                        sha256: Some(hash_open_file(file.try_clone().map_err(|error| {
                            CopyCommitError::Io(format!("duplicate selected file: {error}"))
                        })?)?),
                        entry_identity: Some(windows_file_identity(&file)?),
                    });
                } else {
                    return Err(CopyCommitError::Rejected(format!(
                        "selected tree contains an unsupported object: {relative}"
                    )));
                }
            }
            Ok(())
        }

        let mut entries = Vec::new();
        visit(&self.root, "", &mut entries)?;
        entries.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
        Ok(entries)
    }

    fn ensure_directory(&self, relative_path: &str) -> Result<(), CopyCommitError> {
        let mut current = self
            .root
            .try_clone()
            .map_err(|error| CopyCommitError::Io(format!("duplicate selected root: {error}")))?;
        for component in relative_components(relative_path)? {
            match cap_primitives::fs::create_dir(
                &current,
                Path::new(component),
                &cap_primitives::fs::DirOptions::new(),
            ) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(CopyCommitError::Io(format!(
                        "create selected directory {relative_path}: {error}"
                    )));
                }
            }
            current = open_child_directory_windows(&current, component).map_err(|error| {
                CopyCommitError::Stale(format!(
                    "selected directory {relative_path} is not a no-reparse directory: {error}"
                ))
            })?;
        }
        Ok(())
    }

    fn remove_file(&self, relative_path: &str) -> Result<(), CopyCommitError> {
        self.remove_entry(relative_path, false)
    }

    fn remove_directory(&self, relative_path: &str) -> Result<(), CopyCommitError> {
        self.remove_entry(relative_path, true)
    }

    fn remove_entry(&self, relative_path: &str, directory: bool) -> Result<(), CopyCommitError> {
        let (parent, name) = self.open_parent(relative_path)?;
        let entry_path = Path::new(&name);
        let metadata =
            cap_primitives::fs::stat(&parent, entry_path, cap_primitives::fs::FollowSymlinks::No)
                .map_err(|error| {
                CopyCommitError::Stale(format!("reviewed deletion {relative_path}: {error}"))
            })?;
        if metadata.is_symlink()
            || metadata.is_dir() != directory
            || metadata.is_file() == directory
        {
            return Err(CopyCommitError::Stale(format!(
                "reviewed deletion changed type or became a reparse point: {relative_path}"
            )));
        }
        let result = if directory {
            cap_primitives::fs::remove_dir(&parent, entry_path)
        } else {
            cap_primitives::fs::remove_file(&parent, entry_path)
        };
        result.map_err(|error| {
            CopyCommitError::Io(format!("remove reviewed entry {relative_path}: {error}"))
        })
    }

    fn publish_file(
        &self,
        source_tree: &SourceTreeReader,
        relative_path: &str,
        expected_sha256: &str,
    ) -> Result<(), std::io::Error> {
        let (parent, name) = self
            .open_parent(relative_path)
            .map_err(copy_commit_error_to_io)?;
        let mut source_file = source_tree
            .open_file(relative_path)
            .map_err(copy_commit_error_to_io)?;
        let mut options = cap_primitives::fs::OpenOptions::new();
        options.write(true).create_new(true);
        use cap_fs_ext::OpenOptionsFollowExt;
        options.follow(cap_primitives::fs::FollowSymlinks::No);
        let mut temporary = None;
        let mut temporary_name = None;
        for attempt in 0..32u32 {
            let candidate = format!(".emuchef-copy-{}-{attempt}", std::process::id());
            match cap_primitives::fs::open(&parent, Path::new(&candidate), &options) {
                Ok(file) => {
                    temporary = Some(file);
                    temporary_name = Some(candidate);
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        let mut target = temporary.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "temporary name exhausted",
            )
        })?;
        if windows_handle_is_reparse_or_wrong_type(&target, false)? {
            return Err(std::io::Error::other(
                "temporary destination is a reparse point or not a regular file",
            ));
        }
        let temporary_name = temporary_name.expect("temporary name accompanies its handle");
        let copy_result = copy_reviewed_file(
            &mut source_file,
            &mut target,
            expected_sha256,
            relative_path,
        )
        .map_err(copy_commit_error_to_io)
        .and_then(|_| target.sync_all());
        if let Err(error) = copy_result {
            let _ = cap_primitives::fs::remove_file(&parent, Path::new(&temporary_name));
            return Err(error);
        }
        drop(target);
        if let Err(error) = cap_primitives::fs::rename(
            &parent,
            Path::new(&temporary_name),
            &parent,
            Path::new(&name),
        ) {
            let _ = cap_primitives::fs::remove_file(&parent, Path::new(&temporary_name));
            return Err(error);
        }
        parent.sync_all()?;
        Ok(())
    }

    fn open_parent(
        &self,
        relative_path: &str,
    ) -> Result<(File, std::ffi::OsString), CopyCommitError> {
        let components = relative_components(relative_path)?;
        let (leaf, parents) = components.split_last().ok_or_else(|| {
            CopyCommitError::Rejected(format!("unsafe selected relative path {relative_path:?}"))
        })?;
        let mut current = self
            .root
            .try_clone()
            .map_err(|error| CopyCommitError::Io(format!("duplicate selected root: {error}")))?;
        for component in parents {
            current = open_child_directory_windows(&current, component).map_err(|error| {
                CopyCommitError::Stale(format!(
                    "selected path parent changed for {relative_path}: {error}"
                ))
            })?;
        }
        Ok((current, (*leaf).to_os_string()))
    }
}

#[cfg(windows)]
fn no_follow_unavailable() -> CopyCommitError {
    CopyCommitError::Rejected("Windows no-reparse filesystem access is unavailable".to_string())
}

#[cfg(not(any(unix, windows)))]
struct SelectedRootMutator;

#[cfg(not(any(unix, windows)))]
impl SelectedRootMutator {
    fn open(_selected_root: &Path) -> Result<Self, CopyCommitError> {
        Err(no_follow_unavailable())
    }

    fn open_or_create(_fake_root: &Path, _selected_root: &Path) -> Result<Self, CopyCommitError> {
        Err(no_follow_unavailable())
    }

    fn scan_tree(&self) -> Result<Vec<CopyManifestEntry>, CopyCommitError> {
        Err(no_follow_unavailable())
    }

    fn ensure_directory(&self, _relative_path: &str) -> Result<(), CopyCommitError> {
        Err(no_follow_unavailable())
    }

    fn remove_file(&self, _relative_path: &str) -> Result<(), CopyCommitError> {
        Err(no_follow_unavailable())
    }

    fn remove_directory(&self, _relative_path: &str) -> Result<(), CopyCommitError> {
        Err(no_follow_unavailable())
    }

    fn publish_file(
        &self,
        _source: &SourceTreeReader,
        _relative_path: &str,
        _expected_sha256: &str,
    ) -> Result<(), std::io::Error> {
        Err(std::io::Error::other(no_follow_unavailable().to_string()))
    }
}

#[cfg(not(any(unix, windows)))]
fn no_follow_unavailable() -> CopyCommitError {
    CopyCommitError::Rejected(
        "selected-root mutation requires an openat no-follow filesystem primitive".to_string(),
    )
}

fn selected_path(root: &Path, device_path: &str) -> Result<PathBuf, CopyCommitError> {
    let mut selected = root.to_path_buf();
    for part in android_destination_components(device_path)? {
        if cfg!(windows) && part.ends_with(['.', ' ']) {
            return Err(CopyCommitError::Rejected(
                "Android path cannot be mapped without aliasing on the host".into(),
            ));
        }
        selected.push(part);
    }
    Ok(selected)
}

fn validate_path_binding(root: &Path, selected: &Path) -> Result<(), CopyCommitError> {
    let root_metadata = fs::symlink_metadata(root)
        .map_err(|error| CopyCommitError::Io(format!("inspect fake root: {error}")))?;
    if metadata_is_link_or_reparse(&root_metadata) {
        return Err(CopyCommitError::Rejected(
            "fake device root is a symbolic link or reparse point".to_string(),
        ));
    }
    let relative = selected.strip_prefix(root).map_err(|_| {
        CopyCommitError::Rejected("selected destination escaped the fake device root".to_string())
    })?;
    let mut current = root.to_path_buf();
    if fs::symlink_metadata(root)
        .map_err(|error| CopyCommitError::Io(format!("inspect fake root: {error}")))?
        .file_type()
        .is_symlink()
    {
        return Err(CopyCommitError::Rejected(
            "fake device root is a symbolic link".to_string(),
        ));
    }
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(CopyCommitError::Rejected(
                "selected destination contains a non-normal path component".to_string(),
            ));
        };
        current.push(name);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata_is_link_or_reparse(&metadata) => {
                return Err(CopyCommitError::Rejected(format!(
                    "selected destination crosses a symbolic link: {}",
                    current.display()
                )));
            }
            Ok(metadata) if current != selected && !metadata.is_dir() => {
                return Err(CopyCommitError::Rejected(format!(
                    "selected destination parent is not a directory: {}",
                    current.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => {
                return Err(CopyCommitError::Io(format!(
                    "inspect selected path: {error}"
                )))
            }
        }
    }
    Ok(())
}

fn ensure_fake_directory_under_root(
    root: &Path,
    destination: &Path,
) -> Result<(), CopyCommitError> {
    let relative = destination.strip_prefix(root).map_err(|_| {
        CopyCommitError::Rejected("fake Setup Location escaped its sandbox root".to_string())
    })?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(CopyCommitError::Rejected(
                "fake Setup Location contains an invalid path component".to_string(),
            ));
        };
        current.push(name);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(CopyCommitError::Rejected(
                    "fake Setup Location volume root is not a safe directory".to_string(),
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current).map_err(|error| {
                    CopyCommitError::Io(format!("create simulated volume root: {error}"))
                })?;
            }
            Err(error) => {
                return Err(CopyCommitError::Io(format!(
                    "inspect simulated volume root: {error}"
                )));
            }
        }
    }
    Ok(())
}

fn fake_setup_path_binding(path: &Path) -> Result<String, CopyCommitError> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        CopyCommitError::Io(format!("inspect fake Setup Location anchor: {error}"))
    })?;
    if metadata_is_link_or_reparse(&metadata) || !metadata.is_dir() {
        return Err(CopyCommitError::Rejected(
            "fake Setup Location anchor is not a non-symlink directory".to_string(),
        ));
    }
    let canonical = fs::canonicalize(path).map_err(|error| {
        CopyCommitError::Io(format!("resolve fake Setup Location anchor: {error}"))
    })?;
    let selected_identity =
        filesystem_identity(&metadata).unwrap_or_else(|| "host-path".to_string());
    let parent_identity = path
        .parent()
        .and_then(|parent| fs::metadata(parent).ok())
        .and_then(|metadata| filesystem_identity(&metadata))
        .unwrap_or_else(|| "host-parent".to_string());
    Ok(format!(
        "{}|parent:{}|selected:{}",
        canonical.display(),
        parent_identity,
        selected_identity
    ))
}

fn scan_tree(root: &Path) -> Result<Vec<CopyManifestEntry>, CopyCommitError> {
    match fs::symlink_metadata(root) {
        Ok(metadata) if metadata_is_link_or_reparse(&metadata) => {
            return Err(CopyCommitError::Rejected(format!(
                "tree root is a symbolic link: {}",
                root.display()
            )));
        }
        Ok(metadata) if !metadata.is_dir() => {
            return Err(CopyCommitError::Rejected(format!(
                "tree root is not a directory: {}",
                root.display()
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(CopyCommitError::Io(format!("inspect tree root: {error}"))),
    }

    fn visit(
        root: &Path,
        current: &Path,
        entries: &mut Vec<CopyManifestEntry>,
    ) -> Result<(), CopyCommitError> {
        let mut children = fs::read_dir(current)
            .map_err(|error| {
                CopyCommitError::Io(format!("read tree {}: {error}", current.display()))
            })?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| CopyCommitError::Io(format!("read tree entry: {error}")))?;
        children.sort_by_key(|entry| entry.file_name());
        for child in children {
            let path = child.path();
            let relative = checked_relative(path.strip_prefix(root).map_err(|_| {
                CopyCommitError::Rejected("tree entry escaped its selected root".to_string())
            })?)?;
            let file_type = child
                .file_type()
                .map_err(|error| CopyCommitError::Io(format!("inspect {relative}: {error}")))?;
            if file_type.is_symlink() {
                return Err(CopyCommitError::Rejected(format!(
                    "tree contains a symbolic link: {relative}"
                )));
            }
            let metadata = fs::symlink_metadata(&path)
                .map_err(|error| CopyCommitError::Io(format!("inspect {relative}: {error}")))?;
            if metadata_is_link_or_reparse(&metadata) {
                return Err(CopyCommitError::Rejected(format!(
                    "tree contains a reparse point: {relative}"
                )));
            }
            let entry_identity = filesystem_identity(&metadata);
            if file_type.is_dir() {
                entries.push(CopyManifestEntry {
                    relative_path: relative,
                    kind: CopyEntryKind::Directory,
                    sha256: None,
                    entry_identity,
                });
                visit(root, &path, entries)?;
            } else if file_type.is_file() {
                entries.push(CopyManifestEntry {
                    relative_path: relative,
                    kind: CopyEntryKind::File,
                    sha256: Some(hash_file(&path)?),
                    entry_identity,
                });
            } else {
                return Err(CopyCommitError::Rejected(format!(
                    "tree contains an unsupported object: {relative}"
                )));
            }
        }
        Ok(())
    }

    let mut entries = Vec::new();
    visit(root, root, &mut entries)?;
    entries.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    Ok(entries)
}

fn checked_relative(path: &Path) -> Result<String, CopyCommitError> {
    let mut components = Vec::new();
    for component in path.components() {
        let Component::Normal(name) = component else {
            return Err(CopyCommitError::Rejected(
                "manifest path contains traversal or root components".to_string(),
            ));
        };
        let name = name.to_str().ok_or_else(|| {
            CopyCommitError::Rejected("manifest path is not valid UTF-8".to_string())
        })?;
        if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']) {
            return Err(CopyCommitError::Rejected(format!(
                "manifest path contains an unsafe component {name:?}"
            )));
        }
        components.push(name);
    }
    if components.is_empty() {
        return Err(CopyCommitError::Rejected(
            "manifest path is empty".to_string(),
        ));
    }
    Ok(components.join("/"))
}

fn checked_child(root: &Path, relative_path: &str) -> Result<PathBuf, CopyCommitError> {
    let mut child = root.to_path_buf();
    for component in Path::new(relative_path).components() {
        let Component::Normal(name) = component else {
            return Err(CopyCommitError::Rejected(format!(
                "unsafe reviewed relative path {relative_path:?}"
            )));
        };
        child.push(name);
    }
    if child.strip_prefix(root).is_err() || child == root {
        return Err(CopyCommitError::Rejected(format!(
            "reviewed path escaped its selected tree: {relative_path:?}"
        )));
    }
    Ok(child)
}

fn materialize_simulation_destination(request: &CopyCommitRequest) -> Result<(), CopyCommitError> {
    validate_manifest(&request.destination_manifest)?;
    validate_path_binding(&request.fake_device_root, &request.selected_root)?;

    let existing = if request.selected_root.exists() {
        scan_tree(&request.selected_root)?
    } else {
        fs::create_dir_all(&request.selected_root).map_err(|error| {
            CopyCommitError::Io(format!(
                "create simulation destination {}: {error}",
                request.selected_root.display()
            ))
        })?;
        Vec::new()
    };
    if existing == request.destination_manifest {
        validate_path_binding(&request.fake_device_root, &request.selected_root)?;
        return Ok(());
    }
    if !existing.is_empty() {
        return Err(CopyCommitError::Stale(
            "simulation destination differs from the reviewed ordered state".to_string(),
        ));
    }
    validate_path_binding(&request.fake_device_root, &request.selected_root)?;

    let mut entries = request.destination_manifest.iter().collect::<Vec<_>>();
    entries.sort_by_key(|entry| {
        (
            entry.relative_path.matches('/').count(),
            entry.relative_path.as_str(),
        )
    });
    for entry in entries {
        let path = checked_child(&request.selected_root, &entry.relative_path)?;
        match entry.kind {
            CopyEntryKind::Directory => fs::create_dir_all(&path).map_err(|error| {
                CopyCommitError::Io(format!(
                    "create simulation directory {}: {error}",
                    path.display()
                ))
            })?,
            CopyEntryKind::File => {
                let parent = path.parent().ok_or_else(|| {
                    CopyCommitError::Rejected(format!(
                        "simulation file has no parent: {}",
                        path.display()
                    ))
                })?;
                fs::create_dir_all(parent).map_err(|error| {
                    CopyCommitError::Io(format!(
                        "create simulation parent {}: {error}",
                        parent.display()
                    ))
                })?;
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .map_err(|error| {
                        CopyCommitError::Io(format!(
                            "create simulation file {}: {error}",
                            path.display()
                        ))
                    })?;
            }
        }
    }

    validate_path_binding(&request.fake_device_root, &request.selected_root)?;
    let simulation_manifest = scan_tree(&request.selected_root)?;
    let mut reviewed_shape = request
        .destination_manifest
        .iter()
        .map(|entry| (entry.relative_path.as_str(), entry.kind))
        .collect::<Vec<_>>();
    let mut simulation_shape = simulation_manifest
        .iter()
        .map(|entry| (entry.relative_path.as_str(), entry.kind))
        .collect::<Vec<_>>();
    reviewed_shape.sort_by_key(|(path, _)| *path);
    simulation_shape.sort_by_key(|(path, _)| *path);
    if simulation_shape != reviewed_shape {
        return Err(CopyCommitError::Rejected(
            "simulation baseline could not reproduce reviewed destination paths and kinds"
                .to_string(),
        ));
    }
    Ok(())
}

fn reviewed_deletions(
    operation: CopyCommitOperation,
    source: &[CopyManifestEntry],
    destination: &[CopyManifestEntry],
) -> Result<Vec<String>, CopyCommitError> {
    let source_by_path: BTreeMap<_, _> = source
        .iter()
        .map(|entry| (entry.relative_path.as_str(), entry.kind))
        .collect();
    let mut deletions = Vec::new();
    for entry in destination {
        let has_source_file_ancestor = entry
            .relative_path
            .split('/')
            .scan(String::new(), |prefix, component| {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(component);
                Some(prefix.clone())
            })
            .take_while(|prefix| prefix != &entry.relative_path)
            .any(|prefix| source_by_path.get(prefix.as_str()) == Some(&CopyEntryKind::File));
        let compatible = source_by_path.get(entry.relative_path.as_str()) == Some(&entry.kind);
        let should_delete = match operation {
            CopyCommitOperation::AddUpdate => false,
            CopyCommitOperation::Replace => true,
            CopyCommitOperation::Mirror => !compatible || has_source_file_ancestor,
        };
        if should_delete {
            deletions.push(entry.relative_path.clone());
        }
    }
    if operation == CopyCommitOperation::AddUpdate {
        validate_add_update_types(source, destination)?;
    }
    deletions.sort();
    Ok(deletions)
}

fn validate_add_update_types(
    source: &[CopyManifestEntry],
    destination: &[CopyManifestEntry],
) -> Result<(), CopyCommitError> {
    let destination_by_path: BTreeMap<_, _> = destination
        .iter()
        .map(|entry| (entry.relative_path.as_str(), entry.kind))
        .collect();
    for entry in source {
        if destination_by_path
            .get(entry.relative_path.as_str())
            .is_some_and(|existing| existing != &entry.kind)
        {
            return Err(CopyCommitError::Rejected(format!(
                "Add/Update cannot change the object kind at {:?}",
                entry.relative_path
            )));
        }
        let mut parent = Path::new(&entry.relative_path).parent();
        while let Some(parent_path) = parent {
            if parent_path.as_os_str().is_empty() {
                break;
            }
            let parent_relative = checked_relative(parent_path)?;
            if destination_by_path.get(parent_relative.as_str()) == Some(&CopyEntryKind::File) {
                return Err(CopyCommitError::Rejected(format!(
                    "Add/Update destination parent is a file: {parent_relative:?}"
                )));
            }
            parent = parent_path.parent();
        }
    }
    Ok(())
}

pub(crate) fn project_copy_destination(
    operation: CopyCommitOperation,
    source_manifest: &[CopyManifestEntry],
    destination_manifest: &[CopyManifestEntry],
) -> Result<(Vec<String>, Vec<CopyManifestEntry>), CopyCommitError> {
    let deletions = reviewed_deletions(operation, source_manifest, destination_manifest)?;
    let deleted = deletions.iter().map(String::as_str).collect::<HashSet<_>>();
    let mut destination_directory_identities = HashMap::with_capacity(destination_manifest.len());
    for entry in destination_manifest
        .iter()
        .filter(|entry| entry.kind == CopyEntryKind::Directory)
    {
        destination_directory_identities
            .entry(entry.relative_path.as_str())
            .or_insert_with(|| entry.entry_identity.clone());
    }
    let mut after = expected_manifest_for(operation, source_manifest, destination_manifest)?;
    for entry in &mut after {
        if entry.kind == CopyEntryKind::File {
            entry.entry_identity = None;
        } else if !deleted.contains(entry.relative_path.as_str()) {
            entry.entry_identity = destination_directory_identities
                .get(entry.relative_path.as_str())
                .cloned()
                .flatten();
        } else {
            entry.entry_identity = None;
        }
    }
    after.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    Ok((deletions, after))
}

pub(crate) fn manifest_matches_projection(
    expected: &[CopyManifestEntry],
    actual: &[CopyManifestEntry],
) -> bool {
    if expected.len() != actual.len() {
        return false;
    }
    let mut actual_by_path = HashMap::with_capacity(actual.len());
    for entry in actual {
        actual_by_path
            .entry(entry.relative_path.as_str())
            .or_insert(entry);
    }
    expected.iter().all(|expected_entry| {
        actual_by_path
            .get(expected_entry.relative_path.as_str())
            .is_some_and(|actual_entry| {
                actual_entry.kind == expected_entry.kind
                    && actual_entry.sha256 == expected_entry.sha256
                    && expected_entry
                        .entry_identity
                        .as_ref()
                        .is_none_or(|identity| {
                            actual_entry.entry_identity.as_ref() == Some(identity)
                        })
            })
    })
}

fn expected_manifest(
    request: &CopyCommitRequest,
) -> Result<Vec<CopyManifestEntry>, CopyCommitError> {
    expected_manifest_for(
        request.operation,
        &request.source_manifest,
        &request.destination_manifest,
    )
}

fn expected_manifest_for(
    operation: CopyCommitOperation,
    source_manifest: &[CopyManifestEntry],
    destination_manifest: &[CopyManifestEntry],
) -> Result<Vec<CopyManifestEntry>, CopyCommitError> {
    match operation {
        CopyCommitOperation::Replace | CopyCommitOperation::Mirror => Ok(source_manifest.to_vec()),
        CopyCommitOperation::AddUpdate => {
            let mut merged: BTreeMap<String, CopyManifestEntry> = destination_manifest
                .iter()
                .cloned()
                .map(|entry| (entry.relative_path.clone(), entry))
                .collect();
            for entry in source_manifest {
                merged.insert(entry.relative_path.clone(), entry.clone());
            }
            validate_add_update_types(source_manifest, destination_manifest)?;
            Ok(merged.into_values().collect())
        }
    }
}

fn mutation_entry_precondition(
    manifest: &[CopyManifestEntry],
    relative_path: &str,
) -> Result<String, CopyCommitError> {
    let Some(entry) = manifest
        .iter()
        .find(|entry| entry.relative_path == relative_path)
    else {
        return Ok("absent".to_string());
    };
    let identity = entry.entry_identity.as_deref().ok_or_else(|| {
        CopyCommitError::Rejected(format!(
            "reviewed destination entry lacks a mutation identity: {relative_path}"
        ))
    })?;
    match entry.kind {
        CopyEntryKind::Directory => Ok(format!("directory|{identity}")),
        CopyEntryKind::File => {
            let digest = entry.sha256.as_deref().ok_or_else(|| {
                CopyCommitError::Rejected(format!(
                    "reviewed destination file lacks a digest: {relative_path}"
                ))
            })?;
            Ok(format!("file|{identity}|{digest}"))
        }
    }
}

fn apply_manifest_mutation(
    manifest: &mut Vec<CopyManifestEntry>,
    source_manifest: &[CopyManifestEntry],
    mutation: &CopyCommitMutation,
) -> Result<(), CopyCommitError> {
    let (relative_path, replacement) = match mutation {
        CopyCommitMutation::RemoveFile { relative_path }
        | CopyCommitMutation::RemoveDirectory { relative_path } => (relative_path, None),
        CopyCommitMutation::EnsureDirectory { relative_path } => {
            let already_present = manifest
                .iter()
                .any(|entry| entry.relative_path == *relative_path);
            if already_present {
                return Ok(());
            }
            (
                relative_path,
                Some(CopyManifestEntry {
                    relative_path: relative_path.clone(),
                    kind: CopyEntryKind::Directory,
                    sha256: None,
                    entry_identity: None,
                }),
            )
        }
        CopyCommitMutation::PublishFile { relative_path, .. } => {
            let replacement = source_manifest
                .iter()
                .find(|entry| entry.relative_path == *relative_path)
                .cloned()
                .ok_or_else(|| {
                    CopyCommitError::Rejected(format!(
                        "published path is absent from the reviewed source manifest: {relative_path}"
                    ))
                })?;
            (relative_path, Some(replacement))
        }
    };
    manifest.retain(|entry| entry.relative_path != *relative_path);
    if let Some(replacement) = replacement {
        manifest.push(replacement);
    }
    manifest.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    Ok(())
}

fn manifest_paths(manifest: &[CopyManifestEntry]) -> Vec<String> {
    manifest
        .iter()
        .map(|entry| entry.relative_path.clone())
        .collect()
}

fn validate_manifest(manifest: &[CopyManifestEntry]) -> Result<(), CopyCommitError> {
    let mut kinds = BTreeMap::new();
    for entry in manifest {
        if checked_relative(Path::new(&entry.relative_path))? != entry.relative_path {
            return Err(CopyCommitError::Rejected(format!(
                "manifest path is not canonical: {:?}",
                entry.relative_path
            )));
        }
        if kinds
            .insert(entry.relative_path.clone(), entry.kind)
            .is_some()
        {
            return Err(CopyCommitError::Rejected(format!(
                "manifest contains duplicate path {:?}",
                entry.relative_path
            )));
        }
        match entry.kind {
            CopyEntryKind::Directory if entry.sha256.is_some() => {
                return Err(CopyCommitError::Rejected(format!(
                    "directory manifest entry has a file digest: {:?}",
                    entry.relative_path
                )));
            }
            CopyEntryKind::File => {
                let digest = entry.sha256.as_deref().ok_or_else(|| {
                    CopyCommitError::Rejected(format!(
                        "file manifest entry lacks a digest: {:?}",
                        entry.relative_path
                    ))
                })?;
                if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return Err(CopyCommitError::Rejected(format!(
                        "file manifest entry has an invalid digest: {:?}",
                        entry.relative_path
                    )));
                }
            }
            CopyEntryKind::Directory => {}
        }
    }
    for entry in manifest {
        let components = entry.relative_path.split('/').collect::<Vec<_>>();
        for length in 1..components.len() {
            let parent = components[..length].join("/");
            if kinds.get(&parent) == Some(&CopyEntryKind::File) {
                return Err(CopyCommitError::Rejected(format!(
                    "manifest path {:?} is beneath a file entry",
                    entry.relative_path
                )));
            }
        }
    }
    Ok(())
}

fn manifest_digest(manifest: &[CopyManifestEntry]) -> String {
    let mut digest = Sha256::new();
    for entry in manifest {
        digest.update(entry.relative_path.as_bytes());
        digest.update([0]);
        digest.update(format!("{:?}", entry.kind).as_bytes());
        digest.update([0]);
        if let Some(file_digest) = &entry.sha256 {
            digest.update(file_digest.as_bytes());
        }
        digest.update([0]);
        if let Some(identity) = &entry.entry_identity {
            digest.update(identity.as_bytes());
        }
        digest.update(b"\n");
    }
    hex_digest(&digest.finalize())
}

fn manifest_content_matches(
    observed: &[CopyManifestEntry],
    expected: &[CopyManifestEntry],
) -> bool {
    observed.len() == expected.len()
        && observed.iter().zip(expected).all(|(observed, expected)| {
            observed.relative_path == expected.relative_path
                && observed.kind == expected.kind
                && observed.sha256 == expected.sha256
        })
}

fn filesystem_identity(metadata: &fs::Metadata) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(format!("{}:{}", metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

fn verify_selected_entry(
    selected: &SelectedRootMutator,
    expected_manifest: &[CopyManifestEntry],
    relative_path: &str,
) -> Result<(), CopyCommitError> {
    let expected = expected_manifest
        .iter()
        .find(|entry| entry.relative_path == relative_path);
    let observed_manifest = selected.scan_tree()?;
    let observed = observed_manifest
        .iter()
        .find(|entry| entry.relative_path == relative_path);
    if observed != expected {
        return Err(CopyCommitError::Stale(format!(
            "reviewed destination entry changed after review: {relative_path}"
        )));
    }
    Ok(())
}

fn hash_file(path: &Path) -> Result<String, CopyCommitError> {
    let mut file = File::open(path)
        .map_err(|error| CopyCommitError::Io(format!("open {}: {error}", path.display())))?;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| CopyCommitError::Io(format!("read {}: {error}", path.display())))?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    Ok(hex_digest(&digest.finalize()))
}

/// Copies one opened source file and accepts the bytes only when their digest
/// still matches the reviewed manifest entry.
fn copy_reviewed_file(
    source: &mut File,
    destination: &mut File,
    expected_sha256: &str,
    relative_path: &str,
) -> Result<(), CopyCommitError> {
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = source.read(&mut buffer).map_err(|error| {
            CopyCommitError::Io(format!(
                "read reviewed source entry {relative_path}: {error}"
            ))
        })?;
        if read == 0 {
            break;
        }
        destination.write_all(&buffer[..read]).map_err(|error| {
            CopyCommitError::Io(format!(
                "write staged source entry {relative_path}: {error}"
            ))
        })?;
        digest.update(&buffer[..read]);
    }
    if hex_digest(&digest.finalize()) != expected_sha256 {
        return Err(CopyCommitError::Stale(format!(
            "reviewed source bytes changed for {relative_path}"
        )));
    }
    Ok(())
}

fn hex_digest(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active_setup_location_lease() -> Arc<SetupLocationMutationLease> {
        Arc::new(SetupLocationMutationLease::new(
            crate::storage_targets::SetupLocationExecutionLease {
                attempt_sequence: 1,
                device_handle: "device-test".to_string(),
                session_epoch: 1,
                runtime_generation: 1,
                plan_id: "plan.test".to_string(),
                plan_digest: "a".repeat(64),
            },
        ))
    }

    fn setup_location_copy_request(
        source: &Path,
        fake_root: &Path,
        lease: Arc<SetupLocationMutationLease>,
    ) -> CopyCommitRequest {
        use crate::storage_targets::{
            SetupDestinationPrecondition, StorageTargetBinding, StorageTargetVolumeKind,
        };

        let mut request = CopyCommitRequest::reviewed_directory(
            source,
            fake_root,
            "/data/user/0/fixture/assets",
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();
        request.destination_kind = CopyCommitDestinationKind::SetupLocation;
        request.destination_identity = "/storage/ABCD-1234/EmuChef/Games".to_string();
        request.destination_manifest.clear();
        request.reviewed_deletion_set.clear();
        request.destination_binding = None;
        request.setup_location_lease = Some(lease);
        request.setup_location_binding = Some(StorageTargetBinding {
            id: "location-1".to_string(),
            device_plan: "plan.test".to_string(),
            session_epoch: 1,
            name: "Games".to_string(),
            relative_path: "EmuChef/Games".to_string(),
            volume_handle: "1".repeat(32),
            volume_kind: StorageTargetVolumeKind::RemovableSd,
            mount_root: "/storage/ABCD-1234".to_string(),
            volume_identity: "2".repeat(32),
            volume_continuity: "3".repeat(32),
            observation_token: "4".repeat(32),
        });
        request.setup_destination_precondition = Some(SetupDestinationPrecondition {
            canonical_scope: "/storage/ABCD-1234/EmuChef/Games".to_string(),
            existing_anchor_path: "/storage/ABCD-1234".to_string(),
            existing_anchor_binding: "anchor-binding".to_string(),
            missing_components: vec!["EmuChef".to_string(), "Games".to_string()],
        });
        request
    }

    #[test]
    fn setup_location_created_directory_prefix_requires_matching_missing_suffix() {
        let missing = vec!["EmuChef".to_string(), "Games".to_string()];
        assert_eq!(
            setup_location_created_directory_prefix("EmuChef/Games", &missing).as_deref(),
            Some("EmuChef")
        );
        assert_eq!(
            setup_location_created_directory_prefix("EmuChef/Games", &missing[1..]).as_deref(),
            Some("EmuChef/Games")
        );
        assert!(setup_location_created_directory_prefix(
            "EmuChef/Games",
            &[
                "EmuChef".to_string(),
                "Games".to_string(),
                "Extra".to_string()
            ]
        )
        .is_none());
        assert!(
            setup_location_created_directory_prefix("EmuChef/Games", &["Other".to_string()])
                .is_none()
        );
    }

    #[test]
    fn android_destination_validation_accepts_generic_absolute_shared_paths() {
        for path in [
            "/sdcard/ROMs",
            "/storage/emulated/0/ROMs",
            "/mnt/media/ROMs",
        ] {
            validate_android_destination(path)
                .unwrap_or_else(|error| panic!("{path:?} should be accepted: {error}"));
        }
    }

    #[test]
    fn android_copy_paths_keep_device_separators_and_reject_host_prefixes() {
        let root = tempfile::tempdir().unwrap();
        let remote = android_child("/storage/ABCD-1234/EmuChef", "Game ROMs/file.bin").unwrap();
        assert_eq!(remote, "/storage/ABCD-1234/EmuChef/Game ROMs/file.bin");
        assert_eq!(
            selected_path(root.path(), &remote).unwrap(),
            root.path()
                .join("storage/ABCD-1234/EmuChef/Game ROMs/file.bin"),
        );
        for invalid in [
            "/storage/../root",
            "/storage/./root",
            "//storage/root",
            "C:/root",
            "/C:/root",
            "/storage\\root",
        ] {
            assert!(selected_path(root.path(), invalid).is_err(), "{invalid:?}");
        }
        assert!(android_child("/sdcard/EmuChef", "../outside").is_err());
        assert!(android_child("/sdcard/EmuChef", "/outside").is_err());
    }

    #[test]
    fn fake_setup_location_directory_reporting_maps_android_paths_under_the_host_root() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("source");
        let fake_root = temporary.path().join("device");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        let request =
            setup_location_copy_request(&source, &fake_root, active_setup_location_lease());
        let binding = request.setup_location_binding.as_ref().unwrap();
        let canonical_fake_root = fs::canonicalize(&fake_root).unwrap();
        let mount_root = selected_path(&canonical_fake_root, &binding.mount_root).unwrap();
        fs::create_dir_all(mount_root.join("EmuChef/Games")).unwrap();

        let (created, verified) = fake_observed_setup_location_created_directories(&request);

        assert!(verified);
        assert_eq!(created, ["EmuChef", "EmuChef/Games"]);
    }

    #[test]
    fn active_setup_location_lease_allows_reviewed_mutation_for_unchanged_binding() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("payload.bin"), b"payload").unwrap();
        let lease = active_setup_location_lease();
        let request = setup_location_copy_request(&source, &fake_root, Arc::clone(&lease));
        let reviewed_binding = request.setup_location_binding.as_ref().unwrap().clone();
        let mut device = SetupLocationVerificationFailureDevice {
            stage_root: None,
            setup_verifications: 0,
            fail_verification_at: usize::MAX,
            destination_mutations: 0,
            fail_selected_mutation_before_change: false,
            mutation_failure_cleanup: None,
            verification_pause: None,
            revoke_lease_after_first_mutation: None,
            cleanup_paths: Vec::new(),
            cleanup_fails: false,
            cleanup_timeout: false,
            destination_inspections: 0,
            fail_destination_inspection_at: None,
            unverified_destination_inspections: 0,
            destination_binding_changes_after_mutation: false,
            destination_manifest: Vec::new(),
        };

        let report = AndroidCopyCommitAdapter::new(&mut device)
            .commit(&request)
            .expect("an unchanged reviewed Setup Location should be writable");

        assert_eq!(reviewed_binding.session_epoch, 1);
        assert_eq!(reviewed_binding.volume_identity, "2".repeat(32));
        assert_eq!(reviewed_binding.volume_continuity, "3".repeat(32));
        assert_eq!(device.destination_mutations, 3);
        assert_eq!(report.outcome, CopyCommitOutcome::Succeeded, "{report:#?}");
        assert_eq!(report.destination_mutation_attempted, Some(true));
        assert_eq!(report.copied_paths, vec!["payload.bin"]);
        assert_eq!(report.created_directories, vec!["EmuChef", "EmuChef/Games"]);
        assert!(report.deleted_paths.is_empty());
        assert!(lease.acquire().is_ok());
    }

    #[test]
    fn failed_first_destination_write_with_unchanged_tree_is_not_reported_partial() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("payload.bin"), b"payload").unwrap();
        let mut request =
            setup_location_copy_request(&source, &fake_root, active_setup_location_lease());
        request
            .setup_destination_precondition
            .as_mut()
            .unwrap()
            .missing_components
            .clear();
        let expected_staged_paths = manifest_paths(&request.source_manifest);
        let before_manifest = request.destination_manifest.clone();
        let mut device = SetupLocationVerificationFailureDevice {
            stage_root: None,
            setup_verifications: 0,
            fail_verification_at: usize::MAX,
            destination_mutations: 0,
            fail_selected_mutation_before_change: true,
            mutation_failure_cleanup: None,
            revoke_lease_after_first_mutation: None,
            verification_pause: None,
            cleanup_paths: Vec::new(),
            cleanup_fails: false,
            cleanup_timeout: false,
            destination_inspections: 0,
            fail_destination_inspection_at: None,
            unverified_destination_inspections: 0,
            destination_binding_changes_after_mutation: false,
            destination_manifest: Vec::new(),
        };

        let report = AndroidCopyCommitAdapter::new(&mut device)
            .commit(&request)
            .expect("a failed first write should produce a post-inspection report");

        assert_eq!(device.destination_mutations, 1);
        assert_eq!(report.destination_mutation_attempted, Some(true));
        assert_eq!(report.before_manifest, before_manifest);
        assert_eq!(report.after_manifest, Some(before_manifest));
        assert_eq!(report.outcome, CopyCommitOutcome::NoChange);
        assert!(report.created_directories.is_empty());
        assert!(report.copied_paths.is_empty());
        assert!(report.deleted_paths.is_empty());
        assert!(report.staging_verified);
        assert_eq!(report.staged_paths, expected_staged_paths);
        assert!(report.staging_cleanup_error.is_none());
    }

    fn commit_with_destination_mutation_timeout(
        create_missing_components: bool,
        cleanup: crate::owned_process::ProcessCleanup,
    ) -> (CopyCommitReport, Arc<SetupLocationMutationLease>) {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("payload.bin"), b"payload").unwrap();
        let lease = active_setup_location_lease();
        let mut request = setup_location_copy_request(&source, &fake_root, Arc::clone(&lease));
        if !create_missing_components {
            request
                .setup_destination_precondition
                .as_mut()
                .unwrap()
                .missing_components
                .clear();
        }
        let mut device = SetupLocationVerificationFailureDevice {
            stage_root: None,
            setup_verifications: 0,
            fail_verification_at: usize::MAX,
            destination_mutations: 0,
            fail_selected_mutation_before_change: false,
            mutation_failure_cleanup: Some(cleanup),
            verification_pause: None,
            revoke_lease_after_first_mutation: None,
            cleanup_paths: Vec::new(),
            cleanup_fails: false,
            cleanup_timeout: false,
            destination_inspections: 0,
            fail_destination_inspection_at: None,
            unverified_destination_inspections: 0,
            destination_binding_changes_after_mutation: false,
            destination_manifest: Vec::new(),
        };

        let report = AndroidCopyCommitAdapter::new(&mut device)
            .commit(&request)
            .expect("uncertain destination operation should return its report");
        (report, lease)
    }

    #[test]
    fn uncertain_process_cleanup_reports_uncertain_destination_outcome() {
        let (report, _) = commit_with_destination_mutation_timeout(
            false,
            crate::owned_process::ProcessCleanup::Uncertain,
        );

        assert_eq!(report.destination_mutation_attempted, Some(true));
        assert_eq!(report.outcome, CopyCommitOutcome::Uncertain);
        assert_eq!(report.after_manifest, Some(report.before_manifest.clone()));
        assert!(report.staging_verified);
        assert!(report.staging_cleanup_error.is_none());
        assert_eq!(
            report
                .internal_device_error
                .as_ref()
                .and_then(|error| error.cleanup),
            Some(crate::owned_process::ProcessCleanup::Uncertain)
        );
    }

    #[test]
    fn lost_setup_location_response_with_confirmed_local_cleanup_stays_uncertain() {
        let (report, lease) = commit_with_destination_mutation_timeout(
            false,
            crate::owned_process::ProcessCleanup::Confirmed,
        );

        assert_eq!(report.destination_mutation_attempted, Some(true));
        assert_eq!(report.outcome, CopyCommitOutcome::Uncertain);
        assert_eq!(report.after_manifest, Some(report.before_manifest.clone()));
        assert!(report.staging_verified);
        assert!(report.staging_cleanup_error.is_none());
        assert_eq!(
            report
                .internal_device_error
                .as_ref()
                .and_then(|error| error.cleanup),
            Some(crate::owned_process::ProcessCleanup::Confirmed)
        );
        assert!(
            lease.acquire().is_err(),
            "unconfirmed remote completion must close the lease to later writers"
        );
        lease.revoke().expect("revocation closes the lease gate");
        assert!(
            lease.wait_for_idle().is_err(),
            "local child reaping cannot prove remote operation completion"
        );
    }

    #[test]
    fn uncertain_process_cleanup_keeps_setup_location_revocation_unconfirmed() {
        let (_, lease) = commit_with_destination_mutation_timeout(
            false,
            crate::owned_process::ProcessCleanup::Uncertain,
        );

        assert!(lease.acquire().is_err());
        lease.revoke().expect("revocation closes the mutation gate");
        assert!(lease.wait_for_idle().is_err());
        assert!(lease.acquire().is_err());
    }

    #[test]
    fn uncertain_cleanup_during_setup_location_creation_keeps_revocation_unconfirmed() {
        let (report, lease) = commit_with_destination_mutation_timeout(
            true,
            crate::owned_process::ProcessCleanup::Uncertain,
        );

        assert_eq!(report.outcome, CopyCommitOutcome::Uncertain);
        assert_eq!(report.destination_mutation_attempted, Some(true));
        assert!(lease.acquire().is_err());
        lease.revoke().expect("revocation closes the mutation gate");
        assert!(lease.wait_for_idle().is_err());
        assert!(lease.acquire().is_err());
    }

    #[test]
    fn setup_location_verification_failure_before_first_mutation_reports_staging_without_writes() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("payload.bin"), b"payload").unwrap();

        let request =
            setup_location_copy_request(&source, &fake_root, active_setup_location_lease());
        let expected_staged_paths = manifest_paths(&request.source_manifest);
        let mut device = SetupLocationVerificationFailureDevice {
            stage_root: None,
            setup_verifications: 0,
            fail_verification_at: 2,
            destination_mutations: 0,
            fail_selected_mutation_before_change: false,
            mutation_failure_cleanup: None,
            revoke_lease_after_first_mutation: None,
            verification_pause: None,
            cleanup_paths: Vec::new(),
            cleanup_fails: false,
            cleanup_timeout: false,
            destination_inspections: 0,
            fail_destination_inspection_at: None,
            unverified_destination_inspections: 0,
            destination_binding_changes_after_mutation: false,
            destination_manifest: Vec::new(),
        };

        let report = AndroidCopyCommitAdapter::new(&mut device)
            .commit(&request)
            .expect("verification failure should produce a truthful report");

        assert_eq!(device.destination_mutations, 0);
        assert_eq!(device.setup_verifications, 2);
        assert_eq!(report.destination_mutation_attempted, Some(false));
        assert_eq!(report.outcome, CopyCommitOutcome::NoChange);
        assert!(report.copied_paths.is_empty());
        assert!(report.deleted_paths.is_empty());
        assert!(report.staging_verified);
        assert_eq!(report.staged_paths, expected_staged_paths);
        assert!(report.staging_cleanup_error.is_none());
        assert!(!device.cleanup_paths.is_empty());
        assert_eq!(device.destination_inspections, 0);
        assert_eq!(device.unverified_destination_inspections, 0);
        assert!(report.error.is_some());
    }

    #[test]
    fn setup_location_staging_cleanup_timeout_after_verified_copy_reports_uncertain() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("payload.bin"), b"payload").unwrap();

        let lease = active_setup_location_lease();
        let request = setup_location_copy_request(&source, &fake_root, Arc::clone(&lease));
        let expected_after_manifest = request.source_manifest.clone();
        let mut device = SetupLocationVerificationFailureDevice {
            stage_root: None,
            setup_verifications: 0,
            fail_verification_at: usize::MAX,
            destination_mutations: 0,
            fail_selected_mutation_before_change: false,
            mutation_failure_cleanup: None,
            verification_pause: None,
            revoke_lease_after_first_mutation: None,
            cleanup_paths: Vec::new(),
            cleanup_fails: true,
            cleanup_timeout: true,
            destination_inspections: 0,
            fail_destination_inspection_at: None,
            unverified_destination_inspections: 0,
            destination_binding_changes_after_mutation: false,
            destination_manifest: Vec::new(),
        };

        let report = AndroidCopyCommitAdapter::new(&mut device)
            .commit(&request)
            .expect("cleanup timeout should produce a truthful report");

        assert_eq!(
            device.destination_mutations,
            report.created_directories.len() + report.copied_paths.len()
        );
        assert_eq!(report.destination_mutation_attempted, Some(true));
        assert!(!report.succeeded);
        assert_eq!(report.outcome, CopyCommitOutcome::Uncertain);
        assert!(report
            .after_manifest
            .as_deref()
            .is_some_and(|manifest| manifest_content_matches(manifest, &expected_after_manifest)));
        assert_eq!(report.copied_paths, ["payload.bin"]);
        assert!(report.staging_cleanup_error.is_some());
        assert_eq!(
            report
                .internal_device_error
                .as_ref()
                .map(|error| error.kind),
            Some(super::super::DeviceOperationKind::TimedOut)
        );

        let failure = super::super::copy_commit_report_failure(report);
        assert_eq!(
            failure.failure_kind,
            Some(super::super::StepFailureKind::OperationTimedOut)
        );
        assert_eq!(
            failure.outputs["copy_commit_report"].value["outcome"],
            serde_json::to_value(CopyCommitOutcome::Uncertain).unwrap()
        );
        assert!(lease.wait_for_idle().is_err());
    }

    #[test]
    fn tauri_session_epoch_revocation_before_worker_mutation_leaves_destination_untouched() {
        use crate::storage_targets::StorageTargetBinding;

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("payload.bin"), b"payload").unwrap();

        let lease_context = active_setup_location_lease().context().clone();
        let registry = crate::execution_session::SetupLocationLeaseRegistry::default();
        registry
            .set_runtime_generation(lease_context.runtime_generation)
            .unwrap();
        let lease = registry.activate(lease_context.clone()).unwrap();
        let request = setup_location_copy_request(&source, &fake_root, Arc::clone(&lease));
        let expected_staged_paths = manifest_paths(&request.source_manifest);
        let binding: StorageTargetBinding =
            request.setup_location_binding.as_ref().unwrap().clone();
        let tauri_session_epoch = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let verification_reached = Arc::new(std::sync::Barrier::new(2));
        let resume_worker = Arc::new(std::sync::Barrier::new(2));

        let mut device = SetupLocationVerificationFailureDevice {
            stage_root: None,
            setup_verifications: 0,
            fail_verification_at: usize::MAX,
            destination_mutations: 0,
            fail_selected_mutation_before_change: false,
            mutation_failure_cleanup: None,
            revoke_lease_after_first_mutation: None,
            verification_pause: Some((
                3,
                Arc::clone(&verification_reached),
                Arc::clone(&resume_worker),
            )),
            cleanup_paths: Vec::new(),
            cleanup_fails: false,
            cleanup_timeout: false,
            destination_inspections: 0,
            fail_destination_inspection_at: None,
            unverified_destination_inspections: 0,
            destination_binding_changes_after_mutation: false,
            destination_manifest: Vec::new(),
        };
        let worker = std::thread::spawn(move || {
            let report = AndroidCopyCommitAdapter::new(&mut device)
                .commit(&request)
                .expect("revocation before mutation should produce a report");
            (report, device)
        });

        verification_reached.wait();
        registry
            .revoke_session(&lease_context)
            .expect("Tauri session invalidation closes and drains the backend lease");
        assert!(lease.acquire().is_err());
        tauri_session_epoch.store(2, std::sync::atomic::Ordering::SeqCst);
        resume_worker.wait();
        let (report, device) = worker.join().expect("copy worker should finish");

        assert_eq!(
            tauri_session_epoch.load(std::sync::atomic::Ordering::SeqCst),
            2
        );
        assert_eq!(binding.session_epoch, 1);
        assert_eq!(binding.mount_root, "/storage/ABCD-1234");
        assert_eq!(binding.volume_identity, "2".repeat(32));
        assert_eq!(binding.volume_continuity, "3".repeat(32));
        assert_eq!(device.destination_mutations, 0);
        assert_eq!(report.destination_mutation_attempted, Some(false));
        assert!(report.copied_paths.is_empty());
        assert!(report.deleted_paths.is_empty());
        assert!(report.staging_verified);
        assert_eq!(report.staged_paths, expected_staged_paths);
        assert!(report.staging_cleanup_error.is_none());
        assert!(!device.cleanup_paths.is_empty());
        assert!(report
            .error
            .as_deref()
            .is_some_and(|message| message.contains("session authority expired")));
    }

    #[test]
    fn revoked_setup_location_lease_performs_no_destination_mutation_and_reports_stage_cleanup() {
        use crate::storage_targets::{
            SetupDestinationPrecondition, StorageTargetBinding, StorageTargetVolumeKind,
        };

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        let legacy_target = selected_path(&fake_root, "/data/user/0/fixture/assets").unwrap();
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&legacy_target).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("payload.bin"), b"payload").unwrap();

        let mut request = CopyCommitRequest::reviewed_directory(
            &source,
            &fake_root,
            "/data/user/0/fixture/assets",
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();
        request.destination_kind = CopyCommitDestinationKind::SetupLocation;
        let lease = active_setup_location_lease();
        lease.revoke().unwrap();
        request.setup_location_lease = Some(Arc::clone(&lease));
        request.destination_identity = "/storage/ABCD-1234/EmuChef".to_string();
        request.destination_manifest.clear();
        request.reviewed_deletion_set.clear();
        request.destination_binding = None;
        request.setup_location_binding = Some(StorageTargetBinding {
            id: "location-1".to_string(),
            device_plan: "plan.test".to_string(),
            session_epoch: 1,
            name: "Games".to_string(),
            relative_path: "EmuChef".to_string(),
            volume_handle: "1".repeat(32),
            volume_kind: StorageTargetVolumeKind::RemovableSd,
            mount_root: "/storage/ABCD-1234".to_string(),
            volume_identity: "2".repeat(32),
            volume_continuity: "3".repeat(32),
            observation_token: "4".repeat(32),
        });
        request.setup_destination_precondition = Some(SetupDestinationPrecondition {
            canonical_scope: "/storage/ABCD-1234/EmuChef".to_string(),
            existing_anchor_path: "/storage/ABCD-1234".to_string(),
            existing_anchor_binding: "anchor-binding".to_string(),
            missing_components: vec!["EmuChef".to_string()],
        });

        let mut device = SetupLocationVerificationFailureDevice {
            stage_root: None,
            setup_verifications: 0,
            fail_verification_at: usize::MAX,
            destination_mutations: 0,
            fail_selected_mutation_before_change: false,
            mutation_failure_cleanup: None,
            revoke_lease_after_first_mutation: None,
            verification_pause: None,
            cleanup_paths: Vec::new(),
            cleanup_fails: true,
            cleanup_timeout: false,
            destination_inspections: 0,
            fail_destination_inspection_at: None,
            unverified_destination_inspections: 0,
            destination_binding_changes_after_mutation: false,
            destination_manifest: Vec::new(),
        };
        let report = AndroidCopyCommitAdapter::new(&mut device)
            .commit(&request)
            .expect("a post-stage guard failure should produce a truthful report");

        assert_eq!(device.destination_mutations, 0);
        assert_eq!(report.destination_mutation_attempted, Some(false));
        assert_eq!(report.outcome, CopyCommitOutcome::Uncertain);
        assert!(report.copied_paths.is_empty());
        assert!(report.deleted_paths.is_empty());
        assert!(report.staging_verified);
        assert_eq!(
            report.staged_paths,
            manifest_paths(&request.source_manifest)
        );
        assert!(report
            .staging_cleanup_error
            .as_deref()
            .is_some_and(|message| message.contains("injected staging cleanup failure")));
        assert_eq!(
            device.cleanup_paths,
            [
                format!("{}/payload.bin", device.stage_root.as_deref().unwrap()),
                device.stage_root.as_deref().unwrap().to_string()
            ]
        );
        assert!(report
            .error
            .as_deref()
            .is_some_and(|message| message.contains("session authority expired")));
        lease.wait_for_idle().unwrap();
    }

    #[test]
    fn setup_location_session_revocation_between_mutations_reports_partial_and_cleans_staging() {
        use crate::storage_targets::{
            SetupDestinationPrecondition, StorageTargetBinding, StorageTargetVolumeKind,
        };

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        let legacy_target = selected_path(&fake_root, "/data/user/0/fixture/assets").unwrap();
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&legacy_target).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("payload.bin"), b"payload").unwrap();

        let mut request = CopyCommitRequest::reviewed_directory(
            &source,
            &fake_root,
            "/data/user/0/fixture/assets",
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();
        request.destination_kind = CopyCommitDestinationKind::SetupLocation;
        let lease_context = active_setup_location_lease().context().clone();
        let registry = crate::execution_session::SetupLocationLeaseRegistry::default();
        registry
            .set_runtime_generation(lease_context.runtime_generation)
            .unwrap();
        let lease = registry.activate(lease_context.clone()).unwrap();
        request.setup_location_lease = Some(Arc::clone(&lease));
        request.destination_identity = "/storage/ABCD-1234/EmuChef/Games".to_string();
        request.destination_manifest.clear();
        request.reviewed_deletion_set.clear();
        request.destination_binding = None;
        request.setup_location_binding = Some(StorageTargetBinding {
            id: "location-1".to_string(),
            device_plan: "plan.test".to_string(),
            session_epoch: 1,
            name: "Games".to_string(),
            relative_path: "EmuChef/Games".to_string(),
            volume_handle: "1".repeat(32),
            volume_kind: StorageTargetVolumeKind::RemovableSd,
            mount_root: "/storage/ABCD-1234".to_string(),
            volume_identity: "2".repeat(32),
            volume_continuity: "3".repeat(32),
            observation_token: "4".repeat(32),
        });
        request.setup_destination_precondition = Some(SetupDestinationPrecondition {
            canonical_scope: "/storage/ABCD-1234/EmuChef/Games".to_string(),
            existing_anchor_path: "/storage/ABCD-1234".to_string(),
            existing_anchor_binding: "anchor-binding".to_string(),
            missing_components: vec!["EmuChef".to_string(), "Games".to_string()],
        });

        let expected_staged_paths = manifest_paths(&request.source_manifest);
        let tauri_session_epoch = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let verification_reached = Arc::new(std::sync::Barrier::new(2));
        let resume_worker = Arc::new(std::sync::Barrier::new(2));
        let mut device = SetupLocationVerificationFailureDevice {
            stage_root: None,
            setup_verifications: 0,
            fail_verification_at: usize::MAX,
            destination_mutations: 0,
            fail_selected_mutation_before_change: false,
            mutation_failure_cleanup: None,
            revoke_lease_after_first_mutation: None,
            verification_pause: Some((
                4,
                Arc::clone(&verification_reached),
                Arc::clone(&resume_worker),
            )),
            cleanup_paths: Vec::new(),
            cleanup_fails: true,
            cleanup_timeout: false,
            destination_inspections: 0,
            fail_destination_inspection_at: None,
            unverified_destination_inspections: 0,
            destination_binding_changes_after_mutation: false,
            destination_manifest: Vec::new(),
        };
        let worker = std::thread::spawn(move || {
            let report = AndroidCopyCommitAdapter::new(&mut device)
                .commit(&request)
                .expect("revocation after one mutation should be reported");
            (report, device)
        });
        verification_reached.wait();
        registry
            .revoke_session(&lease_context)
            .expect("session revocation should close the gate between mutations");
        tauri_session_epoch.store(2, std::sync::atomic::Ordering::SeqCst);
        resume_worker.wait();
        let (report, device) = worker.join().expect("copy worker should finish");

        assert_eq!(
            tauri_session_epoch.load(std::sync::atomic::Ordering::SeqCst),
            2
        );
        assert_eq!(device.destination_mutations, 1);
        assert_eq!(report.destination_mutation_attempted, Some(true));
        assert_eq!(report.created_directories, vec!["EmuChef".to_string()]);
        assert_eq!(report.outcome, CopyCommitOutcome::Partial);
        assert!(report
            .error
            .as_deref()
            .is_some_and(|message| { message.contains("session authority expired") }));
        assert!(report.staging_verified);
        assert_eq!(report.staged_paths, expected_staged_paths);
        assert!(report
            .staging_cleanup_error
            .as_deref()
            .is_some_and(|message| message.contains("injected staging cleanup failure")));
    }

    #[test]
    fn setup_location_partial_copy_with_ambiguous_cleanup_reports_uncertain_and_keeps_lease() {
        use crate::storage_targets::{
            SetupDestinationPrecondition, StorageTargetBinding, StorageTargetVolumeKind,
        };

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        let legacy_target = selected_path(&fake_root, "/data/user/0/fixture/assets").unwrap();
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&legacy_target).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("payload.bin"), b"payload").unwrap();

        let mut request = CopyCommitRequest::reviewed_directory(
            &source,
            &fake_root,
            "/data/user/0/fixture/assets",
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();
        request.destination_kind = CopyCommitDestinationKind::SetupLocation;
        let lease_context = active_setup_location_lease().context().clone();
        let registry = crate::execution_session::SetupLocationLeaseRegistry::default();
        registry
            .set_runtime_generation(lease_context.runtime_generation)
            .unwrap();
        let lease = registry.activate(lease_context.clone()).unwrap();
        request.setup_location_lease = Some(Arc::clone(&lease));
        request.destination_identity = "/storage/ABCD-1234/EmuChef/Games".to_string();
        request.destination_manifest.clear();
        request.reviewed_deletion_set.clear();
        request.destination_binding = None;
        request.setup_location_binding = Some(StorageTargetBinding {
            id: "location-1".to_string(),
            device_plan: "plan.test".to_string(),
            session_epoch: 1,
            name: "Games".to_string(),
            relative_path: "EmuChef/Games".to_string(),
            volume_handle: "1".repeat(32),
            volume_kind: StorageTargetVolumeKind::RemovableSd,
            mount_root: "/storage/ABCD-1234".to_string(),
            volume_identity: "2".repeat(32),
            volume_continuity: "3".repeat(32),
            observation_token: "4".repeat(32),
        });
        request.setup_destination_precondition = Some(SetupDestinationPrecondition {
            canonical_scope: "/storage/ABCD-1234/EmuChef/Games".to_string(),
            existing_anchor_path: "/storage/ABCD-1234".to_string(),
            existing_anchor_binding: "anchor-binding".to_string(),
            missing_components: vec!["EmuChef".to_string(), "Games".to_string()],
        });

        let expected_staged_paths = manifest_paths(&request.source_manifest);
        let tauri_session_epoch = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let verification_reached = Arc::new(std::sync::Barrier::new(2));
        let resume_worker = Arc::new(std::sync::Barrier::new(2));
        let mut device = SetupLocationVerificationFailureDevice {
            stage_root: None,
            setup_verifications: 0,
            fail_verification_at: usize::MAX,
            destination_mutations: 0,
            fail_selected_mutation_before_change: false,
            mutation_failure_cleanup: None,
            revoke_lease_after_first_mutation: None,
            verification_pause: Some((
                4,
                Arc::clone(&verification_reached),
                Arc::clone(&resume_worker),
            )),
            cleanup_paths: Vec::new(),
            cleanup_fails: true,
            cleanup_timeout: true,
            destination_inspections: 0,
            fail_destination_inspection_at: None,
            unverified_destination_inspections: 0,
            destination_binding_changes_after_mutation: false,
            destination_manifest: Vec::new(),
        };
        let worker = std::thread::spawn(move || {
            let report = AndroidCopyCommitAdapter::new(&mut device)
                .commit(&request)
                .expect("revocation after one mutation should be reported");
            (report, device)
        });
        verification_reached.wait();
        registry
            .revoke_session(&lease_context)
            .expect("session revocation should close the gate between mutations");
        tauri_session_epoch.store(2, std::sync::atomic::Ordering::SeqCst);
        resume_worker.wait();
        let (report, device) = worker.join().expect("copy worker should finish");

        assert_eq!(
            tauri_session_epoch.load(std::sync::atomic::Ordering::SeqCst),
            2
        );
        assert_eq!(device.destination_mutations, 1);
        assert_eq!(report.destination_mutation_attempted, Some(true));
        assert_eq!(report.created_directories, vec!["EmuChef".to_string()]);
        assert_eq!(report.outcome, CopyCommitOutcome::Uncertain);
        assert!(report
            .error
            .as_deref()
            .is_some_and(|message| { message.contains("session authority expired") }));
        assert!(report.staging_verified);
        assert_eq!(report.staged_paths, expected_staged_paths);
        assert!(report.staging_cleanup_error.is_some());
        assert_eq!(
            report
                .internal_device_error
                .as_ref()
                .map(|error| error.kind),
            Some(super::super::DeviceOperationKind::TimedOut)
        );
        let failure = super::super::copy_commit_report_failure(report);
        assert_eq!(
            failure.failure_kind,
            Some(super::super::StepFailureKind::OperationTimedOut)
        );
        assert!(lease.wait_for_idle().is_err());
    }

    #[test]
    fn setup_location_revalidates_after_final_directory_creation_before_inspection() {
        use crate::storage_targets::{
            SetupDestinationPrecondition, StorageTargetBinding, StorageTargetVolumeKind,
        };

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        let legacy_target = selected_path(&fake_root, "/data/user/0/fixture/assets").unwrap();
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&legacy_target).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("payload.bin"), b"payload").unwrap();

        let mut request = CopyCommitRequest::reviewed_directory(
            &source,
            &fake_root,
            "/data/user/0/fixture/assets",
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();
        request.destination_kind = CopyCommitDestinationKind::SetupLocation;
        request.setup_location_lease = Some(active_setup_location_lease());
        request.destination_identity = "/storage/ABCD-1234/EmuChef/Games".to_string();
        request.destination_manifest.clear();
        request.reviewed_deletion_set.clear();
        request.destination_binding = None;
        request.setup_location_binding = Some(StorageTargetBinding {
            id: "location-1".to_string(),
            device_plan: "plan.test".to_string(),
            session_epoch: 1,
            name: "Games".to_string(),
            relative_path: "EmuChef/Games".to_string(),
            volume_handle: "1".repeat(32),
            volume_kind: StorageTargetVolumeKind::RemovableSd,
            mount_root: "/storage/ABCD-1234".to_string(),
            volume_identity: "2".repeat(32),
            volume_continuity: "3".repeat(32),
            observation_token: "4".repeat(32),
        });
        request.setup_destination_precondition = Some(SetupDestinationPrecondition {
            canonical_scope: "/storage/ABCD-1234/EmuChef/Games".to_string(),
            existing_anchor_path: "/storage/ABCD-1234".to_string(),
            existing_anchor_binding: "anchor-binding".to_string(),
            missing_components: vec!["EmuChef".to_string(), "Games".to_string()],
        });

        for fail_verification_at in [5, 6] {
            let mut device = SetupLocationVerificationFailureDevice {
                stage_root: None,
                setup_verifications: 0,
                fail_verification_at,
                destination_mutations: 0,
                fail_selected_mutation_before_change: false,
                mutation_failure_cleanup: None,
                revoke_lease_after_first_mutation: None,
                verification_pause: None,
                cleanup_paths: Vec::new(),
                cleanup_fails: false,
                cleanup_timeout: false,
                destination_inspections: 0,
                fail_destination_inspection_at: None,
                unverified_destination_inspections: 0,
                destination_binding_changes_after_mutation: false,
                destination_manifest: Vec::new(),
            };
            let report = AndroidCopyCommitAdapter::new(&mut device)
                .commit(&request)
                .expect("failed post-creation verification should be reported");

            assert_eq!(device.destination_mutations, 2);
            assert_eq!(
                device.unverified_destination_inspections, 0,
                "failure at verification {fail_verification_at} must not trigger a report scan"
            );
            if fail_verification_at == 5 {
                assert_eq!(device.destination_inspections, 0);
            }
            assert_eq!(report.destination_mutation_attempted, Some(true));
            assert_eq!(
                report.created_directories,
                ["EmuChef".to_string(), "EmuChef/Games".to_string()]
            );
            assert!(report.copied_paths.is_empty());
            assert!(report.deleted_paths.is_empty());
            assert_eq!(report.outcome, CopyCommitOutcome::Partial);
            assert!(!report.destination_binding_verified);
            assert!(report.after_manifest.is_none());
            assert!(report.after_paths.is_empty());
        }
    }

    #[test]
    fn setup_location_staged_error_cleanup_does_not_inspect_unverified_destination() {
        use crate::storage_targets::{
            SetupDestinationPrecondition, StorageTargetBinding, StorageTargetVolumeKind,
        };

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        let legacy_target = selected_path(&fake_root, "/data/user/0/fixture/assets").unwrap();
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&legacy_target).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("payload.bin"), b"payload").unwrap();

        let mut request = CopyCommitRequest::reviewed_directory(
            &source,
            &fake_root,
            "/data/user/0/fixture/assets",
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();
        request.destination_kind = CopyCommitDestinationKind::SetupLocation;
        request.setup_location_lease = Some(active_setup_location_lease());
        request.destination_identity = "/storage/ABCD-1234/EmuChef".to_string();
        request.destination_manifest.clear();
        request.reviewed_deletion_set.clear();
        request.destination_binding = None;
        request.setup_location_binding = Some(StorageTargetBinding {
            id: "location-1".to_string(),
            device_plan: "plan.test".to_string(),
            session_epoch: 1,
            name: "Games".to_string(),
            relative_path: "EmuChef".to_string(),
            volume_handle: "1".repeat(32),
            volume_kind: StorageTargetVolumeKind::RemovableSd,
            mount_root: "/storage/ABCD-1234".to_string(),
            volume_identity: "2".repeat(32),
            volume_continuity: "3".repeat(32),
            observation_token: "4".repeat(32),
        });
        request.setup_destination_precondition = Some(SetupDestinationPrecondition {
            canonical_scope: "/storage/ABCD-1234/EmuChef".to_string(),
            existing_anchor_path: "/storage/ABCD-1234".to_string(),
            existing_anchor_binding: "anchor-binding".to_string(),
            missing_components: Vec::new(),
        });

        let mut device = SetupLocationVerificationFailureDevice {
            stage_root: None,
            setup_verifications: 0,
            fail_verification_at: usize::MAX,
            destination_mutations: 0,
            fail_selected_mutation_before_change: false,
            mutation_failure_cleanup: None,
            revoke_lease_after_first_mutation: None,
            verification_pause: None,
            cleanup_paths: Vec::new(),
            cleanup_fails: true,
            cleanup_timeout: false,
            destination_inspections: 0,
            fail_destination_inspection_at: Some(2),
            unverified_destination_inspections: 0,
            destination_binding_changes_after_mutation: false,
            destination_manifest: Vec::new(),
        };
        let report = AndroidCopyCommitAdapter::new(&mut device)
            .commit(&request)
            .expect("failed inspection and staging cleanup should return an uncertain report");

        assert_eq!(device.destination_inspections, 2);
        assert_eq!(device.destination_mutations, 0);
        assert_eq!(report.outcome, CopyCommitOutcome::Uncertain);
        assert!(!report.destination_binding_verified);
        assert_eq!(report.destination_mutation_attempted, Some(false));
        assert!(report.after_manifest.is_none());
        assert!(report.after_paths.is_empty());
        assert!(report
            .staging_cleanup_error
            .as_deref()
            .is_some_and(|message| { message.contains("injected staging cleanup failure") }));
    }

    #[test]
    fn setup_location_binding_mismatch_skips_after_mutation_inspection() {
        use crate::storage_targets::{
            SetupDestinationPrecondition, StorageTargetBinding, StorageTargetVolumeKind,
        };

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        let legacy_target = selected_path(&fake_root, "/data/user/0/fixture/assets").unwrap();
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&legacy_target).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("payload.bin"), b"payload").unwrap();

        let mut request = CopyCommitRequest::reviewed_directory(
            &source,
            &fake_root,
            "/data/user/0/fixture/assets",
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();
        request.destination_kind = CopyCommitDestinationKind::SetupLocation;
        request.setup_location_lease = Some(active_setup_location_lease());
        request.destination_identity = "/storage/ABCD-1234/EmuChef".to_string();
        request.destination_manifest.clear();
        request.reviewed_deletion_set.clear();
        request.destination_binding = None;
        request.setup_location_binding = Some(StorageTargetBinding {
            id: "location-1".to_string(),
            device_plan: "plan.test".to_string(),
            session_epoch: 1,
            name: "Games".to_string(),
            relative_path: "EmuChef".to_string(),
            volume_handle: "1".repeat(32),
            volume_kind: StorageTargetVolumeKind::RemovableSd,
            mount_root: "/storage/ABCD-1234".to_string(),
            volume_identity: "2".repeat(32),
            volume_continuity: "3".repeat(32),
            observation_token: "4".repeat(32),
        });
        request.setup_destination_precondition = Some(SetupDestinationPrecondition {
            canonical_scope: "/storage/ABCD-1234/EmuChef".to_string(),
            existing_anchor_path: "/storage/ABCD-1234/EmuChef".to_string(),
            existing_anchor_binding: "anchor-binding".to_string(),
            missing_components: Vec::new(),
        });

        let mut device = SetupLocationVerificationFailureDevice {
            stage_root: None,
            setup_verifications: 0,
            fail_verification_at: usize::MAX,
            destination_mutations: 0,
            fail_selected_mutation_before_change: false,
            mutation_failure_cleanup: None,
            revoke_lease_after_first_mutation: None,
            verification_pause: None,
            cleanup_paths: Vec::new(),
            cleanup_fails: false,
            cleanup_timeout: false,
            destination_inspections: 0,
            fail_destination_inspection_at: None,
            unverified_destination_inspections: 0,
            destination_binding_changes_after_mutation: true,
            destination_manifest: Vec::new(),
        };
        let report = AndroidCopyCommitAdapter::new(&mut device)
            .commit(&request)
            .expect("a binding mismatch should produce a partial report");

        assert_eq!(device.destination_mutations, 1);
        assert_eq!(device.destination_inspections, 3);
        assert_eq!(device.unverified_destination_inspections, 0);
        assert_eq!(report.destination_mutation_attempted, Some(true));
        assert!(!report.destination_binding_verified);
        assert!(report.after_manifest.is_none());
        assert!(report.after_paths.is_empty());
        assert!(report
            .error
            .as_deref()
            .is_some_and(|error| { error.contains("identity changed after mutation") }));
    }

    #[test]
    fn fake_setup_anchor_verification_failure_leaves_selected_destination_absent() {
        use crate::storage_targets::{StorageTargetBinding, StorageTargetVolumeKind};

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("payload.bin"), b"payload").unwrap();

        let binding = StorageTargetBinding {
            id: "location-1".to_string(),
            device_plan: "plan.test".to_string(),
            session_epoch: 1,
            name: "Games".to_string(),
            relative_path: "EmuChef".to_string(),
            volume_handle: "1".repeat(32),
            volume_kind: StorageTargetVolumeKind::RemovableSd,
            mount_root: "/storage/ABCD-1234".to_string(),
            volume_identity: "2".repeat(32),
            volume_continuity: "3".repeat(32),
            observation_token: "4".repeat(32),
        };
        let mut request = CopyCommitRequest::reviewed_fake_setup_directory(
            &source,
            &fake_root,
            binding,
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();
        request
            .setup_destination_precondition
            .as_mut()
            .unwrap()
            .existing_anchor_binding = "stale-anchor".to_string();

        assert!(!request.selected_root.exists());
        let result = FakeFilesystemCopyCommitAdapter.commit(&request);

        assert!(matches!(result, Err(CopyCommitError::Stale(_))));
        assert!(!request.selected_root.exists());
    }

    #[cfg(unix)]
    #[test]
    fn fake_setup_open_failure_reports_directories_created_before_the_error() {
        use crate::storage_targets::{StorageTargetBinding, StorageTargetVolumeKind};

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        let binding = StorageTargetBinding {
            id: "location-1".to_string(),
            device_plan: "plan.test".to_string(),
            session_epoch: 1,
            name: "Games".to_string(),
            relative_path: "EmuChef/Games".to_string(),
            volume_handle: "1".repeat(32),
            volume_kind: StorageTargetVolumeKind::RemovableSd,
            mount_root: "/storage/ABCD-1234".to_string(),
            volume_identity: "2".repeat(32),
            volume_continuity: "3".repeat(32),
            observation_token: "4".repeat(32),
        };
        let request = CopyCommitRequest::reviewed_fake_setup_directory(
            &source,
            &fake_root,
            binding,
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();
        fs::create_dir_all(request.selected_root.parent().unwrap()).unwrap();

        let report = fake_setup_location_open_failure_report(
            &request,
            true,
            CopyCommitError::Io("injected selected-root open failure".to_string()),
        );

        assert!(!report.succeeded);
        assert_eq!(report.outcome, CopyCommitOutcome::Partial);
        assert_eq!(report.destination_mutation_attempted, Some(true));
        assert_eq!(report.created_directories, vec!["EmuChef".to_string()]);
        assert_eq!(report.after_manifest, Some(Vec::new()));
        assert!(!request.selected_root.exists());
        assert!(report.internal_error.is_none());
        assert!(report.error.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn fake_post_mutation_report_requires_verified_binding_to_report_change() {
        use crate::storage_targets::{StorageTargetBinding, StorageTargetVolumeKind};

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        let destination = selected_path(&fake_root, "/storage/ABCD-1234/EmuChef/Games").unwrap();
        fs::create_dir_all(&destination).unwrap();
        fs::write(destination.join("existing.bin"), b"reviewed bytes").unwrap();
        let binding = StorageTargetBinding {
            id: "location-1".to_string(),
            device_plan: "plan.test".to_string(),
            session_epoch: 1,
            name: "Games".to_string(),
            relative_path: "EmuChef/Games".to_string(),
            volume_handle: "1".repeat(32),
            volume_kind: StorageTargetVolumeKind::RemovableSd,
            mount_root: "/storage/ABCD-1234".to_string(),
            volume_identity: "2".repeat(32),
            volume_continuity: "3".repeat(32),
            observation_token: "4".repeat(32),
        };
        let mut request = CopyCommitRequest::reviewed_fake_setup_directory(
            &source,
            &fake_root,
            binding,
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();
        let selected = SelectedRootMutator::open_or_create(&fake_root, &destination).unwrap();

        let report = fake_post_mutation_report(
            &request,
            &selected,
            Vec::new(),
            Vec::new(),
            true,
            &[],
            true,
            CopyCommitError::Io("injected pre-mutation failure".to_string()),
        );

        assert!(!report.succeeded);
        assert_eq!(report.outcome, CopyCommitOutcome::NoChange);
        assert_eq!(report.destination_mutation_attempted, Some(true));
        assert!(report.created_directories.is_empty());
        assert_eq!(
            report.after_manifest,
            Some(request.destination_manifest.clone())
        );
        assert!(report.error.is_some());

        let replacement_fake_root = temp.path().join("replacement-device");
        fs::create_dir_all(&replacement_fake_root).unwrap();
        request.fake_device_root = replacement_fake_root;
        fs::write(destination.join("unexpected.bin"), b"unverified change").unwrap();

        let report = fake_post_mutation_report(
            &request,
            &selected,
            Vec::new(),
            Vec::new(),
            true,
            &[],
            true,
            CopyCommitError::Io("injected post-mutation failure".to_string()),
        );

        assert_eq!(report.outcome, CopyCommitOutcome::Uncertain);
        assert!(!report.destination_binding_verified);
        assert!(report.after_manifest.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn fake_setup_commit_creates_missing_scope_components_under_the_reviewed_volume() {
        use crate::storage_targets::{StorageTargetBinding, StorageTargetVolumeKind};

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("payload.bin"), b"payload").unwrap();
        let binding = StorageTargetBinding {
            id: "location-1".to_string(),
            device_plan: "plan.test".to_string(),
            session_epoch: 1,
            name: "Games".to_string(),
            relative_path: "EmuChef/Games".to_string(),
            volume_handle: "1".repeat(32),
            volume_kind: StorageTargetVolumeKind::RemovableSd,
            mount_root: "/storage/ABCD-1234".to_string(),
            volume_identity: "2".repeat(32),
            volume_continuity: "3".repeat(32),
            observation_token: "4".repeat(32),
        };
        let request = CopyCommitRequest::reviewed_fake_setup_directory(
            &source,
            &fake_root,
            binding,
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();

        let report = FakeFilesystemCopyCommitAdapter
            .commit(&request)
            .expect("fake Setup Location copy should create its reviewed scope");

        assert!(report.succeeded);
        assert_eq!(report.destination_mutation_attempted, Some(true));
        assert_eq!(
            report.created_directories,
            vec!["EmuChef".to_string(), "EmuChef/Games".to_string()]
        );
        assert_eq!(
            fs::read(request.selected_root.join("payload.bin")).unwrap(),
            b"payload"
        );
        for directory in [
            request.selected_root.parent().unwrap(),
            request.selected_root.as_path(),
        ] {
            let metadata = fs::symlink_metadata(directory).unwrap();
            assert!(metadata.is_dir());
            assert!(!metadata.file_type().is_symlink());
        }
    }

    #[cfg(unix)]
    #[test]
    fn legacy_shared_device_path_copy_keeps_its_path_and_report_shape() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        let destination_identity = "/storage/emulated/0/ROMs";
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("payload.bin"), b"payload").unwrap();
        let request = CopyCommitRequest::reviewed_shared_directory(
            &source,
            &fake_root,
            destination_identity,
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();
        assert_eq!(
            request.destination_kind,
            CopyCommitDestinationKind::SharedDevicePath
        );
        assert_eq!(request.destination_identity, destination_identity);
        assert!(request.setup_location_binding.is_none());
        assert!(request.setup_destination_precondition.is_none());

        let report = FakeFilesystemCopyCommitAdapter
            .commit(&request)
            .expect("legacy shared path copy should retain its T03 behavior");
        let serialized = serde_json::to_value(&report).unwrap();

        assert!(report.succeeded);
        assert_eq!(report.destination_mutation_attempted, None);
        assert!(report.created_directories.is_empty());
        assert_eq!(
            fs::read(request.selected_root.join("payload.bin")).unwrap(),
            b"payload"
        );
        assert!(serialized.get("destinationMutationAttempted").is_none());
        assert!(serialized.get("createdDirectories").is_none());
    }

    struct SetupLocationVerificationFailureDevice {
        stage_root: Option<String>,
        setup_verifications: usize,
        fail_verification_at: usize,
        destination_mutations: usize,
        fail_selected_mutation_before_change: bool,
        mutation_failure_cleanup: Option<crate::owned_process::ProcessCleanup>,
        verification_pause: Option<(usize, Arc<std::sync::Barrier>, Arc<std::sync::Barrier>)>,
        revoke_lease_after_first_mutation: Option<Arc<SetupLocationMutationLease>>,
        cleanup_paths: Vec<String>,
        cleanup_fails: bool,
        cleanup_timeout: bool,
        destination_inspections: usize,
        fail_destination_inspection_at: Option<usize>,
        unverified_destination_inspections: usize,
        destination_binding_changes_after_mutation: bool,
        destination_manifest: Vec<CopyManifestEntry>,
    }

    impl AndroidCopyCommitDevice for SetupLocationVerificationFailureDevice {
        fn inspect_tree(
            &mut self,
            root: &str,
        ) -> Result<Vec<CopyManifestEntry>, super::super::DeviceOperationError> {
            if self.stage_root.as_deref() == Some(root) {
                return Ok(vec![CopyManifestEntry {
                    relative_path: "payload.bin".to_string(),
                    kind: CopyEntryKind::File,
                    sha256: Some(
                        "239f59ed55e737c77147cf55ad0c1b030b6d7ee748a7426952f9b852d5a935e5"
                            .to_string(),
                    ),
                    entry_identity: None,
                }]);
            }
            self.destination_inspections += 1;
            if self.fail_destination_inspection_at == Some(self.destination_inspections) {
                return Err(super::super::DeviceOperationError::other(
                    "injected destination inspection failure",
                ));
            }
            if self.setup_verifications >= self.fail_verification_at {
                self.unverified_destination_inspections += 1;
            }
            if self
                .fail_destination_inspection_at
                .is_some_and(|failed_at| self.destination_inspections > failed_at)
            {
                return Ok(vec![CopyManifestEntry {
                    relative_path: "unverified-owned-file.bin".to_string(),
                    kind: CopyEntryKind::File,
                    sha256: Some(
                        "239f59ed55e737c77147cf55ad0c1b030b6d7ee748a7426952f9b852d5a935e5"
                            .to_string(),
                    ),
                    entry_identity: None,
                }]);
            }
            Ok(self.destination_manifest.clone())
        }

        fn path_binding(
            &mut self,
            _path: &str,
        ) -> Result<String, super::super::DeviceOperationError> {
            if self.destination_binding_changes_after_mutation && self.destination_mutations > 0 {
                Ok("replacement-binding".to_string())
            } else {
                Ok("anchor-binding".to_string())
            }
        }

        fn create_directory(
            &mut self,
            path: &str,
        ) -> Result<(), super::super::DeviceOperationError> {
            self.stage_root.get_or_insert_with(|| path.to_string());
            Ok(())
        }

        fn mkdir_p(&mut self, _path: &str) -> Result<(), super::super::DeviceOperationError> {
            Ok(())
        }

        fn push_file(
            &mut self,
            _source: &Path,
            _destination: &str,
        ) -> Result<(), super::super::DeviceOperationError> {
            Ok(())
        }

        fn copy_file(
            &mut self,
            _source: &str,
            _destination: &str,
        ) -> Result<(), super::super::DeviceOperationError> {
            Err(super::super::DeviceOperationError::other(
                "unexpected selected destination copy",
            ))
        }

        fn remove_file(&mut self, path: &str) -> Result<(), super::super::DeviceOperationError> {
            self.cleanup_paths.push(path.to_string());
            Ok(())
        }

        fn remove_empty_directory(
            &mut self,
            path: &str,
        ) -> Result<(), super::super::DeviceOperationError> {
            self.cleanup_paths.push(path.to_string());
            if self.cleanup_fails && self.stage_root.as_deref() == Some(path) {
                if self.cleanup_timeout {
                    Err(super::super::DeviceOperationError::timed_out(
                        crate::owned_process::ProcessCleanup::Uncertain,
                    ))
                } else {
                    Err(super::super::DeviceOperationError::other(
                        "injected staging cleanup failure",
                    ))
                }
            } else {
                Ok(())
            }
        }

        fn verify_setup_location(
            &mut self,
            _binding: &crate::storage_targets::StorageTargetBinding,
        ) -> Result<(), super::super::DeviceOperationError> {
            self.setup_verifications += 1;
            if let Some((pause_at, verification_reached, resume_worker)) = &self.verification_pause
            {
                if self.setup_verifications == *pause_at {
                    verification_reached.wait();
                    resume_worker.wait();
                }
            }
            if self.setup_verifications == self.fail_verification_at {
                return Err(super::super::DeviceOperationError::other(
                    "setup location volume continuity changed",
                ));
            }
            Ok(())
        }

        fn verify_setup_destination_precondition(
            &mut self,
            binding: &crate::storage_targets::StorageTargetBinding,
            _precondition: &crate::storage_targets::SetupDestinationPrecondition,
        ) -> Result<(), super::super::DeviceOperationError> {
            self.verify_setup_location(binding)
        }

        fn prepare_mutation_helper(
            &mut self,
            stage_root: &str,
        ) -> Result<String, super::super::DeviceOperationError> {
            Ok(format!("{stage_root}-helper"))
        }

        fn apply_selected_root_mutation(
            &mut self,
            _selected_root: &str,
            _destination_binding: &str,
            _stage_root: &str,
            _helper_path: &str,
            _expected_entry: &str,
            mutation: &CopyCommitMutation,
        ) -> Result<(), super::super::DeviceOperationError> {
            self.destination_mutations += 1;
            if let Some(cleanup) = self.mutation_failure_cleanup {
                return Err(super::super::DeviceOperationError::timed_out(cleanup));
            }
            if self.fail_selected_mutation_before_change {
                return Err(super::super::DeviceOperationError::other(
                    "injected selected-root mutation failure before changing the destination",
                ));
            }
            if let CopyCommitMutation::PublishFile {
                relative_path,
                expected_source_sha256,
            } = mutation
            {
                self.destination_manifest
                    .retain(|entry| entry.relative_path != *relative_path);
                self.destination_manifest.push(CopyManifestEntry {
                    relative_path: relative_path.clone(),
                    kind: CopyEntryKind::File,
                    sha256: Some(expected_source_sha256.clone()),
                    entry_identity: None,
                });
                self.destination_manifest
                    .sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
            }
            if self.destination_mutations == 1 {
                if let Some(lease) = &self.revoke_lease_after_first_mutation {
                    lease
                        .revoke()
                        .map_err(super::super::DeviceOperationError::other)?;
                }
            }
            Ok(())
        }
    }

    #[test]
    fn fake_adapter_does_not_claim_staging_it_does_not_perform() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("payload.bin"), b"payload").unwrap();
        let destination_identity = "/data/user/0/com.emuchef.fixture/files/assets";
        let selected_root = selected_path(&fake_root, destination_identity).unwrap();
        fs::create_dir_all(&selected_root).unwrap();
        let request = CopyCommitRequest::reviewed_directory(
            &source,
            &fake_root,
            destination_identity,
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();
        assert_eq!(
            request.destination_kind,
            CopyCommitDestinationKind::AppTarget
        );
        assert_eq!(request.destination_identity, destination_identity);
        assert!(request.setup_location_binding.is_none());
        assert!(request.setup_destination_precondition.is_none());

        let report = FakeFilesystemCopyCommitAdapter
            .commit(&request)
            .expect("fake copy should succeed");
        let serialized = serde_json::to_value(&report).unwrap();

        assert!(!report.staging_verified);
        assert!(report.staged_paths.is_empty());
        assert_eq!(report.destination_mutation_attempted, None);
        assert!(serialized.get("destinationMutationAttempted").is_none());
        assert!(serialized.get("createdDirectories").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn fake_adapter_reports_partial_tree_after_a_post_mutation_failure() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        fs::create_dir_all(source.join("nested")).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("first.txt"), b"first payload").unwrap();
        fs::write(source.join("nested/second.txt"), b"second payload").unwrap();
        let destination_identity = "/data/user/0/com.emuchef.fixture/files/assets";
        let selected_root = selected_path(&fake_root, destination_identity).unwrap();
        fs::create_dir_all(selected_root.join("nested")).unwrap();
        let request = CopyCommitRequest::reviewed_directory(
            &source,
            &fake_root,
            destination_identity,
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();
        let nested = selected_root.join("nested");
        let mut permissions = fs::metadata(&nested).unwrap().permissions();
        permissions.set_mode(0o555);
        fs::set_permissions(&nested, permissions).unwrap();

        let result = FakeFilesystemCopyCommitAdapter.commit(&request);

        let mut permissions = fs::metadata(&nested).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&nested, permissions).unwrap();
        let report = result.expect("post-mutation failure should return its observed report");
        assert_eq!(report.outcome, CopyCommitOutcome::Partial);
        assert!(!report.succeeded);
        assert_eq!(report.copied_paths, ["first.txt"]);
        assert!(report.deleted_paths.is_empty());
        assert_eq!(report.after_paths, ["first.txt", "nested"]);
        assert!(report.after_manifest.is_some());
        assert!(!report.staging_verified);
        assert!(report.staged_paths.is_empty());
        assert!(report
            .error
            .as_deref()
            .is_some_and(|error| error.contains("nested/second.txt")));
    }

    struct FailAfterDestinationInspectionDevice {
        destination_identity: String,
        destination_manifest: Vec<CopyManifestEntry>,
        staged_manifest: Vec<CopyManifestEntry>,
        destination_inspections: usize,
        fail_destination_inspection_at: Option<usize>,
    }

    impl AndroidCopyCommitDevice for FailAfterDestinationInspectionDevice {
        fn inspect_tree(
            &mut self,
            root: &str,
        ) -> Result<Vec<CopyManifestEntry>, super::super::DeviceOperationError> {
            if root != self.destination_identity {
                return Ok(self.staged_manifest.clone());
            }
            self.destination_inspections += 1;
            if self.fail_destination_inspection_at == Some(self.destination_inspections) {
                return Err(super::super::DeviceOperationError::other(
                    "sensitive after-inspection diagnostic",
                ));
            }
            Ok(self.destination_manifest.clone())
        }

        fn path_binding(
            &mut self,
            _path: &str,
        ) -> Result<String, super::super::DeviceOperationError> {
            Ok("reviewed-binding".to_string())
        }

        fn create_directory(
            &mut self,
            _path: &str,
        ) -> Result<(), super::super::DeviceOperationError> {
            Ok(())
        }

        fn mkdir_p(&mut self, _path: &str) -> Result<(), super::super::DeviceOperationError> {
            Ok(())
        }

        fn push_file(
            &mut self,
            _source: &Path,
            _destination: &str,
        ) -> Result<(), super::super::DeviceOperationError> {
            Ok(())
        }

        fn copy_file(
            &mut self,
            _source: &str,
            _destination: &str,
        ) -> Result<(), super::super::DeviceOperationError> {
            Err(super::super::DeviceOperationError::transport(
                super::super::DeviceOperationKind::DeviceOffline,
            ))
        }

        fn remove_file(&mut self, _path: &str) -> Result<(), super::super::DeviceOperationError> {
            Ok(())
        }

        fn remove_empty_directory(
            &mut self,
            _path: &str,
        ) -> Result<(), super::super::DeviceOperationError> {
            Ok(())
        }
    }

    #[test]
    fn android_observation_failure_reports_uncertain_without_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("payload.bin"), b"payload").unwrap();

        let mut request = CopyCommitRequest::reviewed_directory(
            &source,
            &fake_root,
            "/data/user/0/com.emuchef.fixture/files/assets",
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();
        request.destination_binding = Some("reviewed-binding".to_string());
        let mut device = FailAfterDestinationInspectionDevice {
            destination_identity: request.destination_identity.clone(),
            destination_manifest: request.destination_manifest.clone(),
            staged_manifest: request.source_manifest.clone(),
            destination_inspections: 0,
            fail_destination_inspection_at: Some(3),
        };
        let mut adapter = AndroidCopyCommitAdapter::new(&mut device);

        let report = adapter.commit(&request).unwrap();
        let external = serde_json::to_value(&report).unwrap();

        assert_eq!(report.outcome, CopyCommitOutcome::Uncertain);
        assert!(report.after_manifest.is_none());
        assert!(
            !external.as_object().unwrap().contains_key("afterManifest"),
            "an unavailable after-manifest must be omitted from the external report"
        );
        assert_eq!(
            external["error"],
            "copy result could not be verified after mutation"
        );
        assert!(
            report
                .internal_error
                .as_deref()
                .unwrap()
                .contains("sensitive after-inspection diagnostic"),
            "the inspection diagnostic must remain available internally"
        );
        assert!(
            !external
                .to_string()
                .contains("sensitive after-inspection diagnostic"),
            "internal inspection diagnostics must not be exposed in reports"
        );
        assert_eq!(
            report
                .internal_device_error
                .as_ref()
                .map(|error| error.kind),
            Some(super::super::DeviceOperationKind::DeviceOffline)
        );
        let failure = super::super::copy_commit_report_failure(report);
        assert_eq!(
            failure.failure_kind,
            Some(super::super::StepFailureKind::DeviceOffline)
        );
        assert_eq!(
            failure.outputs["copy_commit_report"].value["outcome"],
            serde_json::to_value(CopyCommitOutcome::Uncertain).unwrap()
        );
    }

    #[test]
    fn android_observed_destination_failure_reports_partial_with_fatal_kind() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("payload.bin"), b"payload").unwrap();

        let mut request = CopyCommitRequest::reviewed_directory(
            &source,
            &fake_root,
            "/data/user/0/com.emuchef.fixture/files/assets",
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();
        request.destination_binding = Some("reviewed-binding".to_string());
        let mut device = FailAfterDestinationInspectionDevice {
            destination_identity: request.destination_identity.clone(),
            destination_manifest: request.destination_manifest.clone(),
            staged_manifest: request.source_manifest.clone(),
            destination_inspections: 0,
            fail_destination_inspection_at: None,
        };

        let report = AndroidCopyCommitAdapter::new(&mut device)
            .commit(&request)
            .unwrap();
        assert_eq!(report.outcome, CopyCommitOutcome::Partial);
        assert!(report.destination_binding_verified);
        assert_eq!(
            report.after_manifest,
            Some(request.destination_manifest.clone())
        );
        assert_eq!(
            report
                .internal_device_error
                .as_ref()
                .map(|error| error.kind),
            Some(super::super::DeviceOperationKind::DeviceOffline)
        );

        let failure = super::super::copy_commit_report_failure(report);
        assert_eq!(
            failure.failure_kind,
            Some(super::super::StepFailureKind::DeviceOffline)
        );
        assert_eq!(
            failure.outputs["copy_commit_report"].value["outcome"],
            serde_json::to_value(CopyCommitOutcome::Partial).unwrap()
        );
        assert!(failure.outputs["copy_commit_report"].value["afterManifest"].is_array());
    }

    #[test]
    fn reviewed_mirror_deletes_only_destination_entries_outside_the_source_tree() {
        let temp = tempfile::tempdir().unwrap();
        let fake_root = temp.path().join("device");
        let source = temp.path().join("source");
        let destination = fake_root.join("data/user/0/fixture/files/assets");
        fs::create_dir_all(source.join("kept")).unwrap();
        fs::create_dir_all(source.join("games")).unwrap();
        fs::create_dir_all(destination.join("stale")).unwrap();
        fs::create_dir_all(destination.join("kept")).unwrap();
        fs::write(source.join("kept/file.bin"), b"source").unwrap();
        fs::write(source.join("games/A.rom"), b"new game").unwrap();
        fs::write(destination.join("kept/file.bin"), b"old").unwrap();
        fs::write(destination.join("stale/file.bin"), b"stale").unwrap();
        fs::write(destination.join("games"), b"old file at directory path").unwrap();

        let request = CopyCommitRequest::reviewed_directory(
            &source,
            &fake_root,
            "/data/user/0/fixture/files/assets",
            CopyCommitOperation::Mirror,
        )
        .unwrap();

        assert_eq!(
            request.reviewed_deletion_set,
            ["games", "stale", "stale/file.bin"]
        );

        let report = FakeFilesystemCopyCommitAdapter
            .commit(&request)
            .expect("Mirror should replace the file/directory conflict");
        assert!(report.succeeded, "Mirror should complete: {report:#?}");
        assert_eq!(
            report.after_paths,
            manifest_paths(&scan_tree(&source).unwrap())
        );
        assert!(manifest_content_matches(
            &scan_tree(&destination).unwrap(),
            &scan_tree(&source).unwrap()
        ));
    }

    #[test]
    fn android_staging_plan_creates_every_reviewed_directory_before_pushing_files() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        fs::create_dir_all(source.join("empty-source")).unwrap();
        fs::create_dir_all(source.join("nested")).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("A.rom"), b"A").unwrap();
        fs::write(source.join("nested/inside.bin"), b"inside").unwrap();
        let request = CopyCommitRequest::reviewed_directory(
            &source,
            &fake_root,
            "/data/user/0/com.emuchef.fixture/files/assets",
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();

        let stage_root = "/data/local/tmp/emuchef/t03-copy/source";
        let actions = android_stage_actions(&request, stage_root).unwrap();

        assert_eq!(
            actions,
            vec![
                AndroidStageAction::CreateDirectory(stage_root.to_string()),
                AndroidStageAction::CreateDirectory(format!("{stage_root}/empty-source")),
                AndroidStageAction::CreateDirectory(format!("{stage_root}/nested")),
                AndroidStageAction::PushFile {
                    relative_path: "A.rom".to_string(),
                    expected_sha256: hash_file(&source.join("A.rom")).unwrap(),
                    destination: format!("{stage_root}/A.rom"),
                },
                AndroidStageAction::PushFile {
                    relative_path: "nested/inside.bin".to_string(),
                    expected_sha256: hash_file(&source.join("nested/inside.bin")).unwrap(),
                    destination: format!("{stage_root}/nested/inside.bin"),
                },
            ],
            "empty and nested reviewed directories must be created with typed mkdir operations before file pushes"
        );
    }

    struct StagePushFailureDevice {
        destination_identity: String,
        destination_manifest: Vec<CopyManifestEntry>,
        stage_root: Option<String>,
        cleanup_paths: Vec<String>,
        cleanup_fails: bool,
    }

    impl AndroidCopyCommitDevice for StagePushFailureDevice {
        fn inspect_tree(
            &mut self,
            root: &str,
        ) -> Result<Vec<CopyManifestEntry>, super::super::DeviceOperationError> {
            if root == self.destination_identity {
                return Ok(self.destination_manifest.clone());
            }
            if self.stage_root.as_deref() == Some(root) {
                return Ok(Vec::new());
            }
            Err(super::super::DeviceOperationError::other(format!(
                "unexpected tree inspection: {root}"
            )))
        }

        fn path_binding(
            &mut self,
            _path: &str,
        ) -> Result<String, super::super::DeviceOperationError> {
            Ok("reviewed-binding".to_string())
        }

        fn create_directory(
            &mut self,
            path: &str,
        ) -> Result<(), super::super::DeviceOperationError> {
            if self.stage_root.is_none() {
                self.stage_root = Some(path.to_string());
            }
            Ok(())
        }

        fn mkdir_p(&mut self, _path: &str) -> Result<(), super::super::DeviceOperationError> {
            Ok(())
        }

        fn push_file(
            &mut self,
            _source: &Path,
            _destination: &str,
        ) -> Result<(), super::super::DeviceOperationError> {
            Err(super::super::DeviceOperationError::other(
                "injected stage push failure",
            ))
        }

        fn copy_file(
            &mut self,
            _source: &str,
            _destination: &str,
        ) -> Result<(), super::super::DeviceOperationError> {
            Err(super::super::DeviceOperationError::other(
                "unexpected destination copy",
            ))
        }

        fn remove_file(&mut self, path: &str) -> Result<(), super::super::DeviceOperationError> {
            self.cleanup_paths.push(path.to_string());
            Ok(())
        }

        fn remove_empty_directory(
            &mut self,
            path: &str,
        ) -> Result<(), super::super::DeviceOperationError> {
            self.cleanup_paths.push(path.to_string());
            if self.cleanup_fails {
                Err(super::super::DeviceOperationError::other(
                    "injected cleanup failure",
                ))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn android_stage_push_failure_cleans_exact_stage_and_preserves_original_error() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("payload.bin"), b"payload").unwrap();
        let mut request = CopyCommitRequest::reviewed_directory(
            &source,
            &fake_root,
            "/data/user/0/com.emuchef.fixture/files/assets",
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();
        request.destination_binding = Some("reviewed-binding".to_string());
        let mut device = StagePushFailureDevice {
            destination_identity: request.destination_identity.clone(),
            destination_manifest: request.destination_manifest.clone(),
            stage_root: None,
            cleanup_paths: Vec::new(),
            cleanup_fails: false,
        };

        let result = {
            let mut adapter = AndroidCopyCommitAdapter::new(&mut device);
            adapter.commit(&request)
        };

        let stage_root = device.stage_root.as_deref().unwrap();
        assert!(matches!(
            result,
            Err(CopyCommitError::DeviceOperation(error))
                if error.message.contains("injected stage push failure")
        ));
        assert_eq!(device.cleanup_paths, [stage_root]);
    }

    #[test]
    fn android_stage_push_failure_with_cleanup_failure_reports_uncertain_stage_identity() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("payload.bin"), b"payload").unwrap();
        let mut request = CopyCommitRequest::reviewed_directory(
            &source,
            &fake_root,
            "/data/user/0/com.emuchef.fixture/files/assets",
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();
        request.destination_binding = Some("reviewed-binding".to_string());
        let mut device = StagePushFailureDevice {
            destination_identity: request.destination_identity.clone(),
            destination_manifest: request.destination_manifest.clone(),
            stage_root: None,
            cleanup_paths: Vec::new(),
            cleanup_fails: true,
        };

        let report = {
            let mut adapter = AndroidCopyCommitAdapter::new(&mut device);
            adapter
                .commit(&request)
                .expect("failed cleanup must return an uncertain report")
        };

        let stage_root = device.stage_root.as_deref().unwrap();
        assert_eq!(report.outcome, CopyCommitOutcome::Uncertain);
        assert!(report
            .error
            .as_deref()
            .unwrap()
            .contains("injected stage push failure"));
        let cleanup_error = report.staging_cleanup_error.as_deref().unwrap();
        assert!(cleanup_error.contains("cleanup pending"));
        assert!(cleanup_error.contains(stage_root));
        assert!(cleanup_error.contains("injected cleanup failure"));
        assert_eq!(device.cleanup_paths, [stage_root]);
    }

    #[test]
    fn verified_copy_success_remains_succeeded_when_stage_cleanup_is_pending() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let fake_root = temp.path().join("device");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(source.join("payload.bin"), b"payload").unwrap();
        let mut request = CopyCommitRequest::reviewed_directory(
            &source,
            &fake_root,
            "/data/user/0/com.emuchef.fixture/files/assets",
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();
        request.destination_binding = Some("reviewed-binding".to_string());
        let mut successful_report = FakeFilesystemCopyCommitAdapter.commit(&request).unwrap();
        successful_report.staging_verified = true;
        successful_report.destination_binding_verified = true;

        let stage_root = "/data/user/0/com.emuchef.fixture/files/.assets-stage".to_string();
        let mut device = StagePushFailureDevice {
            destination_identity: request.destination_identity.clone(),
            destination_manifest: request.destination_manifest.clone(),
            stage_root: Some(stage_root.clone()),
            cleanup_paths: Vec::new(),
            cleanup_fails: true,
        };

        let report = {
            let mut adapter = AndroidCopyCommitAdapter::new(&mut device);
            adapter
                .finish_staged_result(&request, &stage_root, None, Ok(successful_report))
                .expect("cleanup-only failure should keep the verified report")
        };

        assert!(report.succeeded);
        assert_eq!(report.outcome, CopyCommitOutcome::Succeeded);
        assert!(report.error.is_none());
        let cleanup_error = report.staging_cleanup_error.as_deref().unwrap();
        assert!(cleanup_error.contains("cleanup pending"));
        assert!(cleanup_error.contains(&stage_root));
        assert!(cleanup_error.contains("injected cleanup failure"));
        assert_eq!(device.cleanup_paths, [stage_root]);
    }

    #[test]
    fn copy_commit_device_errors_preserve_fatal_failure_kind() {
        let error =
            CopyCommitError::DeviceOperation(super::super::DeviceOperationError::transport(
                super::super::DeviceOperationKind::DeviceOffline,
            ));

        let failure: super::super::StepFailure = error.into();

        assert_eq!(
            failure.failure_kind,
            Some(super::super::StepFailureKind::DeviceOffline)
        );
        assert!(failure
            .failure_kind
            .is_some_and(super::super::StepFailureKind::requires_device_fail_stop));
    }

    #[test]
    fn failed_copy_commit_reports_remain_structured_and_keep_fatal_kind() {
        for outcome in [CopyCommitOutcome::Partial, CopyCommitOutcome::Uncertain] {
            let report = CopyCommitReport {
                operation: CopyCommitOperation::AddUpdate,
                destination_identity: "/data/user/0/fixture/files/assets".to_string(),
                succeeded: false,
                outcome,
                before_paths: vec!["before.txt".to_string()],
                before_manifest: Vec::new(),
                after_paths: Vec::new(),
                after_manifest: None,
                reviewed_deletion_set: Vec::new(),
                deleted_paths: Vec::new(),
                copied_paths: vec!["new.txt".to_string()],
                staged_paths: vec!["new.txt".to_string()],
                staging_verified: true,
                destination_binding_verified: outcome == CopyCommitOutcome::Partial,
                destination_mutation_attempted: Some(outcome == CopyCommitOutcome::Partial),
                created_directories: Vec::new(),
                source_digest_sha256: "source-digest".to_string(),
                staging_cleanup_error: None,
                error: Some("copy result could not be verified after mutation".to_string()),
                internal_error: Some("transport failed after one file was published".to_string()),
                internal_device_error: Some(super::super::DeviceOperationError::transport(
                    super::super::DeviceOperationKind::TransportFailure,
                )),
            };

            let failure = super::super::copy_commit_report_failure(report);

            assert_eq!(
                failure.failure_kind,
                Some(super::super::StepFailureKind::TransportFailure)
            );
            assert!(failure
                .failure_kind
                .is_some_and(super::super::StepFailureKind::requires_device_fail_stop));
            assert_eq!(
                failure.outputs["copy_commit_report"].value["outcome"],
                serde_json::to_value(outcome).unwrap()
            );
            assert_eq!(
                failure.outputs["copy_commit_report"].value["copiedPaths"],
                serde_json::json!(["new.txt"])
            );
        }
    }

    #[cfg(unix)]
    #[derive(Clone, Copy)]
    enum LaterSourceMutation {
        ReplaceBytes,
        ReplaceWithSymlink,
    }

    #[cfg(unix)]
    struct SourceMutationAfterFirstPushDevice {
        destination_identity: String,
        destination_manifest: Vec<CopyManifestEntry>,
        later_source: PathBuf,
        outside_source: PathBuf,
        mutation: LaterSourceMutation,
        stage_root: Option<String>,
        staged_manifest: Vec<CopyManifestEntry>,
        push_count: usize,
        destination_mutation_count: usize,
    }

    #[cfg(unix)]
    impl AndroidCopyCommitDevice for SourceMutationAfterFirstPushDevice {
        fn inspect_tree(
            &mut self,
            root: &str,
        ) -> Result<Vec<CopyManifestEntry>, super::super::DeviceOperationError> {
            if root == self.destination_identity {
                return Ok(self.destination_manifest.clone());
            }
            if self.stage_root.as_deref() == Some(root) {
                return Ok(self.staged_manifest.clone());
            }
            Err(super::super::DeviceOperationError::other(
                "unexpected source-mutation test tree inspection",
            ))
        }

        fn path_binding(
            &mut self,
            _path: &str,
        ) -> Result<String, super::super::DeviceOperationError> {
            Ok("reviewed-binding".to_string())
        }

        fn create_directory(
            &mut self,
            path: &str,
        ) -> Result<(), super::super::DeviceOperationError> {
            if self.stage_root.is_none() {
                self.stage_root = Some(path.to_string());
            }
            Ok(())
        }

        fn mkdir_p(&mut self, _path: &str) -> Result<(), super::super::DeviceOperationError> {
            Ok(())
        }

        fn push_file(
            &mut self,
            source: &Path,
            destination: &str,
        ) -> Result<(), super::super::DeviceOperationError> {
            let bytes = fs::read(source)
                .map_err(|error| super::super::DeviceOperationError::other(error.to_string()))?;
            let stage_root = self.stage_root.as_deref().ok_or_else(|| {
                super::super::DeviceOperationError::other("stage root was not created")
            })?;
            let relative_path = Path::new(destination)
                .strip_prefix(stage_root)
                .map_err(|error| super::super::DeviceOperationError::other(error.to_string()))?
                .to_string_lossy()
                .into_owned();
            self.staged_manifest.push(CopyManifestEntry {
                relative_path,
                kind: CopyEntryKind::File,
                sha256: Some(hex_digest(&Sha256::digest(&bytes))),
                entry_identity: None,
            });
            self.push_count += 1;
            if self.push_count == 1 {
                match self.mutation {
                    LaterSourceMutation::ReplaceBytes => {
                        let replacement = self.later_source.with_extension("replacement");
                        fs::write(&replacement, b"unreviewed later source bytes").map_err(
                            |error| super::super::DeviceOperationError::other(error.to_string()),
                        )?;
                        fs::rename(&replacement, &self.later_source).map_err(|error| {
                            super::super::DeviceOperationError::other(error.to_string())
                        })?;
                    }
                    LaterSourceMutation::ReplaceWithSymlink => {
                        use std::os::unix::fs::symlink;

                        fs::remove_file(&self.later_source).map_err(|error| {
                            super::super::DeviceOperationError::other(error.to_string())
                        })?;
                        symlink(&self.outside_source, &self.later_source).map_err(|error| {
                            super::super::DeviceOperationError::other(error.to_string())
                        })?;
                    }
                }
            }
            Ok(())
        }

        fn copy_file(
            &mut self,
            _source: &str,
            _destination: &str,
        ) -> Result<(), super::super::DeviceOperationError> {
            self.destination_mutation_count += 1;
            Ok(())
        }

        fn remove_file(&mut self, _path: &str) -> Result<(), super::super::DeviceOperationError> {
            Ok(())
        }

        fn remove_empty_directory(
            &mut self,
            _path: &str,
        ) -> Result<(), super::super::DeviceOperationError> {
            Ok(())
        }
    }

    #[cfg(unix)]
    fn assert_android_adapter_rejects_later_source_mutation(mutation: LaterSourceMutation) {
        let temp = tempfile::tempdir().unwrap();
        let source_root = temp.path().join("source");
        let fake_root = temp.path().join("device");
        let outside_source = temp.path().join("outside.bin");
        fs::create_dir_all(&source_root).unwrap();
        fs::create_dir_all(&fake_root).unwrap();
        fs::write(
            source_root.join("a-first.bin"),
            b"reviewed first source bytes",
        )
        .unwrap();
        let later_source = source_root.join("z-later.bin");
        fs::write(&later_source, b"reviewed later source bytes").unwrap();
        fs::write(&outside_source, b"unreviewed outside source bytes").unwrap();
        let destination_identity = "/storage/emulated/0/ROMs";
        let selected = selected_path(&fake_root, destination_identity).unwrap();
        fs::create_dir_all(&selected).unwrap();
        let mut request = CopyCommitRequest::reviewed_directory(
            &source_root,
            &fake_root,
            destination_identity,
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();
        request.destination_binding = Some("reviewed-binding".to_string());
        let mut device = SourceMutationAfterFirstPushDevice {
            destination_identity: request.destination_identity.clone(),
            destination_manifest: request.destination_manifest.clone(),
            later_source,
            outside_source: outside_source.clone(),
            mutation,
            stage_root: None,
            staged_manifest: Vec::new(),
            push_count: 0,
            destination_mutation_count: 0,
        };

        let result = AndroidCopyCommitAdapter::new(&mut device).commit(&request);

        assert!(result.is_err(), "source drift must stop the copy commit");
        assert_eq!(
            device.push_count, 1,
            "the changed later source must be rejected before staging"
        );
        assert_eq!(device.destination_mutation_count, 0);
        assert_eq!(scan_tree(&selected).unwrap(), request.destination_manifest);
        if matches!(mutation, LaterSourceMutation::ReplaceWithSymlink) {
            assert_eq!(
                fs::read(outside_source).unwrap(),
                b"unreviewed outside source bytes"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn android_adapter_revalidates_later_source_bytes_before_staging() {
        assert_android_adapter_rejects_later_source_mutation(LaterSourceMutation::ReplaceBytes);
    }

    #[cfg(unix)]
    #[test]
    fn android_adapter_rejects_later_source_symlink_before_staging() {
        assert_android_adapter_rejects_later_source_mutation(
            LaterSourceMutation::ReplaceWithSymlink,
        );
    }

    #[cfg(unix)]
    #[test]
    fn selected_root_mutations_fail_closed_after_nested_symlink_substitution() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let selected_path = temp.path().join("selected");
        let source_root = temp.path().join("source");
        let nested = selected_path.join("nested");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(source_root.join("nested")).unwrap();
        fs::write(nested.join("payload.bin"), b"reviewed destination").unwrap();
        fs::write(outside.join("payload.bin"), b"outside sentinel").unwrap();
        fs::write(source_root.join("nested/payload.bin"), b"replacement").unwrap();
        let source_tree = SourceTreeReader::open(&source_root).unwrap();
        let expected_sha256 = hash_file(&source_root.join("nested/payload.bin")).unwrap();
        let selected = SelectedRootMutator::open(&selected_path).unwrap();

        fs::rename(&nested, selected_path.join("detached")).unwrap();
        symlink(&outside, &nested).unwrap();

        assert!(selected.remove_file("nested/payload.bin").is_err());
        assert!(selected
            .publish_file(&source_tree, "nested/payload.bin", &expected_sha256)
            .is_err());
        assert_eq!(
            fs::read(outside.join("payload.bin")).unwrap(),
            b"outside sentinel"
        );
    }

    #[cfg(unix)]
    #[test]
    fn selected_root_publish_replaces_leaf_symlink_without_following_it() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let selected_path = temp.path().join("selected");
        let outside = temp.path().join("outside.bin");
        let source_root = temp.path().join("source");
        fs::create_dir_all(&selected_path).unwrap();
        fs::create_dir_all(&source_root).unwrap();
        fs::write(&outside, b"outside sentinel").unwrap();
        fs::write(source_root.join("payload.bin"), b"replacement").unwrap();
        let source_tree = SourceTreeReader::open(&source_root).unwrap();
        let expected_sha256 = hash_file(&source_root.join("payload.bin")).unwrap();
        let selected = SelectedRootMutator::open(&selected_path).unwrap();
        symlink(&outside, selected_path.join("payload.bin")).unwrap();

        selected
            .publish_file(&source_tree, "payload.bin", &expected_sha256)
            .unwrap();

        assert_eq!(fs::read(&outside).unwrap(), b"outside sentinel");
        assert_eq!(
            fs::read(selected_path.join("payload.bin")).unwrap(),
            b"replacement"
        );
    }

    #[cfg(unix)]
    #[test]
    fn selected_root_publish_rejects_later_source_replaced_after_review() {
        let temp = tempfile::tempdir().unwrap();
        let source_root = temp.path().join("source");
        let selected_path = temp.path().join("selected");
        fs::create_dir_all(&source_root).unwrap();
        fs::create_dir_all(&selected_path).unwrap();
        let first_source = source_root.join("first.bin");
        let later_source = source_root.join("later.bin");
        fs::write(&first_source, b"reviewed first bytes").unwrap();
        fs::write(&later_source, b"reviewed later bytes").unwrap();
        let reviewed_manifest = scan_tree(&source_root).unwrap();
        let reviewed_later_digest = reviewed_manifest
            .iter()
            .find(|entry| entry.relative_path == "later.bin")
            .and_then(|entry| entry.sha256.as_deref())
            .unwrap()
            .to_string();
        let reviewed_first_digest = reviewed_manifest
            .iter()
            .find(|entry| entry.relative_path == "first.bin")
            .and_then(|entry| entry.sha256.as_deref())
            .unwrap()
            .to_string();
        let source_tree = SourceTreeReader::open(&source_root).unwrap();

        let selected = SelectedRootMutator::open(&selected_path).unwrap();
        selected
            .publish_file(&source_tree, "first.bin", &reviewed_first_digest)
            .unwrap();
        fs::write(
            selected_path.join("later.bin"),
            b"existing destination bytes",
        )
        .unwrap();
        let replacement = source_root.join("later.replacement");
        fs::write(&replacement, b"unreviewed later bytes").unwrap();
        fs::rename(&replacement, &later_source).unwrap();

        let result = selected.publish_file(&source_tree, "later.bin", &reviewed_later_digest);

        assert!(
            result.is_err(),
            "a later file whose bytes changed after review must not be published"
        );
        assert_eq!(
            fs::read(selected_path.join("first.bin")).unwrap(),
            b"reviewed first bytes",
            "earlier successful publication remains truthful"
        );
        assert_eq!(
            fs::read(selected_path.join("later.bin")).unwrap(),
            b"existing destination bytes",
            "the changed later file must leave its destination untouched"
        );
        assert_ne!(hash_file(&later_source).unwrap(), reviewed_later_digest);
    }

    #[cfg(unix)]
    #[test]
    fn selected_root_publish_rejects_later_source_symlink_after_review() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let source_root = temp.path().join("source");
        let selected_path = temp.path().join("selected");
        let outside = temp.path().join("outside.bin");
        fs::create_dir_all(&source_root).unwrap();
        fs::create_dir_all(&selected_path).unwrap();
        let first_source = source_root.join("first.bin");
        let later_source = source_root.join("later.bin");
        fs::write(&first_source, b"reviewed first bytes").unwrap();
        fs::write(&later_source, b"reviewed later bytes").unwrap();
        fs::write(&outside, b"unreviewed outside bytes").unwrap();
        let reviewed_manifest = scan_tree(&source_root).unwrap();
        let reviewed_later_digest = reviewed_manifest
            .iter()
            .find(|entry| entry.relative_path == "later.bin")
            .and_then(|entry| entry.sha256.as_deref())
            .unwrap()
            .to_string();
        let reviewed_first_digest = reviewed_manifest
            .iter()
            .find(|entry| entry.relative_path == "first.bin")
            .and_then(|entry| entry.sha256.as_deref())
            .unwrap()
            .to_string();
        let source_tree = SourceTreeReader::open(&source_root).unwrap();

        let selected = SelectedRootMutator::open(&selected_path).unwrap();
        selected
            .publish_file(&source_tree, "first.bin", &reviewed_first_digest)
            .unwrap();
        fs::write(
            selected_path.join("later.bin"),
            b"existing destination bytes",
        )
        .unwrap();
        fs::remove_file(&later_source).unwrap();
        symlink(&outside, &later_source).unwrap();

        let result = selected.publish_file(&source_tree, "later.bin", &reviewed_later_digest);

        assert!(
            result.is_err(),
            "a source leaf replaced by a symlink after review must not be followed"
        );
        assert_eq!(
            fs::read(selected_path.join("later.bin")).unwrap(),
            b"existing destination bytes"
        );
        assert_eq!(fs::read(&outside).unwrap(), b"unreviewed outside bytes");
        assert_ne!(hash_file(&outside).unwrap(), reviewed_later_digest);
    }

    #[test]
    fn large_manifest_projection_preserves_paths_kinds_hashes_and_optional_identities() {
        let mut source_manifest = Vec::new();
        let mut destination_manifest = Vec::new();
        for index in 0..2048 {
            let directory = format!("system-{index:04}");
            destination_manifest.push(CopyManifestEntry {
                relative_path: directory.clone(),
                kind: CopyEntryKind::Directory,
                sha256: None,
                entry_identity: Some(format!("directory-{index}")),
            });
            destination_manifest.push(CopyManifestEntry {
                relative_path: format!("obsolete-{index:04}.bin"),
                kind: CopyEntryKind::File,
                sha256: Some("b".repeat(64)),
                entry_identity: None,
            });
            source_manifest.push(CopyManifestEntry {
                relative_path: directory.clone(),
                kind: CopyEntryKind::Directory,
                sha256: None,
                entry_identity: None,
            });
            source_manifest.push(CopyManifestEntry {
                relative_path: format!("{directory}/game-{index:04}.rom"),
                kind: CopyEntryKind::File,
                sha256: Some(format!("{index:064x}")),
                entry_identity: None,
            });
        }

        let (deletions, projected) = project_copy_destination(
            CopyCommitOperation::AddUpdate,
            &source_manifest,
            &destination_manifest,
        )
        .expect("large add/update manifests should project successfully");

        assert!(deletions.is_empty());
        assert_eq!(projected.len(), 6144);
        assert_eq!(
            projected
                .iter()
                .find(|entry| entry.relative_path == "system-0007")
                .unwrap()
                .entry_identity
                .as_deref(),
            Some("directory-7")
        );
        let expected_sha = format!("{:064x}", 7);
        assert_eq!(
            projected
                .iter()
                .find(|entry| entry.relative_path == "system-0007/game-0007.rom")
                .unwrap()
                .sha256
                .as_deref(),
            Some(expected_sha.as_str())
        );
        let mut actual = projected.clone();
        actual.reverse();
        assert!(manifest_matches_projection(&projected, &actual));

        let mut changed = actual.clone();
        changed
            .iter_mut()
            .find(|entry| entry.relative_path == "system-0007/game-0007.rom")
            .unwrap()
            .sha256 = Some("e".repeat(64));
        assert!(!manifest_matches_projection(&projected, &changed));

        let mut changed = actual.clone();
        changed
            .iter_mut()
            .find(|entry| entry.relative_path == "system-0007/game-0007.rom")
            .unwrap()
            .relative_path = "system-0007/renamed.rom".to_string();
        assert!(!manifest_matches_projection(&projected, &changed));

        let mut changed = actual.clone();
        changed
            .iter_mut()
            .find(|entry| entry.relative_path == "system-0007")
            .unwrap()
            .kind = CopyEntryKind::File;
        assert!(!manifest_matches_projection(&projected, &changed));

        let mut changed = actual.clone();
        changed
            .iter_mut()
            .find(|entry| entry.relative_path == "system-0007")
            .unwrap()
            .entry_identity = Some("wrong-directory-identity".to_string());
        assert!(!manifest_matches_projection(&projected, &changed));

        let mut expected_without_identity = projected.clone();
        expected_without_identity
            .iter_mut()
            .find(|entry| entry.relative_path == "system-0007/game-0007.rom")
            .unwrap()
            .entry_identity = None;
        let mut actual_with_optional_identity = actual;
        actual_with_optional_identity
            .iter_mut()
            .find(|entry| entry.relative_path == "system-0007/game-0007.rom")
            .unwrap()
            .entry_identity = Some("unrequired-file-identity".to_string());
        assert!(manifest_matches_projection(
            &expected_without_identity,
            &actual_with_optional_identity
        ));
    }

    #[cfg(all(unix, feature = "android-copy-commit-helper"))]
    #[test]
    fn compiled_helper_accepts_canonical_and_selected_identity_as_separate_arguments() {
        use std::os::unix::fs::MetadataExt;
        use std::process::Command;

        let temp = tempfile::tempdir().unwrap();
        let selected_path = temp.path().join("selected|root");
        let stage_root = temp.path().join("stage");
        fs::create_dir_all(&selected_path).unwrap();
        fs::create_dir_all(&stage_root).unwrap();
        fs::write(stage_root.join("new.rom"), b"reviewed bytes").unwrap();

        let selected_root = fs::canonicalize(&selected_path).unwrap();
        let stage_root = fs::canonicalize(&stage_root).unwrap();
        let selected = fs::metadata(&selected_root).unwrap();
        let selected_identity = format!("{}:{}", selected.dev(), selected.ino());
        let source_digest = hash_file(&stage_root.join("new.rom")).unwrap();
        let selected_root_text = selected_root.to_str().unwrap();
        let stage_root_text = stage_root.to_str().unwrap();

        let result = Command::new(env!("EMU_CHEF_COPY_COMMIT_HELPER_HOST"))
            .args([
                selected_root_text,
                selected_root_text,
                &selected_identity,
                stage_root_text,
                "publish",
                "new.rom",
                "absent",
                &source_digest,
            ])
            .output()
            .unwrap();

        assert!(
            result.status.success(),
            "helper must accept the reviewed binding fields: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            fs::read(selected_root.join("new.rom")).unwrap(),
            b"reviewed bytes"
        );
    }

    #[cfg(all(unix, feature = "android-copy-commit-helper"))]
    #[test]
    fn compiled_android_helper_rejects_staged_bytes_changed_after_review() {
        use std::os::unix::fs::MetadataExt;
        use std::process::Command;

        let temp = tempfile::tempdir().unwrap();
        let selected_path = temp.path().join("selected");
        let stage_root = temp.path().join("stage");
        fs::create_dir_all(&selected_path).unwrap();
        fs::create_dir_all(&stage_root).unwrap();
        let staged_file = stage_root.join("later.bin");
        fs::write(&staged_file, b"reviewed staged bytes").unwrap();
        let reviewed_digest = hash_file(&staged_file).unwrap();

        let selected_root = fs::canonicalize(&selected_path).unwrap();
        let stage_root = fs::canonicalize(&stage_root).unwrap();
        let selected = fs::metadata(&selected_root).unwrap();
        let selected_identity = format!("{}:{}", selected.dev(), selected.ino());
        let replacement = stage_root.join("later.replacement");
        fs::write(&replacement, b"unreviewed staged bytes").unwrap();
        fs::rename(&replacement, &staged_file).unwrap();
        assert_ne!(reviewed_digest, hash_file(&staged_file).unwrap());

        let result = Command::new(env!("EMU_CHEF_COPY_COMMIT_HELPER_HOST"))
            .args([
                selected_root.to_str().unwrap(),
                selected_root.to_str().unwrap(),
                &selected_identity,
                stage_root.to_str().unwrap(),
                "publish",
                "later.bin",
                "absent",
                &reviewed_digest,
            ])
            .output()
            .unwrap();

        assert!(
            !result.status.success(),
            "helper must reject staged bytes that differ from the reviewed digest"
        );
        assert!(!selected_root.join("later.bin").exists());
    }

    #[cfg(all(unix, feature = "android-copy-commit-helper"))]
    #[test]
    fn compiled_android_helper_rejects_staged_source_symlink_after_review() {
        use std::os::unix::fs::{symlink, MetadataExt};
        use std::process::Command;

        let temp = tempfile::tempdir().unwrap();
        let selected_path = temp.path().join("selected");
        let stage_root = temp.path().join("stage");
        let outside = temp.path().join("outside.bin");
        fs::create_dir_all(&selected_path).unwrap();
        fs::create_dir_all(&stage_root).unwrap();
        fs::write(&outside, b"unreviewed outside bytes").unwrap();
        let staged_file = stage_root.join("later.bin");
        fs::write(&staged_file, b"reviewed staged bytes").unwrap();
        let reviewed_digest = hash_file(&staged_file).unwrap();

        let selected_root = fs::canonicalize(&selected_path).unwrap();
        let stage_root = fs::canonicalize(&stage_root).unwrap();
        let selected = fs::metadata(&selected_root).unwrap();
        let selected_identity = format!("{}:{}", selected.dev(), selected.ino());
        fs::remove_file(&staged_file).unwrap();
        symlink(&outside, &staged_file).unwrap();
        assert_ne!(reviewed_digest, hash_file(&outside).unwrap());

        let result = Command::new(env!("EMU_CHEF_COPY_COMMIT_HELPER_HOST"))
            .args([
                selected_root.to_str().unwrap(),
                selected_root.to_str().unwrap(),
                &selected_identity,
                stage_root.to_str().unwrap(),
                "publish",
                "later.bin",
                "absent",
                &reviewed_digest,
            ])
            .output()
            .unwrap();

        assert!(!result.status.success());
        assert!(
            String::from_utf8_lossy(&result.stderr)
                .contains("open staged file without following links"),
            "helper must reject a substituted staged symlink; stderr={}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(!selected_root.join("later.bin").exists());
        assert_eq!(fs::read(&outside).unwrap(), b"unreviewed outside bytes");
    }

    #[cfg(all(unix, feature = "android-copy-commit-helper"))]
    #[test]
    fn compiled_android_helper_rejects_nested_symlink_substitution() {
        use std::os::unix::fs::{symlink, MetadataExt};
        use std::process::Command;

        let temp = tempfile::tempdir().unwrap();
        let selected_path = temp.path().join("selected");
        let nested = selected_path.join("nested");
        let outside = temp.path().join("outside");
        let stage_root = temp.path().join("stage");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&stage_root).unwrap();
        let outside_payload = outside.join("payload.bin");
        fs::write(&outside_payload, b"outside sentinel").unwrap();

        let selected_root = fs::canonicalize(&selected_path).unwrap();
        let selected = fs::metadata(&selected_root).unwrap();
        let selected_identity = format!("{}:{}", selected.dev(), selected.ino());
        let outside_metadata = fs::metadata(&outside_payload).unwrap();
        let outside_precondition = format!(
            "file|{}:{}|{}",
            outside_metadata.dev(),
            outside_metadata.ino(),
            hash_file(&outside_payload).unwrap()
        );

        fs::rename(&nested, selected_root.join("detached")).unwrap();
        symlink(&outside, selected_root.join("nested")).unwrap();
        let result = Command::new(env!("EMU_CHEF_COPY_COMMIT_HELPER_HOST"))
            .args([
                selected_root.to_str().unwrap(),
                selected_root.to_str().unwrap(),
                &selected_identity,
                stage_root.to_str().unwrap(),
                "remove-file",
                "nested/payload.bin",
                &outside_precondition,
            ])
            .output()
            .unwrap();

        assert!(!result.status.success());
        assert_eq!(fs::read(&outside_payload).unwrap(), b"outside sentinel");
        assert!(fs::symlink_metadata(selected_root.join("nested"))
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[cfg(all(unix, feature = "android-copy-commit-helper"))]
    #[test]
    fn compiled_android_helper_rejects_same_path_bytes_changed_after_review() {
        use std::os::unix::fs::MetadataExt;
        use std::process::Command;

        let temp = tempfile::tempdir().unwrap();
        let selected_path = temp.path().join("selected");
        let stage_root = temp.path().join("stage");
        fs::create_dir_all(&selected_path).unwrap();
        fs::create_dir_all(&stage_root).unwrap();
        let destination_file = selected_path.join("B.rom");
        fs::write(&destination_file, b"reviewed old B bytes\n").unwrap();
        fs::write(stage_root.join("B.rom"), b"updated B bytes\n").unwrap();
        let staged_digest = hash_file(&stage_root.join("B.rom")).unwrap();

        let selected_root = fs::canonicalize(&selected_path).unwrap();
        let stage_root = fs::canonicalize(&stage_root).unwrap();
        let selected = fs::metadata(&selected_root).unwrap();
        let selected_identity = format!("{}:{}", selected.dev(), selected.ino());
        let reviewed_digest = hash_file(&destination_file).unwrap();
        let reviewed_metadata = fs::metadata(&destination_file).unwrap();
        let reviewed_entry = format!(
            "file|{}:{}|{}",
            reviewed_metadata.dev(),
            reviewed_metadata.ino(),
            reviewed_digest
        );
        fs::write(&destination_file, b"interference changed B bytes\n").unwrap();

        let result = Command::new(env!("EMU_CHEF_COPY_COMMIT_HELPER_HOST"))
            .args([
                selected_root.to_str().unwrap(),
                selected_root.to_str().unwrap(),
                &selected_identity,
                stage_root.to_str().unwrap(),
                "publish",
                "B.rom",
                &reviewed_entry,
                &staged_digest,
            ])
            .output()
            .unwrap();

        assert!(!result.status.success());
        assert!(
            String::from_utf8_lossy(&result.stderr)
                .contains("reviewed destination entry changed after review"),
            "helper must reject entry drift at the mutation boundary; stderr={}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            fs::read(destination_file).unwrap(),
            b"interference changed B bytes\n",
            "the changed reviewed bytes must not be overwritten"
        );
    }

    #[cfg(all(unix, feature = "android-copy-commit-helper"))]
    #[test]
    fn compiled_android_helper_rejects_leaf_symlink_added_after_review() {
        use std::os::unix::fs::{symlink, MetadataExt};
        use std::process::Command;

        let temp = tempfile::tempdir().unwrap();
        let selected_path = temp.path().join("selected");
        let outside = temp.path().join("outside.bin");
        let stage_root = temp.path().join("stage");
        fs::create_dir_all(&selected_path).unwrap();
        fs::create_dir_all(&stage_root).unwrap();
        fs::write(&outside, b"outside sentinel").unwrap();
        fs::write(stage_root.join("payload.bin"), b"reviewed replacement").unwrap();
        let staged_digest = hash_file(&stage_root.join("payload.bin")).unwrap();

        let selected_root = fs::canonicalize(&selected_path).unwrap();
        let stage_root = fs::canonicalize(&stage_root).unwrap();
        let selected = fs::metadata(&selected_root).unwrap();
        let selected_identity = format!("{}:{}", selected.dev(), selected.ino());
        symlink(&outside, selected_root.join("payload.bin")).unwrap();

        let result = Command::new(env!("EMU_CHEF_COPY_COMMIT_HELPER_HOST"))
            .args([
                selected_root.to_str().unwrap(),
                selected_root.to_str().unwrap(),
                &selected_identity,
                stage_root.to_str().unwrap(),
                "publish",
                "payload.bin",
                "absent",
                &staged_digest,
            ])
            .output()
            .unwrap();

        assert!(!result.status.success());
        assert_eq!(fs::read(&outside).unwrap(), b"outside sentinel");
        assert!(fs::symlink_metadata(selected_root.join("payload.bin"))
            .unwrap()
            .file_type()
            .is_symlink());
    }
}
