//! Safe executor implementation for dry-run, sandboxed filesystem operations,
//! and real-ADB execution.
//!
//! The real-ADB adapter remains crate-private. Protocol and CLI layers call the
//! executor through typed Rust interfaces, and filesystem effects remain
//! constrained to explicit sandbox roots.

pub mod adb;
pub mod copy_commit;
pub(crate) mod identity;
pub(crate) mod root_authority;
pub(crate) mod root_requirements;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use serde_json::{json, Value};
use tempfile::TempPath;

use crate::apk_manifest::inspect_apk_manifest;
use crate::artifact_resolver::{ArtifactResolveRequest, ArtifactResolver};
use crate::executor::copy_commit::{
    AndroidCopyCommitAdapter, CopyCommitAdapter, CopyCommitDestinationKind, CopyCommitError,
    CopyCommitMutation, CopyCommitOperation, CopyCommitRequest, CopyEntryKind, CopyManifestEntry,
    ExecutionCopyCommitSnapshot, FakeFilesystemCopyCommitAdapter,
};
use crate::model::OrderedMap;
use crate::owned_process::ProcessCleanup;
use crate::planner::{
    ExecutionArtifactAppProvenance, ExecutionArtifactSource, ExecutionParamValue, ExecutionPlan,
    ExecutionStep, ExecutionStepCondition, PermissionActionApplicability, PermissionFailurePolicy,
    PermissionPlan, PermissionPlanAction, PermissionSetKind, RuntimeValue, TargetDeviceBinding,
};
use crate::remote_release_resolver::{
    resolve_remote_latest, RemoteReleaseOptions, ResolvedRemoteRelease,
};
use crate::storage_targets::{
    writer_effects_conflict, SetupDestinationPrecondition, SetupLocationMutationLease,
    StorageTargetBinding, StorageTargetVolumeKind, WriterEffect,
};

/// Materialization details resolved from one planned artifact source.
enum MaterializedArtifactSource {
    RemoteFile {
        url: String,
    },
    DirectUrl {
        url: String,
        sha256: Option<String>,
    },
    LocalInput {
        path: PathBuf,
    },
    RemoteRelease {
        url: String,
        provider: String,
        release: ResolvedRemoteRelease,
    },
}

impl MaterializedArtifactSource {
    fn url(&self) -> &str {
        match self {
            Self::RemoteFile { url }
            | Self::DirectUrl { url, .. }
            | Self::RemoteRelease { url, .. } => url,
            Self::LocalInput { .. } => "",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ExecutionRunResult {
    pub success: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub cancelled: bool,
    pub total_steps: usize,
    pub steps: Vec<StepRunRecord>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resolved_releases: Vec<ExecutionResolvedRelease>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resolved_artifacts: Vec<ExecutionResolvedArtifact>,
}

/// Actual release identity selected while materializing an App-owned APK.
/// The download URL is deliberately excluded from the execution result.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionResolvedRelease {
    pub recipe_artifact_id: String,
    pub provider: String,
    pub app_id: String,
    pub artifact_id: String,
    pub kind: String,
    pub release_tag: String,
    pub asset_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    pub timestamp_source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    pub calculated_sha256: String,
    pub cache_hit: bool,
    /// The observed response URL with credentials and query data removed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redacted_final_url: Option<String>,
}

/// Exact App Definition direct-URL artifact bytes retained for one execution.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionResolvedArtifact {
    /// Fully qualified Recipe artifact identity from the reviewed plan.
    pub recipe_artifact_id: String,
    pub app_id: String,
    pub app_artifact_id: String,
    pub filename: String,
    pub calculated_sha256: String,
    pub cache_hit: bool,
    /// The HTTP response URL with credentials and query/fragment data removed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redacted_final_url: Option<String>,
}

fn app_release_details(
    provenance: Option<&ExecutionArtifactAppProvenance>,
    recipe_artifact_id: &str,
    provider: &str,
    release: &ResolvedRemoteRelease,
    resolved: &crate::artifact_resolver::ResolvedArtifact,
) -> Option<ExecutionResolvedRelease> {
    let provenance = provenance?;
    let calculated_sha256 = resolved.calculated_sha256.clone()?;
    Some(ExecutionResolvedRelease {
        recipe_artifact_id: recipe_artifact_id.to_string(),
        provider: provider.to_string(),
        app_id: provenance.app_id.clone(),
        artifact_id: provenance.artifact_id.clone(),
        kind: provenance.kind.clone(),
        release_tag: release.release_tag.clone(),
        asset_name: release.asset_name.clone(),
        published_at: release.published_at.clone(),
        created_at: release.created_at.clone(),
        timestamp_source: release.timestamp_source.to_string(),
        size: release.size,
        calculated_sha256,
        cache_hit: resolved.cache_hit,
        redacted_final_url: resolved.redacted_final_url.clone(),
    })
}

#[cfg(test)]
mod resolved_release_result_tests {
    use super::*;

    #[test]
    fn execution_result_reports_selected_app_release_without_download_url() {
        let provenance = ExecutionArtifactAppProvenance {
            app_id: "armsx1".to_string(),
            artifact_id: "apk".to_string(),
            kind: "apk".to_string(),
        };
        let release = ResolvedRemoteRelease {
            download_url: "https://example.invalid/private-download.apk".to_string(),
            asset_name: "ARMSX1-release-20261008-arm64-v8a.apk".to_string(),
            release_tag: "v20261008".to_string(),
            published_at: Some("2026-10-08T10:00:00Z".to_string()),
            created_at: None,
            timestamp_source: "published_at",
            size: Some(42),
        };
        let resolved = crate::artifact_resolver::ResolvedArtifact {
            local_path: std::path::PathBuf::new(),
            filename: release.asset_name.clone(),
            cache_hit: false,
            calculated_sha256: Some("cd".repeat(32)),
            redacted_final_url: Some("https://example.invalid/download.apk".to_string()),
            verified_path_guard: None,
        };

        let details = app_release_details(
            Some(&provenance),
            "app.armsx1.install/installer",
            "github",
            &release,
            &resolved,
        )
        .unwrap();
        let result = ExecutionRunResult {
            success: true,
            cancelled: false,
            total_steps: 0,
            steps: Vec::new(),
            resolved_releases: vec![details],
            resolved_artifacts: Vec::new(),
        };

        let value = serde_json::to_value(result).unwrap();
        let selected = &value["resolved_releases"][0];
        assert_eq!(selected["appId"], "armsx1");
        assert_eq!(selected["artifactId"], "apk");
        assert_eq!(selected["kind"], "apk");
        assert_eq!(selected["provider"], "github");
        assert_eq!(selected["releaseTag"], "v20261008");
        assert_eq!(
            selected["assetName"],
            "ARMSX1-release-20261008-arm64-v8a.apk"
        );
        assert_eq!(selected["publishedAt"], "2026-10-08T10:00:00Z");
        assert_eq!(selected["size"], 42);
        assert_eq!(selected["calculatedSha256"], "cd".repeat(32));
        assert_eq!(selected["cacheHit"], false);
        assert_eq!(
            selected["redactedFinalUrl"],
            "https://example.invalid/download.apk"
        );
        assert!(selected.get("downloadUrl").is_none());
    }

    #[test]
    fn execution_result_reports_generic_file_release_provenance_without_inventing_published_at() {
        let provenance = ExecutionArtifactAppProvenance {
            app_id: "example-app".to_string(),
            artifact_id: "data".to_string(),
            kind: "file".to_string(),
        };
        let release_metadata = serde_json::json!([{
            "draft": false,
            "prerelease": false,
            "tag_name": "v1",
            "created_at": "2026-01-01T00:00:00Z",
            "assets": [{
                "name": "data.zip",
                "browser_download_url": "https://forge.example.net/data.zip"
            }]
        }]);
        let release = crate::remote_release_resolver::resolve_remote_latest_from_fixture(
            "forgejo",
            "https://forge.example.net",
            "owner/repo",
            "file",
            crate::remote_release_resolver::RemoteReleaseOptions {
                include_prereleases: false,
                asset_pattern: None,
                invert_asset_pattern: false,
            },
            &release_metadata,
        )
        .expect("the valid file asset should be selected for the terminal report");
        let resolved = crate::artifact_resolver::ResolvedArtifact {
            local_path: std::path::PathBuf::new(),
            filename: release.asset_name.clone(),
            cache_hit: true,
            calculated_sha256: Some("ef".repeat(32)),
            redacted_final_url: None,
            verified_path_guard: None,
        };
        let details = app_release_details(
            Some(&provenance),
            "recipe.example/data",
            "forgejo",
            &release,
            &resolved,
        )
        .unwrap();
        let result = ExecutionRunResult {
            success: true,
            cancelled: false,
            total_steps: 0,
            steps: Vec::new(),
            resolved_releases: vec![details],
            resolved_artifacts: Vec::new(),
        };
        let value = serde_json::to_value(result).unwrap();
        let selected = &value["resolved_releases"][0];
        assert_eq!(selected["kind"], "file");
        assert_eq!(selected["assetName"], "data.zip");
        assert_eq!(selected["createdAt"], "2026-01-01T00:00:00Z");
        assert_eq!(selected["timestampSource"], "created_at");
        assert_eq!(selected["cacheHit"], true);
        assert!(selected.get("publishedAt").is_none());
        assert!(selected.get("redactedFinalUrl").is_none());

        let empty_result = ExecutionRunResult {
            success: true,
            cancelled: false,
            total_steps: 0,
            steps: Vec::new(),
            resolved_releases: Vec::new(),
            resolved_artifacts: Vec::new(),
        };
        let value = serde_json::to_value(empty_result).unwrap();
        assert!(value.get("resolved_releases").is_none());
    }

    #[test]
    fn execution_result_serializes_direct_url_materialization_provenance() {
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
                calculated_sha256: "cd".repeat(32),
                cache_hit: true,
                redacted_final_url: None,
            }],
        };

        let value = serde_json::to_value(result).unwrap();
        let artifact = &value["resolved_artifacts"][0];
        assert_eq!(
            artifact["recipeArtifactId"],
            "app.obtainium.install/obtainium_apk"
        );
        assert_eq!(artifact["appId"], "obtainium");
        assert_eq!(artifact["appArtifactId"], "apk");
        assert_eq!(artifact["filename"], "app-release.apk");
        assert_eq!(artifact["calculatedSha256"], "cd".repeat(32));
        assert_eq!(artifact["cacheHit"], true);
        assert!(artifact.get("redactedFinalUrl").is_none());
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StepRunRecord {
    pub step_id: String,
    pub status: StepRunStatus,
    pub message: Option<String>,
    pub outputs: OrderedMap<RuntimeValue>,
    #[serde(skip)]
    pub(crate) failure_kind: Option<StepFailureKind>,
    #[serde(skip)]
    pub(crate) cleanup: Option<ProcessCleanup>,
}

/// Typed private failure kinds used to preserve safety decisions without
/// parsing presentation strings or changing the serialized execution schema.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StepFailureKind {
    OperationTimedOut,
    OperationCommandFailed,
    OperationProcessFailed,
    DeviceOffline,
    DeviceUnauthorized,
    DeviceDisconnected,
    DeviceStorageExhausted,
    AdbServerUnavailable,
    TransportReset,
    TransportFailure,
    DeviceIdentityChanged(identity::IdentityCheckPhase),
    DeviceIdentityUnverified(identity::IdentityCheckPhase),
    RootAuthorityRevoked,
    RootAuthorityUnverified,
    RestrictedExecutionDenied,
    RootDenied,
    RootUnavailable,
    InstallSigningRejected,
    InstallVersionRejected,
    InstallRejected,
    OperationFailed,
}

impl StepFailureKind {
    /// Device safety failures terminate a real run at the current atomic step.
    pub(crate) const fn requires_device_fail_stop(self) -> bool {
        matches!(
            self,
            Self::OperationTimedOut
                | Self::DeviceOffline
                | Self::DeviceUnauthorized
                | Self::DeviceDisconnected
                | Self::DeviceStorageExhausted
                | Self::AdbServerUnavailable
                | Self::TransportReset
                | Self::TransportFailure
                | Self::DeviceIdentityChanged(_)
                | Self::DeviceIdentityUnverified(_)
                | Self::RootAuthorityRevoked
                | Self::RootAuthorityUnverified
                | Self::RestrictedExecutionDenied
        )
    }

    /// Returns whether the device may still be processing a failed request.
    pub(crate) const fn may_have_unconfirmed_remote_completion(self) -> bool {
        matches!(
            self,
            Self::OperationTimedOut
                | Self::OperationProcessFailed
                | Self::DeviceOffline
                | Self::DeviceUnauthorized
                | Self::DeviceDisconnected
                | Self::AdbServerUnavailable
                | Self::TransportReset
                | Self::TransportFailure
                | Self::DeviceIdentityChanged(_)
                | Self::DeviceIdentityUnverified(_)
                | Self::RootAuthorityRevoked
                | Self::RootAuthorityUnverified
        )
    }
}

/// Internal device-operation error carrying stable classification and cleanup
/// evidence across the executor boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeviceOperationKind {
    TimedOut,
    CommandFailed,
    ProcessFailed,
    DeviceOffline,
    DeviceUnauthorized,
    DeviceDisconnected,
    DeviceStorageExhausted,
    AdbServerUnavailable,
    TransportReset,
    TransportFailure,
    DeviceIdentityChanged(identity::IdentityCheckPhase),
    DeviceIdentityUnverified(identity::IdentityCheckPhase),
    RootAuthorityRevoked,
    RootAuthorityUnverified,
    RestrictedExecutionDenied,
    RootDenied,
    RootUnavailable,
    InstallSigningRejected,
    InstallVersionRejected,
    InstallRejected,
    Other,
}

impl DeviceOperationKind {
    pub(crate) const fn requires_device_fail_stop(self) -> bool {
        matches!(
            self,
            Self::TimedOut
                | Self::DeviceOffline
                | Self::DeviceUnauthorized
                | Self::DeviceDisconnected
                | Self::DeviceStorageExhausted
                | Self::AdbServerUnavailable
                | Self::TransportReset
                | Self::TransportFailure
                | Self::DeviceIdentityChanged(_)
                | Self::DeviceIdentityUnverified(_)
                | Self::RootAuthorityRevoked
                | Self::RootAuthorityUnverified
                | Self::RestrictedExecutionDenied
        )
    }
    /// Returns whether a failed request may outlive its local ADB client.
    pub(crate) const fn may_have_unconfirmed_remote_completion(self) -> bool {
        matches!(
            self,
            Self::TimedOut
                | Self::ProcessFailed
                | Self::DeviceOffline
                | Self::DeviceUnauthorized
                | Self::DeviceDisconnected
                | Self::AdbServerUnavailable
                | Self::TransportReset
                | Self::TransportFailure
                | Self::DeviceIdentityChanged(_)
                | Self::DeviceIdentityUnverified(_)
                | Self::RootAuthorityRevoked
                | Self::RootAuthorityUnverified
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeviceOperationError {
    pub(crate) kind: DeviceOperationKind,
    pub(crate) message: String,
    pub(crate) cleanup: Option<ProcessCleanup>,
}

// Helper outcomes are constructed only when the optional copy-commit helper is enabled.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CopyCommitConfigurationWriteOutcome {
    CreatedVerified { sha256: String, byte_length: u64 },
    ReplacedVerified { sha256: String, byte_length: u64 },
    AppStillRunning,
    AppStateUnverified,
    TargetAlreadyExists,
    SourceHashMismatch,
    PartialWriteTerminal,
    PartialWriteUnverified,
}

/// Exact destination state captured while preparing a reviewed configuration write.
/// Existing bytes are retained only for replacement; creation records an absence precondition.
pub(crate) struct PreparedRetroArchConfigurationWrite {
    pub(crate) step_id: String,
    pub(crate) operation: String,
    pub(crate) destination: String,
    pub(crate) precondition: Value,
    pub(crate) original_bytes: Option<Vec<u8>>,
}

/// Readback details emitted only after the guarded configuration helper verifies exact bytes.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConfigurationWriteReadback {
    pub(crate) operation: String,
    pub(crate) sha256: String,
    pub(crate) byte_length: u64,
}

// Remote write states are constructed only by the optional copy-commit helper.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CopyCommitRemoteOutcome {
    VerifiedWrite,
    AbortedBeforeWrite,
    PartialWriteTerminal,
}

impl DeviceOperationError {
    pub(crate) fn other(message: impl Into<String>) -> Self {
        Self {
            kind: DeviceOperationKind::Other,
            message: message.into(),
            cleanup: None,
        }
    }

    pub(crate) fn timed_out(cleanup: ProcessCleanup) -> Self {
        Self {
            kind: DeviceOperationKind::TimedOut,
            message: "The device operation timed out.".to_string(),
            cleanup: Some(cleanup),
        }
    }

    pub(crate) fn transport(kind: DeviceOperationKind) -> Self {
        let message = match kind {
            DeviceOperationKind::DeviceOffline => "The reviewed device is offline.",
            DeviceOperationKind::DeviceUnauthorized => "The reviewed device is unauthorized.",
            DeviceOperationKind::DeviceDisconnected => {
                "The reviewed device is disconnected or missing."
            }
            DeviceOperationKind::AdbServerUnavailable => "The local ADB service is unavailable.",
            DeviceOperationKind::TransportReset => adb::DEVICE_TRANSPORT_INTERRUPTED_MESSAGE,
            DeviceOperationKind::TransportFailure => {
                "The device connection was lost during execution."
            }
            _ => "The device connection was lost during execution.",
        };
        Self {
            kind,
            message: message.to_string(),
            cleanup: None,
        }
    }

    pub(crate) fn storage_exhausted() -> Self {
        Self {
            kind: DeviceOperationKind::DeviceStorageExhausted,
            message: "The device ran out of storage during execution.".to_string(),
            cleanup: None,
        }
    }

    pub(crate) fn identity(kind: DeviceOperationKind, phase: identity::IdentityCheckPhase) -> Self {
        let message = if phase == identity::IdentityCheckPhase::PostOperation {
            identity::POST_OPERATION_IDENTITY_FAILURE_MARKER
        } else {
            "The reviewed device identity could not be confirmed."
        };
        Self {
            kind,
            message: message.to_string(),
            cleanup: None,
        }
    }
}

impl From<String> for DeviceOperationError {
    fn from(message: String) -> Self {
        Self::other(message)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepRunStatus {
    Executed,
    Skipped,
    Blocked,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressPhase {
    CheckingSkipConditions,
    Executing,
    Verifying,
    Finished,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressStatus {
    Skipped,
    Blocked,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ExecutionProgressEvent {
    pub step_index: usize,
    pub total_steps: usize,
    pub step_id: String,
    pub recipe_ref: String,
    pub step_name: String,
    pub note: String,
    pub phase: ProgressPhase,
    pub status: Option<ProgressStatus>,
    pub message: Option<String>,
}

/// Device boundary used by the executor. Its fourteen typed operations cover
/// bounded install, file, package, permission, and app lifecycle work; identity
/// setup and fake-filesystem selection are lifecycle/configuration hooks.
pub trait ExecutorDevice: std::fmt::Debug {
    /// Configure private real-device identity evidence from the reviewed plan.
    /// Dry-run devices intentionally keep the default no-op implementation.
    fn configure_identity_guard(&mut self, _target: Option<&TargetDeviceBinding>) {}

    /// Configure private execution-time root authority from the reviewed plan.
    /// This lifecycle hook is not part of the executor-visible operation surface.
    fn configure_root_authority(&mut self, _reviewed_root_authorized: bool) {}
    /// Configure the invocation form captured by root preflight and review.
    fn configure_root_shell_route(&mut self, _route: Option<crate::planner::RootShellRoute>) {}

    /// Identify adapters that revalidate root at each root-wrapped command.
    /// This lifecycle hook prevents duplicate runner-level preflight probes.
    fn owns_per_command_root_authority(&self) -> bool {
        false
    }

    fn revalidate_root(&mut self) -> Result<(), DeviceOperationError> {
        Ok(())
    }

    fn uses_fake_device_filesystem(&self) -> bool {
        false
    }
    /// Selects the sandbox-backed adapter for reviewed selected-tree copies.
    ///
    /// This capability is independent from ordinary fake-device filesystem
    /// behavior. Composite test devices can delegate normal device operations
    /// while preparing and committing reviewed trees in the sandbox. Devices
    /// default to the same adapter choice as their ordinary filesystem mode.
    fn uses_fake_copy_commit_adapter(&self) -> bool {
        self.uses_fake_device_filesystem()
    }

    fn install_apk(
        &mut self,
        apk_path: &Path,
        replace_existing: bool,
    ) -> Result<(), DeviceOperationError>;

    /// Record synthetic package state for deterministic dry-run predicates.
    /// Real devices intentionally retain the default no-op implementation and
    /// query their actual package manager state instead.
    fn record_installed_package(&mut self, _package_name: &str) {}

    fn push(&mut self, source: &Path, dest: &str, sync: bool) -> Result<(), DeviceOperationError>;
    fn mkdir_p(&mut self, path: &str) -> Result<(), DeviceOperationError>;
    fn remove_file(&mut self, path: &str) -> Result<(), DeviceOperationError>;
    fn remove_tree(&mut self, path: &str) -> Result<(), DeviceOperationError>;
    fn copy_on_device(
        &mut self,
        source: &str,
        dest: &str,
        recursive: bool,
        privileged: bool,
    ) -> Result<(), DeviceOperationError>;
    fn package_installed(&mut self, package_name: &str) -> Result<bool, DeviceOperationError>;
    fn path_exists(&mut self, path: &str) -> Result<bool, DeviceOperationError>;
    fn path_is_dir(&mut self, path: &str) -> Result<bool, DeviceOperationError>;
    /// Apply one planned permission action through the adapter's fixed command
    /// mapping. The operation contains no caller-supplied shell command.
    /// Baseline actions use ordinary ADB shell execution. Elevated actions use
    /// reviewed root authorization and the adapter's guarded root path; an
    /// adapter unable to perform an elevated action must return a fail-stop
    /// root-authority error.
    fn apply_permission_operation(
        &mut self,
        operation: PermissionOperation,
    ) -> Result<(), DeviceOperationError>;
    fn launch_app(
        &mut self,
        package_name: &str,
        activity: Option<&str>,
    ) -> Result<(), DeviceOperationError>;
    fn force_stop_app(&mut self, package_name: &str) -> Result<(), DeviceOperationError>;

    /// Force-stop one reviewed app for an explicit Android user. Adapters
    /// without user-scoped process control reject the Replace operation.
    fn force_stop_app_for_user(
        &mut self,
        _package_name: &str,
        _user_id: u32,
    ) -> Result<(), DeviceOperationError> {
        Err(DeviceOperationError::other(
            "adapter does not support user-scoped Android app stop",
        ))
    }

    /// Check whether one package has a running Android process.
    /// Adapters without a trustworthy process query block replacement.
    fn app_process_running_for_user(
        &mut self,
        _package_name: &str,
        _user_id: u32,
    ) -> Result<bool, DeviceOperationError> {
        Err(DeviceOperationError::other(
            "adapter does not support Android process inspection for an exact user",
        ))
    }

    #[cfg(test)]
    fn app_process_running(&mut self, _package_name: &str) -> Result<bool, DeviceOperationError> {
        Err(DeviceOperationError::other(
            "adapter does not support Android process inspection",
        ))
    }

    /// Inspect one selected Android directory without following symbolic links.
    /// Adapters that cannot provide a deterministic manifest reject this
    /// capability so reviewed copy operations fail closed.
    fn copy_commit_tree_manifest(
        &mut self,
        _root: &str,
    ) -> Result<Vec<CopyManifestEntry>, DeviceOperationError> {
        Err(DeviceOperationError::other(
            "adapter does not support selected-tree manifest inspection",
        ))
    }

    /// Return a canonical pathname plus device/inode identities for the
    /// selected directory and its parent.
    fn copy_commit_path_binding(&mut self, _path: &str) -> Result<String, DeviceOperationError> {
        Err(DeviceOperationError::other(
            "adapter does not support selected-path identity binding",
        ))
    }

    /// Check whether a Setup Location component exists. Return an error if
    /// the probe cannot establish its state.
    fn copy_commit_path_exists(&mut self, path: &str) -> Result<bool, DeviceOperationError> {
        self.path_exists(path)
    }

    /// Check a path for a symbolic link without following it.
    fn copy_commit_path_is_symlink(&mut self, _path: &str) -> Result<bool, DeviceOperationError> {
        Err(DeviceOperationError::other(
            "adapter cannot verify selected-path symbolic-link state",
        ))
    }

    /// Re-observe the T04 volume and verify the Setup Location still has
    /// matching identity, continuity, visible root, mount state, and write access.
    fn copy_commit_verify_setup_location(
        &mut self,
        _binding: &StorageTargetBinding,
    ) -> Result<(), DeviceOperationError> {
        Err(DeviceOperationError::other(
            "adapter cannot revalidate Setup Location volume continuity and access",
        ))
    }

    /// Create exactly one new directory, failing if the path already exists.
    fn copy_commit_create_directory(&mut self, _path: &str) -> Result<(), DeviceOperationError> {
        Err(DeviceOperationError::other(
            "adapter does not support exclusive directory creation",
        ))
    }

    /// Remove exactly one empty directory. Recursive deletion is not part of
    /// the selected-tree copy contract.
    fn copy_commit_remove_empty_directory(
        &mut self,
        _path: &str,
    ) -> Result<(), DeviceOperationError> {
        Err(DeviceOperationError::other(
            "adapter does not support exact empty-directory removal",
        ))
    }

    /// Prepares the optional Android helper used for selected-root-relative
    /// mutations. Adapters without this capability reject that operation.
    fn copy_commit_prepare_mutation_helper(
        &mut self,
        _stage_root: &str,
        _helper_path: &str,
    ) -> Result<(), DeviceOperationError> {
        Err(DeviceOperationError::other(
            "selected App Target mutation requires the optional Android no-follow helper",
        ))
    }

    /// Applies one reviewed mutation relative to the selected directory.
    fn copy_commit_apply_selected_root_mutation(
        &mut self,
        _selected_root: &str,
        _destination_binding: &str,
        _stage_root: &str,
        _helper_path: &str,
        _expected_entry: &str,
        _mutation: &CopyCommitMutation,
    ) -> Result<(), DeviceOperationError> {
        Err(DeviceOperationError::other(
            "device adapter does not expose selected-root-relative no-follow mutation",
        ))
    }
    /// Create one reviewed file with final-component O_EXCL semantics and
    /// return only after the device helper verifies exact readback.
    #[allow(clippy::too_many_arguments)]
    fn copy_commit_create_file_exclusive(
        &mut self,
        _selected_root: &str,
        _destination_binding: &str,
        _stage_root: &str,
        _helper_path: &str,
        _relative_path: &str,
        _package_name: &str,
        _user_id: u32,
        _expected_absence: &str,
        _expected_source_sha256: &str,
        _expected_source_length: u64,
        _operation_id: &str,
        _before_helper_dispatch: &mut dyn FnMut() -> Result<(), String>,
        _after_remote_quiescent: &mut dyn FnMut(CopyCommitRemoteOutcome) -> Result<(), String>,
    ) -> Result<CopyCommitConfigurationWriteOutcome, DeviceOperationError> {
        Err(DeviceOperationError::other(
            "adapter does not support reviewed exclusive file creation",
        ))
    }

    /// Reads the existing RetroArch configuration through the no-follow helper.
    fn copy_commit_read_retroarch_config(
        &mut self,
        _parent: &str,
        _parent_binding: &str,
    ) -> Result<Vec<u8>, DeviceOperationError> {
        Err(DeviceOperationError::other(
            "adapter does not support no-follow RetroArch configuration reads",
        ))
    }

    /// Replaces the reviewed RetroArch configuration in place after the native commit callback.
    #[allow(clippy::too_many_arguments)]
    fn copy_commit_replace_retroarch_config(
        &mut self,
        _selected_root: &str,
        _destination_binding: &str,
        _stage_root: &str,
        _helper_path: &str,
        _relative_path: &str,
        _package_name: &str,
        _user_id: u32,
        _expected_original_sha256: &str,
        _expected_original_length: u64,
        _expected_source_sha256: &str,
        _expected_source_length: u64,
        _operation_id: &str,
        _before_helper_dispatch: &mut dyn FnMut() -> Result<(), String>,
        _after_remote_quiescent: &mut dyn FnMut(CopyCommitRemoteOutcome) -> Result<(), String>,
    ) -> Result<CopyCommitConfigurationWriteOutcome, DeviceOperationError> {
        Err(DeviceOperationError::other(
            "adapter does not support operation-bound RetroArch configuration replacement",
        ))
    }

    /// Removes the temporary one-shot helper from its staging directory.
    fn copy_commit_cleanup_mutation_helper(
        &mut self,
        _helper_path: &str,
    ) -> Result<(), DeviceOperationError> {
        Ok(())
    }
}

/// Closed ADB permission action accepted by the executor device boundary.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum PermissionOperation {
    GrantRuntimePermission {
        package_name: String,
        permission: String,
        permission_set: PermissionSetKind,
    },
    AllowAppOp {
        package_name: String,
        operation: String,
        permission_set: PermissionSetKind,
    },
}

impl PermissionOperation {
    fn permission_set(&self) -> PermissionSetKind {
        match self {
            Self::GrantRuntimePermission { permission_set, .. }
            | Self::AllowAppOp { permission_set, .. } => *permission_set,
        }
    }

    fn is_elevated(&self) -> bool {
        self.permission_set() == PermissionSetKind::Elevated
    }

    fn adb_shell_arguments(&self) -> Vec<String> {
        match self {
            Self::GrantRuntimePermission {
                package_name,
                permission,
                ..
            } => vec![
                "pm".to_string(),
                "grant".to_string(),
                package_name.clone(),
                permission.clone(),
            ],
            Self::AllowAppOp {
                package_name,
                operation,
                ..
            } => vec![
                "appops".to_string(),
                "set".to_string(),
                package_name.clone(),
                operation.clone(),
                "allow".to_string(),
            ],
        }
    }
}

#[derive(Debug)]
pub struct ExecutorRunner<D: ExecutorDevice = FakeDryRunDevice> {
    adapters: ExecutorAdapters<D>,
    setup_location_lease: Option<Arc<SetupLocationMutationLease>>,
    operation_fence: Option<crate::operation_fence::OperationFenceBinding>,
    configuration_backup_root: Option<PathBuf>,
    root_preflight: RootPreflightState,
    root_preflight_failure: Option<String>,
    configuration_write_readback: Option<ConfigurationWriteReadback>,
    #[cfg(test)]
    github_release_metadata_fixtures: Option<std::collections::VecDeque<Value>>,
}

/// Internal markers emitted immediately around each call to run_step.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum OperationLifecycle {
    Started { step_id: String },
    Finished { step_id: String },
}

/// A failed step record can also mean plan admission failed. Only the runner
/// observes whether execution actually crossed the step boundary.
pub(crate) struct ConfigurationRunResult {
    pub(crate) result: ExecutionRunResult,
    pub(crate) readback: Option<ConfigurationWriteReadback>,
    pub(crate) step_started: bool,
}

impl Default for ExecutorRunner<FakeDryRunDevice> {
    fn default() -> Self {
        Self {
            adapters: ExecutorAdapters::default(),
            setup_location_lease: None,
            operation_fence: None,
            configuration_backup_root: None,
            root_preflight: RootPreflightState::NotRun,
            root_preflight_failure: None,
            configuration_write_readback: None,
            #[cfg(test)]
            github_release_metadata_fixtures: None,
        }
    }
}

/// Admit every user-provided local-input artifact source in a plan without
/// mutating the device or materializing artifacts.
///
/// Structural binding validation runs first so the same-Recipe binding guard
/// keeps reporting `app_artifact_input_binding_invalid`. Each bound source is
/// then admitted through the authoritative local-input resolver, which checks
/// existence, file kind, readability, and sandbox containment. The first
/// failure is returned as a stable artifact error code so callers can fail
/// closed before any device-mutating step or artifact materialization.
pub(crate) fn admit_plan_local_inputs(
    plan: &ExecutionPlan,
    sandbox: &SandboxRoots,
) -> Result<(), &'static str> {
    crate::planner::validate_execution_plan_local_input_bindings(plan)?;
    let resolver = ArtifactResolver::new(sandbox);
    for artifact in &plan.artifacts {
        let ExecutionArtifactSource::LocalInput { input_id } = &artifact.source else {
            continue;
        };
        let path = crate::planner::validated_local_input_path(plan, input_id)
            .map_err(|_| "app_artifact_input_binding_invalid")?;
        resolver
            .admit_local_input(&artifact.type_name, &artifact.cache, Path::new(path))
            .map_err(|error| error.code())?;
    }
    Ok(())
}

/// Admit local-input artifacts when the executor has no sandbox roots.
///
/// Local-input artifacts are only admitted through the sandbox-backed
/// resolver, so without sandbox roots their existence, file kind, readability,
/// and sandbox containment cannot be checked. This fails closed with the
/// stable sandbox-rejection code so a plan that declares any local-input
/// artifact is rejected before a device-mutating step or artifact
/// materialization. Plans that declare no local-input artifacts are admitted
/// unchanged.
fn admit_plan_local_inputs_without_sandbox_roots(plan: &ExecutionPlan) -> Result<(), &'static str> {
    crate::planner::validate_execution_plan_local_input_bindings(plan)?;
    let has_local_input = plan
        .artifacts
        .iter()
        .any(|artifact| matches!(&artifact.source, ExecutionArtifactSource::LocalInput { .. }));
    if has_local_input {
        return Err("artifact_sandbox_rejected");
    }
    Ok(())
}

impl<D: ExecutorDevice> ExecutorRunner<D> {
    pub fn new(adapters: ExecutorAdapters<D>) -> Self {
        Self::new_with_setup_location_lease(adapters, None)
    }

    pub(crate) fn new_with_setup_location_lease(
        adapters: ExecutorAdapters<D>,
        setup_location_lease: Option<Arc<SetupLocationMutationLease>>,
    ) -> Self {
        Self {
            adapters,
            setup_location_lease,
            operation_fence: None,
            configuration_backup_root: None,
            root_preflight: RootPreflightState::NotRun,
            root_preflight_failure: None,
            configuration_write_readback: None,
            #[cfg(test)]
            github_release_metadata_fixtures: None,
        }
    }

    pub(crate) fn set_operation_fence(
        &mut self,
        operation_fence: Option<crate::operation_fence::OperationFenceBinding>,
    ) {
        self.operation_fence = operation_fence;
    }

    pub(crate) fn set_configuration_backup_root(&mut self, root: PathBuf) {
        self.configuration_backup_root = Some(root);
    }

    /// Capture the source and selected destination state for each App Target
    /// directory copy before review. Execution reuses these snapshots and the
    /// copy adapter rejects source or destination drift before mutation.
    /// Configuration-only planning has no device adapter, so it does not
    /// prepare these snapshots itself.
    #[allow(dead_code)]
    pub fn prepare_copy_commit_snapshots(
        &mut self,
        plan: &mut ExecutionPlan,
    ) -> Result<(), String> {
        self.prepare_copy_commit_snapshots_with_storage_targets(plan, &[])
    }

    /// Prepare copy snapshots with trusted bindings for active Setup Location
    /// destination references.
    pub fn prepare_copy_commit_snapshots_with_storage_targets(
        &mut self,
        plan: &mut ExecutionPlan,
        storage_targets: &[StorageTargetBinding],
    ) -> Result<(), String> {
        self.prepare_copy_commit_snapshots_with_configuration_sources(plan, storage_targets)
            .map(|_| ())
    }

    /// Prepare copy snapshots and retain the exact existing configuration bytes used for review.
    pub(crate) fn prepare_copy_commit_snapshots_with_configuration_sources(
        &mut self,
        plan: &mut ExecutionPlan,
        storage_targets: &[StorageTargetBinding],
    ) -> Result<Vec<PreparedRetroArchConfigurationWrite>, String> {
        plan.copy_commit_snapshots.clear();
        validate_supported_copy_plan(plan)?;
        self.adapters
            .device
            .configure_identity_guard(plan.target_device.as_ref());
        self.adapters
            .device
            .configure_root_authority(reviewed_root_authorized(plan));
        self.adapters
            .device
            .configure_root_shell_route(plan.device_context.root_shell_mode);

        let sandbox = self
            .adapters
            .sandbox()
            .map_err(|error| error.message)?
            .clone();
        let state = ExecutionState::from_plan(plan);
        let mut snapshots = Vec::new();

        for step in plan
            .steps
            .iter()
            .filter(|step| step.type_name == "copy_files")
        {
            if is_retroarch_config_write_step(step) {
                continue;
            }
            if has_runtime_output_reference(step) {
                continue;
            }
            let resolved_params =
                resolve_step_params(&state, &step.params).map_err(|error| error.message)?;
            let Some(destination_kind) = copy_commit_destination_kind(step, &resolved_params)?
            else {
                continue;
            };
            let destination_value = resolved_params.get("dest");
            let setup_destination_value = if destination_kind
                == CopyCommitDestinationKind::SetupLocation
            {
                Some(runtime_value_param(&resolved_params, "dest").map_err(|error| error.message)?)
            } else {
                None
            };
            let destination = if let Some(runtime) = &setup_destination_value {
                runtime
                    .value
                    .as_str()
                    .ok_or_else(|| "Setup Location reference must resolve to an ID".to_string())?
            } else {
                destination_value.and_then(Value::as_str).ok_or_else(|| {
                    "selected directory validation requires a destination".to_string()
                })?
            };
            let source =
                runtime_value_param(&resolved_params, "source").map_err(|error| error.message)?;
            let source_path = source_path_from_value(&source).map_err(|error| error.message)?;
            sandbox
                .ensure_read_allowed(&source_path)
                .map_err(|error| error.message)?;
            let setup_binding = if destination_kind == CopyCommitDestinationKind::SetupLocation {
                Some(active_setup_location_binding(
                    storage_targets,
                    destination,
                    plan,
                )?)
            } else {
                None
            };
            match destination_kind {
                CopyCommitDestinationKind::AppTarget => self
                    .ensure_root_preflight()
                    .map_err(|error| error.message)?,
                CopyCommitDestinationKind::SharedDevicePath
                    if !self.adapters.device.uses_fake_copy_commit_adapter() =>
                {
                    self.adapters
                        .device
                        .copy_commit_path_binding(destination)
                        .map_err(|error| error.message)?;
                }
                CopyCommitDestinationKind::SharedDevicePath => {}
                CopyCommitDestinationKind::SetupLocation => {}
            }

            let copy_policy = resolved_params
                .get("copy_policy")
                .and_then(Value::as_str)
                .unwrap_or("merge");
            let operation = CopyCommitOperation::from_legacy_directory_policy(copy_policy)
                .map_err(|error| error.to_string())?;
            let request = if self.adapters.device.uses_fake_copy_commit_adapter() {
                match destination_kind {
                    CopyCommitDestinationKind::AppTarget => CopyCommitRequest::reviewed_directory(
                        &source_path,
                        &sandbox.fake_device_root,
                        destination,
                        operation,
                    ),
                    CopyCommitDestinationKind::SharedDevicePath => {
                        CopyCommitRequest::reviewed_shared_directory(
                            &source_path,
                            &sandbox.fake_device_root,
                            destination,
                            operation,
                        )
                    }
                    CopyCommitDestinationKind::SetupLocation => {
                        CopyCommitRequest::reviewed_fake_setup_directory(
                            &source_path,
                            &sandbox.fake_device_root,
                            setup_binding.clone().expect(
                                "Setup Location binding is resolved before request creation",
                            ),
                            operation,
                        )
                    }
                }
            } else {
                match destination_kind {
                    CopyCommitDestinationKind::SetupLocation => {
                        let binding = setup_binding
                            .clone()
                            .expect("Setup Location binding is resolved before request creation");
                        let (precondition, destination_manifest) =
                            inspect_android_setup_destination(&mut self.adapters.device, &binding)?;
                        CopyCommitRequest::reviewed_setup_directory(
                            &source_path,
                            &sandbox.fake_device_root,
                            binding,
                            precondition,
                            operation,
                            destination_manifest,
                        )
                    }
                    CopyCommitDestinationKind::AppTarget
                    | CopyCommitDestinationKind::SharedDevicePath => {
                        let destination_manifest = self
                            .adapters
                            .device
                            .copy_commit_tree_manifest(destination)
                            .map_err(|error| error.message)?;
                        let destination_binding = self
                            .adapters
                            .device
                            .copy_commit_path_binding(destination)
                            .map_err(|error| error.message)?;
                        if destination_kind == CopyCommitDestinationKind::AppTarget {
                            CopyCommitRequest::reviewed_android_directory(
                                &source_path,
                                &sandbox.fake_device_root,
                                destination,
                                operation,
                                destination_manifest,
                                destination_binding,
                            )
                        } else {
                            CopyCommitRequest::reviewed_android_shared_directory(
                                &source_path,
                                &sandbox.fake_device_root,
                                destination,
                                operation,
                                destination_manifest,
                                destination_binding,
                            )
                        }
                    }
                }
            }
            .map_err(|error| error.to_string())?;
            let snapshot =
                ExecutionCopyCommitSnapshot::from_request(&step.id, &source_path, &request);
            validate_setup_location_snapshot_writer(plan, &snapshot)?;
            snapshots.push(snapshot);
        }

        copy_commit::prepare_ordered_copy_projections(&plan.steps, &mut snapshots)?;
        copy_commit::validate_ordered_writer_preconditions(&snapshots)?;
        validate_unreviewed_legacy_shared_copy_writers(
            &mut self.adapters.device,
            &sandbox.fake_device_root,
            plan,
            &snapshots,
        )?;
        plan.copy_commit_snapshots = snapshots;
        self.prepare_retroarch_config_write_precondition(plan, &sandbox)
    }

    /// Bind the exact configuration artifact to one confirmed-absent target.
    /// The caller finalizes the reviewed plan digest only after this binding is
    /// recorded, so execution can use the retained bytes without re-reading a
    /// mutable host source.
    fn prepare_retroarch_config_write_precondition(
        &mut self,
        plan: &mut ExecutionPlan,
        sandbox: &SandboxRoots,
    ) -> Result<Vec<PreparedRetroArchConfigurationWrite>, String> {
        let state = ExecutionState::from_plan(plan);
        let mut prepared = Vec::new();
        let step_ids = plan
            .steps
            .iter()
            .filter(|step| is_retroarch_config_write_step(step))
            .map(|step| step.id.clone())
            .collect::<Vec<_>>();

        for step_id in step_ids {
            let step = plan
                .steps
                .iter()
                .find(|step| step.id == step_id)
                .ok_or_else(|| {
                    "RetroArch configuration step disappeared during review.".to_string()
                })?;
            let artifact = retroarch_config_write_artifact_for_review(step)
                .cloned()
                .ok_or_else(|| "Frozen RetroArch configuration artifact is missing.".to_string())?;
            if !artifact["absencePrecondition"].is_null()
                || !artifact["originalFilePrecondition"].is_null()
            {
                return Err(
                    "RetroArch configuration file precondition was already prepared.".to_string(),
                );
            }
            let operation = artifact["operation"]
                .as_str()
                .filter(|operation| matches!(*operation, "create" | "replace"))
                .ok_or_else(|| {
                    "Frozen RetroArch configuration operation is invalid.".to_string()
                })?;
            let params =
                resolve_step_params(&state, &step.params).map_err(|error| error.message)?;
            let destination_kind = if is_retroarch_config_write_step(step) {
                if step.app_id.as_deref() != Some("retroarch")
                    || params.get("dest_kind").and_then(Value::as_str) != Some("file")
                {
                    return Err(
                        "RetroArch configuration creation must use the app-owned file target."
                            .to_string(),
                    );
                }
                Some(CopyCommitDestinationKind::AppTarget)
            } else {
                copy_commit_destination_kind(step, &params)?
            };
            if destination_kind != Some(CopyCommitDestinationKind::AppTarget) {
                return Err(
                    "RetroArch configuration creation requires its reviewed App Target."
                        .to_string(),
                );
            }
            let destination = params
                .get("dest")
                .and_then(Value::as_str)
                .ok_or_else(|| "RetroArch configuration destination is unresolved.".to_string())?;
            let frozen_bytes = retroarch_config_write_artifact_bytes(&artifact)?;
            if artifact["targetIdentity"]["appId"].as_str() != Some("retroarch")
                || artifact["targetIdentity"]["targetId"].as_str() != Some("config")
            {
                return Err(
                    "Frozen RetroArch configuration target identity is invalid.".to_string()
                );
            }
            if !qualification_target_matches_plan(plan, step, &artifact, destination)
                || artifact["sourceIdentity"]["byteLength"].as_u64()
                    != Some(frozen_bytes.len() as u64)
            {
                return Err(
                    "Frozen RetroArch configuration source or target identity is invalid."
                        .to_string(),
                );
            }
            let parent = device_parent(destination).ok_or_else(|| {
                "RetroArch configuration target has no parent directory.".to_string()
            })?;
            let file_name = Path::new(destination)
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| *name == "retroarch.cfg")
                .ok_or_else(|| "RetroArch configuration target filename is invalid.".to_string())?;

            let (parent_binding, target_exists, target_is_symlink, authority) = if self
                .adapters
                .device
                .uses_fake_copy_commit_adapter()
            {
                let root_anchor = self
                    .adapters
                    .fake_protected_write_root_anchor
                    .as_ref()
                    .ok_or_else(|| {
                        "Dry-run configuration sandbox root could not be anchored safely."
                            .to_string()
                    })?;
                let fake_target = sandbox
                    .fake_device_path(destination)
                    .map_err(|error| error.message)?;
                let fake_target = root_anchor
                    .resolve_selected_path(&sandbox.fake_device_root, &fake_target)
                    .map_err(|_| {
                        "Dry-run configuration sandbox root changed during review.".to_string()
                    })?;
                let fake_parent = fake_target
                    .parent()
                    .ok_or_else(|| "Dry-run configuration target has no parent.".to_string())?;
                open_fake_config_write_parent_directory(root_anchor, fake_parent, true).map_err(
                    |_| "Dry-run configuration parent could not be prepared safely.".to_string(),
                )?;
                let binding = Self::fake_directory_identity_binding(fake_parent)?;
                let (exists, is_symlink) = match std::fs::symlink_metadata(&fake_target) {
                    Ok(metadata) => (true, metadata.file_type().is_symlink()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => (false, false),
                    Err(error) => {
                        return Err(format!(
                            "Dry-run configuration target could not be inspected: {error}"
                        ));
                    }
                };
                (binding, exists, is_symlink, "dry_run_sandbox")
            } else {
                self.ensure_root_preflight()
                    .map_err(|error| error.message)?;
                let before = self
                    .adapters
                    .device
                    .copy_commit_path_binding(parent)
                    .map_err(|error| error.message)?;
                let is_symlink = self
                    .adapters
                    .device
                    .copy_commit_path_is_symlink(destination)
                    .map_err(|error| error.message)?;
                let exists = self
                    .adapters
                    .device
                    .path_exists(destination)
                    .map_err(|error| error.message)?;
                let after = self
                    .adapters
                    .device
                    .copy_commit_path_binding(parent)
                    .map_err(|error| error.message)?;
                if before != after {
                    return Err(
                        "RetroArch configuration parent identity changed during review."
                            .to_string(),
                    );
                }
                (before, exists, is_symlink, "device")
            };

            if operation == "create" && (target_exists || target_is_symlink) {
                return Err(
                    "RetroArch configuration target already exists; create-only review is blocked."
                        .to_string(),
                );
            }
            if operation == "replace" && (!target_exists || target_is_symlink) {
                return Err(
                    "RetroArch configuration replacement requires an existing regular file."
                        .to_string(),
                );
            }

            let original_bytes = if operation == "replace" {
                Some(if self.adapters.device.uses_fake_device_filesystem() {
                    let target = sandbox
                        .fake_device_path(destination)
                        .map_err(|error| error.message)?;
                    let metadata = std::fs::symlink_metadata(&target).map_err(|error| {
                        format!("RetroArch configuration target could not be inspected: {error}")
                    })?;
                    if !metadata.file_type().is_file() {
                        return Err(
                            "RetroArch configuration replacement requires a regular file."
                                .to_string(),
                        );
                    }
                    std::fs::read(&target).map_err(|error| {
                        format!("RetroArch configuration target could not be read: {error}")
                    })?
                } else {
                    self.adapters
                        .device
                        .copy_commit_read_retroarch_config(parent, &parent_binding)
                        .map_err(|error| error.message)?
                })
            } else {
                None
            };
            let precondition = if operation == "create" {
                json!({
                    "status": "confirmed_absent",
                    "authority": authority,
                    "targetPath": destination,
                    "parentPath": parent,
                    "parentBinding": parent_binding,
                    "entryName": file_name,
                })
            } else {
                let original_bytes = original_bytes.as_ref().ok_or_else(|| {
                    "RetroArch configuration replacement bytes are unavailable.".to_string()
                })?;
                json!({
                    "status": "confirmed_existing",
                    "authority": authority,
                    "targetPath": destination,
                    "parentPath": parent,
                    "parentBinding": parent_binding,
                    "entryName": file_name,
                    "sha256": crate::runtime_configuration::sha256_hex(original_bytes),
                    "byteLength": original_bytes.len(),
                })
            };
            prepared.push(PreparedRetroArchConfigurationWrite {
                step_id: step_id.clone(),
                operation: operation.to_string(),
                destination: destination.to_string(),
                precondition: precondition.clone(),
                original_bytes,
            });
            let step = plan
                .steps
                .iter_mut()
                .find(|step| step.id == step_id)
                .ok_or_else(|| {
                    "RetroArch configuration step disappeared during review.".to_string()
                })?;
            let source = step
                .params
                .get_mut("source")
                .ok_or_else(|| "Frozen RetroArch configuration source is missing.".to_string())?;
            let crate::planner::ExecutionParamValue::Literal { value } = source else {
                return Err("Frozen RetroArch configuration source is not immutable.".to_string());
            };
            value["absencePrecondition"] = if operation == "create" {
                precondition.clone()
            } else {
                Value::Null
            };
            value["originalFilePrecondition"] = if operation == "replace" {
                precondition
            } else {
                Value::Null
            };
            if operation == "create" {
                value["backupMode"] = json!("disabled");
                value["backupWaiverDigest"] = Value::Null;
            }
        }
        Ok(prepared)
    }

    fn fake_directory_identity_binding(path: &Path) -> Result<String, String> {
        let metadata = std::fs::symlink_metadata(path)
            .map_err(|error| format!("Dry-run target parent could not be inspected: {error}"))?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err("Dry-run target parent is not a real directory.".to_string());
        }
        let canonical = std::fs::canonicalize(path).map_err(|error| {
            format!("Dry-run target parent could not be canonicalized: {error}")
        })?;
        let parent = path
            .parent()
            .ok_or_else(|| "Dry-run target parent has no parent directory.".to_string())?;
        let parent_metadata = std::fs::symlink_metadata(parent)
            .map_err(|error| format!("Dry-run target ancestor could not be inspected: {error}"))?;
        if !parent_metadata.is_dir() || parent_metadata.file_type().is_symlink() {
            return Err("Dry-run target ancestor is not a real directory.".to_string());
        }
        let canonical_parent = std::fs::canonicalize(parent).map_err(|error| {
            format!("Dry-run target ancestor could not be canonicalized: {error}")
        })?;
        #[cfg(unix)]
        let (identity, parent_identity) = {
            use std::os::unix::fs::MetadataExt;
            (
                json!({ "device": metadata.dev(), "inode": metadata.ino() }),
                json!({
                    "device": parent_metadata.dev(),
                    "inode": parent_metadata.ino(),
                }),
            )
        };
        #[cfg(not(unix))]
        let (identity, parent_identity) = (
            json!({ "canonicalPath": canonical }),
            json!({ "canonicalPath": canonical_parent }),
        );
        Ok(json!({
            "canonicalPath": canonical,
            "selectedIdentity": identity,
            "canonicalParentPath": canonical_parent,
            "parentIdentity": parent_identity,
        })
        .to_string())
    }

    /// Supply release metadata fixtures to exercise the production selection path offline.
    #[cfg(test)]
    pub(crate) fn set_github_release_metadata_fixtures(&mut self, fixtures: Vec<Value>) {
        self.github_release_metadata_fixtures = Some(std::collections::VecDeque::from(fixtures));
    }

    #[cfg(test)]
    pub fn adapters(&self) -> &ExecutorAdapters<D> {
        &self.adapters
    }

    #[cfg(test)]
    pub fn run(&mut self, plan: &ExecutionPlan) -> ExecutionRunResult {
        self.run_with_progress(plan, |_| {})
    }

    pub fn run_with_progress(
        &mut self,
        plan: &ExecutionPlan,
        progress_callback: impl FnMut(ExecutionProgressEvent),
    ) -> ExecutionRunResult {
        self.run_with_progress_and_cancel(plan, progress_callback, || false)
    }

    /// Execute in plan order and observe cancellation only between atomic steps.
    ///
    /// A cancellation request never interrupts or rolls back the current device
    /// operation. Once observed, no later step resolves parameters, executes,
    /// or verifies. Completed progress remains intact; later runner records are
    /// internally cancelled while the session report leaves those never-started
    /// steps pending so a terminal projection can label them "Not attempted"
    /// without adding a serialized status.
    pub fn run_with_progress_and_cancel(
        &mut self,
        plan: &ExecutionPlan,
        mut progress_callback: impl FnMut(ExecutionProgressEvent),
        should_cancel: impl Fn() -> bool,
    ) -> ExecutionRunResult {
        self.run_with_progress_and_cancel_inner(plan, &mut progress_callback, should_cancel, |_| {})
    }

    pub(crate) fn run_with_configuration_readback_and_cancel(
        &mut self,
        plan: &ExecutionPlan,
        mut progress_callback: impl FnMut(ExecutionProgressEvent),
        should_cancel: impl Fn() -> bool,
    ) -> ConfigurationRunResult {
        self.configuration_write_readback = None;
        let mut step_started = false;
        let result = self.run_with_progress_and_cancel_inner(
            plan,
            &mut progress_callback,
            should_cancel,
            |_| step_started = true,
        );
        ConfigurationRunResult {
            result,
            readback: self.configuration_write_readback.take(),
            step_started,
        }
    }

    /// Execute one qualification run while observing the production runner
    /// lifecycle around each atomic operation. This is private test
    /// infrastructure; production callers keep the unchanged public runner
    /// method above. Execution-session slot ownership is observed separately
    /// at the manager boundary rather than inferred from this callback.
    #[cfg(test)]
    pub(crate) fn run_with_progress_and_cancel_observed(
        &mut self,
        plan: &ExecutionPlan,
        mut progress_callback: impl FnMut(ExecutionProgressEvent),
        should_cancel: impl Fn() -> bool,
        operation_observer: impl FnMut(OperationLifecycle),
    ) -> ExecutionRunResult {
        self.run_with_progress_and_cancel_inner(
            plan,
            &mut progress_callback,
            should_cancel,
            operation_observer,
        )
    }

    fn run_with_progress_and_cancel_inner(
        &mut self,
        plan: &ExecutionPlan,
        progress_callback: &mut impl FnMut(ExecutionProgressEvent),
        should_cancel: impl Fn() -> bool,
        mut operation_observer: impl FnMut(OperationLifecycle),
    ) -> ExecutionRunResult {
        let total_steps = plan.steps.len();
        self.root_preflight = RootPreflightState::NotRun;
        self.root_preflight_failure = None;
        let local_input_admission_code = match self.adapters.sandbox() {
            Ok(sandbox) => admit_plan_local_inputs(plan, sandbox).err(),
            Err(_) => admit_plan_local_inputs_without_sandbox_roots(plan).err(),
        };
        if let Some(artifact_code) = local_input_admission_code {
            let steps = plan
                .steps
                .iter()
                .enumerate()
                .map(|(index, step)| {
                    let (status, message) = if index == 0 {
                        (
                            StepRunStatus::Failed,
                            format!("{artifact_code}: Local input admission failed."),
                        )
                    } else {
                        (
                            StepRunStatus::Blocked,
                            "execution blocked after plan admission failed".to_string(),
                        )
                    };
                    record(step, status, Some(message), OrderedMap::new())
                })
                .collect();
            return ExecutionRunResult {
                success: false,
                cancelled: false,
                total_steps,
                steps,
                resolved_releases: Vec::new(),
                resolved_artifacts: Vec::new(),
            };
        }
        let copy_plan_admission = validate_supported_copy_plan(plan)
            .and_then(|()| validate_copy_commit_snapshot_coverage(plan));
        if let Err(message) = copy_plan_admission {
            let steps = plan
                .steps
                .iter()
                .enumerate()
                .map(|(index, step)| {
                    let (status, detail) = if index == 0 {
                        (
                            StepRunStatus::Failed,
                            format!("invalid_execution_plan: {message}"),
                        )
                    } else {
                        (
                            StepRunStatus::Blocked,
                            "execution blocked after copy review validation failed".to_string(),
                        )
                    };
                    record(step, status, Some(detail), OrderedMap::new())
                })
                .collect();
            return ExecutionRunResult {
                success: false,
                cancelled: false,
                total_steps,
                steps,
                resolved_releases: Vec::new(),
                resolved_artifacts: Vec::new(),
            };
        }
        let step_ids_in_plan = plan
            .steps
            .iter()
            .map(|step| step.id.clone())
            .collect::<HashSet<_>>();
        let mut state = ExecutionState::from_plan(plan);
        let mut records = Vec::new();
        let mut cancelled = false;
        let mut aborted = false;
        self.adapters
            .device
            .configure_identity_guard(plan.target_device.as_ref());
        self.adapters
            .device
            .configure_root_authority(reviewed_root_authorized(plan));
        self.adapters
            .device
            .configure_root_shell_route(plan.device_context.root_shell_mode);

        for step in &plan.steps {
            if aborted {
                let message = "execution aborted after root preflight failure".to_string();
                records.push(record(
                    step,
                    StepRunStatus::Blocked,
                    Some(message),
                    OrderedMap::new(),
                ));
                continue;
            }
            if cancelled || should_cancel() {
                cancelled = true;
                let message = "execution cancelled before step scheduling".to_string();
                records.push(record(
                    step,
                    StepRunStatus::Cancelled,
                    Some(message),
                    OrderedMap::new(),
                ));
                continue;
            }
            progress_callback(progress_event(
                step,
                total_steps,
                plan,
                ProgressPhase::CheckingSkipConditions,
                None,
                None,
            ));

            let blocking_dependencies = blocking_dependencies(&state, &step.dependencies);
            if !blocking_dependencies.is_empty() {
                let message = format!("dependency blocked: {}", blocking_dependencies.join(", "));
                state.steps.insert(
                    step.id.clone(),
                    StepRuntimeState {
                        status: StepRuntimeStatus::Blocked,
                        outputs: OrderedMap::new(),
                    },
                );
                progress_callback(progress_event(
                    step,
                    total_steps,
                    plan,
                    ProgressPhase::Finished,
                    Some(ProgressStatus::Blocked),
                    Some(message.clone()),
                ));
                records.push(record(
                    step,
                    StepRunStatus::Blocked,
                    Some(message),
                    OrderedMap::new(),
                ));
                continue;
            }

            if let Some(message) = missing_capabilities_message(plan, step) {
                state.steps.insert(
                    step.id.clone(),
                    StepRuntimeState {
                        status: StepRuntimeStatus::Failed,
                        outputs: OrderedMap::new(),
                    },
                );
                progress_callback(progress_event(
                    step,
                    total_steps,
                    plan,
                    ProgressPhase::Finished,
                    Some(ProgressStatus::Failed),
                    Some(message.clone()),
                ));
                records.push(record(
                    step,
                    StepRunStatus::Failed,
                    Some(message),
                    OrderedMap::new(),
                ));
                continue;
            }

            if step.type_name == "grant_permissions"
                && (step.permission_plan.is_some() || step.app_id.is_some())
            {
                match crate::planner::validated_plan_permission_plan(plan, step) {
                    Err(reason) => {
                        let message = format!(
                            "The reviewed permission plan is invalid: {reason}. Prepare a fresh review before execution."
                        );
                        state.steps.insert(
                            step.id.clone(),
                            StepRuntimeState {
                                status: StepRuntimeStatus::Failed,
                                outputs: OrderedMap::new(),
                            },
                        );
                        progress_callback(progress_event(
                            step,
                            total_steps,
                            plan,
                            ProgressPhase::Finished,
                            Some(ProgressStatus::Failed),
                            Some(message.clone()),
                        ));
                        records.push(record_with_failure(
                            step,
                            StepRunStatus::Failed,
                            Some(message),
                            OrderedMap::new(),
                            None,
                            None,
                        ));
                        break;
                    }
                    Ok((_, permission_plan)) if !permission_plan.has_applicable_actions() => {
                        let outputs = permission_not_applicable_outputs(step, permission_plan);
                        let message =
                            "No actions in the selected permission set apply to this Android API level."
                                .to_string();
                        state.steps.insert(
                            step.id.clone(),
                            StepRuntimeState {
                                status: StepRuntimeStatus::Skipped,
                                outputs: outputs.clone(),
                            },
                        );
                        progress_callback(progress_event(
                            step,
                            total_steps,
                            plan,
                            ProgressPhase::Finished,
                            Some(ProgressStatus::Skipped),
                            Some(message.clone()),
                        ));
                        records.push(record(step, StepRunStatus::Skipped, Some(message), outputs));
                        continue;
                    }
                    Ok((_, _)) => {}
                }
            }

            if plan_step_root_requirements(plan, step).any() {
                if let Err(failure) = self.ensure_root_preflight() {
                    let device_fail_stop = failure
                        .failure_kind
                        .is_some_and(StepFailureKind::requires_device_fail_stop);
                    let message = failure.message.clone();
                    self.root_preflight_failure = Some(message.clone());
                    state.steps.insert(
                        step.id.clone(),
                        StepRuntimeState {
                            status: StepRuntimeStatus::Failed,
                            outputs: OrderedMap::new(),
                        },
                    );
                    progress_callback(progress_event(
                        step,
                        total_steps,
                        plan,
                        ProgressPhase::Finished,
                        Some(ProgressStatus::Failed),
                        Some(message.clone()),
                    ));
                    records.push(record_with_failure(
                        step,
                        StepRunStatus::Failed,
                        Some(message),
                        OrderedMap::new(),
                        failure.failure_kind,
                        failure.cleanup,
                    ));
                    if device_fail_stop {
                        break;
                    }
                    aborted = true;
                    continue;
                }
            }

            let active_conflicts = step
                .constraints
                .conflicts_with
                .iter()
                .filter(|conflict| step_ids_in_plan.contains(*conflict))
                .cloned()
                .collect::<Vec<_>>();
            if !active_conflicts.is_empty() {
                let message = format!("conflicting steps present: {}", active_conflicts.join(", "));
                state.steps.insert(
                    step.id.clone(),
                    StepRuntimeState {
                        status: StepRuntimeStatus::Failed,
                        outputs: OrderedMap::new(),
                    },
                );
                progress_callback(progress_event(
                    step,
                    total_steps,
                    plan,
                    ProgressPhase::Finished,
                    Some(ProgressStatus::Failed),
                    Some(message.clone()),
                ));
                records.push(record(
                    step,
                    StepRunStatus::Failed,
                    Some(message),
                    OrderedMap::new(),
                ));
                continue;
            }

            match self.skip_if_matched(plan, step) {
                Ok(true) => {
                    state.steps.insert(
                        step.id.clone(),
                        StepRuntimeState {
                            status: StepRuntimeStatus::Skipped,
                            outputs: OrderedMap::new(),
                        },
                    );
                    progress_callback(progress_event(
                        step,
                        total_steps,
                        plan,
                        ProgressPhase::Finished,
                        Some(ProgressStatus::Skipped),
                        Some("skip_if matched".to_string()),
                    ));
                    records.push(record(
                        step,
                        StepRunStatus::Skipped,
                        Some("skip_if matched".to_string()),
                        OrderedMap::new(),
                    ));
                    continue;
                }
                Ok(false) => {}
                Err(failure) => {
                    let device_fail_stop = failure
                        .failure_kind
                        .is_some_and(StepFailureKind::requires_device_fail_stop);
                    let message = failure.message.clone();
                    state.steps.insert(
                        step.id.clone(),
                        StepRuntimeState {
                            status: StepRuntimeStatus::Failed,
                            outputs: OrderedMap::new(),
                        },
                    );
                    progress_callback(progress_event(
                        step,
                        total_steps,
                        plan,
                        ProgressPhase::Finished,
                        Some(ProgressStatus::Failed),
                        Some(message.clone()),
                    ));
                    records.push(record_with_failure(
                        step,
                        StepRunStatus::Failed,
                        Some(message),
                        OrderedMap::new(),
                        failure.failure_kind,
                        failure.cleanup,
                    ));
                    if device_fail_stop {
                        break;
                    }
                    if self.root_preflight_failure.is_some() {
                        aborted = true;
                    }
                    continue;
                }
            }

            progress_callback(progress_event(
                step,
                total_steps,
                plan,
                ProgressPhase::Executing,
                None,
                None,
            ));
            operation_observer(OperationLifecycle::Started {
                step_id: step.id.clone(),
            });
            let run_result = self.run_step(plan, &mut state, step);
            operation_observer(OperationLifecycle::Finished {
                step_id: step.id.clone(),
            });
            let (status, message, outputs, runtime_status, failure_kind, cleanup, device_fail_stop) =
                match run_result {
                    Ok(outputs) => {
                        progress_callback(progress_event(
                            step,
                            total_steps,
                            plan,
                            ProgressPhase::Verifying,
                            None,
                            None,
                        ));
                        let failed_verify = step
                            .verify
                            .iter()
                            .filter_map(|condition| {
                                match self.evaluate_condition(plan, condition) {
                                    Ok(true) => None,
                                    Ok(false) => Some(Ok(condition.type_name.clone())),
                                    Err(error) => Some(Err(error)),
                                }
                            })
                            .collect::<Result<Vec<_>, _>>();
                        match failed_verify {
                            Ok(failed_verify) if failed_verify.is_empty() => (
                                StepRunStatus::Executed,
                                None,
                                outputs.clone(),
                                StepRuntimeStatus::Succeeded,
                                None,
                                None,
                                false,
                            ),
                            Ok(failed_verify) => (
                                StepRunStatus::Failed,
                                Some(format!("verify failed: {}", failed_verify.join(", "))),
                                OrderedMap::new(),
                                StepRuntimeStatus::Failed,
                                None,
                                None,
                                false,
                            ),
                            Err(failure) => (
                                StepRunStatus::Failed,
                                Some(failure.message),
                                if failure
                                    .failure_kind
                                    .is_some_and(StepFailureKind::requires_device_fail_stop)
                                {
                                    outputs.clone()
                                } else {
                                    OrderedMap::new()
                                },
                                StepRuntimeStatus::Failed,
                                failure.failure_kind,
                                failure.cleanup,
                                failure
                                    .failure_kind
                                    .is_some_and(StepFailureKind::requires_device_fail_stop),
                            ),
                        }
                    }
                    Err(failure) => {
                        let device_fail_stop = failure
                            .failure_kind
                            .is_some_and(StepFailureKind::requires_device_fail_stop);
                        (
                            StepRunStatus::Failed,
                            Some(failure.message),
                            failure.outputs,
                            StepRuntimeStatus::Failed,
                            failure.failure_kind,
                            failure.cleanup,
                            device_fail_stop,
                        )
                    }
                };

            state.steps.insert(
                step.id.clone(),
                StepRuntimeState {
                    status: runtime_status,
                    outputs: outputs.clone(),
                },
            );
            let progress_status = match status {
                StepRunStatus::Executed => ProgressStatus::Succeeded,
                StepRunStatus::Skipped => ProgressStatus::Skipped,
                StepRunStatus::Blocked => ProgressStatus::Blocked,
                StepRunStatus::Failed => ProgressStatus::Failed,
                StepRunStatus::Cancelled => ProgressStatus::Cancelled,
            };
            progress_callback(progress_event(
                step,
                total_steps,
                plan,
                ProgressPhase::Finished,
                Some(progress_status),
                message.clone(),
            ));
            records.push(record_with_failure(
                step,
                status,
                message,
                outputs,
                failure_kind,
                cleanup,
            ));
            if device_fail_stop {
                break;
            }
            if self.root_preflight_failure.is_some() {
                aborted = true;
            }
        }

        let success = !records.iter().any(|record| {
            matches!(
                record.status,
                StepRunStatus::Failed | StepRunStatus::Blocked | StepRunStatus::Cancelled
            )
        });
        ExecutionRunResult {
            success,
            cancelled,
            total_steps,
            steps: records,
            resolved_releases: plan
                .artifacts
                .iter()
                .filter_map(|artifact| {
                    state
                        .artifacts
                        .get(&artifact.id)
                        .and_then(|artifact| artifact.resolved_release.clone())
                })
                .collect(),
            resolved_artifacts: plan
                .artifacts
                .iter()
                .filter_map(|artifact| {
                    state
                        .artifacts
                        .get(&artifact.id)
                        .and_then(|runtime| runtime.resolved_artifact.clone())
                })
                .collect(),
        }
    }

    fn skip_if_matched(
        &mut self,
        plan: &ExecutionPlan,
        step: &ExecutionStep,
    ) -> Result<bool, StepFailure> {
        step.skip_if.iter().try_fold(false, |matched, condition| {
            if matched {
                Ok(true)
            } else {
                self.evaluate_condition(plan, condition)
            }
        })
    }

    fn ensure_root_preflight(&mut self) -> Result<(), StepFailure> {
        if self.adapters.device.owns_per_command_root_authority() {
            return Ok(());
        }
        match &self.root_preflight {
            RootPreflightState::Granted => return Ok(()),
            RootPreflightState::Failed(message) => {
                return Err(StepFailure::new(message.clone()));
            }
            RootPreflightState::NotRun => {}
        }
        match self.adapters.device.revalidate_root() {
            Ok(()) => {
                self.root_preflight = RootPreflightState::Granted;
                Ok(())
            }
            Err(error) => {
                let failure: StepFailure = error.into();
                self.root_preflight = RootPreflightState::Failed(failure.message.clone());
                self.root_preflight_failure = Some(failure.message.clone());
                Err(failure)
            }
        }
    }

    fn run_step(
        &mut self,
        plan: &ExecutionPlan,
        state: &mut ExecutionState,
        step: &ExecutionStep,
    ) -> Result<OrderedMap<RuntimeValue>, StepFailure> {
        let resolved_params = resolve_step_params(state, &step.params)?;
        match step.type_name.as_str() {
            "wait" => self.execute_wait(&resolved_params),
            "grant_permissions" => self.execute_grant_permissions(plan, step),
            "download_remote_file" => self.execute_download_remote_file(step, &resolved_params),
            "resolve_artifacts" => self.execute_resolve_artifacts(plan, state, &resolved_params),
            "extract_artifacts" => self.execute_extract_artifacts(state, step, &resolved_params),
            "extract_archive" => self.execute_extract_archive(step, &resolved_params),
            "copy_files" => self.execute_copy_files(plan, state, step, &resolved_params),
            "install_apk" => self.execute_install_apk(plan, state, step, &resolved_params),
            "launch_app" => self.execute_launch_app(plan, step),
            "force_stop_app" => self.execute_force_stop_app(plan, step),
            other => Err(StepFailure::new(format!(
                "Unsupported executor step type: {other}"
            ))),
        }
    }

    fn execute_wait(
        &mut self,
        resolved_params: &OrderedMap<Value>,
    ) -> Result<OrderedMap<RuntimeValue>, StepFailure> {
        let raw_duration = resolved_params.get("duration_ms").unwrap_or(&Value::Null);
        let duration = raw_duration.as_i64().filter(|duration| *duration > 0);
        if raw_duration.is_boolean() || duration.is_none() {
            return Err(StepFailure::new(format!(
                "wait step requires a positive integer duration_ms: {}",
                stable_repr(raw_duration)
            )));
        }
        self.adapters.sleep(duration.unwrap() as f64 / 1000.0);
        Ok(OrderedMap::new())
    }

    fn execute_grant_permissions(
        &mut self,
        plan: &ExecutionPlan,
        step: &ExecutionStep,
    ) -> Result<OrderedMap<RuntimeValue>, StepFailure> {
        let (_, permission_plan) = crate::planner::validated_plan_permission_plan(plan, step)
            .map_err(|reason| {
                StepFailure::new(format!(
                    "The reviewed permission plan is invalid: {reason}."
                ))
            })?;
        self.execute_planned_permission_actions(step, permission_plan)
    }

    fn execute_planned_permission_actions(
        &mut self,
        step: &ExecutionStep,
        permission_plan: &PermissionPlan,
    ) -> Result<OrderedMap<RuntimeValue>, StepFailure> {
        let mut action_results = Vec::with_capacity(permission_plan.actions.len());
        let mut ordinary_failure = None;
        let mut safety_failure = None;

        for action in &permission_plan.actions {
            if !matches!(
                action.applicability(),
                PermissionActionApplicability::Applicable
            ) {
                action_results.push(permission_plan_action_result(
                    step,
                    permission_plan,
                    action,
                    "not_applicable",
                    None,
                ));
                continue;
            }

            let operation = permission_operation(permission_plan.permission_set, action);
            match self.adapters.device.apply_permission_operation(operation) {
                Ok(()) => action_results.push(permission_plan_action_result(
                    step,
                    permission_plan,
                    action,
                    "executed",
                    None,
                )),
                Err(error) => {
                    action_results.push(permission_plan_action_result(
                        step,
                        permission_plan,
                        action,
                        "failed",
                        Some(error.message.clone()),
                    ));
                    if error.kind.requires_device_fail_stop() {
                        safety_failure = Some(error);
                        break;
                    }
                    if ordinary_failure.is_none() {
                        ordinary_failure = Some(error);
                    }
                }
            }
        }

        let outputs = permission_action_outputs(action_results);
        if let Some(error) = safety_failure {
            return Err(step_failure_with_outputs(error, outputs));
        }
        if permission_plan.on_failure == PermissionFailurePolicy::Fail {
            if let Some(error) = ordinary_failure {
                return Err(step_failure_with_outputs(error, outputs));
            }
        }
        Ok(outputs)
    }

    fn execute_download_remote_file(
        &mut self,
        step: &ExecutionStep,
        resolved_params: &OrderedMap<Value>,
    ) -> Result<OrderedMap<RuntimeValue>, StepFailure> {
        let url = resolved_params
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| StepFailure::new("download_remote_file requires url".to_string()))?;
        let cache = resolved_params
            .get("cache")
            .and_then(Value::as_str)
            .unwrap_or("default");
        let artifact_id = format!("dynamic.{}", step.id);
        let mut resolver = ArtifactResolver::new(self.adapters.sandbox()?);
        let request = ArtifactResolveRequest {
            artifact_id: &artifact_id,
            type_name: "remote_file",
            url,
            cache_mode: cache,
        };
        let resolved = resolver
            .resolve(request)
            .map_err(|error| StepFailure::new(error.executor_message(request)))?;
        let mut outputs = OrderedMap::new();
        outputs.insert(
            "local_path".to_string(),
            RuntimeValue {
                type_name: "file_path".to_string(),
                value: Value::String(resolved.local_path.to_string_lossy().into_owned()),
                location: Some("host".to_string()),
            },
        );
        outputs.insert(
            "filename".to_string(),
            RuntimeValue {
                type_name: "string".to_string(),
                value: Value::String(resolved.filename),
                location: None,
            },
        );
        Ok(outputs)
    }

    fn execute_resolve_artifacts(
        &mut self,
        plan: &ExecutionPlan,
        state: &mut ExecutionState,
        resolved_params: &OrderedMap<Value>,
    ) -> Result<OrderedMap<RuntimeValue>, StepFailure> {
        let artifacts_by_id = plan
            .artifacts
            .iter()
            .map(|artifact| (artifact.id.as_str(), artifact))
            .collect::<HashMap<_, _>>();
        let mut resolver = ArtifactResolver::new(self.adapters.sandbox()?);
        for artifact_id in string_list_param(resolved_params.get("artifacts")) {
            let Some(artifact) = artifacts_by_id.get(artifact_id.as_str()) else {
                return Err(StepFailure::new(format!(
                    "unknown_artifact_ref: Unknown artifact ref: 'artifacts.{artifact_id}'."
                )));
            };
            #[cfg(test)]
            let release_metadata_fixture = if matches!(
                &artifact.source,
                ExecutionArtifactSource::RemoteRelease { .. }
            ) {
                self.github_release_metadata_fixtures
                    .as_mut()
                    .map(|fixtures| fixtures.pop_front())
            } else {
                None
            };
            let result: Result<_, StepFailure> = (|| {
                let materialized_source = match &artifact.source {
                    ExecutionArtifactSource::RemoteFile { url } => {
                        MaterializedArtifactSource::RemoteFile { url: url.clone() }
                    }
                    ExecutionArtifactSource::DirectUrl { url, sha256 } => {
                        MaterializedArtifactSource::DirectUrl {
                            url: url.clone(),
                            sha256: sha256.clone(),
                        }
                    }
                    ExecutionArtifactSource::LocalInput { input_id } => {
                        let path = crate::planner::validated_local_input_path(plan, input_id)
                            .map_err(|message| StepFailure::new(message.to_string()))?;
                        MaterializedArtifactSource::LocalInput {
                            path: PathBuf::from(path),
                        }
                    }
                    ExecutionArtifactSource::RemoteRelease {
                        provider,
                        service_origin,
                        repository,
                        include_prereleases,
                        asset_pattern,
                        invert_asset_pattern,
                    } => {
                        let provenance = artifact
                            .app_provenance
                            .as_ref()
                            .filter(|provenance| {
                                crate::authored_models::is_valid_identifier(&provenance.app_id)
                                    && crate::authored_models::is_valid_identifier(
                                        &provenance.artifact_id,
                                    )
                                    && matches!(provenance.kind.as_str(), "apk" | "file")
                                    && plan.apps.iter().filter(|app| app.id == provenance.app_id).count()
                                        == 1
                            })
                            .ok_or_else(|| {
                                StepFailure::new(
                                    "app_artifact_provenance_invalid: Release artifact provenance is missing or inconsistent.".to_string(),
                                )
                            })?;
                        crate::remote_release_resolver::validate_remote_release_policy(
                            provider,
                            service_origin,
                            repository,
                            &provenance.kind,
                            asset_pattern.as_deref(),
                            *invert_asset_pattern,
                        )
                        .map_err(StepFailure::new)?;
                        #[cfg(test)]
                        let release = match release_metadata_fixture.as_ref() {
                            Some(Some(fixture)) => {
                                crate::remote_release_resolver::resolve_remote_latest_from_fixture(
                                    provider,
                                    service_origin,
                                    repository,
                                    &provenance.kind,
                                    crate::remote_release_resolver::RemoteReleaseOptions {
                                        include_prereleases: *include_prereleases,
                                        asset_pattern: asset_pattern.as_deref(),
                                        invert_asset_pattern: *invert_asset_pattern,
                                    },
                                    fixture,
                                )
                            }
                            .map_err(StepFailure::new)?,
                            Some(None) => {
                                return Err(StepFailure::new(
                                    "remote_release_fixture_missing: No release metadata fixture remains for this run".to_string(),
                                ));
                            }
                            None => {
                                let transport = resolver
                                    .release_metadata_transport()
                                    .map_err(|_| StepFailure::new(
                                        "remote_release_client_failed: Network access could not be initialized".to_string(),
                                    ))?;
                                resolve_remote_latest(
                                    transport,
                                    provider,
                                    service_origin,
                                    repository,
                                    &provenance.kind,
                                    RemoteReleaseOptions {
                                        include_prereleases: *include_prereleases,
                                        asset_pattern: asset_pattern.as_deref(),
                                        invert_asset_pattern: *invert_asset_pattern,
                                    },
                                )
                                .map_err(StepFailure::new)?
                            }
                        };
                        #[cfg(not(test))]
                        let release = {
                            let transport = resolver
                                .release_metadata_transport()
                                .map_err(|_| StepFailure::new(
                                    "remote_release_client_failed: Network access could not be initialized".to_string(),
                                ))?;
                            resolve_remote_latest(
                                transport,
                                provider,
                                service_origin,
                                repository,
                                &provenance.kind,
                                RemoteReleaseOptions {
                                    include_prereleases: *include_prereleases,
                                    asset_pattern: asset_pattern.as_deref(),
                                    invert_asset_pattern: *invert_asset_pattern,
                                },
                            )
                            .map_err(StepFailure::new)?
                        };
                        MaterializedArtifactSource::RemoteRelease {
                            url: release.download_url.clone(),
                            provider: provider.clone(),
                            release,
                        }
                    }
                };
                let reported_provenance = if matches!(
                    &artifact.source,
                    ExecutionArtifactSource::DirectUrl { .. }
                        | ExecutionArtifactSource::LocalInput { .. }
                ) {
                    Some(
                        artifact
                            .app_provenance
                            .as_ref()
                            .filter(|provenance| {
                                matches!(provenance.kind.as_str(), "apk" | "file")
                                    && crate::authored_models::is_valid_identifier(
                                        &provenance.app_id,
                                    )
                                    && crate::authored_models::is_valid_identifier(
                                        &provenance.artifact_id,
                                    )
                                    && plan.apps.iter().filter(|app| app.id == provenance.app_id).count()
                                        == 1
                            })
                            .ok_or_else(|| {
                                StepFailure::new(
                                    "app_artifact_provenance_invalid: App Artifact source is missing consistent App Definition provenance.".to_string(),
                                )
                            })?,
                    )
                } else {
                    None
                };
                let request = ArtifactResolveRequest {
                    artifact_id: &artifact.id,
                    type_name: &artifact.type_name,
                    url: materialized_source.url(),
                    cache_mode: &artifact.cache,
                };
                let resolved = match &materialized_source {
                    MaterializedArtifactSource::DirectUrl { sha256, .. } => {
                        resolver.resolve_direct_url(request, sha256.as_deref())
                    }
                    MaterializedArtifactSource::LocalInput { path } => {
                        resolver.resolve_local_input(request, path)
                    }
                    MaterializedArtifactSource::RemoteRelease { .. } => {
                        resolver.resolve_app_release(request)
                    }
                    MaterializedArtifactSource::RemoteFile { .. } => resolver.resolve(request),
                }
                .map_err(|error| StepFailure::new(error.executor_message(request)))?;
                let resolved_artifact = if let Some(provenance) = reported_provenance {
                    let calculated_sha256 = resolved
                        .calculated_sha256
                        .clone()
                        .ok_or_else(|| {
                            StepFailure::new(
                                "artifact_sha256_unavailable: App Artifact materialization did not produce a calculated SHA-256.".to_string(),
                            )
                        })?;
                    Some(ExecutionResolvedArtifact {
                        recipe_artifact_id: artifact.id.clone(),
                        app_id: provenance.app_id.clone(),
                        app_artifact_id: provenance.artifact_id.clone(),
                        filename: resolved.filename.clone(),
                        calculated_sha256,
                        cache_hit: resolved.cache_hit,
                        redacted_final_url: resolved.redacted_final_url.clone(),
                    })
                } else {
                    None
                };
                let resolved_release = match &materialized_source {
                    MaterializedArtifactSource::RemoteRelease {
                        provider, release, ..
                    } => Some(
                        app_release_details(
                            artifact.app_provenance.as_ref(),
                            &artifact.id,
                            provider,
                            release,
                            &resolved,
                        )
                        .ok_or_else(|| {
                            StepFailure::new(
                                "artifact_sha256_unavailable: Release materialization did not produce verifiable bytes."
                                    .to_string(),
                            )
                        })?,
                    ),
                    _ => None,
                };
                Ok((
                    materialized_source.url().to_string(),
                    resolved,
                    resolved_artifact,
                    resolved_release,
                ))
            })();
            let artifact_state = state
                .artifacts
                .get_mut(&artifact.id)
                .expect("artifact runtime state should be initialized from plan");
            artifact_state.resolved_release = None;
            match result {
                Ok((resolved_url, resolved, resolved_artifact, resolved_release)) => {
                    artifact_state.status = ArtifactRuntimeStatus::Resolved;
                    artifact_state.local_path =
                        Some(resolved.local_path.to_string_lossy().into_owned());
                    artifact_state.resolved_url = if matches!(
                        &artifact.source,
                        ExecutionArtifactSource::DirectUrl { .. }
                            | ExecutionArtifactSource::LocalInput { .. }
                            | ExecutionArtifactSource::RemoteRelease { .. }
                    ) {
                        None
                    } else {
                        Some(resolved_url)
                    };
                    artifact_state.resolved_release = resolved_release;
                    artifact_state.filename = Some(resolved.filename);
                    artifact_state.cache_hit = resolved.cache_hit;
                    artifact_state.resolved_artifact = resolved_artifact;
                    artifact_state.verified_path_guard = resolved.verified_path_guard;
                    artifact_state.error = None;
                }
                Err(failure) => {
                    let message = failure.message.clone();
                    artifact_state.status = ArtifactRuntimeStatus::Failed;
                    artifact_state.error = Some(message);
                    return Err(failure);
                }
            }
        }
        Ok(OrderedMap::new())
    }

    fn execute_extract_artifacts(
        &mut self,
        state: &ExecutionState,
        step: &ExecutionStep,
        resolved_params: &OrderedMap<Value>,
    ) -> Result<OrderedMap<RuntimeValue>, StepFailure> {
        let extract_on = resolved_params
            .get("extract_on")
            .and_then(Value::as_str)
            .unwrap_or("host");
        if !matches!(extract_on, "host" | "device") {
            return Err(StepFailure::new(format!(
                "extract_artifacts extract_on must be 'host' or 'device', got {extract_on:?}"
            )));
        }
        let sandbox = self.adapters.sandbox()?.clone();
        let extract_root = sandbox
            .runtime_root
            .join("extract")
            .join(sanitize_step_id(&step.id));
        let mut output_paths = Vec::new();
        let device_base = format!("/data/local/tmp/emuchef/{}", sanitize_step_id(&step.id));
        for artifact_id in string_list_param(resolved_params.get("artifacts")) {
            let Some(artifact_state) = state.artifacts.get(&artifact_id) else {
                return Err(StepFailure::new(format!(
                    "unknown_artifact_ref: Unknown artifact ref: 'artifacts.{artifact_id}'."
                )));
            };
            if artifact_state.status != ArtifactRuntimeStatus::Resolved {
                return Err(StepFailure::new(format!(
                    "artifact_not_resolved: Artifact is not resolved: 'artifacts.{artifact_id}.local_path'."
                )));
            }
            let Some(local_path) = &artifact_state.local_path else {
                return Err(StepFailure::new(format!(
                    "artifact_not_resolved: Artifact is not resolved: 'artifacts.{artifact_id}.local_path'."
                )));
            };
            let archive_path = PathBuf::from(local_path);
            sandbox.ensure_read_allowed(&archive_path)?;
            let artifact_dir =
                extract_root.join(artifact_id.rsplit('/').next().unwrap_or(&artifact_id));
            let members = sandbox.extract_zip_to_directory(&archive_path, &artifact_dir)?;
            if extract_on == "host" {
                output_paths.extend(
                    members
                        .into_iter()
                        .map(|member| json!(member.to_string_lossy().to_string())),
                );
            } else {
                let device_dest = join_device_path(
                    &device_base,
                    artifact_id.rsplit('/').next().unwrap_or(&artifact_id),
                );
                self.adapters.device.mkdir_p(&device_dest)?;
                for member in members {
                    let name = member.file_name().ok_or_else(|| {
                        StepFailure::new(format!(
                            "extracted path has no basename: {}",
                            member.display()
                        ))
                    })?;
                    let target = join_device_path(&device_dest, &name.to_string_lossy());
                    self.adapters.device.push(&member, &target, false)?;
                }
                output_paths.push(json!(device_dest));
            }
        }
        let mut outputs = OrderedMap::new();
        outputs.insert(
            "extracted_paths".to_string(),
            RuntimeValue {
                type_name: "path_list".to_string(),
                value: Value::Array(output_paths),
                location: Some(extract_on.to_string()),
            },
        );
        Ok(outputs)
    }

    fn execute_extract_archive(
        &mut self,
        step: &ExecutionStep,
        resolved_params: &OrderedMap<Value>,
    ) -> Result<OrderedMap<RuntimeValue>, StepFailure> {
        let extract_on = resolved_params
            .get("extract_on")
            .and_then(Value::as_str)
            .unwrap_or("host");
        if !matches!(extract_on, "host" | "device") {
            return Err(StepFailure::new(format!(
                "extract_archive extract_on must be 'host' or 'device', got {extract_on:?}"
            )));
        }
        let archive = runtime_value_param(resolved_params, "archive")?;
        if archive.location.as_deref() != Some("host") {
            return Err(StepFailure::new(
                "Rust host-side extraction requires a host-side archive path.".to_string(),
            ));
        }
        let Some(archive_path) = archive.value.as_str() else {
            return Err(StepFailure::new(
                "extract_archive archive runtime value must contain a string path".to_string(),
            ));
        };
        let archive_path = PathBuf::from(archive_path);
        let sandbox = self.adapters.sandbox()?.clone();
        sandbox.ensure_read_allowed(&archive_path)?;
        let extract_root = sandbox
            .runtime_root
            .join("extract")
            .join(sanitize_step_id(&step.id));
        let members = sandbox.extract_zip_to_directory(&archive_path, &extract_root)?;
        if extract_on == "device" {
            let operation = (|| {
                let dest = resolved_params
                    .get("dest")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        StepFailure::new(
                            "extract_archive targeting a device requires a string dest".to_string(),
                        )
                    })?;
                self.adapters.device.mkdir_p(dest)?;
                for member in &members {
                    let name = member.file_name().ok_or_else(|| {
                        StepFailure::new(format!(
                            "extracted path has no basename: {}",
                            member.display()
                        ))
                    })?;
                    let target = join_device_path(dest, &name.to_string_lossy());
                    self.adapters.device.push(member, &target, false)?;
                }
                let mut outputs = OrderedMap::new();
                outputs.insert(
                    "extracted_path".to_string(),
                    RuntimeValue {
                        type_name: "directory_path".to_string(),
                        value: json!(dest),
                        location: Some("device".to_string()),
                    },
                );
                Ok(outputs)
            })();
            // Device-targeted extraction never exposes host staging as an output,
            // so callers cannot opt out of removing it.
            let cleanup = remove_host_staging(&extract_root);
            return combine_operation_and_cleanup(operation, cleanup);
        }
        let (type_name, value) = if members.len() == 1 {
            let member = &members[0];
            let type_name = if member.is_dir() {
                "directory_path"
            } else {
                "file_path"
            };
            (type_name, member.to_string_lossy().to_string())
        } else {
            ("directory_path", extract_root.to_string_lossy().to_string())
        };
        let mut outputs = OrderedMap::new();
        outputs.insert(
            "extracted_path".to_string(),
            RuntimeValue {
                type_name: type_name.to_string(),
                value: json!(value),
                location: Some("host".to_string()),
            },
        );
        Ok(outputs)
    }

    #[allow(clippy::too_many_arguments)]
    fn reviewed_copy_commit_request(
        &mut self,
        plan: &ExecutionPlan,
        state: &ExecutionState,
        step: &ExecutionStep,
        source_path: &Path,
        sandbox: &SandboxRoots,
        destination: (&str, CopyCommitDestinationKind),
        operation: CopyCommitOperation,
    ) -> Result<CopyCommitRequest, StepFailure> {
        let (destination_identity, destination_kind) = destination;
        let mut snapshots = plan
            .copy_commit_snapshots
            .iter()
            .filter(|snapshot| snapshot.step_id == step.id);
        let Some(snapshot) = snapshots.next() else {
            return Err(StepFailure::new(
                "reviewed copy snapshot is missing; prepare a fresh review before execution"
                    .to_string(),
            ));
        };
        if snapshots.next().is_some() {
            return Err(StepFailure::new(
                "reviewed copy snapshot is duplicated".to_string(),
            ));
        }
        let current_destination_manifest = copy_commit::current_copy_destination_manifest(
            &mut self.adapters.device,
            snapshot,
            source_path,
            sandbox,
        )
        .map_err(StepFailure::new)?;
        let simulation = self.adapters.device.uses_fake_copy_commit_adapter()
            && (snapshot.destination_binding.is_some()
                || destination_kind == CopyCommitDestinationKind::SetupLocation);
        let current_destination_manifest =
            copy_commit::reviewed_destination_manifest_for_execution(
                plan,
                state,
                snapshot,
                current_destination_manifest,
                simulation,
            )
            .map_err(StepFailure::new)?;
        let request = if simulation {
            snapshot.simulation_request_for_execution(
                &step.id,
                source_path,
                &sandbox.fake_device_root,
                destination_identity,
                destination_kind,
                operation,
                current_destination_manifest,
            )
        } else {
            snapshot.request_for_execution_with_destination(
                &step.id,
                source_path,
                &sandbox.fake_device_root,
                destination_identity,
                destination_kind,
                operation,
                current_destination_manifest,
            )
        };
        let mut request = request.map_err(|error| StepFailure::new(error.to_string()))?;
        if destination_kind == CopyCommitDestinationKind::SetupLocation {
            request.setup_location_lease = self.setup_location_lease.clone();
        }
        Ok(request)
    }

    fn execute_copy_files(
        &mut self,
        plan: &ExecutionPlan,
        state: &ExecutionState,
        step: &ExecutionStep,
        resolved_params: &OrderedMap<Value>,
    ) -> Result<OrderedMap<RuntimeValue>, StepFailure> {
        if is_retroarch_config_write_step(step) {
            return self.execute_retroarch_config_write(plan, step, resolved_params);
        }
        let source = runtime_value_param(resolved_params, "source")?;
        let setup_destination = runtime_value_param(resolved_params, "dest")
            .ok()
            .filter(|runtime| runtime.type_name == "setup_location_ref");
        let dest = if let Some(runtime) = &setup_destination {
            runtime.value.as_str().ok_or_else(|| {
                StepFailure::new("copy_files Setup Location reference must be an ID".to_string())
            })?
        } else {
            resolved_params
                .get("dest")
                .and_then(Value::as_str)
                .ok_or_else(|| StepFailure::new("copy_files dest must be a string".to_string()))?
        };
        if device_destination_escapes_root(dest) {
            return Err(StepFailure::new(
                "copy_files destination escapes the device filesystem root".to_string(),
            ));
        }
        let copy_policy = resolved_params
            .get("copy_policy")
            .and_then(Value::as_str)
            .unwrap_or("merge");
        let dest_kind = resolved_params.get("dest_kind").and_then(Value::as_str);
        if dest_kind.is_some_and(|kind| !matches!(kind, "file" | "directory")) {
            return Err(StepFailure::new(
                "copy_files dest_kind must be file or directory".to_string(),
            ));
        }
        if !matches!(copy_policy, "merge" | "replace" | "sync") {
            return Err(StepFailure::new(format!(
                "copy_files copy_policy must be merge, replace, or sync, got {copy_policy:?}"
            )));
        }
        if source.type_name == "path_list" && copy_policy == "sync" {
            return Err(StepFailure::new(
                "copy_files unsupported: sync path_list has no single reviewed source boundary"
                    .to_string(),
            ));
        }
        let sandbox = self.adapters.sandbox()?.clone();
        let app_private_dest = root_requirements::is_app_private_path(dest);
        let destination_kind =
            copy_commit_destination_kind(step, resolved_params).map_err(StepFailure::new)?;
        let selected_directory = destination_kind.is_some();
        if source.type_name == "directory_path"
            && matches!(copy_policy, "replace" | "sync")
            && !selected_directory
        {
            return Err(StepFailure::new(
                "copy_files unsupported: destructive directory operations require a reviewed App Target destination"
                    .to_string(),
            ));
        }
        if source.type_name == "path_list" && copy_policy == "replace" {
            return Err(StepFailure::new(
                "copy_files unsupported: replacing a path list would delete the selected destination tree"
                    .to_string(),
            ));
        }
        let app_private_source = source
            .location
            .as_deref()
            .is_some_and(|location| location == "device")
            && root_requirements::is_app_private_path(&value_to_string(&source.value));
        if app_private_dest || app_private_source {
            self.ensure_root_preflight()?;
        }
        if app_private_dest
            && !(plan.runtime_capabilities.root_shell
                && (plan.runtime_capabilities.app_data_write
                    || config_write_scope_authorizes_destination(plan, step, dest)))
        {
            return Err(StepFailure::new(format!(
                "app_data_write_unavailable: Destination {dest:?} requires both app_data_write and root_shell runtime capabilities."
            )));
        }
        let file_copy_effect_destination =
            generic_file_copy_effect_destination(plan, &source, dest, copy_policy, dest_kind);
        if let Some(effect_destination) = &file_copy_effect_destination {
            if !self.adapters.device.path_is_dir(dest)? {
                return Err(StepFailure::new(
                    "generic RetroArch files-directory copy requires an existing directory"
                        .to_string(),
                ));
            }
            if self.adapters.device.copy_commit_path_is_symlink(dest)?
                || self
                    .adapters
                    .device
                    .copy_commit_path_is_symlink(effect_destination)?
            {
                return Err(StepFailure::new(
                    "generic RetroArch files-directory copy rejects symbolic-link paths"
                        .to_string(),
                ));
            }
            if self.adapters.device.path_is_dir(effect_destination)? {
                return Err(StepFailure::new(
                    "generic RetroArch single-file copy destination is a directory".to_string(),
                ));
            }
            validate_generic_device_writer_destination(plan, &step.id, effect_destination)
                .map_err(StepFailure::new)?;
        }
        let dest = file_copy_effect_destination.as_deref().unwrap_or(dest);

        if dest_kind == Some("file") {
            if source.type_name != "file_path" || copy_policy == "sync" {
                return Err(StepFailure::new(
                    "copy_files exact file target requires a single file and non-sync policy"
                        .to_string(),
                ));
            }
            if self.adapters.device.path_is_dir(dest)?
                || (self.adapters.device.uses_fake_device_filesystem()
                    && sandbox.fake_device_path(dest)?.is_dir())
            {
                return Err(StepFailure::new(
                    "copy_files exact file target is an existing directory".to_string(),
                ));
            }
        } else if dest_kind == Some("directory") && source.type_name == "file_path" {
            self.adapters.device.mkdir_p(dest)?;
        }
        let (copied_paths, copy_commit_report) = if self
            .adapters
            .device
            .uses_fake_copy_commit_adapter()
            && selected_directory
            && source.location.as_deref() == Some("host")
            && source.type_name == "directory_path"
        {
            let source_path = source_path_from_value(&source)?;
            sandbox.ensure_read_allowed(&source_path)?;
            let operation = CopyCommitOperation::from_legacy_directory_policy(copy_policy)
                .map_err(|error| StepFailure::new(error.to_string()))?;
            let request = self.reviewed_copy_commit_request(
                plan,
                state,
                step,
                &source_path,
                &sandbox,
                (
                    dest,
                    destination_kind.expect("selected directory has a destination kind"),
                ),
                operation,
            )?;
            let mut adapter = FakeFilesystemCopyCommitAdapter;
            let report = adapter.commit(&request).map_err(StepFailure::from)?;
            if !report.succeeded {
                return Err(copy_commit_report_failure(report));
            }
            let report =
                copy_commit::validate_ordered_copy_commit_result(plan, &step.id, &request, report)?;
            let copied: Vec<String> = request
                .source_manifest
                .iter()
                .filter(|entry| !entry.relative_path.contains('/'))
                .map(|entry| join_device_path(dest, &entry.relative_path))
                .collect();
            (copied, Some(report))
        } else if selected_directory
            && !self.adapters.device.uses_fake_copy_commit_adapter()
            && source.location.as_deref() == Some("host")
            && source.type_name == "directory_path"
        {
            let source_path = source_path_from_value(&source)?;
            sandbox.ensure_read_allowed(&source_path)?;
            let operation = CopyCommitOperation::from_legacy_directory_policy(copy_policy)
                .map_err(|error| StepFailure::new(error.to_string()))?;
            let request = self.reviewed_copy_commit_request(
                plan,
                state,
                step,
                &source_path,
                &sandbox,
                (
                    dest,
                    destination_kind.expect("selected directory has a destination kind"),
                ),
                operation,
            )?;
            let mut adapter = AndroidCopyCommitAdapter::new(&mut self.adapters.device);
            let report = adapter.commit(&request).map_err(StepFailure::from)?;
            if !report.succeeded {
                return Err(copy_commit_report_failure(report));
            }
            let report =
                copy_commit::validate_ordered_copy_commit_result(plan, &step.id, &request, report)?;
            let copied: Vec<String> = request
                .source_manifest
                .iter()
                .filter(|entry| !entry.relative_path.contains('/'))
                .map(|entry| join_device_path(dest, &entry.relative_path))
                .collect();
            (copied, Some(report))
        } else if self.adapters.device.uses_fake_device_filesystem()
            && source.location.as_deref() == Some("host")
            && !app_private_dest
        {
            (
                sandbox.copy_host_source_to_fake_device(&source, dest, copy_policy, dest_kind)?,
                None,
            )
        } else if source.location.as_deref() == Some("device") {
            (
                copy_device_source(&mut self.adapters.device, &source, dest, copy_policy)?,
                None,
            )
        } else if app_private_dest {
            (
                copy_host_source_to_app_private(
                    &mut self.adapters.device,
                    &sandbox,
                    step,
                    &source,
                    dest,
                    copy_policy,
                )?,
                None,
            )
        } else {
            (
                copy_host_source(
                    &mut self.adapters.device,
                    &sandbox,
                    &source,
                    dest,
                    copy_policy,
                )?,
                None,
            )
        };
        let mut outputs = OrderedMap::new();
        outputs.insert(
            "copied_paths".to_string(),
            RuntimeValue {
                type_name: "path_list".to_string(),
                value: Value::Array(copied_paths.into_iter().map(Value::String).collect()),
                location: Some("device".to_string()),
            },
        );
        if let Some(report) = copy_commit_report {
            let value = serde_json::to_value(report).map_err(|error| {
                StepFailure::new(format!(
                    "copy commit report could not be serialized: {error}"
                ))
            })?;
            outputs.insert(
                "copy_commit_report".to_string(),
                RuntimeValue {
                    type_name: "copy_commit_report".to_string(),
                    value,
                    location: Some("device".to_string()),
                },
            );
        }
        Ok(outputs)
    }

    /// Stop the reviewed RetroArch package once for the bound Android user.
    fn quiesce_retroarch_config_target(
        device: &mut D,
        artifact: &mut Value,
    ) -> Result<(String, u32), StepFailure> {
        let package_id = artifact["targetIdentity"]["packageId"]
            .as_str()
            .filter(|package_id| !package_id.trim().is_empty())
            .map(str::to_owned);
        let user_id = artifact["targetIdentity"]["androidUserId"]
            .as_u64()
            .and_then(|value| u32::try_from(value).ok());
        let (Some(package_id), Some(user_id)) = (package_id, user_id) else {
            artifact["retroArchStopStatus"] = json!("manual_closure_required");
            return Err(qualification_failure(
            "The reviewed RetroArch app identity is incomplete. Close RetroArch manually and prepare a fresh review.",
            config_write_report(
                artifact,
                "review_target_invalid",
                "device",
                false,
                false,
                "not_started",
                &[],
            ),
        ));
        };
        if user_id != 0 {
            artifact["retroArchStopStatus"] = json!("manual_closure_required");
            return Err(qualification_failure(
            "The reviewed RetroArch configuration is not bound to Android user 0. Close RetroArch manually and prepare a fresh review.",
            config_write_report(
                artifact,
                "review_target_invalid",
                "device",
                false,
                false,
                "not_started",
                &[],
            ),
        ));
        }
        let running = device
        .app_process_running_for_user(&package_id, user_id)
        .map_err(|_| {
            artifact["retroArchStopStatus"] = json!("manual_closure_required");
            qualification_failure(
                "RetroArch process state could not be verified. Close RetroArch manually and prepare a fresh review.",
                config_write_report(
                    artifact,
                    "app_state_unverified",
                    "device",
                    false,
                    false,
                    "not_started",
                    &[],
                ),
            )
        })?;
        if !running {
            artifact["retroArchStopStatus"] = json!("already_stopped");
            return Ok((package_id, user_id));
        }
        if device
            .force_stop_app_for_user(&package_id, user_id)
            .is_err()
        {
            artifact["retroArchStopStatus"] = json!("manual_closure_required");
            return Err(qualification_failure(
            "RetroArch could not be stopped. Close RetroArch manually and prepare a fresh review.",
            config_write_report(
                artifact,
                "app_stop_failed",
                "device",
                false,
                false,
                "not_started",
                &[],
            ),
        ));
        }
        let still_running = device
        .app_process_running_for_user(&package_id, user_id)
        .map_err(|_| {
            artifact["retroArchStopStatus"] = json!("manual_closure_required");
            qualification_failure(
                "RetroArch stop could not be verified. Close RetroArch manually and prepare a fresh review.",
                config_write_report(
                    artifact,
                    "app_state_unverified",
                    "device",
                    false,
                    false,
                    "not_started",
                    &[],
                ),
            )
        })?;
        if still_running {
            artifact["retroArchStopStatus"] = json!("manual_closure_required");
            return Err(qualification_failure(
                "RetroArch is still running. Close RetroArch manually and prepare a fresh review.",
                config_write_report(
                    artifact,
                    "app_still_running",
                    "device",
                    false,
                    false,
                    "not_started",
                    &[],
                ),
            ));
        }
        artifact["retroArchStopStatus"] = json!("stopped_by_emuchef");
        Ok((package_id, user_id))
    }

    /// Apply the reviewed RetroArch config operation to its exact App Target.
    /// The helper receives frozen bytes and a bound file precondition; this
    /// method never renders or reopens the original host source.
    fn execute_retroarch_config_write(
        &mut self,
        plan: &ExecutionPlan,
        step: &ExecutionStep,
        resolved_params: &OrderedMap<Value>,
    ) -> Result<OrderedMap<RuntimeValue>, StepFailure> {
        let operation_fence = self.operation_fence.clone();
        let mut result = self.execute_retroarch_config_write_inner(plan, step, resolved_params);
        if let Some(binding) = operation_fence {
            let current = crate::operation_fence::read(&binding.path).map_err(|_| {
            StepFailure::new(
                "The durable device-operation fence could not be reconciled; later device writes remain blocked."
                    .to_string(),
            )
        })?;
            if !current.has_same_identity(&binding.record) {
                return Err(StepFailure::new(
                "The durable device-operation fence identity changed; later device writes remain blocked."
                    .to_string(),
            ));
            }
            if current.phase == crate::operation_fence::OperationFencePhase::Dispatching
                && !result
                    .as_ref()
                    .is_err_and(configuration_failure_may_have_changed_target)
            {
                let mut cleanup_warnings = Vec::new();
                record_not_dispatched_host_cleanup(
                    &binding.path,
                    &binding.record,
                    &mut cleanup_warnings,
                );
                if !cleanup_warnings.is_empty() {
                    let warning = cleanup_warnings.join(", ");
                    if let Err(failure) = &mut result {
                        failure.message.push_str(&format!(
                            " Host cleanup evidence is unresolved ({warning})."
                        ));
                    } else {
                        return Err(StepFailure::new(format!(
                            "The operation did not dispatch, and host cleanup evidence is unresolved ({warning})."
                        )));
                    }
                }
            }
        }
        result
    }

    fn execute_retroarch_config_write_inner(
        &mut self,
        plan: &ExecutionPlan,
        step: &ExecutionStep,
        resolved_params: &OrderedMap<Value>,
    ) -> Result<OrderedMap<RuntimeValue>, StepFailure> {
        let artifact_value = resolved_params.get("source").cloned().ok_or_else(|| {
            StepFailure::new("Reviewed RetroArch configuration artifact is missing.".to_string())
        })?;
        let artifact = &artifact_value;
        let mut report_artifact = artifact_value.clone();
        let bytes = retroarch_config_write_artifact_bytes(artifact).map_err(StepFailure::new)?;
        let expected_sha256 = artifact["sha256"]
            .as_str()
            .expect("validated configuration artifact has a digest")
            .to_string();
        let operation = artifact["operation"]
            .as_str()
            .filter(|operation| matches!(*operation, "create" | "replace"))
            .ok_or_else(|| {
                StepFailure::new("Reviewed configuration operation is invalid.".to_string())
            })?;
        let is_create = operation == "create";
        let backup_mode = artifact["backupMode"].as_str().unwrap_or("invalid");
        let backup_waiver_digest = artifact["backupWaiverDigest"].as_str();
        let backup_waiver_is_valid = backup_waiver_digest.is_some_and(|digest| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        });
        if (!is_create && !matches!(backup_mode, "verified" | "disabled" | "waived"))
            || (backup_mode == "waived") != backup_waiver_is_valid
            || (backup_mode != "waived" && !artifact["backupWaiverDigest"].is_null())
        {
            return Err(qualification_failure(
                "The reviewed backup mode is invalid; configuration was not written.",
                config_write_report(
                    &report_artifact,
                    "review_backup_mode_invalid",
                    "unknown",
                    false,
                    false,
                    "not_started",
                    &[],
                ),
            ));
        }
        let expected_policy = if is_create { "create_only" } else { "replace" };
        let destination = resolved_params
            .get("dest")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                StepFailure::new("Reviewed configuration target is missing.".to_string())
            })?;
        if !qualification_target_matches_plan(plan, step, artifact, destination)
            || resolved_params.get("dest_kind").and_then(Value::as_str) != Some("file")
            || resolved_params.get("copy_policy").and_then(Value::as_str) != Some(expected_policy)
        {
            return Err(qualification_failure(
                "Reviewed configuration no longer matches its app-owned operation and target.",
                config_write_report(
                    &report_artifact,
                    "review_target_stale",
                    "unknown",
                    false,
                    false,
                    "not_started",
                    &[],
                ),
            ));
        }
        let parent = device_parent(destination).ok_or_else(|| {
            StepFailure::new("Reviewed configuration target is invalid.".to_string())
        })?;
        let expected_precondition = if is_create {
            &artifact["absencePrecondition"]
        } else {
            &artifact["originalFilePrecondition"]
        };
        let expected_status = if is_create {
            "confirmed_absent"
        } else {
            "confirmed_existing"
        };
        let expected_parent_binding =
            expected_precondition["parentBinding"]
                .as_str()
                .ok_or_else(|| {
                    StepFailure::new(
                        "Reviewed configuration absence binding is missing.".to_string(),
                    )
                })?;
        let expected_authority = expected_precondition["authority"].as_str().ok_or_else(|| {
            StepFailure::new("Reviewed configuration authority is missing.".to_string())
        })?;
        let expected_name = Path::new(destination)
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                StepFailure::new("Reviewed configuration target name is invalid.".to_string())
            })?;
        if expected_precondition["status"].as_str() != Some(expected_status)
            || expected_precondition["targetPath"].as_str() != Some(destination)
            || expected_precondition["parentPath"].as_str() != Some(parent)
            || expected_precondition["entryName"].as_str() != Some(expected_name)
            || expected_name != "retroarch.cfg"
            || artifact["targetIdentity"]["appId"].as_str() != Some("retroarch")
            || artifact["targetIdentity"]["targetId"].as_str() != Some("config")
            || artifact["targetIdentity"]["androidUserId"].as_u64() != Some(0)
            || (!is_create
                && (!expected_precondition["sha256"]
                    .as_str()
                    .is_some_and(|value| {
                        value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
                    || expected_precondition["byteLength"].as_u64().is_none()))
        {
            return Err(qualification_failure(
                "Reviewed configuration target or absence precondition is stale.",
                config_write_report(
                    &report_artifact,
                    "review_precondition_invalid",
                    expected_authority,
                    false,
                    false,
                    "not_started",
                    &[],
                ),
            ));
        }

        let sandbox = self.adapters.sandbox()?.clone();
        let fake = self.adapters.device.uses_fake_copy_commit_adapter();
        if (fake && !matches!(expected_authority, "dry_run_sandbox" | "device"))
            || (!fake && expected_authority != "device")
        {
            return Err(qualification_failure(
                "Reviewed configuration authority no longer matches the selected adapter.",
                config_write_report(
                    &report_artifact,
                    "review_authority_stale",
                    expected_authority,
                    false,
                    false,
                    "not_started",
                    &[],
                ),
            ));
        }

        if fake {
            // The app's normal simulation follows a device-bound immutable
            // review. It can demonstrate the reviewed bytes in its isolated
            // sandbox, while sandbox-prepared unit plans retain their own
            // reviewed parent identity.
            let sandbox_parent_binding =
                (expected_authority == "dry_run_sandbox").then_some(expected_parent_binding);
            let outputs = execute_fake_retroarch_config_write(
                &sandbox,
                self.adapters.fake_protected_write_root_anchor.as_ref(),
                destination,
                sandbox_parent_binding,
                &bytes,
                artifact,
            )?;
            let simulated_readback = outputs
                .get("configuration_create_report")
                .map(|value| &value.value)
                .filter(|report| {
                    report["verified"] == Value::Bool(true)
                        && report["operation"].as_str() == Some(operation)
                        && report["sha256"].as_str() == Some(expected_sha256.as_str())
                        && report["byteLength"].as_u64() == Some(bytes.len() as u64)
                });
            if simulated_readback.is_some() {
                self.configuration_write_readback = Some(ConfigurationWriteReadback {
                    operation: operation.to_string(),
                    sha256: expected_sha256,
                    byte_length: bytes.len() as u64,
                });
            }
            return Ok(outputs);
        }

        let mut original_config_bytes = None;
        let mut operation_fence = self.operation_fence.clone().ok_or_else(|| {
            qualification_failure(
                "The operation-bound device fence is unavailable; configuration was not written.",
                config_write_report(
                    &report_artifact,
                    "operation_fence_unavailable",
                    expected_authority,
                    false,
                    false,
                    "not_started",
                    &[],
                ),
            )
        })?;
        let durable_record = crate::operation_fence::read(&operation_fence.path).map_err(|_| {
            qualification_failure(
                "The durable device-operation fence could not be verified; configuration was not written.",
                config_write_report(
                    &report_artifact,
                    "operation_fence_unavailable",
                    expected_authority,
                    false,
                    false,
                    "not_started",
                    &[],
                ),
            )
        })?;
        let plan_digest = crate::plan_digest::execution_plan_digest(plan).map_err(|_| {
            StepFailure::new("The reviewed plan digest is unavailable.".to_string())
        })?;
        if operation_fence.record.phase != crate::operation_fence::OperationFencePhase::Dispatching
            || operation_fence.record.plan_digest != plan_digest
            || durable_record != operation_fence.record
        {
            return Err(qualification_failure(
                "The operation-bound device fence is stale; configuration was not written.",
                config_write_report(
                    &report_artifact,
                    "operation_fence_stale",
                    expected_authority,
                    false,
                    false,
                    "not_started",
                    &[],
                ),
            ));
        }
        let reviewed_package_id = artifact["targetIdentity"]["packageId"]
            .as_str()
            .expect("validated RetroArch configuration target package")
            .to_string();
        operation_fence.record = crate::operation_fence::record_reviewed_target(
            &operation_fence.path,
            &operation_fence.record,
            crate::operation_fence::OperationFenceTarget {
                operation: operation.to_string(),
                app_id: "retroarch".to_string(),
                target_id: "config".to_string(),
                package_id: reviewed_package_id,
                android_user_id: 0,
                target_path: destination.to_string(),
                source_sha256: expected_sha256.clone(),
                original_file_precondition: expected_precondition.clone(),
                backup_mode: backup_mode.to_string(),
            },
        )
        .map_err(|_| {
            qualification_failure(
                "The reviewed configuration target could not be attached to the durable operation record; configuration was not written.",
                config_write_report(
                    &report_artifact,
                    "operation_fence_target_persistence_failed",
                    expected_authority,
                    false,
                    false,
                    "not_started",
                    &[],
                ),
            )
        })?;
        let operation_id = operation_fence.record.operation_id.clone();
        self.ensure_root_preflight()?;
        let (retroarch_package_id, android_user_id) =
            Self::quiesce_retroarch_config_target(&mut self.adapters.device, &mut report_artifact)?;
        let binding_before = self
            .adapters
            .device
            .copy_commit_path_binding(parent)
            .map_err(StepFailure::from)?;
        let symlink = self
            .adapters
            .device
            .copy_commit_path_is_symlink(destination)
            .map_err(StepFailure::from)?;
        let exists = self
            .adapters
            .device
            .path_exists(destination)
            .map_err(StepFailure::from)?;
        let binding_after = self
            .adapters
            .device
            .copy_commit_path_binding(parent)
            .map_err(StepFailure::from)?;
        if binding_before != expected_parent_binding || binding_after != binding_before {
            return Err(qualification_failure(
                "Reviewed configuration parent identity changed before creation.",
                config_write_report(
                    &report_artifact,
                    "review_parent_changed",
                    expected_authority,
                    false,
                    false,
                    "not_started",
                    &[],
                ),
            ));
        }
        if is_create && (exists || symlink) {
            return Err(qualification_failure(
                "RetroArch configuration target already exists; no bytes were replaced.",
                config_write_report(
                    &report_artifact,
                    "blocked_existing_target",
                    expected_authority,
                    false,
                    false,
                    "not_started",
                    &[],
                ),
            ));
        }
        if !is_create {
            if !exists || symlink {
                return Err(qualification_failure(
                    "RetroArch configuration replacement requires the reviewed regular file.",
                    config_write_report(
                        &report_artifact,
                        "review_precondition_changed",
                        expected_authority,
                        false,
                        false,
                        "not_started",
                        &[],
                    ),
                ));
            }
            let original_bytes = self
                .adapters
                .device
                .copy_commit_read_retroarch_config(parent, expected_parent_binding)
                .map_err(StepFailure::from)?;
            let original_sha256 = crate::runtime_configuration::sha256_hex(&original_bytes);
            if Some(original_sha256.as_str()) != expected_precondition["sha256"].as_str()
                || Some(original_bytes.len() as u64) != expected_precondition["byteLength"].as_u64()
            {
                return Err(qualification_failure(
                    "RetroArch configuration changed after review; replacement was not started.",
                    config_write_report(
                        &report_artifact,
                        "review_precondition_changed",
                        expected_authority,
                        false,
                        false,
                        "not_started",
                        &[],
                    ),
                ));
            }
            original_config_bytes = Some(original_bytes);
        }

        let durable_record = crate::operation_fence::read(&operation_fence.path).map_err(|_| {
            qualification_failure(
                "The operation-bound device fence is unreadable; configuration was not written.",
                config_write_report(
                    &report_artifact,
                    "operation_fence_unavailable",
                    expected_authority,
                    false,
                    false,
                    "not_started",
                    &[],
                ),
            )
        })?;
        let plan_digest = crate::plan_digest::execution_plan_digest(plan).map_err(|_| {
            StepFailure::new("The reviewed plan digest is unavailable.".to_string())
        })?;
        if operation_fence.record.phase != crate::operation_fence::OperationFencePhase::Dispatching
            || operation_fence.record.plan_digest != plan_digest
            || durable_record != operation_fence.record
        {
            return Err(qualification_failure(
                "The operation-bound device fence is stale; configuration was not written.",
                config_write_report(
                    &report_artifact,
                    "operation_fence_stale",
                    expected_authority,
                    false,
                    false,
                    "not_started",
                    &[],
                ),
            ));
        }

        let mut configuration_backup = None;
        let mut backup_status = if is_create {
            "not_required"
        } else if backup_mode == "disabled" {
            "disabled"
        } else if backup_mode == "waived" {
            "waived"
        } else {
            "not_started"
        };
        if !is_create && backup_mode == "verified" {
            let original_bytes = original_config_bytes
                .as_deref()
                .expect("replacement captured the reviewed original bytes");
            let app_data_root = match self.configuration_backup_root.as_deref() {
                Some(root) => root.to_path_buf(),
                None => {
                    crate::configuration_backups::app_data_root_from_cache_root(&sandbox.cache_root)
                        .map_err(|_| {
                            qualification_failure(
                "Private configuration backup storage is unavailable; no replacement was started.",
                configuration_backup_report(
                    config_write_report(&report_artifact,
                        "backup_storage_unavailable",
                        expected_authority,
                        false,
                        false,
                        "not_started",
                        &[],
                    ),
                    &operation_id,
                    "failed",
                    None,
                ),
            )
                        })?
                }
            };
            let backup_context = crate::configuration_backups::ConfigurationBackupContext {
                device_handle: &operation_fence.record.device_handle,
                runtime_generation: operation_fence.record.runtime_generation,
                attempt_sequence: operation_fence.record.attempt_sequence,
                package_id: &retroarch_package_id,
                target_path: destination,
                operation,
            };
            let backup = crate::configuration_backups::store_configuration_backup(
                &app_data_root,
                &operation_id,
                &backup_context,
                original_bytes,
            )
        .map_err(|_| {
            qualification_failure(
                "The private configuration backup could not be verified; no replacement was started.",
                configuration_backup_report(
                    config_write_report(&report_artifact,
                        "backup_failed",
                        expected_authority,
                        false,
                        false,
                        "not_started",
                        &[],
                    ),
                    &operation_id,
                    "failed",
                    None,
                ),
            )
        })?;
            if backup.sha256 != crate::runtime_configuration::sha256_hex(original_bytes)
                || backup.length != original_bytes.len() as u64
            {
                return Err(qualification_failure(
                "The private configuration backup did not match the reviewed original; no replacement was started.",
                configuration_backup_report(
                    config_write_report(&report_artifact,
                        "backup_verification_failed",
                        expected_authority,
                        false,
                        false,
                        "not_started",
                        &[],
                    ),
                    &operation_id,
                    "failed",
                    None,
                ),
            ));
            }
            let durable_backup = crate::operation_fence::OperationFenceBackup {
                path: backup.path.to_string_lossy().into_owned(),
                metadata_path: backup.metadata_path.to_string_lossy().into_owned(),
                operation: operation.to_string(),
                device_handle: operation_fence.record.device_handle.clone(),
                package_id: retroarch_package_id.clone(),
                target_path: destination.to_string(),
                captured_at_unix_ms: backup.captured_at_unix_ms,
                sha256: backup.sha256.clone(),
                length: backup.length,
            };
            operation_fence.record = crate::operation_fence::record_verified_backup(
                &operation_fence.path,
                &operation_fence.record,
                durable_backup,
            )
            .map_err(|_| {
                qualification_failure(
                    "The verified private backup could not be attached to the durable operation record; no replacement was started.",
                    configuration_backup_fence_persistence_failure_report(
                        &report_artifact,
                        expected_authority,
                        &backup,
                    ),
                )
            })?;
            backup_status = "verified";
            configuration_backup = Some(backup);
        }
        let stage_root = next_retroarch_config_write_stage_root(&operation_id);
        let helper_path = format!("{stage_root}-helper");
        let staged_source = retroarch_staged_source(&stage_root);
        let mut stage_creation_attempted = false;
        let mut stage_created = false;
        let mut helper_may_exist = false;
        let fence_binding = operation_fence.clone();
        let stage_result = (|| {
            self.adapters
                .device
                .mkdir_p("/data/local/tmp/emuchef")
                .map_err(StepFailure::from)?;
            stage_creation_attempted = true;
            self.adapters
                .device
                .copy_commit_create_directory(&stage_root)
                .map_err(StepFailure::from)?;
            stage_created = true;

            let mut source_file = tempfile::Builder::new()
                .prefix("emuchef-configuration-create-")
                .suffix(".cfg")
                .tempfile_in(&sandbox.runtime_root)
                .map_err(|_| {
                    StepFailure::new("Configuration staging file could not be created.".to_string())
                })?;
            std::io::Write::write_all(&mut source_file, &bytes)
                .and_then(|()| source_file.as_file().sync_all())
                .map_err(|_| {
                    StepFailure::new(
                        "Configuration staging bytes could not be synchronized.".to_string(),
                    )
                })?;
            self.adapters
                .device
                .push(source_file.path(), &staged_source, false)
                .map_err(StepFailure::from)?;
            helper_may_exist = true;
            self.adapters
                .device
                .copy_commit_prepare_mutation_helper(&stage_root, &helper_path)
                .map_err(StepFailure::from)?;
            Ok::<(), StepFailure>(())
        })();
        if let Err(stage_failure) = stage_result {
            let mut cleanup_warnings = cleanup_retroarch_config_write_stage(
                &mut self.adapters.device,
                &fence_binding,
                &helper_path,
                None,
                stage_creation_attempted,
                stage_created,
                helper_may_exist,
            );
            record_host_cleanup_after_staging(
                &fence_binding.path,
                &fence_binding.record,
                &mut cleanup_warnings,
            );
            let report = config_write_report(
                &report_artifact,
                "staging_failed_no_target_write",
                expected_authority,
                false,
                false,
                if cleanup_warnings.is_empty() {
                    "complete"
                } else {
                    "warning"
                },
                &cleanup_warnings,
            );
            return Err(qualification_failure(stage_failure.message, report));
        }

        let mut before_helper_dispatch = || {
            crate::operation_fence::advance(
                &fence_binding.path,
                &fence_binding.record,
                crate::operation_fence::OperationFencePhase::Dispatching,
                crate::operation_fence::OperationFencePhase::CommitPending,
            )
            .map(|_| ())
            .map_err(|_| {
                "The durable operation fence could not advance before helper dispatch.".to_string()
            })
        };
        let after_remote_quiescent = fence_binding.clone();
        let mut after_remote_quiescent = move |remote_outcome| {
            let outcome = match remote_outcome {
                CopyCommitRemoteOutcome::VerifiedWrite => {
                    crate::operation_fence::OperationFenceOutcome::VerifiedWrite
                }
                CopyCommitRemoteOutcome::AbortedBeforeWrite => {
                    crate::operation_fence::OperationFenceOutcome::AbortedBeforeWrite
                }
                CopyCommitRemoteOutcome::PartialWriteTerminal => {
                    crate::operation_fence::OperationFenceOutcome::PartialWriteTerminal
                }
            };
            crate::operation_fence::advance_with_outcome(
                &after_remote_quiescent.path,
                &after_remote_quiescent.record,
                crate::operation_fence::OperationFencePhase::CommitPending,
                outcome,
            )
            .map(|_| ())
            .map_err(|_| {
                "Remote helper completion could not be reconciled with the durable operation fence."
                    .to_string()
            })
        };
        let create_result = if is_create {
            self.adapters.device.copy_commit_create_file_exclusive(
                parent,
                expected_parent_binding,
                &stage_root,
                &helper_path,
                expected_name,
                &retroarch_package_id,
                android_user_id,
                "absent",
                &expected_sha256,
                bytes.len() as u64,
                &operation_id,
                &mut before_helper_dispatch,
                &mut after_remote_quiescent,
            )
        } else {
            let original_sha256 = expected_precondition["sha256"]
                .as_str()
                .expect("validated replacement precondition digest");
            let original_length = expected_precondition["byteLength"]
                .as_u64()
                .expect("validated replacement precondition length");
            self.adapters.device.copy_commit_replace_retroarch_config(
                parent,
                expected_parent_binding,
                &stage_root,
                &helper_path,
                expected_name,
                &retroarch_package_id,
                android_user_id,
                original_sha256,
                original_length,
                &expected_sha256,
                bytes.len() as u64,
                &operation_id,
                &mut before_helper_dispatch,
                &mut after_remote_quiescent,
            )
        };
        let mut verified_readback = None;
        let outcome = match create_result {
            Ok(CopyCommitConfigurationWriteOutcome::CreatedVerified { sha256, byte_length })
                if is_create && sha256 == expected_sha256 && byte_length == bytes.len() as u64 =>
            {
                verified_readback = Some(ConfigurationWriteReadback {
                    operation: operation.to_string(),
                    sha256,
                    byte_length,
                });
                ("created_verified", false, true, true, None)
            }
            Ok(CopyCommitConfigurationWriteOutcome::ReplacedVerified { sha256, byte_length })
                if !is_create && sha256 == expected_sha256 && byte_length == bytes.len() as u64 =>
            {
                verified_readback = Some(ConfigurationWriteReadback {
                    operation: operation.to_string(),
                    sha256,
                    byte_length,
                });
                ("replaced_verified", false, true, true, None)
            }
            Ok(CopyCommitConfigurationWriteOutcome::CreatedVerified { .. }) => (
                "final_readback_mismatch",
                true,
                false,
                true,
                Some("Final configuration readback did not match the reviewed bytes.".to_string()),
            ),
            Ok(CopyCommitConfigurationWriteOutcome::ReplacedVerified { .. }) => {
                return Err(StepFailure::new(
                    "Configuration helper returned an unexpected replacement result.".to_string(),
                ));
            }
        Ok(CopyCommitConfigurationWriteOutcome::AppStillRunning) => {
            report_artifact["retroArchStopStatus"] = json!("manual_closure_required");
            (
                "app_relaunched_before_write",
                false,
                false,
                true,
                Some(
                    "RetroArch reopened before the configuration write. Close RetroArch manually and prepare a fresh review."
                        .to_string(),
                ),
            )
        }
        Ok(CopyCommitConfigurationWriteOutcome::AppStateUnverified) => {
            report_artifact["retroArchStopStatus"] = json!("manual_closure_required");
            (
                "app_state_unverified",
                false,
                false,
                true,
                Some(
                    "RetroArch process state could not be verified. Close it manually and prepare a fresh review."
                        .to_string(),
                ),
            )
        }
            Ok(CopyCommitConfigurationWriteOutcome::TargetAlreadyExists) => (
                "blocked_existing_target",
                false,
                false,
                true,
                Some("RetroArch configuration target already exists; no bytes were replaced.".to_string()),
            ),
            Ok(CopyCommitConfigurationWriteOutcome::SourceHashMismatch) => (
                "staged_source_hash_mismatch",
                false,
                false,
                true,
                Some("Staged configuration did not match the reviewed digest; target was not opened.".to_string()),
            ),
            Ok(CopyCommitConfigurationWriteOutcome::PartialWriteUnverified) => (
                "partial_write_unverified",
                true,
                false,
                true,
                Some("Configuration creation may have left partial bytes; no cleanup was attempted on the target.".to_string()),
            ),
        Ok(CopyCommitConfigurationWriteOutcome::PartialWriteTerminal) => (
            "partial_write_terminal",
            true,
            false,
            true,
            Some(
                "The configuration write stopped after changing the target. The helper is no longer active; use the verified private backup for manual recovery."
                    .to_string(),
            ),
        ),
            Err(error) => {
                let failure: StepFailure = error.into();
                let mut cleanup_warnings = Vec::new();
                let fence_state = crate::operation_fence::read(&fence_binding.path);
                let (outcome, may_have_changed, cleanup_status) = match fence_state {
                    Ok(current)
                        if current.phase
                            == crate::operation_fence::OperationFencePhase::Dispatching =>
                    {
                        cleanup_warnings.extend(cleanup_retroarch_config_write_stage(
                            &mut self.adapters.device,
                            &fence_binding,
                            &helper_path,
                            None,
                            stage_creation_attempted,
                            stage_created,
                            helper_may_exist,
                        ));
                        record_host_cleanup_after_staging(
                            &fence_binding.path,
                            &fence_binding.record,
                            &mut cleanup_warnings,
                        );
                        (
                            "pre_dispatch_failed_no_target_write",
                            false,
                            cleanup_report_status(&cleanup_warnings),
                        )
                    }
                    Ok(current)
                        if current.phase
                            == crate::operation_fence::OperationFencePhase::RemoteQuiescent =>
                    {
                        cleanup_warnings.extend(cleanup_retroarch_config_write_stage(
                            &mut self.adapters.device,
                            &fence_binding,
                            &helper_path,
                            None,
                            stage_creation_attempted,
                            stage_created,
                            helper_may_exist,
                        ));
                        record_host_cleanup_after_staging(
                            &fence_binding.path,
                            &fence_binding.record,
                            &mut cleanup_warnings,
                        );
                        let no_target_write = matches!(
                            current.outcome,
                            Some(
                                crate::operation_fence::OperationFenceOutcome::NotDispatched
                                    | crate::operation_fence::OperationFenceOutcome::AbortedBeforeWrite
                            )
                        );
                        (
                            if no_target_write {
                                "pre_dispatch_failed_no_target_write"
                            } else {
                                "completion_uncertain"
                            },
                            !no_target_write,
                            cleanup_report_status(&cleanup_warnings),
                        )
                    }
                    Ok(_) => (
                        "completion_uncertain",
                        true,
                        "deferred_due_uncertain_outcome",
                    ),
                    Err(_) => {
                        cleanup_warnings
                            .push("operation_fence_cleanup_evidence_unavailable".to_string());
                        (
                            "completion_uncertain",
                            true,
                            cleanup_report_status(&cleanup_warnings),
                        )
                    }
                };
                let report = config_write_report(
                    &report_artifact,
                    outcome,
                    expected_authority,
                    may_have_changed,
                    false,
                    cleanup_status,
                    &cleanup_warnings,
                );
                return Err(qualification_failure_with_kind(failure, report));
            }
        };

        let mut cleanup_warnings = cleanup_retroarch_config_write_stage(
            &mut self.adapters.device,
            &fence_binding,
            &helper_path,
            verified_readback.as_ref(),
            stage_creation_attempted,
            stage_created,
            helper_may_exist,
        );
        record_host_cleanup_after_staging(
            &fence_binding.path,
            &fence_binding.record,
            &mut cleanup_warnings,
        );
        if let Some(readback) = verified_readback {
            let durable = crate::operation_fence::read(&fence_binding.path);
            let fence_confirms_verified_cleanup = durable.as_ref().is_ok_and(|record| {
                record.phase == crate::operation_fence::OperationFencePhase::RemoteQuiescent
                    && record.outcome
                        == Some(crate::operation_fence::OperationFenceOutcome::VerifiedWrite)
                    && record.host_cleanup_complete
                    && record.has_same_identity(&fence_binding.record)
                    && record.target == fence_binding.record.target
                    && record.backup == fence_binding.record.backup
            });
            if outcome.2 && cleanup_warnings.is_empty() && fence_confirms_verified_cleanup {
                self.configuration_write_readback = Some(readback);
            }
        }
        let report = configuration_backup_report(
            config_write_report(
                &report_artifact,
                outcome.0,
                expected_authority,
                outcome.1,
                outcome.2,
                cleanup_report_status(&cleanup_warnings),
                &cleanup_warnings,
            ),
            &operation_id,
            backup_status,
            configuration_backup.as_ref(),
        );
        if let Some(message) = outcome.4 {
            return Err(qualification_failure(message, report));
        }
        let mut outputs = OrderedMap::new();
        outputs.insert(
            "configuration_create_report".to_string(),
            RuntimeValue {
                type_name: "configuration_create_report".to_string(),
                value: report,
                location: Some("device".to_string()),
            },
        );
        Ok(outputs)
    }

    fn execute_install_apk(
        &mut self,
        plan: &ExecutionPlan,
        state: &ExecutionState,
        step: &ExecutionStep,
        resolved_params: &OrderedMap<Value>,
    ) -> Result<OrderedMap<RuntimeValue>, StepFailure> {
        let app = runtime_value_param(resolved_params, "app")?;
        if app.type_name != "file_path" || app.location.as_deref() != Some("host") {
            return Err(StepFailure::new(
                "install_apk requires a host-side file_path runtime value.".to_string(),
            ));
        }
        let apk_path = PathBuf::from(value_to_string(&app.value));
        if apk_path
            .extension()
            .and_then(|extension| extension.to_str())
            .map(|extension| !extension.eq_ignore_ascii_case("apk"))
            .unwrap_or(true)
        {
            return Err(StepFailure::new(format!(
                "install_apk requires an .apk file, got: {}",
                apk_path.display()
            )));
        }
        if !apk_path.exists() {
            return Err(StepFailure::new(format!(
                "APK file not found: {}",
                apk_path.display()
            )));
        }
        let app_id = step.app_id.as_deref().ok_or_else(|| {
            StepFailure::new(
                "app_context_invalid: APK installation requires reviewed App Definition context."
                    .to_string(),
            )
        })?;
        let app = plan
            .apps
            .iter()
            .find(|app| app.id == app_id)
            .ok_or_else(|| {
                StepFailure::new(
                    "app_context_invalid: Reviewed App Definition data is unavailable.".to_string(),
                )
            })?;
        let path = apk_path.to_string_lossy();
        let provenance =
            plan.artifacts.iter().find(|artifact| {
                artifact.app_provenance.as_ref().is_some_and(|provenance| {
                    provenance.app_id == app_id && provenance.kind == "apk"
                }) && artifact.type_name == "remote_file"
                    && state
                        .artifacts
                        .get(&artifact.id)
                        .and_then(|artifact| artifact.local_path.as_deref())
                        == Some(path.as_ref())
            });
        if provenance.is_none() {
            return Err(StepFailure::new(
                "app_install_artifact_provenance_invalid: Reviewed APK artifact provenance is unavailable.".to_string(),
            ));
        }
        let expected_package_name = &app.package_id;
        let manifest = inspect_apk_manifest(&apk_path).map_err(|error| {
            StepFailure::new(format!(
                "apk_package_inspection_failed: manifest inspection failed with reason '{}'.",
                error.code()
            ))
        })?;
        if manifest.package_name != *expected_package_name {
            return Err(StepFailure::new(format!(
                "apk_package_mismatch: expected package '{}', actual package '{}'.",
                expected_package_name, manifest.package_name
            )));
        }
        let replace_existing = resolved_params
            .get("replace_existing")
            .map(value_is_truthy)
            .unwrap_or(false);
        self.adapters
            .device
            .install_apk(&apk_path, replace_existing)?;
        self.adapters
            .device
            .record_installed_package(expected_package_name);
        Ok(OrderedMap::new())
    }

    fn execute_launch_app(
        &mut self,
        plan: &ExecutionPlan,
        step: &ExecutionStep,
    ) -> Result<OrderedMap<RuntimeValue>, StepFailure> {
        let (package, activity) = crate::planner::validated_plan_lifecycle_target(plan, step)
            .map_err(|reason| {
                StepFailure::new(format!("App launch identity is invalid: {reason}."))
            })?;
        self.adapters
            .device
            .launch_app(&package, activity.as_deref())?;
        Ok(OrderedMap::new())
    }

    fn execute_force_stop_app(
        &mut self,
        plan: &ExecutionPlan,
        step: &ExecutionStep,
    ) -> Result<OrderedMap<RuntimeValue>, StepFailure> {
        let (package, _) =
            crate::planner::validated_plan_lifecycle_target(plan, step).map_err(|reason| {
                StepFailure::new(format!("App force-stop identity is invalid: {reason}."))
            })?;
        self.adapters.device.force_stop_app(&package)?;
        Ok(OrderedMap::new())
    }

    fn evaluate_condition(
        &mut self,
        plan: &ExecutionPlan,
        condition: &ExecutionStepCondition,
    ) -> Result<bool, StepFailure> {
        match condition.type_name.as_str() {
            "package_installed" => {
                let app_id = condition.app_id.as_deref().ok_or_else(|| {
                    StepFailure::new(
                        "app_condition_context_required: package_installed requires App Definition context.".to_string(),
                    )
                })?;
                if !condition.params.is_empty() {
                    return Err(StepFailure::new(
                        "app_condition_package_parameter_forbidden: App-context package_installed conditions are parameterless.".to_string(),
                    ));
                }
                let package_name = plan
                    .apps
                    .iter()
                    .find(|app| app.id == app_id)
                    .map(|app| app.package_id.clone())
                    .ok_or_else(|| {
                        StepFailure::new(
                            "app_context_invalid: Reviewed App Definition data is unavailable."
                                .to_string(),
                        )
                    })?;
                self.adapters
                    .device
                    .package_installed(&package_name)
                    .map_err(StepFailure::from)
            }
            "path_exists" => {
                let path = required_string_param(condition, "path").map_err(StepFailure::new)?;
                if root_requirements::is_app_private_path(&path) {
                    self.ensure_root_preflight()?;
                }
                let device_exists = self
                    .adapters
                    .device
                    .path_exists(&path)
                    .map_err(StepFailure::from)?;
                if !self.adapters.device.uses_fake_device_filesystem() {
                    return Ok(device_exists);
                }
                let sandbox_exists = self
                    .adapters
                    .sandbox()
                    .and_then(|sandbox| sandbox.fake_device_path(&path))
                    .map(|path| path.exists())
                    .unwrap_or(false);
                Ok(device_exists || sandbox_exists)
            }
            "file_exists" => {
                let path = required_string_param(condition, "path").map_err(StepFailure::new)?;
                if root_requirements::is_app_private_path(&path) {
                    self.ensure_root_preflight()?;
                }
                let device_exists = self
                    .adapters
                    .device
                    .path_exists(&path)
                    .map_err(StepFailure::from)?;
                let device_is_dir = self
                    .adapters
                    .device
                    .path_is_dir(&path)
                    .map_err(StepFailure::from)?;
                if !self.adapters.device.uses_fake_device_filesystem() {
                    return Ok(device_exists && !device_is_dir);
                }
                let sandbox_is_file = self
                    .adapters
                    .sandbox()
                    .and_then(|sandbox| sandbox.fake_device_path(&path))
                    .map(|path| path.is_file())
                    .unwrap_or(false);
                Ok((device_exists && !device_is_dir) || sandbox_is_file)
            }
            other => Err(StepFailure::new(format!(
                "Unsupported condition type: {other}"
            ))),
        }
    }
}

pub(crate) fn plan_requires_copy_commit_preparation(plan: &ExecutionPlan) -> bool {
    if plan.steps.iter().any(is_retroarch_config_write_step) {
        return true;
    }
    if validate_supported_copy_plan(plan).is_err() {
        return true;
    }
    let state = ExecutionState::from_plan(plan);
    plan.steps
        .iter()
        .filter(|step| step.type_name == "copy_files")
        .filter(|step| !has_runtime_output_reference(step))
        .any(|step| {
            resolve_step_params(&state, &step.params)
                .ok()
                .is_some_and(|params| is_selected_directory_step(step, &params).unwrap_or(false))
        })
}

const RETROARCH_CONFIG_WRITE_RECIPES: [&str; 2] =
    ["app.retroarch.provision", "app.retroarch.configure"];

fn is_retroarch_config_write_step(step: &ExecutionStep) -> bool {
    step.type_name == "copy_files"
        && RETROARCH_CONFIG_WRITE_RECIPES.contains(&step.recipe_ref.as_str())
        && step.id.ends_with("seed_retroarch_cfg")
}

/// A selected configuration recipe opts out only when its resolved input is the explicit `none` choice.
/// Missing or malformed input can indicate that both the source and create step were pruned.
fn configuration_source_requires_write_admission(plan: &ExecutionPlan) -> bool {
    plan.source.selected_recipe_refs.iter().any(|recipe_id| {
        if !RETROARCH_CONFIG_WRITE_RECIPES.contains(&recipe_id.as_str()) {
            return false;
        }

        let sources = plan
            .resolved_inputs
            .iter()
            .filter(|input| {
                input.recipe_id == *recipe_id && input.input_id == "retroarch_cfg_source"
            })
            .collect::<Vec<_>>();
        !matches!(sources.as_slice(), [input]
            if input.value.as_ref().and_then(Value::as_str) == Some("none"))
    })
}

/// Returns whether a selected source or step represents RetroArch configuration creation.
pub(crate) fn plan_requires_retroarch_config_write(plan: &ExecutionPlan) -> bool {
    configuration_source_requires_write_admission(plan)
        || plan.steps.iter().any(|step| {
            if is_retroarch_config_write_step(step)
                || step_targets_retroarch_config_destination(plan, step)
            {
                return true;
            }
            if !RETROARCH_CONFIG_WRITE_RECIPES.contains(&step.recipe_ref.as_str())
                || !plan
                    .source
                    .selected_recipe_refs
                    .iter()
                    .any(|selected| selected == &step.recipe_ref)
                || step.type_name != "copy_files"
            {
                return false;
            }
            let Some(artifact) = retroarch_config_write_artifact_for_review(step) else {
                return false;
            };
            let target_identity = &artifact["targetIdentity"];
            target_identity["appId"].as_str() == Some("retroarch")
                && target_identity["targetId"].as_str() == Some("config")
                && target_identity["packageId"]
                    .as_str()
                    .is_some_and(|package_id| !package_id.trim().is_empty())
                && target_identity["target"]["kind"].as_str() == Some("file")
                && target_identity["target"]["location"].as_str() == Some("external_app_data")
                && target_identity["target"]["path"].as_str() == Some("files/retroarch.cfg")
                && artifact["sourceIdentity"]["recipeId"].as_str() == Some(step.recipe_ref.as_str())
                && {
                    let source_kind = artifact["sourceIdentity"]["kind"].as_str();
                    let recovery_operation_id = artifact["sourceIdentity"]["operationId"]
                        .as_str()
                        .filter(|operation_id| !operation_id.trim().is_empty());
                    matches!(source_kind, Some("generated" | "uploaded"))
                        || (source_kind == Some("recovery_original")
                            && recovery_operation_id.is_some()
                            && artifact["recoveryOriginalOperationId"].as_str()
                                == recovery_operation_id)
                }
        })
}

pub(crate) fn native_configuration_write_claim_matches_plan(
    plan: &ExecutionPlan,
    plan_digest: &str,
    claim: &crate::trusted_control::NativeConfigurationWriteClaim,
) -> bool {
    if claim.plan_digest != plan_digest
        || plan
            .target_device
            .as_ref()
            .is_none_or(|target| target.serial != claim.device_serial)
        || claim.profile_id != plan.source.device_profile_ref
    {
        return false;
    }

    let protected_steps = plan
        .steps
        .iter()
        .filter(|step| is_retroarch_config_write_step(step))
        .collect::<Vec<_>>();
    let [step] = protected_steps.as_slice() else {
        return false;
    };
    let Some(crate::planner::ExecutionParamValue::Literal { value: artifact }) =
        step.params.get("source")
    else {
        return false;
    };
    let Some(crate::planner::ExecutionParamValue::Literal { value: policy }) =
        step.params.get("copy_policy")
    else {
        return false;
    };
    let operation = match policy.as_str() {
        Some("create_only") => "create",
        Some("replace") => "replace",
        _ => return false,
    };
    if artifact.get("operation").and_then(Value::as_str) != Some(operation) {
        return false;
    }
    let precondition_key = match operation {
        "create" => "absencePrecondition",
        "replace" => "originalFilePrecondition",
        _ => unreachable!(),
    };
    let Some(package_id) = claim
        .target_identity
        .get("packageId")
        .and_then(Value::as_str)
    else {
        return false;
    };
    let expected_destination =
        format!("/storage/emulated/0/Android/data/{package_id}/files/retroarch.cfg");
    let matching_apps = plan
        .apps
        .iter()
        .filter(|app| app.id == "retroarch" && app.package_id == package_id)
        .count();
    let state = ExecutionState::from_plan(plan);
    let resolved_destination = resolve_step_params(&state, &step.params)
        .ok()
        .and_then(|params| {
            params
                .get("dest")
                .and_then(Value::as_str)
                .map(str::to_string)
        });

    operation == claim.operation
        && artifact.get("type").and_then(Value::as_str) == Some("configuration_artifact")
        && artifact.get("sha256").and_then(Value::as_str) == Some(claim.source_sha256.as_str())
        && artifact.get("targetIdentity") == Some(&claim.target_identity)
        && artifact.get("backupMode").and_then(Value::as_str) == Some(claim.backup_mode.as_str())
        && artifact.get(precondition_key) == Some(&claim.original_file_precondition)
        && artifact
            .get("backupWaiverDigest")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            == claim.backup_waiver_digest.as_deref()
        && claim.destination == expected_destination
        && resolved_destination.as_deref() == Some(claim.destination.as_str())
        && matching_apps == 1
        && claim.target_identity.get("appId").and_then(Value::as_str) == Some("retroarch")
        && claim
            .target_identity
            .get("targetId")
            .and_then(Value::as_str)
            == Some("config")
        && claim
            .target_identity
            .pointer("/target/kind")
            .and_then(Value::as_str)
            == Some("file")
        && claim
            .target_identity
            .pointer("/target/location")
            .and_then(Value::as_str)
            == Some("external_app_data")
        && claim
            .target_identity
            .pointer("/target/path")
            .and_then(Value::as_str)
            == Some("files/retroarch.cfg")
}

fn step_targets_retroarch_config_destination(plan: &ExecutionPlan, step: &ExecutionStep) -> bool {
    if step.type_name != "copy_files"
        || !RETROARCH_CONFIG_WRITE_RECIPES.contains(&step.recipe_ref.as_str())
    {
        return false;
    }

    let matching_apps = plan
        .apps
        .iter()
        .filter(|app| app.id == "retroarch")
        .collect::<Vec<_>>();
    if matching_apps.len() != 1
        || !crate::authored_models::is_valid_package_id(&matching_apps[0].package_id)
    {
        return false;
    }
    let package_id = &matching_apps[0].package_id;
    let expected_destination =
        format!("/storage/emulated/0/Android/data/{package_id}/files/retroarch.cfg");
    let state = ExecutionState::from_plan(plan);
    resolve_step_params(&state, &step.params)
        .ok()
        .and_then(|params| {
            params
                .get("dest")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .is_some_and(|destination| {
            if device_destination_escapes_root(&destination) {
                return true;
            }
            match normalize_retroarch_config_destination(&destination) {
                Ok(normalized) => normalized == expected_destination,
                Err(_) => true,
            }
        })
}

fn device_destination_escapes_root(destination: &str) -> bool {
    let mut depth = 0usize;
    for component in destination.split('/') {
        match component {
            "" | "." => {}
            ".." if depth == 0 => return true,
            ".." => depth -= 1,
            _ => depth += 1,
        }
    }
    false
}

// Root slashless destinations during comparison so equivalent paths reach the same target check.
fn normalize_retroarch_config_destination(path: &str) -> Result<String, &'static str> {
    let mut components = Vec::new();
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                components
                    .pop()
                    .ok_or("RetroArch configuration destination escapes the device root")?;
            }
            _ => components.push(component),
        }
    }
    let mut normalized = format!("/{}", components.join("/"));
    for alias in ["/storage/self/primary", "/sdcard"] {
        if normalized == alias {
            normalized = "/storage/emulated/0".to_string();
            break;
        }
        if let Some(suffix) = normalized.strip_prefix(&format!("{alias}/")) {
            normalized = format!("/storage/emulated/0/{suffix}");
            break;
        }
    }
    Ok(normalized)
}

fn qualification_target_matches_plan(
    plan: &ExecutionPlan,
    step: &ExecutionStep,
    artifact: &Value,
    destination: &str,
) -> bool {
    if step.app_id.as_deref() != Some("retroarch")
        || artifact["targetIdentity"]["appId"].as_str() != Some("retroarch")
        || artifact["targetIdentity"]["targetId"].as_str() != Some("config")
        || artifact["targetIdentity"]["androidUserId"].as_u64() != Some(0)
        || artifact["targetIdentity"]["target"]["path"].as_str() != Some("files/retroarch.cfg")
    {
        return false;
    }
    let package_id = artifact["targetIdentity"]["packageId"].as_str();
    let Some(package_id) = package_id else {
        return false;
    };
    let mut matching_apps = plan.apps.iter().filter(|app| app.id == "retroarch");
    let Some(app) = matching_apps.next() else {
        return false;
    };
    if matching_apps.next().is_some() {
        return false;
    }
    app.package_id == package_id
        && destination
            == format!("/storage/emulated/0/Android/data/{package_id}/files/retroarch.cfg")
}

fn config_write_report(
    artifact: &Value,
    outcome: &str,
    verification_scope: &str,
    may_have_changed: bool,
    verified: bool,
    cleanup_status: &str,
    cleanup_warnings: &[String],
) -> Value {
    json!({
        "schemaVersion": 1,
        "operation": artifact["operation"],
        "outcome": outcome,
        "sourceKind": artifact["sourceIdentity"]["kind"],
        "sha256": artifact["sha256"],
        "byteLength": artifact["byteLength"],
        "target": { "appId": "retroarch", "targetId": "config" },
        "verificationScope": verification_scope,
        "mayHaveChanged": may_have_changed,
        "simulated": verification_scope == "dry_run_sandbox",
        "appliedToDevice": verified && verification_scope == "device",
        "verified": verified,
        "backupMode": artifact["backupMode"],
        "backupStatus": if artifact["operation"] == "create" {
            "not_required"
        } else if artifact["backupMode"] == "disabled" {
            "disabled"
        } else if artifact["backupMode"] == "waived" {
            "waived"
        } else {
            "not_started"
        },
        "backupWaiverDigest": artifact["backupWaiverDigest"],
        "backupPath": Value::Null,
        "backupSha256": Value::Null,
        "backupLength": Value::Null,
        "operationId": Value::Null,
        "retroArchStopStatus": artifact
            .get("retroArchStopStatus")
            .and_then(Value::as_str)
            .unwrap_or("not_checked"),
        "cleanup": {
            "status": cleanup_status,
            "warnings": cleanup_warnings,
        },
    })
}

/// Builds a report when a verified backup cannot be attached to its fence before staging.
pub(crate) fn configuration_backup_fence_persistence_failure_report(
    artifact: &Value,
    expected_authority: &str,
    backup: &crate::configuration_backups::ConfigurationBackup,
) -> Value {
    configuration_backup_report(
        config_write_report(
            artifact,
            "backup_fence_persistence_failed",
            expected_authority,
            false,
            false,
            "not_started",
            &[],
        ),
        &backup.operation_id,
        "failed",
        Some(backup),
    )
}

fn configuration_backup_report(
    mut report: Value,
    operation_id: &str,
    backup_status: &str,
    backup: Option<&crate::configuration_backups::ConfigurationBackup>,
) -> Value {
    report["operationId"] = json!(operation_id);
    report["backupStatus"] = json!(backup_status);
    if let Some(backup) = backup {
        report["backupPath"] = json!(backup.path.to_string_lossy());
        report["backupSha256"] = json!(backup.sha256);
        report["backupLength"] = json!(backup.length);
    }
    report
}

/// Map the cleanup marker result to a warning when durable cleanup evidence is missing.
fn host_cleanup_recording_warning(result: io::Result<bool>) -> Option<&'static str> {
    match result {
        Ok(true) => None,
        Ok(false) => Some("operation_fence_reconciliation_incomplete"),
        Err(_) => Some("operation_fence_cleanup_evidence_unavailable"),
    }
}

/// A sandbox write does not advance the remote helper fence. A reported
/// partial write must still prevent a no-dispatch settlement.
fn configuration_failure_may_have_changed_target(failure: &StepFailure) -> bool {
    failure
        .outputs
        .get("configuration_create_report")
        .is_some_and(|report| report.value["mayHaveChanged"] != Value::Bool(false))
}

/// Records a no-dispatch outcome before marking completed host staging cleanup.
fn record_not_dispatched_host_cleanup(
    path: &std::path::Path,
    record: &crate::operation_fence::OperationFenceRecord,
    cleanup_warnings: &mut Vec<String>,
) {
    if crate::operation_fence::advance_with_outcome(
        path,
        record,
        crate::operation_fence::OperationFencePhase::Dispatching,
        crate::operation_fence::OperationFenceOutcome::NotDispatched,
    )
    .is_err()
    {
        cleanup_warnings.push("operation_fence_reconciliation_incomplete".to_string());
        return;
    }

    if cleanup_warnings.is_empty() {
        if let Some(warning) = host_cleanup_recording_warning(
            crate::operation_fence::mark_host_cleanup_complete(path, record),
        ) {
            cleanup_warnings.push(warning.to_string());
        }
    }
}

fn record_host_cleanup_after_staging(
    path: &std::path::Path,
    record: &crate::operation_fence::OperationFenceRecord,
    cleanup_warnings: &mut Vec<String>,
) {
    match crate::operation_fence::read(path) {
        Ok(current)
            if current.phase == crate::operation_fence::OperationFencePhase::Dispatching =>
        {
            record_not_dispatched_host_cleanup(path, record, cleanup_warnings);
        }
        Ok(_) if cleanup_warnings.is_empty() => {
            if let Some(warning) = host_cleanup_recording_warning(
                crate::operation_fence::mark_host_cleanup_complete(path, record),
            ) {
                cleanup_warnings.push(warning.to_string());
            }
        }
        Err(_) => cleanup_warnings.push("operation_fence_cleanup_evidence_unavailable".to_string()),
        _ => {}
    }
}

fn cleanup_report_status(warnings: &[String]) -> &'static str {
    if warnings.is_empty() {
        "complete"
    } else {
        "warning"
    }
}

#[cfg(test)]
mod host_cleanup_recording_tests {
    use super::{
        cleanup_report_status, config_write_report, host_cleanup_recording_warning,
        record_host_cleanup_after_staging,
    };
    use crate::operation_fence::{
        mark_host_cleanup_complete, read, write_initial, OperationFenceOutcome,
        OperationFencePhase, OperationFenceRecord,
    };
    use serde_json::{json, Value};

    fn initial_fence() -> OperationFenceRecord {
        OperationFenceRecord {
            version: 1,
            operation_id: "cleanup-test".to_string(),
            runtime_generation: 1,
            attempt_sequence: 1,
            device_handle: "test-device".to_string(),
            plan_digest: "a".repeat(64),
            phase: OperationFencePhase::Dispatching,
            outcome: None,
            host_cleanup_complete: false,
            target: None,
            backup: None,
        }
    }

    fn report(outcome: &str, warning: &'static str) -> Value {
        let warnings = vec![warning.to_string()];
        let artifact = json!({
            "operation": "replace",
            "sourceIdentity": { "kind": "generated_configuration" },
            "sha256": "a".repeat(64),
            "byteLength": 32,
            "backupMode": "verified",
            "backupWaiverDigest": null,
        });
        config_write_report(
            &artifact,
            outcome,
            "device",
            true,
            false,
            cleanup_report_status(&warnings),
            &warnings,
        )
    }

    #[test]
    fn configuration_failure_cannot_clear_a_possible_partial_write() {
        for changed in [true, false] {
            let failure =
                super::qualification_failure("failed", json!({"mayHaveChanged": changed}));
            assert_eq!(
                super::configuration_failure_may_have_changed_target(&failure),
                changed
            );
        }
    }

    #[test]
    fn configuration_cleanup_retires_only_the_exact_verified_terminal_status() {
        use super::adb::{FakeAdbCommandExecutor, RealAdbDevice};
        use super::configuration_status_can_be_retired;
        use crate::operation_fence::{
            advance, advance_with_outcome, OperationFenceBinding, OperationFenceTarget,
        };

        let target = "/storage/emulated/0/Android/data/com.retroarch/files/retroarch.cfg";
        let readback = super::ConfigurationWriteReadback {
            operation: "create".into(),
            sha256: "b".repeat(64),
            byte_length: 12,
        };
        for (outcome, proof, failed_removal) in [
            (OperationFenceOutcome::AbortedBeforeWrite, None, false),
            (OperationFenceOutcome::AbortedBeforeWrite, None, true),
            (OperationFenceOutcome::VerifiedWrite, Some(&readback), false),
            (OperationFenceOutcome::VerifiedWrite, Some(&readback), true),
            (OperationFenceOutcome::VerifiedWrite, None, false),
            (OperationFenceOutcome::PartialWriteTerminal, None, false),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("configuration-fence");
            let mut record = initial_fence();
            record.target = Some(OperationFenceTarget {
                operation: "create".into(),
                app_id: "retroarch".into(),
                target_id: "config".into(),
                package_id: "com.retroarch".into(),
                android_user_id: 0,
                target_path: target.into(),
                source_sha256: "b".repeat(64),
                original_file_precondition: json!({"status":"confirmed_absent","targetPath":target}),
                backup_mode: "disabled".into(),
            });
            write_initial(&path, &record).unwrap();
            advance(
                &path,
                &record,
                OperationFencePhase::Dispatching,
                OperationFencePhase::CommitPending,
            )
            .unwrap();
            let binding = OperationFenceBinding { path, record };
            assert!(!configuration_status_can_be_retired(&binding, proof));
            advance_with_outcome(
                &binding.path,
                &binding.record,
                OperationFencePhase::CommitPending,
                outcome,
            )
            .unwrap();
            let mut stale = binding.clone();
            stale.record.attempt_sequence += 1;
            assert!(!configuration_status_can_be_retired(&stale, proof));
            let mut changed_target = binding.clone();
            changed_target
                .record
                .target
                .as_mut()
                .unwrap()
                .android_user_id = 1;
            assert!(!configuration_status_can_be_retired(&changed_target, proof));
            let retire = outcome == OperationFenceOutcome::AbortedBeforeWrite || proof.is_some();
            let stage = super::next_retroarch_config_write_stage_root("cleanup-test");
            let mut executor = FakeAdbCommandExecutor::default();
            executor.push_completed(0, "", "");
            executor.push_completed(0, "", "");
            if retire {
                executor.push_completed(i32::from(failed_removal), "", "");
            }
            executor.push_completed(i32::from(!retire || failed_removal), "", "");
            let mut device = RealAdbDevice::with_executor("fake-adb", Some("serial"), executor);
            let mut warnings = super::cleanup_retroarch_config_write_stage(
                &mut device,
                &binding,
                &format!("{stage}-helper"),
                proof,
                true,
                true,
                true,
            );
            let calls = device.command_executor().calls();
            assert_eq!(calls.len(), if retire { 4 } else { 3 });
            if retire {
                assert_eq!(
                    calls[2].last().unwrap(),
                    &format!("rm -f {stage}/.operation-cleanup-test.v1")
                );
            }
            assert_eq!(
                calls.last().unwrap().last().unwrap(),
                &format!("rmdir {stage}")
            );
            record_host_cleanup_after_staging(&binding.path, &binding.record, &mut warnings);
            let terminal = read(&binding.path).unwrap();
            assert_eq!(terminal.outcome, Some(outcome));
            assert_eq!(terminal.host_cleanup_complete, retire && !failed_removal);
            assert_eq!(warnings.is_empty(), retire && !failed_removal);
            assert_eq!(
                warnings
                    .iter()
                    .any(|warning| warning == "operation_status_cleanup_failed"),
                failed_removal
            );
        }
    }

    #[test]
    fn durable_host_cleanup_recording_is_reported_complete() {
        assert!(host_cleanup_recording_warning(Ok(true)).is_none());
        assert_eq!(cleanup_report_status(&[]), "complete");
    }

    #[test]
    fn missing_remote_quiescence_keeps_cleanup_unresolved() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("active-device-operation.marker");
        let initial = initial_fence();
        write_initial(&path, &initial).unwrap();

        let warning =
            host_cleanup_recording_warning(mark_host_cleanup_complete(&path, &initial)).unwrap();
        let report = report("completion_uncertain", warning);

        assert_eq!(warning, "operation_fence_reconciliation_incomplete");
        assert_eq!(report["cleanup"]["status"], "warning");
        assert_eq!(report["outcome"], "completion_uncertain");
        assert!(
            !crate::operation_fence::read(&path)
                .unwrap()
                .host_cleanup_complete
        );
    }

    #[test]
    fn not_dispatched_cleanup_is_durable_and_acknowledgeable() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("active-device-operation.marker");
        let initial = initial_fence();
        write_initial(&path, &initial).unwrap();
        let mut warnings = Vec::new();

        record_host_cleanup_after_staging(&path, &initial, &mut warnings);

        let current = read(&path).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(current.phase, OperationFencePhase::RemoteQuiescent);
        assert_eq!(current.outcome, Some(OperationFenceOutcome::NotDispatched));
        assert!(current.host_cleanup_complete);
        assert!(current.can_acknowledge_quiescence());
    }

    #[test]
    fn failed_staging_cleanup_keeps_no_dispatch_fence_unresolved() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("active-device-operation.marker");
        let initial = initial_fence();
        write_initial(&path, &initial).unwrap();
        let mut warnings = vec!["staged_source_cleanup_failed".to_string()];

        record_host_cleanup_after_staging(&path, &initial, &mut warnings);

        let current = read(&path).unwrap();
        assert_eq!(current.phase, OperationFencePhase::RemoteQuiescent);
        assert_eq!(current.outcome, Some(OperationFenceOutcome::NotDispatched));
        assert!(!current.host_cleanup_complete);
        assert!(!current.can_acknowledge_quiescence());
        assert_eq!(cleanup_report_status(&warnings), "warning");
    }

    #[test]
    fn failed_durable_cleanup_recording_does_not_claim_completed_cleanup() {
        let warning = host_cleanup_recording_warning(Err(std::io::Error::other(
            "operation fence synchronization failed",
        )))
        .unwrap();
        let report = report("partial_write_terminal", warning);

        assert_eq!(warning, "operation_fence_cleanup_evidence_unavailable");
        assert_eq!(report["cleanup"]["status"], "warning");
        assert_eq!(report["outcome"], "partial_write_terminal");
    }
}

fn qualification_failure(message: impl Into<String>, report: Value) -> StepFailure {
    let mut failure = StepFailure::new(message.into());
    failure.outputs.insert(
        "configuration_create_report".to_string(),
        RuntimeValue {
            type_name: "configuration_create_report".to_string(),
            value: report,
            location: None,
        },
    );
    failure
}

fn qualification_failure_with_kind(mut failure: StepFailure, report: Value) -> StepFailure {
    failure.outputs.insert(
        "configuration_create_report".to_string(),
        RuntimeValue {
            type_name: "configuration_create_report".to_string(),
            value: report,
            location: None,
        },
    );
    failure
}

#[cfg(unix)]
fn qualification_success(report: Value, location: Option<&str>) -> OrderedMap<RuntimeValue> {
    let mut outputs = OrderedMap::new();
    outputs.insert(
        "configuration_create_report".to_string(),
        RuntimeValue {
            type_name: "configuration_create_report".to_string(),
            value: report,
            location: location.map(str::to_string),
        },
    );
    outputs
}

/// Records the fake-device root selected when the adapters are created.
/// configuration-create reopens each canonical path component without following symlinks and
/// checks the captured device and inode before entering the root.
#[derive(Clone, Debug)]
struct FakeProtectedWriteRootAnchor {
    selected_path: PathBuf,
    canonical_path: PathBuf,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

impl FakeProtectedWriteRootAnchor {
    #[cfg(unix)]
    fn capture(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;

        let selected_path = normalize_path(path);
        let selected_metadata = fs::symlink_metadata(&selected_path).ok()?;
        if !selected_metadata.file_type().is_dir() {
            return None;
        }
        let canonical_path = normalize_path(&fs::canonicalize(&selected_path).ok()?);
        let directory = open_absolute_directory_nofollow(&canonical_path).ok()?;
        let metadata = directory.metadata().ok()?;
        Some(Self {
            selected_path,
            canonical_path,
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    #[cfg(not(unix))]
    fn capture(_path: &Path) -> Option<Self> {
        None
    }

    fn resolve_selected_path(&self, selected_root: &Path, path: &Path) -> io::Result<PathBuf> {
        let selected_root = normalize_path(selected_root);
        if selected_root != self.selected_path {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "fake configuration sandbox root changed after adapter creation",
            ));
        }
        let path = normalize_path(path);
        let relative = path.strip_prefix(&self.selected_path).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "fake configuration path escaped its selected sandbox root",
            )
        })?;
        Ok(normalize_path(&self.canonical_path.join(relative)))
    }
}

#[cfg(unix)]
fn open_absolute_directory_nofollow(path: &Path) -> io::Result<fs::File> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};

    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "fake configuration sandbox root must be absolute",
        ));
    }
    let mut current_options = fs::OpenOptions::new();
    current_options
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let mut current = current_options.open("/")?;
    for component in path.components() {
        let std::path::Component::Normal(name) = component else {
            if matches!(component, std::path::Component::RootDir) {
                continue;
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "fake configuration sandbox root contains an invalid component",
            ));
        };
        let name = CString::new(name.as_bytes()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "fake configuration sandbox root contains an invalid component",
            )
        })?;
        let directory_fd = unsafe {
            libc::openat(
                current.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if directory_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        current = unsafe { fs::File::from_raw_fd(directory_fd) };
    }
    Ok(current)
}

#[cfg(unix)]
fn open_fake_config_write_parent_directory(
    root: &FakeProtectedWriteRootAnchor,
    parent: &Path,
    create_missing: bool,
) -> io::Result<fs::File> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};

    let parent = normalize_path(parent);
    let relative_parent = parent.strip_prefix(&root.canonical_path).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "fake configuration parent escaped its sandbox root",
        )
    })?;
    let mut current = open_absolute_directory_nofollow(&root.canonical_path)?;
    let root_metadata = current.metadata()?;
    if root_metadata.dev() != root.device || root_metadata.ino() != root.inode {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "fake configuration sandbox root identity changed",
        ));
    }
    for component in relative_parent.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "fake configuration parent contains an invalid path component",
            ));
        };
        let name = CString::new(name.as_bytes()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "fake configuration parent contains an invalid path component",
            )
        })?;
        if create_missing {
            let result = unsafe { libc::mkdirat(current.as_raw_fd(), name.as_ptr(), 0o755) };
            if result < 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error);
                }
            }
        }
        let directory_fd = unsafe {
            libc::openat(
                current.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if directory_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        current = unsafe { fs::File::from_raw_fd(directory_fd) };
    }
    Ok(current)
}

#[cfg(not(unix))]
fn open_fake_config_write_parent_directory(
    _root: &FakeProtectedWriteRootAnchor,
    _parent: &Path,
    _create_missing: bool,
) -> io::Result<fs::File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "descriptor-relative no-follow sandbox operations are unavailable",
    ))
}

fn execute_fake_retroarch_config_write(
    sandbox: &SandboxRoots,
    _root_anchor: Option<&FakeProtectedWriteRootAnchor>,
    destination: &str,
    expected_parent_binding: Option<&str>,
    bytes: &[u8],
    artifact: &Value,
) -> Result<OrderedMap<RuntimeValue>, StepFailure> {
    #[cfg(unix)]
    {
        execute_fake_retroarch_config_write_unix(
            sandbox,
            _root_anchor,
            destination,
            expected_parent_binding,
            bytes,
            artifact,
        )
    }
    #[cfg(not(unix))]
    {
        execute_fake_retroarch_config_write_path(
            sandbox,
            destination,
            expected_parent_binding,
            bytes,
            artifact,
        )
    }
}

#[cfg(not(unix))]
fn execute_fake_retroarch_config_write_path(
    _sandbox: &SandboxRoots,
    _destination: &str,
    _expected_parent_binding: Option<&str>,
    _bytes: &[u8],
    artifact: &Value,
) -> Result<OrderedMap<RuntimeValue>, StepFailure> {
    Err(qualification_failure(
        "This host cannot safely simulate create-only configuration without descriptor-relative operations.",
        config_write_report(
            artifact,
            "simulation_unsupported_host",
            "dry_run_sandbox",
            false,
            false,
            "not_required",
            &[],
        ),
    ))
}

#[cfg(unix)]
fn execute_fake_retroarch_config_write_unix(
    sandbox: &SandboxRoots,
    root_anchor: Option<&FakeProtectedWriteRootAnchor>,
    destination: &str,
    expected_parent_binding: Option<&str>,
    bytes: &[u8],
    artifact: &Value,
) -> Result<OrderedMap<RuntimeValue>, StepFailure> {
    use std::ffi::CString;
    use std::io::{Read, Write};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};

    let report = |outcome, may_have_changed, verified, cleanup_status| {
        config_write_report(
            artifact,
            outcome,
            "dry_run_sandbox",
            may_have_changed,
            verified,
            cleanup_status,
            &[],
        )
    };
    let failure = |message, outcome, may_have_changed| {
        qualification_failure(
            message,
            report(outcome, may_have_changed, false, "not_required"),
        )
    };
    let root_anchor = root_anchor.ok_or_else(|| {
        failure(
            "Dry-run configuration sandbox root could not be anchored safely.",
            "review_parent_changed",
            false,
        )
    })?;
    let selected_target = sandbox.fake_device_path(destination).map_err(|_| {
        failure(
            "Dry-run configuration target is invalid.",
            "target_inspection_failed",
            false,
        )
    })?;
    let target = root_anchor
        .resolve_selected_path(&sandbox.fake_device_root, &selected_target)
        .map_err(|_| {
            failure(
                "Dry-run configuration sandbox root changed after review.",
                "review_parent_changed",
                false,
            )
        })?;
    let parent = target.parent().ok_or_else(|| {
        failure(
            "Dry-run configuration target has no parent.",
            "target_inspection_failed",
            false,
        )
    })?;
    let parent_directory = open_fake_config_write_parent_directory(
        root_anchor,
        parent,
        expected_parent_binding.is_none(),
    )
    .map_err(|_| {
        failure(
            "Dry-run configuration parent changed or contains a symlink.",
            "review_parent_changed",
            false,
        )
    })?;

    if let Some(expected) = expected_parent_binding {
        let current = ExecutorRunner::<FakeDryRunDevice>::fake_directory_identity_binding(parent)
            .map_err(|_| {
            failure(
                "Dry-run configuration parent is no longer a real directory.",
                "review_parent_changed",
                false,
            )
        })?;
        if current != expected {
            return Err(failure(
                "Dry-run configuration parent identity changed after review.",
                "review_parent_changed",
                false,
            ));
        }
    }

    let name = CString::new(
        target
            .file_name()
            .ok_or_else(|| {
                failure(
                    "Dry-run configuration target name is invalid.",
                    "target_inspection_failed",
                    false,
                )
            })?
            .as_bytes(),
    )
    .map_err(|_| {
        failure(
            "Dry-run configuration target name is invalid.",
            "target_inspection_failed",
            false,
        )
    })?;
    let mut existing = std::mem::MaybeUninit::<libc::stat>::uninit();
    let inspection = unsafe {
        libc::fstatat(
            parent_directory.as_raw_fd(),
            name.as_ptr(),
            existing.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if inspection == 0 {
        return Err(failure(
            "RetroArch configuration target already exists; no bytes were replaced.",
            "blocked_existing_target",
            false,
        ));
    }
    if io::Error::last_os_error().kind() != io::ErrorKind::NotFound {
        return Err(failure(
            "Dry-run configuration target could not be inspected.",
            "target_inspection_failed",
            false,
        ));
    }

    let destination_fd = unsafe {
        libc::openat(
            parent_directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o644,
        )
    };
    if destination_fd < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::AlreadyExists {
            return Err(failure(
                "RetroArch configuration target appeared during simulation; no bytes were replaced.",
                "blocked_existing_target",
                false,
            ));
        }
        return Err(failure(
            "Dry-run configuration target could not be created.",
            "create_failed_no_target_write",
            false,
        ));
    }
    let mut destination_file = unsafe { fs::File::from_raw_fd(destination_fd) };
    let created_identity = destination_file.metadata().ok();
    let write_result = destination_file.write_all(bytes).and_then(|()| {
        let mode_result = unsafe { libc::fchmod(destination_file.as_raw_fd(), 0o644) };
        if mode_result < 0 {
            return Err(io::Error::last_os_error());
        }
        destination_file.sync_all()
    });
    if write_result.is_err() {
        return Err(failure(
            "Dry-run configuration write may be partial; the file was left for inspection.",
            "partial_write_unverified",
            true,
        ));
    }
    if parent_directory.sync_all().is_err() {
        return Err(failure(
            "Dry-run configuration directory synchronization could not be verified.",
            "created_unverified",
            true,
        ));
    }

    let readback_fd = unsafe {
        libc::openat(
            parent_directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if readback_fd < 0 {
        return Err(failure(
            "Dry-run configuration final readback failed.",
            "created_unverified",
            true,
        ));
    }
    let mut readback_file = unsafe { fs::File::from_raw_fd(readback_fd) };
    let readback_identity = readback_file.metadata().ok();
    if !readback_identity
        .as_ref()
        .is_some_and(|metadata| metadata.is_file())
        || !created_identity
            .as_ref()
            .zip(readback_identity.as_ref())
            .is_some_and(|(created, readback)| {
                created.dev() == readback.dev() && created.ino() == readback.ino()
            })
    {
        return Err(failure(
            "Dry-run configuration final target changed before readback.",
            "final_readback_mismatch",
            true,
        ));
    }
    let mut readback = Vec::new();
    if readback_file.read_to_end(&mut readback).is_err() {
        return Err(failure(
            "Dry-run configuration final readback failed.",
            "created_unverified",
            true,
        ));
    }
    if readback != bytes
        || crate::runtime_configuration::sha256_hex(&readback)
            != artifact["sha256"].as_str().unwrap_or_default()
    {
        return Err(failure(
            "Dry-run configuration final readback did not match the reviewed bytes.",
            "final_readback_mismatch",
            true,
        ));
    }

    Ok(qualification_success(
        report("simulated_create_verified", true, true, "not_required"),
        None,
    ))
}

fn next_retroarch_config_write_stage_root(operation_id: &str) -> String {
    format!("/data/local/tmp/emuchef/configuration-write-{operation_id}")
}

fn retroarch_staged_source(stage_root: &str) -> String {
    format!("{stage_root}/retroarch.cfg")
}

/// A terminal status alone cannot prove a successful write. The helper's
/// completion frame must also have verified the reviewed digest and length.
fn configuration_status_can_be_retired(
    binding: &crate::operation_fence::OperationFenceBinding,
    readback: Option<&ConfigurationWriteReadback>,
) -> bool {
    use crate::operation_fence::{OperationFenceOutcome, OperationFencePhase};

    let mut expected = binding.record.clone();
    let Some(target) = &expected.target else {
        return false;
    };
    expected.phase = OperationFencePhase::RemoteQuiescent;
    expected.outcome = Some(match readback {
        None => OperationFenceOutcome::AbortedBeforeWrite,
        Some(readback)
            if readback.operation == target.operation
                && readback.sha256 == target.source_sha256 =>
        {
            OperationFenceOutcome::VerifiedWrite
        }
        Some(_) => return false,
    });
    crate::operation_fence::read(&binding.path).is_ok_and(|current| current == expected)
}

fn cleanup_retroarch_config_write_stage<D: ExecutorDevice>(
    device: &mut D,
    binding: &crate::operation_fence::OperationFenceBinding,
    helper_path: &str,
    verified_readback: Option<&ConfigurationWriteReadback>,
    stage_creation_attempted: bool,
    stage_created: bool,
    helper_may_exist: bool,
) -> Vec<String> {
    let mut warnings = Vec::new();
    if helper_may_exist
        && device
            .copy_commit_cleanup_mutation_helper(helper_path)
            .is_err()
    {
        warnings.push("helper_cleanup_failed".to_string());
    }
    if stage_created {
        let operation_id = &binding.record.operation_id;
        let stage_root = next_retroarch_config_write_stage_root(operation_id);
        if device
            .remove_file(&retroarch_staged_source(&stage_root))
            .is_err()
        {
            warnings.push("staged_source_cleanup_failed".to_string());
        }
        // The helper's status query leaves its record in the staging directory.
        if warnings.is_empty() {
            if configuration_status_can_be_retired(binding, verified_readback) {
                if device
                    .remove_file(&format!("{stage_root}/.operation-{operation_id}.v1"))
                    .is_err()
                {
                    warnings.push("operation_status_cleanup_failed".to_string());
                }
            } else if verified_readback.is_some() {
                warnings.push("operation_fence_reconciliation_incomplete".to_string());
            }
        }
        if device
            .copy_commit_remove_empty_directory(&stage_root)
            .is_err()
        {
            warnings.push("staging_directory_cleanup_failed".to_string());
        }
    } else if stage_creation_attempted {
        warnings.push("staging_directory_cleanup_deferred_creation_uncertain".to_string());
    }
    warnings
}

pub(crate) fn retroarch_config_write_artifact_bytes(artifact: &Value) -> Result<Vec<u8>, String> {
    if artifact.get("type").and_then(Value::as_str) != Some("configuration_artifact")
        || artifact.get("schemaVersion").and_then(Value::as_u64) != Some(1)
    {
        return Err(
            "Frozen RetroArch configuration artifact has an unsupported shape.".to_string(),
        );
    }
    let expected_length = artifact
        .get("byteLength")
        .and_then(Value::as_u64)
        .filter(|length| {
            *length <= crate::runtime_configuration::MAX_RETROARCH_CONFIGURATION_BYTES as u64
        })
        .ok_or_else(|| "Frozen RetroArch configuration length is invalid.".to_string())?;
    let byte_values = artifact
        .get("bytes")
        .and_then(Value::as_array)
        .ok_or_else(|| "Frozen RetroArch configuration bytes are missing.".to_string())?;
    if byte_values.len() as u64 != expected_length {
        return Err("Frozen RetroArch configuration length does not match its bytes.".to_string());
    }
    let bytes = byte_values
        .iter()
        .map(|value| {
            value
                .as_u64()
                .and_then(|byte| u8::try_from(byte).ok())
                .ok_or_else(|| {
                    "Frozen RetroArch configuration contains an invalid byte.".to_string()
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let expected_sha256 = artifact
        .get("sha256")
        .and_then(Value::as_str)
        .filter(|digest| crate::authored_models::is_lowercase_sha256(digest))
        .ok_or_else(|| "Frozen RetroArch configuration digest is invalid.".to_string())?;
    if crate::runtime_configuration::sha256_hex(&bytes) != expected_sha256
        || artifact["sourceIdentity"]["sha256"].as_str() != Some(expected_sha256)
        || artifact["sourceIdentity"]["byteLength"].as_u64() != Some(expected_length)
    {
        return Err(
            "Frozen RetroArch configuration digest does not match its source identity.".to_string(),
        );
    }
    let source_kind = artifact["sourceIdentity"]["kind"]
        .as_str()
        .ok_or_else(|| "Frozen RetroArch configuration source identity is missing.".to_string())?;
    match source_kind {
        "generated" | "uploaded" => {}
        "recovery_original" => {
            let operation_id = artifact["sourceIdentity"]["operationId"]
                .as_str()
                .filter(|operation_id| !operation_id.trim().is_empty());
            if operation_id.is_none()
                || artifact["recoveryOriginalOperationId"].as_str() != operation_id
            {
                return Err("Frozen Recovery Original operation identity is invalid.".to_string());
            }
        }
        _ => {
            return Err(
                "Frozen RetroArch configuration source identity is unsupported.".to_string(),
            );
        }
    }
    Ok(bytes)
}

/// Replaces the prepared configuration payload while retaining its write preconditions.
pub(crate) fn update_retroarch_config_write_artifact_bytes(
    step: &mut ExecutionStep,
    bytes: &[u8],
) -> Result<(), String> {
    let crate::planner::ExecutionParamValue::Literal { value } = step
        .params
        .get_mut("source")
        .ok_or_else(|| "Frozen RetroArch configuration source is missing.".to_string())?
    else {
        return Err("Frozen RetroArch configuration source is not a literal artifact.".to_string());
    };
    retroarch_config_write_artifact_bytes(value)?;
    let digest = crate::runtime_configuration::sha256_hex(bytes);
    value["bytes"] = Value::Array(bytes.iter().map(|byte| Value::from(*byte)).collect());
    value["byteLength"] = Value::from(bytes.len() as u64);
    value["sha256"] = Value::String(digest.clone());
    let source_identity = value
        .get_mut("sourceIdentity")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| "Frozen RetroArch configuration source identity is missing.".to_string())?;
    source_identity.insert("sha256".to_string(), Value::String(digest));
    source_identity.insert("byteLength".to_string(), Value::from(bytes.len() as u64));
    Ok(())
}

pub(crate) fn retroarch_config_write_artifact_for_review(step: &ExecutionStep) -> Option<&Value> {
    let crate::planner::ExecutionParamValue::Literal { value } = step.params.get("source")? else {
        return None;
    };
    (value.get("type").and_then(Value::as_str) == Some("configuration_artifact")).then_some(value)
}

fn has_runtime_output_reference(step: &ExecutionStep) -> bool {
    step.params.values().any(|param| {
        matches!(
            param,
            crate::planner::ExecutionParamValue::Ref { ref_value }
                if ref_value.starts_with("steps.")
        )
    })
}

fn has_runtime_source_output_reference(step: &ExecutionStep) -> bool {
    matches!(
        step.params.get("source"),
        Some(crate::planner::ExecutionParamValue::Ref { ref_value })
            if ref_value.starts_with("steps.")
    )
}

fn has_setup_location_destination_with_runtime_source(
    state: &ExecutionState,
    step: &ExecutionStep,
) -> Result<bool, String> {
    if !has_runtime_source_output_reference(step) {
        return Ok(false);
    }
    let Some(destination) = step.params.get("dest") else {
        return Ok(false);
    };
    if matches!(
        destination,
        crate::planner::ExecutionParamValue::Ref { ref_value }
            if ref_value.starts_with("steps.")
    ) {
        return Ok(false);
    }

    let mut destination_params = OrderedMap::new();
    destination_params.insert("dest".to_string(), destination.clone());
    let resolved = resolve_step_params(state, &destination_params).map_err(|error| {
        format!(
            "copy_files step {} has an invalid destination ({})",
            step.id, error.message
        )
    })?;
    Ok(runtime_value_param(&resolved, "dest")
        .is_ok_and(|value| value.type_name == "setup_location_ref"))
}

fn is_selected_directory_step(
    step: &ExecutionStep,
    params: &OrderedMap<Value>,
) -> Result<bool, String> {
    Ok(copy_commit_destination_kind(step, params)?.is_some())
}

fn copy_commit_destination_kind(
    step: &ExecutionStep,
    params: &OrderedMap<Value>,
) -> Result<Option<CopyCommitDestinationKind>, String> {
    let setup_destination = runtime_value_param(params, "dest")
        .ok()
        .filter(|runtime| runtime.type_name == "setup_location_ref");
    if let Some(setup_destination) = setup_destination {
        if params
            .get("dest_kind")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind != "directory")
        {
            return Err(format!(
                "copy_files step {} Setup Location destination must be a directory",
                step.id
            ));
        }
        let source = runtime_value_param(params, "source").map_err(|error| {
            format!(
                "copy_files step {} has an invalid Setup Location source: {}",
                step.id, error.message
            )
        })?;
        if source.type_name != "directory_path" || source.location.as_deref() != Some("host") {
            return Err(format!(
                "copy_files step {} Setup Location requires one host directory source",
                step.id
            ));
        }
        let source_path = source_path_from_value(&source).map_err(|error| error.message)?;
        let metadata = fs::symlink_metadata(&source_path).map_err(|error| {
            format!(
                "copy_files step {} host directory source is unavailable: {error}",
                step.id
            )
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(format!(
                "copy_files step {} Setup Location source must be one non-symlink host directory",
                step.id
            ));
        }
        let copy_policy = params
            .get("copy_policy")
            .and_then(Value::as_str)
            .unwrap_or("merge");
        CopyCommitOperation::from_legacy_directory_policy(copy_policy)
            .map_err(|error| error.to_string())?;
        if setup_destination.value.as_str().is_none_or(str::is_empty) {
            return Err(format!(
                "copy_files step {} Setup Location reference must resolve to a non-empty ID",
                step.id
            ));
        }
        return Ok(Some(CopyCommitDestinationKind::SetupLocation));
    }

    if params
        .get("dest_kind")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind != "directory")
    {
        return Ok(None);
    }
    let source = match runtime_value_param(params, "source") {
        Ok(source) => source,
        Err(_) => return Ok(None),
    };
    if source.type_name != "directory_path" || source.location.as_deref() != Some("host") {
        return Ok(None);
    }
    let Some(destination) = params.get("dest").and_then(Value::as_str) else {
        return Ok(None);
    };
    let destination_kind = if root_requirements::is_app_private_path(destination) {
        if step.app_id.is_none() {
            return Err(format!(
                "copy_files step {} app-private destination requires an authored App Target",
                step.id
            ));
        }
        CopyCommitDestinationKind::AppTarget
    } else if is_reviewable_shared_device_path(destination) {
        CopyCommitDestinationKind::SharedDevicePath
    } else {
        return Ok(None);
    };
    let source_path = source_path_from_value(&source).map_err(|error| error.message)?;
    if !source_path.is_dir() {
        return Err(format!(
            "copy_files step {} selected destination source must be one existing host directory",
            step.id
        ));
    }
    Ok(Some(destination_kind))
}

fn active_setup_location_binding(
    storage_targets: &[StorageTargetBinding],
    location_id: &str,
    plan: &ExecutionPlan,
) -> Result<StorageTargetBinding, String> {
    let mut matches = storage_targets
        .iter()
        .filter(|binding| binding.id == location_id);
    let binding = matches
        .next()
        .ok_or_else(|| "active Setup Location binding is missing".to_string())?;
    if matches.next().is_some() {
        return Err("active Setup Location binding is duplicated".to_string());
    }
    binding.validate()?;
    if plan
        .device_plan
        .as_ref()
        .is_none_or(|device_plan| device_plan.id != binding.device_plan)
    {
        return Err("active Setup Location belongs to another Device Plan".to_string());
    }
    Ok(binding.clone())
}

/// Structured internal identity keeps valid path characters separate from device metadata.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CopyCommitPathBinding {
    canonical_path: String,
    parent_identity: String,
    selected_identity: String,
}

pub(crate) fn canonical_path_from_binding(value: &str) -> Result<PathBuf, String> {
    let canonical = canonical_path_binding_text(value)?;
    canonical_path_from_scope(&canonical)
}

pub(crate) fn canonical_android_path_from_binding(value: &str) -> Result<String, String> {
    let canonical = canonical_path_binding_text(value)?;
    copy_commit::validate_android_destination(&canonical)
        .map_err(|_| "selected Android path canonical identity is invalid".to_string())?;
    Ok(canonical)
}

pub(crate) fn canonical_android_destination_path(value: &str) -> Result<String, String> {
    let canonical = canonical_shared_destination_alias(value);
    copy_commit::validate_android_destination(&canonical)
        .map_err(|_| "Android destination path is invalid".to_string())?;
    Ok(canonical)
}

fn canonical_shared_destination_alias(destination: &str) -> String {
    for (alias, target) in [
        ("/sdcard", "/storage/emulated/0"),
        ("/storage/self/primary", "/storage/emulated/0"),
    ] {
        if destination == alias {
            return target.to_string();
        }
        if let Some(suffix) = destination
            .strip_prefix(alias)
            .filter(|suffix| suffix.starts_with('/'))
        {
            return format!("{target}{suffix}");
        }
    }
    destination.to_string()
}

/// Joins validated Android device components without host path semantics.
pub(crate) fn android_path_child(root: &str, relative: &str) -> Result<String, String> {
    copy_commit::android_child(root, relative)
        .map_err(|_| "Android path components are invalid".to_string())
}

fn canonical_path_binding_text(value: &str) -> Result<String, String> {
    let canonical = match serde_json::from_str::<CopyCommitPathBinding>(value) {
        Ok(binding) => {
            if binding.parent_identity.is_empty() || binding.selected_identity.is_empty() {
                return Err("selected path has incomplete identity".to_string());
            }
            binding.canonical_path
        }
        Err(_) => legacy_canonical_path(value)?,
    };
    Ok(canonical)
}

fn legacy_canonical_path(value: &str) -> Result<String, String> {
    let Some((canonical, identity_fields)) = value.split_once("|parent:") else {
        return Ok(value.to_string());
    };
    let Some((parent_identity, selected_identity)) = identity_fields.split_once("|selected:")
    else {
        return Err("selected path has incomplete identity".to_string());
    };
    if canonical.is_empty()
        || parent_identity.is_empty()
        || selected_identity.is_empty()
        || selected_identity.contains('|')
    {
        return Err("selected path has incomplete identity".to_string());
    }
    Ok(canonical.to_string())
}

pub(crate) fn canonical_path_from_scope(value: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(value);
    if !path.is_absolute() {
        return Err("selected path canonical identity is not absolute".to_string());
    }
    Ok(path)
}

pub(crate) fn path_binding_private_values(value: &str) -> Vec<String> {
    let mut private_values = vec![value.to_string()];
    match serde_json::from_str::<CopyCommitPathBinding>(value) {
        Ok(binding) => private_values.extend([
            binding.canonical_path,
            binding.parent_identity,
            binding.selected_identity,
        ]),
        Err(_) => private_values.extend(value.split('|').map(ToString::to_string)),
    }
    private_values
}

#[cfg(test)]
mod canonical_path_from_binding_tests {
    use super::{
        canonical_android_path_from_binding, canonical_path_from_binding, canonical_path_from_scope,
    };

    #[test]
    fn canonical_path_binding_preserves_pipe_characters_in_the_path() {
        let canonical_path = "/storage/ABCD-1234/Games|Retro";
        let binding = serde_json::json!({
            "canonicalPath": canonical_path,
            "parentIdentity": "253:102",
            "selectedIdentity": "253:103",
        })
        .to_string();

        assert_eq!(
            canonical_android_path_from_binding(&binding).unwrap(),
            canonical_path,
        );
    }

    #[test]
    fn canonical_host_path_binding_keeps_native_filesystem_paths() {
        let host_path = tempfile::tempdir().unwrap();
        let binding = serde_json::json!({
            "canonicalPath": host_path.path().to_string_lossy(),
            "parentIdentity": "host-parent",
            "selectedIdentity": "host-selected",
        })
        .to_string();

        assert_eq!(
            canonical_path_from_binding(&binding).unwrap(),
            host_path.path(),
        );
    }

    #[test]
    fn canonical_scope_keeps_native_host_path_rules() {
        let android_scope = "/storage/emulated/0/ROM Library";
        #[cfg(windows)]
        assert!(canonical_path_from_scope(android_scope).is_err());
        #[cfg(not(windows))]
        assert_eq!(
            canonical_path_from_scope(android_scope).unwrap(),
            std::path::PathBuf::from(android_scope),
        );
    }

    #[test]
    fn shared_writer_scope_keeps_native_path_admission() {
        use super::copy_commit::{
            CopyCommitOperation, CopyCommitRequest, ExecutionCopyCommitSnapshot,
        };

        let source = tempfile::tempdir().unwrap();
        let fake_root = tempfile::tempdir().unwrap();
        let request = CopyCommitRequest::reviewed_shared_directory(
            source.path(),
            fake_root.path(),
            "/sdcard/ROM Library",
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();
        let snapshot = ExecutionCopyCommitSnapshot::from_request("copy", source.path(), &request);
        let shared_scope = super::active_copy_writer_scope(&snapshot);
        let native_root = fake_root.path().canonicalize().unwrap();
        let local_scope = super::canonical_shared_destination(native_root.to_str().unwrap());
        if cfg!(windows) {
            assert!(shared_scope.is_err());
            assert!(local_scope.is_err());
        } else {
            assert_eq!(
                shared_scope.unwrap(),
                std::path::Path::new("/storage/emulated/0/ROM Library")
            );
            assert_eq!(local_scope.unwrap(), native_root);
        }
    }

    #[test]
    fn android_canonical_path_is_validated_as_a_posix_path() {
        let binding = serde_json::json!({
            "canonicalPath": "/storage/emulated/0/ROM Library/Handheld Games",
            "parentIdentity": "android-parent",
            "selectedIdentity": "android-selected",
        })
        .to_string();

        assert_eq!(
            canonical_android_path_from_binding(&binding).unwrap(),
            "/storage/emulated/0/ROM Library/Handheld Games",
        );
        for invalid in [
            "/storage/emulated/../0",
            "C:/storage/emulated/0",
            "/storage/emulated/0\\Games",
        ] {
            let binding = serde_json::json!({
                "canonicalPath": invalid,
                "parentIdentity": "android-parent",
                "selectedIdentity": "android-selected",
            })
            .to_string();
            assert!(
                canonical_android_path_from_binding(&binding).is_err(),
                "{invalid:?}"
            );
        }
    }
}

fn verify_setup_destination_precondition_with_device<D: ExecutorDevice>(
    device: &mut D,
    binding: &StorageTargetBinding,
    precondition: &SetupDestinationPrecondition,
) -> Result<(), String> {
    device
        .copy_commit_verify_setup_location(binding)
        .map_err(|error| error.message)?;
    let components = binding.relative_path.split('/').collect::<Vec<_>>();
    if precondition.missing_components.len() > components.len() {
        return Err("Setup Location creation precondition is inconsistent".to_string());
    }
    let existing_count = components.len() - precondition.missing_components.len();
    if components[existing_count..]
        .iter()
        .copied()
        .ne(precondition.missing_components.iter().map(String::as_str))
    {
        return Err(
            "Setup Location missing components do not match the reviewed destination".to_string(),
        );
    }
    let expected_anchor = if existing_count == 0 {
        binding.mount_root.clone()
    } else {
        copy_commit::android_child(&binding.mount_root, &components[..existing_count].join("/"))
            .map_err(|_| "Setup Location creation precondition is inconsistent".to_string())?
    };
    if expected_anchor != precondition.existing_anchor_path
        || !device
            .path_is_dir(&precondition.existing_anchor_path)
            .map_err(|error| error.message)?
    {
        return Err("Setup Location creation anchor changed after review".to_string());
    }
    if precondition.existing_anchor_path != binding.mount_root
        && device
            .copy_commit_path_is_symlink(&precondition.existing_anchor_path)
            .map_err(|error| error.message)?
    {
        return Err("Setup Location creation anchor is a symbolic link".to_string());
    }
    if device
        .copy_commit_path_binding(&precondition.existing_anchor_path)
        .map_err(|error| error.message)?
        != precondition.existing_anchor_binding
    {
        return Err("Setup Location creation anchor identity changed after review".to_string());
    }
    let canonical_root = canonical_android_path_from_binding(
        &device
            .copy_commit_path_binding(&binding.mount_root)
            .map_err(|error| error.message)?,
    )?;
    let canonical_scope = copy_commit::android_child(&canonical_root, &binding.relative_path)
        .map_err(|_| "Setup Location canonical destination changed after review".to_string())?;
    if canonical_scope != precondition.canonical_scope {
        return Err("Setup Location canonical destination changed after review".to_string());
    }
    let mut missing_path = precondition.existing_anchor_path.clone();
    for component in &precondition.missing_components {
        missing_path = copy_commit::android_child(&missing_path, component)
            .map_err(|_| "Setup Location creation precondition changed after review".to_string())?;
        if device
            .copy_commit_path_exists(&missing_path)
            .map_err(|error| error.message)?
            || device
                .copy_commit_path_is_symlink(&missing_path)
                .map_err(|error| error.message)?
        {
            return Err("Setup Location creation precondition changed after review".to_string());
        }
    }
    Ok(())
}

fn inspect_android_setup_destination<D: ExecutorDevice>(
    device: &mut D,
    binding: &StorageTargetBinding,
) -> Result<(SetupDestinationPrecondition, Vec<CopyManifestEntry>), String> {
    binding.validate()?;
    device
        .copy_commit_verify_setup_location(binding)
        .map_err(|error| error.message)?;
    let root_binding = device
        .copy_commit_path_binding(&binding.mount_root)
        .map_err(|error| error.message)?;
    let canonical_root = canonical_android_path_from_binding(&root_binding)?;
    if !device
        .path_is_dir(&binding.mount_root)
        .map_err(|error| error.message)?
    {
        return Err("Setup Location volume root is not an accessible directory".to_string());
    }

    let components = binding.relative_path.split('/').collect::<Vec<_>>();
    let mut lexical_path = binding.mount_root.clone();
    let mut canonical_path = canonical_root;
    let mut existing_anchor_path = binding.mount_root.clone();
    let mut existing_anchor_binding = root_binding;
    let mut missing_components = Vec::new();
    let mut found_missing = false;
    for (index, component) in components.iter().enumerate() {
        lexical_path = copy_commit::android_child(&lexical_path, component)
            .map_err(|_| "Setup Location destination path is invalid".to_string())?;
        canonical_path = copy_commit::android_child(&canonical_path, component)
            .map_err(|_| "Setup Location canonical destination is invalid".to_string())?;
        let path = lexical_path.as_str();
        let is_symlink = device
            .copy_commit_path_is_symlink(path)
            .map_err(|error| error.message)?;
        let exists = device
            .copy_commit_path_exists(path)
            .map_err(|error| error.message)?;
        if is_symlink {
            return Err("Setup Location destination contains a symbolic link".to_string());
        }
        if found_missing || !exists {
            if exists {
                return Err("Setup Location destination is discontinuous".to_string());
            }
            found_missing = true;
            missing_components.push((*component).to_string());
            continue;
        }
        if !device.path_is_dir(path).map_err(|error| error.message)? {
            return Err(
                "Setup Location destination contains a non-directory component".to_string(),
            );
        }
        let path_binding = device
            .copy_commit_path_binding(path)
            .map_err(|error| error.message)?;
        if canonical_android_path_from_binding(&path_binding)? != canonical_path {
            return Err("Setup Location destination escaped its reviewed volume".to_string());
        }
        existing_anchor_path = lexical_path.clone();
        existing_anchor_binding = path_binding;
        if index + 1 == components.len() {
            found_missing = false;
        }
    }
    let precondition = SetupDestinationPrecondition {
        canonical_scope: canonical_path,
        existing_anchor_path,
        existing_anchor_binding,
        missing_components,
    };
    verify_setup_destination_precondition_with_device(device, binding, &precondition)?;
    let destination_manifest = if precondition.missing_components.is_empty() {
        let destination = binding
            .destination_path()
            .map_err(|_| "Setup Location destination path is invalid".to_string())?;
        device
            .copy_commit_tree_manifest(&destination)
            .map_err(|error| error.message)?
    } else {
        Vec::new()
    };
    Ok((precondition, destination_manifest))
}

#[cfg(test)]
mod android_setup_destination_path_tests {
    use super::copy_commit::CopyManifestEntry;
    use super::{
        copy_commit, inspect_android_setup_destination, DeviceOperationError, ExecutorDevice,
        PermissionOperation, StorageTargetBinding, StorageTargetVolumeKind,
    };
    use std::collections::{HashMap, HashSet};
    use std::path::Path;

    #[derive(Debug, Default)]
    struct AndroidPathDevice {
        existing_paths: HashSet<String>,
        directories: HashSet<String>,
        symlinks: HashSet<String>,
        canonical_paths: HashMap<String, String>,
        inspected_paths: Vec<String>,
    }

    impl AndroidPathDevice {
        fn binding(&self, path: &str) -> Result<String, DeviceOperationError> {
            let canonical_path = self
                .canonical_paths
                .get(path)
                .map(String::as_str)
                .unwrap_or(path);
            Ok(serde_json::json!({
                "canonicalPath": canonical_path,
                "parentIdentity": format!("parent:{path}"),
                "selectedIdentity": format!("selected:{path}"),
            })
            .to_string())
        }

        fn record(&mut self, path: &str) {
            self.inspected_paths.push(path.to_string());
        }

        fn unsupported() -> DeviceOperationError {
            DeviceOperationError::other("unexpected operation in Android path test")
        }
    }

    impl ExecutorDevice for AndroidPathDevice {
        fn install_apk(&mut self, _: &Path, _: bool) -> Result<(), DeviceOperationError> {
            Err(Self::unsupported())
        }

        fn push(&mut self, _: &Path, _: &str, _: bool) -> Result<(), DeviceOperationError> {
            Err(Self::unsupported())
        }

        fn mkdir_p(&mut self, _: &str) -> Result<(), DeviceOperationError> {
            Err(Self::unsupported())
        }

        fn remove_file(&mut self, _: &str) -> Result<(), DeviceOperationError> {
            Err(Self::unsupported())
        }

        fn remove_tree(&mut self, _: &str) -> Result<(), DeviceOperationError> {
            Err(Self::unsupported())
        }

        fn copy_on_device(
            &mut self,
            _: &str,
            _: &str,
            _: bool,
            _: bool,
        ) -> Result<(), DeviceOperationError> {
            Err(Self::unsupported())
        }

        fn package_installed(&mut self, _: &str) -> Result<bool, DeviceOperationError> {
            Err(Self::unsupported())
        }

        fn path_exists(&mut self, path: &str) -> Result<bool, DeviceOperationError> {
            self.record(path);
            Ok(self.existing_paths.contains(path) || self.directories.contains(path))
        }

        fn path_is_dir(&mut self, path: &str) -> Result<bool, DeviceOperationError> {
            self.record(path);
            Ok(self.directories.contains(path))
        }

        fn apply_permission_operation(
            &mut self,
            _: PermissionOperation,
        ) -> Result<(), DeviceOperationError> {
            Err(Self::unsupported())
        }

        fn launch_app(&mut self, _: &str, _: Option<&str>) -> Result<(), DeviceOperationError> {
            Err(Self::unsupported())
        }

        fn force_stop_app(&mut self, _: &str) -> Result<(), DeviceOperationError> {
            Err(Self::unsupported())
        }

        fn copy_commit_tree_manifest(
            &mut self,
            path: &str,
        ) -> Result<Vec<CopyManifestEntry>, DeviceOperationError> {
            self.record(path);
            Ok(Vec::new())
        }

        fn copy_commit_path_binding(&mut self, path: &str) -> Result<String, DeviceOperationError> {
            self.record(path);
            self.binding(path)
        }

        fn copy_commit_path_is_symlink(
            &mut self,
            path: &str,
        ) -> Result<bool, DeviceOperationError> {
            self.record(path);
            Ok(self.symlinks.contains(path))
        }

        fn copy_commit_verify_setup_location(
            &mut self,
            _: &StorageTargetBinding,
        ) -> Result<(), DeviceOperationError> {
            Ok(())
        }
    }

    fn binding(relative_path: &str) -> StorageTargetBinding {
        StorageTargetBinding {
            id: "rom-library".to_string(),
            device_plan: "konkr-pocket-advance".to_string(),
            session_epoch: 7,
            name: "ROM Library".to_string(),
            relative_path: relative_path.to_string(),
            volume_handle: "1".repeat(32),
            volume_kind: StorageTargetVolumeKind::InternalShared,
            mount_root: "/storage/emulated/0".to_string(),
            volume_identity: "2".repeat(32),
            volume_continuity: "3".repeat(32),
            observation_token: "4".repeat(32),
        }
    }

    fn device_with_directories(paths: &[&str]) -> AndroidPathDevice {
        let mut device = AndroidPathDevice::default();
        for path in paths {
            device.directories.insert((*path).to_string());
        }
        device
    }

    #[test]
    fn nested_android_destination_resolves_with_posix_components_and_spaces() {
        let binding = binding("ROM Library/Handheld Games/Set A/Disc 1");
        let destination = binding.destination_path().unwrap();
        let mut device = device_with_directories(&[
            "/storage/emulated/0",
            "/storage/emulated/0/ROM Library",
            "/storage/emulated/0/ROM Library/Handheld Games",
            "/storage/emulated/0/ROM Library/Handheld Games/Set A",
            "/storage/emulated/0/ROM Library/Handheld Games/Set A/Disc 1",
        ]);

        let (precondition, _) = inspect_android_setup_destination(&mut device, &binding).unwrap();

        assert_eq!(
            destination,
            "/storage/emulated/0/ROM Library/Handheld Games/Set A/Disc 1"
        );
        assert_eq!(precondition.canonical_scope, destination);
        assert_eq!(precondition.existing_anchor_path, destination);
        assert!(precondition.missing_components.is_empty());
        assert!(device
            .inspected_paths
            .iter()
            .all(|path| !path.contains('\\')));
    }

    #[test]
    fn missing_android_components_keep_the_existing_anchor_and_fail_when_created_early() {
        let binding = binding("ROM Library/Handheld Games/Set A/Disc 1");
        let mut device = device_with_directories(&[
            "/storage/emulated/0",
            "/storage/emulated/0/ROM Library",
            "/storage/emulated/0/ROM Library/Handheld Games",
        ]);

        let (precondition, _) = inspect_android_setup_destination(&mut device, &binding).unwrap();

        assert_eq!(
            precondition.canonical_scope,
            "/storage/emulated/0/ROM Library/Handheld Games/Set A/Disc 1"
        );
        assert_eq!(
            precondition.existing_anchor_path,
            "/storage/emulated/0/ROM Library/Handheld Games"
        );
        assert_eq!(precondition.missing_components, ["Set A", "Disc 1"]);
        copy_commit::AndroidCopyCommitDevice::verify_setup_destination_precondition(
            &mut device,
            &binding,
            &precondition,
        )
        .expect("the Android adapter should accept the reviewed absent components");

        device
            .existing_paths
            .insert("/storage/emulated/0/ROM Library/Handheld Games/Set A".to_string());
        assert!(
            copy_commit::AndroidCopyCommitDevice::verify_setup_destination_precondition(
                &mut device,
                &binding,
                &precondition,
            )
            .is_err()
        );
    }

    #[test]
    fn android_setup_directory_preserves_device_scope_in_ordered_review() {
        use super::copy_commit::{
            prepare_ordered_copy_projections, CopyCommitOperation, CopyCommitRequest,
            ExecutionCopyCommitSnapshot,
        };
        use super::setup_location_writer_tests::recipe_steps_for_snapshots;

        let binding = binding("ROM Library/Disc 1");
        let mut device = device_with_directories(&["/storage/emulated/0"]);
        device.canonical_paths.insert(
            binding.mount_root.clone(),
            "/mnt/user/0/primary".to_string(),
        );
        let (precondition, manifest) =
            inspect_android_setup_destination(&mut device, &binding).unwrap();
        let source = tempfile::tempdir().unwrap();
        let fake_root = tempfile::tempdir().unwrap();
        let request = CopyCommitRequest::reviewed_setup_directory(
            source.path(),
            fake_root.path(),
            binding,
            precondition,
            CopyCommitOperation::AddUpdate,
            manifest,
        )
        .unwrap();
        let mut snapshots = [ExecutionCopyCommitSnapshot::from_request(
            "copy-roms",
            source.path(),
            &request,
        )];
        let steps = recipe_steps_for_snapshots(&snapshots, &["recipe.roms"]);
        prepare_ordered_copy_projections(&steps, &mut snapshots).unwrap();
        let scope = super::active_copy_writer_scope(&snapshots[0]).unwrap();
        assert_eq!(scope, Path::new("/mnt/user/0/primary/ROM Library/Disc 1"));
        assert_eq!(
            super::setup_destination_precondition_missing_paths(&snapshots[0], &scope).unwrap(),
            [
                Path::new("/mnt/user/0/primary/ROM Library"),
                scope.as_path()
            ]
        );

        for invalid in [
            r"C:\outside\ROM Library\Disc 1",
            "/outside/../ROM Library/Disc 1",
        ] {
            snapshots[0]
                .setup_destination_precondition
                .as_mut()
                .unwrap()
                .canonical_scope = invalid.to_string();
            assert!(prepare_ordered_copy_projections(&steps, &mut snapshots).is_err());
        }
    }

    #[test]
    fn android_destination_rejects_host_syntax_and_canonical_escape() {
        for relative_path in ["../outside", "C:/host", "ROM Library\\Games"] {
            let binding = binding(relative_path);
            let mut device = AndroidPathDevice::default();
            assert!(
                inspect_android_setup_destination(&mut device, &binding).is_err(),
                "{relative_path:?}"
            );
        }

        let binding = binding("ROM Library/Handheld Games");
        let mut device =
            device_with_directories(&["/storage/emulated/0", "/storage/emulated/0/ROM Library"]);
        device.canonical_paths.insert(
            "/storage/emulated/0/ROM Library".to_string(),
            "/storage/emulated/0-escaped/ROM Library".to_string(),
        );
        let error = inspect_android_setup_destination(&mut device, &binding).unwrap_err();
        assert!(error.contains("escaped its reviewed volume"), "{error}");
    }
}

fn writer_effects_change_reviewed_scope(
    effects: &[WriterEffect],
    creation_paths: &[PathBuf],
    reviewed_scope: &Path,
) -> bool {
    let effect_changes_scope = |path: &Path| {
        path == reviewed_scope
            || path.starts_with(reviewed_scope)
            || reviewed_scope.starts_with(path)
    };

    effects.iter().any(|effect| match effect {
        WriterEffect::EnsureDirectory(_) => false,
        WriterEffect::WriteFile(path)
        | WriterEffect::DeleteFile(path)
        | WriterEffect::DeleteDirectory(path) => effect_changes_scope(path),
    }) || creation_paths.iter().any(|path| effect_changes_scope(path))
}

fn active_removable_volume_roots(
    snapshots: &[ExecutionCopyCommitSnapshot],
) -> Result<Vec<String>, String> {
    snapshots
        .iter()
        .filter(|snapshot| snapshot.destination_kind == CopyCommitDestinationKind::SetupLocation)
        .filter_map(|snapshot| snapshot.setup_location_binding.as_ref())
        .filter(|binding| binding.volume_kind == StorageTargetVolumeKind::RemovableSd)
        .map(|binding| {
            binding.validate()?;
            let volume_id = binding
                .mount_root
                .strip_prefix("/storage/")
                .ok_or_else(|| "Setup Location removable volume root is invalid".to_string())?;
            Ok(volume_id.to_string())
        })
        .collect()
}

/// Tracks the reviewed effects and paths for one active copy writer.
type ActiveCopyWriter = (String, Vec<WriterEffect>, Vec<PathBuf>, Vec<PathBuf>);
/// Tracks the destination scope and created paths for one active extraction.
type ActiveExtractWriter = (String, PathBuf, Vec<PathBuf>);

/// Checks unreviewed copy and extraction effects against reviewed destination writers.
/// Plans without a selected-tree destination keep the existing legacy execution path.
fn validate_unreviewed_legacy_shared_copy_writers<D: ExecutorDevice>(
    device: &mut D,
    fake_device_root: &Path,
    plan: &ExecutionPlan,
    snapshots: &[ExecutionCopyCommitSnapshot],
) -> Result<(), String> {
    if snapshots.is_empty() {
        return Ok(());
    }

    let removable_volume_roots = active_removable_volume_roots(snapshots)?;
    let mut active: Vec<ActiveCopyWriter> = Vec::new();
    let mut reviewed_copy_scopes: Vec<(usize, String, PathBuf)> = Vec::new();
    let mut reviewed_app_target_scopes = Vec::new();
    for snapshot in snapshots
        .iter()
        .filter(|snapshot| snapshot.destination_kind == CopyCommitDestinationKind::AppTarget)
    {
        reviewed_app_target_scopes.push(canonical_active_writer_scope(
            active_copy_writer_scope(snapshot)?,
            &removable_volume_roots,
        )?);
    }
    for snapshot in snapshots {
        let scope = canonical_active_writer_scope(
            active_copy_writer_scope(snapshot)?,
            &removable_volume_roots,
        )?;
        // Fake legacy writers report native paths under the configured sandbox.
        let scope = if snapshot.destination_kind == CopyCommitDestinationKind::SetupLocation
            && device.uses_fake_copy_commit_adapter()
        {
            canonical_fake_device_path(fake_device_root, &scope)?.0
        } else {
            scope
        };
        let (effects, creations) = copy_writer_effects(snapshot, &scope)?;
        let missing_precondition_paths =
            setup_destination_precondition_missing_paths(snapshot, &scope)?;
        let step_index = plan
            .steps
            .iter()
            .position(|step| step.id == snapshot.step_id)
            .ok_or_else(|| "copy snapshot has no execution step".to_string())?;
        reviewed_copy_scopes.push((step_index, snapshot.step_id.clone(), scope.clone()));
        active.push((
            snapshot.step_id.clone(),
            effects,
            creations,
            missing_precondition_paths,
        ));
    }

    let state = ExecutionState::from_plan(plan);
    let mut active_extract_writers: Vec<(String, PathBuf, Vec<PathBuf>)> = Vec::new();
    for (step_index, step) in plan
        .steps
        .iter()
        .enumerate()
        .filter(|(_, step)| matches!(step.type_name.as_str(), "copy_files" | "extract_archive"))
    {
        if step.type_name == "extract_archive" {
            let mut extraction_mode_params = OrderedMap::new();
            if let Some(extract_on) = step.params.get("extract_on") {
                extraction_mode_params.insert("extract_on".to_string(), extract_on.clone());
            }
            let resolved_mode = resolve_step_params(&state, &extraction_mode_params)
                .map_err(|error| error.message)?;
            if resolved_mode
                .get("extract_on")
                .and_then(Value::as_str)
                .unwrap_or("host")
                != "device"
            {
                continue;
            }
            let mut destination_params = OrderedMap::new();
            if let Some(destination) = step.params.get("dest") {
                destination_params.insert("dest".to_string(), destination.clone());
            }
            let resolved_destination =
                resolve_step_params(&state, &destination_params).map_err(|error| error.message)?;
            let destination = resolved_destination
                .get("dest")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    format!(
                        "active reviewed copy plan has an unresolved device extract destination in step {}",
                        step.id
                    )
                })?;
            let normalized_destination =
                canonical_active_writer_destination(destination, &removable_volume_roots)?;
            if root_requirements::is_app_private_path(&normalized_destination) {
                let (scope, creations) = canonical_device_path_for_collision(
                    device,
                    fake_device_root,
                    &normalized_destination,
                )?;
                let scope = canonical_active_writer_scope(scope, &removable_volume_roots)?;
                if reviewed_app_target_scopes
                    .iter()
                    .any(|reviewed_scope| paths_overlap(reviewed_scope, &scope))
                {
                    return Err(format!(
                        "active device extract destination in step {} overlaps a reviewed App Target and cannot be projected safely",
                        step.id
                    ));
                }
                let creations = canonical_active_writer_paths(creations, &removable_volume_roots)?;
                check_unreviewed_extract_writer_scope(
                    &step.id,
                    &scope,
                    &creations,
                    &active,
                    &active_extract_writers,
                )?;
                active_extract_writers.push((step.id.clone(), scope, creations));
                continue;
            }
            if !is_reviewable_shared_device_path(&normalized_destination) {
                return Err(format!(
                    "active reviewed copy plan has an unreviewed device extract destination in step {}",
                    step.id
                ));
            }
            let (scope, creations) = canonical_device_path_for_collision(
                device,
                fake_device_root,
                &normalized_destination,
            )?;
            let scope = canonical_active_writer_scope(scope, &removable_volume_roots)?;
            let creations = canonical_active_writer_paths(creations, &removable_volume_roots)?;
            check_unreviewed_extract_writer_scope(
                &step.id,
                &scope,
                &creations,
                &active,
                &active_extract_writers,
            )?;
            active_extract_writers.push((step.id.clone(), scope, creations));
            continue;
        }
        if snapshots.iter().any(|snapshot| snapshot.step_id == step.id) {
            continue;
        }
        let Some(destination_parameter) = step.params.get("dest") else {
            continue;
        };
        if matches!(
            destination_parameter,
            crate::planner::ExecutionParamValue::Ref { ref_value }
                if ref_value.starts_with("steps.")
        ) {
            return Err(format!(
                "active reviewed copy plan has unresolved copy destination in step {}",
                step.id
            ));
        }

        let mut destination_params = OrderedMap::new();
        destination_params.insert("dest".to_string(), destination_parameter.clone());
        if let Some(destination_kind) = step.params.get("dest_kind") {
            destination_params.insert("dest_kind".to_string(), destination_kind.clone());
        }
        let resolved_destination =
            resolve_step_params(&state, &destination_params).map_err(|error| error.message)?;
        let destination_value = &resolved_destination["dest"];
        if destination_value.get("type").and_then(Value::as_str) == Some("setup_location_ref") {
            return Err(format!(
                "active Setup Location plan has an unreviewed Setup Location writer in step {}",
                step.id
            ));
        }
        let Some(destination) = destination_value.as_str() else {
            continue;
        };
        if !Path::new(destination).is_absolute() {
            continue;
        }
        // Canonicalize before deciding this writer is outside the reviewable
        // destination set. Path components collapse repeated and trailing
        // separators, matching the destination scope used by copy_files.
        let normalized_destination =
            canonical_active_writer_destination(destination, &removable_volume_roots)?;
        if !root_requirements::is_app_private_path(&normalized_destination)
            && !is_reviewable_shared_device_path(&normalized_destination)
        {
            return Err(format!(
                "active reviewed copy plan has an unreviewed legacy copy destination in step {}",
                step.id
            ));
        }
        let destination = normalized_destination.as_str();

        let source_is_deferred = has_runtime_source_output_reference(step);
        let resolved_params = if source_is_deferred {
            resolved_destination.clone()
        } else {
            resolve_step_params(&state, &step.params).map_err(|error| error.message)?
        };
        let destination_kind = resolved_params.get("dest_kind").and_then(Value::as_str);
        if source_is_deferred {
            let mut effects = Vec::new();
            let mut creations = Vec::new();
            if destination_kind == Some("file") {
                let (scope, _) =
                    canonical_device_path_for_collision(device, fake_device_root, destination)?;
                let scope = canonical_active_writer_scope(scope, &removable_volume_roots)?;
                effects.push(WriterEffect::WriteFile(scope));
                if let Some(parent) = Path::new(destination).parent() {
                    if parent != Path::new("/") {
                        add_legacy_directory_effect(
                            device,
                            fake_device_root,
                            &parent.to_string_lossy(),
                            &mut effects,
                            &mut creations,
                        )?;
                    }
                }
            } else {
                let scope = add_legacy_directory_effect(
                    device,
                    fake_device_root,
                    destination,
                    &mut effects,
                    &mut creations,
                )?;
                effects.push(WriterEffect::DeleteDirectory(scope));
            }
            let effects = canonical_active_writer_effects(effects, &removable_volume_roots)?;
            let creations = canonical_active_writer_paths(creations, &removable_volume_roots)?;
            check_unreviewed_writer_effects(
                &step.id,
                &effects,
                &creations,
                &active,
                &active_extract_writers,
                step_index,
                &reviewed_copy_scopes,
            )?;
            active.push((step.id.clone(), effects, creations, Vec::new()));
            continue;
        }
        let source =
            runtime_value_param(&resolved_params, "source").map_err(|error| error.message)?;
        let is_reviewable_device_source =
            matches!(source.type_name.as_str(), "file_path" | "path_list")
                && source.location.as_deref() == Some("device");
        if source.location.as_deref() != Some("host") && !is_reviewable_device_source {
            continue;
        }
        let copy_policy = resolved_params
            .get("copy_policy")
            .and_then(Value::as_str)
            .unwrap_or("merge");
        let mut effects = Vec::new();
        let mut creations = Vec::new();

        match source.type_name.as_str() {
            "file_path" => {
                let source_path = source_path_from_value(&source).map_err(|error| error.message)?;
                let basename = source_path
                    .file_name()
                    .ok_or_else(|| format!("copy_files step {} has no source filename", step.id))?;
                let destination_is_directory = match destination_kind {
                    Some("file") => false,
                    Some("directory") => true,
                    _ => device
                        .path_is_dir(destination)
                        .map_err(|error| error.message)?,
                };
                if destination_kind == Some("file")
                    && device
                        .path_is_dir(destination)
                        .map_err(|error| error.message)?
                {
                    return Err(format!(
                        "copy_files step {} exact file destination is a directory",
                        step.id
                    ));
                }
                let (destination_path, missing_destination_directories) =
                    canonical_device_path_for_collision(device, fake_device_root, destination)?;
                let target = if destination_is_directory {
                    destination_path.join(basename)
                } else {
                    destination_path.clone()
                };
                if copy_policy == "replace" {
                    effects.push(WriterEffect::DeleteFile(target.clone()));
                }
                effects.push(WriterEffect::WriteFile(target));
                if !destination_is_directory {
                    if let Some(parent) = Path::new(destination).parent() {
                        if parent != Path::new("/") {
                            add_legacy_directory_effect(
                                device,
                                fake_device_root,
                                &parent.to_string_lossy(),
                                &mut effects,
                                &mut creations,
                            )?;
                        }
                    }
                } else {
                    for path in missing_destination_directories {
                        effects.push(WriterEffect::EnsureDirectory(path.clone()));
                        creations.push(path);
                    }
                }
            }
            "path_list" => {
                if destination_kind == Some("file") || copy_policy == "replace" {
                    continue;
                }
                let paths = source
                    .value
                    .as_array()
                    .and_then(|values| values.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
                    .ok_or_else(|| {
                        format!("copy_files step {} has an invalid path list", step.id)
                    })?;
                let destination_path = add_legacy_directory_effect(
                    device,
                    fake_device_root,
                    destination,
                    &mut effects,
                    &mut creations,
                )?;
                for path in paths {
                    let basename = Path::new(path).file_name().ok_or_else(|| {
                        format!("copy_files step {} has a path without a filename", step.id)
                    })?;
                    effects.push(WriterEffect::WriteFile(destination_path.join(basename)));
                }
            }
            "directory_path" => {
                return Err(format!(
                    "active reviewed copy plan has an unreviewed directory writer in step {}",
                    step.id
                ));
            }
            _ => continue,
        }

        let effects = canonical_active_writer_effects(effects, &removable_volume_roots)?;
        let creations = canonical_active_writer_paths(creations, &removable_volume_roots)?;
        if effects.is_empty() {
            continue;
        }
        check_unreviewed_writer_effects(
            &step.id,
            &effects,
            &creations,
            &active,
            &active_extract_writers,
            step_index,
            &reviewed_copy_scopes,
        )?;
        active.push((step.id.clone(), effects, creations, Vec::new()));
    }
    Ok(())
}

fn check_unreviewed_writer_effects(
    step_id: &str,
    effects: &[WriterEffect],
    creations: &[PathBuf],
    active: &[ActiveCopyWriter],
    active_extract_writers: &[ActiveExtractWriter],
    step_index: usize,
    reviewed_copy_scopes: &[(usize, String, PathBuf)],
) -> Result<(), String> {
    for (reviewed_index, reviewed_id, reviewed_scope) in reviewed_copy_scopes {
        if step_index < *reviewed_index
            && writer_effects_change_reviewed_scope(effects, creations, reviewed_scope)
        {
            return Err(format!(
                "active copy step {step_id} changes destination tree captured by later step {reviewed_id}'s reviewed snapshot"
            ));
        }
    }

    for (active_id, active_effects, active_creations, missing_precondition_paths) in active {
        let creates_reviewed_missing_path = creations.iter().any(|created| {
            missing_precondition_paths
                .iter()
                .any(|missing| paths_overlap(created, missing))
        });
        if creates_reviewed_missing_path
            || creation_effects_conflict(creations, active_creations, effects, active_effects)
            || writer_effects_conflict(effects, active_effects)
        {
            return Err(format!(
                "active copy steps {step_id} and {active_id} have conflicting destination effects"
            ));
        }
    }
    for (extract_id, scope, extract_creations) in active_extract_writers {
        if extract_writer_scope_conflicts(scope, extract_creations, effects, creations) {
            return Err(format!(
                "active copy and device extract writers {step_id} and {extract_id} have conflicting destination effects"
            ));
        }
    }
    Ok(())
}

fn check_unreviewed_extract_writer_scope(
    step_id: &str,
    scope: &Path,
    creations: &[PathBuf],
    active: &[ActiveCopyWriter],
    active_extract_writers: &[ActiveExtractWriter],
) -> Result<(), String> {
    for (active_id, effects, active_creations, _) in active {
        if extract_writer_scope_conflicts(scope, creations, effects, active_creations) {
            return Err(format!(
                "active copy and device extract writers {step_id} and {active_id} have conflicting destination effects"
            ));
        }
    }
    for (active_id, active_scope, active_creations) in active_extract_writers {
        if paths_overlap(scope, active_scope)
            || creation_effects_conflict(creations, active_creations, &[], &[])
        {
            return Err(format!(
                "active device extract writers {step_id} and {active_id} have conflicting destination scopes"
            ));
        }
    }
    Ok(())
}

fn extract_writer_scope_conflicts(
    scope: &Path,
    scope_creations: &[PathBuf],
    effects: &[WriterEffect],
    creations: &[PathBuf],
) -> bool {
    effects.iter().any(|effect| match effect {
        WriterEffect::EnsureDirectory(path) => path != scope && path.starts_with(scope),
        _ => paths_overlap(scope, writer_effect_path(effect)),
    }) || creations
        .iter()
        .any(|created| created != scope && created.starts_with(scope))
        || creation_effects_conflict(scope_creations, creations, &[], effects)
}

fn add_legacy_directory_effect<D: ExecutorDevice>(
    device: &mut D,
    fake_device_root: &Path,
    directory: &str,
    effects: &mut Vec<WriterEffect>,
    creations: &mut Vec<PathBuf>,
) -> Result<PathBuf, String> {
    let (canonical, missing_directories) =
        canonical_device_path_for_collision(device, fake_device_root, directory)?;
    if missing_directories.is_empty() {
        if !device
            .path_is_dir(directory)
            .map_err(|error| error.message)?
        {
            return Err("legacy copy parent is not an accessible directory".to_string());
        }
        effects.push(WriterEffect::EnsureDirectory(canonical.clone()));
    } else {
        for path in missing_directories {
            effects.push(WriterEffect::EnsureDirectory(path.clone()));
            creations.push(path);
        }
    }
    Ok(canonical)
}

/// Resolves a destination from an existing trusted ancestor and records missing descendants.
fn canonical_device_path_for_collision<D: ExecutorDevice>(
    device: &mut D,
    fake_device_root: &Path,
    destination: &str,
) -> Result<(PathBuf, Vec<PathBuf>), String> {
    let logical_path = canonical_shared_destination(destination)?;
    if device.uses_fake_copy_commit_adapter() {
        return canonical_fake_device_path(fake_device_root, &logical_path);
    }

    let mut probe = logical_path.clone();
    let mut missing_components = Vec::new();
    loop {
        let probe_text = probe.to_string_lossy();
        if device
            .path_exists(&probe_text)
            .map_err(|error| error.message)?
        {
            if !missing_components.is_empty()
                && !device
                    .path_is_dir(&probe_text)
                    .map_err(|error| error.message)?
            {
                return Err("legacy copy path has a non-directory missing parent".to_string());
            }
            let binding = device
                .copy_commit_path_binding(&probe_text)
                .map_err(|error| error.message)?;
            let mut canonical = canonical_path_from_binding(&binding)?;
            let mut missing_paths = Vec::new();
            for component in missing_components.iter().rev() {
                canonical.push(component);
                missing_paths.push(canonical.clone());
            }
            return Ok((canonical, missing_paths));
        }
        let Some(name) = probe.file_name() else {
            return Err("legacy copy destination has no existing trusted ancestor".to_string());
        };
        missing_components.push(name.to_os_string());
        let Some(parent) = probe.parent() else {
            return Err("legacy copy destination has no existing trusted ancestor".to_string());
        };
        probe = parent.to_path_buf();
    }
}

fn canonical_fake_device_path(
    fake_device_root: &Path,
    logical_path: &Path,
) -> Result<(PathBuf, Vec<PathBuf>), String> {
    let root = fs::canonicalize(fake_device_root)
        .map_err(|_| "fake device root is unavailable".to_string())?;
    let relative = fake_device_relative_components(logical_path).map_err(|error| error.message)?;
    let mut probe = root.clone();
    let mut existing = root.clone();
    let mut missing_paths = Vec::new();
    let mut missing = false;
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err("fake shared destination has an invalid component".to_string());
        };
        probe.push(name);
        if missing {
            missing_paths.push(probe.clone());
            continue;
        }
        match fs::symlink_metadata(&probe) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err("fake shared destination contains a symbolic link".to_string());
            }
            Ok(_) => existing = probe.clone(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                missing = true;
                missing_paths.push(probe.clone());
            }
            Err(_) => return Err("fake shared destination could not be inspected".to_string()),
        }
    }
    let mut canonical = fs::canonicalize(&existing)
        .map_err(|_| "fake shared destination ancestor is unavailable".to_string())?;
    if !canonical.starts_with(&root) {
        return Err("fake shared destination escaped its device root".to_string());
    }
    let names = missing_paths
        .iter()
        .map(|path| {
            path.file_name()
                .map(std::ffi::OsStr::to_os_string)
                .ok_or_else(|| {
                    "fake shared destination has an invalid missing component".to_string()
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut canonical_missing = Vec::with_capacity(names.len());
    for name in names {
        canonical.push(name);
        canonical_missing.push(canonical.clone());
    }
    Ok((canonical, canonical_missing))
}

fn active_copy_writer_scope(snapshot: &ExecutionCopyCommitSnapshot) -> Result<PathBuf, String> {
    match snapshot.destination_kind {
        CopyCommitDestinationKind::AppTarget => match &snapshot.destination_binding {
            Some(binding) => canonical_path_from_binding(binding),
            None => canonical_shared_destination(&snapshot.destination_identity),
        },
        CopyCommitDestinationKind::SharedDevicePath => match &snapshot.destination_binding {
            Some(binding) => canonical_path_from_binding(binding),
            None => canonical_shared_destination(&snapshot.destination_identity),
        },
        CopyCommitDestinationKind::SetupLocation => {
            let binding = snapshot.setup_location_binding.as_ref().ok_or_else(|| {
                "Setup Location snapshot is missing its trusted volume binding".to_string()
            })?;
            binding.validate()?;
            let precondition = snapshot
                .setup_destination_precondition
                .as_ref()
                .ok_or_else(|| {
                    "Setup Location snapshot is missing its destination precondition".to_string()
                })?;
            copy_commit::validate_android_destination(&precondition.canonical_scope).map_err(
                |_| "Setup Location snapshot scope is not a valid Android path".to_string(),
            )?;
            // This PathBuf is used only for lexical component comparisons. The
            // Android path is never opened through the host filesystem.
            Ok(PathBuf::from(&precondition.canonical_scope))
        }
    }
}

/// Map a trusted removable-volume alias to its visible storage root.
///
/// Tauri validates Setup Location roots as `/storage/<fsUuid>`, and the device
/// storage classifier recognizes `/mnt/media_rw/<fsUuid>` as the same public
/// volume. The normalized scope groups reviewed operations; their trusted
/// bindings still supply the paths used for mutation.
fn canonical_active_writer_scope(
    scope: PathBuf,
    removable_volume_roots: &[String],
) -> Result<PathBuf, String> {
    let Ok(relative) = scope.strip_prefix("/mnt/media_rw") else {
        return Ok(scope);
    };
    let mut components = relative.components();
    let Some(Component::Normal(volume_id)) = components.next() else {
        return Err("removable-volume writer scope has no volume identity".to_string());
    };
    let volume_id = volume_id.to_string_lossy();
    if !removable_volume_roots
        .iter()
        .any(|root| root == volume_id.as_ref())
    {
        return Ok(scope);
    }

    let mut canonical = PathBuf::from("/storage");
    canonical.push(volume_id.as_ref());
    for component in components {
        let Component::Normal(component) = component else {
            return Err("removable-volume writer scope is not canonical".to_string());
        };
        canonical.push(component);
    }
    Ok(canonical)
}

fn canonical_active_writer_destination(
    destination: &str,
    removable_volume_roots: &[String],
) -> Result<String, String> {
    Ok(canonical_active_writer_scope(
        canonical_shared_destination(destination)?,
        removable_volume_roots,
    )?
    .to_string_lossy()
    .into_owned())
}

fn canonical_active_writer_paths(
    paths: Vec<PathBuf>,
    removable_volume_roots: &[String],
) -> Result<Vec<PathBuf>, String> {
    paths
        .into_iter()
        .map(|path| canonical_active_writer_scope(path, removable_volume_roots))
        .collect()
}

fn canonical_active_writer_effects(
    effects: Vec<WriterEffect>,
    removable_volume_roots: &[String],
) -> Result<Vec<WriterEffect>, String> {
    effects
        .into_iter()
        .map(|effect| {
            Ok(match effect {
                WriterEffect::EnsureDirectory(path) => WriterEffect::EnsureDirectory(
                    canonical_active_writer_scope(path, removable_volume_roots)?,
                ),
                WriterEffect::WriteFile(path) => WriterEffect::WriteFile(
                    canonical_active_writer_scope(path, removable_volume_roots)?,
                ),
                WriterEffect::DeleteFile(path) => WriterEffect::DeleteFile(
                    canonical_active_writer_scope(path, removable_volume_roots)?,
                ),
                WriterEffect::DeleteDirectory(path) => WriterEffect::DeleteDirectory(
                    canonical_active_writer_scope(path, removable_volume_roots)?,
                ),
            })
        })
        .collect()
}

pub(crate) fn canonical_shared_destination(destination: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(canonical_shared_destination_alias(destination));
    if !path.is_absolute() {
        return Err("shared destination has no safe canonical scope".to_string());
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                return Err("shared destination has no safe canonical scope".to_string());
            }
        }
    }
    Ok(normalized)
}

fn copy_writer_effects(
    snapshot: &ExecutionCopyCommitSnapshot,
    scope: &Path,
) -> Result<(Vec<WriterEffect>, Vec<PathBuf>), String> {
    let mut effects = Vec::new();
    let mut creation_paths = Vec::new();
    for entry in &snapshot.source_manifest {
        let path = scope.join(&entry.relative_path);
        match entry.kind {
            CopyEntryKind::Directory => {
                effects.push(WriterEffect::EnsureDirectory(path.clone()));
                let already_directory = snapshot.destination_before_manifest.iter().any(|before| {
                    before.relative_path == entry.relative_path
                        && before.kind == CopyEntryKind::Directory
                });
                if !already_directory {
                    creation_paths.push(path);
                }
            }
            CopyEntryKind::File => effects.push(WriterEffect::WriteFile(path)),
        }
    }

    if snapshot.destination_kind == CopyCommitDestinationKind::SetupLocation {
        for path in setup_destination_precondition_missing_paths(snapshot, scope)? {
            effects.push(WriterEffect::EnsureDirectory(path.clone()));
            creation_paths.push(path);
        }
    }

    for relative_path in &snapshot.reviewed_deletion_set {
        let kind = snapshot
            .destination_before_manifest
            .iter()
            .find(|entry| entry.relative_path == *relative_path)
            .map(|entry| entry.kind)
            .ok_or_else(|| "copy destination deletion is missing its reviewed entry".to_string())?;
        let path = scope.join(relative_path);
        effects.push(match kind {
            CopyEntryKind::File => WriterEffect::DeleteFile(path),
            CopyEntryKind::Directory => WriterEffect::DeleteDirectory(path),
        });
    }
    Ok((effects, creation_paths))
}

fn setup_destination_precondition_missing_paths(
    snapshot: &ExecutionCopyCommitSnapshot,
    scope: &Path,
) -> Result<Vec<PathBuf>, String> {
    if snapshot.destination_kind != CopyCommitDestinationKind::SetupLocation {
        return Ok(Vec::new());
    }
    let precondition = snapshot
        .setup_destination_precondition
        .as_ref()
        .ok_or_else(|| {
            "Setup Location snapshot is missing its destination precondition".to_string()
        })?;
    if precondition.missing_components.is_empty() {
        return Ok(Vec::new());
    }

    let mut path = scope.to_path_buf();
    for _ in &precondition.missing_components {
        path = path
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| "Setup Location creation scope has no parent".to_string())?;
    }
    let mut missing_paths = Vec::with_capacity(precondition.missing_components.len());
    for component in &precondition.missing_components {
        path.push(component);
        missing_paths.push(path.clone());
    }
    if path != scope {
        return Err(
            "Setup Location creation components do not match the canonical scope".to_string(),
        );
    }
    Ok(missing_paths)
}

fn creation_effects_conflict(
    left_creations: &[PathBuf],
    right_creations: &[PathBuf],
    left_effects: &[WriterEffect],
    right_effects: &[WriterEffect],
) -> bool {
    left_creations.iter().any(|created| {
        right_creations
            .iter()
            .any(|other| {
                paths_overlap(created, other)
                    && !(left_effects.iter().any(
                        |effect| matches!(effect, WriterEffect::EnsureDirectory(path) if path == created),
                    ) && right_effects.iter().any(
                        |effect| matches!(effect, WriterEffect::EnsureDirectory(path) if path == other),
                    ))
            })
            || creation_conflicts_with_effects(created, right_effects, right_creations)
    }) || right_creations
        .iter()
        .any(|created| creation_conflicts_with_effects(created, left_effects, left_creations))
}

fn creation_conflicts_with_effects(
    created: &Path,
    effects: &[WriterEffect],
    creation_paths: &[PathBuf],
) -> bool {
    effects.iter().any(|effect| match effect {
        WriterEffect::EnsureDirectory(path) if creation_paths.contains(path) => false,
        WriterEffect::EnsureDirectory(path) => {
            // An existing directory is an idempotent review effect. It allows
            // another writer to create a descendant while preserving conflicts
            // for equal paths or attempts to create above that directory.
            paths_overlap(created, path) && (path == created || !created.starts_with(path))
        }
        _ => {
            let path = writer_effect_path(effect);
            path == created || created.starts_with(path)
        }
    })
}

fn writer_effect_path(effect: &WriterEffect) -> &Path {
    match effect {
        WriterEffect::EnsureDirectory(path)
        | WriterEffect::WriteFile(path)
        | WriterEffect::DeleteFile(path)
        | WriterEffect::DeleteDirectory(path) => path,
    }
}

fn paths_overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

fn is_reviewable_shared_device_path(destination: &str) -> bool {
    let path = Path::new(destination);
    path.is_absolute()
        && destination != "/"
        && !destination.contains("//")
        && !destination.ends_with('/')
        && !destination.contains(['\n', '\r'])
        && path
            .components()
            .all(|component| matches!(component, Component::RootDir | Component::Normal(_)))
}

const RETROARCH_DEFAULT_PACKAGE_ID: &str = "com.retroarch.aarch64";

/// Rejects generic writer destinations that overlap a managed RetroArch configuration path.
fn validate_generic_device_writer_destination(
    plan: &ExecutionPlan,
    step_id: &str,
    destination: &str,
) -> Result<(), String> {
    if device_destination_escapes_root(destination) {
        return Err(format!(
            "generic writer step {step_id} destination escapes the device filesystem root"
        ));
    }
    let normalized = normalize_retroarch_config_destination(destination)
        .map_err(|message| format!("generic writer step {step_id}: {message}"))?;
    let mut package_ids = plan
        .apps
        .iter()
        .filter(|app| app.id == "retroarch")
        .filter(|app| crate::authored_models::is_valid_package_id(&app.package_id))
        .map(|app| app.package_id.as_str())
        .collect::<HashSet<_>>();
    package_ids.insert(RETROARCH_DEFAULT_PACKAGE_ID);
    let overlaps_protected_target = package_ids.into_iter().any(|package_id| {
        let target = format!("/storage/emulated/0/Android/data/{package_id}/files/retroarch.cfg");
        device_paths_overlap(&normalized, &target)
    });
    if overlaps_protected_target {
        return Err(format!(
            "RetroArch configuration creation blocked: generic writer step {step_id} may mutate the protected RetroArch configuration target; use the reviewed create-only operation"
        ));
    }
    Ok(())
}

fn device_paths_overlap(left: &str, right: &str) -> bool {
    fn same_or_descendant(path: &str, root: &str) -> bool {
        path == root || path.starts_with(&format!("{root}/"))
    }

    same_or_descendant(left, right) || same_or_descendant(right, left)
}

/// Resolve the exact sibling target for one static host file copied into the
/// RetroArch files directory. Other writers keep the conservative overlap guard.
fn generic_file_copy_effect_destination(
    plan: &ExecutionPlan,
    source: &RuntimeValue,
    destination: &str,
    copy_policy: &str,
    destination_kind: Option<&str>,
) -> Option<String> {
    if source.type_name != "file_path"
        || source.location.as_deref() != Some("host")
        || copy_policy != "merge"
        || destination_kind.is_some()
    {
        return None;
    }

    let retroarch_apps = plan
        .apps
        .iter()
        .filter(|app| app.id == "retroarch")
        .collect::<Vec<_>>();
    if retroarch_apps.len() != 1
        || !crate::authored_models::is_valid_package_id(&retroarch_apps[0].package_id)
    {
        return None;
    }

    let source_path = source_path_from_value(source).ok()?;
    let source_metadata = fs::symlink_metadata(&source_path).ok()?;
    if source_metadata.file_type().is_symlink() || !source_metadata.is_file() {
        return None;
    }
    let filename = source_path.file_name()?.to_str()?;
    if filename.is_empty()
        || filename == "."
        || filename == ".."
        || !filename.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
        })
    {
        return None;
    }

    let package_id = &retroarch_apps[0].package_id;
    let protected_target =
        format!("/storage/emulated/0/Android/data/{package_id}/files/retroarch.cfg");
    let protected_parent = Path::new(&protected_target).parent()?.to_string_lossy();
    let normalized_destination = normalize_retroarch_config_destination(destination).ok()?;
    if normalized_destination != protected_parent {
        return None;
    }

    Some(join_device_path(&normalized_destination, filename))
}

fn generic_device_destination<'a>(
    value: &'a Value,
    step_id: &str,
) -> Result<Option<&'a str>, String> {
    if let Some(destination) = value.as_str() {
        return Ok(Some(destination));
    }
    let Some(object) = value.as_object() else {
        return Err(format!(
            "copy_files step {step_id} has an unresolved destination"
        ));
    };
    let type_name = object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if type_name == "setup_location_ref" {
        return Ok(None);
    }
    let is_device_path = type_name == "device_path"
        || object.get("location").and_then(Value::as_str) == Some("device");
    if !is_device_path {
        return Err(format!(
            "copy_files step {step_id} has an unsupported typed destination"
        ));
    }
    object
        .get("value")
        .and_then(Value::as_str)
        .map(Some)
        .ok_or_else(|| format!("copy_files step {step_id} has a malformed device destination"))
}

fn validate_generic_device_extractions(plan: &ExecutionPlan) -> Result<(), String> {
    for step in plan
        .steps
        .iter()
        .filter(|step| step.type_name == "extract_archive")
    {
        let extract_on = match step.params.get("extract_on") {
            None => Some("host"),
            Some(ExecutionParamValue::Literal { value }) => value.as_str(),
            Some(ExecutionParamValue::Ref { .. }) => None,
        };
        let Some(extract_on) = extract_on else {
            return Err(format!(
                "extract_archive step {} has an unresolved extraction mode",
                step.id
            ));
        };
        if extract_on != "device" {
            continue;
        }
        let destination = match step.params.get("dest") {
            Some(ExecutionParamValue::Literal { value }) => value.as_str(),
            _ => None,
        }
        .ok_or_else(|| {
            format!(
                "extract_archive step {} has an unresolved device destination",
                step.id
            )
        })?;
        validate_generic_device_writer_destination(plan, &step.id, destination)?;
    }
    Ok(())
}

/// Validates static copy operands while leaving step output references for the
/// executor to resolve in dependency order.
pub(crate) fn validate_supported_copy_plan(plan: &ExecutionPlan) -> Result<(), String> {
    let state = ExecutionState::from_plan(plan);
    for step in plan
        .steps
        .iter()
        .filter(|step| step.type_name == "copy_files")
    {
        if is_retroarch_config_write_step(step) {
            let artifact = retroarch_config_write_artifact_for_review(step);
            let operation = artifact.and_then(|artifact| artifact["operation"].as_str());
            let policy = step
                .params
                .get("copy_policy")
                .and_then(|param| match param {
                    crate::planner::ExecutionParamValue::Literal { value } => value.as_str(),
                    _ => None,
                });
            let policy_matches = matches!(
                (operation, policy),
                (Some("create"), Some("create_only")) | (Some("replace"), Some("replace"))
            );
            if step.app_id.as_deref() != Some("retroarch") || artifact.is_none() || !policy_matches
            {
                return Err(format!(
                    "copy_files step {} has an invalid reviewed RetroArch configuration operation",
                    step.id
                ));
            }
            continue;
        }
        if step.params.get("copy_policy").is_some_and(|param| {
            matches!(
                param,
                crate::planner::ExecutionParamValue::Literal { value }
                    if value.as_str() == Some("create_only")
            )
        }) {
            if !is_retroarch_config_write_step(step)
                || step.app_id.as_deref() != Some("retroarch")
                || retroarch_config_write_artifact_for_review(step).is_none()
            {
                return Err(format!(
                    "copy_files step {} unsupported: create_only is reserved for the reviewed RetroArch configuration artifact",
                    step.id
                ));
            }
            continue;
        }
        if has_runtime_output_reference(step) {
            if has_runtime_source_output_reference(step) && step.app_id.is_some() {
                return Err(format!(
                    "copy_files step {} is unsupported: App Target sources from runtime step outputs cannot be reviewed before execution",
                    step.id
                ));
            }
            if has_setup_location_destination_with_runtime_source(&state, step)? {
                return Err(format!(
                    "copy_files step {} unsupported: Setup Location sources from runtime step outputs cannot be reviewed before execution",
                    step.id
                ));
            }
            if step.type_name == "copy_files" {
                match step.params.get("dest") {
                    Some(ExecutionParamValue::Literal { value }) => {
                        if let Some(destination) = generic_device_destination(value, &step.id)? {
                            validate_generic_device_writer_destination(
                                plan,
                                &step.id,
                                destination,
                            )?;
                        }
                    }
                    Some(ExecutionParamValue::Ref { .. }) | None => {
                        return Err(format!(
                            "copy_files step {} has an unresolved destination and cannot be proven disjoint from the protected RetroArch configuration target",
                            step.id
                        ));
                    }
                }
            }
            continue;
        }
        let params = resolve_step_params(&state, &step.params).map_err(|error| {
            format!(
                "copy_files step {} has invalid static operands ({})",
                step.id, error.message
            )
        })?;
        if params
            .get("dest")
            .and_then(Value::as_str)
            .is_some_and(device_destination_escapes_root)
        {
            return Err(format!(
                "copy_files step {} destination escapes the device filesystem root",
                step.id
            ));
        }
        let source = runtime_value_param(&params, "source").map_err(|error| {
            format!(
                "copy_files step {} has invalid source ({})",
                step.id, error.message
            )
        })?;
        if let Some(destination_value) = params.get("dest") {
            if let Some(destination) = generic_device_destination(destination_value, &step.id)? {
                let copy_policy = params
                    .get("copy_policy")
                    .and_then(Value::as_str)
                    .unwrap_or("merge");
                let destination_kind = params.get("dest_kind").and_then(Value::as_str);
                let effect_destination = generic_file_copy_effect_destination(
                    plan,
                    &source,
                    destination,
                    copy_policy,
                    destination_kind,
                )
                .unwrap_or_else(|| destination.to_string());
                validate_generic_device_writer_destination(plan, &step.id, &effect_destination)?;
            }
        }
        if source.type_name == "path_list"
            && params
                .get("copy_policy")
                .and_then(Value::as_str)
                .unwrap_or("merge")
                == "sync"
        {
            return Err(format!(
                "copy_files step {} is unsupported: sync path_list has no single reviewed source boundary",
                step.id
            ));
        }
        if is_selected_directory_step(step, &params)? {
            let copy_policy = params
                .get("copy_policy")
                .and_then(Value::as_str)
                .unwrap_or("merge");
            CopyCommitOperation::from_legacy_directory_policy(copy_policy)
                .map_err(|error| error.to_string())?;
            continue;
        }
        if source.type_name == "path" {
            return Err(format!(
                "copy_files step {} is unsupported: source type 'path' has no copy policy",
                step.id
            ));
        }
        if source.type_name == "path_list"
            && !source
                .value
                .as_array()
                .is_some_and(|items| items.iter().all(Value::is_string))
        {
            return Err(format!(
                "copy_files step {} is unsupported: path_list source must contain string paths",
                step.id
            ));
        }
        if source.type_name == "directory_path" && source.location.as_deref() != Some("host") {
            return Err(format!(
                "copy_files step {} is unsupported: directory sources must be host paths",
                step.id
            ));
        }
        if source.type_name == "directory_path"
            && params.get("dest_kind").and_then(Value::as_str) == Some("file")
        {
            return Err(format!(
                "copy_files step {} is unsupported: a directory source cannot target one file",
                step.id
            ));
        }
        let copy_policy = params
            .get("copy_policy")
            .and_then(Value::as_str)
            .unwrap_or("merge");
        if source.type_name == "directory_path" && matches!(copy_policy, "replace" | "sync") {
            return Err(format!(
                "copy_files step {} is unsupported: destructive directory policy {copy_policy:?} requires a statically resolved selected App Target directory",
                step.id,
            ));
        }
        if source.type_name == "path_list" && copy_policy == "replace" {
            return Err(format!(
                "copy_files step {} is unsupported: replacing a path list would delete the destination tree",
                step.id
            ));
        }
    }
    validate_generic_device_extractions(plan)
}

/// Rejects execution plans that have not bound every copy operation to the
/// source and destination manifests reviewed before execution.
pub(crate) fn validate_copy_commit_snapshot_coverage(plan: &ExecutionPlan) -> Result<(), String> {
    let state = ExecutionState::from_plan(plan);
    copy_commit::validate_ordered_copy_snapshot_links(plan)?;
    for step in plan
        .steps
        .iter()
        .filter(|step| step.type_name == "copy_files")
    {
        if has_runtime_output_reference(step) {
            if has_setup_location_destination_with_runtime_source(&state, step)? {
                return Err(format!(
                    "copy_files step {} unsupported: Setup Location sources from runtime step outputs cannot be reviewed before execution",
                    step.id
                ));
            }
            continue;
        }
        let params = resolve_step_params(&state, &step.params).map_err(|error| error.message)?;
        if !is_selected_directory_step(step, &params)? {
            continue;
        }
        let matches = plan
            .copy_commit_snapshots
            .iter()
            .filter(|snapshot| snapshot.step_id == step.id)
            .count();
        match matches {
            0 => {
                return Err(format!(
                    "copy_files step {} requires a pre-review copy snapshot",
                    step.id
                ));
            }
            1 => {}
            _ => {
                return Err(format!(
                    "copy_files step {} has duplicate pre-review copy snapshots",
                    step.id
                ));
            }
        }
    }
    if plan.copy_commit_snapshots.iter().any(|snapshot| {
        !plan
            .steps
            .iter()
            .any(|step| step.type_name == "copy_files" && step.id == snapshot.step_id)
    }) {
        return Err("execution plan contains an orphaned copy snapshot".to_string());
    }
    for snapshot in &plan.copy_commit_snapshots {
        snapshot
            .validate_ordered_projection()
            .map_err(|error| error.to_string())?;
        validate_setup_location_snapshot_writer(plan, snapshot)?;
        snapshot
            .validate_source_unchanged()
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn validate_setup_location_snapshot_writer(
    plan: &ExecutionPlan,
    snapshot: &ExecutionCopyCommitSnapshot,
) -> Result<(), String> {
    if snapshot.destination_kind != CopyCommitDestinationKind::SetupLocation {
        return Ok(());
    }

    let binding = snapshot
        .setup_location_binding
        .as_ref()
        .ok_or_else(|| "Setup Location copy snapshot is missing its trusted binding".to_string())?;
    binding.validate()?;
    let destination = binding.destination_path()?;
    if snapshot.destination_identity != destination {
        return Err(format!(
            "Setup Location copy step {} destination no longer matches its trusted binding",
            snapshot.step_id
        ));
    }

    validate_generic_device_writer_destination(plan, &snapshot.step_id, &destination)
}

pub(crate) fn reviewed_plan_requires_root(plan: &ExecutionPlan) -> bool {
    plan.steps
        .iter()
        .any(|step| plan_step_root_requirements(plan, step).any())
}

/// Reject plans that advertise or require a privileged strategy in a restricted launch.
pub(crate) fn validate_restricted_execution_plan(plan: &ExecutionPlan) -> Result<(), String> {
    let has_privileged_constraint = plan.steps.iter().any(|step| {
        let (root_shell, app_data_write) = root_requirements::root_requirement_constraints(
            step.constraints.capabilities.iter().map(String::as_str),
        );
        root_shell || app_data_write
    });
    if plan.runtime_capabilities.root_shell
        || plan.runtime_capabilities.app_data_write
        || plan.runtime_capabilities.root_shell_route.is_some()
        || plan.device_context.root_shell_mode.is_some()
        || has_privileged_constraint
        || reviewed_plan_requires_root(plan)
    {
        return Err(
            "Restricted execution does not allow root-dependent steps or root-shell capabilities."
                .to_string(),
        );
    }
    Ok(())
}

pub(crate) fn reviewed_root_authorized(plan: &ExecutionPlan) -> bool {
    if !reviewed_plan_requires_root(plan) {
        return false;
    }
    let requirements = plan
        .steps
        .iter()
        .map(|step| plan_step_root_requirements(plan, step))
        .fold(
            root_requirements::RootRequirements::default(),
            |mut all, current| {
                all.merge(current);
                all
            },
        );
    let app_data_write_authorized = plan.steps.iter().all(|step| {
        !plan_step_root_requirements(plan, step).app_data_write
            || plan.runtime_capabilities.app_data_write
            || config_write_scope_for_step(plan, step)
    });
    requirements.any()
        && (!requirements.root_shell || plan.runtime_capabilities.root_shell)
        && app_data_write_authorized
}

fn plan_step_root_requirements(
    plan: &ExecutionPlan,
    step: &ExecutionStep,
) -> root_requirements::RootRequirements {
    let operation = root_requirements::root_work_operation(&step.type_name);
    let (mut root_shell_constraint, app_data_write_constraint) =
        root_requirements::root_requirement_constraints(
            step.constraints.capabilities.iter().map(String::as_str),
        );
    if step.type_name == "copy_files" {
        let state = ExecutionState::from_plan(plan);
        let shared_destination = resolve_step_params(&state, &step.params)
            .ok()
            .and_then(|params| copy_commit_destination_kind(step, &params).ok().flatten())
            == Some(CopyCommitDestinationKind::SharedDevicePath);
        root_shell_constraint |= shared_destination;
    }
    let condition_requires_root = step
        .skip_if
        .iter()
        .chain(step.verify.iter())
        .any(condition_requires_root);
    let source_requires_root = step
        .params
        .get("source")
        .is_some_and(|value| execution_param_runtime_value_requires_root(plan, value));
    let destination_requires_root = step
        .params
        .get("dest")
        .is_some_and(|value| execution_param_destination_requires_root(plan, value));
    let extracts_to_device = step
        .params
        .get("extract_on")
        .is_some_and(|value| execution_param_is_string(plan, value, "device"));
    root_requirements::classify_root_requirement_step(root_requirements::RootRequirementStep {
        operation,
        root_shell_constraint,
        app_data_write_constraint,
        permission_plan_requires_root: step.permission_plan.as_ref().is_some_and(
            |permission_plan| {
                permission_plan.permission_set == PermissionSetKind::Elevated
                    && (permission_plan.actions.is_empty()
                        || permission_plan.has_applicable_actions())
            },
        ),
        condition_requires_root,
        source_requires_root,
        destination_requires_root,
        extracts_to_device,
    })
}

fn input_runtime_value<'a>(plan: &'a ExecutionPlan, ref_value: &str) -> Option<&'a RuntimeValue> {
    let input_id = ref_value.strip_prefix("inputs.")?;
    if input_id.is_empty() {
        return None;
    }
    plan.inputs
        .iter()
        .find(|input| input.id == input_id)
        .map(|input| &input.value)
}

fn execution_param_runtime_value_requires_root(
    plan: &ExecutionPlan,
    value: &ExecutionParamValue,
) -> bool {
    match value {
        ExecutionParamValue::Literal { value } => {
            runtime_value_json_is_app_private_device_path(value)
        }
        ExecutionParamValue::Ref { ref_value } => input_runtime_value(plan, ref_value)
            .is_some_and(runtime_value_device_value_requires_root),
    }
}

fn execution_param_destination_requires_root(
    plan: &ExecutionPlan,
    value: &ExecutionParamValue,
) -> bool {
    match value {
        ExecutionParamValue::Literal { value } => value
            .as_str()
            .is_some_and(root_requirements::is_app_private_path),
        ExecutionParamValue::Ref { ref_value } => input_runtime_value(plan, ref_value)
            .is_some_and(runtime_value_device_path_requires_root),
    }
}

fn execution_param_is_string(
    plan: &ExecutionPlan,
    value: &ExecutionParamValue,
    expected: &str,
) -> bool {
    match value {
        ExecutionParamValue::Literal { value } => value.as_str() == Some(expected),
        ExecutionParamValue::Ref { ref_value } => {
            input_runtime_value(plan, ref_value).and_then(|value| value.value.as_str())
                == Some(expected)
        }
    }
}

fn runtime_value_device_value_requires_root(value: &RuntimeValue) -> bool {
    value.location.as_deref() == Some("device")
        && match &value.value {
            Value::String(path) => root_requirements::is_app_private_path(path),
            Value::Array(paths) => paths
                .iter()
                .filter_map(Value::as_str)
                .any(root_requirements::is_app_private_path),
            _ => false,
        }
}

fn runtime_value_device_path_requires_root(value: &RuntimeValue) -> bool {
    value.location.as_deref() == Some("device")
        && value
            .value
            .as_str()
            .is_some_and(root_requirements::is_app_private_path)
}

fn runtime_value_json_is_app_private_device_path(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    if object.get("location").and_then(Value::as_str) != Some("device") {
        return false;
    }
    match object.get("value") {
        Some(Value::String(path)) => root_requirements::is_app_private_path(path),
        Some(Value::Array(paths)) => paths
            .iter()
            .filter_map(Value::as_str)
            .any(root_requirements::is_app_private_path),
        _ => false,
    }
}

fn condition_requires_root(condition: &ExecutionStepCondition) -> bool {
    root_requirements::condition_requires_root(
        &condition.type_name,
        condition.params.get("path").and_then(Value::as_str),
    )
}

fn copy_host_source<D: ExecutorDevice>(
    device: &mut D,
    sandbox: &SandboxRoots,
    source: &RuntimeValue,
    dest: &str,
    copy_policy: &str,
) -> Result<Vec<String>, StepFailure> {
    match source.type_name.as_str() {
        "directory_path" => {
            let source_path = source_path_from_value(source)?;
            sandbox.ensure_read_allowed(&source_path)?;
            if copy_policy == "replace" {
                device.remove_tree(dest)?;
            }
            device.mkdir_p(dest)?;
            let mut copied = Vec::new();
            for child in sorted_children(&source_path)? {
                let child_name = child
                    .file_name()
                    .expect("source child should have a basename")
                    .to_string_lossy();
                let target = join_device_path(dest, &child_name);
                device.push(&child, &target, copy_policy == "sync")?;
                copied.push(target);
            }
            Ok(copied)
        }
        "path_list" => {
            if copy_policy == "replace" {
                device.remove_tree(dest)?;
            }
            device.mkdir_p(dest)?;
            let mut copied = Vec::new();
            for source_path in source_path_list(source)? {
                sandbox.ensure_read_allowed(&source_path)?;
                let child_name = source_path
                    .file_name()
                    .ok_or_else(|| {
                        StepFailure::new(format!(
                            "copy_files source path has no basename: {}",
                            source_path.display()
                        ))
                    })?
                    .to_string_lossy();
                let target = join_device_path(dest, &child_name);
                device.push(&source_path, &target, copy_policy == "sync")?;
                copied.push(target);
            }
            Ok(copied)
        }
        "file_path" => {
            let source_path = source_path_from_value(source)?;
            sandbox.ensure_read_allowed(&source_path)?;
            let target = if device.path_is_dir(dest)? {
                let name = source_path.file_name().ok_or_else(|| {
                    StepFailure::new(format!(
                        "copy_files source path has no basename: {}",
                        source_path.display()
                    ))
                })?;
                join_device_path(dest, &name.to_string_lossy())
            } else {
                if let Some(parent) = device_parent(dest) {
                    device.mkdir_p(parent)?;
                }
                dest.to_string()
            };
            if copy_policy == "replace" {
                device.remove_file(&target)?;
            }
            device.push(&source_path, &target, copy_policy == "sync")?;
            Ok(vec![target])
        }
        other => Err(StepFailure::new(format!(
            "copy_files does not support source runtime type {other:?}."
        ))),
    }
}

fn copy_device_source<D: ExecutorDevice>(
    device: &mut D,
    source: &RuntimeValue,
    dest: &str,
    copy_policy: &str,
) -> Result<Vec<String>, StepFailure> {
    match source.type_name.as_str() {
        "directory_path" => {
            let source_path = value_to_string(&source.value);
            if copy_policy == "replace" {
                device.remove_tree(dest)?;
            }
            device.mkdir_p(dest)?;
            device.copy_on_device(
                &format!("{}/.", source_path.trim_end_matches('/')),
                dest,
                true,
                false,
            )?;
            Ok(vec![dest.to_string()])
        }
        "path_list" => {
            if copy_policy == "replace" {
                device.remove_tree(dest)?;
            }
            device.mkdir_p(dest)?;
            let mut copied = Vec::new();
            for item in source.value.as_array().cloned().unwrap_or_default() {
                let source_path = item.as_str().ok_or_else(|| {
                    StepFailure::new(
                        "copy_files path_list source values must be strings".to_string(),
                    )
                })?;
                device.copy_on_device(source_path, dest, true, false)?;
                copied.push(join_device_path(dest, device_basename(source_path)));
            }
            Ok(copied)
        }
        "file_path" => {
            let source_path = value_to_string(&source.value);
            let target = if device.path_is_dir(dest)? {
                join_device_path(dest, device_basename(&source_path))
            } else {
                if let Some(parent) = device_parent(dest) {
                    device.mkdir_p(parent)?;
                }
                dest.to_string()
            };
            if copy_policy == "replace" {
                device.remove_file(&target)?;
            }
            device.copy_on_device(&source_path, &target, false, false)?;
            Ok(vec![target])
        }
        other => Err(StepFailure::new(format!(
            "copy_files does not support device source runtime type {other:?}."
        ))),
    }
}

fn copy_host_source_to_app_private<D: ExecutorDevice>(
    device: &mut D,
    sandbox: &SandboxRoots,
    step: &ExecutionStep,
    source: &RuntimeValue,
    dest: &str,
    copy_policy: &str,
) -> Result<Vec<String>, StepFailure> {
    let stage_root = format!("/data/local/tmp/emuchef/{}", sanitize_step_id(&step.id));
    device.remove_tree(&stage_root)?;
    device.mkdir_p(&stage_root)?;
    let result = (|| match source.type_name.as_str() {
        "directory_path" => {
            let source_path = source_path_from_value(source)?;
            sandbox.ensure_read_allowed(&source_path)?;
            if copy_policy == "replace" {
                device.remove_tree(dest)?;
            }
            device.mkdir_p(dest)?;
            let mut copied = Vec::new();
            for child in sorted_children(&source_path)? {
                let name = child
                    .file_name()
                    .expect("source child should have a basename")
                    .to_string_lossy();
                let staged = join_device_path(&stage_root, &name);
                device.push(&child, &staged, false)?;
                device.copy_on_device(&staged, dest, child.is_dir(), true)?;
                copied.push(join_device_path(dest, &name));
            }
            Ok(copied)
        }
        "path_list" => {
            if copy_policy == "replace" {
                device.remove_tree(dest)?;
            }
            device.mkdir_p(dest)?;
            let mut copied = Vec::new();
            for source_path in source_path_list(source)? {
                sandbox.ensure_read_allowed(&source_path)?;
                let name = source_path
                    .file_name()
                    .ok_or_else(|| {
                        StepFailure::new(format!(
                            "copy_files source path has no basename: {}",
                            source_path.display()
                        ))
                    })?
                    .to_string_lossy();
                let staged = join_device_path(&stage_root, &name);
                device.push(&source_path, &staged, false)?;
                device.copy_on_device(&staged, dest, source_path.is_dir(), true)?;
                copied.push(join_device_path(dest, &name));
            }
            Ok(copied)
        }
        "file_path" => {
            let source_path = source_path_from_value(source)?;
            sandbox.ensure_read_allowed(&source_path)?;
            let name = source_path
                .file_name()
                .ok_or_else(|| {
                    StepFailure::new(format!(
                        "copy_files source path has no basename: {}",
                        source_path.display()
                    ))
                })?
                .to_string_lossy();
            let staged = join_device_path(&stage_root, &name);
            device.push(&source_path, &staged, false)?;
            let target = if device.path_is_dir(dest)? {
                join_device_path(dest, &name)
            } else {
                if let Some(parent) = device_parent(dest) {
                    device.mkdir_p(parent)?;
                }
                dest.to_string()
            };
            if copy_policy == "replace" {
                device.remove_file(&target)?;
            }
            device.copy_on_device(&staged, &target, false, true)?;
            Ok(vec![target])
        }
        other => Err(StepFailure::new(format!(
            "copy_files does not support source runtime type {other:?}."
        ))),
    })();
    let cleanup = device.remove_tree(&stage_root).map_err(StepFailure::from);
    match (result, cleanup) {
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Ok(copied), Ok(())) => Ok(copied),
    }
}

fn source_path_list(source: &RuntimeValue) -> Result<Vec<PathBuf>, StepFailure> {
    source
        .value
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|item| {
            item.as_str().map(PathBuf::from).ok_or_else(|| {
                StepFailure::new("copy_files path_list source values must be strings".to_string())
            })
        })
        .collect()
}

fn device_parent(path: &str) -> Option<&str> {
    let path = path.trim_end_matches('/');
    let (parent, _) = path.rsplit_once('/')?;
    if parent.is_empty() {
        Some("/")
    } else {
        Some(parent)
    }
}

fn device_basename(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
}

#[cfg(test)]
pub type DryRunExecutorAdapters = ExecutorAdapters<FakeDryRunDevice>;

#[derive(Debug)]
pub struct ExecutorAdapters<D: ExecutorDevice = FakeDryRunDevice> {
    device: D,
    sleep_calls: Vec<f64>,
    sandbox: Option<SandboxRoots>,
    fake_protected_write_root_anchor: Option<FakeProtectedWriteRootAnchor>,
    perform_sleep: bool,
}

impl Default for ExecutorAdapters<FakeDryRunDevice> {
    fn default() -> Self {
        Self {
            device: FakeDryRunDevice::default(),
            sleep_calls: Vec::new(),
            sandbox: None,
            fake_protected_write_root_anchor: None,
            perform_sleep: false,
        }
    }
}

impl<D: ExecutorDevice> ExecutorAdapters<D> {
    #[cfg(test)]
    pub fn with_device(device: D) -> Self {
        Self {
            device,
            sleep_calls: Vec::new(),
            sandbox: None,
            fake_protected_write_root_anchor: None,
            perform_sleep: false,
        }
    }

    pub fn with_device_and_sandbox_roots(
        device: D,
        runtime_root: PathBuf,
        cache_root: PathBuf,
        fake_device_root: PathBuf,
        read_only_roots: Vec<PathBuf>,
        perform_sleep: bool,
    ) -> Self {
        let fake_protected_write_root_anchor =
            FakeProtectedWriteRootAnchor::capture(&fake_device_root);
        Self {
            device,
            sleep_calls: Vec::new(),
            sandbox: Some(SandboxRoots {
                runtime_root,
                cache_root,
                fake_device_root,
                read_only_roots,
            }),
            fake_protected_write_root_anchor,
            perform_sleep,
        }
    }

    #[cfg(test)]
    pub fn device(&self) -> &D {
        &self.device
    }

    #[cfg(test)]
    pub fn device_mut(&mut self) -> &mut D {
        &mut self.device
    }

    #[cfg(test)]
    pub fn sleep_calls(&self) -> &[f64] {
        &self.sleep_calls
    }

    fn sleep(&mut self, seconds: f64) {
        self.sleep_calls.push(seconds);
        if self.perform_sleep {
            std::thread::sleep(std::time::Duration::from_secs_f64(seconds));
        }
    }

    fn sandbox(&self) -> Result<&SandboxRoots, StepFailure> {
        self.sandbox.as_ref().ok_or_else(|| {
            StepFailure::new(
                "Filesystem and artifact handlers require explicit sandbox roots".to_string(),
            )
        })
    }
}

impl ExecutorAdapters<FakeDryRunDevice> {
    pub fn with_sandbox_roots(
        runtime_root: PathBuf,
        cache_root: PathBuf,
        fake_device_root: PathBuf,
        read_only_roots: Vec<PathBuf>,
    ) -> Self {
        let fake_protected_write_root_anchor =
            FakeProtectedWriteRootAnchor::capture(&fake_device_root);
        Self {
            device: FakeDryRunDevice::default(),
            sleep_calls: Vec::new(),
            sandbox: Some(SandboxRoots {
                runtime_root,
                cache_root,
                fake_device_root,
                read_only_roots,
            }),
            fake_protected_write_root_anchor,
            perform_sleep: false,
        }
    }
}

#[derive(Debug, Default)]
pub struct FakeDryRunDevice {
    installed_packages: HashSet<String>,
    remote_paths: HashSet<String>,
    remote_dirs: HashSet<String>,
    remote_symlinks: HashSet<String>,
    commands: Vec<Vec<String>>,
    permission_failures: HashMap<PermissionOperation, String>,
    #[cfg(test)]
    permission_operation_errors: HashMap<PermissionOperation, DeviceOperationError>,
    install_failures: HashMap<(String, bool), String>,
    launch_failures: HashMap<(String, String), String>,
    force_stop_failures: HashMap<String, String>,
    root_preflight_result: Option<Result<(), String>>,
    root_preflight_calls: usize,
    #[cfg(test)]
    retroarch_configuration: Option<FakeRetroArchConfiguration>,
}

#[cfg(test)]
#[derive(Debug)]
struct FakeRetroArchConfiguration {
    parent: String,
    package_id: String,
    user_id: u32,
    parent_binding: String,
    original_bytes: Vec<u8>,
}

#[cfg(test)]
mod copy_commit_helper_tests;

impl FakeDryRunDevice {
    /// Models an existing target and fails staged upload before helper dispatch.
    #[cfg(all(
        test,
        any(
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "linux", target_arch = "x86_64")
        )
    ))]
    pub(crate) fn with_existing_retroarch_configuration(
        destination: String,
        package_id: String,
        user_id: u32,
        original_bytes: Vec<u8>,
    ) -> Self {
        let parent = device_parent(&destination)
            .expect("the test configuration destination must have a parent")
            .to_owned();
        let mut device = Self::default();
        device.remote_paths.insert(destination.clone());
        device.remote_dirs.insert(parent.clone());
        device.retroarch_configuration = Some(FakeRetroArchConfiguration {
            parent,
            package_id,
            user_id,
            parent_binding: "fake-retroarch-parent-binding-v1".to_owned(),
            original_bytes,
        });
        device
    }

    #[cfg(test)]
    pub fn installed_packages_mut(&mut self) -> &mut HashSet<String> {
        &mut self.installed_packages
    }

    #[cfg(test)]
    pub fn remote_paths_mut(&mut self) -> &mut HashSet<String> {
        &mut self.remote_paths
    }

    #[cfg(test)]
    pub fn remote_dirs_mut(&mut self) -> &mut HashSet<String> {
        &mut self.remote_dirs
    }

    #[cfg(test)]
    pub fn remote_symlinks_mut(&mut self) -> &mut HashSet<String> {
        &mut self.remote_symlinks
    }

    #[cfg(test)]
    pub fn commands(&self) -> &[Vec<String>] {
        &self.commands
    }

    #[cfg(test)]
    pub fn set_root_preflight_result(&mut self, result: Result<(), String>) {
        self.root_preflight_result = Some(result);
    }

    #[cfg(test)]
    pub fn root_preflight_calls(&self) -> usize {
        self.root_preflight_calls
    }

    #[cfg(test)]
    pub fn fail_permission_operation(&mut self, operation: PermissionOperation, message: &str) {
        self.permission_failures
            .insert(operation, message.to_string());
    }

    #[cfg(test)]
    pub fn fail_permission_operation_with_error(
        &mut self,
        operation: PermissionOperation,
        error: DeviceOperationError,
    ) {
        self.permission_operation_errors.insert(operation, error);
    }

    #[cfg(test)]
    pub fn fail_launch_app(&mut self, package_name: &str, activity: Option<&str>, message: &str) {
        self.launch_failures.insert(
            (package_name.to_string(), activity.unwrap_or("").to_string()),
            message.to_string(),
        );
    }

    fn install_apk(&mut self, apk_path: &Path, replace_existing: bool) -> Result<(), String> {
        let apk_path = apk_path.to_string_lossy().to_string();
        self.commands.push(vec![
            "install_apk".to_string(),
            apk_path.clone(),
            py_bool(replace_existing).to_string(),
        ]);
        if let Some(message) = self.install_failures.get(&(apk_path, replace_existing)) {
            return Err(message.clone());
        }
        Ok(())
    }

    fn package_installed(&mut self, package_name: &str) -> bool {
        self.commands.push(vec![
            "package_installed".to_string(),
            package_name.to_string(),
        ]);
        self.installed_packages.contains(package_name)
    }

    fn path_exists(&mut self, path: &str) -> bool {
        let privileged = py_bool(root_requirements::is_app_private_path(path));
        self.commands.push(vec![
            "path_exists".to_string(),
            path.to_string(),
            privileged.to_string(),
        ]);
        self.remote_paths.contains(path)
    }

    fn path_is_dir(&mut self, path: &str) -> bool {
        let privileged = py_bool(root_requirements::is_app_private_path(path));
        self.commands.push(vec![
            "path_is_dir".to_string(),
            path.to_string(),
            privileged.to_string(),
        ]);
        self.remote_dirs.contains(path)
    }

    fn apply_permission_operation(&mut self, operation: PermissionOperation) -> Result<(), String> {
        let permission_set = match operation.permission_set() {
            PermissionSetKind::Baseline => "baseline",
            PermissionSetKind::Elevated => "elevated",
        };
        let mut recorded = vec![
            "permission_operation".to_string(),
            permission_set.to_string(),
        ];
        recorded.extend(operation.adb_shell_arguments());
        self.commands.push(recorded);
        if let Some(message) = self.permission_failures.get(&operation) {
            return Err(message.clone());
        }
        Ok(())
    }

    fn launch_app(&mut self, package_name: &str, activity: Option<&str>) -> Result<(), String> {
        let activity = activity.unwrap_or("");
        self.commands.push(vec![
            "launch_app".to_string(),
            package_name.to_string(),
            activity.to_string(),
        ]);
        if let Some(message) = self
            .launch_failures
            .get(&(package_name.to_string(), activity.to_string()))
        {
            return Err(message.clone());
        }
        Ok(())
    }

    fn force_stop_app(&mut self, package_name: &str) -> Result<(), String> {
        self.commands
            .push(vec!["force_stop_app".to_string(), package_name.to_string()]);
        if let Some(message) = self.force_stop_failures.get(package_name) {
            return Err(message.clone());
        }
        Ok(())
    }
}

impl ExecutorDevice for FakeDryRunDevice {
    /// Reports an empty on-device tree because the dry-run adapter records
    /// commands without modeling file contents on the device.
    fn copy_commit_tree_manifest(
        &mut self,
        _root: &str,
    ) -> Result<Vec<CopyManifestEntry>, DeviceOperationError> {
        Ok(Vec::new())
    }

    fn revalidate_root(&mut self) -> Result<(), DeviceOperationError> {
        self.root_preflight_calls = self.root_preflight_calls.saturating_add(1);
        self.commands.push(vec!["root_preflight".to_string()]);
        self.root_preflight_result
            .clone()
            .unwrap_or(Ok(()))
            .map_err(DeviceOperationError::from)
    }

    fn uses_fake_device_filesystem(&self) -> bool {
        #[cfg(test)]
        {
            self.retroarch_configuration.is_none()
        }
        #[cfg(not(test))]
        {
            true
        }
    }

    fn install_apk(
        &mut self,
        apk_path: &Path,
        replace_existing: bool,
    ) -> Result<(), DeviceOperationError> {
        FakeDryRunDevice::install_apk(self, apk_path, replace_existing)
            .map_err(DeviceOperationError::from)
    }

    fn record_installed_package(&mut self, package_name: &str) {
        self.installed_packages.insert(package_name.to_string());
    }

    fn push(&mut self, source: &Path, dest: &str, sync: bool) -> Result<(), DeviceOperationError> {
        self.commands.push(vec![
            if sync { "push_sync" } else { "push" }.to_string(),
            source.to_string_lossy().to_string(),
            dest.to_string(),
        ]);
        #[cfg(test)]
        if self.retroarch_configuration.is_some() {
            return Err(DeviceOperationError::other(
                "fake RetroArch fixture refused staged source upload before helper dispatch",
            ));
        }
        self.remote_paths.insert(dest.to_string());
        if source.is_dir() {
            self.remote_dirs.insert(dest.to_string());
        }
        Ok(())
    }

    fn mkdir_p(&mut self, path: &str) -> Result<(), DeviceOperationError> {
        self.commands
            .push(vec!["mkdir_p".to_string(), path.to_string()]);
        self.remote_paths.insert(path.to_string());
        self.remote_dirs.insert(path.to_string());
        Ok(())
    }

    fn remove_file(&mut self, path: &str) -> Result<(), DeviceOperationError> {
        self.commands
            .push(vec!["remove_file".to_string(), path.to_string()]);
        self.remote_paths.remove(path);
        self.remote_dirs.remove(path);
        Ok(())
    }

    fn remove_tree(&mut self, path: &str) -> Result<(), DeviceOperationError> {
        self.commands
            .push(vec!["remove_tree".to_string(), path.to_string()]);
        let prefix = format!("{}/", path.trim_end_matches('/'));
        self.remote_paths
            .retain(|candidate| candidate != path && !candidate.starts_with(&prefix));
        self.remote_dirs
            .retain(|candidate| candidate != path && !candidate.starts_with(&prefix));
        Ok(())
    }

    fn copy_on_device(
        &mut self,
        source: &str,
        dest: &str,
        recursive: bool,
        privileged: bool,
    ) -> Result<(), DeviceOperationError> {
        self.commands.push(vec![
            "copy_on_device".to_string(),
            source.to_string(),
            dest.to_string(),
            py_bool(recursive).to_string(),
            py_bool(privileged).to_string(),
        ]);
        self.remote_paths.insert(dest.to_string());
        if recursive {
            self.remote_dirs.insert(dest.to_string());
        }
        Ok(())
    }

    fn package_installed(&mut self, package_name: &str) -> Result<bool, DeviceOperationError> {
        Ok(FakeDryRunDevice::package_installed(self, package_name))
    }

    fn path_exists(&mut self, path: &str) -> Result<bool, DeviceOperationError> {
        Ok(FakeDryRunDevice::path_exists(self, path))
    }

    fn path_is_dir(&mut self, path: &str) -> Result<bool, DeviceOperationError> {
        Ok(FakeDryRunDevice::path_is_dir(self, path))
    }

    fn copy_commit_path_is_symlink(&mut self, path: &str) -> Result<bool, DeviceOperationError> {
        self.commands.push(vec![
            "copy_commit_path_is_symlink".to_string(),
            path.to_string(),
        ]);
        Ok(self.remote_symlinks.contains(path))
    }

    #[cfg(test)]
    fn copy_commit_create_directory(&mut self, path: &str) -> Result<(), DeviceOperationError> {
        self.commands.push(vec![
            "copy_commit_create_directory".to_owned(),
            path.to_owned(),
        ]);
        if self.retroarch_configuration.is_none()
            || self.remote_paths.contains(path)
            || self.remote_symlinks.contains(path)
            || !self.remote_dirs.insert(path.to_owned())
        {
            return Err(DeviceOperationError::other(
                "fake staging directory could not be created exclusively",
            ));
        }
        self.remote_paths.insert(path.to_owned());
        Ok(())
    }

    #[cfg(test)]
    fn copy_commit_remove_empty_directory(
        &mut self,
        path: &str,
    ) -> Result<(), DeviceOperationError> {
        self.commands.push(vec![
            "copy_commit_remove_empty_directory".to_owned(),
            path.to_owned(),
        ]);
        let directory_prefix = format!("{}/", path.trim_end_matches('/'));
        let has_descendants = |paths: &HashSet<String>| {
            paths
                .iter()
                .any(|candidate| candidate != path && candidate.starts_with(&directory_prefix))
        };
        if self.retroarch_configuration.is_none()
            || !self.remote_dirs.contains(path)
            || self.remote_symlinks.contains(path)
            || has_descendants(&self.remote_paths)
            || has_descendants(&self.remote_dirs)
            || has_descendants(&self.remote_symlinks)
        {
            return Err(DeviceOperationError::other(
                "fake staging directory could not be removed exactly",
            ));
        }
        self.remote_dirs.remove(path);
        self.remote_paths.remove(path);
        Ok(())
    }

    #[cfg(test)]
    fn copy_commit_path_binding(&mut self, path: &str) -> Result<String, DeviceOperationError> {
        let configuration = self.retroarch_configuration.as_ref().ok_or_else(|| {
            DeviceOperationError::other("adapter does not support selected-path identity binding")
        })?;
        if path != configuration.parent {
            return Err(DeviceOperationError::other(
                "fake RetroArch configuration parent does not match the reviewed path",
            ));
        }
        Ok(configuration.parent_binding.clone())
    }

    #[cfg(test)]
    fn app_process_running_for_user(
        &mut self,
        package_name: &str,
        user_id: u32,
    ) -> Result<bool, DeviceOperationError> {
        let configuration = self.retroarch_configuration.as_ref().ok_or_else(|| {
            DeviceOperationError::other(
                "adapter does not support Android process inspection for an exact user",
            )
        })?;
        if package_name != configuration.package_id || user_id != configuration.user_id {
            return Err(DeviceOperationError::other(
                "fake RetroArch process identity does not match the reviewed target",
            ));
        }
        Ok(false)
    }

    #[cfg(test)]
    fn copy_commit_read_retroarch_config(
        &mut self,
        parent: &str,
        parent_binding: &str,
    ) -> Result<Vec<u8>, DeviceOperationError> {
        let configuration = self.retroarch_configuration.as_ref().ok_or_else(|| {
            DeviceOperationError::other(
                "adapter does not support no-follow RetroArch configuration reads",
            )
        })?;
        if parent != configuration.parent || parent_binding != configuration.parent_binding {
            return Err(DeviceOperationError::other(
                "fake RetroArch configuration parent identity changed",
            ));
        }
        Ok(configuration.original_bytes.clone())
    }

    fn apply_permission_operation(
        &mut self,
        operation: PermissionOperation,
    ) -> Result<(), DeviceOperationError> {
        #[cfg(test)]
        if let Some(error) = self.permission_operation_errors.get(&operation) {
            return Err(error.clone());
        }
        FakeDryRunDevice::apply_permission_operation(self, operation)
            .map_err(DeviceOperationError::from)
    }

    fn launch_app(
        &mut self,
        package_name: &str,
        activity: Option<&str>,
    ) -> Result<(), DeviceOperationError> {
        FakeDryRunDevice::launch_app(self, package_name, activity)
            .map_err(DeviceOperationError::from)
    }

    fn force_stop_app(&mut self, package_name: &str) -> Result<(), DeviceOperationError> {
        FakeDryRunDevice::force_stop_app(self, package_name).map_err(DeviceOperationError::from)
    }
}

#[cfg(test)]
mod fake_copy_commit_directory_tests {
    use super::*;

    fn device_with_configuration() -> FakeDryRunDevice {
        FakeDryRunDevice {
            retroarch_configuration: Some(FakeRetroArchConfiguration {
                parent: "/storage/emulated/0/RetroArch".to_owned(),
                package_id: "com.example.retroarch".to_owned(),
                user_id: 0,
                parent_binding: "fake-retroarch-parent-binding-v1".to_owned(),
                original_bytes: Vec::new(),
            }),
            ..FakeDryRunDevice::default()
        }
    }

    #[test]
    fn copy_commit_directory_creation_rejects_an_existing_file() {
        let mut device = device_with_configuration();
        let path = "/storage/emulated/0/RetroArch/.emuchef-stage";
        device.remote_paths.insert(path.to_owned());

        assert!(device.copy_commit_create_directory(path).is_err());
        assert!(device.remote_paths.contains(path));
        assert!(!device.remote_dirs.contains(path));
    }

    #[test]
    fn copy_commit_directory_cleanup_rejects_descendants_without_removing_state() {
        let mut device = device_with_configuration();
        let path = "/storage/emulated/0/RetroArch/.emuchef-stage";
        let nested_directory = format!("{path}/nested");
        let nested_file = format!("{nested_directory}/artifact");
        let nested_symlink = format!("{path}/nested-link");
        let sibling_file = format!("{path}-sibling/artifact");
        device
            .remote_dirs
            .extend([path.to_owned(), nested_directory.clone()]);
        device.remote_paths.extend([
            path.to_owned(),
            nested_directory.clone(),
            nested_file.clone(),
            sibling_file.clone(),
        ]);
        device.remote_symlinks.insert(nested_symlink.clone());

        assert!(device.copy_commit_remove_empty_directory(path).is_err());
        assert!(device.remote_dirs.contains(path));
        assert!(device.remote_paths.contains(path));
        assert!(device.remote_dirs.contains(&nested_directory));
        assert!(device.remote_paths.contains(&nested_file));
        assert!(device.remote_symlinks.contains(&nested_symlink));

        device.remote_dirs.remove(&nested_directory);
        device.remote_paths.remove(&nested_directory);
        device.remote_paths.remove(&nested_file);
        device.remote_symlinks.remove(&nested_symlink);
        assert!(device.copy_commit_remove_empty_directory(path).is_ok());
        assert!(!device.remote_dirs.contains(path));
        assert!(!device.remote_paths.contains(path));
        assert!(device.remote_paths.contains(&sibling_file));
    }

    #[test]
    fn copy_commit_directory_cleanup_rejects_a_symlink_at_the_root() {
        let mut device = device_with_configuration();
        let path = "/storage/emulated/0/RetroArch/.emuchef-stage";
        device.remote_dirs.insert(path.to_owned());
        device.remote_paths.insert(path.to_owned());
        device.remote_symlinks.insert(path.to_owned());

        assert!(device.copy_commit_remove_empty_directory(path).is_err());
        assert!(device.remote_dirs.contains(path));
        assert!(device.remote_paths.contains(path));
        assert!(device.remote_symlinks.contains(path));
    }
}

pub(crate) fn map_adb_error(error: adb::AdbCommandError) -> DeviceOperationError {
    match error {
        adb::AdbCommandError::TimedOut { cleanup, .. } => DeviceOperationError::timed_out(cleanup),
        adb::AdbCommandError::CommandFailed { .. } => DeviceOperationError {
            kind: DeviceOperationKind::CommandFailed,
            message: adb::ADB_COMMAND_FAILURE_MESSAGE.to_string(),
            cleanup: None,
        },
        adb::AdbCommandError::DeviceOffline => {
            DeviceOperationError::transport(DeviceOperationKind::DeviceOffline)
        }
        adb::AdbCommandError::DeviceUnauthorized => {
            DeviceOperationError::transport(DeviceOperationKind::DeviceUnauthorized)
        }
        adb::AdbCommandError::DeviceDisconnected => {
            DeviceOperationError::transport(DeviceOperationKind::DeviceDisconnected)
        }
        adb::AdbCommandError::DeviceStorageExhausted => DeviceOperationError::storage_exhausted(),
        adb::AdbCommandError::AdbServerUnavailable => {
            DeviceOperationError::transport(DeviceOperationKind::AdbServerUnavailable)
        }
        adb::AdbCommandError::TransportReset => {
            DeviceOperationError::transport(DeviceOperationKind::TransportReset)
        }
        adb::AdbCommandError::TransportFailure => {
            DeviceOperationError::transport(DeviceOperationKind::TransportFailure)
        }
        adb::AdbCommandError::DeviceIdentityChanged { phase } => {
            DeviceOperationError::identity(DeviceOperationKind::DeviceIdentityChanged(phase), phase)
        }
        adb::AdbCommandError::DeviceIdentityUnverified { phase } => DeviceOperationError::identity(
            DeviceOperationKind::DeviceIdentityUnverified(phase),
            phase,
        ),
        adb::AdbCommandError::RestrictedExecutionIdentityUnverified { phase } => {
            DeviceOperationError::identity(
                DeviceOperationKind::DeviceIdentityUnverified(phase),
                phase,
            )
        }
        adb::AdbCommandError::RestrictedExecutionPrivilegedEffectDenied => DeviceOperationError {
            kind: DeviceOperationKind::RestrictedExecutionDenied,
            message: "Restricted execution denied a privileged device operation.".to_string(),
            cleanup: None,
        },
        adb::AdbCommandError::ProcessFailed { cleanup, .. } => DeviceOperationError {
            kind: DeviceOperationKind::ProcessFailed,
            message: "The device process failed before a trustworthy result was available."
                .to_string(),
            cleanup: Some(cleanup),
        },
        adb::AdbCommandError::RootDenied => DeviceOperationError {
            kind: DeviceOperationKind::RootDenied,
            message: "Root access was denied by the device.".to_string(),
            cleanup: None,
        },
        adb::AdbCommandError::RootUnavailable => DeviceOperationError {
            kind: DeviceOperationKind::RootUnavailable,
            message: "Root access is unavailable on this device.".to_string(),
            cleanup: None,
        },
        adb::AdbCommandError::RootAuthorityRevoked => DeviceOperationError {
            kind: DeviceOperationKind::RootAuthorityRevoked,
            message: adb::ROOT_AUTHORITY_REVOKED_MESSAGE.to_string(),
            cleanup: None,
        },
        adb::AdbCommandError::RootAuthorityUnverified => DeviceOperationError {
            kind: DeviceOperationKind::RootAuthorityUnverified,
            message: "Continued root authority could not be confirmed safely.".to_string(),
            cleanup: None,
        },
        adb::AdbCommandError::Resolution(message)
            if message.starts_with("android_signing_failed:") =>
        {
            DeviceOperationError {
                kind: DeviceOperationKind::InstallSigningRejected,
                message: "The device operation could not be started or completed safely."
                    .to_string(),
                cleanup: None,
            }
        }
        adb::AdbCommandError::Resolution(message)
            if message.starts_with("android_version_failed:") =>
        {
            DeviceOperationError {
                kind: DeviceOperationKind::InstallVersionRejected,
                message: "The device operation could not be started or completed safely."
                    .to_string(),
                cleanup: None,
            }
        }
        adb::AdbCommandError::Resolution(message)
            if message.starts_with("android_install_failed:") =>
        {
            DeviceOperationError {
                kind: DeviceOperationKind::InstallRejected,
                message: "The device operation could not be started or completed safely."
                    .to_string(),
                cleanup: None,
            }
        }
        adb::AdbCommandError::Resolution(_) | adb::AdbCommandError::RootCheckFailed => {
            DeviceOperationError::other(
                "The device operation could not be started or completed safely.",
            )
        }
    }
}

fn real_adb_error<E: adb::AdbCommandExecutor>(
    device: &mut adb::RealAdbDevice<E>,
    fallback: String,
) -> DeviceOperationError {
    let mutation_precedes_root_failure = device.root_authority_failure_after_mutation();
    device
        .take_last_error()
        .map(|error| {
            let root_failure = matches!(
                error,
                adb::AdbCommandError::RootAuthorityRevoked
                    | adb::AdbCommandError::RootAuthorityUnverified
            );
            let mut mapped = map_adb_error(error);
            if root_failure && mutation_precedes_root_failure {
                mapped.message =
                    crate::executor::root_authority::ROOT_AUTHORITY_FAILURE_AFTER_MUTATION_MARKER
                        .to_string();
            }
            mapped
        })
        .unwrap_or_else(|| DeviceOperationError::other(fallback))
}

impl<E: adb::AdbCommandExecutor> ExecutorDevice for adb::RealAdbDevice<E> {
    fn configure_identity_guard(&mut self, target: Option<&TargetDeviceBinding>) {
        adb::RealAdbDevice::configure_identity_guard(self, target);
    }

    fn configure_root_authority(&mut self, reviewed_root_authorized: bool) {
        adb::RealAdbDevice::configure_root_authority(self, reviewed_root_authorized);
    }
    fn configure_root_shell_route(&mut self, route: Option<crate::planner::RootShellRoute>) {
        adb::RealAdbDevice::configure_root_shell_route(self, route);
    }

    fn owns_per_command_root_authority(&self) -> bool {
        true
    }

    fn revalidate_root(&mut self) -> Result<(), DeviceOperationError> {
        adb::RealAdbDevice::check_root(self).map_err(|message| real_adb_error(self, message))
    }

    fn install_apk(
        &mut self,
        apk_path: &Path,
        replace_existing: bool,
    ) -> Result<(), DeviceOperationError> {
        adb::RealAdbDevice::install_apk(self, apk_path, replace_existing)
            .map_err(|message| real_adb_error(self, message))
    }

    fn push(&mut self, source: &Path, dest: &str, sync: bool) -> Result<(), DeviceOperationError> {
        adb::RealAdbDevice::push(self, source, dest, sync)
            .map_err(|message| real_adb_error(self, message))
    }

    fn mkdir_p(&mut self, path: &str) -> Result<(), DeviceOperationError> {
        adb::RealAdbDevice::mkdir_p(self, path).map_err(|message| real_adb_error(self, message))
    }

    fn remove_file(&mut self, path: &str) -> Result<(), DeviceOperationError> {
        adb::RealAdbDevice::remove_file(self, path).map_err(|message| real_adb_error(self, message))
    }

    fn remove_tree(&mut self, path: &str) -> Result<(), DeviceOperationError> {
        adb::RealAdbDevice::remove_tree(self, path).map_err(|message| real_adb_error(self, message))
    }

    fn copy_on_device(
        &mut self,
        source: &str,
        dest: &str,
        recursive: bool,
        privileged: bool,
    ) -> Result<(), DeviceOperationError> {
        adb::RealAdbDevice::copy_on_device(self, source, dest, recursive, privileged)
            .map_err(|message| real_adb_error(self, message))
    }

    fn package_installed(&mut self, package_name: &str) -> Result<bool, DeviceOperationError> {
        adb::RealAdbDevice::package_installed(self, package_name)
            .map_err(|message| real_adb_error(self, message))
    }

    fn path_exists(&mut self, path: &str) -> Result<bool, DeviceOperationError> {
        adb::RealAdbDevice::path_exists(self, path).map_err(|message| real_adb_error(self, message))
    }

    fn path_is_dir(&mut self, path: &str) -> Result<bool, DeviceOperationError> {
        adb::RealAdbDevice::path_is_dir(self, path).map_err(|message| real_adb_error(self, message))
    }

    fn copy_commit_tree_manifest(
        &mut self,
        root: &str,
    ) -> Result<Vec<CopyManifestEntry>, DeviceOperationError> {
        adb::RealAdbDevice::copy_commit_tree_manifest(self, root).map_err(map_adb_error)
    }

    fn copy_commit_path_binding(&mut self, path: &str) -> Result<String, DeviceOperationError> {
        adb::RealAdbDevice::copy_commit_path_binding(self, path).map_err(map_adb_error)
    }

    fn copy_commit_path_exists(&mut self, path: &str) -> Result<bool, DeviceOperationError> {
        adb::RealAdbDevice::copy_commit_path_exists(self, path).map_err(map_adb_error)
    }

    fn copy_commit_path_is_symlink(&mut self, path: &str) -> Result<bool, DeviceOperationError> {
        adb::RealAdbDevice::copy_commit_path_is_symlink(self, path).map_err(map_adb_error)
    }

    fn copy_commit_verify_setup_location(
        &mut self,
        binding: &StorageTargetBinding,
    ) -> Result<(), DeviceOperationError> {
        adb::RealAdbDevice::copy_commit_verify_setup_location(self, binding).map_err(map_adb_error)
    }

    fn copy_commit_create_directory(&mut self, path: &str) -> Result<(), DeviceOperationError> {
        adb::RealAdbDevice::copy_commit_create_directory(self, path).map_err(map_adb_error)
    }

    fn copy_commit_remove_empty_directory(
        &mut self,
        path: &str,
    ) -> Result<(), DeviceOperationError> {
        adb::RealAdbDevice::copy_commit_remove_empty_directory(self, path).map_err(map_adb_error)
    }

    fn copy_commit_prepare_mutation_helper(
        &mut self,
        stage_root: &str,
        helper_path: &str,
    ) -> Result<(), DeviceOperationError> {
        adb::RealAdbDevice::copy_commit_prepare_mutation_helper(self, stage_root, helper_path)
            .map_err(map_adb_error)
    }

    fn copy_commit_apply_selected_root_mutation(
        &mut self,
        selected_root: &str,
        destination_binding: &str,
        stage_root: &str,
        helper_path: &str,
        expected_entry: &str,
        mutation: &CopyCommitMutation,
    ) -> Result<(), DeviceOperationError> {
        adb::RealAdbDevice::copy_commit_apply_selected_root_mutation(
            self,
            selected_root,
            destination_binding,
            stage_root,
            helper_path,
            expected_entry,
            mutation,
        )
        .map_err(map_adb_error)
    }

    fn copy_commit_read_retroarch_config(
        &mut self,
        parent: &str,
        parent_binding: &str,
    ) -> Result<Vec<u8>, DeviceOperationError> {
        adb::RealAdbDevice::copy_commit_read_retroarch_config(self, parent, parent_binding)
            .map_err(map_adb_error)
    }

    fn copy_commit_create_file_exclusive(
        &mut self,
        selected_root: &str,
        destination_binding: &str,
        stage_root: &str,
        helper_path: &str,
        relative_path: &str,
        package_name: &str,
        user_id: u32,
        expected_absence: &str,
        expected_source_sha256: &str,
        expected_source_length: u64,
        operation_id: &str,
        before_helper_dispatch: &mut dyn FnMut() -> Result<(), String>,
        after_remote_quiescent: &mut dyn FnMut(CopyCommitRemoteOutcome) -> Result<(), String>,
    ) -> Result<CopyCommitConfigurationWriteOutcome, DeviceOperationError> {
        adb::RealAdbDevice::copy_commit_create_file_exclusive(
            self,
            selected_root,
            destination_binding,
            stage_root,
            helper_path,
            relative_path,
            package_name,
            user_id,
            expected_absence,
            expected_source_sha256,
            expected_source_length,
            operation_id,
            before_helper_dispatch,
            after_remote_quiescent,
        )
        .map_err(map_adb_error)
    }

    fn copy_commit_replace_retroarch_config(
        &mut self,
        selected_root: &str,
        destination_binding: &str,
        stage_root: &str,
        helper_path: &str,
        relative_path: &str,
        package_name: &str,
        user_id: u32,
        expected_original_sha256: &str,
        expected_original_length: u64,
        expected_source_sha256: &str,
        expected_source_length: u64,
        operation_id: &str,
        before_helper_dispatch: &mut dyn FnMut() -> Result<(), String>,
        after_remote_quiescent: &mut dyn FnMut(CopyCommitRemoteOutcome) -> Result<(), String>,
    ) -> Result<CopyCommitConfigurationWriteOutcome, DeviceOperationError> {
        adb::RealAdbDevice::copy_commit_replace_retroarch_config(
            self,
            selected_root,
            destination_binding,
            stage_root,
            helper_path,
            relative_path,
            package_name,
            user_id,
            expected_original_sha256,
            expected_original_length,
            expected_source_sha256,
            expected_source_length,
            operation_id,
            before_helper_dispatch,
            after_remote_quiescent,
        )
        .map_err(map_adb_error)
    }

    fn copy_commit_cleanup_mutation_helper(
        &mut self,
        helper_path: &str,
    ) -> Result<(), DeviceOperationError> {
        adb::RealAdbDevice::copy_commit_cleanup_mutation_helper(self, helper_path)
            .map_err(map_adb_error)
    }

    fn apply_permission_operation(
        &mut self,
        operation: PermissionOperation,
    ) -> Result<(), DeviceOperationError> {
        adb::RealAdbDevice::apply_permission_operation(self, operation)
            .map_err(|message| real_adb_error(self, message))
    }

    fn launch_app(
        &mut self,
        package_name: &str,
        activity: Option<&str>,
    ) -> Result<(), DeviceOperationError> {
        adb::RealAdbDevice::launch_app(self, package_name, activity)
            .map_err(|message| real_adb_error(self, message))
    }

    fn force_stop_app(&mut self, package_name: &str) -> Result<(), DeviceOperationError> {
        adb::RealAdbDevice::force_stop_app(self, package_name)
            .map_err(|message| real_adb_error(self, message))
    }

    fn force_stop_app_for_user(
        &mut self,
        package_name: &str,
        user_id: u32,
    ) -> Result<(), DeviceOperationError> {
        adb::RealAdbDevice::force_stop_app_for_user(self, package_name, user_id)
            .map_err(|message| real_adb_error(self, message))
    }

    #[cfg(test)]
    fn app_process_running(&mut self, package_name: &str) -> Result<bool, DeviceOperationError> {
        adb::RealAdbDevice::app_process_running(self, package_name)
            .map_err(|message| real_adb_error(self, message))
    }

    fn app_process_running_for_user(
        &mut self,
        package_name: &str,
        user_id: u32,
    ) -> Result<bool, DeviceOperationError> {
        adb::RealAdbDevice::app_process_running_for_user(self, package_name, user_id)
            .map_err(|message| real_adb_error(self, message))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SandboxRoots {
    pub(crate) runtime_root: PathBuf,
    pub(crate) cache_root: PathBuf,
    pub(crate) fake_device_root: PathBuf,
    pub(crate) read_only_roots: Vec<PathBuf>,
}

impl SandboxRoots {
    pub(crate) fn ensure_read_allowed(&self, path: &Path) -> Result<(), StepFailure> {
        let normalized = path
            .canonicalize()
            .map(|path| normalize_path(&path))
            .unwrap_or_else(|_| normalize_path(path));
        if self
            .allowed_read_roots()
            .iter()
            .any(|root| normalized.starts_with(root))
        {
            return Ok(());
        }
        Err(StepFailure::new(format!(
            "sandbox read rejected outside allowed roots: {}",
            path.display()
        )))
    }

    pub(crate) fn ensure_runtime_or_cache_write(&self, path: &Path) -> Result<(), StepFailure> {
        let normalized = normalize_path(path);
        let runtime_root = normalize_path(&self.runtime_root);
        let cache_root = normalize_path(&self.cache_root);
        if normalized.starts_with(&runtime_root) {
            reject_symlink_ancestor(&self.runtime_root, path)?;
            reject_existing_symlink(path)?;
            return Ok(());
        }
        if normalized.starts_with(&cache_root) {
            reject_symlink_ancestor(&self.cache_root, path)?;
            reject_existing_symlink(path)?;
            return Ok(());
        }
        Err(StepFailure::new(format!(
            "sandbox write rejected outside runtime/cache roots: {}",
            path.display()
        )))
    }

    fn fake_device_path(&self, device_path: &str) -> Result<PathBuf, StepFailure> {
        if !device_path.starts_with('/') {
            return Err(StepFailure::new(format!(
                "fake device path must be absolute: {device_path}"
            )));
        }
        let relative = fake_device_relative_components(Path::new(device_path))?;
        let path = normalize_path(&self.fake_device_root.join(relative));
        let fake_device_root = normalize_path(&self.fake_device_root);
        if path.starts_with(&fake_device_root) {
            Ok(path)
        } else {
            Err(StepFailure::new(format!(
                "path traversal rejected for fake device path: {device_path}"
            )))
        }
    }

    fn extract_zip_to_directory(
        &self,
        archive_path: &Path,
        dest_dir: &Path,
    ) -> Result<Vec<PathBuf>, StepFailure> {
        let operation = self.extract_zip_to_directory_inner(archive_path, dest_dir);
        if operation.is_err() {
            return combine_operation_and_cleanup(operation, remove_host_staging(dest_dir));
        }
        operation
    }

    fn extract_zip_to_directory_inner(
        &self,
        archive_path: &Path,
        dest_dir: &Path,
    ) -> Result<Vec<PathBuf>, StepFailure> {
        self.ensure_runtime_or_cache_write(dest_dir)?;
        let file =
            fs::File::open(archive_path).map_err(|error| StepFailure::new(error.to_string()))?;
        let mut archive = zip::ZipArchive::new(file)
            .map_err(|_| StepFailure::new("File is not a zip file".to_string()))?;
        let mut entries = Vec::new();
        let mut declared_paths = HashMap::new();
        for index in 0..archive.len() {
            let file = archive
                .by_index(index)
                .map_err(|error| StepFailure::new(error.to_string()))?;
            let entry_name = file.name().to_string();
            if file.is_symlink() {
                return Err(StepFailure::new(format!(
                    "symlink archive entry rejected: {entry_name}"
                )));
            }
            let relative = archive_relative_components(Path::new(&entry_name))?;
            let is_dir = file.is_dir() || entry_name.ends_with('/');
            if declared_paths.insert(relative.clone(), is_dir).is_some() {
                return Err(StepFailure::new(format!(
                    "duplicate archive entry rejected: {entry_name}"
                )));
            }
            let target = normalize_path(&dest_dir.join(relative));
            if !target.starts_with(normalize_path(dest_dir)) {
                return Err(StepFailure::new(format!(
                    "unsafe archive entry rejected: {entry_name}"
                )));
            }
            self.ensure_runtime_or_cache_write(&target)?;
            entries.push((index, entry_name, target, is_dir));
        }
        for path in declared_paths.keys() {
            for ancestor in path.ancestors().skip(1) {
                if ancestor.as_os_str().is_empty() {
                    break;
                }
                if declared_paths.get(ancestor) == Some(&false) {
                    return Err(StepFailure::new(format!(
                        "archive path conflict rejected: {}",
                        path.display()
                    )));
                }
            }
        }
        fs::create_dir_all(dest_dir).map_err(|error| StepFailure::new(error.to_string()))?;
        for (index, entry_name, target, is_dir) in entries {
            let mut file = archive
                .by_index(index)
                .map_err(|error| StepFailure::new(error.to_string()))?;
            reject_symlink_ancestor(dest_dir, &target)?;
            reject_existing_symlink(&target)?;
            if is_dir || entry_name.ends_with('/') {
                fs::create_dir_all(&target).map_err(|error| StepFailure::new(error.to_string()))?;
            } else {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|error| StepFailure::new(error.to_string()))?;
                }
                let mut output = fs::File::create(&target)
                    .map_err(|error| StepFailure::new(error.to_string()))?;
                io::copy(&mut file, &mut output)
                    .map_err(|error| StepFailure::new(error.to_string()))?;
            }
        }
        let mut children = fs::read_dir(dest_dir)
            .map_err(|error| StepFailure::new(error.to_string()))?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| StepFailure::new(error.to_string()))?;
        children.sort();
        if children.is_empty() {
            Ok(vec![dest_dir.to_path_buf()])
        } else {
            Ok(children)
        }
    }

    fn copy_host_source_to_fake_device(
        &self,
        source: &RuntimeValue,
        dest: &str,
        copy_policy: &str,
        dest_kind: Option<&str>,
    ) -> Result<Vec<String>, StepFailure> {
        match source.type_name.as_str() {
            "file_path" => {
                let source_path = source_path_from_value(source)?;
                self.ensure_read_allowed(&source_path)?;
                let (target, dest_is_dir) = self.file_target_path(&source_path, dest, dest_kind)?;
                if copy_policy == "replace" && target.exists() {
                    self.remove_fake_device_path(&target)?;
                }
                self.copy_path(&source_path, &target)?;
                Ok(vec![device_file_target(&source_path, dest, dest_is_dir)])
            }
            "directory_path" => {
                let source_path = source_path_from_value(source)?;
                self.ensure_read_allowed(&source_path)?;
                let target_dir = self.fake_device_path(dest)?;
                // Directory-style `sync` mirrors the source. File and path-list
                // policy handling intentionally remains in its own branch.
                if matches!(copy_policy, "replace" | "sync") && target_dir.exists() {
                    self.remove_fake_device_path(&target_dir)?;
                }
                reject_symlink_ancestor(&self.fake_device_root, &target_dir)?;
                reject_existing_symlink(&target_dir)?;
                fs::create_dir_all(&target_dir)
                    .map_err(|error| StepFailure::new(error.to_string()))?;
                let mut copied = Vec::new();
                for child in sorted_children(&source_path)? {
                    let child_name = child
                        .file_name()
                        .expect("source child should have a basename")
                        .to_string_lossy()
                        .to_string();
                    let target = target_dir.join(&child_name);
                    self.copy_path(&child, &target)?;
                    copied.push(join_device_path(dest, &child_name));
                }
                Ok(copied)
            }
            "path_list" => {
                let target_dir = self.fake_device_path(dest)?;
                if copy_policy == "replace" && target_dir.exists() {
                    self.remove_fake_device_path(&target_dir)?;
                }
                reject_symlink_ancestor(&self.fake_device_root, &target_dir)?;
                reject_existing_symlink(&target_dir)?;
                fs::create_dir_all(&target_dir)
                    .map_err(|error| StepFailure::new(error.to_string()))?;
                let mut copied = Vec::new();
                for item in source.value.as_array().cloned().unwrap_or_default() {
                    let Some(item) = item.as_str() else {
                        return Err(StepFailure::new(
                            "copy_files path_list source values must be strings".to_string(),
                        ));
                    };
                    let source_path = PathBuf::from(item);
                    self.ensure_read_allowed(&source_path)?;
                    let child_name = source_path
                        .file_name()
                        .ok_or_else(|| {
                            StepFailure::new(format!(
                                "copy_files source path has no basename: {item}"
                            ))
                        })?
                        .to_string_lossy()
                        .to_string();
                    let target = target_dir.join(&child_name);
                    self.copy_path(&source_path, &target)?;
                    copied.push(join_device_path(dest, &child_name));
                }
                Ok(copied)
            }
            other => Err(StepFailure::new(format!(
                "copy_files does not support source runtime type {other:?}."
            ))),
        }
    }

    fn file_target_path(
        &self,
        source_path: &Path,
        dest: &str,
        dest_kind: Option<&str>,
    ) -> Result<(PathBuf, bool), StepFailure> {
        let dest_path = self.fake_device_path(dest)?;
        if dest_kind == Some("file") && dest_path.is_dir() {
            return Err(StepFailure::new(
                "copy_files exact file target is an existing directory".to_string(),
            ));
        }
        if dest_kind == Some("directory") {
            reject_symlink_ancestor(&self.fake_device_root, &dest_path)?;
            reject_existing_symlink(&dest_path)?;
            fs::create_dir_all(&dest_path).map_err(|error| StepFailure::new(error.to_string()))?;
        }
        if dest_path.is_dir() {
            Ok((
                dest_path.join(
                    source_path
                        .file_name()
                        .expect("source file should have basename"),
                ),
                true,
            ))
        } else {
            Ok((dest_path, false))
        }
    }

    fn copy_path(&self, source: &Path, target: &Path) -> Result<(), StepFailure> {
        reject_existing_symlink(source)?;
        reject_symlink_ancestor(&self.fake_device_root, target)?;
        reject_existing_symlink(target)?;
        let fake_device_root = normalize_path(&self.fake_device_root);
        let normalized_target = normalize_path(target);
        if !normalized_target.starts_with(&fake_device_root) {
            return Err(StepFailure::new(format!(
                "sandbox write rejected outside fake device root: {}",
                target.display()
            )));
        }
        if source.is_dir() {
            copy_dir_recursive(source, target, &self.fake_device_root)
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|error| StepFailure::new(error.to_string()))?;
            }
            fs::copy(source, target)
                .map(|_| ())
                .map_err(|error| StepFailure::new(error.to_string()))
        }
    }

    fn remove_fake_device_path(&self, path: &Path) -> Result<(), StepFailure> {
        let normalized = normalize_path(path);
        if !normalized.starts_with(normalize_path(&self.fake_device_root)) {
            return Err(StepFailure::new(format!(
                "delete rejected outside fake device root: {}",
                path.display()
            )));
        }
        reject_symlink_ancestor(&self.fake_device_root, path)?;
        reject_existing_symlink(path)?;
        if path.is_dir() {
            fs::remove_dir_all(path).map_err(|error| StepFailure::new(error.to_string()))
        } else if path.exists() {
            fs::remove_file(path).map_err(|error| StepFailure::new(error.to_string()))
        } else {
            Ok(())
        }
    }

    fn allowed_read_roots(&self) -> Vec<PathBuf> {
        let mut roots = vec![
            normalize_path(&self.runtime_root),
            normalize_path(&self.cache_root),
            normalize_path(&self.fake_device_root),
        ];
        roots.extend(
            [&self.runtime_root, &self.cache_root, &self.fake_device_root]
                .into_iter()
                .filter_map(|root| root.canonicalize().ok())
                .map(|root| normalize_path(&root)),
        );
        roots.extend(self.read_only_roots.iter().map(|root| normalize_path(root)));
        roots.extend(
            self.read_only_roots
                .iter()
                .filter_map(|root| root.canonicalize().ok())
                .map(|root| normalize_path(&root)),
        );
        roots
    }
}

#[derive(Debug, Default)]
struct ExecutionState {
    steps: HashMap<String, StepRuntimeState>,
    artifacts: HashMap<String, ArtifactRuntimeState>,
    inputs: HashMap<String, RuntimeValue>,
}

impl ExecutionState {
    fn from_plan(plan: &ExecutionPlan) -> Self {
        Self {
            steps: HashMap::new(),
            inputs: plan
                .inputs
                .iter()
                .map(|input| (input.id.clone(), input.value.clone()))
                .collect(),
            artifacts: plan
                .artifacts
                .iter()
                .map(|artifact| {
                    (
                        artifact.id.clone(),
                        ArtifactRuntimeState {
                            status: ArtifactRuntimeStatus::Pending,
                            local_path: None,
                            resolved_url: None,
                            filename: None,
                            cache_hit: false,
                            error: None,
                            resolved_release: None,
                            resolved_artifact: None,
                            verified_path_guard: None,
                        },
                    )
                })
                .collect(),
        }
    }
}

#[derive(Clone, Debug)]
struct StepRuntimeState {
    status: StepRuntimeStatus,
    outputs: OrderedMap<RuntimeValue>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum StepRuntimeStatus {
    Skipped,
    Blocked,
    Succeeded,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ArtifactRuntimeStatus {
    Pending,
    Resolved,
    Failed,
}

impl ArtifactRuntimeStatus {
    fn as_status_value(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Resolved => "resolved",
            Self::Failed => "failed",
        }
    }
}

#[derive(Clone, Debug)]
struct ArtifactRuntimeState {
    status: ArtifactRuntimeStatus,
    local_path: Option<String>,
    resolved_url: Option<String>,
    filename: Option<String>,
    cache_hit: bool,
    error: Option<String>,
    resolved_release: Option<ExecutionResolvedRelease>,
    resolved_artifact: Option<ExecutionResolvedArtifact>,
    verified_path_guard: Option<Arc<TempPath>>,
}

#[derive(Clone, Debug)]
pub(crate) struct StepFailure {
    pub(crate) message: String,
    outputs: OrderedMap<RuntimeValue>,
    pub(crate) failure_kind: Option<StepFailureKind>,
    pub(crate) cleanup: Option<ProcessCleanup>,
}

impl StepFailure {
    fn new(message: String) -> Self {
        Self {
            message,
            outputs: OrderedMap::new(),
            failure_kind: None,
            cleanup: None,
        }
    }
}

impl From<DeviceOperationError> for StepFailure {
    fn from(error: DeviceOperationError) -> Self {
        let failure_kind = match error.kind {
            DeviceOperationKind::TimedOut => Some(StepFailureKind::OperationTimedOut),
            DeviceOperationKind::CommandFailed => Some(StepFailureKind::OperationCommandFailed),
            DeviceOperationKind::ProcessFailed => Some(StepFailureKind::OperationProcessFailed),
            DeviceOperationKind::DeviceOffline => Some(StepFailureKind::DeviceOffline),
            DeviceOperationKind::DeviceUnauthorized => Some(StepFailureKind::DeviceUnauthorized),
            DeviceOperationKind::DeviceDisconnected => Some(StepFailureKind::DeviceDisconnected),
            DeviceOperationKind::DeviceStorageExhausted => {
                Some(StepFailureKind::DeviceStorageExhausted)
            }
            DeviceOperationKind::AdbServerUnavailable => {
                Some(StepFailureKind::AdbServerUnavailable)
            }
            DeviceOperationKind::TransportReset => Some(StepFailureKind::TransportReset),
            DeviceOperationKind::TransportFailure => Some(StepFailureKind::TransportFailure),
            DeviceOperationKind::DeviceIdentityChanged(phase) => {
                Some(StepFailureKind::DeviceIdentityChanged(phase))
            }
            DeviceOperationKind::DeviceIdentityUnverified(phase) => {
                Some(StepFailureKind::DeviceIdentityUnverified(phase))
            }
            DeviceOperationKind::RootAuthorityRevoked => {
                Some(StepFailureKind::RootAuthorityRevoked)
            }
            DeviceOperationKind::RootAuthorityUnverified => {
                Some(StepFailureKind::RootAuthorityUnverified)
            }
            DeviceOperationKind::RestrictedExecutionDenied => {
                Some(StepFailureKind::RestrictedExecutionDenied)
            }
            DeviceOperationKind::RootDenied => Some(StepFailureKind::RootDenied),
            DeviceOperationKind::RootUnavailable => Some(StepFailureKind::RootUnavailable),
            DeviceOperationKind::InstallSigningRejected => {
                Some(StepFailureKind::InstallSigningRejected)
            }
            DeviceOperationKind::InstallVersionRejected => {
                Some(StepFailureKind::InstallVersionRejected)
            }
            DeviceOperationKind::InstallRejected => Some(StepFailureKind::InstallRejected),
            DeviceOperationKind::Other => Some(StepFailureKind::OperationFailed),
        };
        Self {
            message: error.message,
            outputs: OrderedMap::new(),
            failure_kind,
            cleanup: error.cleanup,
        }
    }
}

impl From<CopyCommitError> for StepFailure {
    fn from(error: CopyCommitError) -> Self {
        match error {
            CopyCommitError::DeviceOperation(error) => error.into(),
            other => Self::new(other.to_string()),
        }
    }
}

fn copy_commit_report_failure(
    report: crate::executor::copy_commit::CopyCommitReport,
) -> StepFailure {
    let message = format!(
        "copy commit did not complete: {}",
        report
            .error
            .as_deref()
            .unwrap_or("selected destination state is incomplete or uncertain")
    );
    let mut failure = report
        .internal_device_error
        .clone()
        .map(StepFailure::from)
        .unwrap_or_else(|| StepFailure::new(message.clone()));
    failure.message = message;
    let value = serde_json::to_value(&report).unwrap_or_else(|error| {
        json!({
            "succeeded": false,
            "outcome": "uncertain",
            "error": format!("copy commit report serialization failed: {error}"),
        })
    });
    failure.outputs.insert(
        "copy_commit_report".to_string(),
        RuntimeValue {
            type_name: "copy_commit_report".to_string(),
            value,
            location: Some("device".to_string()),
        },
    );
    failure
}

fn host_staging_cleanup_failure() -> StepFailure {
    let mut outputs = OrderedMap::new();
    outputs.insert(
        "cleanup_report".to_string(),
        RuntimeValue {
            type_name: "object".to_string(),
            value: json!({
                "classification": "host_staging_cleanup_failed",
                "status": "failed",
            }),
            location: None,
        },
    );
    StepFailure {
        message: "host_staging_cleanup_failed: temporary extraction staging could not be removed."
            .to_string(),
        outputs,
        failure_kind: None,
        cleanup: None,
    }
}

fn remove_host_staging(path: &Path) -> Result<(), StepFailure> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(host_staging_cleanup_failure()),
    }
}

fn combine_operation_and_cleanup<T>(
    operation: Result<T, StepFailure>,
    cleanup: Result<(), StepFailure>,
) -> Result<T, StepFailure> {
    match (operation, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Ok(_), Err(cleanup_failure)) => Err(cleanup_failure),
        (Err(operation_failure), Ok(())) => Err(operation_failure),
        (Err(mut operation_failure), Err(cleanup_failure)) => {
            operation_failure.outputs.extend(cleanup_failure.outputs);
            Err(operation_failure)
        }
    }
}

#[cfg(test)]
mod cleanup_combination_tests {
    use super::*;

    #[test]
    fn cleanup_failure_is_separate_and_preserves_the_original_operation_failure() {
        let operation = Err::<(), _>(StepFailure::new(
            "verification_failed: controlled original failure".to_string(),
        ));
        let failure = combine_operation_and_cleanup(operation, Err(host_staging_cleanup_failure()))
            .unwrap_err();

        assert_eq!(
            failure.message,
            "verification_failed: controlled original failure"
        );
        assert_eq!(
            failure.outputs["cleanup_report"].value,
            json!({
                "classification": "host_staging_cleanup_failed",
                "status": "failed",
            })
        );
    }

    #[test]
    fn cleanup_failure_after_success_has_its_own_fixed_classification() {
        let failure = combine_operation_and_cleanup(
            Ok::<(), StepFailure>(()),
            Err(host_staging_cleanup_failure()),
        )
        .unwrap_err();

        assert_eq!(
            failure.outputs["cleanup_report"].value["classification"],
            "host_staging_cleanup_failed"
        );
        assert!(!failure.message.contains('/'));
    }
}

#[derive(Clone, Debug)]
enum RootPreflightState {
    NotRun,
    Granted,
    Failed(String),
}

impl From<String> for StepFailure {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

fn record(
    step: &ExecutionStep,
    status: StepRunStatus,
    message: Option<String>,
    outputs: OrderedMap<RuntimeValue>,
) -> StepRunRecord {
    record_with_failure(step, status, message, outputs, None, None)
}

fn record_with_failure(
    step: &ExecutionStep,
    status: StepRunStatus,
    message: Option<String>,
    outputs: OrderedMap<RuntimeValue>,
    failure_kind: Option<StepFailureKind>,
    cleanup: Option<ProcessCleanup>,
) -> StepRunRecord {
    StepRunRecord {
        step_id: step.id.clone(),
        status,
        message,
        outputs,
        failure_kind,
        cleanup,
    }
}

fn progress_event(
    step: &ExecutionStep,
    total_steps: usize,
    plan: &ExecutionPlan,
    phase: ProgressPhase,
    status: Option<ProgressStatus>,
    message: Option<String>,
) -> ExecutionProgressEvent {
    let step_index = plan
        .steps
        .iter()
        .position(|candidate| candidate.id == step.id)
        .map(|index| index + 1)
        .unwrap_or(0);
    ExecutionProgressEvent {
        step_index,
        total_steps,
        step_id: step.id.clone(),
        recipe_ref: step.recipe_ref.clone(),
        step_name: step.name.clone(),
        note: crate::planner::normalized_plan_step_note(
            Some(&step.note),
            &step.name,
            &step.type_name,
            &step.id,
        ),
        phase,
        status,
        message,
    }
}

fn blocking_dependencies(state: &ExecutionState, dependencies: &[String]) -> Vec<String> {
    dependencies
        .iter()
        .filter(|dependency_id| {
            state.steps.get(*dependency_id).is_some_and(|step_state| {
                matches!(
                    step_state.status,
                    StepRuntimeStatus::Failed | StepRuntimeStatus::Blocked
                )
            })
        })
        .cloned()
        .collect()
}

fn missing_capabilities_message(plan: &ExecutionPlan, step: &ExecutionStep) -> Option<String> {
    let missing = step
        .constraints
        .capabilities
        .iter()
        .filter(|capability| !runtime_capability_enabled(plan, step, capability))
        .cloned()
        .collect::<Vec<_>>();
    if missing.is_empty() {
        None
    } else {
        Some(format!(
            "missing required capabilities: {}",
            missing.join(", ")
        ))
    }
}

pub(crate) fn runtime_capability_enabled(
    plan: &ExecutionPlan,
    step: &ExecutionStep,
    capability: &str,
) -> bool {
    match capability {
        "adb_available" => plan.runtime_capabilities.adb_available,
        "apk_install" => plan.runtime_capabilities.apk_install,
        "shared_storage_write" => plan.runtime_capabilities.shared_storage_write,
        "app_launch" => plan.runtime_capabilities.app_launch,
        "shell_command" => plan.runtime_capabilities.shell_command,
        "package_remove_for_user" => plan.runtime_capabilities.package_remove_for_user,
        "root_shell" => plan.runtime_capabilities.root_shell,
        "app_data_write" => {
            plan.runtime_capabilities.app_data_write || config_write_scope_for_step(plan, step)
        }
        _ => false,
    }
}

fn config_write_scope_for_step(plan: &ExecutionPlan, step: &ExecutionStep) -> bool {
    let recipe_id = step.recipe_ref.as_str();
    if !matches!(
        recipe_id,
        "app.retroarch.configure" | "app.retroarch.provision"
    ) || step.id != format!("{recipe_id}/seed_retroarch_cfg")
        || step.type_name != "copy_files"
        || step.app_id.as_deref() != Some("retroarch")
        || !plan
            .source
            .selected_recipe_refs
            .iter()
            .any(|selected| selected == recipe_id)
        || !step
            .constraints
            .capabilities
            .iter()
            .any(|capability| capability == "app_data_write")
    {
        return false;
    }

    let Some(crate::planner::ExecutionParamValue::Literal {
        value: source_artifact,
    }) = step.params.get("source")
    else {
        return false;
    };
    let Some(target_identity) = source_artifact.get("targetIdentity") else {
        return false;
    };
    let Some(package_id) = target_identity.get("packageId").and_then(Value::as_str) else {
        return false;
    };
    let Some(target) = target_identity.get("target") else {
        return false;
    };
    if target_identity.get("appId").and_then(Value::as_str) != Some("retroarch")
        || target_identity.get("targetId").and_then(Value::as_str) != Some("config")
        || target.get("kind").and_then(Value::as_str) != Some("file")
        || target.get("location").and_then(Value::as_str) != Some("external_app_data")
        || target.get("path").and_then(Value::as_str) != Some("files/retroarch.cfg")
        || !plan
            .apps
            .iter()
            .any(|app| app.id == "retroarch" && app.package_id == package_id)
    {
        return false;
    }
    let expected_destination =
        format!("/storage/emulated/0/Android/data/{package_id}/files/retroarch.cfg");

    let state = ExecutionState::from_plan(plan);
    resolve_step_params(&state, &step.params)
        .ok()
        .and_then(|params| {
            params
                .get("dest")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .is_some_and(|destination| destination == expected_destination)
}

fn config_write_scope_authorizes_destination(
    plan: &ExecutionPlan,
    step: &ExecutionStep,
    destination: &str,
) -> bool {
    if !config_write_scope_for_step(plan, step) {
        return false;
    }
    let state = ExecutionState::from_plan(plan);
    resolve_step_params(&state, &step.params)
        .ok()
        .and_then(|params| {
            params
                .get("dest")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .is_some_and(|resolved| resolved == destination)
}

fn resolve_step_params(
    state: &ExecutionState,
    params: &OrderedMap<ExecutionParamValue>,
) -> Result<OrderedMap<Value>, StepFailure> {
    let mut resolved = OrderedMap::new();
    for (name, value) in params {
        match value {
            ExecutionParamValue::Literal { value } => {
                resolved.insert(name.clone(), value.clone());
            }
            ExecutionParamValue::Ref { ref_value } => {
                resolved.insert(name.clone(), resolve_runtime_ref(state, ref_value)?);
            }
        }
    }
    Ok(resolved)
}

/// Project a runtime reference into the JSON shape expected by executor params.
///
/// Path-aware consumers require the type and location envelope for `file_path`,
/// `directory_path`, and `path_list`. Every other runtime type is consumed as
/// its payload. Step-output and artifact-field references share this contract so
/// an equivalent value does not change shape based on where it came from.
fn project_runtime_value(value: &RuntimeValue) -> Result<Value, StepFailure> {
    if matches!(
        value.type_name.as_str(),
        "file_path" | "directory_path" | "path_list" | "setup_location_ref"
    ) {
        serde_json::to_value(value).map_err(|error| StepFailure::new(error.to_string()))
    } else {
        Ok(value.value.clone())
    }
}

fn resolve_runtime_ref(state: &ExecutionState, ref_value: &str) -> Result<Value, StepFailure> {
    if let Some(input_ref) = ref_value.strip_prefix("inputs.") {
        let Some(input) = state.inputs.get(input_ref) else {
            return Err(StepFailure::new(format!(
                "unknown_input_ref: Unknown input ref: {ref_value:?}."
            )));
        };
        if matches!(
            input.type_name.as_str(),
            "file_path" | "directory_path" | "path_list" | "setup_location_ref"
        ) {
            return serde_json::to_value(input)
                .map_err(|error| StepFailure::new(error.to_string()));
        }
        return Ok(input.value.clone());
    }
    if let Some(artifact_ref) = ref_value.strip_prefix("artifacts.") {
        let Some((artifact_id, field)) = artifact_ref.rsplit_once('.') else {
            return Err(StepFailure::new(format!(
                "invalid_ref_format: Invalid runtime ref: {ref_value:?}."
            )));
        };
        let Some(artifact) = state.artifacts.get(artifact_id) else {
            return Err(StepFailure::new(format!(
                "unknown_artifact_ref: Unknown artifact ref: {ref_value:?}."
            )));
        };
        if artifact.status != ArtifactRuntimeStatus::Resolved {
            return Err(StepFailure::new(format!(
                "artifact_not_resolved: Artifact is not resolved: {ref_value:?}."
            )));
        }
        let runtime_value = match field {
            "status" => RuntimeValue {
                type_name: "string".to_string(),
                value: json!(artifact.status.as_status_value()),
                location: None,
            },
            "local_path" => RuntimeValue {
                type_name: "file_path".to_string(),
                value: json!(artifact.local_path),
                location: Some("host".to_string()),
            },
            "filename" => RuntimeValue {
                type_name: "string".to_string(),
                value: json!(artifact.filename),
                location: None,
            },
            "resolved_url" => RuntimeValue {
                type_name: "string".to_string(),
                value: json!(artifact.resolved_url),
                location: None,
            },
            "cache_hit" => RuntimeValue {
                type_name: "boolean".to_string(),
                value: json!(artifact.cache_hit),
                location: None,
            },
            "error" => RuntimeValue {
                type_name: "string".to_string(),
                value: json!(artifact.error.clone().unwrap_or_default()),
                location: None,
            },
            _ => {
                return Err(StepFailure::new(format!(
                    "unknown_artifact_field: Unknown artifact field in ref: {ref_value:?}."
                )))
            }
        };
        return project_runtime_value(&runtime_value);
    }
    let Some(step_ref) = ref_value.strip_prefix("steps.") else {
        return Err(StepFailure::new(format!(
            "invalid_ref_format: Invalid runtime ref: {ref_value:?}."
        )));
    };
    let Some((step_id, output_name)) = step_ref.split_once(".outputs.") else {
        return Err(StepFailure::new(format!(
            "invalid_ref_format: Invalid runtime ref: {ref_value:?}."
        )));
    };
    let Some(step_state) = state.steps.get(step_id) else {
        return Err(StepFailure::new(format!(
            "unknown_step_ref: Unknown step ref: {ref_value:?}."
        )));
    };
    if step_state.status != StepRuntimeStatus::Succeeded {
        return Err(StepFailure::new(format!(
            "step_output_unavailable: Step output is unavailable because step {step_id:?} did not succeed."
        )));
    }
    let Some(value) = step_state.outputs.get(output_name) else {
        return Err(StepFailure::new(format!(
            "unknown_step_output: Unknown step output in ref: {ref_value:?}."
        )));
    };
    project_runtime_value(value)
}

fn string_list_param(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn runtime_value_param(
    params: &OrderedMap<Value>,
    name: &str,
) -> Result<RuntimeValue, StepFailure> {
    let Some(Value::Object(value)) = params.get(name) else {
        return Err(StepFailure::new(format!(
            "{name} must be a runtime value object"
        )));
    };
    Ok(RuntimeValue {
        type_name: value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        value: value.get("value").cloned().unwrap_or(Value::Null),
        location: value
            .get("location")
            .and_then(Value::as_str)
            .map(ToString::to_string),
    })
}

fn source_path_from_value(source: &RuntimeValue) -> Result<PathBuf, StepFailure> {
    source.value.as_str().map(PathBuf::from).ok_or_else(|| {
        StepFailure::new("copy_files source runtime value must contain a string path".to_string())
    })
}

fn fake_device_relative_components(path: &Path) -> Result<PathBuf, StepFailure> {
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => relative.push(part),
            Component::CurDir | Component::RootDir => {}
            Component::ParentDir | Component::Prefix(_) => {
                return Err(StepFailure::new(format!(
                    "path traversal rejected: {}",
                    path.display()
                )));
            }
        }
    }
    Ok(relative)
}

fn archive_relative_components(path: &Path) -> Result<PathBuf, StepFailure> {
    let raw = path.to_string_lossy();
    let portable = raw.replace('\\', "/");
    let rooted_or_drive = portable.starts_with('/')
        || portable
            .as_bytes()
            .get(1)
            .is_some_and(|separator| *separator == b':')
            && portable
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphabetic);
    if rooted_or_drive {
        return Err(StepFailure::new(format!(
            "unsafe archive entry rejected: {}",
            path.display()
        )));
    }
    let mut relative = PathBuf::new();
    for component in Path::new(&portable).components() {
        match component {
            Component::Normal(part) => relative.push(part),
            Component::CurDir => {}
            Component::RootDir | Component::ParentDir | Component::Prefix(_) => {
                return Err(StepFailure::new(format!(
                    "unsafe archive entry rejected: {}",
                    path.display()
                )));
            }
        }
    }
    if relative.as_os_str().is_empty() {
        return Err(StepFailure::new(format!(
            "unsafe archive entry rejected: {}",
            path.display()
        )));
    }
    Ok(relative)
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(Path::new("/")),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    normalized
}

fn sanitize_step_id(step_id: &str) -> String {
    step_id.replace('/', "_")
}

fn sorted_children(path: &Path) -> Result<Vec<PathBuf>, StepFailure> {
    let mut children = fs::read_dir(path)
        .map_err(|error| StepFailure::new(error.to_string()))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| StepFailure::new(error.to_string()))?;
    children.sort();
    Ok(children)
}

fn reject_existing_symlink(path: &Path) -> Result<(), StepFailure> {
    if fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(StepFailure::new(format!(
            "symlink paths are not supported in sandbox operations: {}",
            path.display()
        )));
    }
    Ok(())
}

fn reject_symlink_ancestor(root: &Path, path: &Path) -> Result<(), StepFailure> {
    reject_existing_symlink(root)?;
    let root = normalize_path(root);
    let path = normalize_path(path);
    let relative = path.strip_prefix(&root).map_err(|_| {
        StepFailure::new(format!(
            "sandbox path is outside root: {}",
            path.to_string_lossy()
        ))
    })?;
    let mut current = root;
    for component in relative.components() {
        current.push(component.as_os_str());
        reject_existing_symlink(&current)?;
    }
    Ok(())
}

fn copy_dir_recursive(
    source: &Path,
    target: &Path,
    fake_device_root: &Path,
) -> Result<(), StepFailure> {
    reject_existing_symlink(source)?;
    reject_symlink_ancestor(fake_device_root, target)?;
    reject_existing_symlink(target)?;
    fs::create_dir_all(target).map_err(|error| StepFailure::new(error.to_string()))?;
    for child in sorted_children(source)? {
        reject_existing_symlink(&child)?;
        let child_target = target.join(
            child
                .file_name()
                .expect("directory child should have a basename"),
        );
        reject_symlink_ancestor(fake_device_root, &child_target)?;
        reject_existing_symlink(&child_target)?;
        if child.is_dir() {
            copy_dir_recursive(&child, &child_target, fake_device_root)?;
        } else {
            if let Some(parent) = child_target.parent() {
                fs::create_dir_all(parent).map_err(|error| StepFailure::new(error.to_string()))?;
            }
            fs::copy(&child, &child_target)
                .map(|_| ())
                .map_err(|error| StepFailure::new(error.to_string()))?;
        }
    }
    Ok(())
}

fn join_device_path(parent: &str, child: &str) -> String {
    format!("{}/{}", parent.trim_end_matches('/'), child)
}

fn device_file_target(source_path: &Path, dest: &str, dest_is_dir: bool) -> String {
    if dest_is_dir {
        join_device_path(
            dest,
            &source_path
                .file_name()
                .expect("source file should have basename")
                .to_string_lossy(),
        )
    } else {
        dest.to_string()
    }
}

fn required_string_param(condition: &ExecutionStepCondition, name: &str) -> Result<String, String> {
    condition
        .params
        .get(name)
        .map(|value| match value {
            Value::String(value) => value.clone(),
            other => match other {
                Value::Null => "None".to_string(),
                Value::Bool(value) => py_bool(*value).to_string(),
                Value::Number(value) => value.to_string(),
                _ => other.to_string(),
            },
        })
        .ok_or_else(|| format!("Unsupported condition params for {}", condition.type_name))
}

fn permission_operation(
    permission_set: PermissionSetKind,
    action: &PermissionPlanAction,
) -> PermissionOperation {
    match action {
        PermissionPlanAction::RuntimePermission {
            package_name,
            permission,
            ..
        } => PermissionOperation::GrantRuntimePermission {
            package_name: package_name.clone(),
            permission: permission.clone(),
            permission_set,
        },
        PermissionPlanAction::AppOp {
            package_name,
            op,
            mode: crate::authored_models::AppOpMode::Allow,
            ..
        } => PermissionOperation::AllowAppOp {
            package_name: package_name.clone(),
            operation: op.clone(),
            permission_set,
        },
    }
}

fn permission_not_applicable_outputs(
    step: &ExecutionStep,
    permission_plan: &PermissionPlan,
) -> OrderedMap<RuntimeValue> {
    let action_results = permission_plan
        .actions
        .iter()
        .map(|action| {
            permission_plan_action_result(step, permission_plan, action, "not_applicable", None)
        })
        .collect();
    permission_action_outputs(action_results)
}

fn permission_plan_action_result(
    step: &ExecutionStep,
    permission_plan: &PermissionPlan,
    action: &PermissionPlanAction,
    status: &str,
    message: Option<String>,
) -> Value {
    let mut result = serde_json::Map::new();
    result.insert("step_id".to_string(), json!(step.id));
    result.insert(
        "kind".to_string(),
        json!(match action {
            PermissionPlanAction::RuntimePermission { .. } => "runtime_permission",
            PermissionPlanAction::AppOp { .. } => "appop",
        }),
    );
    result.insert("package_name".to_string(), json!(action.package_name()));
    result.insert("source_recipe_id".to_string(), json!(step.recipe_ref));
    result.insert("source_section".to_string(), json!(action.source_section()));
    result.insert(
        "permission_set".to_string(),
        json!(permission_plan.permission_set),
    );
    result.insert("on_failure".to_string(), json!(permission_plan.on_failure));
    result.insert("status".to_string(), json!(status));
    result.insert(
        "applicability".to_string(),
        serde_json::to_value(action.applicability())
            .expect("permission applicability is serializable"),
    );
    match action {
        PermissionPlanAction::RuntimePermission {
            permission,
            android_api_min,
            android_api_max,
            applicability,
            ..
        } => {
            result.insert("permission".to_string(), json!(permission));
            if let Some(minimum) = android_api_min {
                result.insert("android_api_min".to_string(), json!(minimum));
            }
            if let Some(maximum) = android_api_max {
                result.insert("android_api_max".to_string(), json!(maximum));
            }
            if let PermissionActionApplicability::NotApplicable { reason } = applicability {
                result.insert("reason".to_string(), json!(reason.description()));
            }
        }
        PermissionPlanAction::AppOp {
            op,
            mode: crate::authored_models::AppOpMode::Allow,
            android_api_min,
            android_api_max,
            applicability,
            ..
        } => {
            result.insert("op".to_string(), json!(op));
            result.insert("mode".to_string(), json!("allow"));
            if let Some(minimum) = android_api_min {
                result.insert("android_api_min".to_string(), json!(minimum));
            }
            if let Some(maximum) = android_api_max {
                result.insert("android_api_max".to_string(), json!(maximum));
            }
            if let PermissionActionApplicability::NotApplicable { reason } = applicability {
                result.insert("reason".to_string(), json!(reason.description()));
            }
        }
    }
    if let Some(message) = message {
        result.insert("message".to_string(), json!(message));
    }
    Value::Object(result)
}

fn permission_action_outputs(actions: Vec<Value>) -> OrderedMap<RuntimeValue> {
    let mut outputs = OrderedMap::new();
    outputs.insert(
        "permission_results".to_string(),
        RuntimeValue {
            type_name: "object".to_string(),
            value: json!({ "actions": actions }),
            location: None,
        },
    );
    outputs
}

fn step_failure_with_outputs(
    error: DeviceOperationError,
    outputs: OrderedMap<RuntimeValue>,
) -> StepFailure {
    let mut failure: StepFailure = error.into();
    failure.outputs = outputs;
    failure
}

fn py_bool(value: bool) -> &'static str {
    if value {
        "True"
    } else {
        "False"
    }
}

fn value_is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::Object(values) => !values.is_empty(),
    }
}

fn value_to_string(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(value) => py_bool(*value).to_string(),
        Value::String(value) => value.clone(),
        Value::Number(value) => value.to_string(),
        other => other.to_string(),
    }
}

fn stable_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(value) => py_bool(*value).to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => format!("{value:?}").replace('"', "'"),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod runtime_ref_projection_tests {
    use super::*;

    fn runtime_value(type_name: &str, value: Value, location: Option<&str>) -> RuntimeValue {
        RuntimeValue {
            type_name: type_name.to_string(),
            value,
            location: location.map(str::to_string),
        }
    }

    fn resolved_step(outputs: OrderedMap<RuntimeValue>) -> ExecutionState {
        let mut state = ExecutionState::default();
        state.steps.insert(
            "producer".to_string(),
            StepRuntimeState {
                status: StepRuntimeStatus::Succeeded,
                outputs,
            },
        );
        state
    }

    #[test]
    fn step_output_refs_project_payloads_and_preserve_required_path_envelopes() {
        let mut outputs = OrderedMap::new();
        outputs.insert(
            "url".to_string(),
            runtime_value("string", json!("https://example.test/app.apk"), None),
        );
        outputs.insert(
            "size".to_string(),
            runtime_value("integer", json!(17), None),
        );
        outputs.insert(
            "available".to_string(),
            runtime_value("boolean", json!(true), None),
        );
        outputs.insert(
            "metadata".to_string(),
            runtime_value("object", json!({"channel": "stable"}), None),
        );
        outputs.insert(
            "names".to_string(),
            runtime_value("string_list", json!(["one", "two"]), None),
        );
        outputs.insert(
            "path".to_string(),
            runtime_value("path", json!("/tmp/path"), Some("host")),
        );
        outputs.insert(
            "device_path".to_string(),
            runtime_value("device_path", json!("/sdcard/app.apk"), Some("device")),
        );
        outputs.insert(
            "apk".to_string(),
            runtime_value("file_path", json!("/tmp/app.apk"), Some("host")),
        );
        outputs.insert(
            "directory".to_string(),
            runtime_value("directory_path", json!("/tmp/apps"), Some("host")),
        );
        outputs.insert(
            "paths".to_string(),
            runtime_value("path_list", json!(["/tmp/one", "/tmp/two"]), Some("host")),
        );
        let state = resolved_step(outputs);

        for (field, expected) in [
            ("url", json!("https://example.test/app.apk")),
            ("size", json!(17)),
            ("available", json!(true)),
            ("metadata", json!({"channel": "stable"})),
            ("names", json!(["one", "two"])),
            ("path", json!("/tmp/path")),
            ("device_path", json!("/sdcard/app.apk")),
            (
                "apk",
                json!({"type": "file_path", "value": "/tmp/app.apk", "location": "host"}),
            ),
            (
                "directory",
                json!({"type": "directory_path", "value": "/tmp/apps", "location": "host"}),
            ),
            (
                "paths",
                json!({"type": "path_list", "value": ["/tmp/one", "/tmp/two"], "location": "host"}),
            ),
        ] {
            assert_eq!(
                resolve_runtime_ref(&state, &format!("steps.producer.outputs.{field}"))
                    .expect("step output ref should resolve"),
                expected,
                "unexpected projection for {field}"
            );
        }
    }

    #[test]
    fn artifact_field_refs_project_payloads_and_preserve_file_path_envelope() {
        let mut state = ExecutionState::default();
        state.artifacts.insert(
            "app".to_string(),
            ArtifactRuntimeState {
                status: ArtifactRuntimeStatus::Resolved,
                local_path: Some("/tmp/app.apk".to_string()),
                resolved_url: Some("https://example.test/app.apk".to_string()),
                filename: Some("app.apk".to_string()),
                cache_hit: true,
                error: None,
                resolved_release: None,
                resolved_artifact: None,
                verified_path_guard: None,
            },
        );

        assert_eq!(
            resolve_runtime_ref(&state, "artifacts.app.filename")
                .expect("artifact filename ref should resolve"),
            json!("app.apk")
        );
        assert_eq!(
            resolve_runtime_ref(&state, "artifacts.app.cache_hit")
                .expect("artifact cache-hit ref should resolve"),
            json!(true)
        );
        assert_eq!(
            resolve_runtime_ref(&state, "artifacts.app.local_path")
                .expect("artifact local-path ref should resolve"),
            json!({"type": "file_path", "value": "/tmp/app.apk", "location": "host"})
        );
    }

    #[test]
    fn input_refs_keep_their_existing_type_specific_projection() {
        let mut state = ExecutionState::default();
        for (id, value) in [
            (
                "file",
                runtime_value("file_path", json!("/tmp/app.apk"), Some("host")),
            ),
            (
                "directory",
                runtime_value("directory_path", json!("/tmp/apps"), Some("host")),
            ),
            (
                "paths",
                runtime_value("path_list", json!(["/tmp/one"]), Some("host")),
            ),
            (
                "path",
                runtime_value("path", json!("/tmp/path"), Some("host")),
            ),
            (
                "device",
                runtime_value("device_path", json!("/sdcard/app.apk"), Some("device")),
            ),
            ("label", runtime_value("string", json!("stable"), None)),
        ] {
            state.inputs.insert(id.to_string(), value);
        }

        for (reference, expected) in [
            (
                "inputs.file",
                json!({"type": "file_path", "value": "/tmp/app.apk", "location": "host"}),
            ),
            (
                "inputs.directory",
                json!({"type": "directory_path", "value": "/tmp/apps", "location": "host"}),
            ),
            (
                "inputs.paths",
                json!({"type": "path_list", "value": ["/tmp/one"], "location": "host"}),
            ),
            ("inputs.path", json!("/tmp/path")),
            ("inputs.device", json!("/sdcard/app.apk")),
            ("inputs.label", json!("stable")),
        ] {
            assert_eq!(
                resolve_runtime_ref(&state, reference).expect("input ref should resolve"),
                expected,
                "unexpected projection for {reference}"
            );
        }
    }
}

#[cfg(test)]
mod setup_location_writer_tests {
    use std::path::{Path, PathBuf};

    use serde_json::json;

    use super::copy_commit::{
        ordered_runtime_destination_state, prepare_ordered_copy_projections,
        validate_ordered_copy_snapshot_links, validate_ordered_writer_preconditions,
    };
    use super::{
        active_copy_writer_scope, check_unreviewed_writer_effects,
        setup_destination_precondition_missing_paths, validate_copy_commit_snapshot_coverage,
        validate_supported_copy_plan, validate_unreviewed_legacy_shared_copy_writers,
        ExecutionState, ProgressPhase, ProgressStatus, StepRuntimeState, StepRuntimeStatus,
    };
    use crate::executor::copy_commit::{
        CopyCommitDestinationKind, CopyCommitOperation, CopyCommitOutcome, CopyCommitReport,
        CopyEntryKind, CopyManifestEntry, ExecutionCopyCommitSnapshot,
    };
    use crate::storage_targets::{
        SetupDestinationPrecondition, StorageTargetBinding, StorageTargetVolumeKind, WriterEffect,
    };
    use crate::{
        model::OrderedMap,
        planner::{
            DeviceContext, ExecutionDevicePlanSnapshot, ExecutionInputValue, ExecutionParamValue,
            ExecutionPlan, ExecutionPlanSource, ExecutionStep, ExecutionStepConstraints,
            RuntimeCapabilities, RuntimeValue,
        },
    };

    fn binding(id: &str, relative_path: &str) -> StorageTargetBinding {
        StorageTargetBinding {
            id: id.to_string(),
            device_plan: "plan.test".to_string(),
            session_epoch: 1,
            name: id.to_string(),
            relative_path: relative_path.to_string(),
            volume_handle: "1".repeat(32),
            volume_kind: StorageTargetVolumeKind::RemovableSd,
            mount_root: "/storage/ABCD-1234".to_string(),
            volume_identity: "2".repeat(32),
            volume_continuity: "3".repeat(32),
            observation_token: "4".repeat(32),
        }
    }

    fn file(path: &str) -> CopyManifestEntry {
        CopyManifestEntry {
            relative_path: path.to_string(),
            kind: CopyEntryKind::File,
            sha256: Some("a".repeat(64)),
            entry_identity: None,
        }
    }

    fn plan_with_runtime_source(
        destination: ExecutionParamValue,
        inputs: Vec<ExecutionInputValue>,
    ) -> ExecutionPlan {
        let mut params = OrderedMap::new();
        params.insert(
            "source".to_string(),
            ExecutionParamValue::Ref {
                ref_value: "steps.extract.outputs.path".to_string(),
            },
        );
        params.insert("dest".to_string(), destination);
        params.insert(
            "dest_kind".to_string(),
            ExecutionParamValue::Literal {
                value: json!("directory"),
            },
        );
        params.insert(
            "copy_policy".to_string(),
            ExecutionParamValue::Literal {
                value: json!("merge"),
            },
        );

        ExecutionPlan {
            id: "plan.test".to_string(),
            source: ExecutionPlanSource {
                device_profile_ref: "example.device_profile".to_string(),
                device_plan_ref: "example.device_plan".to_string(),
                selected_recipe_refs: vec!["example.recipe".to_string()],
                expanded_recipe_refs: vec!["example.recipe".to_string()],
                catalog: None,
            },
            device_plan: None,
            recipes: Vec::new(),
            apps: Vec::new(),
            resolved_inputs: Vec::new(),
            copy_commit_snapshots: Vec::new(),
            target_device: None,
            device_context: DeviceContext {
                manufacturer: "Example".to_string(),
                model: "Example".to_string(),
                android_version: 13,
                android_api_level: Some(33),
                device_tags: Vec::new(),
                root_shell_mode: None,
            },
            runtime_capabilities: RuntimeCapabilities {
                adb_available: true,
                apk_install: true,
                shared_storage_write: true,
                app_launch: true,
                shell_command: true,
                package_remove_for_user: false,
                root_shell: true,
                app_data_write: true,
                root_shell_route: None,
            },
            inputs,
            artifacts: Vec::new(),
            steps: vec![ExecutionStep {
                id: "example.recipe/copy".to_string(),
                recipe_ref: "example.recipe".to_string(),
                app_id: None,
                type_name: "copy_files".to_string(),
                name: "Copy".to_string(),
                note: "Copy".to_string(),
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

    fn snapshot(
        step_id: &str,
        location_id: &str,
        relative_location: &str,
        canonical_scope: &str,
        source_manifest: Vec<CopyManifestEntry>,
        destination_before_manifest: Vec<CopyManifestEntry>,
        reviewed_deletion_set: Vec<&str>,
    ) -> ExecutionCopyCommitSnapshot {
        ExecutionCopyCommitSnapshot {
            step_id: step_id.to_string(),
            operation: CopyCommitOperation::AddUpdate,
            destination_kind: CopyCommitDestinationKind::SetupLocation,
            source_path: PathBuf::from("/tmp/source"),
            source_root: PathBuf::from("/tmp/source"),
            source_manifest,
            source_digest_sha256: String::new(),
            destination_identity: canonical_scope.to_string(),
            fake_device_root: PathBuf::from("/tmp/fake-device"),
            selected_root: PathBuf::from("/tmp/fake-device/selected"),
            destination_binding: None,
            setup_location_binding: Some(binding(location_id, relative_location)),
            setup_destination_precondition: Some(SetupDestinationPrecondition {
                canonical_scope: canonical_scope.to_string(),
                existing_anchor_path: "/storage/ABCD-1234".to_string(),
                existing_anchor_binding: "anchor".to_string(),
                missing_components: Vec::new(),
            }),
            destination_before_manifest: destination_before_manifest.clone(),
            destination_before_digest_sha256: String::new(),
            destination_initial_manifest: destination_before_manifest.clone(),
            destination_initial_digest_sha256: None,
            ordered_predecessor_step_ids: Vec::new(),
            projected_destination_after_manifest: Vec::new(),
            projected_destination_after_digest_sha256: None,
            reviewed_deletion_set: reviewed_deletion_set
                .into_iter()
                .map(str::to_string)
                .collect(),
        }
    }

    pub(super) fn recipe_steps_for_snapshots(
        snapshots: &[ExecutionCopyCommitSnapshot],
        recipe_refs: &[&str],
    ) -> Vec<ExecutionStep> {
        assert_eq!(snapshots.len(), recipe_refs.len());
        snapshots
            .iter()
            .zip(recipe_refs)
            .map(|(snapshot, recipe_ref)| ExecutionStep {
                id: snapshot.step_id.clone(),
                recipe_ref: (*recipe_ref).to_string(),
                app_id: None,
                type_name: "copy_files".to_string(),
                name: "Copy".to_string(),
                note: "Copy".to_string(),
                dependencies: Vec::new(),
                constraints: ExecutionStepConstraints {
                    capabilities: Vec::new(),
                    conflicts_with: Vec::new(),
                },
                permission_plan: None,
                params: OrderedMap::new(),
                skip_if: Vec::new(),
                verify: Vec::new(),
            })
            .collect()
    }

    fn app_target_snapshot(
        step_id: &str,
        destination: &str,
        fake_destination: &Path,
        source_manifest: Vec<CopyManifestEntry>,
    ) -> ExecutionCopyCommitSnapshot {
        let mut reviewed = snapshot(
            step_id,
            "unused-location",
            "unused",
            destination,
            source_manifest,
            Vec::new(),
            Vec::new(),
        );
        reviewed.destination_kind = CopyCommitDestinationKind::AppTarget;
        reviewed.destination_identity = destination.to_string();
        reviewed.destination_binding = Some(
            std::fs::canonicalize(fake_destination)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        );
        reviewed.setup_location_binding = None;
        reviewed.setup_destination_precondition = None;
        reviewed
    }

    fn unreviewed_app_target_file_writer(
        temporary: &tempfile::TempDir,
        legacy_before_app_target: bool,
        legacy_filename: &str,
        reviewed_filename: &str,
    ) -> (
        ExecutionPlan,
        super::FakeDryRunDevice,
        PathBuf,
        ExecutionCopyCommitSnapshot,
    ) {
        let app_target = "/data/user/0/com.retroarch.aarch64/files";
        let fake_device_root = temporary.path().join("fake-device");
        let fake_target = fake_device_root.join("data/user/0/com.retroarch.aarch64/files");
        std::fs::create_dir_all(&fake_target).unwrap();
        let source = temporary.path().join("legacy.cfg");
        std::fs::write(&source, b"legacy bytes").unwrap();
        let mut plan = plan_with_runtime_source(
            ExecutionParamValue::Literal {
                value: json!(app_target),
            },
            vec![ExecutionInputValue {
                id: "legacy-source".to_string(),
                value: RuntimeValue {
                    type_name: "file_path".to_string(),
                    value: json!(source.to_string_lossy()),
                    location: Some("host".to_string()),
                },
            }],
        );
        let mut legacy = plan.steps[0].clone();
        legacy.id = "copy-legacy".to_string();
        legacy.recipe_ref = "recipe.legacy".to_string();
        legacy.params.insert(
            "source".to_string(),
            ExecutionParamValue::Ref {
                ref_value: "inputs.legacy-source".to_string(),
            },
        );
        legacy.params.insert(
            "dest".to_string(),
            ExecutionParamValue::Literal {
                value: json!(format!("{app_target}/{legacy_filename}")),
            },
        );
        legacy.params.insert(
            "dest_kind".to_string(),
            ExecutionParamValue::Literal {
                value: json!("file"),
            },
        );
        let mut app_step = legacy.clone();
        app_step.id = "copy-app-target".to_string();
        app_step.recipe_ref = "recipe.app".to_string();
        app_step.app_id = Some("retroarch".to_string());
        app_step.params.insert(
            "dest".to_string(),
            ExecutionParamValue::Literal {
                value: json!(app_target),
            },
        );
        app_step.params.insert(
            "dest_kind".to_string(),
            ExecutionParamValue::Literal {
                value: json!("directory"),
            },
        );
        plan.steps = if legacy_before_app_target {
            vec![legacy, app_step]
        } else {
            vec![app_step, legacy]
        };
        let reviewed = app_target_snapshot(
            "copy-app-target",
            app_target,
            &fake_target,
            vec![file(reviewed_filename)],
        );
        let mut device = super::FakeDryRunDevice::default();
        device.remote_dirs_mut().insert(app_target.to_string());
        (plan, device, fake_device_root, reviewed)
    }

    #[test]
    fn rejects_setup_location_snapshot_overlapping_retroarch_config() {
        let source_root = tempfile::tempdir().unwrap();
        let location_id = "internal-config-location";
        let relative_path = "Android/data/com.retroarch.aarch64/files";
        let destination = format!("/storage/emulated/0/{relative_path}");
        let mut plan = plan_with_runtime_source(
            ExecutionParamValue::Literal {
                value: json!({
                    "type": "setup_location_ref",
                    "value": location_id,
                    "location": "device"
                }),
            },
            Vec::new(),
        );
        plan.steps[0].params.insert(
            "source".to_string(),
            ExecutionParamValue::Literal {
                value: serde_json::to_value(crate::planner::RuntimeValue {
                    type_name: "directory_path".to_string(),
                    value: json!(source_root.path()),
                    location: Some("host".to_string()),
                })
                .unwrap(),
            },
        );

        let mut reviewed = snapshot(
            &plan.steps[0].id,
            location_id,
            relative_path,
            &destination,
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        let binding = reviewed.setup_location_binding.as_mut().unwrap();
        binding.volume_kind = StorageTargetVolumeKind::InternalShared;
        binding.mount_root = "/storage/emulated/0".to_string();
        reviewed.destination_identity = destination.clone();
        let precondition = reviewed.setup_destination_precondition.as_mut().unwrap();
        precondition.canonical_scope = destination;
        precondition.existing_anchor_path = "/storage/emulated/0".to_string();
        plan.copy_commit_snapshots.push(reviewed);

        let error = validate_copy_commit_snapshot_coverage(&plan).unwrap_err();

        assert!(
            error.contains("protected RetroArch configuration target"),
            "{error}"
        );
    }

    #[test]
    fn allows_ordered_writers_across_nested_destination_scopes() {
        let parent = snapshot(
            "copy-parent",
            "parent-location",
            "Games",
            "/storage/ABCD-1234/Games",
            vec![file("Emulator")],
            Vec::new(),
            Vec::new(),
        );
        let nested = snapshot(
            "copy-nested",
            "nested-location",
            "Games/Emulator",
            "/storage/ABCD-1234/Games/Emulator",
            vec![file("settings.cfg")],
            Vec::new(),
            Vec::new(),
        );

        validate_ordered_writer_preconditions(&[parent, nested])
            .expect("reviewed overlapping scopes are ordered operations");
    }

    #[test]
    fn same_recipe_setup_location_writers_keep_the_overlap_rejection() {
        let first = snapshot(
            "copy-first",
            "roms",
            "Games",
            "/storage/ABCD-1234/Games",
            vec![file("same.rom")],
            vec![file("existing.rom")],
            Vec::new(),
        );
        let second = snapshot(
            "copy-second",
            "roms",
            "Games",
            "/storage/ABCD-1234/Games",
            vec![file("other.rom")],
            vec![file("existing.rom")],
            Vec::new(),
        );
        let mut snapshots = [first, second];
        let steps =
            recipe_steps_for_snapshots(&snapshots, &["feature.copy_roms", "feature.copy_roms"]);

        let error = prepare_ordered_copy_projections(&steps, &mut snapshots)
            .expect_err("only distinct Recipes may use ordered overlapping writes");

        assert!(error.contains("same Recipe"), "{error}");
    }

    #[test]
    fn reviewed_plan_cannot_relabel_cross_recipe_projection_as_same_recipe() {
        let temporary = tempfile::tempdir().unwrap();
        let first_source = temporary.path().join("first-source");
        let second_source = temporary.path().join("second-source");
        std::fs::create_dir_all(&first_source).unwrap();
        std::fs::create_dir_all(&second_source).unwrap();
        std::fs::write(first_source.join("first.rom"), b"first").unwrap();
        std::fs::write(second_source.join("second.rom"), b"second").unwrap();
        let (mut plan, _, _) =
            prepared_two_step_setup_plan(&temporary, &first_source, &second_source, None);
        plan.steps[1].recipe_ref = plan.steps[0].recipe_ref.clone();

        let error = validate_ordered_copy_snapshot_links(&plan)
            .expect_err("plan admission must preserve the same-Recipe overlap guard");

        assert!(error.contains("same Recipe"), "{error}");
    }

    #[test]
    fn rejects_unreviewed_legacy_file_overlap_with_app_target_in_both_orders_without_setup_locations(
    ) {
        for (legacy_before_app_target, legacy_filename) in [
            (true, "settings.cfg"),
            (false, "settings.cfg"),
            (true, "additional.cfg"),
        ] {
            let temporary = tempfile::tempdir().unwrap();
            let (plan, mut device, fake_device_root, reviewed) = unreviewed_app_target_file_writer(
                &temporary,
                legacy_before_app_target,
                legacy_filename,
                "settings.cfg",
            );
            assert_eq!(
                reviewed.destination_kind,
                CopyCommitDestinationKind::AppTarget
            );
            assert!(plan
                .inputs
                .iter()
                .all(|input| { input.value.type_name != "setup_location_ref" }));

            let error = validate_unreviewed_legacy_shared_copy_writers(
                &mut device,
                &fake_device_root,
                &plan,
                &[reviewed],
            )
            .expect_err("an unsnapshotted writer must not alter a reviewed App Target");

            assert!(error.contains("copy-legacy"), "{error}");
            assert!(error.contains("copy-app-target"), "{error}");
        }
    }

    #[test]
    fn allows_disjoint_legacy_file_after_reviewed_app_target_without_setup_locations() {
        let temporary = tempfile::tempdir().unwrap();
        let (plan, mut device, fake_device_root, reviewed) =
            unreviewed_app_target_file_writer(&temporary, false, "additional.cfg", "settings.cfg");

        validate_unreviewed_legacy_shared_copy_writers(
            &mut device,
            &fake_device_root,
            &plan,
            &[reviewed],
        )
        .expect("a later disjoint file writer is independent of the reviewed App Target file");
    }

    #[test]
    fn keeps_device_extraction_fail_closed_for_reviewed_app_target_scope() {
        let temporary = tempfile::tempdir().unwrap();
        let app_target = "/data/user/0/com.retroarch.aarch64/files";
        let fake_device_root = temporary.path().join("fake-device");
        let fake_target = fake_device_root.join("data/user/0/com.retroarch.aarch64/files");
        std::fs::create_dir_all(&fake_target).unwrap();
        let mut plan = plan_with_runtime_source(
            ExecutionParamValue::Literal {
                value: json!(app_target),
            },
            Vec::new(),
        );
        plan.steps[0].id = "copy-app-target".to_string();
        plan.steps[0].recipe_ref = "recipe.app".to_string();
        plan.steps[0].app_id = Some("retroarch".to_string());
        let mut extract_params = OrderedMap::new();
        extract_params.insert(
            "dest".to_string(),
            ExecutionParamValue::Literal {
                value: json!(app_target),
            },
        );
        extract_params.insert(
            "extract_on".to_string(),
            ExecutionParamValue::Literal {
                value: json!("device"),
            },
        );
        plan.steps.push(ExecutionStep {
            id: "extract-device".to_string(),
            recipe_ref: "recipe.extract".to_string(),
            app_id: None,
            type_name: "extract_archive".to_string(),
            name: "Extract".to_string(),
            note: "Extract".to_string(),
            dependencies: Vec::new(),
            constraints: ExecutionStepConstraints {
                capabilities: Vec::new(),
                conflicts_with: Vec::new(),
            },
            permission_plan: None,
            params: extract_params,
            skip_if: Vec::new(),
            verify: Vec::new(),
        });
        let reviewed = app_target_snapshot("copy-app-target", app_target, &fake_target, Vec::new());
        let mut device = super::FakeDryRunDevice::default();

        let error = validate_unreviewed_legacy_shared_copy_writers(
            &mut device,
            &fake_device_root,
            &plan,
            &[reviewed],
        )
        .expect_err("device extraction effects are not projected into App Target review");

        assert!(error.contains("extract-device"), "{error}");
        assert!(error.contains("App Target"), "{error}");
    }

    #[test]
    fn rejects_unreviewed_directory_copy_to_disjoint_app_private_path() {
        let temporary = tempfile::tempdir().unwrap();
        let (mut plan, mut device, fake_device_root, reviewed) =
            unreviewed_app_target_file_writer(&temporary, false, "legacy.cfg", "settings.cfg");
        let destination = "/data/user/0/com.other.app/files";
        let fake_destination = fake_device_root.join("data/user/0/com.other.app/files");
        let source = temporary.path().join("legacy-directory");
        std::fs::create_dir_all(&fake_destination).unwrap();
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("payload.cfg"), b"directory payload").unwrap();
        device.remote_dirs_mut().insert(destination.to_string());

        let source_input = plan
            .inputs
            .iter_mut()
            .find(|input| input.id == "legacy-source")
            .unwrap();
        source_input.value.type_name = "directory_path".to_string();
        source_input.value.value = json!(source.to_string_lossy());
        plan.steps[1].params.insert(
            "dest".to_string(),
            ExecutionParamValue::Literal {
                value: json!(destination),
            },
        );
        plan.steps[1].params.insert(
            "dest_kind".to_string(),
            ExecutionParamValue::Literal {
                value: json!("directory"),
            },
        );
        assert!(fake_destination.is_dir());

        let error = validate_unreviewed_legacy_shared_copy_writers(
            &mut device,
            &fake_device_root,
            &plan,
            &[reviewed],
        )
        .expect_err("unreviewed directory effects must not bypass fail-closed admission");

        assert!(error.contains("unreviewed directory writer"), "{error}");
        assert!(error.contains("copy-legacy"), "{error}");
    }

    #[test]
    fn unreviewed_device_extraction_scope_conflicts_with_a_later_private_file_copy() {
        let temporary = tempfile::tempdir().unwrap();
        let (mut plan, mut device, fake_device_root, reviewed) =
            unreviewed_app_target_file_writer(&temporary, false, "legacy.cfg", "settings.cfg");
        let extraction_destination = "/data/user/0/com.other.app/files";
        let fake_destination = fake_device_root.join("data/user/0/com.other.app/files");
        std::fs::create_dir_all(&fake_destination).unwrap();
        device
            .remote_dirs_mut()
            .insert(extraction_destination.to_string());

        let mut extraction_params = OrderedMap::new();
        extraction_params.insert(
            "dest".to_string(),
            ExecutionParamValue::Literal {
                value: json!(extraction_destination),
            },
        );
        extraction_params.insert(
            "extract_on".to_string(),
            ExecutionParamValue::Literal {
                value: json!("device"),
            },
        );
        plan.steps.insert(
            1,
            ExecutionStep {
                id: "extract-private".to_string(),
                recipe_ref: "recipe.extract".to_string(),
                app_id: None,
                type_name: "extract_archive".to_string(),
                name: "Extract".to_string(),
                note: "Extract".to_string(),
                dependencies: Vec::new(),
                constraints: ExecutionStepConstraints {
                    capabilities: Vec::new(),
                    conflicts_with: Vec::new(),
                },
                permission_plan: None,
                params: extraction_params,
                skip_if: Vec::new(),
                verify: Vec::new(),
            },
        );
        plan.steps[2].params.insert(
            "dest".to_string(),
            ExecutionParamValue::Literal {
                value: json!(format!("{extraction_destination}/legacy.cfg")),
            },
        );

        let error = validate_unreviewed_legacy_shared_copy_writers(
            &mut device,
            &fake_device_root,
            &plan,
            &[reviewed],
        )
        .expect_err("unreviewed extraction scope must conflict with overlapping private writes");

        assert!(error.contains("extract-private"), "{error}");
        assert!(error.contains("copy-legacy"), "{error}");
    }

    #[test]
    fn setup_location_writer_scope_uses_android_path_domain_and_rebuilds_missing_suffix() {
        let scope = "/storage/ABCD-1234/ROM Library/Nested Games";
        let mut reviewed = snapshot(
            "copy-setup",
            "setup-location",
            "ROM Library/Nested Games",
            scope,
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        reviewed
            .setup_destination_precondition
            .as_mut()
            .expect("Setup Location precondition should exist")
            .missing_components = vec!["ROM Library".to_string(), "Nested Games".to_string()];

        let canonical_scope = active_copy_writer_scope(&reviewed)
            .expect("Android scope should not use host absolute-path rules");
        assert_eq!(canonical_scope, PathBuf::from(scope));
        #[cfg(windows)]
        assert!(
            !canonical_scope.is_absolute(),
            "Android paths remain distinct from Windows host absolute paths"
        );

        assert_eq!(
            setup_destination_precondition_missing_paths(&reviewed, &canonical_scope)
                .expect("reviewed missing suffix should be rebuilt from its anchor"),
            vec![
                PathBuf::from("/storage/ABCD-1234/ROM Library"),
                PathBuf::from("/storage/ABCD-1234/ROM Library/Nested Games"),
            ]
        );
    }

    #[test]
    fn rejects_legacy_writer_creation_that_invalidates_setup_missing_parent() {
        let shared_parent = PathBuf::from("/storage/ABCD-1234/Games");
        let setup_effects = vec![
            WriterEffect::EnsureDirectory(shared_parent.clone()),
            WriterEffect::WriteFile(shared_parent.join("ROMs/one.rom")),
        ];
        let legacy_effects = vec![
            WriterEffect::EnsureDirectory(shared_parent.clone()),
            WriterEffect::WriteFile(shared_parent.join("settings.cfg")),
        ];
        let active = vec![(
            "copy-setup".to_string(),
            setup_effects,
            vec![shared_parent.clone()],
            vec![shared_parent.clone()],
        )];

        let error = check_unreviewed_writer_effects(
            "copy-legacy",
            &legacy_effects,
            &[shared_parent],
            &active,
            &[],
            0,
            &[],
        )
        .expect_err("legacy parent creation invalidates the Setup Location missing-path review");

        assert!(error.contains("copy-setup"), "{error}");
        assert!(error.contains("copy-legacy"), "{error}");
    }

    #[test]
    fn allows_disjoint_writers_to_share_an_existing_parent() {
        let shared_parent = PathBuf::from("/storage/ABCD-1234/Games");
        let setup_effects = vec![
            WriterEffect::EnsureDirectory(shared_parent.clone()),
            WriterEffect::WriteFile(shared_parent.join("ROMs/one.rom")),
        ];
        let legacy_effects = vec![
            WriterEffect::EnsureDirectory(shared_parent.clone()),
            WriterEffect::WriteFile(shared_parent.join("settings.cfg")),
        ];
        let active = vec![(
            "copy-setup".to_string(),
            setup_effects,
            Vec::new(),
            Vec::new(),
        )];

        check_unreviewed_writer_effects("copy-legacy", &legacy_effects, &[], &active, &[], 0, &[])
            .expect("disjoint file effects may share an already-existing directory");
    }

    #[test]
    fn allows_distinct_location_ids_that_resolve_to_the_same_canonical_scope() {
        let first = snapshot(
            "copy-first",
            "first-location",
            "Games",
            "/storage/ABCD-1234/Games",
            vec![file("same.rom")],
            Vec::new(),
            Vec::new(),
        );
        let second = snapshot(
            "copy-second",
            "second-location",
            "Games",
            "/storage/ABCD-1234/Games",
            vec![file("same.rom")],
            Vec::new(),
            Vec::new(),
        );

        validate_ordered_writer_preconditions(&[first, second])
            .expect("distinct Recipes may share a trusted destination scope");
    }

    #[test]
    fn allows_sequential_writes_with_a_later_reviewed_tree_projection() {
        let destination_before = vec![file("existing.cfg")];
        let first = snapshot(
            "copy-first",
            "location-one",
            "Games",
            "/storage/ABCD-1234/Games",
            vec![file("first.cfg")],
            destination_before.clone(),
            Vec::new(),
        );
        let second = snapshot(
            "copy-second",
            "location-one",
            "Games",
            "/storage/ABCD-1234/Games",
            vec![file("second.cfg")],
            destination_before,
            Vec::new(),
        );

        validate_ordered_writer_preconditions(&[first, second])
            .expect("a reviewed predecessor projection keeps later writes valid");
    }

    #[test]
    fn fake_setup_directory_preserves_host_scope_in_ordered_review() {
        // Unix permits a colon in a directory name. Windows supplies one in the drive prefix.
        let prefix = if cfg!(windows) {
            "review-"
        } else {
            "review:host-"
        };
        let temporary = tempfile::Builder::new().prefix(prefix).tempdir().unwrap();
        let first_source = temporary.path().join("first");
        let second_source = temporary.path().join("second");
        std::fs::create_dir_all(first_source.join("covers")).unwrap();
        std::fs::create_dir(&second_source).unwrap();

        let (plan, _, destination) =
            prepared_two_step_setup_plan(&temporary, &first_source, &second_source, None);
        let [first, second] = plan.copy_commit_snapshots.as_slice() else {
            panic!("expected both Setup Location copies to be reviewed");
        };
        let host_destination = destination.canonicalize().unwrap();
        assert_eq!(first.selected_root, host_destination);
        let precondition = first.setup_destination_precondition.as_ref().unwrap();
        assert_eq!(precondition.canonical_scope, "/storage/ABCD-1234/Games");
        assert_eq!(
            Path::new(&precondition.existing_anchor_path),
            host_destination
        );
        assert_eq!(
            second.ordered_predecessor_step_ids,
            [first.step_id.as_str()]
        );
        assert!(second.destination_before_manifest.iter().any(|entry| {
            entry.relative_path == "covers" && entry.kind == CopyEntryKind::Directory
        }));
        validate_ordered_copy_snapshot_links(&plan).unwrap();
        assert!(!destination.join("covers").exists());
    }

    #[test]
    fn fake_setup_recheck_requires_the_reviewed_host_scope() {
        use super::copy_commit::{current_copy_destination_manifest, CopyCommitRequest};

        let source = tempfile::tempdir().unwrap();
        let fake_root = tempfile::tempdir().unwrap();
        let request = CopyCommitRequest::reviewed_fake_setup_directory(
            source.path(),
            fake_root.path(),
            binding("location", "Games/Nested"),
            CopyCommitOperation::AddUpdate,
        )
        .unwrap();
        let sandbox = super::SandboxRoots {
            runtime_root: source.path().to_path_buf(),
            cache_root: source.path().to_path_buf(),
            fake_device_root: fake_root.path().to_path_buf(),
            read_only_roots: Vec::new(),
        };
        let mut snapshot =
            ExecutionCopyCommitSnapshot::from_request("copy", source.path(), &request);
        let mut previous = snapshot.setup_destination_precondition.take().unwrap();
        let mut recheck = |reviewed| {
            snapshot.setup_destination_precondition = Some(reviewed);
            current_copy_destination_manifest(
                &mut super::FakeDryRunDevice::default(),
                &snapshot,
                source.path(),
                &sandbox,
            )
        };
        let device_suffix = "storage/ABCD-1234/Games/Nested";
        let host_scope = fake_root.path().canonicalize().unwrap().join(device_suffix);
        previous.canonical_scope = host_scope.to_str().unwrap().to_string();
        assert!(recheck(previous.clone()).unwrap().is_empty());

        let mut different_scope = previous.clone();
        let other_root = source.path().canonicalize().unwrap();
        different_scope.canonical_scope = other_root
            .join(device_suffix)
            .to_string_lossy()
            .into_owned();
        assert!(recheck(different_scope).is_err());
        previous.existing_anchor_binding.clear();
        assert!(recheck(previous).is_err());
    }

    #[test]
    fn prepares_and_executes_ordered_setup_copies_to_the_same_directory() {
        let temporary = tempfile::tempdir().unwrap();
        let first_source = temporary.path().join("first-source");
        let second_source = temporary.path().join("second-source");
        let runtime_root = temporary.path().join("runtime");
        let cache_root = temporary.path().join("cache");
        let fake_device_root = temporary.path().join("fake-device");
        let existing_destination = fake_device_root.join("storage/ABCD-1234/Games");
        std::fs::create_dir_all(&first_source).unwrap();
        std::fs::create_dir_all(&second_source).unwrap();
        std::fs::create_dir_all(&runtime_root).unwrap();
        std::fs::create_dir_all(&cache_root).unwrap();
        std::fs::create_dir_all(&existing_destination).unwrap();
        std::fs::write(first_source.join("first.cfg"), b"first reviewed file").unwrap();
        std::fs::write(second_source.join("second.cfg"), b"second reviewed file").unwrap();
        std::fs::write(existing_destination.join("existing.cfg"), b"existing file").unwrap();

        let mut plan = plan_with_runtime_source(
            ExecutionParamValue::Ref {
                ref_value: "inputs.setup-location".to_string(),
            },
            vec![
                ExecutionInputValue {
                    id: "setup-location".to_string(),
                    value: RuntimeValue {
                        type_name: "setup_location_ref".to_string(),
                        value: json!("location-one"),
                        location: None,
                    },
                },
                ExecutionInputValue {
                    id: "first-source".to_string(),
                    value: RuntimeValue {
                        type_name: "directory_path".to_string(),
                        value: json!(first_source.to_string_lossy()),
                        location: Some("host".to_string()),
                    },
                },
                ExecutionInputValue {
                    id: "second-source".to_string(),
                    value: RuntimeValue {
                        type_name: "directory_path".to_string(),
                        value: json!(second_source.to_string_lossy()),
                        location: Some("host".to_string()),
                    },
                },
            ],
        );
        plan.device_plan = Some(ExecutionDevicePlanSnapshot {
            id: "plan.test".to_string(),
            name: None,
            description: None,
        });
        plan.steps[0].id = "copy-first".to_string();
        plan.steps[0].recipe_ref = "recipe.first".to_string();
        plan.steps[0].params.insert(
            "source".to_string(),
            ExecutionParamValue::Ref {
                ref_value: "inputs.first-source".to_string(),
            },
        );
        let mut second_step = plan.steps[0].clone();
        second_step.id = "copy-second".to_string();
        second_step.recipe_ref = "recipe.second".to_string();
        second_step.params.insert(
            "source".to_string(),
            ExecutionParamValue::Ref {
                ref_value: "inputs.second-source".to_string(),
            },
        );
        plan.steps.push(second_step);

        let adapters = super::ExecutorAdapters::with_sandbox_roots(
            runtime_root,
            cache_root,
            fake_device_root,
            vec![temporary.path().to_path_buf()],
        );
        let mut runner = super::ExecutorRunner::new(adapters);
        let result = runner.prepare_copy_commit_snapshots_with_storage_targets(
            &mut plan,
            &[binding("location-one", "Games")],
        );

        assert!(result.is_ok(), "ordered review should succeed: {result:?}");
        assert_eq!(plan.copy_commit_snapshots.len(), 2);
        assert_eq!(
            plan.copy_commit_snapshots[1]
                .destination_before_manifest
                .iter()
                .map(|entry| entry.relative_path.as_str())
                .collect::<Vec<_>>(),
            ["existing.cfg", "first.cfg"],
            "the later review must include the earlier authorized write"
        );

        let run = runner.run(&plan);

        assert!(run.success, "ordered setup copies should succeed: {run:?}");
        assert_eq!(
            std::fs::read(existing_destination.join("first.cfg")).unwrap(),
            b"first reviewed file"
        );
        assert_eq!(
            std::fs::read(existing_destination.join("second.cfg")).unwrap(),
            b"second reviewed file"
        );
    }

    fn prepared_two_step_setup_plan(
        temporary: &tempfile::TempDir,
        first_source: &Path,
        second_source: &Path,
        second_policy: Option<&str>,
    ) -> (
        ExecutionPlan,
        super::ExecutorRunner<super::FakeDryRunDevice>,
        PathBuf,
    ) {
        let runtime_root = temporary.path().join("runtime");
        let cache_root = temporary.path().join("cache");
        let fake_device_root = temporary.path().join("fake-device");
        let existing_destination = fake_device_root.join("storage/ABCD-1234/Games");
        std::fs::create_dir_all(&runtime_root).unwrap();
        std::fs::create_dir_all(&cache_root).unwrap();
        std::fs::create_dir_all(&existing_destination).unwrap();

        let mut plan = plan_with_runtime_source(
            ExecutionParamValue::Ref {
                ref_value: "inputs.setup-location".to_string(),
            },
            vec![
                ExecutionInputValue {
                    id: "setup-location".to_string(),
                    value: RuntimeValue {
                        type_name: "setup_location_ref".to_string(),
                        value: json!("location-one"),
                        location: None,
                    },
                },
                ExecutionInputValue {
                    id: "first-source".to_string(),
                    value: RuntimeValue {
                        type_name: "directory_path".to_string(),
                        value: json!(first_source.to_string_lossy()),
                        location: Some("host".to_string()),
                    },
                },
                ExecutionInputValue {
                    id: "second-source".to_string(),
                    value: RuntimeValue {
                        type_name: "directory_path".to_string(),
                        value: json!(second_source.to_string_lossy()),
                        location: Some("host".to_string()),
                    },
                },
            ],
        );
        plan.device_plan = Some(ExecutionDevicePlanSnapshot {
            id: "plan.test".to_string(),
            name: None,
            description: None,
        });
        plan.steps[0].id = "copy-first".to_string();
        plan.steps[0].recipe_ref = "recipe.first".to_string();
        plan.steps[0].params.insert(
            "source".to_string(),
            ExecutionParamValue::Ref {
                ref_value: "inputs.first-source".to_string(),
            },
        );
        let mut second_step = plan.steps[0].clone();
        second_step.id = "copy-second".to_string();
        second_step.recipe_ref = "recipe.second".to_string();
        second_step.params.insert(
            "source".to_string(),
            ExecutionParamValue::Ref {
                ref_value: "inputs.second-source".to_string(),
            },
        );
        if let Some(policy) = second_policy {
            second_step.params.insert(
                "copy_policy".to_string(),
                ExecutionParamValue::Literal {
                    value: json!(policy),
                },
            );
        }
        plan.steps.push(second_step);

        let adapters = super::ExecutorAdapters::with_sandbox_roots(
            runtime_root,
            cache_root,
            fake_device_root,
            vec![temporary.path().to_path_buf()],
        );
        let mut runner = super::ExecutorRunner::new(adapters);
        runner
            .prepare_copy_commit_snapshots_with_storage_targets(
                &mut plan,
                &[binding("location-one", "Games")],
            )
            .expect("ordered setup copy snapshots should be prepared");
        (plan, runner, existing_destination)
    }

    fn nested_setup_plan(
        temporary: &tempfile::TempDir,
        parent_first: bool,
        parent_policy: Option<&str>,
    ) -> (
        ExecutionPlan,
        super::ExecutorRunner<super::FakeDryRunDevice>,
        PathBuf,
        PathBuf,
        Vec<StorageTargetBinding>,
    ) {
        let runtime_root = temporary.path().join("runtime");
        let cache_root = temporary.path().join("cache");
        let fake_device_root = temporary.path().join("fake-device");
        let parent_destination = fake_device_root.join("storage/ABCD-1234/Games");
        let nested_destination = parent_destination.join("Emulator");
        let parent_source = temporary.path().join("parent-source");
        let nested_source = temporary.path().join("nested-source");
        std::fs::create_dir_all(&runtime_root).unwrap();
        std::fs::create_dir_all(&cache_root).unwrap();
        std::fs::create_dir_all(&nested_destination).unwrap();
        std::fs::create_dir_all(&parent_source).unwrap();
        std::fs::create_dir_all(&nested_source).unwrap();
        std::fs::write(parent_source.join("parent.cfg"), b"parent bytes").unwrap();
        std::fs::write(nested_source.join("nested.cfg"), b"nested bytes").unwrap();

        let (first_location_id, second_location_id, first_source, second_source) = if parent_first {
            (
                "location-parent",
                "location-nested",
                &parent_source,
                &nested_source,
            )
        } else {
            (
                "location-nested",
                "location-parent",
                &nested_source,
                &parent_source,
            )
        };
        let mut plan = plan_with_runtime_source(
            ExecutionParamValue::Ref {
                ref_value: "inputs.first-location".to_string(),
            },
            vec![
                ExecutionInputValue {
                    id: "first-location".to_string(),
                    value: RuntimeValue {
                        type_name: "setup_location_ref".to_string(),
                        value: json!(first_location_id),
                        location: None,
                    },
                },
                ExecutionInputValue {
                    id: "second-location".to_string(),
                    value: RuntimeValue {
                        type_name: "setup_location_ref".to_string(),
                        value: json!(second_location_id),
                        location: None,
                    },
                },
                ExecutionInputValue {
                    id: "first-source".to_string(),
                    value: RuntimeValue {
                        type_name: "directory_path".to_string(),
                        value: json!(first_source.to_string_lossy()),
                        location: Some("host".to_string()),
                    },
                },
                ExecutionInputValue {
                    id: "second-source".to_string(),
                    value: RuntimeValue {
                        type_name: "directory_path".to_string(),
                        value: json!(second_source.to_string_lossy()),
                        location: Some("host".to_string()),
                    },
                },
            ],
        );
        plan.device_plan = Some(ExecutionDevicePlanSnapshot {
            id: "plan.test".to_string(),
            name: None,
            description: None,
        });
        plan.steps[0].id = "copy-first".to_string();
        plan.steps[0].recipe_ref = if parent_first {
            "recipe.parent".to_string()
        } else {
            "recipe.nested".to_string()
        };
        plan.steps[0].params.insert(
            "source".to_string(),
            ExecutionParamValue::Ref {
                ref_value: "inputs.first-source".to_string(),
            },
        );
        let mut second_step = plan.steps[0].clone();
        second_step.id = "copy-second".to_string();
        second_step.recipe_ref = if parent_first {
            "recipe.nested".to_string()
        } else {
            "recipe.parent".to_string()
        };
        second_step.params.insert(
            "source".to_string(),
            ExecutionParamValue::Ref {
                ref_value: "inputs.second-source".to_string(),
            },
        );
        second_step.params.insert(
            "dest".to_string(),
            ExecutionParamValue::Ref {
                ref_value: "inputs.second-location".to_string(),
            },
        );
        plan.steps.push(second_step);
        if let Some(policy) = parent_policy {
            let parent_index = if parent_first { 0 } else { 1 };
            plan.steps[parent_index].params.insert(
                "copy_policy".to_string(),
                ExecutionParamValue::Literal {
                    value: json!(policy),
                },
            );
        }

        let adapters = super::ExecutorAdapters::with_sandbox_roots(
            runtime_root,
            cache_root,
            fake_device_root,
            vec![temporary.path().to_path_buf()],
        );
        let runner = super::ExecutorRunner::new(adapters);
        (
            plan,
            runner,
            parent_destination,
            nested_destination,
            vec![
                binding("location-parent", "Games"),
                binding("location-nested", "Games/Emulator"),
            ],
        )
    }

    #[test]
    fn executes_parent_copy_then_nested_copy_when_nested_scope_started_empty() {
        let temporary = tempfile::tempdir().unwrap();
        let (mut plan, mut runner, parent_destination, nested_destination, storage_targets) =
            nested_setup_plan(&temporary, true, None);
        runner
            .prepare_copy_commit_snapshots_with_storage_targets(&mut plan, &storage_targets)
            .expect("parent then nested copy snapshots should be prepared");

        assert_eq!(
            plan.copy_commit_snapshots[1]
                .destination_before_manifest
                .iter()
                .map(|entry| entry.relative_path.as_str())
                .collect::<Vec<_>>(),
            Vec::<&str>::new(),
            "the later nested review starts with the originally empty directory"
        );
        let result = runner.run(&plan);

        assert!(
            result.success,
            "parent then nested copies should run: {result:#?}"
        );
        assert_eq!(
            std::fs::read(parent_destination.join("parent.cfg")).unwrap(),
            b"parent bytes"
        );
        assert_eq!(
            std::fs::read(nested_destination.join("nested.cfg")).unwrap(),
            b"nested bytes"
        );
    }

    #[test]
    fn executes_nested_copy_then_parent_copy_and_preserves_the_nested_result() {
        let temporary = tempfile::tempdir().unwrap();
        let (mut plan, mut runner, parent_destination, nested_destination, storage_targets) =
            nested_setup_plan(&temporary, false, None);
        runner
            .prepare_copy_commit_snapshots_with_storage_targets(&mut plan, &storage_targets)
            .expect("nested then parent copy snapshots should be prepared");

        assert_eq!(
            plan.copy_commit_snapshots[1]
                .destination_before_manifest
                .iter()
                .map(|entry| entry.relative_path.as_str())
                .collect::<Vec<_>>(),
            ["Emulator", "Emulator/nested.cfg"]
        );
        let result = runner.run(&plan);

        assert!(
            result.success,
            "nested then parent copies should run: {result:#?}"
        );
        assert_eq!(
            std::fs::read(parent_destination.join("parent.cfg")).unwrap(),
            b"parent bytes"
        );
        assert_eq!(
            std::fs::read(nested_destination.join("nested.cfg")).unwrap(),
            b"nested bytes"
        );
    }

    #[test]
    fn requires_fresh_review_when_parent_replace_removes_later_nested_destination() {
        let temporary = tempfile::tempdir().unwrap();
        let (mut plan, mut runner, _, nested_destination, storage_targets) =
            nested_setup_plan(&temporary, true, Some("replace"));

        let error = runner
            .prepare_copy_commit_snapshots_with_storage_targets(&mut plan, &storage_targets)
            .expect_err("a replace removing the later scope must require fresh review");

        assert!(error.contains("prepare a fresh review"), "{error}");
        assert!(nested_destination.is_dir());
    }

    fn prepared_disjoint_setup_plan(
        temporary: &tempfile::TempDir,
        first_source: &Path,
        second_source: &Path,
    ) -> (
        ExecutionPlan,
        super::ExecutorRunner<super::FakeDryRunDevice>,
        PathBuf,
        PathBuf,
    ) {
        let runtime_root = temporary.path().join("runtime");
        let cache_root = temporary.path().join("cache");
        let fake_device_root = temporary.path().join("fake-device");
        let existing_parent = fake_device_root.join("storage/ABCD-1234/Games");
        let first_destination = existing_parent.join("First");
        let second_destination = existing_parent.join("Second");
        std::fs::create_dir_all(&runtime_root).unwrap();
        std::fs::create_dir_all(&cache_root).unwrap();
        std::fs::create_dir_all(&existing_parent).unwrap();

        let mut plan = plan_with_runtime_source(
            ExecutionParamValue::Ref {
                ref_value: "inputs.first-location".to_string(),
            },
            vec![
                ExecutionInputValue {
                    id: "first-location".to_string(),
                    value: RuntimeValue {
                        type_name: "setup_location_ref".to_string(),
                        value: json!("location-first"),
                        location: None,
                    },
                },
                ExecutionInputValue {
                    id: "second-location".to_string(),
                    value: RuntimeValue {
                        type_name: "setup_location_ref".to_string(),
                        value: json!("location-second"),
                        location: None,
                    },
                },
                ExecutionInputValue {
                    id: "first-source".to_string(),
                    value: RuntimeValue {
                        type_name: "directory_path".to_string(),
                        value: json!(first_source.to_string_lossy()),
                        location: Some("host".to_string()),
                    },
                },
                ExecutionInputValue {
                    id: "second-source".to_string(),
                    value: RuntimeValue {
                        type_name: "directory_path".to_string(),
                        value: json!(second_source.to_string_lossy()),
                        location: Some("host".to_string()),
                    },
                },
            ],
        );
        plan.device_plan = Some(ExecutionDevicePlanSnapshot {
            id: "plan.test".to_string(),
            name: None,
            description: None,
        });
        plan.steps[0].id = "copy-first".to_string();
        plan.steps[0].recipe_ref = "recipe.first".to_string();
        plan.steps[0].params.insert(
            "source".to_string(),
            ExecutionParamValue::Ref {
                ref_value: "inputs.first-source".to_string(),
            },
        );
        let mut second_step = plan.steps[0].clone();
        second_step.id = "copy-second".to_string();
        second_step.recipe_ref = "recipe.second".to_string();
        second_step.params.insert(
            "source".to_string(),
            ExecutionParamValue::Ref {
                ref_value: "inputs.second-source".to_string(),
            },
        );
        second_step.params.insert(
            "dest".to_string(),
            ExecutionParamValue::Ref {
                ref_value: "inputs.second-location".to_string(),
            },
        );
        plan.steps.push(second_step);
        plan.runtime_capabilities.apk_install = false;
        plan.steps[0].constraints.capabilities = vec!["apk_install".to_string()];
        plan.steps[1].constraints.capabilities.clear();

        let mut runner = super::ExecutorRunner::new(super::ExecutorAdapters::with_sandbox_roots(
            runtime_root,
            cache_root,
            fake_device_root,
            vec![temporary.path().to_path_buf()],
        ));
        runner
            .prepare_copy_commit_snapshots_with_storage_targets(
                &mut plan,
                &[
                    binding("location-first", "Games/First"),
                    binding("location-second", "Games/Second"),
                ],
            )
            .expect("disjoint Setup Location snapshots should be prepared");
        (plan, runner, first_destination, second_destination)
    }

    fn predecessor_state(
        status: StepRuntimeStatus,
        report: Option<serde_json::Value>,
    ) -> ExecutionState {
        let mut outputs = OrderedMap::new();
        if let Some(value) = report {
            outputs.insert(
                "copy_commit_report".to_string(),
                RuntimeValue {
                    type_name: "copy_commit_report".to_string(),
                    value,
                    location: Some("device".to_string()),
                },
            );
        }
        let mut state = ExecutionState::default();
        state.steps.insert(
            "copy-first".to_string(),
            StepRuntimeState { status, outputs },
        );
        state
    }

    fn serialized_copy_commit_report(
        snapshot: &ExecutionCopyCommitSnapshot,
        succeeded: bool,
        outcome: CopyCommitOutcome,
        after_manifest: Option<Vec<CopyManifestEntry>>,
    ) -> serde_json::Value {
        let paths = |manifest: &[CopyManifestEntry]| {
            manifest
                .iter()
                .map(|entry| entry.relative_path.clone())
                .collect()
        };
        let after_paths = after_manifest.as_deref().map(paths).unwrap_or_default();
        serde_json::to_value(CopyCommitReport {
            operation: snapshot.operation,
            destination_identity: snapshot.destination_identity.clone(),
            succeeded,
            outcome,
            before_paths: paths(&snapshot.destination_before_manifest),
            before_manifest: snapshot.destination_before_manifest.clone(),
            after_paths,
            after_manifest,
            reviewed_deletion_set: snapshot.reviewed_deletion_set.clone(),
            deleted_paths: Vec::new(),
            copied_paths: Vec::new(),
            staged_paths: Vec::new(),
            staging_verified: succeeded,
            destination_binding_verified: true,
            destination_mutation_attempted: Some(true),
            created_directories: Vec::new(),
            source_digest_sha256: snapshot.source_digest_sha256.clone(),
            staging_cleanup_error: None,
            error: (!succeeded).then(|| "copy result was incomplete".to_string()),
            internal_error: None,
            internal_device_error: None,
        })
        .expect("copy commit report should serialize")
    }

    #[test]
    fn later_merge_replaces_the_same_file_written_by_an_earlier_recipe() {
        let temporary = tempfile::tempdir().unwrap();
        let first_source = temporary.path().join("first-source");
        let second_source = temporary.path().join("second-source");
        std::fs::create_dir_all(&first_source).unwrap();
        std::fs::create_dir_all(&second_source).unwrap();
        std::fs::write(first_source.join("same.cfg"), b"first bytes").unwrap();
        std::fs::write(second_source.join("same.cfg"), b"second bytes").unwrap();

        let (plan, mut runner, destination) =
            prepared_two_step_setup_plan(&temporary, &first_source, &second_source, None);
        assert_eq!(
            plan.copy_commit_snapshots[1].reviewed_deletion_set,
            Vec::<String>::new(),
            "merge replaces the reviewed same-kind file without deleting other paths"
        );

        let result = runner.run(&plan);

        assert!(result.success, "ordered merge should succeed: {result:?}");
        assert_eq!(
            std::fs::read(destination.join("same.cfg")).unwrap(),
            b"second bytes"
        );
    }

    #[test]
    fn later_replace_and_sync_keep_their_exact_deletion_semantics() {
        for policy in ["replace", "sync"] {
            let temporary = tempfile::tempdir().unwrap();
            let first_source = temporary.path().join("first-source");
            let second_source = temporary.path().join("second-source");
            std::fs::create_dir_all(&first_source).unwrap();
            std::fs::create_dir_all(&second_source).unwrap();
            std::fs::write(first_source.join("first.cfg"), b"first bytes").unwrap();
            std::fs::write(second_source.join("second.cfg"), b"second bytes").unwrap();
            let initial_destination = temporary.path().join("fake-device/storage/ABCD-1234/Games");
            std::fs::create_dir_all(&initial_destination).unwrap();
            std::fs::write(initial_destination.join("stale.cfg"), b"initial file").unwrap();

            let (plan, mut runner, destination) = prepared_two_step_setup_plan(
                &temporary,
                &first_source,
                &second_source,
                Some(policy),
            );
            let second_snapshot = &plan.copy_commit_snapshots[1];
            assert_eq!(
                second_snapshot.reviewed_deletion_set,
                ["first.cfg".to_string(), "stale.cfg".to_string()],
                "{policy} must disclose deletion of the earlier output and initial file"
            );

            let result = runner.run(&plan);

            assert!(
                result.success,
                "ordered {policy} should succeed: {result:?}"
            );
            assert!(!destination.join("first.cfg").exists());
            assert!(!destination.join("stale.cfg").exists());
            assert_eq!(
                std::fs::read(destination.join("second.cfg")).unwrap(),
                b"second bytes"
            );
        }
    }

    #[test]
    fn later_ordered_copy_requires_a_complete_successful_predecessor() {
        let temporary = tempfile::tempdir().unwrap();
        let first_source = temporary.path().join("first-source");
        let second_source = temporary.path().join("second-source");
        std::fs::create_dir_all(&first_source).unwrap();
        std::fs::create_dir_all(&second_source).unwrap();
        std::fs::write(first_source.join("first.cfg"), b"first bytes").unwrap();
        std::fs::write(second_source.join("second.cfg"), b"second bytes").unwrap();
        let (plan, _runner, _) =
            prepared_two_step_setup_plan(&temporary, &first_source, &second_source, None);
        let later = &plan.copy_commit_snapshots[1];

        for status in [
            StepRuntimeStatus::Skipped,
            StepRuntimeStatus::Blocked,
            StepRuntimeStatus::Failed,
        ] {
            let state = predecessor_state(status, None);
            let error = ordered_runtime_destination_state(&plan, &state, later).expect_err(
                "non-successful predecessors cannot authorize later overlapping writes",
            );
            assert!(error.contains("predecessor copy-first"), "{error}");
        }

        for outcome in [CopyCommitOutcome::Partial, CopyCommitOutcome::Uncertain] {
            let state = predecessor_state(
                StepRuntimeStatus::Succeeded,
                Some(serialized_copy_commit_report(
                    &plan.copy_commit_snapshots[0],
                    false,
                    outcome,
                    None,
                )),
            );
            let error = ordered_runtime_destination_state(&plan, &state, later)
                .expect_err("partial or uncertain mutation cannot authorize a later write");
            assert!(error.contains("complete result"), "{error}");
        }

        let mut changed_after = plan.copy_commit_snapshots[0]
            .projected_destination_after_manifest
            .clone();
        changed_after[0].sha256 = Some("f".repeat(64));
        let state = predecessor_state(
            StepRuntimeStatus::Succeeded,
            Some(serialized_copy_commit_report(
                &plan.copy_commit_snapshots[0],
                true,
                CopyCommitOutcome::Succeeded,
                Some(changed_after),
            )),
        );
        let error = ordered_runtime_destination_state(&plan, &state, later)
            .expect_err("the predecessor report must match its reviewed result projection");
        assert!(
            error.contains("differs from its reviewed projection"),
            "{error}"
        );
    }

    #[test]
    fn unexpected_destination_drift_before_the_first_copy_is_preserved_and_rejected() {
        let temporary = tempfile::tempdir().unwrap();
        let first_source = temporary.path().join("first-source");
        let second_source = temporary.path().join("second-source");
        std::fs::create_dir_all(&first_source).unwrap();
        std::fs::create_dir_all(&second_source).unwrap();
        std::fs::write(first_source.join("first.cfg"), b"first bytes").unwrap();
        std::fs::write(second_source.join("second.cfg"), b"second bytes").unwrap();
        let (plan, mut runner, destination) =
            prepared_two_step_setup_plan(&temporary, &first_source, &second_source, None);
        std::fs::write(destination.join("external.cfg"), b"external change").unwrap();

        let result = runner.run(&plan);

        assert!(
            !result.success,
            "unexpected destination drift must fail the run"
        );
        assert_eq!(
            result
                .steps
                .iter()
                .find(|step| step.step_id == "copy-first")
                .unwrap()
                .status,
            super::StepRunStatus::Failed
        );
        assert!(!destination.join("first.cfg").exists());
        assert!(!destination.join("second.cfg").exists());
        assert_eq!(
            std::fs::read(destination.join("external.cfg")).unwrap(),
            b"external change"
        );
    }

    #[test]
    fn unexpected_drift_after_an_authorized_copy_fails_the_later_copy() {
        let temporary = tempfile::tempdir().unwrap();
        let first_source = temporary.path().join("first-source");
        let second_source = temporary.path().join("second-source");
        std::fs::create_dir_all(&first_source).unwrap();
        std::fs::create_dir_all(&second_source).unwrap();
        std::fs::write(first_source.join("first.cfg"), b"reviewed first bytes").unwrap();
        std::fs::write(second_source.join("second.cfg"), b"second bytes").unwrap();
        let (plan, mut runner, destination) =
            prepared_two_step_setup_plan(&temporary, &first_source, &second_source, None);
        let mut injected_drift = false;

        let result = runner.run_with_progress(&plan, |event| {
            if !injected_drift
                && event.step_id == "copy-first"
                && event.phase == ProgressPhase::Finished
                && event.status == Some(ProgressStatus::Succeeded)
            {
                std::fs::write(destination.join("first.cfg"), b"external replacement").unwrap();
                injected_drift = true;
            }
        });

        assert!(
            injected_drift,
            "the test must alter state after the authorized commit"
        );
        assert!(
            !result.success,
            "later copy must reject unexplained destination drift"
        );
        assert_eq!(
            result
                .steps
                .iter()
                .find(|step| step.step_id == "copy-first")
                .unwrap()
                .status,
            super::StepRunStatus::Executed
        );
        assert_eq!(
            result
                .steps
                .iter()
                .find(|step| step.step_id == "copy-second")
                .unwrap()
                .status,
            super::StepRunStatus::Failed
        );
        assert!(!destination.join("second.cfg").exists());
        assert_eq!(
            std::fs::read(destination.join("first.cfg")).unwrap(),
            b"external replacement"
        );
    }

    #[test]
    fn failure_in_one_destination_does_not_block_a_disjoint_recipe_copy() {
        let temporary = tempfile::tempdir().unwrap();
        let first_source = temporary.path().join("first-source");
        let second_source = temporary.path().join("second-source");
        std::fs::create_dir_all(&first_source).unwrap();
        std::fs::create_dir_all(&second_source).unwrap();
        std::fs::write(first_source.join("first.cfg"), b"first bytes").unwrap();
        std::fs::write(second_source.join("second.cfg"), b"second bytes").unwrap();
        let (plan, mut runner, first_destination, second_destination) =
            prepared_disjoint_setup_plan(&temporary, &first_source, &second_source);
        assert!(plan.copy_commit_snapshots[1]
            .ordered_predecessor_step_ids
            .is_empty());
        assert!(plan.steps[0].dependencies.is_empty());
        assert!(plan.steps[1].dependencies.is_empty());

        let result = runner.run(&plan);

        assert!(
            !result.success,
            "the first Recipe requires an unavailable capability"
        );
        assert_eq!(
            result
                .steps
                .iter()
                .find(|step| step.step_id == "copy-first")
                .unwrap()
                .status,
            super::StepRunStatus::Failed
        );
        assert_eq!(
            result
                .steps
                .iter()
                .find(|step| step.step_id == "copy-second")
                .unwrap()
                .status,
            super::StepRunStatus::Executed,
            "an unrelated destination must remain runnable: {result:#?}"
        );
        assert!(!first_destination.join("first.cfg").exists());
        assert_eq!(
            std::fs::read(second_destination.join("second.cfg")).unwrap(),
            b"second bytes"
        );
    }

    #[test]
    fn allows_ordered_setup_and_legacy_writers_at_the_same_scope() {
        let mut setup = snapshot(
            "copy-setup",
            "internal-location",
            "Games",
            "/storage/emulated/0/Games",
            vec![file("same.rom")],
            Vec::new(),
            Vec::new(),
        );
        let binding = setup
            .setup_location_binding
            .as_mut()
            .expect("Setup Location binding");
        binding.mount_root = "/storage/emulated/0".to_string();
        binding.volume_kind = StorageTargetVolumeKind::InternalShared;

        let mut legacy = snapshot(
            "copy-legacy",
            "legacy-location",
            "Games",
            "/storage/emulated/0/Games",
            vec![file("same.rom")],
            Vec::new(),
            Vec::new(),
        );
        legacy.destination_kind = CopyCommitDestinationKind::SharedDevicePath;
        legacy.destination_identity = "/storage/self/primary/Games".to_string();
        legacy.destination_binding =
            Some("/storage/emulated/0/Games|parent:2:10|selected:2:11".to_string());
        legacy.setup_location_binding = None;
        legacy.setup_destination_precondition = None;

        let mut snapshots = [setup, legacy];
        validate_ordered_writer_preconditions(&snapshots)
            .expect("reviewed Setup Location and legacy paths may share a destination");
        let steps = recipe_steps_for_snapshots(&snapshots, &["recipe.setup", "recipe.legacy"]);
        prepare_ordered_copy_projections(&steps, &mut snapshots)
            .expect("internal-storage aliases should share the reviewed projection");
        assert_eq!(snapshots[1].ordered_predecessor_step_ids, ["copy-setup"]);
        assert_eq!(
            snapshots[1]
                .destination_before_manifest
                .iter()
                .map(|entry| entry.relative_path.as_str())
                .collect::<Vec<_>>(),
            ["same.rom"]
        );
    }

    #[test]
    fn allows_ordered_setup_and_legacy_writers_across_trusted_volume_aliases() {
        let setup = snapshot(
            "copy-setup",
            "removable-location",
            "Games",
            "/storage/ABCD-1234/Games",
            vec![file("same.rom")],
            Vec::new(),
            Vec::new(),
        );
        let mut legacy = snapshot(
            "copy-legacy",
            "legacy-location",
            "Games",
            "/mnt/media_rw/ABCD-1234/Games",
            vec![file("same.rom")],
            Vec::new(),
            Vec::new(),
        );
        legacy.destination_kind = CopyCommitDestinationKind::SharedDevicePath;
        legacy.destination_binding =
            Some("/mnt/media_rw/ABCD-1234/Games|parent:2:10|selected:2:11".to_string());
        legacy.setup_location_binding = None;
        legacy.setup_destination_precondition = None;

        let mut snapshots = [setup, legacy];
        validate_ordered_writer_preconditions(&snapshots)
            .expect("trusted removable mount aliases share one ordered destination scope");
        let steps = recipe_steps_for_snapshots(&snapshots, &["recipe.setup", "recipe.legacy"]);
        prepare_ordered_copy_projections(&steps, &mut snapshots)
            .expect("trusted removable aliases should share the reviewed projection");
        assert_eq!(snapshots[1].ordered_predecessor_step_ids, ["copy-setup"]);
        assert_eq!(
            snapshots[1]
                .destination_before_manifest
                .iter()
                .map(|entry| entry.relative_path.as_str())
                .collect::<Vec<_>>(),
            ["same.rom"]
        );
    }

    #[test]
    fn unused_overlapping_setup_locations_do_not_conflict_with_active_writer() {
        let temporary = tempfile::tempdir().unwrap();
        let source_root = temporary.path().join("source");
        let runtime_root = temporary.path().join("runtime");
        let cache_root = temporary.path().join("cache");
        let fake_device_root = temporary.path().join("fake-device");
        std::fs::create_dir_all(&source_root).unwrap();
        std::fs::create_dir_all(&runtime_root).unwrap();
        std::fs::create_dir_all(&cache_root).unwrap();
        std::fs::create_dir_all(&fake_device_root).unwrap();
        std::fs::write(source_root.join("game.rom"), b"reviewed game").unwrap();

        let mut plan = plan_with_runtime_source(
            ExecutionParamValue::Ref {
                ref_value: "inputs.setup-location".to_string(),
            },
            vec![
                ExecutionInputValue {
                    id: "setup-location".to_string(),
                    value: RuntimeValue {
                        type_name: "setup_location_ref".to_string(),
                        value: json!("location-active"),
                        location: None,
                    },
                },
                ExecutionInputValue {
                    id: "setup-source".to_string(),
                    value: RuntimeValue {
                        type_name: "directory_path".to_string(),
                        value: json!(source_root.to_string_lossy()),
                        location: Some("host".to_string()),
                    },
                },
            ],
        );
        plan.device_plan = Some(ExecutionDevicePlanSnapshot {
            id: "plan.test".to_string(),
            name: None,
            description: None,
        });
        plan.steps[0].params.insert(
            "source".to_string(),
            ExecutionParamValue::Ref {
                ref_value: "inputs.setup-source".to_string(),
            },
        );

        let adapters = super::ExecutorAdapters::with_sandbox_roots(
            runtime_root,
            cache_root,
            fake_device_root,
            vec![temporary.path().to_path_buf()],
        );
        let mut runner = super::ExecutorRunner::new(adapters);
        let result = runner.prepare_copy_commit_snapshots_with_storage_targets(
            &mut plan,
            &[
                binding("location-active", "Games"),
                binding("location-unused", "Games/Emulator"),
            ],
        );

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(plan.copy_commit_snapshots.len(), 1);
        assert_eq!(
            plan.copy_commit_snapshots[0]
                .setup_location_binding
                .as_ref()
                .map(|binding| binding.id.as_str()),
            Some("location-active")
        );
    }

    #[test]
    fn rejects_review_of_setup_location_copy_with_runtime_step_output_source() {
        let setup_location_plan = plan_with_runtime_source(
            ExecutionParamValue::Ref {
                ref_value: "inputs.setup-location".to_string(),
            },
            vec![ExecutionInputValue {
                id: "setup-location".to_string(),
                value: RuntimeValue {
                    type_name: "setup_location_ref".to_string(),
                    value: json!("location-one"),
                    location: None,
                },
            }],
        );
        let error = validate_supported_copy_plan(&setup_location_plan)
            .expect_err("Setup Location source outputs must be reviewable before execution");
        assert!(error.contains("Setup Location"), "{error}");
        let error = validate_copy_commit_snapshot_coverage(&setup_location_plan)
            .expect_err("snapshot coverage must reject an unreviewable Setup Location source");
        assert!(error.contains("Setup Location"), "{error}");

        let legacy_plan = plan_with_runtime_source(
            ExecutionParamValue::Literal {
                value: json!({
                    "type": "directory_path",
                    "value": "/sdcard/roms",
                    "location": "device"
                }),
            },
            Vec::new(),
        );
        assert!(validate_supported_copy_plan(&legacy_plan).is_ok());
    }

    #[test]
    fn rejects_disjoint_writers_that_share_a_reviewed_missing_parent() {
        let mut first = snapshot(
            "copy-first",
            "first-location",
            "Games/A",
            "/storage/ABCD-1234/Games/A",
            vec![file("first.rom")],
            Vec::new(),
            Vec::new(),
        );
        first
            .setup_destination_precondition
            .as_mut()
            .expect("first precondition")
            .missing_components = vec!["Games".to_string(), "A".to_string()];

        let mut second = snapshot(
            "copy-second",
            "second-location",
            "Games/B",
            "/storage/ABCD-1234/Games/B",
            vec![file("second.rom")],
            Vec::new(),
            Vec::new(),
        );
        second
            .setup_destination_precondition
            .as_mut()
            .expect("second precondition")
            .missing_components = vec!["Games".to_string(), "B".to_string()];

        let error = validate_ordered_writer_preconditions(&[first, second])
            .expect_err("shared parent creation would invalidate the other reviewed precondition");

        assert!(error.contains("copy-first"), "{error}");
        assert!(error.contains("copy-second"), "{error}");
    }

    #[test]
    fn allows_overlapping_location_scopes_when_reviewed_effects_are_disjoint() {
        let parent = snapshot(
            "copy-parent",
            "parent-location",
            "Games",
            "/storage/ABCD-1234/Games",
            vec![file("arcade.rom")],
            Vec::new(),
            Vec::new(),
        );
        let nested = snapshot(
            "copy-nested",
            "nested-location",
            "Games/Emulator",
            "/storage/ABCD-1234/Games/Emulator",
            vec![file("settings.cfg")],
            Vec::new(),
            Vec::new(),
        );

        validate_ordered_writer_preconditions(&[parent, nested])
            .expect("overlapping scopes alone do not create a writer collision");
    }

    #[test]
    fn allows_nested_creation_below_an_already_existing_directory_effect() {
        let existing_directory = CopyManifestEntry {
            relative_path: "Emulator".to_string(),
            kind: CopyEntryKind::Directory,
            sha256: None,
            entry_identity: None,
        };
        let parent = snapshot(
            "copy-parent",
            "parent-location",
            "Games",
            "/storage/ABCD-1234/Games",
            vec![existing_directory.clone(), file("arcade.rom")],
            vec![existing_directory],
            Vec::new(),
        );
        let mut nested = snapshot(
            "copy-nested",
            "nested-location",
            "Games/Emulator/Settings",
            "/storage/ABCD-1234/Games/Emulator/Settings",
            vec![file("settings.cfg")],
            Vec::new(),
            Vec::new(),
        );
        nested
            .setup_destination_precondition
            .as_mut()
            .expect("nested precondition")
            .missing_components = vec!["Settings".to_string()];

        validate_ordered_writer_preconditions(&[parent, nested])
            .expect("an existing parent directory does not conflict with nested creation");
    }

    #[test]
    fn requires_fresh_review_when_an_earlier_replace_removes_a_later_scope() {
        let mut parent = snapshot(
            "replace-parent",
            "parent-location",
            "Games",
            "/storage/ABCD-1234/Games",
            Vec::new(),
            vec![CopyManifestEntry {
                relative_path: "Emulator".to_string(),
                kind: CopyEntryKind::Directory,
                sha256: None,
                entry_identity: None,
            }],
            vec!["Emulator"],
        );
        parent.operation = CopyCommitOperation::Replace;
        let nested = snapshot(
            "copy-nested",
            "nested-location",
            "Games/Emulator",
            "/storage/ABCD-1234/Games/Emulator",
            vec![file("settings.cfg")],
            Vec::new(),
            Vec::new(),
        );

        let mut snapshots = [parent, nested];
        let steps = recipe_steps_for_snapshots(&snapshots, &["recipe.first", "recipe.second"]);
        let error = prepare_ordered_copy_projections(&steps, &mut snapshots)
            .expect_err("a later target removed by an earlier replace cannot be rebound");
        assert!(error.contains("prepare a fresh review"), "{error}");
    }

    #[test]
    fn named_locations_without_active_copy_snapshots_do_not_collide() {
        validate_ordered_writer_preconditions(&[])
            .expect("unreferenced named locations are not destination writers");
    }

    #[test]
    fn rejects_legacy_host_file_writer_over_setup_effect_before_device_push() {
        let temporary = tempfile::tempdir().unwrap();
        let source_root = temporary.path().join("source");
        std::fs::create_dir(&source_root).unwrap();
        std::fs::write(source_root.join("settings.cfg"), b"reviewed setup bytes").unwrap();
        let legacy_source = temporary.path().join("legacy-settings.cfg");
        std::fs::write(&legacy_source, b"legacy bytes").unwrap();
        let runtime_root = temporary.path().join("runtime");
        let cache_root = temporary.path().join("cache");
        let fake_device_root = temporary.path().join("fake-device");
        std::fs::create_dir_all(&runtime_root).unwrap();
        std::fs::create_dir_all(&cache_root).unwrap();
        std::fs::create_dir_all(&fake_device_root).unwrap();

        let inputs = vec![
            ExecutionInputValue {
                id: "setup-location".to_string(),
                value: RuntimeValue {
                    type_name: "setup_location_ref".to_string(),
                    value: json!("location-one"),
                    location: None,
                },
            },
            ExecutionInputValue {
                id: "setup-source".to_string(),
                value: RuntimeValue {
                    type_name: "directory_path".to_string(),
                    value: json!(source_root.to_string_lossy()),
                    location: Some("host".to_string()),
                },
            },
            ExecutionInputValue {
                id: "legacy-source".to_string(),
                value: RuntimeValue {
                    type_name: "file_path".to_string(),
                    value: json!(legacy_source.to_string_lossy()),
                    location: Some("host".to_string()),
                },
            },
        ];
        let mut plan = plan_with_runtime_source(
            ExecutionParamValue::Ref {
                ref_value: "inputs.setup-location".to_string(),
            },
            inputs,
        );
        plan.device_plan = Some(ExecutionDevicePlanSnapshot {
            id: "plan.test".to_string(),
            name: None,
            description: None,
        });
        let setup_step = &mut plan.steps[0];
        setup_step.id = "copy-setup".to_string();
        setup_step.params.insert(
            "source".to_string(),
            ExecutionParamValue::Ref {
                ref_value: "inputs.setup-source".to_string(),
            },
        );
        let mut legacy_step = setup_step.clone();
        legacy_step.id = "copy-legacy".to_string();
        legacy_step.params.insert(
            "source".to_string(),
            ExecutionParamValue::Ref {
                ref_value: "inputs.legacy-source".to_string(),
            },
        );
        legacy_step.params.insert(
            "dest".to_string(),
            ExecutionParamValue::Literal {
                value: json!("/storage/ABCD-1234/Other/settings.cfg"),
            },
        );
        legacy_step.params.insert(
            "dest_kind".to_string(),
            ExecutionParamValue::Literal {
                value: json!("file"),
            },
        );
        plan.steps.push(legacy_step);

        let adapters = super::ExecutorAdapters::with_sandbox_roots(
            runtime_root,
            cache_root,
            fake_device_root,
            vec![temporary.path().to_path_buf()],
        );
        let mut runner = super::ExecutorRunner::new(adapters);

        runner
            .prepare_copy_commit_snapshots_with_storage_targets(
                &mut plan,
                &[binding("location-one", "Games")],
            )
            .expect("disjoint legacy file effects may coexist with Setup Location writes");
        plan.steps[1].params.insert(
            "dest".to_string(),
            ExecutionParamValue::Literal {
                value: json!("/storage/ABCD-1234/Games/settings.cfg"),
            },
        );

        let error = runner
            .prepare_copy_commit_snapshots_with_storage_targets(
                &mut plan,
                &[binding("location-one", "Games")],
            )
            .expect_err("an unsnapshotted legacy file writer must join collision review");

        assert!(error.contains("copy-setup"), "{error}");
        assert!(error.contains("copy-legacy"), "{error}");
        assert!(runner
            .adapters()
            .device()
            .commands()
            .iter()
            .all(|command| command.first().is_none_or(|name| name != "push")));
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_legacy_copy_collision(
        source_type: &str,
        source_value: serde_json::Value,
        source_location: &str,
        destination: &str,
        destination_kind: &str,
        setup_source_filename: &str,
        copy_policy: Option<&str>,
        source_step_output_ref: Option<&str>,
        extract_destination: Option<&str>,
        extract_on: Option<&str>,
    ) -> Result<(), String> {
        prepare_legacy_copy_collision_with_setup_path(
            "Games",
            source_type,
            source_value,
            source_location,
            destination,
            destination_kind,
            setup_source_filename,
            copy_policy,
            source_step_output_ref,
            extract_destination,
            extract_on,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_legacy_copy_collision_with_setup_path(
        setup_location_path: &str,
        source_type: &str,
        source_value: serde_json::Value,
        source_location: &str,
        destination: &str,
        destination_kind: &str,
        setup_source_filename: &str,
        copy_policy: Option<&str>,
        source_step_output_ref: Option<&str>,
        extract_destination: Option<&str>,
        extract_on: Option<&str>,
        legacy_before_setup: bool,
    ) -> Result<(), String> {
        let temporary = tempfile::tempdir().unwrap();
        let source_root = temporary.path().join("source");
        std::fs::create_dir(&source_root).unwrap();
        std::fs::write(
            source_root.join(setup_source_filename),
            b"reviewed setup bytes",
        )
        .unwrap();
        let runtime_root = temporary.path().join("runtime");
        let cache_root = temporary.path().join("cache");
        let fake_device_root = temporary.path().join("fake-device");
        std::fs::create_dir_all(&runtime_root).unwrap();
        std::fs::create_dir_all(&cache_root).unwrap();
        std::fs::create_dir_all(&fake_device_root).unwrap();
        std::fs::create_dir_all(fake_device_root.join("data/local/tmp")).unwrap();
        if legacy_before_setup {
            std::fs::create_dir_all(fake_device_root.join("storage/ABCD-1234/Games")).unwrap();
        }

        let inputs = vec![
            ExecutionInputValue {
                id: "setup-location".to_string(),
                value: RuntimeValue {
                    type_name: "setup_location_ref".to_string(),
                    value: json!("location-one"),
                    location: None,
                },
            },
            ExecutionInputValue {
                id: "setup-source".to_string(),
                value: RuntimeValue {
                    type_name: "directory_path".to_string(),
                    value: json!(source_root.to_string_lossy()),
                    location: Some("host".to_string()),
                },
            },
            ExecutionInputValue {
                id: "legacy-source".to_string(),
                value: RuntimeValue {
                    type_name: source_type.to_string(),
                    value: source_value,
                    location: Some(source_location.to_string()),
                },
            },
        ];
        let mut plan = plan_with_runtime_source(
            ExecutionParamValue::Ref {
                ref_value: "inputs.setup-location".to_string(),
            },
            inputs,
        );
        plan.device_plan = Some(ExecutionDevicePlanSnapshot {
            id: "plan.test".to_string(),
            name: None,
            description: None,
        });
        let setup_step = &mut plan.steps[0];
        setup_step.id = "copy-setup".to_string();
        setup_step.params.insert(
            "source".to_string(),
            ExecutionParamValue::Ref {
                ref_value: "inputs.setup-source".to_string(),
            },
        );
        let mut legacy_step = setup_step.clone();
        legacy_step.id = "copy-legacy".to_string();
        legacy_step.params.insert(
            "source".to_string(),
            source_step_output_ref
                .map(|ref_value| ExecutionParamValue::Ref {
                    ref_value: ref_value.to_string(),
                })
                .unwrap_or_else(|| ExecutionParamValue::Ref {
                    ref_value: "inputs.legacy-source".to_string(),
                }),
        );
        legacy_step.params.insert(
            "dest".to_string(),
            ExecutionParamValue::Literal {
                value: json!(destination),
            },
        );
        legacy_step.params.insert(
            "dest_kind".to_string(),
            ExecutionParamValue::Literal {
                value: json!(destination_kind),
            },
        );
        if let Some(copy_policy) = copy_policy {
            legacy_step.params.insert(
                "copy_policy".to_string(),
                ExecutionParamValue::Literal {
                    value: json!(copy_policy),
                },
            );
        }
        let deferred_download_source =
            source_step_output_ref == Some("steps.example.recipe/download.outputs.local_path");
        if source_step_output_ref.is_some() {
            let source_producer = if deferred_download_source {
                "example.recipe/download"
            } else {
                "example.recipe/unpack"
            };
            legacy_step.dependencies.push(source_producer.to_string());
        }
        plan.steps.push(legacy_step);
        if deferred_download_source {
            let mut download_params = OrderedMap::new();
            download_params.insert(
                "url".to_string(),
                ExecutionParamValue::Literal {
                    value: json!("https://example.invalid/legacy.cfg"),
                },
            );
            download_params.insert(
                "cache".to_string(),
                ExecutionParamValue::Literal {
                    value: json!("none"),
                },
            );
            plan.steps.insert(
                0,
                ExecutionStep {
                    id: "example.recipe/download".to_string(),
                    recipe_ref: "example.recipe".to_string(),
                    app_id: None,
                    type_name: "download_remote_file".to_string(),
                    name: "Download source file".to_string(),
                    note: String::new(),
                    dependencies: Vec::new(),
                    constraints: ExecutionStepConstraints {
                        capabilities: Vec::new(),
                        conflicts_with: Vec::new(),
                    },
                    permission_plan: None,
                    params: download_params,
                    skip_if: Vec::new(),
                    verify: Vec::new(),
                },
            );
        } else if source_step_output_ref.is_some() || extract_destination.is_some() {
            let archive_path = temporary.path().join("archive.zip");
            std::fs::write(&archive_path, b"archive fixture").unwrap();
            plan.inputs.push(ExecutionInputValue {
                id: "example.recipe/archive".to_string(),
                value: RuntimeValue {
                    type_name: "file_path".to_string(),
                    value: json!(archive_path.to_string_lossy()),
                    location: Some("host".to_string()),
                },
            });
            let mut unpack_params = OrderedMap::new();
            unpack_params.insert(
                "archive".to_string(),
                if extract_destination.is_some() {
                    plan.artifacts.push(crate::planner::ExecutionArtifact {
                        id: "pending-archive".to_string(),
                        type_name: "file_path".to_string(),
                        source: crate::planner::ExecutionArtifactSource::LocalInput {
                            input_id: "example.recipe/archive".to_string(),
                        },
                        cache: "none".to_string(),
                        app_provenance: None,
                    });
                    ExecutionParamValue::Ref {
                        ref_value: "artifacts.pending-archive.local_path".to_string(),
                    }
                } else {
                    ExecutionParamValue::Ref {
                        ref_value: "inputs.example.recipe/archive".to_string(),
                    }
                },
            );
            unpack_params.insert(
                "dest".to_string(),
                ExecutionParamValue::Literal {
                    value: json!(extract_destination.unwrap_or("/data/local/tmp/extracted")),
                },
            );
            unpack_params.insert(
                "extract_on".to_string(),
                ExecutionParamValue::Literal {
                    value: json!(extract_on.unwrap_or("device")),
                },
            );
            plan.steps.insert(
                0,
                ExecutionStep {
                    id: "example.recipe/unpack".to_string(),
                    recipe_ref: "example.recipe".to_string(),
                    app_id: None,
                    type_name: "extract_archive".to_string(),
                    name: "Unpack on device".to_string(),
                    note: String::new(),
                    dependencies: Vec::new(),
                    constraints: ExecutionStepConstraints {
                        capabilities: Vec::new(),
                        conflicts_with: Vec::new(),
                    },
                    permission_plan: None,
                    params: unpack_params,
                    skip_if: Vec::new(),
                    verify: Vec::new(),
                },
            );
        }

        if legacy_before_setup {
            let legacy_index = plan
                .steps
                .iter()
                .position(|step| step.id == "copy-legacy")
                .expect("legacy copy step should exist");
            let legacy_step = plan.steps.remove(legacy_index);
            let setup_index = plan
                .steps
                .iter()
                .position(|step| step.id == "copy-setup")
                .expect("Setup Location copy step should exist");
            plan.steps.insert(setup_index, legacy_step);
        }

        let mut adapters = super::ExecutorAdapters::with_sandbox_roots(
            runtime_root,
            cache_root,
            fake_device_root,
            vec![temporary.path().to_path_buf()],
        );
        if legacy_before_setup {
            adapters
                .device_mut()
                .remote_dirs_mut()
                .insert("/storage/ABCD-1234/Games".to_string());
        }
        let mut runner = super::ExecutorRunner::new(adapters);
        let result = runner.prepare_copy_commit_snapshots_with_storage_targets(
            &mut plan,
            &[binding("location-one", setup_location_path)],
        );
        let mutating_commands = [
            "cp",
            "mkdir",
            "mv",
            "push",
            "push_sync",
            "mkdir_p",
            "remove_file",
            "remove_tree",
            "copy_on_device",
            "rm",
        ];
        assert!(runner.adapters().device().commands().iter().all(|command| {
            command
                .iter()
                .all(|part| !mutating_commands.contains(&part.as_str()))
        }));
        result
    }

    #[test]
    fn rejects_unreviewed_device_path_list_collision_with_setup_location_writer() {
        let error = prepare_legacy_copy_collision(
            "path_list",
            json!(["/data/local/tmp/extracted/settings.cfg"]),
            "device",
            "/storage/ABCD-1234/Games",
            "directory",
            "settings.cfg",
            None,
            None,
            None,
            None,
        )
        .expect_err("device path_list writes must participate in destination collision review");

        assert!(error.contains("copy-setup"), "{error}");
        assert!(error.contains("copy-legacy"), "{error}");
    }

    #[test]
    fn rejects_unreviewed_legacy_writer_collision_with_pipe_in_path() {
        let error = prepare_legacy_copy_collision_with_setup_path(
            "Games|Retro",
            "path_list",
            json!(["/data/local/tmp/extracted/settings.cfg"]),
            "device",
            "/storage/ABCD-1234/Games|Retro",
            "directory",
            "settings.cfg",
            None,
            None,
            None,
            None,
            false,
        )
        .expect_err("a pipe character is part of a path component, not a collision delimiter");

        assert!(error.contains("copy-setup"), "{error}");
        assert!(error.contains("copy-legacy"), "{error}");
    }

    #[test]
    fn allows_non_overlapping_legacy_writer_path_with_pipe_character() {
        let result = prepare_legacy_copy_collision(
            "path_list",
            json!(["/data/local/tmp/extracted/settings.cfg"]),
            "device",
            "/storage/ABCD-1234/Elsewhere|Retro",
            "directory",
            "settings.cfg",
            None,
            None,
            None,
            None,
        );

        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn rejects_unreviewable_active_legacy_copy_destination() {
        let error = prepare_legacy_copy_collision(
            "path_list",
            json!(["/data/local/tmp/extracted/settings.cfg"]),
            "device",
            "/storage/ABCD-1234/Other\nPath",
            "directory",
            "settings.cfg",
            None,
            None,
            None,
            None,
        )
        .expect_err("an active destination that cannot be reviewed must fail closed");

        assert!(error.contains("copy-legacy"), "{error}");
    }

    #[test]
    fn rejects_unreviewed_host_path_list_collision_with_trailing_slash() {
        let error = prepare_legacy_copy_collision(
            "path_list",
            json!(["/data/local/tmp/extracted/settings.cfg"]),
            "host",
            "/storage/ABCD-1234/Games/",
            "directory",
            "settings.cfg",
            None,
            None,
            None,
            None,
        )
        .expect_err("trailing separators must resolve to the reviewed destination scope");

        assert!(error.contains("copy-setup"), "{error}");
        assert!(error.contains("copy-legacy"), "{error}");
    }

    #[test]
    fn rejects_unreviewed_host_path_list_collision_with_repeated_trailing_slashes() {
        let error = prepare_legacy_copy_collision(
            "path_list",
            json!(["/data/local/tmp/extracted/settings.cfg"]),
            "host",
            "/storage/ABCD-1234/Games//",
            "directory",
            "settings.cfg",
            None,
            None,
            None,
            None,
        )
        .expect_err("host path_list writers must collide after separator normalization");

        assert!(error.contains("copy-setup"), "{error}");
        assert!(error.contains("copy-legacy"), "{error}");
    }

    #[test]
    fn rejects_unreviewed_device_file_path_collision_with_setup_location_writer() {
        let error = prepare_legacy_copy_collision(
            "file_path",
            json!("/sdcard/game.rom"),
            "device",
            "/storage/ABCD-1234/Games/game.rom",
            "file",
            "game.rom",
            Some("replace"),
            None,
            None,
            None,
        )
        .expect_err("device file_path writes must participate in destination collision review");

        assert!(error.contains("copy-setup"), "{error}");
        assert!(error.contains("copy-legacy"), "{error}");
    }

    #[test]
    fn rejects_legacy_directory_copy_that_creates_reviewed_missing_setup_scope() {
        let error = prepare_legacy_copy_collision(
            "file_path",
            json!("/sdcard/source/game.rom"),
            "device",
            "/storage/ABCD-1234/Games",
            "directory",
            "settings.cfg",
            None,
            None,
            None,
            None,
        )
        .expect_err("implicit parent-directory creation conflicts with Setup Location");

        assert!(error.contains("copy-setup"), "{error}");
        assert!(error.contains("copy-legacy"), "{error}");
        assert!(error.contains("conflicting destination effects"), "{error}");
    }

    #[test]
    fn rejects_deferred_legacy_file_copy_that_creates_reviewed_missing_setup_parent() {
        let error = prepare_legacy_copy_collision_with_setup_path(
            "Games/new-location",
            "file_path",
            json!("/tmp/legacy.cfg"),
            "host",
            "/storage/ABCD-1234/Games/legacy.cfg",
            "file",
            "settings.cfg",
            None,
            Some("steps.example.recipe/download.outputs.local_path"),
            None,
            None,
            false,
        )
        .expect_err("a deferred file copy must account for implicit parent creation");

        assert!(error.contains("copy-setup"), "{error}");
        assert!(error.contains("copy-legacy"), "{error}");
        assert!(error.contains("conflicting destination effects"), "{error}");
    }

    #[test]
    fn rejects_deferred_legacy_write_that_invalidates_later_setup_snapshot() {
        let error = prepare_legacy_copy_collision_with_setup_path(
            "Games",
            "file_path",
            json!("/tmp/legacy.cfg"),
            "host",
            "/storage/ABCD-1234/Games/legacy.cfg",
            "file",
            "setup.cfg",
            None,
            Some("steps.example.recipe/download.outputs.local_path"),
            None,
            None,
            true,
        )
        .expect_err("an earlier deferred write inside the later reviewed tree must be rejected");

        assert!(error.contains("copy-legacy"), "{error}");
        assert!(error.contains("copy-setup"), "{error}");
        assert!(error.contains("reviewed snapshot"), "{error}");
    }

    #[test]
    fn rejects_deferred_legacy_directory_copy_that_creates_reviewed_missing_setup_parent() {
        let error = prepare_legacy_copy_collision_with_setup_path(
            "Games/new-location",
            "directory_path",
            json!("/sdcard/source"),
            "device",
            "/storage/ABCD-1234/Games/other-copy",
            "directory",
            "settings.cfg",
            None,
            Some("steps.example.recipe/unpack.outputs.extracted_path"),
            None,
            None,
            false,
        )
        .expect_err("a deferred directory copy must account for implicit parent creation");

        assert!(error.contains("copy-setup"), "{error}");
        assert!(error.contains("copy-legacy"), "{error}");
        assert!(error.contains("conflicting destination effects"), "{error}");
    }

    #[test]
    fn rejects_unreviewed_device_writer_across_removable_mount_aliases() {
        let error = prepare_legacy_copy_collision(
            "directory_path",
            json!("/data/local/tmp/extracted"),
            "device",
            "/mnt/media_rw/ABCD-1234/Games/settings.cfg",
            "file",
            "settings.cfg",
            None,
            Some("steps.example.recipe/unpack.outputs.extracted_path"),
            None,
            None,
        )
        .expect_err("a deferred device writer must collide through removable mount aliases");

        assert!(error.contains("copy-setup"), "{error}");
        assert!(error.contains("copy-legacy"), "{error}");
    }

    #[test]
    fn rejects_unreviewed_device_extract_directory_collision_with_repeated_separators() {
        let error = prepare_legacy_copy_collision(
            "directory_path",
            json!("/data/local/tmp/extracted"),
            "device",
            "/storage/ABCD-1234/Games//",
            "directory",
            "settings.cfg",
            None,
            Some("steps.example.recipe/unpack.outputs.extracted_path"),
            None,
            None,
        )
        .expect_err("a deferred device directory writer must collide after path canonicalization");

        assert!(error.contains("copy-setup"), "{error}");
        assert!(error.contains("copy-legacy"), "{error}");
    }

    #[test]
    fn rejects_unreviewed_device_extract_writer_overlapping_setup_location() {
        let error = prepare_legacy_copy_collision(
            "file_path",
            json!("/tmp/legacy.cfg"),
            "host",
            "/storage/ABCD-1234/Other",
            "directory",
            "settings.cfg",
            None,
            None,
            Some("/storage/ABCD-1234/Games//"),
            None,
        )
        .expect_err("device archive extraction must join active Setup Location collision review");

        assert!(error.contains("copy-setup"), "{error}");
        assert!(error.contains("unpack"), "{error}");
    }

    #[test]
    fn allows_device_extract_writer_with_non_overlapping_reviewed_destination() {
        let result = prepare_legacy_copy_collision(
            "file_path",
            json!("/tmp/legacy.cfg"),
            "host",
            "/data/local/tmp/copy",
            "directory",
            "settings.cfg",
            None,
            None,
            Some("/data/local/tmp/extracted"),
            None,
        );

        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn host_extract_with_pending_archive_artifact_does_not_block_setup_location_plan() {
        let result = prepare_legacy_copy_collision(
            "file_path",
            json!("/tmp/legacy.cfg"),
            "host",
            "/data/local/tmp/copy",
            "directory",
            "settings.cfg",
            None,
            None,
            Some("/tmp/extracted"),
            Some("host"),
        );

        assert!(result.is_ok(), "{result:?}");
    }
}
