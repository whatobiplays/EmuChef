//! Stores configuration recovery originals and the Engine backup preference.

use std::{
    fs,
    io::{self, Write},
    path::Path,
};

#[cfg(unix)]
use std::io::Read;

use serde::{Deserialize, Serialize};

#[cfg(all(test, unix))]
use crate::configuration_backups::read_configuration_backup;
use crate::configuration_backups::{
    read_configuration_backup_for_target, ConfigurationBackupTarget, VerifiedConfigurationBackup,
};
#[cfg(test)]
use crate::configuration_backups::{
    store_configuration_backup, ConfigurationBackup, ConfigurationBackupContext,
};

const PREFERENCE_FILE_NAME: &str = "configuration-backup-preference.v1.json";
const MAX_PREFERENCE_BYTES: u64 = 128;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct BackupPreference {
    pub(super) enabled: bool,
    pub(super) revision: u64,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum InvocationStartState {
    NotStarted,
    Started,
    Unknown,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PreferenceRecord {
    version: u8,
    enabled: bool,
    revision: u64,
}

/// Reads the Engine-owned preference while the caller holds the Engine root lock.
pub(super) fn read_preference(state_root: &Path) -> io::Result<BackupPreference> {
    require_private_directory(state_root)?;
    let path = state_root.join(PREFERENCE_FILE_NAME);
    let bytes = match read_private_file(&path, MAX_PREFERENCE_BYTES) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(BackupPreference {
                enabled: true,
                revision: 0,
            })
        }
        Err(error) => return Err(error),
    };
    let record: PreferenceRecord = serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if record.version != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Engine configuration backup preference version is unsupported",
        ));
    }
    Ok(BackupPreference {
        enabled: record.enabled,
        revision: record.revision,
    })
}

/// Persists a preference change; disabling backups requires explicit confirmation.
pub(super) fn update_preference(
    state_root: &Path,
    enabled: bool,
    confirmed_opt_out: bool,
) -> io::Result<BackupPreference> {
    if !enabled && !confirmed_opt_out {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "disabling configuration backups requires explicit confirmation",
        ));
    }
    let current = read_preference(state_root)?;
    if current.enabled == enabled {
        return Ok(current);
    }
    let revision = current.revision.checked_add(1).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Engine configuration backup preference revision is exhausted",
        )
    })?;
    let record = PreferenceRecord {
        version: 1,
        enabled,
        revision,
    };
    let bytes = serde_json::to_vec(&record)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if bytes.len() as u64 > MAX_PREFERENCE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Engine configuration backup preference exceeds its size limit",
        ));
    }

    let temporary = preference_temporary_path(state_root)?;
    let result = (|| {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, state_root.join(PREFERENCE_FILE_NAME))?;
        sync_directory(state_root)?;
        Ok(BackupPreference { enabled, revision })
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

/// Accepts a reviewed backup mode only while its captured preference remains current.
///
/// `Started` preserves the mode already admitted for that attempt. This Engine-only
/// slice cannot establish an OEM invocation start; callers must leave that state
/// `Unknown` until the separate device-side admission protocol supplies proof.
#[cfg(test)]
pub(super) fn effective_mode_at_start(
    reviewed: BackupPreference,
    current: BackupPreference,
    start: InvocationStartState,
) -> io::Result<bool> {
    match start {
        InvocationStartState::Unknown => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "configuration invocation start is unresolved",
        )),
        InvocationStartState::Started => Ok(reviewed.enabled),
        InvocationStartState::NotStarted if reviewed == current => Ok(reviewed.enabled),
        InvocationStartState::NotStarted => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "configuration backup preference changed after review",
        )),
    }
}

/// Stores an original under the stable, locked Engine root using an opaque operation ID.
#[cfg(test)]
pub(super) fn capture_original(
    state_root: &Path,
    operation_id: &str,
    context: &ConfigurationBackupContext<'_>,
    original_bytes: &[u8],
) -> io::Result<ConfigurationBackup> {
    store_configuration_backup(state_root, operation_id, context, original_bytes)
}

/// Reopens an original only after its exact operation, target identity, and bytes verify.
#[cfg(all(test, unix))]
pub(super) fn reopen_original(
    state_root: &Path,
    operation_id: &str,
    context: &ConfigurationBackupContext<'_>,
) -> io::Result<VerifiedConfigurationBackup> {
    read_configuration_backup(state_root, operation_id, context)
}

/// Reopens an original for a fresh session after matching the stable selected target.
pub(super) fn reopen_original_for_target(
    state_root: &Path,
    operation_id: &str,
    target: &ConfigurationBackupTarget<'_>,
) -> io::Result<VerifiedConfigurationBackup> {
    read_configuration_backup_for_target(state_root, operation_id, target)
}

fn preference_temporary_path(state_root: &Path) -> io::Result<std::path::PathBuf> {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Ok(state_root.join(format!(
        ".{PREFERENCE_FILE_NAME}.{}-{id}.tmp",
        std::process::id()
    )))
}

fn require_private_directory(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Engine configuration recovery root is not a directory",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o777 != 0o700 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Engine configuration recovery root is not private",
            ));
        }
    }
    Ok(())
}

fn read_private_file(path: &Path, maximum_length: u64) -> io::Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() || metadata.len() > maximum_length {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Engine configuration backup preference is not a bounded regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o777 != 0o600 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Engine configuration backup preference is not private",
            ));
        }
        let mut options = fs::OpenOptions::new();
        options.read(true).custom_flags(libc::O_NOFOLLOW);
        let file = options.open(path)?;
        let opened = file.metadata()?;
        if !opened.is_file()
            || opened.permissions().mode() & 0o777 != 0o600
            || opened.len() != metadata.len()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Engine configuration backup preference changed while opening",
            ));
        }
        let mut bytes = Vec::new();
        file.take(maximum_length + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > maximum_length {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Engine configuration backup preference exceeds its size limit",
            ));
        }
        Ok(bytes)
    }
    #[cfg(not(unix))]
    {
        fs::read(path)
    }
}

fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::File::open(path)?.sync_all()
    }
    #[cfg(windows)]
    {
        crate::engine::platform_sync::sync_windows_directory(
            path,
            crate::engine::platform_sync::DirectoryFlushMode::WriteThrough,
        )
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "durable Engine preference updates are unavailable on this platform",
        ))
    }
}

/// Reads or changes the Engine-only backup preference through the internal CLI.
pub(super) fn run_preference_cli(args: &[String]) -> crate::ProcessOutput {
    const USAGE: &str =
        "usage: emuchef engine config backup-preference show | enable | disable --confirm-opt-out";
    let Some(action) = args.first().map(String::as_str) else {
        return cli_failure(2, USAGE);
    };
    let confirmed_opt_out = args
        .get(1)
        .is_some_and(|value| value == "--confirm-opt-out");
    if args.len() > 2
        || (args.len() == 2 && !confirmed_opt_out)
        || (action != "disable" && confirmed_opt_out)
    {
        return cli_failure(2, USAGE);
    }
    let engine = match super::Engine::open() {
        Ok(engine) => engine,
        Err(_) => return cli_failure(1, "Engine configuration preference is unavailable."),
    };
    let preference = match action {
        "show" => engine.configuration_backup_preference(),
        "enable" => engine.set_configuration_backup_preference(true, false),
        "disable" => engine.set_configuration_backup_preference(false, confirmed_opt_out),
        _ => return cli_failure(2, USAGE),
    };
    match preference {
        Ok(preference) => crate::ProcessOutput {
            exit_code: 0,
            stdout: format!(
                "{{\"status\":\"ok\",\"enabled\":{},\"revision\":{}}}\n",
                preference.enabled, preference.revision
            ),
            stderr: String::new(),
        },
        Err(_) => cli_failure(1, "Engine configuration preference is unavailable."),
    }
}

fn cli_failure(exit_code: i32, message: &str) -> crate::ProcessOutput {
    crate::ProcessOutput {
        exit_code,
        stdout: String::new(),
        stderr: format!("{message}\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn state_root() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        root
    }

    fn context() -> ConfigurationBackupContext<'static> {
        ConfigurationBackupContext {
            device_handle: "fixture-device",
            runtime_generation: 3,
            attempt_sequence: 5,
            package_id: "com.retroarch.aarch64",
            target_path:
                "/storage/emulated/0/Android/data/com.retroarch.aarch64/files/retroarch.cfg",
            operation: "replace",
        }
    }

    #[test]
    fn preference_defaults_on_requires_confirmation_and_revisions_aba_changes() {
        let root = state_root();
        let default = read_preference(root.path()).unwrap();
        assert_eq!(
            default,
            BackupPreference {
                enabled: true,
                revision: 0
            }
        );
        assert_eq!(
            update_preference(root.path(), false, false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        let disabled = update_preference(root.path(), false, true).unwrap();
        let enabled = update_preference(root.path(), true, false).unwrap();
        assert_eq!(
            disabled,
            BackupPreference {
                enabled: false,
                revision: 1
            }
        );
        assert_eq!(
            enabled,
            BackupPreference {
                enabled: true,
                revision: 2
            }
        );
        assert_eq!(read_preference(root.path()).unwrap(), enabled);
    }

    #[test]
    fn stale_preference_and_unknown_start_block_but_started_attempt_keeps_its_mode() {
        let reviewed = BackupPreference {
            enabled: true,
            revision: 4,
        };
        assert!(
            effective_mode_at_start(reviewed, reviewed, InvocationStartState::NotStarted).unwrap(),
        );
        assert_eq!(
            effective_mode_at_start(
                reviewed,
                BackupPreference {
                    enabled: false,
                    revision: 5
                },
                InvocationStartState::NotStarted,
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidData
        );
        assert!(effective_mode_at_start(
            reviewed,
            BackupPreference {
                enabled: false,
                revision: 5
            },
            InvocationStartState::Started,
        )
        .unwrap());
        assert_eq!(
            effective_mode_at_start(reviewed, reviewed, InvocationStartState::Unknown)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[cfg(unix)]
    #[test]
    fn recovery_original_reopens_exact_bytes_and_rejects_wrong_identity_or_changed_bytes() {
        let root = state_root();
        let original = b"custom settings and comments\n";
        let saved = capture_original(root.path(), "config-test-1", &context(), original).unwrap();
        let reopened = reopen_original(root.path(), "config-test-1", &context()).unwrap();
        assert_eq!(reopened.original_bytes(), original);
        assert_eq!(reopened.backup, saved);
        let diagnostic = format!("{reopened:?}");
        assert!(!diagnostic.contains("custom settings and comments"));
        assert!(diagnostic.contains("[omitted]"));

        let wrong_target = ConfigurationBackupContext {
            target_path: "/storage/emulated/0/Android/data/com.retroarch.aarch64/files/other.cfg",
            ..context()
        };
        assert_eq!(
            reopen_original(root.path(), "config-test-1", &wrong_target)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        fs::write(&saved.path, b"altered bytes\n").unwrap();
        assert_eq!(
            reopen_original(root.path(), "config-test-1", &context())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[cfg(unix)]
    #[test]
    fn recovery_original_fresh_session_rebinds_only_to_the_same_device_and_target() {
        let root = state_root();
        let original = b"retained config\n";
        capture_original(root.path(), "config-test-2", &context(), original).unwrap();
        let target = ConfigurationBackupTarget {
            device_handle: "fixture-device",
            package_id: "com.retroarch.aarch64",
            target_path:
                "/storage/emulated/0/Android/data/com.retroarch.aarch64/files/retroarch.cfg",
            operation: "replace",
        };
        let reopened = reopen_original_for_target(root.path(), "config-test-2", &target).unwrap();
        assert_eq!(reopened.original_bytes(), original);

        let wrong_device = ConfigurationBackupTarget {
            device_handle: "another-device",
            ..target
        };
        assert_eq!(
            reopen_original_for_target(root.path(), "config-test-2", &wrong_device)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        let wrong_package = ConfigurationBackupTarget {
            package_id: "com.other.app",
            target_path: "/storage/emulated/0/Android/data/com.other.app/files/retroarch.cfg",
            ..target
        };
        assert_eq!(
            reopen_original_for_target(root.path(), "config-test-2", &wrong_package)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        let invalid_path = ConfigurationBackupTarget {
            target_path: "relative/retroarch.cfg",
            ..target
        };
        assert_eq!(
            reopen_original_for_target(root.path(), "config-test-2", &invalid_path)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[cfg(not(unix))]
    #[test]
    fn recovery_original_storage_remains_unsupported_without_platform_proof() {
        assert_eq!(
            capture_original(Path::new("."), "config-test-1", &context(), b"bytes")
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
    }
}
