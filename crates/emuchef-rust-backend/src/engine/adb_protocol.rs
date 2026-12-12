//! Direct ADB server protocol support for Engine-owned ROM operations.

use std::io::{self, Read, Write};

/// Caps shell commands before the ADB service prefix is added.
pub(super) const MAX_ADB_SHELL_COMMAND_BYTES: usize = 16 * 1024;
const MAX_ADB_SERVICE_BYTES: usize = MAX_ADB_SHELL_COMMAND_BYTES + "shell,v2,raw:".len();
const MAX_SHELL_PACKET_BYTES: usize = 1024 * 1024;
const MAX_MUTATION_AUTHORITY_BYTES: usize = 2048;
const MAX_REMOTE_DIAGNOSTIC_BYTES: usize = 128;

#[derive(Debug)]
pub(super) enum AdbProtocolError {
    InvalidService,
    InvalidTransport,
    TransportUnavailable,
    AmbiguousTransport,
    ShellV2Unavailable,
    MutationAuthorityMismatch,
    ServerIdentityUnavailable,
    Cancelled,
    ServiceRejected,
    MalformedProtocol,
    RemoteCommandExitedBeforeAuthority { exit_code: i32, stderr: Vec<u8> },
    RemoteCommandExitedBeforeReady { exit_code: i32, stderr: Vec<u8> },
    OutputLimitExceeded,
    Io(io::Error),
}

impl std::fmt::Display for AdbProtocolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::InvalidService => "ADB service request is invalid",
            Self::InvalidTransport => "ADB transport listing is malformed",
            Self::TransportUnavailable => "the reviewed ADB transport is unavailable",
            Self::AmbiguousTransport => "the ADB transport identity is ambiguous",
            Self::ShellV2Unavailable => "the selected Android transport lacks shell-v2",
            Self::MutationAuthorityMismatch => {
                "the mutation service did not prove the reviewed device and shell authority"
            }
            Self::ServerIdentityUnavailable => {
                "the connected ADB server process identity could not be established"
            }
            Self::Cancelled => "the ADB operation was cancelled",
            Self::ServiceRejected => "the ADB server rejected the requested service",
            Self::MalformedProtocol => "the ADB server returned malformed protocol data",
            Self::RemoteCommandExitedBeforeAuthority { exit_code, stderr } => {
                return formatter.write_str(&format_remote_command_failure(
                    "ADB mutation service exited before proving authority",
                    *exit_code,
                    stderr,
                ));
            }
            Self::RemoteCommandExitedBeforeReady { exit_code, stderr } => {
                return formatter.write_str(&format_remote_command_failure(
                    "ADB mutation service exited before READY",
                    *exit_code,
                    stderr,
                ));
            }
            Self::OutputLimitExceeded => "the ADB service exceeded its output limit",
            Self::Io(_) => "the ADB server connection failed",
        };
        formatter.write_str(message)
    }
}

pub(super) fn format_remote_command_failure(stage: &str, exit_code: i32, stderr: &[u8]) -> String {
    let mut diagnostic = String::new();
    for byte in stderr.iter().take(MAX_REMOTE_DIAGNOSTIC_BYTES) {
        if (b' '..=b'~').contains(byte) && *byte != b'\\' {
            diagnostic.push(*byte as char);
        } else if *byte == b'\\' {
            diagnostic.push_str("\\\\");
        } else {
            diagnostic.push_str(&format!("\\x{byte:02x}"));
        }
    }
    if stderr.len() > MAX_REMOTE_DIAGNOSTIC_BYTES {
        diagnostic.push_str("...");
    }
    if diagnostic.is_empty() {
        format!("{stage} (exit status {exit_code})")
    } else {
        format!("{stage} (exit status {exit_code}; stderr: {diagnostic})")
    }
}

impl std::error::Error for AdbProtocolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for AdbProtocolError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub(super) struct SelectedTransport {
    pub(super) serial: String,
    pub(super) transport_id: u64,
    /// The current `usb:` token from `adb devices -l`, when this transport uses USB.
    pub(super) usb_connection: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DeviceListingEntry {
    pub(super) serial: String,
    pub(super) state: String,
    pub(super) transport_id: Option<u64>,
    pub(super) usb_connection: Option<String>,
}

pub(super) struct ShellV2Output {
    pub(super) stdout: Vec<u8>,
    pub(super) stderr: Vec<u8>,
    pub(super) exit_code: i32,
}

/// Encode one ADB host service request without invoking the ADB client.
pub(super) fn host_service_frame(service: &str) -> Result<Vec<u8>, AdbProtocolError> {
    let bytes = service.as_bytes();
    if bytes.is_empty()
        || bytes.len() > MAX_ADB_SERVICE_BYTES
        || !service.is_ascii()
        || bytes.iter().any(|byte| matches!(byte, 0 | b'\r' | b'\n'))
    {
        return Err(AdbProtocolError::InvalidService);
    }
    let mut frame = format!("{:04x}", bytes.len()).into_bytes();
    frame.extend_from_slice(bytes);
    Ok(frame)
}

/// Select one exact online transport from an ADB `devices -l` response.
#[cfg(test)]
pub(super) fn select_transport(
    response: &[u8],
    expected_serial: &str,
    expected_transport_id: u64,
) -> Result<SelectedTransport, AdbProtocolError> {
    validate_expected_transport(expected_serial, expected_transport_id)?;
    let entries = parse_device_listing(response)?;
    select_transport_from_entries(&entries, expected_serial, expected_transport_id)
}

#[cfg(test)]
fn validate_expected_transport(
    expected_serial: &str,
    expected_transport_id: u64,
) -> Result<(), AdbProtocolError> {
    if expected_serial.is_empty()
        || expected_serial
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
        || expected_transport_id == 0
    {
        return Err(AdbProtocolError::InvalidTransport);
    }
    Ok(())
}

/// Parses device rows once so discovery and transport selection share the same identity checks.
pub(super) fn parse_device_listing(
    response: &[u8],
) -> Result<Vec<DeviceListingEntry>, AdbProtocolError> {
    let response = std::str::from_utf8(response).map_err(|_| AdbProtocolError::InvalidTransport)?;
    let mut serials = std::collections::HashSet::new();
    let mut transport_ids = std::collections::HashSet::new();
    let mut entries = Vec::new();

    for line in response.lines() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() || line.trim() == "List of devices attached" {
            continue;
        }
        let mut fields = line.split_ascii_whitespace();
        let serial = fields.next().ok_or(AdbProtocolError::InvalidTransport)?;
        let state = fields.next().ok_or(AdbProtocolError::InvalidTransport)?;
        if serial
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
            || state
                .chars()
                .any(|character| character.is_whitespace() || character.is_control())
        {
            return Err(AdbProtocolError::InvalidTransport);
        }
        if !serials.insert(serial.to_owned()) {
            return Err(AdbProtocolError::AmbiguousTransport);
        }

        let mut transport_id = None;
        let mut usb_connection = None;
        for field in fields {
            if field == "transport_id" {
                return Err(AdbProtocolError::InvalidTransport);
            }
            if let Some(value) = field.strip_prefix("transport_id:") {
                if transport_id.is_some() {
                    return Err(AdbProtocolError::InvalidTransport);
                }
                let parsed = value
                    .parse::<u64>()
                    .ok()
                    .filter(|value| *value > 0)
                    .ok_or(AdbProtocolError::InvalidTransport)?;
                transport_id = Some(parsed);
            }
            if field == "usb" {
                return Err(AdbProtocolError::InvalidTransport);
            }
            if let Some(value) = field.strip_prefix("usb:") {
                if usb_connection.is_some()
                    || value.is_empty()
                    || value.len() > 128
                    || !value
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
                {
                    return Err(AdbProtocolError::InvalidTransport);
                }
                usb_connection = Some(value.to_owned());
            }
        }
        if let Some(transport_id) = transport_id {
            if !transport_ids.insert(transport_id) {
                return Err(AdbProtocolError::AmbiguousTransport);
            }
        }
        entries.push(DeviceListingEntry {
            serial: serial.to_owned(),
            state: state.to_owned(),
            transport_id,
            usb_connection,
        });
    }

    Ok(entries)
}

/// Matches the target by serial and transport ID; unrelated rows may omit their ID.
fn select_transport_from_entries(
    entries: &[DeviceListingEntry],
    expected_serial: &str,
    expected_transport_id: u64,
) -> Result<SelectedTransport, AdbProtocolError> {
    let mut selected = None;
    for entry in entries {
        if entry.serial == expected_serial {
            let transport_id = entry
                .transport_id
                .ok_or(AdbProtocolError::InvalidTransport)?;
            if transport_id != expected_transport_id
                || entry.state != "device"
                || selected.is_some()
            {
                return Err(AdbProtocolError::AmbiguousTransport);
            }
            selected = Some(SelectedTransport {
                serial: entry.serial.clone(),
                transport_id,
                usb_connection: entry.usb_connection.clone(),
            });
        } else if entry.transport_id == Some(expected_transport_id) {
            return Err(AdbProtocolError::AmbiguousTransport);
        }
    }

    selected.ok_or(AdbProtocolError::TransportUnavailable)
}

/// Resolves the current transport ID for one exact online serial.
pub(super) fn select_transport_for_serial(
    response: &[u8],
    expected_serial: &str,
) -> Result<SelectedTransport, AdbProtocolError> {
    if expected_serial.is_empty()
        || expected_serial
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        return Err(AdbProtocolError::InvalidTransport);
    }
    let entries = parse_device_listing(response)?;
    let selected = entries
        .iter()
        .find(|entry| entry.serial == expected_serial)
        .ok_or(AdbProtocolError::TransportUnavailable)?;
    if selected.state != "device" {
        return Err(AdbProtocolError::TransportUnavailable);
    }
    let transport_id = selected
        .transport_id
        .ok_or(AdbProtocolError::InvalidTransport)?;
    select_transport_from_entries(&entries, expected_serial, transport_id)
}

/// Require exact shell-v2 support from the selected device feature set.
pub(super) fn require_shell_v2(features: &[u8]) -> Result<(), AdbProtocolError> {
    let features =
        std::str::from_utf8(features).map_err(|_| AdbProtocolError::MalformedProtocol)?;
    let mut found = false;
    for feature in features.split(',') {
        if feature.is_empty()
            || feature
                .bytes()
                .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
        {
            return Err(AdbProtocolError::MalformedProtocol);
        }
        found |= feature == "shell_v2";
    }
    if found {
        Ok(())
    } else {
        Err(AdbProtocolError::ShellV2Unavailable)
    }
}

/// Decode bounded raw shell-v2 stdout, stderr, and terminal exit packets.
pub(super) fn decode_shell_v2_output(
    reader: &mut impl Read,
    stdout_limit: usize,
    stderr_limit: usize,
) -> Result<ShellV2Output, AdbProtocolError> {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut exit_code = None;

    loop {
        let mut id = [0_u8; 1];
        match reader.read(&mut id) {
            Ok(0) if exit_code.is_some() => break,
            Ok(0) => return Err(AdbProtocolError::MalformedProtocol),
            Ok(_) => {}
            Err(error) => return Err(error.into()),
        }
        if exit_code.is_some() {
            return Err(AdbProtocolError::MalformedProtocol);
        }

        let mut length_bytes = [0_u8; 4];
        reader.read_exact(&mut length_bytes)?;
        let length = u32::from_le_bytes(length_bytes) as usize;
        if length > MAX_SHELL_PACKET_BYTES {
            return Err(AdbProtocolError::OutputLimitExceeded);
        }
        let mut payload = vec![0_u8; length];
        reader.read_exact(&mut payload)?;

        match id[0] {
            1 => {
                if stdout.len().saturating_add(length) > stdout_limit {
                    return Err(AdbProtocolError::OutputLimitExceeded);
                }
                stdout.extend_from_slice(&payload);
            }
            2 => {
                if stderr.len().saturating_add(length) > stderr_limit {
                    return Err(AdbProtocolError::OutputLimitExceeded);
                }
                stderr.extend_from_slice(&payload);
            }
            3 if length == 1 => {
                exit_code = Some(i32::from(payload[0]));
            }
            _ => return Err(AdbProtocolError::MalformedProtocol),
        }
    }

    Ok(ShellV2Output {
        stdout,
        stderr,
        exit_code: exit_code.ok_or(AdbProtocolError::MalformedProtocol)?,
    })
}

/// Encode bounded binary input for one raw shell-v2 service.
/// Commits a retained helper operation only after its exact bounded READY frame.
pub(super) fn authorize_shell_v2_after_ready(
    stream: &mut (impl Read + Write),
    operation_id: &str,
    expected_authority_frame: &[u8],
    stdout_limit: usize,
    stderr_limit: usize,
) -> Result<ShellV2Output, AdbProtocolError> {
    let mut empty = io::empty();
    authorize_shell_v2_after_ready_with_payload(
        stream,
        operation_id,
        expected_authority_frame,
        stdout_limit,
        stderr_limit,
        &mut empty,
        0,
    )
}

pub(super) fn authorize_shell_v2_after_ready_with_payload(
    stream: &mut (impl Read + Write),
    operation_id: &str,
    expected_authority_frame: &[u8],
    stdout_limit: usize,
    stderr_limit: usize,
    payload: &mut impl Read,
    payload_limit: u64,
) -> Result<ShellV2Output, AdbProtocolError> {
    let mut ignore_progress = |_| {};
    authorize_shell_v2_after_ready_with_payload_and_progress(
        stream,
        operation_id,
        expected_authority_frame,
        stdout_limit,
        stderr_limit,
        payload,
        payload_limit,
        &mut ignore_progress,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn authorize_shell_v2_after_ready_with_payload_and_progress(
    stream: &mut (impl Read + Write),
    operation_id: &str,
    expected_authority_frame: &[u8],
    stdout_limit: usize,
    stderr_limit: usize,
    payload: &mut impl Read,
    payload_limit: u64,
    on_payload_progress: &mut impl FnMut(u64),
) -> Result<ShellV2Output, AdbProtocolError> {
    if operation_id.is_empty()
        || operation_id.len() > 128
        || !operation_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(AdbProtocolError::InvalidService);
    }
    if expected_authority_frame.is_empty()
        || expected_authority_frame.len() > MAX_MUTATION_AUTHORITY_BYTES
        || !expected_authority_frame.ends_with(b"\n")
        || expected_authority_frame.contains(&0)
    {
        return Err(AdbProtocolError::InvalidService);
    }
    let expected_ready = format!("READY {operation_id}\n").into_bytes();
    if expected_ready.len() > stdout_limit {
        return Err(AdbProtocolError::OutputLimitExceeded);
    }
    let mut expected_preamble =
        Vec::with_capacity(expected_authority_frame.len() + expected_ready.len());
    expected_preamble.extend_from_slice(expected_authority_frame);
    expected_preamble.extend_from_slice(&expected_ready);

    let mut preamble = Vec::new();
    let mut stderr = Vec::new();
    loop {
        let (id, frame_payload) =
            read_shell_v2_frame(stream)?.ok_or(AdbProtocolError::MalformedProtocol)?;
        match id {
            1 => {
                if preamble.len().saturating_add(frame_payload.len()) > expected_preamble.len() {
                    return Err(AdbProtocolError::MalformedProtocol);
                }
                preamble.extend_from_slice(&frame_payload);
                if !expected_preamble.starts_with(&preamble) {
                    let authority_matches = expected_authority_frame.starts_with(&preamble)
                        || preamble.starts_with(expected_authority_frame);
                    return Err(if authority_matches {
                        AdbProtocolError::MalformedProtocol
                    } else {
                        AdbProtocolError::MutationAuthorityMismatch
                    });
                }
                if preamble == expected_preamble {
                    let commit = format!("COMMIT {operation_id}\n");
                    stream.write_all(&stdin_frame(commit.as_bytes())?)?;
                    let mut sent = 0_u64;
                    let mut buffer = [0_u8; 64 * 1024];
                    loop {
                        let count = match payload.read(&mut buffer) {
                            Ok(count) => count,
                            Err(error) => {
                                let _ = stream.write_all(&close_stdin_frame());
                                let _ = decode_shell_v2_output(stream, stdout_limit, stderr_limit);
                                return Err(error.into());
                            }
                        };
                        if count == 0 {
                            break;
                        }
                        sent = sent.saturating_add(count as u64);
                        if sent > payload_limit {
                            let _ = stream.write_all(&close_stdin_frame());
                            let _ = decode_shell_v2_output(stream, stdout_limit, stderr_limit);
                            return Err(AdbProtocolError::OutputLimitExceeded);
                        }
                        stream.write_all(&stdin_frame(&buffer[..count])?)?;
                        on_payload_progress(sent);
                    }
                    stream.write_all(&close_stdin_frame())?;
                    break;
                }
            }
            2 => {
                if stderr.len().saturating_add(frame_payload.len()) > stderr_limit {
                    return Err(AdbProtocolError::OutputLimitExceeded);
                }
                stderr.extend_from_slice(&frame_payload);
            }
            // The host sends COMMIT only after the exact AUTH and READY preamble.
            3 if frame_payload.len() == 1 => {
                let exit_code = i32::from(frame_payload[0]);
                let complete_authority_frame_observed = preamble
                    .get(..expected_authority_frame.len())
                    == Some(expected_authority_frame);
                return Err(if complete_authority_frame_observed {
                    AdbProtocolError::RemoteCommandExitedBeforeReady { exit_code, stderr }
                } else {
                    AdbProtocolError::RemoteCommandExitedBeforeAuthority { exit_code, stderr }
                });
            }
            _ => return Err(AdbProtocolError::MalformedProtocol),
        }
    }

    let mut stdout = expected_ready;
    let terminal = decode_shell_v2_output(stream, stdout_limit, stderr_limit)?;
    if stdout.len().saturating_add(terminal.stdout.len()) > stdout_limit
        || stderr.len().saturating_add(terminal.stderr.len()) > stderr_limit
    {
        return Err(AdbProtocolError::OutputLimitExceeded);
    }
    stdout.extend_from_slice(&terminal.stdout);
    stderr.extend_from_slice(&terminal.stderr);
    Ok(ShellV2Output {
        stdout,
        stderr,
        exit_code: terminal.exit_code,
    })
}

fn read_shell_v2_frame(reader: &mut impl Read) -> Result<Option<(u8, Vec<u8>)>, AdbProtocolError> {
    let mut id = [0_u8; 1];
    match reader.read(&mut id) {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(error) => return Err(error.into()),
    }
    let mut length_bytes = [0_u8; 4];
    reader.read_exact(&mut length_bytes)?;
    let length = u32::from_le_bytes(length_bytes) as usize;
    if length > MAX_SHELL_PACKET_BYTES {
        return Err(AdbProtocolError::OutputLimitExceeded);
    }
    let mut payload = vec![0_u8; length];
    reader.read_exact(&mut payload)?;
    Ok(Some((id[0], payload)))
}

pub(super) fn stdin_frame(bytes: &[u8]) -> Result<Vec<u8>, AdbProtocolError> {
    if bytes.len() > MAX_SHELL_PACKET_BYTES {
        return Err(AdbProtocolError::OutputLimitExceeded);
    }
    let mut frame = Vec::with_capacity(5 + bytes.len());
    frame.push(0);
    frame.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    frame.extend_from_slice(bytes);
    Ok(frame)
}

pub(super) fn close_stdin_frame() -> [u8; 5] {
    [4, 0, 0, 0, 0]
}

#[cfg(test)]
#[path = "adb_protocol_tests.rs"]
mod tests;
