use base64::Engine as _;
use std::cell::RefCell;
use std::fmt;
use std::fs::File;
#[cfg(test)]
use std::io::Read;
use std::path::Path;

#[cfg(test)]
use std::collections::VecDeque;

use crate::device_probe::{CommandOutput, CommandRunner, DeviceProbeError};
#[cfg(any(
    test,
    feature = "android-copy-commit-helper",
    restricted_execution_copy_commit_helper
))]
use crate::owned_process::run_owned_process_with_ready_commit;
use crate::owned_process::{
    run_owned_process, run_owned_process_with_stdin_file, OwnedProcessError, ProcessCleanup,
    ProcessFailureKind, ProcessOperation,
};
#[cfg(test)]
use crate::owned_process::{
    run_owned_process_observed, run_owned_process_observed_with_ready_commit,
    run_owned_process_observed_with_stdin_file, OwnedProcessObservationHandle,
};
use crate::planner::{RootShellRoute, TargetDeviceBinding};
use crate::storage_targets::{StorageTargetBinding, StorageTargetVolumeKind};

use super::copy_commit::{CopyCommitMutation, CopyEntryKind, CopyManifestEntry};
use super::identity::{
    IdentityCheckPhase, POST_OPERATION_IDENTITY_FAILURE_MARKER,
    RESTRICTED_FILE_STREAM_IDENTITY_DOMAIN,
};
use super::root_authority::{self, DeviceCommandEffect};
use super::root_requirements::is_app_private_path;
use super::PermissionOperation;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdbCommandResult {
    pub args: Vec<String>,
    pub returncode: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdbCommandError {
    Resolution(String),
    CommandFailed {
        args: Vec<String>,
        returncode: i32,
        stderr: String,
    },
    DeviceOffline,
    DeviceUnauthorized,
    DeviceDisconnected,
    DeviceStorageExhausted,
    AdbServerUnavailable,
    TransportReset,
    TransportFailure,
    DeviceIdentityChanged {
        phase: IdentityCheckPhase,
    },
    DeviceIdentityUnverified {
        phase: IdentityCheckPhase,
    },
    ProcessFailed {
        kind: ProcessFailureKind,
        cleanup: ProcessCleanup,
    },
    TimedOut {
        cleanup: ProcessCleanup,
    },
    RootDenied,
    RootUnavailable,
    RootCheckFailed,
    RootAuthorityRevoked,
    RootAuthorityUnverified,
    RestrictedExecutionIdentityUnverified {
        phase: IdentityCheckPhase,
    },
    RestrictedExecutionPrivilegedEffectDenied,
}

#[cfg(any(
    test,
    feature = "android-copy-commit-helper",
    restricted_execution_copy_commit_helper
))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum VerifiedOperationStatus {
    Complete,
    Aborted,
    PartialWriteTerminal,
}

#[cfg(any(
    test,
    feature = "android-copy-commit-helper",
    restricted_execution_copy_commit_helper
))]
fn verify_copy_commit_operation_status(
    output: &str,
    operation_id: &str,
    action: &str,
    source_sha256: &str,
    source_length: u64,
    original_sha256: &str,
    original_length: u64,
) -> Result<VerifiedOperationStatus, AdbCommandError> {
    let completed = format!(
        "STATUS 1 {operation_id} {action} complete retroarch.cfg {source_sha256} {source_length} {original_sha256} {original_length} {source_sha256} {source_length} complete complete\n"
    );
    if output == completed {
        return Ok(VerifiedOperationStatus::Complete);
    }
    let aborted = format!(
        "STATUS 1 {operation_id} {action} aborted retroarch.cfg {source_sha256} {source_length} {original_sha256} {original_length} unknown 0 none none\n"
    );
    if output == aborted {
        return Ok(VerifiedOperationStatus::Aborted);
    }
    let failed = format!(
        "STATUS 1 {operation_id} {action} failed retroarch.cfg {source_sha256} {source_length} {original_sha256} {original_length} unknown 0 unknown unknown\n"
    );
    if output == failed {
        return Ok(VerifiedOperationStatus::PartialWriteTerminal);
    }
    Err(AdbCommandError::Resolution(
        "remote operation status is missing, stale, malformed, or does not match the reviewed write"
            .to_string(),
    ))
}

#[cfg(test)]
mod operation_status_tests {
    use super::{verify_copy_commit_operation_status, VerifiedOperationStatus};

    #[test]
    fn distinguishes_terminal_partial_write_from_unresolved_status() {
        let partial = "STATUS 1 op-1 replace failed retroarch.cfg source 12 original 9 unknown 0 unknown unknown\n";
        assert_eq!(
            verify_copy_commit_operation_status(
                partial, "op-1", "replace", "source", 12, "original", 9,
            ),
            Ok(VerifiedOperationStatus::PartialWriteTerminal)
        );

        let unresolved = "STATUS 1 op-1 replace commit_pending retroarch.cfg source 12 original 9 unknown 0 none none\n";
        assert!(verify_copy_commit_operation_status(
            unresolved, "op-1", "replace", "source", 12, "original", 9,
        )
        .is_err());
    }
}

/// Generic public result message for a completed ADB command failure.
pub(crate) const ADB_COMMAND_FAILURE_MESSAGE: &str = "The ADB command failed.";
/// Generic public result message for an interrupted ADB transport.
pub(crate) const DEVICE_TRANSPORT_INTERRUPTED_MESSAGE: &str =
    "The device connection was interrupted during execution.";
/// Stable public result message when reviewed root authority is revoked.
pub(crate) const ROOT_AUTHORITY_REVOKED_MESSAGE: &str =
    "Root authority was revoked during execution.";

impl fmt::Display for AdbCommandError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AdbCommandError::Resolution(message) => formatter.write_str(message),
            AdbCommandError::CommandFailed {
                args,
                returncode,
                stderr,
            } => write!(
                formatter,
                "The ADB command failed (exit {returncode}): {}; stderr: {stderr}",
                shell_join(args)
            ),
            AdbCommandError::DeviceOffline => {
                formatter.write_str("The reviewed device is offline.")
            }
            AdbCommandError::DeviceUnauthorized => {
                formatter.write_str("The reviewed device is unauthorized.")
            }
            AdbCommandError::DeviceDisconnected => {
                formatter.write_str("The reviewed device is disconnected or missing.")
            }
            AdbCommandError::DeviceStorageExhausted => {
                formatter.write_str("The device ran out of storage during execution.")
            }
            AdbCommandError::AdbServerUnavailable => {
                formatter.write_str("The local ADB service is unavailable.")
            }
            AdbCommandError::TransportReset => {
                formatter.write_str(DEVICE_TRANSPORT_INTERRUPTED_MESSAGE)
            }
            AdbCommandError::TransportFailure => {
                formatter.write_str("The device connection lost during execution.")
            }
            AdbCommandError::DeviceIdentityChanged { phase }
            | AdbCommandError::DeviceIdentityUnverified { phase } => {
                if *phase == IdentityCheckPhase::PostOperation {
                    formatter.write_str(POST_OPERATION_IDENTITY_FAILURE_MARKER)
                } else {
                    formatter.write_str("The reviewed device identity could not be confirmed.")
                }
            }
            AdbCommandError::ProcessFailed { .. } => {
                formatter.write_str("The ADB process failed before producing trustworthy result.")
            }
            AdbCommandError::TimedOut { .. } => formatter.write_str("The ADB operation timed out."),
            AdbCommandError::RootDenied => formatter.write_str("Root access denied by device."),
            AdbCommandError::RootUnavailable => {
                formatter.write_str("Root access unavailable on this device.")
            }
            AdbCommandError::RootCheckFailed => {
                formatter.write_str("Root access could not be checked safely.")
            }
            AdbCommandError::RootAuthorityRevoked => {
                formatter.write_str(ROOT_AUTHORITY_REVOKED_MESSAGE)
            }
            AdbCommandError::RootAuthorityUnverified => {
                formatter.write_str("Continued root authority could not be confirmed safely.")
            }
            AdbCommandError::RestrictedExecutionIdentityUnverified { phase } => {
                if *phase == IdentityCheckPhase::PostOperation {
                    formatter.write_str(POST_OPERATION_IDENTITY_FAILURE_MARKER)
                } else {
                    formatter.write_str("The restricted shell identity could not be confirmed.")
                }
            }
            AdbCommandError::RestrictedExecutionPrivilegedEffectDenied => {
                formatter.write_str("Restricted execution denied a privileged device operation.")
            }
        }
    }
}

/// Keep command failures actionable without retaining command output that may contain copied data.
const MAX_ADB_DIAGNOSTIC_INPUT_CHARS: usize = 4096;
const MAX_ADB_DIAGNOSTIC_CHARS: usize = 1024;
const MAX_ADB_DIAGNOSTIC_TOKEN_CHARS: usize = 256;
const REDACTED_DIAGNOSTIC_VALUE: &str = "[REDACTED]";
const RESTRICTED_IDENTITY_FAILURE_MARKER: &str = "__emuchef_restricted_identity_unverified__";

fn command_failed(result: &AdbCommandResult) -> AdbCommandError {
    let mut redact_next = 0;
    let args = result
        .args
        .iter()
        .map(|argument| sanitize_adb_diagnostic_text(argument, &mut redact_next))
        .collect();
    let mut redact_stderr_next = 0;
    let stderr = sanitize_adb_diagnostic_text(&result.stderr, &mut redact_stderr_next);

    AdbCommandError::CommandFailed {
        args,
        returncode: result.returncode,
        stderr,
    }
}

fn sanitize_adb_diagnostic_text(value: &str, redact_next: &mut usize) -> String {
    let mut input_chars = value.chars();
    let bounded_input = input_chars
        .by_ref()
        .take(MAX_ADB_DIAGNOSTIC_INPUT_CHARS)
        .collect::<String>();
    let input_was_truncated = input_chars.next().is_some();
    let mut safe_tokens = Vec::new();

    for token in bounded_input.split_whitespace() {
        if *redact_next > 0 {
            safe_tokens.push(REDACTED_DIAGNOSTIC_VALUE.to_string());
            *redact_next -= 1;
            if token.eq_ignore_ascii_case("bearer") {
                *redact_next += 1;
            }
            continue;
        }

        if let Some((index, delimiter)) = token
            .char_indices()
            .find(|(_, character)| *character == '=' || *character == ':')
        {
            let key = &token[..index];
            if is_sensitive_adb_diagnostic_key(key) {
                safe_tokens.push(format!("{key}{delimiter}{REDACTED_DIAGNOSTIC_VALUE}"));
                if key.eq_ignore_ascii_case("authorization")
                    && token[index + delimiter.len_utf8()..].eq_ignore_ascii_case("bearer")
                {
                    *redact_next = 1;
                }
                continue;
            }
        }

        if is_sensitive_adb_diagnostic_key(token) || token.eq_ignore_ascii_case("bearer") {
            safe_tokens.push(token.to_string());
            *redact_next = 1;
        } else if token.chars().count() > MAX_ADB_DIAGNOSTIC_TOKEN_CHARS {
            safe_tokens.push("[REDACTED-LONG-VALUE]".to_string());
        } else {
            safe_tokens.push(token.to_string());
        }
    }

    if input_was_truncated {
        safe_tokens.push("[TRUNCATED]".to_string());
    }

    let safe_text = safe_tokens.join(" ");
    let mut safe_chars = safe_text.chars();
    let bounded_safe_text = safe_chars
        .by_ref()
        .take(MAX_ADB_DIAGNOSTIC_CHARS)
        .collect::<String>();
    if safe_chars.next().is_some() {
        format!("{bounded_safe_text}[TRUNCATED]")
    } else {
        bounded_safe_text
    }
}

fn is_sensitive_adb_diagnostic_key(key: &str) -> bool {
    let normalized = key
        .trim_start_matches('-')
        .trim_matches(|character: char| {
            !character.is_ascii_alphanumeric() && character != '_' && character != '-'
        })
        .replace('-', "_")
        .to_ascii_lowercase();

    matches!(
        normalized.as_str(),
        "password"
            | "passwd"
            | "token"
            | "secret"
            | "api_key"
            | "apikey"
            | "api_secret"
            | "authorization"
            | "cookie"
            | "private_key"
            | "client_secret"
            | "access_key"
            | "refresh_token"
            | "credential"
            | "credentials"
    )
}

pub trait AdbCommandExecutor: fmt::Debug {
    fn run_for(
        &mut self,
        args: &[String],
        operation: ProcessOperation,
    ) -> Result<AdbCommandResult, AdbCommandError>;

    fn run_for_with_stdin_file(
        &mut self,
        _args: &[String],
        _operation: ProcessOperation,
        _stdin: File,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        Err(AdbCommandError::Resolution(
            "this ADB command executor cannot attach a file to child stdin".to_string(),
        ))
    }

    #[cfg(any(
        test,
        feature = "android-copy-commit-helper",
        restricted_execution_copy_commit_helper
    ))]
    fn run_for_with_ready_commit(
        &mut self,
        _args: &[String],
        _operation: ProcessOperation,
        _expected_ready: &[u8],
        _commit_frame: &[u8],
        _before_commit: &mut dyn FnMut(&mut dyn AdbCommandExecutor) -> Result<(), String>,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        Err(AdbCommandError::Resolution(
            "this ADB command executor cannot run the READY/COMMIT protocol".to_string(),
        ))
    }
}

#[derive(Debug, Default)]
pub struct ProcessAdbCommandExecutor {
    #[cfg(test)]
    process_observer: Option<OwnedProcessObservationHandle>,
}

impl ProcessAdbCommandExecutor {
    fn run_with_optional_stdin(
        &self,
        args: &[String],
        operation: ProcessOperation,
        stdin: Option<File>,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        let (executable, command_args) = args.split_first().ok_or_else(|| {
            AdbCommandError::Resolution("ADB command must not be empty.".to_string())
        })?;
        #[cfg(test)]
        let output = if let Some(observer) = self.process_observer.as_ref() {
            match stdin {
                Some(stdin) => run_owned_process_observed_with_stdin_file(
                    executable,
                    command_args,
                    operation,
                    observer.clone(),
                    stdin,
                ),
                None => run_owned_process_observed(
                    executable,
                    command_args,
                    operation,
                    observer.clone(),
                ),
            }
        } else {
            match stdin {
                Some(stdin) => {
                    run_owned_process_with_stdin_file(executable, command_args, operation, stdin)
                }
                None => run_owned_process(executable, command_args, operation),
            }
        }
        .map_err(|error| map_process_error(args, error))?;
        #[cfg(not(test))]
        let output = match stdin {
            Some(stdin) => {
                run_owned_process_with_stdin_file(executable, command_args, operation, stdin)
            }
            None => run_owned_process(executable, command_args, operation),
        }
        .map_err(|error| map_process_error(args, error))?;

        classify_completed_transport(AdbCommandResult {
            args: args.to_vec(),
            returncode: output.status_code.unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    #[cfg(any(
        test,
        feature = "android-copy-commit-helper",
        restricted_execution_copy_commit_helper
    ))]
    fn run_with_ready_commit(
        &mut self,
        args: &[String],
        operation: ProcessOperation,
        expected_ready: &[u8],
        commit_frame: &[u8],
        before_commit: &mut dyn FnMut(&mut dyn AdbCommandExecutor) -> Result<(), String>,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        let (executable, command_args) = args.split_first().ok_or_else(|| {
            AdbCommandError::Resolution("ADB command must not be empty.".to_string())
        })?;
        #[cfg(test)]
        let process_observer = self.process_observer.clone();
        #[cfg(test)]
        let output = if let Some(observer) = process_observer {
            run_owned_process_observed_with_ready_commit(
                executable,
                command_args,
                operation,
                expected_ready,
                commit_frame,
                observer.clone(),
                || before_commit(self).map_err(|_| ProcessFailureKind::ProtocolCommitPreparation),
            )
        } else {
            run_owned_process_with_ready_commit(
                executable,
                command_args,
                operation,
                expected_ready,
                commit_frame,
                || before_commit(self).map_err(|_| ProcessFailureKind::ProtocolCommitPreparation),
            )
        }
        .map_err(|error| map_process_error(args, error))?;
        #[cfg(not(test))]
        let output = run_owned_process_with_ready_commit(
            executable,
            command_args,
            operation,
            expected_ready,
            commit_frame,
            || before_commit(self).map_err(|_| ProcessFailureKind::ProtocolCommitPreparation),
        )
        .map_err(|error| map_process_error(args, error))?;

        classify_completed_transport(AdbCommandResult {
            args: args.to_vec(),
            returncode: output.status_code.unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_process_observer(observer: OwnedProcessObservationHandle) -> Self {
        Self {
            process_observer: Some(observer),
        }
    }
}

impl AdbCommandExecutor for ProcessAdbCommandExecutor {
    fn run_for(
        &mut self,
        args: &[String],
        operation: ProcessOperation,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        self.run_with_optional_stdin(args, operation, None)
    }

    fn run_for_with_stdin_file(
        &mut self,
        args: &[String],
        operation: ProcessOperation,
        stdin: File,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        self.run_with_optional_stdin(args, operation, Some(stdin))
    }

    #[cfg(any(
        test,
        feature = "android-copy-commit-helper",
        restricted_execution_copy_commit_helper
    ))]
    fn run_for_with_ready_commit(
        &mut self,
        args: &[String],
        operation: ProcessOperation,
        expected_ready: &[u8],
        commit_frame: &[u8],
        before_commit: &mut dyn FnMut(&mut dyn AdbCommandExecutor) -> Result<(), String>,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        self.run_with_ready_commit(args, operation, expected_ready, commit_frame, before_commit)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RootProbeOutcome {
    Granted,
    Denied,
    Unavailable,
    CheckFailed {
        reason: RootProbeFailureReason,
        message: &'static str,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootProbeFailureReason {
    TimedOut,
    Transport,
    UnexpectedResponse,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RootProbeEvidence {
    pub outcome: RootProbeOutcome,
    pub route: Option<RootShellRoute>,
}

impl RootProbeEvidence {
    pub(crate) fn status_json(&self) -> serde_json::Value {
        let mut value = self.outcome.status_json();
        if let Some(route) = self.route {
            value["rootShellRoute"] =
                serde_json::to_value(route).expect("a root-shell route is always serializable");
        }
        value
    }
}

impl RootProbeOutcome {
    pub fn status_json(&self) -> serde_json::Value {
        match self {
            Self::Granted => serde_json::json!({ "status": "granted" }),
            Self::Denied => serde_json::json!({ "status": "denied" }),
            Self::Unavailable => serde_json::json!({ "status": "unavailable" }),
            Self::CheckFailed { reason, message } => serde_json::json!({
                "status": "checkFailed",
                "reason": match reason {
                    RootProbeFailureReason::TimedOut => "timedOut",
                    RootProbeFailureReason::Transport => "transport",
                    RootProbeFailureReason::UnexpectedResponse => "unexpectedResponse",
                },
                "message": message,
            }),
        }
    }
}

#[cfg(test)]
pub fn probe_root<E: AdbCommandExecutor>(
    executor: &mut E,
    adb_path: &str,
    serial: &str,
) -> RootProbeOutcome {
    match probe_root_typed(executor, adb_path, serial) {
        Ok(outcome) => outcome,
        Err(AdbCommandError::TimedOut { .. }) => RootProbeOutcome::CheckFailed {
            reason: RootProbeFailureReason::TimedOut,
            message: "Root authorization timed out. Try again.",
        },
        Err(error) => {
            if error.is_transport_failure() {
                RootProbeOutcome::CheckFailed {
                    reason: RootProbeFailureReason::Transport,
                    message: "The device connection failed during the root access check.",
                }
            } else {
                RootProbeOutcome::CheckFailed {
                    reason: RootProbeFailureReason::UnexpectedResponse,
                    message: "The root access check could not be completed.",
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn probe_root_typed<E: AdbCommandExecutor>(
    executor: &mut E,
    adb_path: &str,
    serial: &str,
) -> Result<RootProbeOutcome, AdbCommandError> {
    probe_root_route_typed(executor, adb_path, serial).map(|evidence| evidence.outcome)
}

pub(crate) fn probe_root_with_route<E: AdbCommandExecutor>(
    executor: &mut E,
    adb_path: &str,
    serial: &str,
) -> RootProbeEvidence {
    match probe_root_route_typed(executor, adb_path, serial) {
        Ok(evidence) => evidence,
        Err(AdbCommandError::TimedOut { .. }) => RootProbeEvidence {
            outcome: RootProbeOutcome::CheckFailed {
                reason: RootProbeFailureReason::TimedOut,
                message: "Root authorization timed out. Try again.",
            },
            route: None,
        },
        Err(error) => {
            let (reason, message) = if error.is_transport_failure() {
                (
                    RootProbeFailureReason::Transport,
                    "The device connection failed during root access check.",
                )
            } else {
                (
                    RootProbeFailureReason::UnexpectedResponse,
                    "The root access check could not be completed.",
                )
            };
            RootProbeEvidence {
                outcome: RootProbeOutcome::CheckFailed { reason, message },
                route: None,
            }
        }
    }
}

fn probe_root_route_typed<E: AdbCommandExecutor>(
    executor: &mut E,
    adb_path: &str,
    serial: &str,
) -> Result<RootProbeEvidence, AdbCommandError> {
    let su_command_result =
        run_root_probe_with_mode(executor, adb_path, serial, RootShellMode::SuCommand)?;
    let su_command_outcome = classify_root_result(&su_command_result);
    if su_command_outcome == RootProbeOutcome::Granted {
        return Ok(RootProbeEvidence {
            outcome: su_command_outcome,
            route: Some(RootShellRoute::SuCommand),
        });
    }
    if !is_unsupported_su_command(&su_command_result) {
        return Ok(RootProbeEvidence {
            outcome: su_command_outcome,
            route: None,
        });
    }

    let su_zero_result =
        run_root_probe_with_mode(executor, adb_path, serial, RootShellMode::SuUserId)?;
    let su_zero_outcome = classify_root_result(&su_zero_result);
    Ok(RootProbeEvidence {
        route: (su_zero_outcome == RootProbeOutcome::Granted).then_some(RootShellRoute::SuZero),
        outcome: su_zero_outcome,
    })
}

fn run_root_probe_with_mode<E: AdbCommandExecutor>(
    executor: &mut E,
    adb_path: &str,
    serial: &str,
    root_shell_mode: RootShellMode,
) -> Result<AdbCommandResult, AdbCommandError> {
    let mut args = vec![
        adb_path.to_string(),
        "-s".to_string(),
        serial.to_string(),
        "shell".to_string(),
    ];
    match root_shell_mode {
        RootShellMode::SuCommand => {
            args.extend(["su".to_string(), "-c".to_string(), "id".to_string()]);
        }
        RootShellMode::SuUserId => {
            args.extend(["su".to_string(), "0".to_string(), "id".to_string()]);
        }
    }
    let result = executor.run_for(&args, ProcessOperation::RootPreflight)?;
    classify_completed_transport(result)
}

fn is_unsupported_su_command(result: &AdbCommandResult) -> bool {
    if result.returncode == 0 {
        return false;
    }
    let output = format!("{}\n{}", result.stdout, result.stderr).to_ascii_lowercase();
    output.contains("invalid uid/gid '-c'")
}

fn root_identity_has_uid_zero(stdout: &str) -> bool {
    let normalized = stdout.trim().to_ascii_lowercase();
    normalized == "0"
        || normalized
            .split_whitespace()
            .any(|part| part.starts_with("uid=0(") || part == "uid=0")
}

fn root_identity_has_verified_context(stdout: &str) -> bool {
    stdout.split_whitespace().any(|part| {
        let Some(context) = part.strip_prefix("context=") else {
            return false;
        };
        let mut components = context.split(':');
        let user = components.next();
        let role = components.next();
        let domain = components.next();
        let level = components.next();
        matches!(user, Some("u"))
            && matches!(role, Some("r"))
            && matches!(domain, Some("su" | "magisk" | "superuser"))
            && level.is_some_and(|level| level.starts_with('s'))
    })
}

fn probe_root_typed_with_mode<E: AdbCommandExecutor>(
    executor: &mut E,
    adb_path: &str,
    serial: &str,
    root_shell_mode: RootShellMode,
) -> Result<RootProbeOutcome, AdbCommandError> {
    let result = run_root_probe_with_mode(executor, adb_path, serial, root_shell_mode)?;
    Ok(classify_root_result(&result))
}

fn classify_root_result(result: &AdbCommandResult) -> RootProbeOutcome {
    if root_identity_has_uid_zero(&result.stdout)
        && root_identity_has_verified_context(&result.stdout)
    {
        return RootProbeOutcome::Granted;
    }
    let combined = format!("{}\n{}", result.stdout, result.stderr);
    let lower = combined.to_ascii_lowercase();
    if result.returncode == 0 && root_identity_has_uid_zero(&result.stdout) {
        RootProbeOutcome::CheckFailed {
            reason: RootProbeFailureReason::UnexpectedResponse,
            message: "The root access check returned an unexpected response.",
        }
    } else if is_unavailable_root(&lower) {
        RootProbeOutcome::Unavailable
    } else if is_denied_root(&lower) {
        RootProbeOutcome::Denied
    } else {
        RootProbeOutcome::CheckFailed {
            reason: RootProbeFailureReason::UnexpectedResponse,
            message: "The root access check returned an unexpected response.",
        }
    }
}

/// Interprets the fixed `test` status protocol used by CopyCommit path checks.
/// Android `test` returns 1 for a false predicate; diagnostics and every other
/// status indicate that the check itself did not complete safely.
fn copy_commit_predicate_result(result: &AdbCommandResult) -> Result<bool, AdbCommandError> {
    if result.stdout.is_empty() && result.stderr.is_empty() {
        match result.returncode {
            0 => return Ok(true),
            1 => return Ok(false),
            _ => {}
        }
    }

    Err(AdbCommandError::CommandFailed {
        args: result.args.clone(),
        returncode: result.returncode,
        stderr: "CopyCommit path predicate could not be evaluated safely".to_string(),
    })
}

impl AdbCommandError {
    fn allows_post_identity_probe(&self) -> bool {
        matches!(
            self,
            Self::CommandFailed { .. }
                | Self::RootDenied
                | Self::RootUnavailable
                | Self::RootCheckFailed
                | Self::DeviceStorageExhausted
        )
    }

    fn is_transport_failure(&self) -> bool {
        matches!(
            self,
            Self::DeviceOffline
                | Self::DeviceUnauthorized
                | Self::DeviceDisconnected
                | Self::AdbServerUnavailable
                | Self::TransportReset
                | Self::TransportFailure
        )
    }
}

fn is_unavailable_root(text: &str) -> bool {
    [
        "su: not found",
        "su: inaccessible",
        "command not found",
        "no such file or directory",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

fn is_denied_root(text: &str) -> bool {
    [
        "permission denied",
        "not permitted",
        "operation not permitted",
        "access denied",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

#[derive(Debug)]
pub struct AdbCommandRunner<E: AdbCommandExecutor = ProcessAdbCommandExecutor> {
    executable: String,
    serial: Option<String>,
    executor: E,
}

impl AdbCommandRunner<ProcessAdbCommandExecutor> {
    pub fn new(executable: impl Into<String>, serial: Option<String>) -> Self {
        Self::with_executor(executable, serial, ProcessAdbCommandExecutor::default())
    }
}

impl<E: AdbCommandExecutor> AdbCommandRunner<E> {
    pub fn with_executor(
        executable: impl Into<String>,
        serial: Option<String>,
        executor: E,
    ) -> Self {
        Self {
            executable: executable.into(),
            serial,
            executor,
        }
    }

    #[cfg(test)]
    pub fn executor(&self) -> &E {
        &self.executor
    }

    pub(super) fn serial(&self) -> Option<&str> {
        self.serial.as_deref()
    }
    #[cfg(any(
        test,
        feature = "android-copy-commit-helper",
        restricted_execution_copy_commit_helper
    ))]
    fn full_args(&self, args: &[String]) -> Vec<String> {
        let mut full_args = vec![self.executable.clone()];
        if let Some(serial) = self.serial.as_deref() {
            full_args.push("-s".to_string());
            full_args.push(serial.to_string());
        }
        full_args.extend_from_slice(args);
        full_args
    }

    pub(super) fn run_identity_command(
        &mut self,
        args: Vec<String>,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        self.run(args, true, ProcessOperation::Probe)
    }

    fn run(
        &mut self,
        args: Vec<String>,
        check: bool,
        operation: ProcessOperation,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        let mut full_args = vec![self.executable.clone()];
        if let Some(serial) = self.serial.as_deref() {
            full_args.push("-s".to_string());
            full_args.push(serial.to_string());
        }
        full_args.extend(args);
        self.run_raw(full_args, check, operation)
    }

    fn run_with_stdin_file(
        &mut self,
        args: Vec<String>,
        check: bool,
        operation: ProcessOperation,
        stdin: File,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        let mut full_args = vec![self.executable.clone()];
        if let Some(serial) = self.serial.as_deref() {
            full_args.push("-s".to_string());
            full_args.push(serial.to_string());
        }
        full_args.extend(args);
        self.run_raw_with_stdin_file(full_args, check, operation, stdin)
    }

    #[cfg(any(
        test,
        feature = "android-copy-commit-helper",
        restricted_execution_copy_commit_helper
    ))]
    fn run_with_ready_commit(
        &mut self,
        args: Vec<String>,
        check: bool,
        operation: ProcessOperation,
        expected_ready: &[u8],
        commit_frame: &[u8],
        before_commit: &mut dyn FnMut(&mut dyn AdbCommandExecutor) -> Result<(), String>,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        let mut full_args = vec![self.executable.clone()];
        if let Some(serial) = self.serial.as_deref() {
            full_args.push("-s".to_string());
            full_args.push(serial.to_string());
        }
        full_args.extend(args);
        self.run_raw_with_ready_commit(
            full_args,
            check,
            operation,
            expected_ready,
            commit_frame,
            before_commit,
        )
    }

    fn run_raw(
        &mut self,
        full_args: Vec<String>,
        check: bool,
        operation: ProcessOperation,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        let result = self.executor.run_for(&full_args, operation)?;
        let result = classify_completed_transport(result)?;
        if classify_completed_storage(operation, &full_args, &result) {
            return Err(AdbCommandError::DeviceStorageExhausted);
        }
        if check && result.returncode != 0 {
            if operation == ProcessOperation::Install {
                Err(classify_install_rejection(&result))
            } else {
                Err(command_failed(&result))
            }
        } else {
            Ok(result)
        }
    }

    fn run_raw_with_stdin_file(
        &mut self,
        full_args: Vec<String>,
        check: bool,
        operation: ProcessOperation,
        stdin: File,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        let result = self
            .executor
            .run_for_with_stdin_file(&full_args, operation, stdin)?;
        let result = classify_completed_transport(result)?;
        if classify_completed_storage(operation, &full_args, &result) {
            return Err(AdbCommandError::DeviceStorageExhausted);
        }
        if check && result.returncode != 0 {
            if operation == ProcessOperation::Install {
                Err(classify_install_rejection(&result))
            } else {
                Err(command_failed(&result))
            }
        } else {
            Ok(result)
        }
    }

    #[cfg(any(
        test,
        feature = "android-copy-commit-helper",
        restricted_execution_copy_commit_helper
    ))]
    fn run_raw_with_ready_commit(
        &mut self,
        full_args: Vec<String>,
        check: bool,
        operation: ProcessOperation,
        expected_ready: &[u8],
        commit_frame: &[u8],
        before_commit: &mut dyn FnMut(&mut dyn AdbCommandExecutor) -> Result<(), String>,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        let result = self.executor.run_for_with_ready_commit(
            &full_args,
            operation,
            expected_ready,
            commit_frame,
            before_commit,
        )?;
        let result = classify_completed_transport(result)?;
        if classify_completed_storage(operation, &full_args, &result) {
            return Err(AdbCommandError::DeviceStorageExhausted);
        }
        if check && result.returncode != 0 {
            Err(command_failed(&result))
        } else {
            Ok(result)
        }
    }
}

/// Lets the T04 parser use the same injected ADB executor and serial as the
/// copy adapter, while keeping its read-only command boundary intact.
struct StorageEvidenceCommandRunner<'a, E: AdbCommandExecutor> {
    runner: RefCell<&'a mut AdbCommandRunner<E>>,
}

impl<E: AdbCommandExecutor> CommandRunner for StorageEvidenceCommandRunner<'_, E> {
    fn run(&self, argv: &[String]) -> Result<CommandOutput, DeviceProbeError> {
        let result = self
            .runner
            .borrow_mut()
            .run_raw(argv.to_vec(), false, ProcessOperation::Probe)
            .map_err(|error| match error {
                AdbCommandError::TimedOut { .. } => DeviceProbeError::TimedOut,
                AdbCommandError::DeviceOffline
                | AdbCommandError::DeviceUnauthorized
                | AdbCommandError::DeviceDisconnected
                | AdbCommandError::AdbServerUnavailable
                | AdbCommandError::TransportReset
                | AdbCommandError::TransportFailure => DeviceProbeError::Unavailable {
                    message: "T04 storage observation transport failed".to_string(),
                },
                _ => DeviceProbeError::Failed {
                    message: "T04 storage observation failed".to_string(),
                },
            })?;
        Ok(CommandOutput {
            status_code: Some(result.returncode),
            stdout: result.stdout,
            stderr: result.stderr,
        })
    }
}

/// Convert Android package-manager rejection markers to stable, sanitized
/// categories without retaining command output, package names, or paths.
fn classify_install_rejection(result: &AdbCommandResult) -> AdbCommandError {
    let diagnostic = format!("{}\n{}", result.stdout, result.stderr).to_ascii_uppercase();
    if diagnostic.contains("INSTALL_FAILED_VERSION_DOWNGRADE") {
        return AdbCommandError::Resolution(
            "android_version_failed: Android rejected a version downgrade.".to_owned(),
        );
    }

    const SIGNING_FAILURES: [&str; 4] = [
        "INSTALL_FAILED_UPDATE_INCOMPATIBLE",
        "INSTALL_FAILED_SHARED_USER_INCOMPATIBLE",
        "INSTALL_PARSE_FAILED_NO_CERTIFICATES",
        "INSTALL_PARSE_FAILED_INCONSISTENT_CERTIFICATES",
    ];
    if SIGNING_FAILURES
        .iter()
        .any(|marker| diagnostic.contains(marker))
    {
        return AdbCommandError::Resolution(
            "android_signing_failed: Android rejected the APK signing identity.".to_owned(),
        );
    }

    if diagnostic.contains("INSTALL_FAILED_") || diagnostic.contains("INSTALL_PARSE_FAILED_") {
        return AdbCommandError::Resolution(
            "android_install_failed: Android rejected the APK installation.".to_owned(),
        );
    }

    command_failed(result)
}

/// Bind generic reviewed-plan commands to a known mutating operation shape
/// before storage classification.  Unknown commands remain a defensive
/// fallback and their echoed text cannot manufacture an ENOSPC result.
fn reviewed_plan_operation(args: &[String]) -> ProcessOperation {
    let args = if args.first().map(String::as_str) == Some("-s") {
        args.get(2..).unwrap_or_default()
    } else {
        args
    };
    match args.first().map(String::as_str) {
        Some("install") => ProcessOperation::Install,
        Some("push") => ProcessOperation::Push,
        Some("shell") => match args.get(1).map(String::as_str) {
            Some("mkdir" | "mkdirs" | "rm" | "cp" | "mv" | "touch" | "dd" | "unzip") => {
                ProcessOperation::ShellMutation
            }
            Some("pm")
                if matches!(
                    args.get(2).map(String::as_str),
                    Some("grant" | "revoke" | "clear")
                ) =>
            {
                ProcessOperation::ShellMutation
            }
            Some("appops") if args.get(2).map(String::as_str) == Some("set") => {
                ProcessOperation::ShellMutation
            }
            _ => ProcessOperation::GenericFallback,
        },
        _ => ProcessOperation::GenericFallback,
    }
}

/// Stage the helper embedded in the backend executable for `adb push`.
///
/// Tauri packages the backend sidecar, not Cargo's build directory. Embedding
/// the Android helper keeps the packaged sidecar self-contained; a private
/// temporary file supplies the local pathname required by `adb push`.
#[cfg(any(
    feature = "android-copy-commit-helper",
    restricted_execution_copy_commit_helper
))]
fn stage_android_copy_commit_helper(abi: &str) -> Result<tempfile::NamedTempFile, AdbCommandError> {
    let payload = crate::qualification_build::verified_android_helper(abi).ok_or_else(|| {
        AdbCommandError::Resolution(
            "selected-root helper ABI or artifact identity could not be verified".into(),
        )
    })?;
    let mut staged = tempfile::NamedTempFile::new().map_err(|_| {
        AdbCommandError::Resolution("selected-root helper payload could not be staged".into())
    })?;
    std::io::Write::write_all(&mut staged, payload).map_err(|_| {
        AdbCommandError::Resolution("selected-root helper payload could not be written".into())
    })?;
    Ok(staged)
}

#[derive(Debug)]
pub struct RealAdbDevice<E: AdbCommandExecutor = ProcessAdbCommandExecutor> {
    runner: AdbCommandRunner<E>,
    last_error: Option<AdbCommandError>,
    identity: super::identity::IdentityGuard,
    root_authority: root_authority::RootAuthorityGuard,
    root_shell_mode: RootShellMode,
    restricted_execution: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RootShellMode {
    SuCommand,
    SuUserId,
}

impl From<RootShellRoute> for RootShellMode {
    fn from(route: RootShellRoute) -> Self {
        match route {
            RootShellRoute::SuCommand => Self::SuCommand,
            RootShellRoute::SuZero => Self::SuUserId,
        }
    }
}

impl RealAdbDevice<ProcessAdbCommandExecutor> {
    pub fn new(executable: impl Into<String>, serial: Option<String>) -> Self {
        Self {
            runner: AdbCommandRunner::new(executable, serial),
            last_error: None,
            identity: super::identity::IdentityGuard::default(),
            root_authority: root_authority::RootAuthorityGuard::default(),
            root_shell_mode: RootShellMode::SuCommand,
            restricted_execution: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn new_with_process_observer(
        executable: impl Into<String>,
        serial: Option<String>,
        observer: OwnedProcessObservationHandle,
    ) -> Self {
        Self {
            runner: AdbCommandRunner::with_executor(
                executable,
                serial,
                ProcessAdbCommandExecutor::with_process_observer(observer),
            ),
            last_error: None,
            identity: super::identity::IdentityGuard::default(),
            root_authority: root_authority::RootAuthorityGuard::default(),
            root_shell_mode: RootShellMode::SuCommand,
            restricted_execution: false,
        }
    }
}

impl<E: AdbCommandExecutor> RealAdbDevice<E> {
    #[cfg(test)]
    pub fn with_executor(executable: impl Into<String>, serial: Option<&str>, executor: E) -> Self {
        Self {
            runner: AdbCommandRunner::with_executor(
                executable,
                serial.map(ToString::to_string),
                executor,
            ),
            last_error: None,
            identity: super::identity::IdentityGuard::default(),
            root_authority: root_authority::RootAuthorityGuard::default(),
            root_shell_mode: RootShellMode::SuCommand,
            restricted_execution: false,
        }
    }

    #[cfg(test)]
    pub fn command_executor(&self) -> &E {
        self.runner.executor()
    }

    pub(crate) fn take_last_error(&mut self) -> Option<AdbCommandError> {
        self.last_error.take()
    }

    pub(crate) fn configure_identity_guard(&mut self, target: Option<&TargetDeviceBinding>) {
        if target.is_some() {
            self.identity.configure(target);
        } else {
            self.identity.disable();
        }
    }

    pub(crate) fn configure_root_authority(&mut self, reviewed_root_authorized: bool) {
        self.root_authority.configure(reviewed_root_authorized);
    }

    pub(crate) fn configure_root_shell_route(&mut self, route: Option<RootShellRoute>) {
        self.root_shell_mode = route
            .map(RootShellMode::from)
            .unwrap_or(RootShellMode::SuCommand);
    }

    pub(crate) fn configure_restricted_execution(&mut self, restricted: bool) {
        self.restricted_execution = restricted;
    }

    pub(crate) fn root_authority_failure_after_mutation(&self) -> bool {
        self.root_authority.has_trustworthy_mutation()
    }

    fn map_public<T>(&mut self, result: Result<T, AdbCommandError>) -> Result<T, String> {
        match result {
            Ok(value) => Ok(value),
            Err(error) => {
                self.last_error = Some(error.clone());
                Err(error_string(error))
            }
        }
    }

    fn guarded<T>(
        &mut self,
        effect: DeviceCommandEffect,
        operation: impl FnOnce(&mut Self) -> Result<T, AdbCommandError>,
    ) -> Result<T, String> {
        let result = self.guarded_typed(effect, operation);
        self.map_public(result)
    }

    fn guarded_typed<T>(
        &mut self,
        effect: DeviceCommandEffect,
        operation: impl FnOnce(&mut Self) -> Result<T, AdbCommandError>,
    ) -> Result<T, AdbCommandError> {
        if let Err(error) = self
            .identity
            .check(&mut self.runner, IdentityCheckPhase::PreOperation)
        {
            self.last_error = Some(error.clone());
            return Err(error);
        }
        if let Err(error) = self.check_restricted_shell_identity(IdentityCheckPhase::PreOperation) {
            self.last_error = Some(error.clone());
            return Err(error);
        }
        let result = operation(self);
        self.root_authority.record_result(effect, &result);
        let should_post_check = result
            .as_ref()
            .err()
            .is_none_or(AdbCommandError::allows_post_identity_probe);
        if should_post_check {
            if let Err(error) =
                self.check_restricted_shell_identity(IdentityCheckPhase::PostOperation)
            {
                self.last_error = Some(error.clone());
                return Err(error);
            }
            if let Err(error) = self
                .identity
                .check(&mut self.runner, IdentityCheckPhase::PostOperation)
            {
                self.last_error = Some(error.clone());
                return Err(error);
            }
        }
        if let Err(error) = &result {
            self.last_error = Some(error.clone());
        }
        result
    }

    fn check_restricted_shell_identity(
        &mut self,
        phase: IdentityCheckPhase,
    ) -> Result<(), AdbCommandError> {
        if !self.restricted_execution {
            return Ok(());
        }
        let mut probe = |command: &str| {
            self.runner
                .run(
                    vec!["shell".to_string(), command.to_string()],
                    false,
                    ProcessOperation::Predicate,
                )
                .ok()
                .filter(|result| result.returncode == 0)
                .map(|result| result.stdout.trim_end_matches(['\r', '\n']).to_owned())
        };
        if probe("id -u").as_deref() != Some("2000")
            || probe("id -Z").as_deref() != Some("u:r:shell:s0")
        {
            return Err(AdbCommandError::RestrictedExecutionIdentityUnverified { phase });
        }
        // adbd drops privileges by default on secure builds. An explicit 0 also
        // requests that it drop privileges, regardless of the build default.
        match probe("getprop service.adb.root").as_deref() {
            Some("0") => Ok(()),
            Some("") if probe("getprop ro.secure").as_deref() == Some("1") => Ok(()),
            _ => Err(AdbCommandError::RestrictedExecutionIdentityUnverified { phase }),
        }
    }

    pub fn check_root(&mut self) -> Result<(), String> {
        self.guarded(DeviceCommandEffect::ReadOnly, |device| {
            device.check_root_unchecked()
        })
    }

    fn check_root_unchecked(&mut self) -> Result<(), AdbCommandError> {
        if self.restricted_execution {
            return Err(AdbCommandError::RestrictedExecutionPrivilegedEffectDenied);
        }
        let Some(serial) = self.runner.serial.clone() else {
            let error = AdbCommandError::RootCheckFailed;
            return Err(error);
        };
        let result = probe_root_typed_with_mode(
            &mut self.runner.executor,
            &self.runner.executable,
            &serial,
            self.root_shell_mode,
        );
        let result = result?;
        match result {
            RootProbeOutcome::Granted => Ok(()),
            RootProbeOutcome::Denied => Err(AdbCommandError::RootDenied),
            RootProbeOutcome::Unavailable => Err(AdbCommandError::RootUnavailable),
            RootProbeOutcome::CheckFailed { .. } => Err(AdbCommandError::RootCheckFailed),
        }
    }

    pub fn install_apk(&mut self, apk_path: &Path, replace_existing: bool) -> Result<(), String> {
        let mut args = vec!["install".to_string()];
        if replace_existing {
            args.push("-r".to_string());
        }
        args.push(apk_path.to_string_lossy().to_string());
        self.guarded(DeviceCommandEffect::Mutating, |device| {
            device
                .runner
                .run(args, true, ProcessOperation::Install)
                .map(|_| ())
        })
    }

    pub fn push(&mut self, source: &Path, dest: &str, sync: bool) -> Result<(), String> {
        let dest = dest.to_string();
        self.guarded(DeviceCommandEffect::Mutating, |device| {
            device.push_file_unchecked(source, &dest, sync)
        })
    }

    /// Keep directory and sync pushes on ADB's standard service. Restricted
    /// runs stream individual reviewed files through one identity-guarded shell.
    fn push_file_unchecked(
        &mut self,
        source: &Path,
        destination: &str,
        sync: bool,
    ) -> Result<(), AdbCommandError> {
        if self.restricted_execution {
            if sync || !source.is_file() || contains_app_private_device_path(destination) {
                return Err(AdbCommandError::RestrictedExecutionPrivilegedEffectDenied);
            }
            let identity_digest = self
                .identity
                .restricted_file_stream_identity_digest()
                .ok_or(AdbCommandError::DeviceIdentityUnverified {
                    phase: IdentityCheckPhase::PreOperation,
                })?;
            let input = File::open(source).map_err(|_| {
                AdbCommandError::Resolution(
                    "The reviewed file could not be opened for restricted transfer.".to_string(),
                )
            })?;
            let metadata = input.metadata().map_err(|_| {
                AdbCommandError::Resolution(
                    "The reviewed file could not be opened for restricted transfer.".to_string(),
                )
            })?;
            if !metadata.is_file() {
                return Err(AdbCommandError::RestrictedExecutionPrivilegedEffectDenied);
            }
            let quoted_destination = shell_quote(destination);
            let command = format!(
                "cat > {quoted_destination} && dd if=/dev/null of={quoted_destination} count=0 conv=notrunc,fsync"
            );
            let result = self.runner.run_with_stdin_file(
                vec![
                    "shell".to_string(),
                    guard_restricted_file_stream_identity(&command, &identity_digest),
                ],
                false,
                ProcessOperation::Push,
                input,
            )?;
            if result.returncode == 125
                && result.stderr.contains(RESTRICTED_IDENTITY_FAILURE_MARKER)
            {
                return Err(AdbCommandError::RestrictedExecutionIdentityUnverified {
                    phase: IdentityCheckPhase::PreOperation,
                });
            }
            if result.returncode != 0 {
                return Err(command_failed(&result));
            }
            return Ok(());
        }

        let durable_file = !source.is_dir();
        let mut args = vec!["push".to_string()];
        if sync {
            args.push("--sync".to_string());
        }
        args.push(source.to_string_lossy().to_string());
        args.push(destination.to_string());
        self.runner.run(args, true, ProcessOperation::Push)?;
        if durable_file {
            // ADB sync completion is not a durability boundary. Reopen the
            // exact copied file writable through dd and request conv=fsync
            // without truncating or changing its contents. The standalone
            // fsync applet opens shared-storage paths in a mode that can be
            // rejected even when a writable descriptor can be synchronized.
            self.run_shell_unchecked(
                vec![
                    "dd".to_string(),
                    "if=/dev/null".to_string(),
                    format!("of={destination}"),
                    "count=0".to_string(),
                    "conv=notrunc,fsync".to_string(),
                ],
                true,
                ProcessOperation::DeviceCopy,
            )?;
        }
        Ok(())
    }

    pub fn mkdir_p(&mut self, path: &str) -> Result<(), String> {
        self.guarded(DeviceCommandEffect::Mutating, |device| {
            device
                .run_shell_unchecked(
                    vec!["mkdir".to_string(), "-p".to_string(), path.to_string()],
                    true,
                    ProcessOperation::ShellMutation,
                )
                .map(|_| ())
        })
    }

    pub fn remove_file(&mut self, path: &str) -> Result<(), String> {
        self.guarded(DeviceCommandEffect::Mutating, |device| {
            device
                .run_shell_unchecked(
                    vec!["rm".to_string(), "-f".to_string(), path.to_string()],
                    true,
                    ProcessOperation::ShellMutation,
                )
                .map(|_| ())
        })
    }

    pub fn remove_tree(&mut self, path: &str) -> Result<(), String> {
        self.guarded(DeviceCommandEffect::Mutating, |device| {
            device
                .run_shell_unchecked(
                    vec!["rm".to_string(), "-rf".to_string(), path.to_string()],
                    true,
                    ProcessOperation::ShellMutation,
                )
                .map(|_| ())
        })
    }

    pub fn copy_on_device(
        &mut self,
        source: &str,
        dest: &str,
        recursive: bool,
        privileged: bool,
    ) -> Result<(), String> {
        let mut args = vec!["cp".to_string()];
        if recursive {
            args.push("-R".to_string());
        }
        args.push(source.to_string());
        args.push(dest.to_string());
        self.guarded(DeviceCommandEffect::Mutating, |device| {
            device
                .run_shell_with_privilege_unchecked(
                    args,
                    true,
                    privileged || is_app_private_path(source) || is_app_private_path(dest),
                    ProcessOperation::DeviceCopy,
                )
                .map(|_| ())
        })
    }

    pub fn package_installed(&mut self, package_name: &str) -> Result<bool, String> {
        self.guarded(DeviceCommandEffect::ReadOnly, |device| {
            let result = device.run_android_shell_unchecked(
                vec![
                    "pm".to_string(),
                    "path".to_string(),
                    package_name.to_string(),
                ],
                false,
                ProcessOperation::Predicate,
            )?;
            Ok(result.returncode == 0 && result.stdout.contains("package:"))
        })
    }

    /// Inspect one package process through the selected device identity guard.
    #[cfg(test)]
    pub fn app_process_running(&mut self, package_name: &str) -> Result<bool, String> {
        let package_name = package_name.to_string();
        self.guarded(DeviceCommandEffect::ReadOnly, |device| {
            let result = device.run_android_shell_unchecked(
                vec!["pidof".to_string(), package_name],
                false,
                ProcessOperation::Predicate,
            )?;
            if result.returncode == 0 {
                let pids = result.stdout.split_whitespace().collect::<Vec<_>>();
                if !pids.is_empty()
                    && pids
                        .iter()
                        .all(|pid| pid.parse::<u32>().is_ok_and(|pid| pid > 0))
                {
                    return Ok(true);
                }
                return Err(AdbCommandError::Resolution(
                    "Android process query returned an invalid result".to_string(),
                ));
            }
            if result.returncode == 1 && result.stdout.trim().is_empty() {
                return Ok(false);
            }
            Err(AdbCommandError::Resolution(
                "Android process state could not be verified".to_string(),
            ))
        })
    }

    /// Checks one package process against the UID assigned to its reviewed Android user.
    pub fn app_process_running_for_user(
        &mut self,
        package_name: &str,
        user_id: u32,
    ) -> Result<bool, String> {
        if !is_valid_android_package_name(package_name) {
            return Err("Android package identity is invalid".to_string());
        }
        let package_name = package_name.to_string();
        self.guarded(DeviceCommandEffect::ReadOnly, |device| {
            let package_result = device.run_android_shell_unchecked(
                vec![
                    "pm".to_string(),
                    "list".to_string(),
                    "packages".to_string(),
                    "-U".to_string(),
                    "--user".to_string(),
                    user_id.to_string(),
                    package_name.clone(),
                ],
                false,
                ProcessOperation::Predicate,
            )?;
            if package_result.returncode != 0 || !package_result.stderr.trim().is_empty() {
                return Err(AdbCommandError::Resolution(
                    "Android package identity for the selected user could not be verified"
                        .to_string(),
                ));
            }
            let Some(expected_uid) = parse_user_package_uid(&package_result.stdout, &package_name)?
            else {
                return Ok(false);
            };

            let process_result = device.run_android_shell_unchecked(
                vec![
                    "ps".to_string(),
                    "-A".to_string(),
                    "-o".to_string(),
                    "UID,PID,NAME".to_string(),
                ],
                false,
                ProcessOperation::Predicate,
            )?;
            if process_result.returncode != 0 || !process_result.stderr.trim().is_empty() {
                return Err(AdbCommandError::Resolution(
                    "Android process table for the selected user could not be verified".to_string(),
                ));
            }
            process_table_contains_package(&process_result.stdout, expected_uid, &package_name)
        })
    }

    #[cfg(any(
        test,
        feature = "android-copy-commit-helper",
        restricted_execution_copy_commit_helper
    ))]
    fn user_scoped_process_query_args(
        &self,
        package_name: &str,
        user_id: u32,
    ) -> (Vec<String>, Vec<String>) {
        let shell_args = |args: Vec<String>| {
            if self.restricted_execution {
                let command = build_shell_command_with_mode(&args, false, self.root_shell_mode);
                vec![
                    "shell".to_string(),
                    guard_restricted_shell_identity(&command),
                ]
            } else {
                let mut command = vec!["shell".to_string()];
                command.extend(args);
                command
            }
        };
        let package_query = vec![
            "pm".to_string(),
            "list".to_string(),
            "packages".to_string(),
            "-U".to_string(),
            "--user".to_string(),
            user_id.to_string(),
            package_name.to_string(),
        ];
        let process_query = vec![
            "ps".to_string(),
            "-A".to_string(),
            "-o".to_string(),
            "UID,PID,NAME".to_string(),
        ];
        (
            self.runner.full_args(&shell_args(package_query)),
            self.runner.full_args(&shell_args(process_query)),
        )
    }

    pub fn path_exists(&mut self, path: &str) -> Result<bool, String> {
        self.guarded(DeviceCommandEffect::ReadOnly, |device| {
            let result = device.run_shell_unchecked(
                vec!["test".to_string(), "-e".to_string(), path.to_string()],
                false,
                ProcessOperation::Predicate,
            )?;
            Ok(result.returncode == 0)
        })
    }

    pub fn path_is_dir(&mut self, path: &str) -> Result<bool, String> {
        self.guarded(DeviceCommandEffect::ReadOnly, |device| {
            let result = device.run_shell_unchecked(
                vec!["test".to_string(), "-d".to_string(), path.to_string()],
                false,
                ProcessOperation::Predicate,
            )?;
            Ok(result.returncode == 0)
        })
    }

    /// Checks existence for a reviewed Setup Location. Only a silent status 1 means absence.
    pub(crate) fn copy_commit_path_exists(&mut self, path: &str) -> Result<bool, AdbCommandError> {
        self.copy_commit_path_predicate("-e", path)
    }

    /// Checks a path for a symbolic link without following it.
    pub(crate) fn copy_commit_path_is_symlink(
        &mut self,
        path: &str,
    ) -> Result<bool, AdbCommandError> {
        self.copy_commit_path_predicate("-L", path)
    }

    fn copy_commit_path_predicate(
        &mut self,
        operator: &str,
        path: &str,
    ) -> Result<bool, AdbCommandError> {
        self.guarded_typed(DeviceCommandEffect::ReadOnly, |device| {
            let result = device.run_shell_unchecked(
                vec!["test".to_string(), operator.to_string(), path.to_string()],
                false,
                ProcessOperation::Predicate,
            )?;
            copy_commit_predicate_result(&result)
        })
    }

    /// Re-observes T04's parsed volume evidence and confirms access before a
    /// Setup Location can be inspected or mutated.
    pub(crate) fn copy_commit_verify_setup_location(
        &mut self,
        binding: &StorageTargetBinding,
    ) -> Result<(), AdbCommandError> {
        binding.validate().map_err(AdbCommandError::Resolution)?;
        let executable = self.runner.executable.clone();
        let serial = self.runner.serial.clone().ok_or_else(|| {
            AdbCommandError::Resolution(
                "Setup Location verification requires the reviewed device session".to_string(),
            )
        })?;

        self.guarded_typed(DeviceCommandEffect::ReadOnly, |device| {
            let observation = {
                let runner = StorageEvidenceCommandRunner {
                    runner: RefCell::new(&mut device.runner),
                };
                crate::device_storage::list_device_volumes_with_runner(
                    &executable,
                    &serial,
                    &runner,
                )
                .map_err(|_| {
                    AdbCommandError::Resolution(
                        "fresh T04 Setup Location volume evidence is unavailable".to_string(),
                    )
                })?
            };
            if observation.get("state").and_then(serde_json::Value::as_str) != Some("observed") {
                return Err(AdbCommandError::Resolution(
                    "fresh T04 Setup Location volume evidence is unavailable".to_string(),
                ));
            }
            let expected_kind = match binding.volume_kind {
                StorageTargetVolumeKind::InternalShared => "internalShared",
                StorageTargetVolumeKind::RemovableSd => "removableSd",
            };
            let current_volume = observation
                .get("volumes")
                .and_then(serde_json::Value::as_array)
                .and_then(|volumes| {
                    let mut matching = volumes.iter().filter(|volume| {
                        volume
                            .get("identityToken")
                            .and_then(serde_json::Value::as_str)
                            == Some(binding.volume_identity.as_str())
                    });
                    let volume = matching.next()?;
                    matching.next().is_none().then_some(volume)
                });
            let continuity_matches = current_volume.is_some_and(|volume| {
                volume
                    .get("continuityToken")
                    .and_then(serde_json::Value::as_str)
                    == Some(binding.volume_continuity.as_str())
                    && volume
                        .get("setupLocationKind")
                        .and_then(serde_json::Value::as_str)
                        == Some(expected_kind)
                    && volume.get("mountRoot").and_then(serde_json::Value::as_str)
                        == Some(binding.mount_root.as_str())
                    && volume.get("status").and_then(serde_json::Value::as_str) == Some("available")
                    && volume.get("mountState").and_then(serde_json::Value::as_str)
                        == Some("mountedRw")
            });
            if !continuity_matches {
                return Err(AdbCommandError::Resolution(
                    "Setup Location volume identity or continuity changed after review".to_string(),
                ));
            }

            // Existing path binding also checks that the T04-visible root
            // still resolves within its expected Android storage alias.
            device.copy_commit_path_binding(&binding.mount_root)?;
            let directory = device.run_shell_unchecked(
                vec![
                    "test".to_string(),
                    "-d".to_string(),
                    binding.mount_root.clone(),
                ],
                false,
                ProcessOperation::Predicate,
            )?;
            if !copy_commit_predicate_result(&directory)? {
                return Err(AdbCommandError::Resolution(
                    "Setup Location volume root is not accessible".to_string(),
                ));
            }
            let writable = device.run_shell_unchecked(
                vec![
                    "test".to_string(),
                    "-w".to_string(),
                    binding.mount_root.clone(),
                ],
                false,
                ProcessOperation::Predicate,
            )?;
            if !copy_commit_predicate_result(&writable)? {
                return Err(AdbCommandError::Resolution(
                    "Setup Location volume is not writable".to_string(),
                ));
            }
            Ok(())
        })
    }

    /// Inspects a selected directory through bounded `find` and `sha256sum`
    /// operations. Symbolic links and unsupported filesystem objects are
    /// rejected rather than followed into another destination boundary.
    pub(crate) fn copy_commit_tree_manifest(
        &mut self,
        root: &str,
    ) -> Result<Vec<CopyManifestEntry>, AdbCommandError> {
        let root_path = Path::new(root);
        if !root_path.is_absolute()
            || root_path.components().any(|component| {
                matches!(
                    component,
                    std::path::Component::CurDir
                        | std::path::Component::ParentDir
                        | std::path::Component::Prefix(_)
                )
            })
        {
            return Err(AdbCommandError::Resolution(
                "copy commit tree root must be absolute and traversal-free".to_string(),
            ));
        }
        let privileged = super::root_requirements::is_app_private_path(root);
        self.guarded_typed(DeviceCommandEffect::ReadOnly, |device| {
            if !privileged {
                copy_commit_require_shell_uid(device)?;
                copy_commit_verify_sdcard_alias_chain(device, root)?;
            }
            let directory = device.run_shell_with_privilege_unchecked(
                vec!["test".to_string(), "-d".to_string(), root.to_string()],
                false,
                privileged,
                ProcessOperation::Predicate,
            )?;
            if !copy_commit_predicate_result(&directory)? {
                return Err(AdbCommandError::CommandFailed {
                    args: directory.args,
                    returncode: directory.returncode,
                    stderr: "selected copy root is not a directory".to_string(),
                });
            }
            let symlink = device.run_shell_with_privilege_unchecked(
                vec!["test".to_string(), "-L".to_string(), root.to_string()],
                false,
                privileged,
                ProcessOperation::Predicate,
            )?;
            if copy_commit_predicate_result(&symlink)? {
                return Err(AdbCommandError::CommandFailed {
                    args: symlink.args,
                    returncode: symlink.returncode,
                    stderr: "selected copy root is a symbolic link".to_string(),
                });
            }

            let all = copy_commit_find_paths(
                device,
                root,
                &["find", root, "-mindepth", "1", "-print0"],
                privileged,
            )?;
            let directories = copy_commit_find_paths(
                device,
                root,
                &["find", root, "-mindepth", "1", "-type", "d", "-print0"],
                privileged,
            )?;
            let files = copy_commit_find_paths(
                device,
                root,
                &["find", root, "-mindepth", "1", "-type", "f", "-print0"],
                privileged,
            )?;
            let links = copy_commit_find_paths(
                device,
                root,
                &["find", root, "-mindepth", "1", "-type", "l", "-print0"],
                privileged,
            )?;
            if !links.is_empty() {
                return Err(AdbCommandError::CommandFailed {
                    args: vec!["find".to_string(), root.to_string()],
                    returncode: 1,
                    stderr: format!("selected copy tree contains symbolic links: {links:?}"),
                });
            }
            if all.len() != directories.len() + files.len() {
                return Err(AdbCommandError::CommandFailed {
                    args: vec!["find".to_string(), root.to_string()],
                    returncode: 1,
                    stderr: "selected copy tree contains an unsupported filesystem object"
                        .to_string(),
                });
            }

            let directory_paths = directories
                .iter()
                .map(|(full_path, _)| full_path.clone())
                .collect::<std::collections::HashSet<_>>();
            let file_paths = files
                .iter()
                .map(|(full_path, _)| full_path.clone())
                .collect::<std::collections::HashSet<_>>();
            let mut manifest = Vec::with_capacity(all.len());
            for (full_path, relative_path) in all {
                let entry_identity =
                    Some(copy_commit_stat_identity(device, &full_path, privileged)?);
                if directory_paths.contains(&full_path) {
                    manifest.push(CopyManifestEntry {
                        relative_path,
                        kind: CopyEntryKind::Directory,
                        sha256: None,
                        entry_identity,
                    });
                } else if file_paths.contains(&full_path) {
                    let digest = device.run_shell_with_privilege_unchecked(
                        vec!["sha256sum".to_string(), full_path.clone()],
                        true,
                        privileged,
                        ProcessOperation::Predicate,
                    )?;
                    let sha256 = digest
                        .stdout
                        .split_whitespace()
                        .next()
                        .filter(|value| {
                            value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
                        })
                        .ok_or_else(|| AdbCommandError::CommandFailed {
                            args: digest.args.clone(),
                            returncode: digest.returncode,
                            stderr: "sha256sum returned an invalid digest".to_string(),
                        })?
                        .to_ascii_lowercase();
                    manifest.push(CopyManifestEntry {
                        relative_path,
                        kind: CopyEntryKind::File,
                        sha256: Some(sha256),
                        entry_identity,
                    });
                } else {
                    return Err(AdbCommandError::CommandFailed {
                        args: vec!["find".to_string(), root.to_string()],
                        returncode: 1,
                        stderr: "copy tree entry type changed during inspection".to_string(),
                    });
                }
            }
            manifest.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
            Ok(manifest)
        })
    }

    /// Captures the canonical pathname and device/inode identities of a
    /// selected directory and its parent for mutation-time revalidation.
    pub(crate) fn copy_commit_path_binding(
        &mut self,
        path: &str,
    ) -> Result<String, AdbCommandError> {
        super::copy_commit::validate_android_destination(path).map_err(|_| {
            AdbCommandError::Resolution(
                "copy commit destination must be an absolute Android path without traversal"
                    .to_string(),
            )
        })?;
        let parent = path
            .rsplit_once('/')
            .map(|(parent, _)| parent)
            .filter(|parent| !parent.is_empty() && *parent != "/")
            .ok_or_else(|| {
                AdbCommandError::Resolution(
                    "copy commit destination has no bindable parent".to_string(),
                )
            })?;
        let parent = parent.to_string();
        let privileged = super::root_requirements::is_app_private_path(path);
        self.guarded_typed(DeviceCommandEffect::ReadOnly, |device| {
            if !privileged {
                copy_commit_require_shell_uid(device)?;
                copy_commit_verify_sdcard_alias_chain(device, path)?;
            }
            let canonical = device.run_shell_with_privilege_unchecked(
                vec!["readlink".to_string(), "-f".to_string(), path.to_string()],
                true,
                privileged,
                ProcessOperation::Predicate,
            )?;
            let canonical_path = canonical.stdout.trim();
            let expected_canonical = if privileged {
                path.to_string()
            } else {
                copy_commit_expected_canonical_path(path)
            };
            if canonical_path != expected_canonical {
                return Err(AdbCommandError::CommandFailed {
                    args: canonical.args,
                    returncode: 1,
                    stderr: format!(
                        "selected path resolves to {canonical_path:?}, not expected canonical path {expected_canonical:?}"
                    ),
                });
            }
            let parent_identity = copy_commit_stat_identity(device, &parent, privileged)?;
            let selected_identity = copy_commit_stat_identity(device, path, privileged)?;
        serde_json::to_string(&super::CopyCommitPathBinding {
            canonical_path: canonical_path.to_string(),
            parent_identity,
            selected_identity,
        })
        .map_err(|_| AdbCommandError::Resolution("copy commit path identity could not be captured".to_string()))
        })
    }

    /// Creates a single directory without accepting an existing path.
    pub(crate) fn copy_commit_create_directory(
        &mut self,
        path: &str,
    ) -> Result<(), AdbCommandError> {
        self.guarded_typed(DeviceCommandEffect::Mutating, |device| {
            device
                .run_shell_unchecked(
                    vec!["mkdir".to_string(), path.to_string()],
                    true,
                    ProcessOperation::ShellMutation,
                )
                .map(|_| ())
        })
    }

    /// Removes exactly one empty directory; it never recurses.
    pub(crate) fn copy_commit_remove_empty_directory(
        &mut self,
        path: &str,
    ) -> Result<(), AdbCommandError> {
        self.guarded_typed(DeviceCommandEffect::Mutating, |device| {
            device
                .run_shell_unchecked(
                    vec!["rmdir".to_string(), path.to_string()],
                    true,
                    ProcessOperation::ShellMutation,
                )
                .map(|_| ())
        })
    }

    /// Installs the ABI-matched one-shot helper beside the reviewed staging
    /// tree. The helper is used only for manifest-derived selected-root edits.
    pub(crate) fn copy_commit_prepare_mutation_helper(
        &mut self,
        stage_root: &str,
        helper_path: &str,
    ) -> Result<(), AdbCommandError> {
        #[cfg(not(any(
            feature = "android-copy-commit-helper",
            restricted_execution_copy_commit_helper
        )))]
        {
            let _ = (stage_root, helper_path);
            Err(AdbCommandError::Resolution(
                "selected-root no-follow mutation is unavailable because this build lacks the `android-copy-commit-helper` feature"
                    .to_string(),
            ))
        }

        #[cfg(any(
            feature = "android-copy-commit-helper",
            restricted_execution_copy_commit_helper
        ))]
        {
            if helper_path != format!("{stage_root}-helper") {
                return Err(AdbCommandError::Resolution(
                    "selected-root helper path is outside its reviewed staging identity"
                        .to_string(),
                ));
            }
            self.guarded_typed(DeviceCommandEffect::Mutating, |device| {
                let abi = device.run_shell_unchecked(
                    vec!["getprop".to_string(), "ro.product.cpu.abi".to_string()],
                    true,
                    ProcessOperation::Predicate,
                )?;
            match abi.stdout.trim() {
                "arm64-v8a" | "x86_64" => {}
                other => {
                    return Err(AdbCommandError::Resolution(format!(
                        "selected-root helper does not include an Android binary for device ABI {other:?} (supported: arm64-v8a, x86_64)"
                    )));
                }
            }
            let staged_helper = stage_android_copy_commit_helper(abi.stdout.trim())?;
            let local_helper = staged_helper.path().to_string_lossy().into_owned();
            device.push_file_unchecked(Path::new(&local_helper), helper_path, false)?;
                device.run_shell_unchecked(
                    vec![
                        "chmod".to_string(),
                        "700".to_string(),
                        helper_path.to_string(),
                    ],
                    true,
                    ProcessOperation::ShellMutation,
                )?;
                Ok(())
            })
        }
    }

    pub(crate) fn copy_commit_read_retroarch_config(
        &mut self,
        parent: &str,
        parent_binding: &str,
    ) -> Result<Vec<u8>, AdbCommandError> {
        if !is_app_private_path(parent) {
            return Err(AdbCommandError::Resolution(
                "RetroArch configuration read requires the reviewed app-private parent.".into(),
            ));
        }
        if self.copy_commit_path_binding(parent)? != parent_binding
            || self.copy_commit_path_is_symlink(parent)?
        {
            return Err(AdbCommandError::Resolution(
                "RetroArch configuration parent changed before no-follow readback.".into(),
            ));
        }

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let stage_root = format!(
            "/data/local/tmp/.emuchef-config-read-{}-{unique}",
            std::process::id()
        );
        let helper_path = format!("{stage_root}-helper");
        self.copy_commit_prepare_mutation_helper(&stage_root, &helper_path)?;

        let read_result = (|| {
            let (canonical_path, selected_identity) =
                Self::copy_commit_helper_binding_arguments(parent_binding)?;
            let helper_arguments = vec![
                helper_path.clone(),
                parent.to_string(),
                canonical_path,
                selected_identity,
                stage_root.clone(),
                "read-file".to_string(),
                "retroarch.cfg".to_string(),
                "regular".to_string(),
            ];
            let result = self.guarded_typed(DeviceCommandEffect::ReadOnly, |device| {
                device.run_shell_with_privilege_unchecked(
                    helper_arguments,
                    false,
                    true,
                    ProcessOperation::ShellMutation,
                )
            })?;
            if result.returncode != 0 {
                return Err(AdbCommandError::Resolution(format!(
                    "no-follow RetroArch configuration read failed: {}",
                    result.stderr.trim()
                )));
            }

            let mut lines = result.stdout.lines();
            let header = lines.next().unwrap_or_default().trim_end();
            let encoded = lines.next().unwrap_or_default().trim_end();
            if lines.any(|line| !line.trim().is_empty()) {
                return Err(AdbCommandError::Resolution(
                    "no-follow configuration read returned unexpected trailing output.".into(),
                ));
            }
            let mut fields = header.split_whitespace();
            if fields.next() != Some("READ") {
                return Err(AdbCommandError::Resolution(
                    "no-follow configuration read omitted its result marker.".into(),
                ));
            }
            let expected_length = fields
                .next()
                .and_then(|value| value.parse::<usize>().ok())
                .ok_or_else(|| {
                    AdbCommandError::Resolution(
                        "no-follow configuration read returned an invalid length.".into(),
                    )
                })?;
            let expected_sha256 = fields
                .next()
                .filter(|value| {
                    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
                .ok_or_else(|| {
                    AdbCommandError::Resolution(
                        "no-follow configuration read returned an invalid digest.".into(),
                    )
                })?;
            if fields.next().is_some() {
                return Err(AdbCommandError::Resolution(
                    "no-follow configuration read returned an invalid header.".into(),
                ));
            }
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .map_err(|_| {
                    AdbCommandError::Resolution(
                        "no-follow configuration read returned invalid base64.".into(),
                    )
                })?;
            if bytes.len() != expected_length
                || crate::runtime_configuration::sha256_hex(&bytes) != expected_sha256
            {
                return Err(AdbCommandError::Resolution(
                    "no-follow configuration read failed its length or digest check.".into(),
                ));
            }
            Ok(bytes)
        })();

        let cleanup_result = self.copy_commit_cleanup_mutation_helper(&helper_path);
        cleanup_result?;
        let bytes = read_result?;
        if self.copy_commit_path_binding(parent)? != parent_binding {
            return Err(AdbCommandError::Resolution(
                "RetroArch configuration parent changed during no-follow readback.".into(),
            ));
        }
        Ok(bytes)
    }

    /// Applies one reviewed manifest entry from a descriptor-anchored
    /// selected-root directory using the one-shot helper.
    pub(crate) fn copy_commit_apply_selected_root_mutation(
        &mut self,
        selected_root: &str,
        destination_binding: &str,
        stage_root: &str,
        helper_path: &str,
        expected_entry: &str,
        mutation: &CopyCommitMutation,
    ) -> Result<(), AdbCommandError> {
        #[cfg(not(any(
            feature = "android-copy-commit-helper",
            restricted_execution_copy_commit_helper
        )))]
        {
            let _ = (
                selected_root,
                destination_binding,
                stage_root,
                helper_path,
                expected_entry,
                mutation,
            );
            Err(AdbCommandError::Resolution(
                "selected-root no-follow mutation is unavailable because this build lacks the `android-copy-commit-helper` feature"
                    .to_string(),
            ))
        }

        #[cfg(any(
            feature = "android-copy-commit-helper",
            restricted_execution_copy_commit_helper
        ))]
        {
            let privileged = super::root_requirements::is_app_private_path(selected_root);
            if !privileged && self.copy_commit_path_binding(selected_root)? != destination_binding {
                return Err(AdbCommandError::Resolution(
                    "shared-storage destination identity changed immediately before mutation"
                        .to_string(),
                ));
            }
            let (canonical_path, selected_identity) =
                Self::copy_commit_helper_binding_arguments(destination_binding)?;
            let (action, relative_path, expected_source_sha256) = match mutation {
                CopyCommitMutation::EnsureDirectory { relative_path } => {
                    ("ensure-dir", relative_path, None)
                }
                CopyCommitMutation::RemoveFile { relative_path } => {
                    ("remove-file", relative_path, None)
                }
                CopyCommitMutation::RemoveDirectory { relative_path } => {
                    ("remove-dir", relative_path, None)
                }
                CopyCommitMutation::PublishFile {
                    relative_path,
                    expected_source_sha256,
                } => (
                    "publish",
                    relative_path,
                    Some(expected_source_sha256.as_str()),
                ),
            };
            let mut helper_arguments = vec![
                helper_path.to_string(),
                selected_root.to_string(),
                canonical_path,
                selected_identity,
                stage_root.to_string(),
                action.to_string(),
                relative_path.to_string(),
                expected_entry.to_string(),
            ];
            if let Some(expected_source_sha256) = expected_source_sha256 {
                helper_arguments.push(expected_source_sha256.to_string());
            }
            self.guarded_typed(DeviceCommandEffect::Mutating, |device| {
                device
                    .run_shell_with_privilege_unchecked(
                        helper_arguments,
                        true,
                        privileged,
                        ProcessOperation::ShellMutation,
                    )
                    .map(|_| ())
            })
        }
    }

    /// Create the final selected-root file with O_EXCL and return the helper's
    /// exact readback outcome. The helper never removes a file after opening it.
    #[cfg(any(
        feature = "android-copy-commit-helper",
        restricted_execution_copy_commit_helper
    ))]
    fn copy_commit_create_file_outcome_for_return_code(
        returncode: i32,
    ) -> Option<super::CopyCommitConfigurationWriteOutcome> {
        match returncode {
            10 => Some(super::CopyCommitConfigurationWriteOutcome::TargetAlreadyExists),
            11 => Some(super::CopyCommitConfigurationWriteOutcome::SourceHashMismatch),
            12 => Some(super::CopyCommitConfigurationWriteOutcome::PartialWriteUnverified),
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn copy_commit_create_file_exclusive(
        &mut self,
        selected_root: &str,
        destination_binding: &str,
        stage_root: &str,
        helper_path: &str,
        relative_path: &str,
        _package_name: &str,
        _user_id: u32,
        expected_absence: &str,
        expected_source_sha256: &str,
        expected_source_length: u64,
        operation_id: &str,
        before_helper_dispatch: &mut dyn FnMut() -> Result<(), String>,
        after_remote_quiescent: &mut dyn FnMut(
            super::CopyCommitRemoteOutcome,
        ) -> Result<(), String>,
    ) -> Result<super::CopyCommitConfigurationWriteOutcome, AdbCommandError> {
        if relative_path != "retroarch.cfg"
            || expected_absence != "absent"
            || operation_id.is_empty()
            || !operation_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(AdbCommandError::Resolution(
                "exclusive file creation requires the reviewed RetroArch config basename and absence precondition"
                    .to_string(),
            ));
        }
        #[cfg(not(any(
            feature = "android-copy-commit-helper",
            restricted_execution_copy_commit_helper
        )))]
        {
            let _ = (
                selected_root,
                destination_binding,
                stage_root,
                helper_path,
                expected_source_sha256,
                expected_source_length,
                before_helper_dispatch,
                after_remote_quiescent,
            );
            Err(AdbCommandError::Resolution(
                "exclusive file creation unavailable because the build lacks the Android helper feature"
                    .to_string(),
            ))
        }
        #[cfg(any(
            feature = "android-copy-commit-helper",
            restricted_execution_copy_commit_helper
        ))]
        {
            let privileged = is_app_private_path(selected_root);
            if !privileged && self.copy_commit_path_binding(selected_root)? != destination_binding {
                return Err(AdbCommandError::Resolution(
                    "exclusive file creation selected-root identity changed before mutation"
                        .to_string(),
                ));
            }
            let (canonical_path, selected_identity) =
                Self::copy_commit_helper_binding_arguments(destination_binding)?;
            let helper_arguments = vec![
                helper_path.to_string(),
                selected_root.to_string(),
                canonical_path,
                selected_identity,
                stage_root.to_string(),
                "create-file".to_string(),
                relative_path.to_string(),
                expected_absence.to_string(),
                expected_source_sha256.to_string(),
                operation_id.to_string(),
            ];
            let expected_ready = format!("READY {operation_id}\n");
            let commit_frame = format!("COMMIT {operation_id}\n");
            self.revalidate_root_authority_unchecked()?;
            match self.app_process_running_for_user(_package_name, _user_id) {
                Ok(false) => {}
                Ok(true) => return Ok(super::CopyCommitConfigurationWriteOutcome::AppStillRunning),
                Err(_) => {
                    return Ok(super::CopyCommitConfigurationWriteOutcome::AppStateUnverified)
                }
            }
            before_helper_dispatch().map_err(AdbCommandError::Resolution)?;
            let (package_query_args, process_query_args) =
                self.user_scoped_process_query_args(_package_name, _user_id);
            let package_name = _package_name.to_string();
            let commit_block = std::cell::Cell::new(None);
            let mut allow_commit = |executor: &mut dyn AdbCommandExecutor| {
                match require_app_stopped_for_user_before_commit(
                    executor,
                    &package_query_args,
                    &process_query_args,
                    &package_name,
                ) {
                    Ok(()) => Ok(()),
                    Err(reason) => {
                        commit_block.set(Some(reason));
                        Err(reason.message().to_string())
                    }
                }
            };
            let result = self.guarded_typed(DeviceCommandEffect::Mutating, |device| {
                device.run_shell_with_privilege_ready_commit_unchecked(
                    helper_arguments,
                    privileged,
                    ProcessOperation::ShellMutation,
                    expected_ready.as_bytes(),
                    commit_frame.as_bytes(),
                    &mut allow_commit,
                )
            });
            let read_status = || {
                self.copy_commit_read_operation_status(
                    selected_root,
                    destination_binding,
                    stage_root,
                    helper_path,
                    operation_id,
                    "create",
                    expected_source_sha256,
                    expected_source_length,
                    "absent",
                    0,
                )
            };
            Self::finish_configuration_write(
                result, commit_block.get(), read_status, &expected_ready,
                &format!("{expected_ready}CREATED {expected_source_length} {expected_source_sha256} write=complete flush=complete\n"),
                super::CopyCommitConfigurationWriteOutcome::CreatedVerified {
                    sha256: expected_source_sha256.to_string(), byte_length: expected_source_length,
                },
                after_remote_quiescent,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn copy_commit_replace_retroarch_config(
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
        after_remote_quiescent: &mut dyn FnMut(
            super::CopyCommitRemoteOutcome,
        ) -> Result<(), String>,
    ) -> Result<super::CopyCommitConfigurationWriteOutcome, AdbCommandError> {
        if relative_path != "retroarch.cfg"
            || operation_id.is_empty()
            || !operation_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(AdbCommandError::Resolution(
                "RetroArch replacement requires the reviewed basename and operation identity"
                    .to_string(),
            ));
        }

        #[cfg(not(any(
            feature = "android-copy-commit-helper",
            restricted_execution_copy_commit_helper
        )))]
        {
            let _ = (
                selected_root,
                destination_binding,
                stage_root,
                helper_path,
                package_name,
                user_id,
                expected_original_sha256,
                expected_original_length,
                expected_source_sha256,
                expected_source_length,
                before_helper_dispatch,
                after_remote_quiescent,
            );
            Err(AdbCommandError::Resolution(
                "selected-root replacement is unavailable because this build lacks the `android-copy-commit-helper` feature"
                    .to_string(),
            ))
        }

        #[cfg(any(
            feature = "android-copy-commit-helper",
            restricted_execution_copy_commit_helper
        ))]
        {
            let privileged = is_app_private_path(selected_root);
            if !privileged && self.copy_commit_path_binding(selected_root)? != destination_binding {
                return Err(AdbCommandError::Resolution(
                    "RetroArch configuration target identity changed immediately before replacement"
                        .to_string(),
                ));
            }
            let (canonical_path, selected_identity) =
                Self::copy_commit_helper_binding_arguments(destination_binding)?;
            let helper_arguments = vec![
                helper_path.to_string(),
                selected_root.to_string(),
                canonical_path,
                selected_identity,
                stage_root.to_string(),
                "replace-file".to_string(),
                relative_path.to_string(),
                expected_original_sha256.to_string(),
                expected_original_length.to_string(),
                expected_source_sha256.to_string(),
                operation_id.to_string(),
            ];
            let expected_ready = format!("READY {operation_id}\n");
            let commit_frame = format!("COMMIT {operation_id}\n");
            self.revalidate_root_authority_unchecked()?;
            match self.app_process_running_for_user(package_name, user_id) {
                Ok(false) => {}
                Ok(true) => return Ok(super::CopyCommitConfigurationWriteOutcome::AppStillRunning),
                Err(_) => {
                    return Ok(super::CopyCommitConfigurationWriteOutcome::AppStateUnverified)
                }
            }
            before_helper_dispatch().map_err(AdbCommandError::Resolution)?;
            let (package_query_args, process_query_args) =
                self.user_scoped_process_query_args(package_name, user_id);
            let package_name = package_name.to_string();
            let commit_block = std::cell::Cell::new(None);
            let mut allow_commit = |executor: &mut dyn AdbCommandExecutor| {
                match require_app_stopped_for_user_before_commit(
                    executor,
                    &package_query_args,
                    &process_query_args,
                    &package_name,
                ) {
                    Ok(()) => Ok(()),
                    Err(reason) => {
                        commit_block.set(Some(reason));
                        Err(reason.message().to_string())
                    }
                }
            };
            let result = self.guarded_typed(DeviceCommandEffect::Mutating, |device| {
                device.run_shell_with_privilege_ready_commit_unchecked(
                    helper_arguments,
                    privileged,
                    ProcessOperation::ShellMutation,
                    expected_ready.as_bytes(),
                    commit_frame.as_bytes(),
                    &mut allow_commit,
                )
            });
            let read_status = || {
                self.copy_commit_read_operation_status(
                    selected_root,
                    destination_binding,
                    stage_root,
                    helper_path,
                    operation_id,
                    "replace",
                    expected_source_sha256,
                    expected_source_length,
                    expected_original_sha256,
                    expected_original_length,
                )
            };
            Self::finish_configuration_write(
                result, commit_block.get(), read_status, &expected_ready,
                &format!("{expected_ready}REPLACED {expected_source_length} {expected_source_sha256} write=complete flush=complete\n"),
                super::CopyCommitConfigurationWriteOutcome::ReplacedVerified {
                    sha256: expected_source_sha256.to_string(), byte_length: expected_source_length,
                },
                after_remote_quiescent,
            )
        }
    }

    /// Check both sources of evidence before recording a terminal fence.
    /// The owned process retains the READY frame in its captured output.
    #[cfg(any(
        feature = "android-copy-commit-helper",
        restricted_execution_copy_commit_helper
    ))]
    fn finish_configuration_write(
        result: Result<AdbCommandResult, AdbCommandError>,
        commit_block: Option<AppCommitBlockReason>,
        mut read_status: impl FnMut() -> Result<VerifiedOperationStatus, AdbCommandError>,
        expected_ready: &str,
        expected_output: &str,
        verified: super::CopyCommitConfigurationWriteOutcome,
        after_remote_quiescent: &mut dyn FnMut(
            super::CopyCommitRemoteOutcome,
        ) -> Result<(), String>,
    ) -> Result<super::CopyCommitConfigurationWriteOutcome, AdbCommandError> {
        use super::{CopyCommitConfigurationWriteOutcome, CopyCommitRemoteOutcome};
        if confirmed_configuration_abort(&result, commit_block, &mut read_status) {
            after_remote_quiescent(CopyCommitRemoteOutcome::AbortedBeforeWrite)
                .map_err(AdbCommandError::Resolution)?;
            if let Some(reason) = commit_block {
                return Ok(reason.outcome());
            }
            // A pre-READY abort proves no write, but does not identify the cause.
        }
        let result = result?;
        let (remote, outcome) = match read_status()? {
            VerifiedOperationStatus::Complete
                if result.returncode == 0 && result.stdout == expected_output =>
            {
                (CopyCommitRemoteOutcome::VerifiedWrite, Ok(verified))
            }
            VerifiedOperationStatus::Aborted
                if result.stdout == expected_ready
                    && (result.returncode == 1
                        || (result.returncode == 10
                            && matches!(
                                verified,
                                CopyCommitConfigurationWriteOutcome::CreatedVerified { .. }
                            ))) =>
            {
                (
                    CopyCommitRemoteOutcome::AbortedBeforeWrite,
                    Self::copy_commit_create_file_outcome_for_return_code(result.returncode)
                        .ok_or_else(|| command_failed(&result)),
                )
            }
            VerifiedOperationStatus::PartialWriteTerminal
                if result.returncode != 0 && result.stdout == expected_ready =>
            {
                (
                    CopyCommitRemoteOutcome::PartialWriteTerminal,
                    Ok(CopyCommitConfigurationWriteOutcome::PartialWriteTerminal),
                )
            }
            _ if result.returncode != 0 => return Err(command_failed(&result)),
            _ => {
                return Err(AdbCommandError::Resolution(
                    "configuration helper output conflicts with the reviewed operation status"
                        .to_string(),
                ))
            }
        };
        after_remote_quiescent(remote).map_err(AdbCommandError::Resolution)?;
        outcome
    }

    #[cfg(any(
        feature = "android-copy-commit-helper",
        restricted_execution_copy_commit_helper
    ))]
    #[allow(clippy::too_many_arguments)]
    fn copy_commit_read_operation_status(
        &mut self,
        selected_root: &str,
        destination_binding: &str,
        stage_root: &str,
        helper_path: &str,
        operation_id: &str,
        action: &str,
        expected_source_sha256: &str,
        expected_source_length: u64,
        expected_original_sha256: &str,
        expected_original_length: u64,
    ) -> Result<VerifiedOperationStatus, AdbCommandError> {
        let privileged = is_app_private_path(selected_root);
        if !privileged && self.copy_commit_path_binding(selected_root)? != destination_binding {
            return Err(AdbCommandError::Resolution(
                "selected-root identity changed before remote operation reconciliation".to_string(),
            ));
        }
        let (canonical_path, selected_identity) =
            Self::copy_commit_helper_binding_arguments(destination_binding)?;
        let helper_arguments = vec![
            helper_path.to_string(),
            selected_root.to_string(),
            canonical_path,
            selected_identity,
            stage_root.to_string(),
            "operation-status".to_string(),
            operation_id.to_string(),
            "v1".to_string(),
        ];
        let result = self.guarded_typed(DeviceCommandEffect::ReadOnly, |device| {
            device.run_shell_with_privilege_no_pty_unchecked(helper_arguments, privileged)
        })?;
        if result.returncode != 0 {
            return Err(AdbCommandError::CommandFailed {
                args: result.args,
                returncode: result.returncode,
                stderr: result.stderr,
            });
        }
        verify_copy_commit_operation_status(
            &result.stdout,
            operation_id,
            action,
            expected_source_sha256,
            expected_source_length,
            expected_original_sha256,
            expected_original_length,
        )
    }

    /// Extracts the canonical path and selected identity for separate helper arguments.
    fn copy_commit_helper_binding_arguments(
        binding: &str,
    ) -> Result<(String, String), AdbCommandError> {
        let binding =
            serde_json::from_str::<super::CopyCommitPathBinding>(binding).map_err(|_| {
                AdbCommandError::Resolution(
                    "selected-root helper requires structured path identity".to_string(),
                )
            })?;
        if binding.parent_identity.is_empty() || binding.selected_identity.is_empty() {
            return Err(AdbCommandError::Resolution(
                "selected-root helper requires complete path identity".to_string(),
            ));
        }
        Ok((binding.canonical_path, binding.selected_identity))
    }

    /// Removes the temporary helper executable after the selected-root operation completes.
    pub(crate) fn copy_commit_cleanup_mutation_helper(
        &mut self,
        helper_path: &str,
    ) -> Result<(), AdbCommandError> {
        self.guarded_typed(DeviceCommandEffect::Mutating, |device| {
            device
                .run_shell_unchecked(
                    vec!["rm".to_string(), "-f".to_string(), helper_path.to_string()],
                    true,
                    ProcessOperation::ShellMutation,
                )
                .map(|_| ())
        })
    }

    pub(crate) fn apply_permission_operation(
        &mut self,
        operation: PermissionOperation,
    ) -> Result<(), String> {
        let privileged = operation.is_elevated();
        let args = operation.adb_shell_arguments();
        self.guarded(DeviceCommandEffect::Mutating, |device| {
            device
                .run_shell_with_privilege_unchecked(
                    args,
                    true,
                    privileged,
                    ProcessOperation::ShellMutation,
                )
                .map(|_| ())
        })
    }

    pub fn launch_app(&mut self, package_name: &str, activity: Option<&str>) -> Result<(), String> {
        let package_name = package_name.to_string();
        let activity = activity.map(ToString::to_string);
        self.guarded(DeviceCommandEffect::Mutating, |device| {
            device.launch_app_unchecked(&package_name, activity.as_deref())
        })
    }

    fn launch_app_unchecked(
        &mut self,
        package_name: &str,
        activity: Option<&str>,
    ) -> Result<(), AdbCommandError> {
        if let Some(activity) = activity.filter(|value| !value.is_empty()) {
            let result = self.run_android_shell_unchecked(
                vec![
                    "am".to_string(),
                    "start".to_string(),
                    "-n".to_string(),
                    format!("{package_name}/{activity}"),
                ],
                true,
                ProcessOperation::Launch,
            );
            return result.map(|_| ());
        }

        if let Some(resolved_activity) = self.resolve_launcher_activity_unchecked(package_name)? {
            let result = self.run_android_shell_unchecked(
                vec![
                    "am".to_string(),
                    "start".to_string(),
                    "-n".to_string(),
                    resolved_activity,
                ],
                true,
                ProcessOperation::Launch,
            );
            return result.map(|_| ());
        }

        let result = self.run_android_shell_unchecked(
            vec![
                "monkey".to_string(),
                "-p".to_string(),
                package_name.to_string(),
                "-c".to_string(),
                "android.intent.category.LAUNCHER".to_string(),
                "1".to_string(),
            ],
            true,
            ProcessOperation::Launch,
        );
        result.map(|_| ())
    }

    pub fn force_stop_app(&mut self, package_name: &str) -> Result<(), String> {
        let package_name = package_name.to_string();
        self.guarded(DeviceCommandEffect::Mutating, |device| {
            device
                .run_android_shell_unchecked(
                    vec!["am".to_string(), "force-stop".to_string(), package_name],
                    true,
                    ProcessOperation::ForceStop,
                )
                .map(|_| ())
        })
    }

    /// Stop one package for the reviewed Android user through an argv-based
    /// Activity Manager request.
    pub fn force_stop_app_for_user(
        &mut self,
        package_name: &str,
        user_id: u32,
    ) -> Result<(), String> {
        let package_name = package_name.to_string();
        self.guarded(DeviceCommandEffect::Mutating, |device| {
            device
                .run_android_shell_unchecked(
                    vec![
                        "am".to_string(),
                        "force-stop".to_string(),
                        "--user".to_string(),
                        user_id.to_string(),
                        package_name,
                    ],
                    true,
                    ProcessOperation::ForceStop,
                )
                .map(|_| ())
        })
    }

    fn resolve_launcher_activity_unchecked(
        &mut self,
        package_name: &str,
    ) -> Result<Option<String>, AdbCommandError> {
        for command in [
            vec![
                "cmd".to_string(),
                "package".to_string(),
                "resolve-activity".to_string(),
                "--brief".to_string(),
                package_name.to_string(),
            ],
            vec![
                "pm".to_string(),
                "resolve-activity".to_string(),
                "--brief".to_string(),
                package_name.to_string(),
            ],
        ] {
            let result = self.run_android_shell_unchecked(command, false, ProcessOperation::Launch);
            let result = result?;
            if result.returncode != 0 {
                continue;
            }
            if let Some(component) = parse_resolved_launcher_component(&result.stdout) {
                return Ok(Some(component));
            }
        }
        Ok(None)
    }

    fn run_android_shell_unchecked(
        &mut self,
        args: Vec<String>,
        check: bool,
        operation: ProcessOperation,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        if self.restricted_execution {
            return self.run_shell_unchecked(args, check, operation);
        }
        let mut command = vec!["shell".to_string()];
        command.extend(args);
        self.runner.run(command, check, operation)
    }

    fn run_shell_unchecked(
        &mut self,
        args: Vec<String>,
        check: bool,
        operation: ProcessOperation,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        let privileged = args
            .last()
            .map(|path| is_app_private_path(path))
            .unwrap_or(false);
        self.run_shell_with_privilege_unchecked(args, check, privileged, operation)
    }

    fn run_shell_with_privilege_unchecked(
        &mut self,
        args: Vec<String>,
        check: bool,
        privileged: bool,
        operation: ProcessOperation,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        if self.restricted_execution
            && (privileged
                || args
                    .iter()
                    .any(|argument| contains_app_private_device_path(argument))
                || contains_root_escalation_command(&args))
        {
            return Err(AdbCommandError::RestrictedExecutionPrivilegedEffectDenied);
        }
        if privileged {
            self.revalidate_root_authority_unchecked()?;
        }
        let command = build_shell_command_with_mode(&args, privileged, self.root_shell_mode);
        let command = if self.restricted_execution {
            guard_restricted_shell_identity(&command)
        } else {
            command
        };
        let result = self
            .runner
            .run(vec!["shell".to_string(), command], false, operation)?;
        if self.restricted_execution
            && result.returncode == 125
            && result.stderr.contains(RESTRICTED_IDENTITY_FAILURE_MARKER)
        {
            return Err(AdbCommandError::RestrictedExecutionIdentityUnverified {
                phase: IdentityCheckPhase::PreOperation,
            });
        }
        if check && result.returncode != 0 {
            return Err(command_failed(&result));
        }
        Ok(result)
    }

    #[cfg(any(
        test,
        feature = "android-copy-commit-helper",
        restricted_execution_copy_commit_helper
    ))]
    fn run_shell_with_privilege_ready_commit_unchecked(
        &mut self,
        args: Vec<String>,
        privileged: bool,
        operation: ProcessOperation,
        expected_ready: &[u8],
        commit_frame: &[u8],
        before_commit: &mut dyn FnMut(&mut dyn AdbCommandExecutor) -> Result<(), String>,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        if self.restricted_execution
            && (privileged
                || args
                    .iter()
                    .any(|argument| contains_app_private_device_path(argument))
                || contains_root_escalation_command(&args))
        {
            return Err(AdbCommandError::RestrictedExecutionPrivilegedEffectDenied);
        }
        if privileged {
            self.revalidate_root_authority_unchecked()?;
        }
        let command = build_shell_command_with_mode(&args, privileged, self.root_shell_mode);
        let command = if self.restricted_execution {
            guard_restricted_shell_identity(&command)
        } else {
            command
        };
        let result = self.runner.run_with_ready_commit(
            vec!["shell".to_string(), "-T".to_string(), command],
            false,
            operation,
            expected_ready,
            commit_frame,
            before_commit,
        )?;
        if self.restricted_execution
            && result.returncode == 125
            && result.stderr.contains(RESTRICTED_IDENTITY_FAILURE_MARKER)
        {
            return Err(AdbCommandError::RestrictedExecutionIdentityUnverified {
                phase: IdentityCheckPhase::PreOperation,
            });
        }
        Ok(result)
    }

    #[cfg(any(
        feature = "android-copy-commit-helper",
        restricted_execution_copy_commit_helper
    ))]
    fn run_shell_with_privilege_no_pty_unchecked(
        &mut self,
        args: Vec<String>,
        privileged: bool,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        if self.restricted_execution
            && (privileged
                || args
                    .iter()
                    .any(|argument| contains_app_private_device_path(argument))
                || contains_root_escalation_command(&args))
        {
            return Err(AdbCommandError::RestrictedExecutionPrivilegedEffectDenied);
        }
        if privileged {
            self.revalidate_root_authority_unchecked()?;
        }
        let command = build_shell_command_with_mode(&args, privileged, self.root_shell_mode);
        let command = if self.restricted_execution {
            guard_restricted_shell_identity(&command)
        } else {
            command
        };
        self.runner.run(
            vec!["shell".to_string(), "-T".to_string(), command],
            false,
            ProcessOperation::Predicate,
        )
    }

    fn revalidate_root_authority_unchecked(&mut self) -> Result<(), AdbCommandError> {
        if self.restricted_execution {
            return Err(AdbCommandError::RestrictedExecutionPrivilegedEffectDenied);
        }
        if !self.root_authority.is_authorized() {
            return Err(AdbCommandError::RootAuthorityUnverified);
        }
        let Some(serial) = self.runner.serial.clone() else {
            return Err(AdbCommandError::RootAuthorityUnverified);
        };
        let outcome = probe_root_typed_with_mode(
            &mut self.runner.executor,
            &self.runner.executable,
            &serial,
            self.root_shell_mode,
        )?;
        match root_authority::classify_probe(outcome) {
            Ok(()) => Ok(()),
            Err(error @ AdbCommandError::RootAuthorityRevoked)
            | Err(error @ AdbCommandError::RootAuthorityUnverified) => {
                self.identity
                    .check(&mut self.runner, IdentityCheckPhase::PreOperation)?;
                Err(error)
            }
            Err(error) => Err(error),
        }
    }
}

fn is_valid_android_package_name(package_name: &str) -> bool {
    let mut segments = package_name.split('.');
    let first = segments.next();
    first.is_some_and(|segment| {
        segment
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
            && segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    }) && segments.all(|segment| {
        segment
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
            && segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    }) && package_name.contains('.')
}

fn parse_user_package_uid(
    output: &str,
    expected_package: &str,
) -> Result<Option<u32>, AdbCommandError> {
    let mut entries = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let Some(entry) = entries.next() else {
        return Ok(None);
    };
    if entries.next().is_some() {
        return Err(AdbCommandError::Resolution(
            "Android package query returned an ambiguous result".to_string(),
        ));
    }
    let mut fields = entry.split_whitespace();
    let package = fields
        .next()
        .and_then(|field| field.strip_prefix("package:"));
    let uid = fields
        .next()
        .and_then(|field| field.strip_prefix("uid:"))
        .and_then(|value| value.parse::<u32>().ok());
    if package != Some(expected_package) || uid.is_none() || fields.next().is_some() {
        return Err(AdbCommandError::Resolution(
            "Android package query returned an invalid identity".to_string(),
        ));
    }
    Ok(uid)
}

#[cfg(any(
    test,
    feature = "android-copy-commit-helper",
    restricted_execution_copy_commit_helper
))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AppCommitBlockReason {
    Running,
    Unverified,
}

#[cfg(any(
    test,
    feature = "android-copy-commit-helper",
    restricted_execution_copy_commit_helper
))]
impl AppCommitBlockReason {
    fn message(self) -> &'static str {
        match self {
            Self::Running => "RetroArch relaunched before configuration commit",
            Self::Unverified => "Android process state could not be rechecked before commit",
        }
    }

    fn outcome(self) -> super::CopyCommitConfigurationWriteOutcome {
        match self {
            Self::Running => super::CopyCommitConfigurationWriteOutcome::AppStillRunning,
            Self::Unverified => super::CopyCommitConfigurationWriteOutcome::AppStateUnverified,
        }
    }
}

#[cfg(any(
    test,
    feature = "android-copy-commit-helper",
    restricted_execution_copy_commit_helper
))]
fn confirmed_configuration_abort(
    result: &Result<AdbCommandResult, AdbCommandError>,
    reason: Option<AppCommitBlockReason>,
    read_status: impl FnOnce() -> Result<VerifiedOperationStatus, AdbCommandError>,
) -> bool {
    // Local cleanup only confirms the child exited. Without an exact remote
    // abort, propagate the original failure and leave the fence pending.
    let Err(AdbCommandError::ProcessFailed {
        kind,
        cleanup: ProcessCleanup::Confirmed,
    }) = result
    else {
        return false;
    };
    matches!(
        (kind, reason),
        (ProcessFailureKind::ProtocolReady, None)
            | (ProcessFailureKind::ProtocolCommitPreparation, Some(_))
    ) && matches!(read_status(), Ok(VerifiedOperationStatus::Aborted))
}

#[cfg(any(
    test,
    feature = "android-copy-commit-helper",
    restricted_execution_copy_commit_helper
))]
fn require_app_stopped_for_user_before_commit(
    executor: &mut dyn AdbCommandExecutor,
    package_query_args: &[String],
    process_query_args: &[String],
    package_name: &str,
) -> Result<(), AppCommitBlockReason> {
    let package_result = executor
        .run_for(package_query_args, ProcessOperation::Predicate)
        .map_err(|_| AppCommitBlockReason::Unverified)?;
    if package_result.returncode != 0 || !package_result.stderr.trim().is_empty() {
        return Err(AppCommitBlockReason::Unverified);
    }
    let expected_uid = parse_user_package_uid(&package_result.stdout, package_name)
        .map_err(|_| AppCommitBlockReason::Unverified)?
        .ok_or(AppCommitBlockReason::Unverified)?;

    let process_result = executor
        .run_for(process_query_args, ProcessOperation::Predicate)
        .map_err(|_| AppCommitBlockReason::Unverified)?;
    if process_result.returncode != 0 || !process_result.stderr.trim().is_empty() {
        return Err(AppCommitBlockReason::Unverified);
    }
    let running =
        process_table_contains_package(&process_result.stdout, expected_uid, package_name)
            .map_err(|_| AppCommitBlockReason::Unverified)?;
    if running {
        return Err(AppCommitBlockReason::Running);
    }
    Ok(())
}

fn process_table_contains_package(
    output: &str,
    expected_uid: u32,
    expected_package: &str,
) -> Result<bool, AdbCommandError> {
    let mut lines = output.lines();
    if lines.next().is_none_or(|header| {
        header.split_whitespace().collect::<Vec<_>>() != ["UID", "PID", "NAME"]
    }) {
        return Err(AdbCommandError::Resolution(
            "Android process table has an unsupported format".to_string(),
        ));
    }
    let mut package_is_running = false;
    let mut observed_pids = std::collections::HashSet::new();
    for line in lines.map(str::trim).filter(|line| !line.is_empty()) {
        let mut fields = line.split_whitespace();
        let uid = fields.next().and_then(|value| value.parse::<u32>().ok());
        let pid = fields.next().and_then(|value| value.parse::<u32>().ok());
        let process_name = fields.next();
        if uid.is_none() || !pid.is_some_and(|pid| pid > 0) || process_name.is_none() {
            return Err(AdbCommandError::Resolution(
                "Android process table contains an incomplete row".to_string(),
            ));
        }
        if fields.next().is_some() {
            return Err(AdbCommandError::Resolution(
                "Android process table contains an ambiguous row".to_string(),
            ));
        }
        let pid = pid.expect("the positive process ID was validated above");
        if !observed_pids.insert(pid) {
            return Err(AdbCommandError::Resolution(
                "Android process table repeats a PID and cannot establish process identity"
                    .to_string(),
            ));
        }
        let process_name = process_name.unwrap_or_default();
        package_is_running |= uid == Some(expected_uid)
            && (process_name == expected_package
                || process_name
                    .strip_prefix(expected_package)
                    .is_some_and(|suffix| suffix.starts_with(':')));
    }
    if observed_pids.is_empty() {
        return Err(AdbCommandError::Resolution(
            "Android process table is empty and cannot establish package quiescence".to_string(),
        ));
    }
    Ok(package_is_running)
}

#[cfg(test)]
#[derive(Debug, Default)]
pub struct FakeAdbCommandExecutor {
    calls: Vec<Vec<String>>,
    operations: Vec<ProcessOperation>,
    stdin_contents: Vec<Vec<u8>>,
    ready_commit_frames: Vec<Vec<u8>>,
    responses: VecDeque<FakeAdbResponse>,
}

#[cfg(test)]
#[derive(Debug)]
enum FakeAdbResponse {
    Completed {
        returncode: i32,
        stdout: String,
        stderr: String,
    },
    MissingBinary,
    TimedOut,
    ProcessFailed(ProcessFailureKind),
}

fn copy_commit_require_shell_uid<E: AdbCommandExecutor>(
    device: &mut RealAdbDevice<E>,
) -> Result<(), AdbCommandError> {
    let result = device.run_shell_with_privilege_unchecked(
        vec!["id".to_string(), "-u".to_string()],
        true,
        false,
        ProcessOperation::Predicate,
    )?;
    let uid = result.stdout.trim();
    if uid != "2000" {
        return Err(AdbCommandError::CommandFailed {
            args: result.args,
            returncode: result.returncode,
            stderr: format!("shared-storage CopyCommit requires shell UID 2000, got {uid:?}"),
        });
    }
    Ok(())
}

fn copy_commit_verify_sdcard_alias_chain<E: AdbCommandExecutor>(
    device: &mut RealAdbDevice<E>,
    path: &str,
) -> Result<(), AdbCommandError> {
    let known_prefixes = ["/sdcard", "/storage/self/primary", "/storage/emulated/0"];
    let uses_known_alias = known_prefixes.iter().any(|prefix| {
        path == *prefix
            || path
                .strip_prefix(prefix)
                .is_some_and(|suffix| suffix.starts_with('/'))
    });
    if !uses_known_alias {
        return Ok(());
    }

    for (alias, expected) in [
        ("/sdcard", "/storage/self/primary"),
        ("/storage/self/primary", "/storage/emulated/0"),
    ] {
        let result = device.run_shell_with_privilege_unchecked(
            vec!["readlink".to_string(), alias.to_string()],
            true,
            false,
            ProcessOperation::Predicate,
        )?;
        if result.stdout.trim() != expected {
            return Err(AdbCommandError::CommandFailed {
                args: result.args,
                returncode: 1,
                stderr: format!(
                    "unsupported shared-storage alias: {alias:?} must resolve to {expected:?}"
                ),
            });
        }
    }
    Ok(())
}

fn copy_commit_expected_canonical_path(path: &str) -> String {
    for (alias, canonical) in [
        ("/sdcard", "/storage/emulated/0"),
        ("/storage/self/primary", "/storage/emulated/0"),
    ] {
        if path == alias {
            return canonical.to_string();
        }
        if let Some(suffix) = path
            .strip_prefix(alias)
            .filter(|suffix| suffix.starts_with('/'))
        {
            return format!("{canonical}{suffix}");
        }
    }
    path.to_string()
}

fn copy_commit_find_paths<E: AdbCommandExecutor>(
    device: &mut RealAdbDevice<E>,
    root: &str,
    args: &[&str],
    privileged: bool,
) -> Result<Vec<(String, String)>, AdbCommandError> {
    let result = device.run_shell_with_privilege_unchecked(
        args.iter()
            .map(|argument| (*argument).to_string())
            .collect(),
        true,
        privileged,
        ProcessOperation::Predicate,
    )?;
    let bytes = result.stdout.as_bytes();
    if !bytes.is_empty() && !bytes.ends_with(&[0]) {
        return Err(AdbCommandError::CommandFailed {
            args: result.args,
            returncode: result.returncode,
            stderr: "find returned a non-NUL-terminated manifest".to_string(),
        });
    }
    let prefix = format!("{}/", root.trim_end_matches('/'));
    let mut paths = Vec::new();
    for raw_path in bytes
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
    {
        let full_path = std::str::from_utf8(raw_path)
            .map_err(|_| AdbCommandError::CommandFailed {
                args: result.args.clone(),
                returncode: result.returncode,
                stderr: "find returned a non-UTF-8 path".to_string(),
            })?
            .to_string();
        let relative_path =
            full_path
                .strip_prefix(&prefix)
                .ok_or_else(|| AdbCommandError::CommandFailed {
                    args: result.args.clone(),
                    returncode: result.returncode,
                    stderr: format!(
                        "find returned a path outside the selected root: {full_path:?}"
                    ),
                })?;
        let relative = Path::new(relative_path);
        if relative_path.is_empty()
            || relative_path.contains(['\n', '\r'])
            || relative
                .components()
                .any(|component| !matches!(component, std::path::Component::Normal(_)))
        {
            return Err(AdbCommandError::CommandFailed {
                args: result.args.clone(),
                returncode: result.returncode,
                stderr: format!("find returned an unsafe selected-tree path: {relative_path:?}"),
            });
        }
        let relative_path = relative_path.to_string();
        paths.push((full_path, relative_path));
    }
    Ok(paths)
}

fn copy_commit_stat_identity<E: AdbCommandExecutor>(
    device: &mut RealAdbDevice<E>,
    path: &str,
    privileged: bool,
) -> Result<String, AdbCommandError> {
    let result = device.run_shell_with_privilege_unchecked(
        vec![
            "stat".to_string(),
            "-c".to_string(),
            "%d:%i".to_string(),
            path.to_string(),
        ],
        true,
        privileged,
        ProcessOperation::Predicate,
    )?;
    let identity = result.stdout.trim();
    if identity.is_empty() || identity.contains(['\n', '\r']) {
        return Err(AdbCommandError::CommandFailed {
            args: result.args,
            returncode: result.returncode,
            stderr: "stat returned an invalid device/inode identity".to_string(),
        });
    }
    Ok(identity.to_string())
}

#[cfg(test)]
impl FakeAdbCommandExecutor {
    pub fn calls(&self) -> &[Vec<String>] {
        &self.calls
    }

    pub fn operations(&self) -> &[ProcessOperation] {
        &self.operations
    }

    pub fn stdin_contents(&self) -> &[Vec<u8>] {
        &self.stdin_contents
    }

    pub fn ready_commit_frames(&self) -> &[Vec<u8>] {
        &self.ready_commit_frames
    }

    pub fn push_completed(&mut self, returncode: i32, stdout: &str, stderr: &str) {
        self.responses.push_back(FakeAdbResponse::Completed {
            returncode,
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
        });
    }

    pub fn push_missing_binary(&mut self) {
        self.responses.push_back(FakeAdbResponse::MissingBinary);
    }

    pub fn push_timed_out(&mut self) {
        self.responses.push_back(FakeAdbResponse::TimedOut);
    }

    pub fn push_process_failed(&mut self, kind: ProcessFailureKind) {
        self.responses
            .push_back(FakeAdbResponse::ProcessFailed(kind));
    }
}

#[cfg(test)]
impl AdbCommandExecutor for FakeAdbCommandExecutor {
    fn run_for(
        &mut self,
        args: &[String],
        operation: ProcessOperation,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        self.calls.push(args.to_vec());
        self.operations.push(operation);
        match self.responses.pop_front() {
            Some(FakeAdbResponse::Completed {
                returncode,
                stdout,
                stderr,
            }) => Ok(AdbCommandResult {
                args: args.to_vec(),
                returncode,
                stdout,
                stderr,
            }),
            Some(FakeAdbResponse::MissingBinary) => {
                Err(AdbCommandError::Resolution(adb_not_found_message()))
            }
            Some(FakeAdbResponse::TimedOut) => Err(AdbCommandError::TimedOut {
                cleanup: ProcessCleanup::Confirmed,
            }),
            Some(FakeAdbResponse::ProcessFailed(kind)) => Err(AdbCommandError::ProcessFailed {
                kind,
                cleanup: ProcessCleanup::Confirmed,
            }),
            None => Ok(AdbCommandResult {
                args: args.to_vec(),
                returncode: 0,
                stdout: String::new(),
                stderr: String::new(),
            }),
        }
    }

    fn run_for_with_stdin_file(
        &mut self,
        args: &[String],
        operation: ProcessOperation,
        mut stdin: File,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        let mut contents = Vec::new();
        stdin.read_to_end(&mut contents).map_err(|_| {
            AdbCommandError::Resolution("fake ADB input file could not be read".to_string())
        })?;
        self.stdin_contents.push(contents);
        self.run_for(args, operation)
    }

    fn run_for_with_ready_commit(
        &mut self,
        args: &[String],
        operation: ProcessOperation,
        expected_ready: &[u8],
        commit_frame: &[u8],
        before_commit: &mut dyn FnMut(&mut dyn AdbCommandExecutor) -> Result<(), String>,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        let result = self.run_for(args, operation)?;
        if !result.stdout.as_bytes().starts_with(expected_ready) {
            return Err(AdbCommandError::ProcessFailed {
                kind: ProcessFailureKind::ProtocolReady,
                cleanup: ProcessCleanup::Confirmed,
            });
        }
        before_commit(self).map_err(|_| AdbCommandError::ProcessFailed {
            kind: ProcessFailureKind::ProtocolCommitPreparation,
            cleanup: ProcessCleanup::Confirmed,
        })?;
        self.ready_commit_frames.push(commit_frame.to_vec());
        Ok(result)
    }
}

fn map_process_error(_args: &[String], error: OwnedProcessError) -> AdbCommandError {
    match error.kind {
        ProcessFailureKind::Spawn => AdbCommandError::Resolution(adb_not_found_message()),
        ProcessFailureKind::TimedOut => AdbCommandError::TimedOut {
            cleanup: error.cleanup,
        },
        kind => AdbCommandError::ProcessFailed {
            kind,
            cleanup: error.cleanup,
        },
    }
}

/// Classifies only complete, bounded ADB-owned response lines. Remote shell
/// output is deliberately ignored unless it has an ADB-owned error prefix.
fn classify_completed_transport(
    result: AdbCommandResult,
) -> Result<AdbCommandResult, AdbCommandError> {
    if result.returncode == 0 {
        return Ok(result);
    }

    for line in result
        .stdout
        .lines()
        .chain(result.stderr.lines())
        .map(str::trim)
        .map(|line| line.to_ascii_lowercase())
    {
        if let Some(error) = classify_transport_line(&line) {
            return Err(error);
        }
    }
    Ok(result)
}

/// Recognizes only bounded, operation-relevant Android/ADB no-space responses.
/// Bare phrases and arbitrary remote output are deliberately ignored so a
/// filename, echoed argument, or unrelated diagnostic cannot create a storage
/// failure classification.
fn classify_completed_storage(
    operation: ProcessOperation,
    full_args: &[String],
    result: &AdbCommandResult,
) -> bool {
    let known_mutating_operation = matches!(
        operation,
        ProcessOperation::Install
            | ProcessOperation::Push
            | ProcessOperation::DeviceCopy
            | ProcessOperation::ShellMutation
    );
    let generic_reviewed_mutation = operation == ProcessOperation::GenericFallback
        && reviewed_plan_operation(full_args.get(1..).unwrap_or_default())
            == ProcessOperation::ShellMutation;
    if !known_mutating_operation && !generic_reviewed_mutation {
        return false;
    }

    result
        .stdout
        .lines()
        .chain(result.stderr.lines())
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .any(|line| {
            if line == "failure [install_failed_insufficient_storage]"
                || (line.starts_with("failure [install_failed_insufficient_storage:")
                    && line.ends_with(']'))
            {
                return true;
            }
            if matches!(
                operation,
                ProcessOperation::DeviceCopy | ProcessOperation::Push
            ) && line.ends_with(": fsync: no space left on device")
            {
                return true;
            }
            [
                "adb: error: failed to copy ",
                "error: failed to copy ",
                "failed to copy ",
                "mkdir: ",
                "cp: ",
                "mv: ",
                "rm: ",
                "touch: ",
                "unzip: ",
            ]
            .iter()
            .any(|prefix| line.starts_with(prefix) && line.ends_with(": no space left on device"))
        })
}

fn classify_transport_line(line: &str) -> Option<AdbCommandError> {
    if let Some(serial) = line
        .strip_prefix("adb: device '")
        .and_then(|value| value.strip_suffix("' not found"))
    {
        if !serial.is_empty() && !serial.contains('\'') {
            return Some(AdbCommandError::DeviceDisconnected);
        }
    }

    let adb_error = line
        .strip_prefix("adb: error:")
        .or_else(|| line.strip_prefix("error:"))
        .map(str::trim);

    if let Some(body) = adb_error {
        if body == "device offline" {
            return Some(AdbCommandError::DeviceOffline);
        }
        if body.starts_with("device unauthorized") {
            return Some(AdbCommandError::DeviceUnauthorized);
        }
        if let Some(serial) = body.strip_prefix("device '") {
            if let Some(serial) = serial.strip_suffix("' not found") {
                if !serial.is_empty() && !serial.contains('\'') {
                    return Some(AdbCommandError::DeviceDisconnected);
                }
            }
        }
        if body == "no devices/emulators found" {
            return Some(AdbCommandError::DeviceDisconnected);
        }
        if body.starts_with("cannot connect to daemon")
            || body.starts_with("failed to connect to daemon")
        {
            return Some(AdbCommandError::AdbServerUnavailable);
        }
        if body == "connection reset by peer" {
            return Some(AdbCommandError::TransportReset);
        }
        if body == "transport error" {
            return Some(AdbCommandError::TransportFailure);
        }
        if body == "closed"
            || body.starts_with("failed to read response from device")
            || body == "failed to read copy response"
            || body.starts_with("failed to read copy response:")
        {
            return Some(AdbCommandError::TransportFailure);
        }
    }

    if line.starts_with("* failed to start daemon") || line.starts_with("* cannot start daemon") {
        return Some(AdbCommandError::AdbServerUnavailable);
    }
    if line.starts_with("adb server didn't ack") {
        return Some(AdbCommandError::AdbServerUnavailable);
    }

    None
}

fn error_string(error: AdbCommandError) -> String {
    match error {
        AdbCommandError::CommandFailed { .. } => ADB_COMMAND_FAILURE_MESSAGE.to_string(),
        error => error.to_string(),
    }
}

fn adb_not_found_message() -> String {
    "The configured ADB executable could not be started. Ensure adb is available on PATH or pass an explicit executable when constructing RealAdbDevice.".to_string()
}

fn build_shell_command_with_mode(
    args: &[String],
    privileged: bool,
    root_shell_mode: RootShellMode,
) -> String {
    let command = shell_join(args);
    if !privileged {
        return command;
    }
    match root_shell_mode {
        RootShellMode::SuCommand => shell_join(&["su".to_string(), "-c".to_string(), command]),
        RootShellMode::SuUserId => shell_join(&[
            "su".to_string(),
            "0".to_string(),
            "sh".to_string(),
            "-c".to_string(),
            command,
        ]),
    }
}

fn contains_root_escalation_command(args: &[String]) -> bool {
    const ROOT_ESCALATION_COMMANDS: &[&str] = &[
        "su",
        "run-as",
        "sudo",
        "doas",
        "magisk",
        "magiskpolicy",
        "ksu",
        "ksud",
        "setenforce",
    ];
    args.iter().any(|argument| {
        argument
            .split(|character: char| !character.is_ascii_alphanumeric() && character != '_')
            .any(|token| {
                ROOT_ESCALATION_COMMANDS
                    .iter()
                    .any(|command| token.eq_ignore_ascii_case(command))
            })
    })
}

fn guard_restricted_shell_identity(command: &str) -> String {
    let identity_failure =
        format!("printf '%s\\n' '{RESTRICTED_IDENTITY_FAILURE_MARKER}' >&2; exit 125");
    format!(
        "if ! shell_uid=$(id -u 2>/dev/null) || [ \"$shell_uid\" != '2000' ] || \
         ! shell_context=$(id -Z 2>/dev/null) || [ \"$shell_context\" != 'u:r:shell:s0' ] || \
         ! adbd_root=$(getprop service.adb.root 2>/dev/null); then {identity_failure}; fi; \
         case \"$adbd_root\" in \
         '0') ;; \
         '') if ! secure=$(getprop ro.secure 2>/dev/null) || [ \"$secure\" != '1' ]; \
             then {identity_failure}; fi ;; \
         *) {identity_failure} ;; \
         esac; {command}"
    )
}

fn guard_restricted_file_stream_identity(command: &str, expected_digest: &str) -> String {
    let identity_failure = format!(
        "printf '%s\\n' {} >&2; exit 125",
        shell_quote(RESTRICTED_IDENTITY_FAILURE_MARKER)
    );
    let identity_check = format!(
        "set -f; \
         actual_android_id=$(settings get secure android_id 2>/dev/null); \
         set -- $actual_android_id; \
         if [ \"$#\" -ne 1 ]; then {identity_failure}; fi; \
         actual_android_id=$(printf '%s' \"$1\" | tr '[:upper:]' '[:lower:]' 2>/dev/null); \
         case \"$actual_android_id\" in ''|*[!0-9a-f]*) {identity_failure};; esac; \
         actual_build_fingerprint=$(getprop ro.build.fingerprint 2>/dev/null); \
         set -- $actual_build_fingerprint; \
         actual_build_fingerprint=\"$*\"; \
         actual_digest=$(printf '%s\\n%s\\n%s' {} \"$actual_android_id\" \"$actual_build_fingerprint\" | sha256sum 2>/dev/null); \
         actual_digest=${{actual_digest%% *}}; \
         if [ \"$actual_digest\" != {} ]; then {identity_failure}; fi",
        shell_quote(RESTRICTED_FILE_STREAM_IDENTITY_DOMAIN),
        shell_quote(expected_digest),
    );
    guard_restricted_shell_identity(&format!("{identity_check}; {command}"))
}

fn contains_app_private_device_path(argument: &str) -> bool {
    argument.contains("/data/data/") || argument.contains("/data/user/")
}

fn shell_join(args: &[String]) -> String {
    args.iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "_@%+=:,./-".contains(character))
    {
        return arg.to_string();
    }

    format!("'{}'", arg.replace('\'', "'\"'\"'"))
}

fn parse_resolved_launcher_component(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty() && line.contains('/') && !line.contains(' '))
        .map(ToString::to_string)
}

#[cfg(test)]
mod setup_destination_predicate_tests;

#[cfg(all(test, unix))]
mod controlled_deadline_test_support;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restricted_build_identity_enables_copy_commit_helper_support() {
        let restricted_identity_present =
            option_env!("EMU_CHEF_RESTRICTED_EXECUTION_BUILD_IDENTITY")
                .is_some_and(|identity| !identity.is_empty());

        assert_eq!(
            cfg!(restricted_execution_copy_commit_helper),
            restricted_identity_present,
            "restricted sidecar builds must compile their CopyCommit helper support",
        );
    }

    #[cfg(any(
        feature = "android-copy-commit-helper",
        restricted_execution_copy_commit_helper
    ))]
    #[test]
    fn helper_existing_target_status_maps_to_the_adapter_existing_outcome() {
        assert!(matches!(
            RealAdbDevice::<FakeAdbCommandExecutor>::
                copy_commit_create_file_outcome_for_return_code(10),
            Some(super::super::CopyCommitConfigurationWriteOutcome::TargetAlreadyExists)
        ));
    }

    #[cfg(any(
        feature = "android-copy-commit-helper",
        restricted_execution_copy_commit_helper
    ))]
    #[test]
    fn helper_binding_fields_are_separate_and_preserve_pipe_in_canonical_path() {
        let binding = serde_json::json!({
            "canonicalPath": "/storage/ABCD-1234/ROM|collections",
            "parentIdentity": "202:9",
            "selectedIdentity": "202:10"
        })
        .to_string();
        let arguments =
            RealAdbDevice::<FakeAdbCommandExecutor>::copy_commit_helper_binding_arguments(&binding)
                .expect("structured path binding should project to helper arguments");

        assert_eq!(arguments.0, "/storage/ABCD-1234/ROM|collections");
        assert_eq!(arguments.1, "202:10");
        assert!(
            RealAdbDevice::<FakeAdbCommandExecutor>::copy_commit_helper_binding_arguments(
                "/storage/ABCD-1234|parent:202:9|selected:202:10"
            )
            .is_err()
        );
    }

    #[cfg(any(
        feature = "android-copy-commit-helper",
        restricted_execution_copy_commit_helper
    ))]
    #[test]
    fn packaged_android_helper_materializes_outside_the_cargo_build_tree() {
        for (abi, expected_machine, build_output) in [
            (
                "arm64-v8a",
                183_u16,
                std::path::Path::new(env!("EMU_CHEF_COPY_COMMIT_HELPER_AARCH64")),
            ),
            (
                "x86_64",
                62_u16,
                std::path::Path::new(env!("EMU_CHEF_COPY_COMMIT_HELPER_X86_64")),
            ),
        ] {
            let helper = stage_android_copy_commit_helper(abi)
                .expect("packaged Android helper should materialize for adb push");
            let bytes =
                std::fs::read(helper.path()).expect("materialized helper should be readable");
            assert!(
                bytes.len() >= 20,
                "helper payload should contain an ELF header"
            );
            assert_eq!(
                &bytes[..4],
                b"\x7fELF",
                "helper payload should be Android ELF"
            );
            assert_eq!(
                u16::from_le_bytes([bytes[18], bytes[19]]),
                expected_machine,
                "helper payload should match the requested Android ABI"
            );
            assert_eq!(
                bytes,
                std::fs::read(build_output).expect("compiled helper output should be readable"),
                "materialized helper should preserve the compiled Cargo output"
            );
            assert_ne!(
                helper.path(),
                build_output,
                "ADB must push packaged payload staged at runtime, not Cargo OUT_DIR"
            );
            assert!(
                !helper.path().starts_with(build_output.parent().unwrap()),
                "runtime helper payload must not depend on Cargo build tree"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn process_executor_times_out_and_reaps_a_sleeping_fake_adb_binary() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        let directory = tempfile::tempdir().expect("fake ADB directory should be created");
        let executable = directory.path().join("sleeping-adb");
        std::fs::write(&executable, "#!/bin/sh\nexec /bin/sleep 5\n")
            .expect("fake ADB script should be written");
        let mut permissions = std::fs::metadata(&executable)
            .expect("fake ADB script metadata should be readable")
            .permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&executable, permissions)
            .expect("fake ADB script should be executable");

        let mut executor = ProcessAdbCommandExecutor::default();
        let _deadline = crate::owned_process::arm_test_process_deadline(
            ProcessOperation::Probe,
            Duration::from_millis(100),
        );
        let error = executor
            .run_for(
                &[executable.to_string_lossy().into_owned()],
                ProcessOperation::Probe,
            )
            .expect_err("sleeping fake ADB should be terminated at its deadline");

        assert!(matches!(
            error,
            AdbCommandError::TimedOut {
                cleanup: ProcessCleanup::Confirmed
            }
        ));
    }

    #[test]
    fn process_executor_times_out_and_reaps_a_fake_preflight_child() {
        use std::time::Duration;

        let observer = OwnedProcessObservationHandle::default();
        let mut executor = ProcessAdbCommandExecutor::with_process_observer(observer.clone());
        let executable = std::env::current_exe()
            .expect("test executable should be available")
            .to_string_lossy()
            .into_owned();
        let _deadline = crate::owned_process::arm_test_process_deadline(
            ProcessOperation::Probe,
            Duration::from_millis(100),
        );
        let error = executor
            .run_for(
                &[
                    executable,
                    "--exact".to_string(),
                    "owned_process::tests::timeout_helper".to_string(),
                    "--ignored".to_string(),
                    "--nocapture".to_string(),
                ],
                ProcessOperation::Probe,
            )
            .expect_err("the fake preflight child should exceed its deadline");

        assert!(matches!(
            error,
            AdbCommandError::TimedOut {
                cleanup: ProcessCleanup::Confirmed
            }
        ));
        assert!(observer.events().iter().any(|event| {
            event.operation() == ProcessOperation::Probe
                && matches!(
                    event,
                    crate::owned_process::OwnedProcessLifecycleEvent::Terminal { .. }
                )
        }));
    }

    #[test]
    fn process_executor_forwards_device_copy_observation_without_changing_result() {
        let observer = crate::owned_process::OwnedProcessObservationHandle::default();
        let mut executor = ProcessAdbCommandExecutor::with_process_observer(observer.clone());
        let executable = std::env::current_exe()
            .expect("test executable should be available")
            .to_string_lossy()
            .into_owned();
        let result = executor
            .run_for(
                &[
                    executable,
                    "--exact".to_string(),
                    "owned_process::tests::normal_helper".to_string(),
                    "--ignored".to_string(),
                    "--nocapture".to_string(),
                ],
                ProcessOperation::DeviceCopy,
            )
            .expect("the observed process should complete");

        assert_eq!(result.returncode, 0);
        assert!(observer.events().iter().any(|event| {
            event.operation() == ProcessOperation::DeviceCopy
                && matches!(
                    event,
                    crate::owned_process::OwnedProcessLifecycleEvent::Terminal { .. }
                )
        }));
    }

    #[test]
    fn install_signing_rejection_is_distinct_and_does_not_echo_adb_diagnostics() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(
            1,
            "",
            "Failure [INSTALL_FAILED_UPDATE_INCOMPATIBLE: package=com.private.app cert=private-fingerprint]",
        );
        let mut runner =
            AdbCommandRunner::with_executor("adb", Some("emulator-5554".into()), executor);

        let error = runner
            .run(
                vec!["install".into(), "-r".into(), "/tmp/private.apk".into()],
                true,
                ProcessOperation::Install,
            )
            .expect_err("Android signer mismatch should reject the replacement");

        assert_eq!(
            error,
            AdbCommandError::Resolution(
                "android_signing_failed: Android rejected the APK signing identity.".into()
            )
        );
        let message = error.to_string();
        for forbidden in [
            "emulator-5554",
            "private.app",
            "private-fingerprint",
            "/tmp/private.apk",
        ] {
            assert!(!message.contains(forbidden));
        }
    }

    #[test]
    fn other_install_rejections_use_a_distinct_sanitized_install_error() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(
            1,
            "",
            "Failure [INSTALL_FAILED_INVALID_APK: /tmp/private.apk]",
        );
        let mut runner = AdbCommandRunner::with_executor("adb", None, executor);

        let error = runner
            .run(
                vec!["install".into(), "fixture.apk".into()],
                true,
                ProcessOperation::Install,
            )
            .expect_err("invalid APK should fail installation");

        assert_eq!(
            error,
            AdbCommandError::Resolution(
                "android_install_failed: Android rejected the APK installation.".into()
            )
        );
        assert!(!error.to_string().contains("/tmp/private.apk"));
    }

    #[test]
    fn install_version_downgrade_is_classified_without_echoing_diagnostics() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(
            1,
            "",
            "Failure [INSTALL_FAILED_VERSION_DOWNGRADE: package=com.private.app]",
        );
        let mut runner = AdbCommandRunner::with_executor("adb", None, executor);

        let error = runner
            .run(
                vec!["install".into(), "fixture.apk".into()],
                true,
                ProcessOperation::Install,
            )
            .expect_err("version downgrade should be rejected");

        assert_eq!(
            error,
            AdbCommandError::Resolution(
                "android_version_failed: Android rejected a version downgrade.".into()
            )
        );
        assert!(!error.to_string().contains("private.app"));
    }

    fn probe_with(
        response: impl FnOnce(&mut FakeAdbCommandExecutor),
    ) -> (RootProbeOutcome, Vec<Vec<String>>) {
        let mut executor = FakeAdbCommandExecutor::default();
        response(&mut executor);
        let outcome = probe_root(
            &mut executor,
            "/managed/platform-tools/adb",
            "opaque-serial",
        );
        (outcome, executor.calls().to_vec())
    }

    #[test]
    fn root_shell_modes_build_exact_helper_argv_for_both_supported_su_forms() {
        let helper_argv = vec![
            "/data/local/tmp/emuchef/t03-copy-helper".to_string(),
            "--manifest".to_string(),
            "/data/local/tmp/emuchef/plan.json".to_string(),
        ];

        let su_command =
            build_shell_command_with_mode(&helper_argv, true, RootShellMode::SuCommand);
        assert_eq!(
            su_command,
            "su -c '/data/local/tmp/emuchef/t03-copy-helper --manifest /data/local/tmp/emuchef/plan.json'"
        );

        let su_zero = build_shell_command_with_mode(&helper_argv, true, RootShellMode::SuUserId);
        assert_eq!(
            su_zero,
            "su 0 sh -c '/data/local/tmp/emuchef/t03-copy-helper --manifest /data/local/tmp/emuchef/plan.json'"
        );
    }

    #[test]
    fn ready_commit_shell_disables_pty_and_persists_before_sending_commit() {
        use std::cell::Cell;

        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(0, "READY op-42\nDONE op-42\n", "");
        let mut device = RealAdbDevice::with_executor(
            "/managed/platform-tools/adb",
            Some("serial-42"),
            executor,
        );
        let persisted = Cell::new(false);
        let mut before_commit = |_: &mut dyn AdbCommandExecutor| {
            persisted.set(true);
            Ok(())
        };

        let result = device
            .run_shell_with_privilege_ready_commit_unchecked(
                vec![
                    "/data/local/tmp/emuchef/config-helper".to_string(),
                    "replace-file".to_string(),
                    "operation-42".to_string(),
                ],
                false,
                ProcessOperation::ShellMutation,
                b"READY op-42\n",
                b"COMMIT op-42\n",
                &mut before_commit,
            )
            .expect("the owned shell should complete the protocol");

        assert!(persisted.get());
        assert!(result.stdout.starts_with("READY op-42\n"));
        let executor = device.command_executor();
        assert_eq!(
            executor.calls()[0][..5],
            [
                "/managed/platform-tools/adb",
                "-s",
                "serial-42",
                "shell",
                "-T",
            ]
        );
        assert_eq!(
            executor.ready_commit_frames(),
            &[b"COMMIT op-42\n".to_vec()]
        );
    }

    #[test]
    fn root_probe_preserves_su_c_when_uid_and_selinux_context_are_verified() {
        let (outcome, calls) = probe_with(|executor| {
            executor.push_completed(0, "uid=0(root) gid=0(root) context=u:r:su:s0\n", "");
        });

        assert_eq!(outcome, RootProbeOutcome::Granted);
        assert_eq!(
            calls,
            vec![vec![
                "/managed/platform-tools/adb",
                "-s",
                "opaque-serial",
                "shell",
                "su",
                "-c",
                "id",
            ]]
        );
    }

    #[test]
    fn root_probe_uses_su_zero_after_su_c_reports_unsupported_syntax() {
        let (outcome, calls) = probe_with(|executor| {
            executor.push_completed(1, "", "su: invalid uid/gid '-c'\n");
            executor.push_completed(0, "uid=0(root) gid=0(root) context=u:r:su:s0\n", "");
        });

        assert_eq!(outcome, RootProbeOutcome::Granted);
        assert_eq!(
            calls,
            vec![
                vec![
                    "/managed/platform-tools/adb",
                    "-s",
                    "opaque-serial",
                    "shell",
                    "su",
                    "-c",
                    "id",
                ],
                vec![
                    "/managed/platform-tools/adb",
                    "-s",
                    "opaque-serial",
                    "shell",
                    "su",
                    "0",
                    "id",
                ],
            ]
        );
    }

    #[test]
    fn root_probe_does_not_fallback_for_unrecognized_su_c_error() {
        let (outcome, calls) = probe_with(|executor| {
            executor.push_completed(1, "", "su: invalid uid '-c'\n");
        });

        assert!(matches!(outcome, RootProbeOutcome::CheckFailed { .. }));
        assert_eq!(
            calls.len(),
            1,
            "unrecognized su -c errors must not trigger su 0"
        );
    }

    #[test]
    fn root_probe_fails_closed_when_uid_zero_has_no_verified_selinux_context() {
        let (outcome, calls) = probe_with(|executor| {
            executor.push_completed(0, "uid=0(root) gid=0(root)\n", "");
        });

        assert!(!matches!(outcome, RootProbeOutcome::Granted));
        assert_eq!(
            calls.len(),
            1,
            "an incomplete identity must not trigger fallback"
        );
    }

    #[test]
    fn copy_commit_predicate_maps_status_one_to_false_and_rejects_probe_errors() {
        let result = |returncode, stdout: &str, stderr: &str| AdbCommandResult {
            args: vec![
                "adb".to_string(),
                "shell".to_string(),
                "test -L path".to_string(),
            ],
            returncode,
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
        };

        assert_eq!(
            copy_commit_predicate_result(&result(0, "", "")),
            Ok(true),
            "a successful predicate status is true"
        );
        assert_eq!(
            copy_commit_predicate_result(&result(1, "", "")),
            Ok(false),
            "test -L returns 1 for a normal non-symlink result"
        );
        assert!(matches!(
            copy_commit_predicate_result(&result(1, "", "Permission denied")),
            Err(AdbCommandError::CommandFailed { returncode: 1, .. })
        ));
        assert!(matches!(
            copy_commit_predicate_result(&result(2, "", "")),
            Err(AdbCommandError::CommandFailed { returncode: 2, .. })
        ));
    }

    #[test]
    fn setup_location_verification_rejects_changed_continuity_before_root_access() {
        use crate::storage_targets::{StorageTargetBinding, StorageTargetVolumeKind};

        const MOUNT_DUMP: &str = "Disks:\n\
 DiskInfo{disk:179,0}:\n\
  flags=DEFAULT_PRIMARY size=32000000000 label=null\n\
  sysPath=/sys/block/sda\n\
 DiskInfo{disk:179,64}:\n\
  flags=SD size=32000000000 label=SDCARD\n\
  sysPath=/sys/block/mmcblk0\n\
\n\
Volumes:\n\
 VolumeInfo{emulated;0}:\n\
  type=EMULATED diskId=disk:179,0 partGuid=null mountFlags=PRIMARY|VISIBLE_FOR_READ|VISIBLE_FOR_WRITE mountUserId=0 state=MOUNTED\n\
  fsType=null fsUuid=null fsLabel=null\n\
  path=/storage/emulated/0 internalPath=/data/media/0\n\
 VolumeInfo{public:179,65}:\n\
  type=PUBLIC diskId=disk:179,64 partGuid=null mountFlags=VISIBLE_FOR_READ|VISIBLE_FOR_WRITE mountUserId=0 state=MOUNTED\n\
  fsType=vfat fsUuid=8C4B-1A2F fsLabel=SDCARD\n\
  path=/storage/8C4B-1A2F internalPath=/mnt/media_rw/8C4B-1A2F\n\
\n\
Records:\n\
 VolumeRecord:\n\
  type=PUBLIC fsUuid=DEAD-BEEF partGuid=null\n\
  nickname=OLD userFlags=0\n\
\n\
Primary storage UUID: null\n\
\n\
Internal storage (/storage/emulated/0) total size: 32000000000 (30517 MiB)\n";
        const DEVICE_LIST: &str =
            "List of devices attached\nemulator-5554\tdevice transport_id:1\n";
        const SHELL_VOLUMES: &str = "emulated;0 mounted null\npublic:179,65 mounted 8C4B-1A2F\n";

        fn evidence_executor() -> FakeAdbCommandExecutor {
            let mut executor = FakeAdbCommandExecutor::default();
            executor.push_completed(0, DEVICE_LIST, "");
            executor.push_completed(0, MOUNT_DUMP, "");
            executor.push_completed(0, SHELL_VOLUMES, "");
            executor
        }

        let mut evidence_device =
            RealAdbDevice::with_executor("adb", Some("emulator-5554"), evidence_executor());
        let observation = {
            let runner = StorageEvidenceCommandRunner {
                runner: RefCell::new(&mut evidence_device.runner),
            };
            crate::device_storage::list_device_volumes_with_runner("adb", "emulator-5554", &runner)
                .expect("T04 should parse the synthetic volume evidence")
        };
        let current_volume = observation["volumes"]
            .as_array()
            .expect("T04 should return observed volumes")
            .iter()
            .find(|volume| volume["setupLocationKind"] == "removableSd")
            .expect("T04 should identify the removable SD volume");
        let current_identity = current_volume["identityToken"]
            .as_str()
            .expect("T04 should provide an opaque volume identity")
            .to_string();
        let current_continuity = current_volume["continuityToken"]
            .as_str()
            .expect("T04 should provide opaque continuity evidence");
        let stale_continuity = if current_continuity == "f".repeat(32) {
            "e".repeat(32)
        } else {
            "f".repeat(32)
        };
        let binding = StorageTargetBinding {
            id: "location-1".to_string(),
            device_plan: "plan.test".to_string(),
            session_epoch: 1,
            name: "Games".to_string(),
            relative_path: "Games".to_string(),
            volume_handle: "1".repeat(32),
            volume_kind: StorageTargetVolumeKind::RemovableSd,
            mount_root: "/storage/8C4B-1A2F".to_string(),
            volume_identity: current_identity,
            volume_continuity: stale_continuity,
            observation_token: "4".repeat(32),
        };
        let mut device =
            RealAdbDevice::with_executor("adb", Some("emulator-5554"), evidence_executor());

        let error = device
            .copy_commit_verify_setup_location(&binding)
            .expect_err("a changed continuity token must fail closed");

        assert!(matches!(
            error,
            AdbCommandError::Resolution(message)
                if message.contains("identity or continuity changed")
        ));
        assert_eq!(
            device.command_executor().calls().len(),
            3,
            "continuity failure must stop before path binding and root access probes"
        );
    }

    #[test]
    fn shared_copy_commit_binding_checks_shell_uid_and_reviewed_sdcard_alias_chain() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(0, "2000\n", "");
        executor.push_completed(0, "/storage/self/primary\n", "");
        executor.push_completed(0, "/storage/emulated/0\n", "");
        executor.push_completed(0, "/storage/emulated/0/ROMs|Retro\n", "");
        executor.push_completed(0, "253:102\n", "");
        executor.push_completed(0, "253:103\n", "");
        let mut device = RealAdbDevice::with_executor("adb", Some("emulator-5554"), executor);

        let binding = device
            .copy_commit_path_binding("/sdcard/ROMs|Retro")
            .expect("reviewed shared ROM path binding should be captured");
        let serialized: serde_json::Value = serde_json::from_str(&binding)
            .expect("path binding should use structured serialization");
        assert_eq!(
            serialized["canonicalPath"],
            "/storage/emulated/0/ROMs|Retro"
        );
        assert_eq!(serialized["parentIdentity"], "253:102");
        assert_eq!(serialized["selectedIdentity"], "253:103");
        assert_eq!(
            super::super::canonical_android_path_from_binding(&binding).unwrap(),
            "/storage/emulated/0/ROMs|Retro",
        );
        let calls = device.command_executor().calls();
        assert_eq!(
            calls[0],
            vec!["adb", "-s", "emulator-5554", "shell", "id -u"]
        );
        assert!(calls.iter().any(|call| {
            call.last()
                .is_some_and(|command| command.contains("readlink /sdcard"))
        }));
        assert!(calls.iter().any(|call| {
            call.last()
                .is_some_and(|command| command.contains("readlink /storage/self/primary"))
        }));
        assert!(calls
            .iter()
            .all(|call| !call.iter().any(|argument| argument == "su")));
    }

    #[test]
    fn copy_commit_path_binding_validates_android_components_in_posix_domain() {
        for invalid in [
            "storage/emulated/0/ROMs",
            "/storage/emulated/../0/ROMs",
            "C:/storage/emulated/0/ROMs",
            "/storage/emulated/0\\ROMs",
            "/storage//emulated/0/ROMs",
        ] {
            let mut device = RealAdbDevice::with_executor(
                "adb",
                Some("emulator-5554"),
                FakeAdbCommandExecutor::default(),
            );
            assert!(
                device.copy_commit_path_binding(invalid).is_err(),
                "invalid Android path was accepted: {invalid:?}"
            );
            assert!(
                device.command_executor().calls().is_empty(),
                "invalid Android path reached ADB: {invalid:?}"
            );
        }
    }

    #[test]
    fn shared_copy_commit_binding_rejects_non_shell_uid_without_root_fallback() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(0, "0\n", "");
        let mut device = RealAdbDevice::with_executor("adb", Some("emulator-5554"), executor);

        assert!(device.copy_commit_path_binding("/sdcard/ROMs").is_err());

        let calls = device.command_executor().calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].last().map(String::as_str), Some("id -u"));
        assert!(calls
            .iter()
            .all(|call| !call.iter().any(|argument| argument == "su")));
    }

    #[test]
    fn shared_copy_commit_binding_rejects_unreviewed_sdcard_alias_chain() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(0, "2000\n", "");
        executor.push_completed(0, "/storage/emulated/0\n", "");
        let mut device = RealAdbDevice::with_executor("adb", Some("emulator-5554"), executor);

        assert!(device.copy_commit_path_binding("/sdcard/ROMs").is_err());

        let calls = device.command_executor().calls();
        assert_eq!(calls.len(), 2);
        assert!(calls
            .iter()
            .all(|call| !call.iter().any(|argument| argument == "su")));
    }

    #[test]
    fn root_probe_preserves_completed_shell_classifications() {
        let (denied, _) =
            probe_with(|executor| executor.push_completed(1, "", "Permission denied"));
        assert_eq!(denied, RootProbeOutcome::Denied);
        let (unavailable, _) =
            probe_with(|executor| executor.push_completed(1, "", "su: not found"));
        assert_eq!(unavailable, RootProbeOutcome::Unavailable);
        let (unexpected, _) =
            probe_with(|executor| executor.push_completed(1, "shell failed", "bad response"));
        assert!(matches!(
            unexpected,
            RootProbeOutcome::CheckFailed {
                reason: RootProbeFailureReason::UnexpectedResponse,
                ..
            }
        ));
    }

    #[test]
    fn root_probe_classifies_completed_denial_and_unavailable_evidence_before_status() {
        let (denied_stdout, _) =
            probe_with(|executor| executor.push_completed(0, "Permission denied", ""));
        assert_eq!(denied_stdout, RootProbeOutcome::Denied);

        let (denied_stderr, _) =
            probe_with(|executor| executor.push_completed(0, "", "Operation not permitted"));
        assert_eq!(denied_stderr, RootProbeOutcome::Denied);

        let (unavailable, _) =
            probe_with(|executor| executor.push_completed(0, "", "su: not found"));
        assert_eq!(unavailable, RootProbeOutcome::Unavailable);

        let (granted, _) = probe_with(|executor| {
            executor.push_completed(
                1,
                "uid=0(root) gid=0(root) context=u:r:su:s0\n",
                "permission denied for a later diagnostic",
            )
        });
        assert_eq!(granted, RootProbeOutcome::Granted);

        let (unexpected, _) =
            probe_with(|executor| executor.push_completed(0, "unexpected output", ""));
        assert!(matches!(
            unexpected,
            RootProbeOutcome::CheckFailed {
                reason: RootProbeFailureReason::UnexpectedResponse,
                ..
            }
        ));
    }

    #[test]
    fn root_probe_classifies_only_recognized_transport_failures_as_transport() {
        let (transport, _) =
            probe_with(|executor| executor.push_completed(1, "", "error: device offline"));
        assert!(matches!(
            transport,
            RootProbeOutcome::CheckFailed {
                reason: RootProbeFailureReason::Transport,
                ..
            }
        ));
        let (missing_adb, _) = probe_with(|executor| executor.push_missing_binary());
        assert!(matches!(
            missing_adb,
            RootProbeOutcome::CheckFailed {
                reason: RootProbeFailureReason::UnexpectedResponse,
                ..
            }
        ));
        let (remote_phrase, _) =
            probe_with(|executor| executor.push_completed(1, "", "connection reset by peer"));
        assert!(matches!(
            remote_phrase,
            RootProbeOutcome::CheckFailed {
                reason: RootProbeFailureReason::UnexpectedResponse,
                ..
            }
        ));
    }

    #[test]
    fn root_probe_classifies_timeout_without_running_followup_commands() {
        let (outcome, calls) = probe_with(|executor| executor.push_timed_out());
        assert!(matches!(
            outcome,
            RootProbeOutcome::CheckFailed {
                reason: RootProbeFailureReason::TimedOut,
                ..
            }
        ));
        assert_eq!(calls.len(), 1);
    }

    fn checked_error(stdout: &str, stderr: &str) -> AdbCommandError {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(1, stdout, stderr);
        let mut runner =
            AdbCommandRunner::with_executor("adb", Some("reviewed-serial".to_string()), executor);
        runner
            .run(
                vec!["shell".to_string(), "true".to_string()],
                true,
                ProcessOperation::ShellMutation,
            )
            .unwrap_err()
    }

    #[test]
    fn completed_adb_transport_forms_are_classified_without_retaining_details() {
        let cases = [
            ("error: device offline", "", AdbCommandError::DeviceOffline),
            (
                "ADB: ERROR: DEVICE UNAUTHORIZED. Please check the confirmation dialog.",
                "",
                AdbCommandError::DeviceUnauthorized,
            ),
            (
                "",
                "error: device 'reviewed-serial' not found",
                AdbCommandError::DeviceDisconnected,
            ),
            (
                "",
                "adb: device 'reviewed-serial' not found",
                AdbCommandError::DeviceDisconnected,
            ),
            (
                "error: no devices/emulators found",
                "",
                AdbCommandError::DeviceDisconnected,
            ),
            (
                "",
                "adb: error: cannot connect to daemon at tcp:5037",
                AdbCommandError::AdbServerUnavailable,
            ),
            (
                "* failed to start daemon",
                "",
                AdbCommandError::AdbServerUnavailable,
            ),
            (
                "adb: error: connection reset by peer",
                "",
                AdbCommandError::TransportReset,
            ),
            (
                "error: failed to read response from device",
                "",
                AdbCommandError::TransportFailure,
            ),
            (
                "",
                "adb: error: failed to read copy response: EOF",
                AdbCommandError::TransportFailure,
            ),
            ("error: closed", "", AdbCommandError::TransportFailure),
        ];

        for (stdout, stderr, expected) in cases {
            let actual = checked_error(stdout, stderr);
            assert_eq!(actual, expected);
            assert!(!actual.to_string().contains("reviewed-serial"));
            assert!(!actual.to_string().contains("connection reset"));
        }
    }

    #[test]
    fn non_adb_transport_phrases_remain_ordinary_command_failures() {
        for text in [
            "remote command reported connection reset by peer",
            "application transport error while handling the request",
            "remote stream closed unexpectedly",
            "remote shell cannot connect to its service",
            "remote command failed to connect to a socket",
        ] {
            assert!(matches!(
                checked_error(text, ""),
                AdbCommandError::CommandFailed { .. }
            ));
        }
    }

    #[test]
    fn successful_output_remains_available_and_timeout_or_overflow_keeps_precedence() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(0, "package:com.example.app/base.apk\n", "");
        let mut runner = AdbCommandRunner::with_executor("adb", None, executor);
        let result = runner
            .run(
                vec!["shell".to_string(), "pm".to_string(), "path".to_string()],
                false,
                ProcessOperation::Predicate,
            )
            .unwrap();
        assert_eq!(result.stdout, "package:com.example.app/base.apk\n");

        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_timed_out();
        let mut runner = AdbCommandRunner::with_executor("adb", None, executor);
        assert!(matches!(
            runner.run(
                vec!["shell".to_string(), "true".to_string()],
                true,
                ProcessOperation::ShellMutation,
            ),
            Err(AdbCommandError::TimedOut { .. })
        ));

        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_process_failed(ProcessFailureKind::StdoutOverflow);
        let mut runner = AdbCommandRunner::with_executor("adb", None, executor);
        assert!(matches!(
            runner.run(
                vec!["shell".to_string(), "true".to_string()],
                true,
                ProcessOperation::ShellMutation,
            ),
            Err(AdbCommandError::ProcessFailed {
                kind: ProcessFailureKind::StdoutOverflow,
                ..
            })
        ));
    }

    #[test]
    fn completed_storage_evidence_is_classified_from_stdout_and_stderr() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(0, "Failure [INSTALL_FAILED_INSUFFICIENT_STORAGE]\n", "");
        let mut runner = AdbCommandRunner::with_executor("adb", None, executor);
        assert!(matches!(
            runner.run(
                vec!["install".to_string(), "fixture.apk".to_string()],
                false,
                ProcessOperation::Install,
            ),
            Err(AdbCommandError::DeviceStorageExhausted)
        ));

        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(
            1,
            "",
            "adb: error: failed to copy 'fixture' to '/sdcard/fixture': remote couldn't create file: No space left on device\n",
        );
        let mut runner = AdbCommandRunner::with_executor("adb", None, executor);
        assert!(matches!(
            runner.run(
                vec![
                    "push".to_string(),
                    "fixture".to_string(),
                    "/sdcard/fixture".to_string()
                ],
                false,
                ProcessOperation::Push,
            ),
            Err(AdbCommandError::DeviceStorageExhausted)
        ));
    }

    #[test]
    fn file_push_uses_writable_dd_fsync_and_classifies_delayed_storage_exhaustion() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(0, "", "");
        executor.push_completed(
            1,
            "",
            "/sdcard/fixture.bin: fsync: No space left on device\n",
        );
        let mut device = RealAdbDevice::with_executor("adb", Some("serial"), executor);

        assert!(device
            .push(Path::new("fixture.bin"), "/sdcard/fixture.bin", false)
            .is_err());
        assert_eq!(
            device.take_last_error(),
            Some(AdbCommandError::DeviceStorageExhausted)
        );
        assert_eq!(
            device.command_executor().operations(),
            [ProcessOperation::Push, ProcessOperation::DeviceCopy]
        );
        assert_eq!(
            device.command_executor().calls()[1],
            vec![
                "adb".to_string(),
                "-s".to_string(),
                "serial".to_string(),
                "shell".to_string(),
                "dd if=/dev/null of=/sdcard/fixture.bin count=0 conv=notrunc,fsync".to_string(),
            ]
        );
    }

    #[test]
    fn streamed_push_classifies_fsync_storage_exhaustion() {
        let result = AdbCommandResult {
            args: vec!["adb".to_string(), "shell".to_string()],
            returncode: 1,
            stdout: String::new(),
            stderr: "dd: fsync: No space left on device\n".to_string(),
        };

        assert!(classify_completed_storage(
            ProcessOperation::Push,
            &result.args,
            &result,
        ));
    }

    #[test]
    fn failed_file_push_does_not_run_durability_flush() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(1, "", "remote write failed\n");
        let mut device = RealAdbDevice::with_executor("adb", Some("serial"), executor);

        assert!(device
            .push(Path::new("fixture.bin"), "/sdcard/fixture.bin", false)
            .is_err());
        assert_eq!(
            device.command_executor().operations(),
            [ProcessOperation::Push]
        );
    }

    #[test]
    fn directory_push_does_not_run_file_durability_flush() {
        let source = tempfile::tempdir().expect("temporary source directory should be available");
        let executor = FakeAdbCommandExecutor::default();
        let mut device = RealAdbDevice::with_executor("adb", Some("serial"), executor);

        device
            .push(source.path(), "/sdcard/fixture-dir", false)
            .expect("directory push should retain its existing behavior");
        assert_eq!(
            device.command_executor().operations(),
            [ProcessOperation::Push]
        );
    }

    #[test]
    fn file_push_durability_flush_keeps_timeout_precedence() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(0, "", "");
        executor.push_timed_out();
        let mut device = RealAdbDevice::with_executor("adb", Some("serial"), executor);

        assert!(device
            .push(Path::new("fixture.bin"), "/sdcard/fixture.bin", false)
            .is_err());
        assert!(matches!(
            device.take_last_error(),
            Some(AdbCommandError::TimedOut { .. })
        ));
        assert_eq!(
            device.command_executor().operations(),
            [ProcessOperation::Push, ProcessOperation::DeviceCopy]
        );
    }

    #[test]
    fn storage_classifier_rejects_unanchored_or_non_mutating_text() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(0, "echo: No space left on device\n", "");
        let mut runner = AdbCommandRunner::with_executor("adb", None, executor);
        assert!(runner
            .run(
                vec!["shell".to_string(), "getprop".to_string()],
                false,
                ProcessOperation::Probe,
            )
            .is_ok());

        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(1, "", "No space left on device\n");
        let mut runner = AdbCommandRunner::with_executor("adb", None, executor);
        assert!(runner
            .run(
                vec!["shell".to_string(), "true".to_string()],
                false,
                ProcessOperation::ShellMutation,
            )
            .is_ok());
    }

    #[test]
    fn generic_reviewed_command_echoes_cannot_create_storage_classification() {
        for (stdout, stderr) in [
            (
                "mkdir: /sdcard/phase6d6-marker: No space left on device\n",
                "",
            ),
            (
                "argument=/sdcard/phase6d6-marker\n",
                "No space left on device\n",
            ),
            ("prose: mkdir: ignored: No space left on device\n", ""),
        ] {
            let mut executor = FakeAdbCommandExecutor::default();
            executor.push_completed(1, stdout, stderr);
            let mut runner = AdbCommandRunner::with_executor("adb", None, executor);
            let result = runner.run(
                vec![
                    "shell".to_string(),
                    "printf".to_string(),
                    "%s".to_string(),
                    "mkdir: /sdcard/phase6d6-marker: No space left on device".to_string(),
                ],
                true,
                ProcessOperation::GenericFallback,
            );
            assert!(
                matches!(result, Err(AdbCommandError::CommandFailed { .. })),
                "generic command echo must remain ordinary failure: stdout={stdout:?} stderr={stderr:?}"
            );
        }
    }

    #[test]
    fn command_failure_diagnostic_is_preserved_internally_without_stdout_payload() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(17, "private stdout payload", "mkdir: Permission denied\n");
        let mut runner =
            AdbCommandRunner::with_executor("adb", Some("emulator-5554".into()), executor);

        let error = runner
            .run(
                vec![
                    "shell".to_string(),
                    "mkdir".to_string(),
                    "/data/user/0/com.emuchef.fixture/files/assets".to_string(),
                ],
                true,
                ProcessOperation::ShellMutation,
            )
            .expect_err("nonzero ADB result should be reported as a command failure");
        let expected_args = vec![
            "adb",
            "-s",
            "emulator-5554",
            "shell",
            "mkdir",
            "/data/user/0/com.emuchef.fixture/files/assets",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        let expected = "The ADB command failed (exit 17): adb -s emulator-5554 shell mkdir /data/user/0/com.emuchef.fixture/files/assets; stderr: mkdir: Permission denied";

        match &error {
            AdbCommandError::CommandFailed {
                args,
                returncode,
                stderr,
            } => {
                assert_eq!(args, &expected_args);
                assert_eq!(*returncode, 17);
                assert_eq!(stderr, "mkdir: Permission denied");
            }
            other => panic!("expected a structured command failure, got {other:?}"),
        }

        assert_eq!(error.to_string(), expected);
        let operation_error = crate::executor::map_adb_error(error);
        assert_eq!(
            operation_error.kind,
            crate::executor::DeviceOperationKind::CommandFailed
        );
        assert_eq!(operation_error.message, "The ADB command failed.");
        assert!(!operation_error.message.contains("emulator-5554"));
        assert!(!operation_error.message.contains("Permission denied"));
        assert!(!operation_error.message.contains("private stdout payload"));
    }

    #[test]
    fn command_failure_diagnostic_redacts_sensitive_values() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(19, "", "token=stderr-secret\n");
        let mut runner = AdbCommandRunner::with_executor("adb", None, executor);

        let error = runner
            .run(
                vec![
                    "shell".to_string(),
                    "echo".to_string(),
                    "--token=argument-secret".to_string(),
                ],
                true,
                ProcessOperation::ShellMutation,
            )
            .expect_err("nonzero ADB result should be reported as a command failure");
        let diagnostic = error.to_string();

        assert!(diagnostic.contains("--token=[REDACTED]"));
        assert!(diagnostic.contains("token=[REDACTED]"));
        assert!(!diagnostic.contains("argument-secret"));
        assert!(!diagnostic.contains("stderr-secret"));
    }

    #[test]
    fn timeout_and_transport_errors_keep_precedence_over_storage_text() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_timed_out();
        let mut runner = AdbCommandRunner::with_executor("adb", None, executor);
        assert!(matches!(
            runner.run(
                vec!["shell".to_string(), "true".to_string()],
                false,
                ProcessOperation::ShellMutation,
            ),
            Err(AdbCommandError::TimedOut { .. })
        ));

        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(1, "", "error: device offline\nNo space left on device\n");
        let mut runner = AdbCommandRunner::with_executor("adb", None, executor);
        assert!(matches!(
            runner.run(
                vec!["shell".to_string(), "true".to_string()],
                false,
                ProcessOperation::ShellMutation,
            ),
            Err(AdbCommandError::DeviceOffline)
        ));
    }

    #[test]
    fn unchecked_completed_transport_results_are_not_interpreted_as_false() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(1, "", "error: device offline");
        let mut runner = AdbCommandRunner::with_executor("adb", None, executor);
        let error = runner
            .run(
                vec!["shell".to_string(), "test".to_string()],
                false,
                ProcessOperation::Predicate,
            )
            .unwrap_err();
        assert_eq!(error, AdbCommandError::DeviceOffline);
    }

    #[test]
    fn root_probe_uses_the_same_completed_transport_classifier() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(1, "", "error: device unauthorized");
        assert_eq!(
            probe_root_typed(&mut executor, "adb", "reviewed-serial"),
            Err(AdbCommandError::DeviceUnauthorized)
        );
    }

    #[test]
    fn controlled_review_device_uses_the_fixed_su_zero_route() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(0, "uid=0(root) gid=0(root) context=u:r:su:s0\n", "");
        let mut device = RealAdbDevice::with_executor("adb", Some("serial"), executor);
        device.configure_root_shell_route(Some(RootShellRoute::SuZero));

        device
            .check_root()
            .expect("the fixed su 0 probe should verify UID 0");

        assert_eq!(
            device.command_executor().calls(),
            &[vec![
                "adb".to_string(),
                "-s".to_string(),
                "serial".to_string(),
                "shell".to_string(),
                "su".to_string(),
                "0".to_string(),
                "id".to_string(),
            ]]
        );
    }

    #[test]
    fn real_device_methods_select_specific_operation_classes_exhaustively() {
        use crate::owned_process::ProcessOperation;

        let executor = FakeAdbCommandExecutor::default();
        let mut device = RealAdbDevice::with_executor("adb", Some("serial"), executor);

        let _ = device.check_root();
        device.install_apk(Path::new("fixture.apk"), true).unwrap();
        device
            .push(Path::new("fixture.bin"), "/sdcard/fixture.bin", false)
            .unwrap();
        device.mkdir_p("/sdcard/fixture").unwrap();
        device.remove_file("/sdcard/fixture.bin").unwrap();
        device.remove_tree("/sdcard/fixture").unwrap();
        device
            .copy_on_device("/sdcard/source", "/sdcard/dest", true, false)
            .unwrap();
        let _ = device.package_installed("com.example.fixture").unwrap();
        let _ = device.path_exists("/sdcard/fixture").unwrap();
        let _ = device.path_is_dir("/sdcard/fixture").unwrap();
        device
            .launch_app("com.example.fixture", Some(".MainActivity"))
            .unwrap();
        device
            .force_stop_app_for_user("com.example.fixture", 0)
            .unwrap();

        assert_eq!(
            device.command_executor().operations(),
            [
                ProcessOperation::RootPreflight,
                ProcessOperation::Install,
                ProcessOperation::Push,
                ProcessOperation::DeviceCopy,
                ProcessOperation::ShellMutation,
                ProcessOperation::ShellMutation,
                ProcessOperation::ShellMutation,
                ProcessOperation::DeviceCopy,
                ProcessOperation::Predicate,
                ProcessOperation::Predicate,
                ProcessOperation::Predicate,
                ProcessOperation::Launch,
                ProcessOperation::ForceStop,
            ]
        );
        assert_eq!(
            device.command_executor().calls().last().unwrap(),
            &vec![
                "adb".to_string(),
                "-s".to_string(),
                "serial".to_string(),
                "shell".to_string(),
                "am".to_string(),
                "force-stop".to_string(),
                "--user".to_string(),
                "0".to_string(),
                "com.example.fixture".to_string(),
            ]
        );
    }

    #[test]
    fn precommit_process_queries_bind_the_selected_device_package_and_user() {
        let device = RealAdbDevice::with_executor(
            "adb",
            Some("serial-42"),
            FakeAdbCommandExecutor::default(),
        );

        let (package_query, process_query) =
            device.user_scoped_process_query_args("com.retroarch.aarch64", 10);

        assert_eq!(
            package_query,
            vec![
                "adb",
                "-s",
                "serial-42",
                "shell",
                "pm",
                "list",
                "packages",
                "-U",
                "--user",
                "10",
                "com.retroarch.aarch64",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
        );
        assert_eq!(
            process_query,
            vec![
                "adb",
                "-s",
                "serial-42",
                "shell",
                "ps",
                "-A",
                "-o",
                "UID,PID,NAME",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
        );
    }

    #[test]
    fn user_scoped_process_inspection_matches_the_reviewed_package_and_user_uid() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(0, "package:com.retroarch.aarch64 uid:10123\n", "");
        executor.push_completed(
            0,
            "UID PID NAME\n10123 42 com.retroarch.aarch64:playback\n",
            "",
        );
        let mut device = RealAdbDevice::with_executor("adb", None, executor);

        assert!(device
            .app_process_running_for_user("com.retroarch.aarch64", 0)
            .unwrap());
        assert_eq!(
            device.command_executor().calls(),
            &[
                vec![
                    "adb".to_string(),
                    "shell".to_string(),
                    "pm".to_string(),
                    "list".to_string(),
                    "packages".to_string(),
                    "-U".to_string(),
                    "--user".to_string(),
                    "0".to_string(),
                    "com.retroarch.aarch64".to_string(),
                ],
                vec![
                    "adb".to_string(),
                    "shell".to_string(),
                    "ps".to_string(),
                    "-A".to_string(),
                    "-o".to_string(),
                    "UID,PID,NAME".to_string(),
                ],
            ]
        );
    }

    #[test]
    fn user_scoped_process_inspection_ignores_the_same_package_for_another_user() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(0, "package:com.retroarch.aarch64 uid:110123\n", "");
        executor.push_completed(0, "UID PID NAME\n10123 42 com.retroarch.aarch64\n", "");
        let mut device = RealAdbDevice::with_executor("adb", None, executor);

        assert!(!device
            .app_process_running_for_user("com.retroarch.aarch64", 1)
            .unwrap());
    }

    #[test]
    fn user_scoped_process_inspection_rejects_incomplete_process_output() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(0, "package:com.retroarch.aarch64 uid:10123\n", "");
        executor.push_completed(0, "UID PID NAME\n10123 invalid\n", "");
        let mut device = RealAdbDevice::with_executor("adb", None, executor);

        assert!(device
            .app_process_running_for_user("com.retroarch.aarch64", 0)
            .is_err());
    }

    #[test]
    fn user_scoped_process_inspection_rejects_header_only_process_output() {
        assert!(
            process_table_contains_package("UID PID NAME\n", 10123, "com.retroarch.aarch64")
                .is_err()
        );
    }

    #[test]
    fn commit_refusal_queries_remote_status_only_before_commit_with_confirmed_cleanup() {
        let confirmed: Result<AdbCommandResult, AdbCommandError> =
            Err(AdbCommandError::ProcessFailed {
                kind: ProcessFailureKind::ProtocolCommitPreparation,
                cleanup: ProcessCleanup::Confirmed,
            });
        use super::super::CopyCommitConfigurationWriteOutcome;
        for (reason, outcome) in [
            (
                AppCommitBlockReason::Running,
                CopyCommitConfigurationWriteOutcome::AppStillRunning,
            ),
            (
                AppCommitBlockReason::Unverified,
                CopyCommitConfigurationWriteOutcome::AppStateUnverified,
            ),
        ] {
            assert!(confirmed_configuration_abort(
                &confirmed,
                Some(reason),
                || Ok(VerifiedOperationStatus::Aborted)
            ));
            assert_eq!(reason.outcome(), outcome);
        }

        let unexpected_query = || panic!("no status query for an unrelated or uncertain failure");
        assert!(!confirmed_configuration_abort(
            &confirmed,
            None,
            unexpected_query
        ));
        for (kind, cleanup) in [
            (ProcessFailureKind::ProtocolReady, ProcessCleanup::Uncertain),
            (
                ProcessFailureKind::ProtocolCommitPreparation,
                ProcessCleanup::Uncertain,
            ),
            (ProcessFailureKind::Cancelled, ProcessCleanup::Confirmed),
            (ProcessFailureKind::ProtocolWrite, ProcessCleanup::Confirmed),
        ] {
            let failure = Err(AdbCommandError::ProcessFailed { kind, cleanup });
            for reason in [None, Some(AppCommitBlockReason::Running)] {
                assert!(!confirmed_configuration_abort(
                    &failure,
                    reason,
                    unexpected_query
                ));
            }
        }
    }

    #[cfg(any(
        feature = "android-copy-commit-helper",
        restricted_execution_copy_commit_helper
    ))]
    #[test]
    fn configuration_commit_requires_matching_status_and_helper_output() {
        use super::super::{CopyCommitConfigurationWriteOutcome, CopyCommitRemoteOutcome};

        let root = "/storage/emulated/0/Android/data/com.retroarch.aarch64/files";
        let binding = serde_json::json!({
            "canonicalPath": root, "parentIdentity": "253:102", "selectedIdentity": "253:103"
        })
        .to_string();
        let source = "a".repeat(64);
        let original = "b".repeat(64);
        let package = "package:com.retroarch.aarch64 uid:10123\n";
        for action in ["create", "replace"] {
            let prior = if action == "create" {
                "absent 0".to_owned()
            } else {
                format!("{original} 9")
            };
            let abort = format!("STATUS 1 op-1 {action} aborted retroarch.cfg {source} 12 {prior} unknown 0 none none\n");
            let complete = format!("STATUS 1 op-1 {action} complete retroarch.cfg {source} 12 {prior} {source} 12 complete complete\n");
            let run = |running: bool, helper_exit: i32, stdout: &str, status: &str| {
                let mut executor = FakeAdbCommandExecutor::default();
                let ready_seen = stdout.starts_with("READY op-1\n");
                let binding_probes = [
                    "2000",
                    "/storage/self/primary",
                    "/storage/emulated/0",
                    root,
                    "253:102",
                    "253:103",
                ];
                for output in binding_probes.into_iter().chain([
                    "uid=0(root) gid=0(root) context=u:r:su:s0\n",
                    package,
                    "UID PID NAME\n1000 7 system_server\n",
                ]) {
                    executor.push_completed(0, output, "");
                }
                executor.push_completed(helper_exit, stdout, "");
                if ready_seen {
                    executor.push_completed(0, package, "");
                    let table = if running {
                        "UID PID NAME\n10123 42 com.retroarch.aarch64\n"
                    } else {
                        "UID PID NAME\n1000 7 system_server\n"
                    };
                    executor.push_completed(0, table, "");
                }
                for output in binding_probes {
                    executor.push_completed(0, output, "");
                }
                executor.push_completed(i32::from(status.is_empty()), status, "");
                let mut device = RealAdbDevice::with_executor("fake-adb", Some("serial"), executor);
                device.configure_root_authority(true);
                let mut dispatched = false;
                let mut terminal = Vec::new();
                let mut before = || {
                    dispatched = true;
                    Ok(())
                };
                let mut after = |outcome| {
                    terminal.push(outcome);
                    Ok(())
                };
                let result = if action == "create" {
                    device.copy_commit_create_file_exclusive(
                        root,
                        &binding,
                        "/stage",
                        "/stage/helper",
                        "retroarch.cfg",
                        "com.retroarch.aarch64",
                        0,
                        "absent",
                        &source,
                        12,
                        "op-1",
                        &mut before,
                        &mut after,
                    )
                } else {
                    device.copy_commit_replace_retroarch_config(
                        root,
                        &binding,
                        "/stage",
                        "/stage/helper",
                        "retroarch.cfg",
                        "com.retroarch.aarch64",
                        0,
                        &original,
                        9,
                        &source,
                        12,
                        "op-1",
                        &mut before,
                        &mut after,
                    )
                };
                let executor = device.command_executor();
                assert!(dispatched, "{action}: {result:?}");
                assert_eq!(
                    executor.ready_commit_frames().is_empty(),
                    running || !ready_seen
                );
                assert!(
                    executor
                        .calls()
                        .last()
                        .unwrap()
                        .last()
                        .unwrap()
                        .ends_with("operation-status op-1 v1"),
                    "{action}: {result:?}"
                );
                (result, terminal)
            };
            for status in [
                abort.clone(),
                abort.replace("op-1", "op-2"),
                abort.replace(" 12 ", " 13 "),
                abort.replace(&prior, "other 9"),
                abort.replace("aborted", "ready"),
                abort.replace("aborted", "commit_pending"),
                abort
                    .replace("aborted", "failed")
                    .replace("none none", "unknown unknown"),
                complete.clone(),
                String::new(),
            ] {
                let (result, terminal) =
                    run(false, if action == "create" { 10 } else { 1 }, "", &status);
                assert_eq!(
                    result,
                    Err(AdbCommandError::ProcessFailed {
                        kind: ProcessFailureKind::ProtocolReady,
                        cleanup: ProcessCleanup::Confirmed,
                    })
                );
                if status == abort {
                    assert_eq!(terminal, [CopyCommitRemoteOutcome::AbortedBeforeWrite]);
                } else {
                    assert!(terminal.is_empty());
                }
                let (result, terminal) = run(true, 0, "READY op-1\n", &status);
                if status == abort {
                    assert_eq!(terminal, [CopyCommitRemoteOutcome::AbortedBeforeWrite]);
                    assert_eq!(
                        result,
                        Ok(CopyCommitConfigurationWriteOutcome::AppStillRunning)
                    );
                } else {
                    assert!(terminal.is_empty());
                    assert_eq!(
                        result,
                        Err(AdbCommandError::ProcessFailed {
                            kind: ProcessFailureKind::ProtocolCommitPreparation,
                            cleanup: ProcessCleanup::Confirmed,
                        })
                    );
                }
            }
            let (marker, expected) = if action == "create" {
                (
                    "CREATED",
                    CopyCommitConfigurationWriteOutcome::CreatedVerified {
                        sha256: source.clone(),
                        byte_length: 12,
                    },
                )
            } else {
                (
                    "REPLACED",
                    CopyCommitConfigurationWriteOutcome::ReplacedVerified {
                        sha256: source.clone(),
                        byte_length: 12,
                    },
                )
            };
            let output =
                format!("READY op-1\n{marker} 12 {source} write=complete flush=complete\n");
            let (result, terminal) = run(false, 0, &output, &complete);
            assert_eq!(terminal, [CopyCommitRemoteOutcome::VerifiedWrite]);
            assert_eq!(result, Ok(expected));
            let ready = "READY op-1\n";
            let (result, terminal) = run(false, 1, ready, &abort);
            assert!(matches!(result, Err(AdbCommandError::CommandFailed { .. })));
            assert_eq!(terminal, [CopyCommitRemoteOutcome::AbortedBeforeWrite]);
            let (result, terminal) = run(false, 10, ready, &abort);
            if action == "create" {
                assert_eq!(
                    result,
                    Ok(CopyCommitConfigurationWriteOutcome::TargetAlreadyExists)
                );
                assert_eq!(terminal, [CopyCommitRemoteOutcome::AbortedBeforeWrite]);
            } else {
                assert!(result.is_err() && terminal.is_empty());
            }
            let partial = abort
                .replace("aborted", "failed")
                .replace("none none", "unknown unknown");
            let (result, terminal) = run(
                false,
                if action == "create" { 12 } else { 1 },
                ready,
                &partial,
            );
            assert_eq!(
                result,
                Ok(CopyCommitConfigurationWriteOutcome::PartialWriteTerminal)
            );
            assert_eq!(terminal, [CopyCommitRemoteOutcome::PartialWriteTerminal]);
            for (code, stdout, status) in [
                (0, output.as_str(), &abort),
                (0, ready, &abort),
                (1, &output, &abort),
                (11, ready, &abort),
                (12, ready, &abort),
                (1, &output, &complete),
                (0, &output, &partial),
            ] {
                let (result, terminal) = run(false, code, stdout, status);
                assert!(
                    result.is_err() && terminal.is_empty(),
                    "{action} {code}: {terminal:?}"
                );
            }
            for malformed in [output.replace(" 12 ", " 13 "), format!("{output}extra\n")] {
                let (result, terminal) = run(false, 0, &malformed, &complete);
                assert!(result.is_err() && terminal.is_empty());
            }
            let (result, terminal) = run(false, 0, &output, &complete.replace("op-1", "op-2"));
            assert!(result.is_err() && terminal.is_empty());
        }
    }

    #[test]
    fn ready_commit_aborts_when_reviewed_app_relaunches_after_helper_ready() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(0, "READY operation-1\n", "");
        executor.push_completed(0, "package:com.retroarch.aarch64 uid:10123\n", "");
        executor.push_completed(0, "UID PID NAME\n10123 42 com.retroarch.aarch64\n", "");
        let package_args = vec![
            "adb".to_string(),
            "-s".to_string(),
            "serial".to_string(),
            "shell".to_string(),
            "pm".to_string(),
            "list".to_string(),
            "packages".to_string(),
            "-U".to_string(),
            "--user".to_string(),
            "0".to_string(),
            "com.retroarch.aarch64".to_string(),
        ];
        let process_args = vec![
            "adb".to_string(),
            "-s".to_string(),
            "serial".to_string(),
            "shell".to_string(),
            "ps".to_string(),
            "-A".to_string(),
            "-o".to_string(),
            "UID,PID,NAME".to_string(),
        ];
        let mut before_commit = |runner: &mut dyn AdbCommandExecutor| {
            require_app_stopped_for_user_before_commit(
                runner,
                &package_args,
                &process_args,
                "com.retroarch.aarch64",
            )
            .map_err(|reason| reason.message().to_string())
        };

        let result = executor.run_for_with_ready_commit(
            &["adb".to_string()],
            ProcessOperation::ShellMutation,
            b"READY operation-1\n",
            b"COMMIT operation-1\n",
            &mut before_commit,
        );

        assert!(result.is_err());
        assert!(executor.ready_commit_frames.is_empty());
        assert_eq!(executor.calls.len(), 3);
        assert_eq!(executor.calls[1], package_args);
        assert_eq!(executor.calls[2], process_args);
        assert_eq!(executor.operations[1], ProcessOperation::Predicate);
        assert_eq!(executor.operations[2], ProcessOperation::Predicate);
    }

    #[test]
    fn user_scoped_process_inspection_rejects_reused_pids_and_extra_columns() {
        let reused_pid = concat!(
            "UID PID NAME\n",
            "10123 42 com.retroarch.aarch64\n",
            "10123 42 com.other.application\n",
        );
        assert!(
            process_table_contains_package(reused_pid, 10123, "com.retroarch.aarch64").is_err()
        );

        assert!(process_table_contains_package(
            "UID PID NAME\n10123 42 com.retroarch.aarch64 unexpected\n",
            10123,
            "com.retroarch.aarch64"
        )
        .is_err());
    }

    #[test]
    fn launcher_resolution_and_fallback_stay_in_the_launch_class() {
        use crate::owned_process::ProcessOperation;

        let executor = FakeAdbCommandExecutor::default();
        let mut device = RealAdbDevice::with_executor("adb", Some("serial"), executor);

        device.launch_app("com.example.fixture", None).unwrap();

        assert_eq!(
            device.command_executor().operations(),
            [
                ProcessOperation::Launch,
                ProcessOperation::Launch,
                ProcessOperation::Launch,
            ]
        );
    }

    fn push_restricted_identity(
        executor: &mut FakeAdbCommandExecutor,
        uid: &str,
        context: &str,
        adbd_root: &str,
    ) {
        executor.push_completed(0, uid, "");
        executor.push_completed(0, context, "");
        executor.push_completed(0, adbd_root, "");
    }

    const RESTRICTED_STREAM_IDENTITY_DOMAIN: &str = "emuchef-restricted-file-stream-identity-v1";

    fn test_restricted_stream_identity_digest(android_id: &str, build_fingerprint: &str) -> String {
        let material =
            format!("{RESTRICTED_STREAM_IDENTITY_DOMAIN}\n{android_id}\n{build_fingerprint}");
        crate::runtime_configuration::sha256_hex(material.as_bytes())
    }

    fn complete_identity_getprop(build_fingerprint: &str) -> String {
        format!(
            "[ro.product.manufacturer]: [acme]\n\
             [ro.product.brand]: [acme]\n\
             [ro.product.model]: [Pocket S]\n\
             [ro.product.name]: [pocket]\n\
             [ro.product.device]: [pocket]\n\
             [ro.product.board]: [board]\n\
             [ro.hardware]: [hardware]\n\
             [ro.build.version.sdk]: [33]\n\
             [ro.product.cpu.abilist]: [arm64-v8a]\n\
             [ro.build.fingerprint]: [{build_fingerprint}]\n"
        )
    }

    fn push_identity_samples(
        executor: &mut FakeAdbCommandExecutor,
        android_id: &str,
        build_fingerprint: &str,
    ) {
        let getprop = complete_identity_getprop(build_fingerprint);
        for _ in 0..2 {
            executor.push_completed(0, &getprop, "");
            executor.push_completed(0, &format!("{android_id}\n"), "");
        }
    }

    fn reviewed_target(serial: &str) -> TargetDeviceBinding {
        TargetDeviceBinding {
            serial: serial.to_string(),
            manufacturer: Some("acme".to_string()),
            model: Some("Pocket S".to_string()),
            android_api_level: Some(33),
        }
    }

    #[cfg(unix)]
    fn write_test_executable(path: &Path, contents: &str) {
        use std::os::unix::fs::PermissionsExt;

        std::fs::write(path, contents).expect("fake shell utility should be written");
        let mut permissions = std::fs::metadata(path)
            .expect("fake shell utility metadata should be readable")
            .permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(path, permissions)
            .expect("fake shell utility should be executable");
    }

    #[cfg(unix)]
    #[derive(Debug)]
    struct ShellExecutingAdbCommandExecutor {
        scripted: FakeAdbCommandExecutor,
        path: std::ffi::OsString,
    }

    #[cfg(unix)]
    impl AdbCommandExecutor for ShellExecutingAdbCommandExecutor {
        fn run_for(
            &mut self,
            args: &[String],
            operation: ProcessOperation,
        ) -> Result<AdbCommandResult, AdbCommandError> {
            self.scripted.run_for(args, operation)
        }

        fn run_for_with_stdin_file(
            &mut self,
            args: &[String],
            operation: ProcessOperation,
            stdin: File,
        ) -> Result<AdbCommandResult, AdbCommandError> {
            use std::process::{Command, Stdio};

            self.scripted.calls.push(args.to_vec());
            self.scripted.operations.push(operation);
            let shell_command = args.last().ok_or_else(|| {
                AdbCommandError::Resolution("fake shell command is missing".to_string())
            })?;
            let output = Command::new("/bin/sh")
                .arg("-c")
                .arg(shell_command)
                .env("PATH", &self.path)
                .stdin(Stdio::from(stdin))
                .output()
                .map_err(|_| {
                    AdbCommandError::Resolution("fake shell could not be started".to_string())
                })?;
            Ok(AdbCommandResult {
                args: args.to_vec(),
                returncode: output.status.code().unwrap_or(125),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            })
        }
    }

    #[test]
    fn restricted_execution_rejects_root_or_unverified_shell_identity_before_effects() {
        let mut executor = FakeAdbCommandExecutor::default();
        push_restricted_identity(&mut executor, "0\n", "u:r:shell:s0\n", "0\n");
        let mut device = RealAdbDevice::with_executor("adb", Some("serial"), executor);
        device.configure_restricted_execution(true);

        assert!(device.mkdir_p("/storage/fixture").is_err());
        assert_eq!(device.command_executor().calls().len(), 1);
        assert_eq!(
            device.take_last_error(),
            Some(AdbCommandError::RestrictedExecutionIdentityUnverified {
                phase: IdentityCheckPhase::PreOperation,
            })
        );
    }

    #[test]
    fn restricted_shell_effect_checks_identity_in_the_same_invocation() {
        let mut executor = FakeAdbCommandExecutor::default();
        push_restricted_identity(&mut executor, "2000\n", "u:r:shell:s0\n", "0\n");
        executor.push_completed(0, "", "");
        push_restricted_identity(&mut executor, "2000\n", "u:r:shell:s0\n", "0\n");
        let mut device = RealAdbDevice::with_executor("adb", Some("serial"), executor);
        device.configure_restricted_execution(true);

        device.mkdir_p("/storage/fixture").unwrap();

        let command = device.command_executor().calls()[3][4].as_str();
        assert!(command.contains("id -u"));
        assert!(command.contains("id -Z"));
        assert!(command.contains("getprop service.adb.root"));
        assert!(command.contains("mkdir -p /storage/fixture"));
    }

    #[test]
    fn restricted_execution_accepts_secure_default_daemon_at_host_checks() {
        let mut executor = FakeAdbCommandExecutor::default();
        push_restricted_identity(&mut executor, "2000\n", "u:r:shell:s0\n", "\n");
        executor.push_completed(0, "1\n", "");
        executor.push_completed(0, "", "");
        push_restricted_identity(&mut executor, "2000\n", "u:r:shell:s0\n", "\n");
        executor.push_completed(0, "1\n", "");
        let mut device = RealAdbDevice::with_executor("adb", Some("serial"), executor);
        device.configure_restricted_execution(true);

        device.mkdir_p("/storage/fixture").unwrap();

        let calls = device.command_executor().calls();
        assert_eq!(calls.len(), 9);
        assert_eq!(calls[3][4], "getprop ro.secure");
        assert!(calls[4][4].contains("mkdir -p /storage/fixture"));
        assert_eq!(calls[8][4], "getprop ro.secure");
    }

    #[test]
    fn restricted_execution_rejects_lost_daemon_privilege_proof_after_effect() {
        for (adbd_root, secure) in [("1\n", None), ("\n", Some("0\n"))] {
            let mut executor = FakeAdbCommandExecutor::default();
            push_restricted_identity(&mut executor, "2000\n", "u:r:shell:s0\n", "\n");
            executor.push_completed(0, "1\n", "");
            executor.push_completed(0, "", "");
            push_restricted_identity(&mut executor, "2000\n", "u:r:shell:s0\n", adbd_root);
            if let Some(secure) = secure {
                executor.push_completed(0, secure, "");
            }
            let mut device = RealAdbDevice::with_executor("adb", Some("serial"), executor);
            device.configure_restricted_execution(true);

            assert!(device.mkdir_p("/storage/fixture").is_err());
            assert_eq!(
                device.take_last_error(),
                Some(AdbCommandError::RestrictedExecutionIdentityUnverified {
                    phase: IdentityCheckPhase::PostOperation,
                })
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn restricted_shell_effect_requires_proven_unprivileged_daemon() {
        use std::process::Command;

        let bin = tempfile::tempdir().unwrap();
        write_test_executable(
            &bin.path().join("id"),
            "#!/bin/sh\ncase \"$1\" in -u) echo 2000;; -Z) echo u:r:shell:s0;; esac\n",
        );
        write_test_executable(
            &bin.path().join("su"),
            "#!/bin/sh\nprintf 'unexpected su invocation\\n' >&2; exit 1\n",
        );
        write_test_executable(
            &bin.path().join("getprop"),
            "#!/bin/sh\ncase \"$1\" in\nservice.adb.root) printf '%s\\n' \"$TEST_ADBD_ROOT\"; exit \"$TEST_ADBD_STATUS\";;\nro.secure) printf '%s\\n' \"$TEST_RO_SECURE\"; exit \"$TEST_SECURE_STATUS\";;\n*) exit 1;;\nesac\n",
        );
        let command = guard_restricted_shell_identity("printf '%s\\n' effect");
        for (adbd_root, adbd_status, secure, secure_status, allowed) in [
            ("0", "0", "", "1", true),
            ("", "0", "1", "0", true),
            ("", "0", "", "0", false),
            ("", "0", "0", "0", false),
            ("1", "0", "1", "0", false),
            (" 0", "0", "1", "0", false),
            ("0", "1", "1", "0", false),
            ("", "1", "1", "0", false),
            ("", "0", "1", "1", false),
        ] {
            let output = Command::new("/bin/sh")
                .args(["-c", &command])
                .env("PATH", bin.path())
                .env("TEST_ADBD_ROOT", adbd_root)
                .env("TEST_ADBD_STATUS", adbd_status)
                .env("TEST_RO_SECURE", secure)
                .env("TEST_SECURE_STATUS", secure_status)
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(if allowed { 0 } else { 125 }),
                "daemon root={adbd_root:?} ({adbd_status}), ro.secure={secure:?} ({secure_status})"
            );
            if allowed {
                assert_eq!(output.stdout, b"effect\n");
                assert!(output.stderr.is_empty());
            } else {
                assert!(output.stdout.is_empty());
                assert_eq!(
                    String::from_utf8_lossy(&output.stderr).trim_end(),
                    RESTRICTED_IDENTITY_FAILURE_MARKER
                );
            }
        }
    }

    #[test]
    fn restricted_execution_denies_privileged_paths_without_running_the_effect() {
        let mut executor = FakeAdbCommandExecutor::default();
        push_restricted_identity(&mut executor, "2000\n", "u:r:shell:s0\n", "0\n");
        let mut device = RealAdbDevice::with_executor("adb", Some("serial"), executor);
        device.configure_restricted_execution(true);

        assert!(device
            .copy_on_device("/storage/source", "/data/data/example/file", false, false)
            .is_err());
        assert_eq!(device.command_executor().calls().len(), 3);
        assert_eq!(
            device.take_last_error(),
            Some(AdbCommandError::RestrictedExecutionPrivilegedEffectDenied)
        );
    }

    #[test]
    fn restricted_execution_rejects_embedded_private_paths_and_root_commands() {
        let mut executor = FakeAdbCommandExecutor::default();
        push_restricted_identity(&mut executor, "2000\n", "u:r:shell:s0\n", "0\n");
        let mut device = RealAdbDevice::with_executor("adb", Some("serial"), executor);
        device.configure_restricted_execution(true);

        assert_eq!(
            device.run_shell_with_privilege_unchecked(
                vec!["dd".to_string(), "of=/data/data/example/file".to_string()],
                true,
                false,
                ProcessOperation::DeviceCopy,
            ),
            Err(AdbCommandError::RestrictedExecutionPrivilegedEffectDenied)
        );
        assert_eq!(
            device.run_shell_with_privilege_unchecked(
                vec!["su".to_string(), "-c".to_string(), "id".to_string()],
                true,
                false,
                ProcessOperation::ShellMutation,
            ),
            Err(AdbCommandError::RestrictedExecutionPrivilegedEffectDenied)
        );
        assert_eq!(device.command_executor().calls().len(), 0);
    }

    #[test]
    fn restricted_execution_denies_adb_push_to_app_private_storage() {
        let mut executor = FakeAdbCommandExecutor::default();
        push_restricted_identity(&mut executor, "2000\n", "u:r:shell:s0\n", "0\n");
        let mut device = RealAdbDevice::with_executor("adb", Some("serial"), executor);
        device.configure_restricted_execution(true);

        assert!(device
            .push(Path::new("/tmp/source"), "/data/data/example/file", false)
            .is_err());
        assert_eq!(device.command_executor().calls().len(), 3);
        assert_eq!(
            device.take_last_error(),
            Some(AdbCommandError::RestrictedExecutionPrivilegedEffectDenied)
        );
    }

    #[test]
    fn restricted_execution_streams_copy_files_through_the_guarded_shell_identity() {
        use std::io::Write;

        let payload = b"reviewed BIOS staging bytes";
        let mut source = tempfile::NamedTempFile::new().unwrap();
        source.write_all(payload).unwrap();
        source.flush().unwrap();

        let mut executor = FakeAdbCommandExecutor::default();
        push_identity_samples(&mut executor, "a1b2", "Build-Fingerprint-A");
        push_restricted_identity(&mut executor, "2000\n", "u:r:shell:s0\n", "0\n");
        executor.push_completed(0, "", "");
        push_restricted_identity(&mut executor, "2000\n", "u:r:shell:s0\n", "0\n");
        push_identity_samples(&mut executor, "a1b2", "Build-Fingerprint-A");
        let mut device = RealAdbDevice::with_executor("adb", Some("serial"), executor);
        device.configure_identity_guard(Some(&reviewed_target("serial")));
        device.configure_restricted_execution(true);
        let destination = "/storage/emulated/0/EmuChef's data/firmware.bin";

        device
            .push(source.path(), destination, false)
            .expect("the shell-guarded file stream should preserve ordinary copy staging");

        assert_eq!(device.command_executor().calls().len(), 15);
        assert_eq!(
            device.command_executor().stdin_contents(),
            &[payload.to_vec()]
        );
        assert_eq!(
            device.command_executor().operations()[7],
            ProcessOperation::Push
        );
        let transfer = &device.command_executor().calls()[7];
        assert_eq!(
            &transfer[..4],
            &[
                "adb".to_string(),
                "-s".to_string(),
                "serial".to_string(),
                "shell".to_string(),
            ]
        );
        let command = transfer[4].as_str();
        assert!(command.contains("id -u"));
        assert!(command.contains("id -Z"));
        assert!(command.contains("getprop service.adb.root"));
        assert!(command.contains("settings get secure android_id"));
        assert!(command.contains("getprop ro.build.fingerprint"));
        assert!(command.contains("sha256sum"));
        let quoted_destination = shell_quote(destination);
        let cat_position = command.find(&format!("cat > {quoted_destination}"));
        let digest_position = command.find("sha256sum");
        assert!(digest_position < cat_position);
        assert!(
            command.contains(&shell_quote(&test_restricted_stream_identity_digest(
                "a1b2",
                "Build-Fingerprint-A"
            )))
        );
        assert!(!command.contains("a1b2"));
    }

    #[cfg(unix)]
    #[test]
    fn restricted_stream_rejects_same_serial_reselection_before_overwriting_target() {
        let temporary = tempfile::tempdir().unwrap();
        let fake_tools = temporary.path().join("fake-tools");
        std::fs::create_dir(&fake_tools).unwrap();
        write_test_executable(
            &fake_tools.join("id"),
            "#!/bin/sh\ncase \"$1\" in\n-u) printf '2000\\n' ;;\n-Z) printf 'u:r:shell:s0\\n' ;;\n*) exit 1 ;;\nesac\n",
        );
        write_test_executable(
            &fake_tools.join("getprop"),
            "#!/bin/sh\ncase \"$1\" in\nservice.adb.root) printf '0\\n' ;;\nro.build.fingerprint) printf '  Build-Fingerprint-B  \\n' ;;\n*) exit 1 ;;\nesac\n",
        );
        write_test_executable(
            &fake_tools.join("settings"),
            "#!/bin/sh\nprintf '  B2B2  \\n'\n",
        );
        write_test_executable(&fake_tools.join("dd"), "#!/bin/sh\nexit 0\n");

        let swapped_android_id = "b2b2";
        let swapped_fingerprint = "Build-Fingerprint-B";
        let expected_hash_input = format!(
            "{RESTRICTED_STREAM_IDENTITY_DOMAIN}\n{swapped_android_id}\n{swapped_fingerprint}"
        );
        let swapped_digest =
            test_restricted_stream_identity_digest(swapped_android_id, swapped_fingerprint);
        let observed_hash_input = temporary.path().join("observed-identity-input");
        write_test_executable(
            &fake_tools.join("sha256sum"),
            &format!(
                "#!/bin/sh\nactual=$(cat)\n[ \"$actual\" = {} ] || exit 1\nprintf '%s' \"$actual\" > {}\nprintf '%s  -\\n' {}\n",
                shell_quote(&expected_hash_input),
                shell_quote(&observed_hash_input.to_string_lossy()),
                shell_quote(&swapped_digest),
            ),
        );

        let original_path = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(
            std::iter::once(fake_tools.clone()).chain(std::env::split_paths(&original_path)),
        )
        .expect("fake shell PATH should be valid");

        let source = temporary.path().join("source.bin");
        let payload = b"reviewed file bytes";
        std::fs::write(&source, payload).unwrap();
        let destination = temporary.path().join("remote target.bin");
        let original_target = b"existing target bytes";
        std::fs::write(&destination, original_target).unwrap();

        let mut scripted = FakeAdbCommandExecutor::default();
        push_identity_samples(&mut scripted, "a1b2", "Build-Fingerprint-A");
        push_restricted_identity(&mut scripted, "2000\n", "u:r:shell:s0\n", "0\n");
        push_restricted_identity(&mut scripted, "2000\n", "u:r:shell:s0\n", "0\n");
        push_identity_samples(&mut scripted, "a1b2", "Build-Fingerprint-A");
        let executor = ShellExecutingAdbCommandExecutor { scripted, path };
        let mut device = RealAdbDevice::with_executor("adb", Some("serial-a"), executor);
        device.configure_identity_guard(Some(&reviewed_target("serial-a")));
        device.configure_restricted_execution(true);

        let result = device.push(&source, &destination.to_string_lossy(), false);

        assert!(
            result.is_err(),
            "the same serial must not authorize a stream to a different device identity"
        );
        assert_eq!(
            device.take_last_error(),
            Some(AdbCommandError::RestrictedExecutionIdentityUnverified {
                phase: IdentityCheckPhase::PreOperation,
            })
        );
        assert_eq!(
            std::fs::read_to_string(&observed_hash_input).unwrap(),
            expected_hash_input
        );
        assert_eq!(std::fs::read(&destination).unwrap(), original_target);

        let transfer = device
            .command_executor()
            .scripted
            .calls()
            .last()
            .expect("stream command should use the same configured serial");
        assert_eq!(&transfer[1..3], &["-s", "serial-a"]);
        let command = transfer.last().unwrap();
        assert!(command.contains("settings get secure android_id"));
        assert!(command.contains("getprop ro.build.fingerprint"));
        assert!(command.contains("sha256sum"));
        assert!(command.find("sha256sum") < command.find("cat >"));
        assert!(
            command.contains(&shell_quote(&test_restricted_stream_identity_digest(
                "a1b2",
                "Build-Fingerprint-A"
            )))
        );
        assert!(!command.contains("a1b2"));
        assert!(!command.contains("b2b2"));
    }

    #[test]
    fn restricted_stream_denies_missing_identity_baseline_before_adb_write() {
        use std::io::Write;

        let mut source = tempfile::NamedTempFile::new().unwrap();
        source.write_all(b"reviewed bytes").unwrap();
        source.flush().unwrap();

        let mut executor = FakeAdbCommandExecutor::default();
        push_restricted_identity(&mut executor, "2000\n", "u:r:shell:s0\n", "0\n");
        let mut device = RealAdbDevice::with_executor("adb", Some("serial"), executor);
        device.configure_restricted_execution(true);

        assert!(device
            .push(source.path(), "/storage/emulated/0/fixture.bin", false)
            .is_err());
        assert_eq!(device.command_executor().calls().len(), 3);
        assert!(device.command_executor().stdin_contents().is_empty());
        assert_eq!(
            device.take_last_error(),
            Some(AdbCommandError::DeviceIdentityUnverified {
                phase: IdentityCheckPhase::PreOperation,
            })
        );
    }

    #[test]
    fn restricted_execution_preserves_the_android_install_service_route() {
        let mut executor = FakeAdbCommandExecutor::default();
        push_restricted_identity(&mut executor, "2000\n", "u:r:shell:s0\n", "0\n");
        executor.push_completed(0, "Success\n", "");
        push_restricted_identity(&mut executor, "2000\n", "u:r:shell:s0\n", "0\n");
        let mut device = RealAdbDevice::with_executor("adb", Some("serial"), executor);
        device.configure_restricted_execution(true);

        device
            .install_apk(Path::new("fixture.apk"), false)
            .expect("restricted APK installation should keep the ordinary install service");

        assert_eq!(device.command_executor().calls().len(), 7);
        assert_eq!(
            device.command_executor().calls()[3],
            vec![
                "adb".to_string(),
                "-s".to_string(),
                "serial".to_string(),
                "install".to_string(),
                "fixture.apk".to_string(),
            ]
        );
        assert_eq!(
            device.command_executor().operations()[3],
            ProcessOperation::Install
        );
    }

    #[cfg(any(
        feature = "android-copy-commit-helper",
        restricted_execution_copy_commit_helper
    ))]
    #[test]
    fn restricted_copy_commit_helper_uses_the_same_guarded_file_stream() {
        let mut executor = FakeAdbCommandExecutor::default();
        push_identity_samples(&mut executor, "a1b2", "Build-Fingerprint-A");
        push_restricted_identity(&mut executor, "2000\n", "u:r:shell:s0\n", "0\n");
        executor.push_completed(0, "arm64-v8a\n", "");
        executor.push_completed(0, "", "");
        executor.push_completed(0, "", "");
        push_restricted_identity(&mut executor, "2000\n", "u:r:shell:s0\n", "0\n");
        push_identity_samples(&mut executor, "a1b2", "Build-Fingerprint-A");
        let mut device = RealAdbDevice::with_executor("adb", Some("serial"), executor);
        device.configure_identity_guard(Some(&reviewed_target("serial")));
        device.configure_restricted_execution(true);
        let stage_root = "/storage/emulated/0/.emuchef-stage-test";
        let helper_path = "/storage/emulated/0/.emuchef-stage-test-helper";

        device
            .copy_commit_prepare_mutation_helper(stage_root, helper_path)
            .expect("the copy helper should stage through the restricted file stream");

        assert_eq!(device.command_executor().calls().len(), 17);
        assert_eq!(device.command_executor().stdin_contents().len(), 1);
        assert!(!device.command_executor().stdin_contents()[0].is_empty());
        let transfer = &device.command_executor().calls()[8];
        assert_eq!(transfer[3], "shell");
        let command = transfer[4].as_str();
        assert!(command.contains("id -u"));
        assert!(command.contains("settings get secure android_id"));
        assert!(command.contains("getprop ro.build.fingerprint"));
        assert!(command.contains("sha256sum"));
        assert!(command.contains(&format!("cat > {}", shell_quote(helper_path))));
        assert!(command.find("sha256sum") < command.find("cat >"));
        assert_eq!(
            device.command_executor().operations()[8],
            ProcessOperation::Push
        );
    }

    #[test]
    fn restricted_execution_reports_a_shell_identity_change_after_a_mutation() {
        let mut executor = FakeAdbCommandExecutor::default();
        push_restricted_identity(&mut executor, "2000\n", "u:r:shell:s0\n", "0\n");
        executor.push_completed(0, "", "");
        push_restricted_identity(&mut executor, "0\n", "u:r:shell:s0\n", "0\n");
        let mut device = RealAdbDevice::with_executor("adb", Some("serial"), executor);
        device.configure_restricted_execution(true);

        assert!(device.mkdir_p("/storage/fixture").is_err());
        assert_eq!(
            device.take_last_error(),
            Some(AdbCommandError::RestrictedExecutionIdentityUnverified {
                phase: IdentityCheckPhase::PostOperation,
            })
        );
    }
}
