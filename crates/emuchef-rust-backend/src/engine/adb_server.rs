//! Direct TCP access to the existing local ADB server.

use sha2::{Digest, Sha256};
use std::{
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use super::CancellationToken;
use super::{
    adb_identity::ExecutableIdentity,
    adb_protocol::{
        authorize_shell_v2_after_ready, authorize_shell_v2_after_ready_with_payload,
        authorize_shell_v2_after_ready_with_payload_and_progress, close_stdin_frame,
        decode_shell_v2_output, host_service_frame, require_shell_v2, select_transport_for_serial,
        AdbProtocolError, SelectedTransport, ShellV2Output,
    },
};

#[cfg_attr(test, allow(dead_code))]
const ADB_SERVER_ENDPOINT: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5037));
const ADB_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const ADB_IO_TIMEOUT: Duration = Duration::from_secs(90);
const ADB_CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(100);
const ADB_CANCELLABLE_IO_IDLE_TIMEOUT: Duration = ADB_IO_TIMEOUT;
const MAX_HOST_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_SERVICE_ERROR_BYTES: usize = 4096;

#[cfg(test)]
static TEST_SERVER: std::sync::OnceLock<(SocketAddr, ServerProcessIdentity)> =
    std::sync::OnceLock::new();

#[cfg(test)]
/// Installs the fixture endpoint and server identity for one test subprocess.
pub(super) fn install_test_server(
    endpoint: SocketAddr,
    pid: u32,
    executable_path: &Path,
) -> Result<(), AdbProtocolError> {
    validate_test_server_endpoint(endpoint)?;
    if pid == 0 {
        return Err(AdbProtocolError::ServerIdentityUnavailable);
    }
    let process = identity_from_process(
        pid,
        format!("test-process-{pid}"),
        executable_path.to_path_buf(),
    )?;
    TEST_SERVER
        .set((endpoint, process))
        .map_err(|_| AdbProtocolError::ServerIdentityUnavailable)
}

#[cfg(test)]
fn validate_test_server_endpoint(endpoint: SocketAddr) -> Result<(), AdbProtocolError> {
    if endpoint.ip() != Ipv4Addr::LOCALHOST || endpoint.port() == 0 || endpoint.port() == 5037 {
        return Err(AdbProtocolError::ServerIdentityUnavailable);
    }
    Ok(())
}

#[cfg(test)]
fn configured_server_endpoint() -> Result<SocketAddr, AdbProtocolError> {
    TEST_SERVER
        .get()
        .map(|(endpoint, _)| *endpoint)
        .ok_or(AdbProtocolError::ServerIdentityUnavailable)
}

#[cfg(not(test))]
fn configured_server_endpoint() -> Result<SocketAddr, AdbProtocolError> {
    Ok(ADB_SERVER_ENDPOINT)
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ServerProcessIdentity {
    pid: u32,
    start_token: String,
    executable_path: PathBuf,
    executable_sha256: [u8; 32],
}

/// A connection policy bound to one running local ADB server process.
pub(super) struct DirectAdbServer {
    executable: ExecutableIdentity,
    process: ServerProcessIdentity,
    protocol_version: u32,
    endpoint: SocketAddr,
}

impl DirectAdbServer {
    /// Connects to the pinned local server and verifies which process owns it.
    pub(super) fn connect(explicit_adb_path: Option<&Path>) -> Result<Self, AdbProtocolError> {
        let endpoint = configured_server_endpoint()?;
        let search = std::env::var_os("PATH");
        let executable = ExecutableIdentity::resolve(explicit_adb_path, search.as_deref())?;
        let mut stream = connect_loopback(endpoint)?;
        let process = identify_connected_server(&stream, endpoint)?;
        if process.executable_path != executable.path
            || process.executable_sha256 != executable.sha256
        {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }
        let version_bytes = host_query_on(&mut stream, "host:version", 64)?;
        let protocol_version = parse_server_version(&version_bytes)?;
        Ok(Self {
            executable,
            process,
            protocol_version,
            endpoint,
        })
    }

    pub(super) fn protocol_version(&self) -> u32 {
        self.protocol_version
    }

    /// Returns the canonical executable path whose identity was verified.
    pub(super) fn executable_path(&self) -> &Path {
        &self.executable.path
    }

    /// Hashes the executable and process generation pinned by this connection.
    pub(super) fn identity_digest(&self) -> String {
        let mut digest = Sha256::new();
        digest.update(self.executable.path.to_string_lossy().as_bytes());
        digest.update(self.executable.sha256);
        digest.update(self.process.pid.to_le_bytes());
        digest.update(self.process.start_token.as_bytes());
        digest.update(self.process.executable_path.to_string_lossy().as_bytes());
        digest.update(self.process.executable_sha256);
        digest.update(self.protocol_version.to_le_bytes());
        hex::encode(digest.finalize())
    }

    /// Returns the current transport listing from the pinned server process.
    pub(super) fn devices(&self) -> Result<Vec<u8>, AdbProtocolError> {
        self.host_query("host:devices-l", MAX_HOST_RESPONSE_BYTES)
    }

    /// Returns the device list and stops when Engine requests cancellation.
    pub(super) fn devices_cancellable(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<Vec<u8>, AdbProtocolError> {
        self.host_query_cancellable("host:devices-l", MAX_HOST_RESPONSE_BYTES, cancellation)
    }

    /// Rechecks one selected serial and transport ID against the server listing.
    pub(super) fn select_transport(
        &self,
        serial: &str,
        transport_id: u64,
    ) -> Result<SelectedTransport, AdbProtocolError> {
        let listing = self.devices()?;
        super::adb_protocol::select_transport(&listing, serial, transport_id)
    }
    pub(super) fn select_transport_cancellable(
        &self,
        serial: &str,
        transport_id: u64,
        cancellation: &CancellationToken,
    ) -> Result<SelectedTransport, AdbProtocolError> {
        let listing =
            self.host_query_cancellable("host:devices-l", MAX_HOST_RESPONSE_BYTES, cancellation)?;
        super::adb_protocol::select_transport(&listing, serial, transport_id)
    }

    /// Resolves one exact online serial and retains its current transport ID.
    pub(super) fn select_transport_for_serial(
        &self,
        serial: &str,
    ) -> Result<SelectedTransport, AdbProtocolError> {
        select_transport_for_serial(&self.devices()?, serial)
    }
    pub(super) fn select_transport_for_serial_cancellable(
        &self,
        serial: &str,
        cancellation: &CancellationToken,
    ) -> Result<SelectedTransport, AdbProtocolError> {
        let listing =
            self.host_query_cancellable("host:devices-l", MAX_HOST_RESPONSE_BYTES, cancellation)?;
        select_transport_for_serial(&listing, serial)
    }

    /// Reads selected-device features using its exact transport ID.
    pub(super) fn require_device_shell_v2(
        &self,
        transport_id: u64,
    ) -> Result<(), AdbProtocolError> {
        if transport_id == 0 {
            return Err(AdbProtocolError::InvalidTransport);
        }
        let features = self.host_query(
            &format!("host-transport-id:{transport_id}:features"),
            64 * 1024,
        )?;
        require_shell_v2(&features)
    }

    /// Reads the selected device's features and stops if Engine requests cancellation.
    fn require_device_shell_v2_cancellable(
        &self,
        transport_id: u64,
        cancellation: &CancellationToken,
    ) -> Result<(), AdbProtocolError> {
        if transport_id == 0 {
            return Err(AdbProtocolError::InvalidTransport);
        }
        let features = self.host_query_cancellable(
            &format!("host-transport-id:{transport_id}:features"),
            64 * 1024,
            cancellation,
        )?;
        if cancellation.is_requested() {
            return Err(AdbProtocolError::Cancelled);
        }
        require_shell_v2(&features)
    }

    /// Runs one bounded raw shell-v2 command against the exact selected transport.
    pub(super) fn shell_v2(
        &self,
        transport_id: u64,
        command: &str,
        stdout_limit: usize,
        stderr_limit: usize,
    ) -> Result<ShellV2Output, AdbProtocolError> {
        if command.is_empty()
            || command.len() > super::adb_protocol::MAX_ADB_SHELL_COMMAND_BYTES
            || command.as_bytes().contains(&0)
            || transport_id == 0
        {
            return Err(AdbProtocolError::InvalidService);
        }
        self.require_device_shell_v2(transport_id)?;

        let mut stream = self.open_verified_connection()?;
        send_service_request(&mut stream, &format!("host:transport-id:{transport_id}"))?;
        send_service_request(&mut stream, &format!("shell,v2,raw:{command}"))?;
        stream.write_all(&close_stdin_frame())?;
        decode_shell_v2_output(&mut stream, stdout_limit, stderr_limit)
    }

    /// Runs a bounded raw shell-v2 command and stops waiting when Engine requests cancellation.
    pub(super) fn shell_v2_cancellable(
        &self,
        transport_id: u64,
        command: &str,
        stdout_limit: usize,
        stderr_limit: usize,
        cancellation: &CancellationToken,
    ) -> Result<ShellV2Output, AdbProtocolError> {
        if command.is_empty()
            || command.len() > super::adb_protocol::MAX_ADB_SHELL_COMMAND_BYTES
            || command.as_bytes().contains(&0)
            || transport_id == 0
        {
            return Err(AdbProtocolError::InvalidService);
        }
        if cancellation.is_requested() {
            return Err(AdbProtocolError::Cancelled);
        }
        self.require_device_shell_v2_cancellable(transport_id, cancellation)?;

        let mut socket = self.open_verified_connection()?;
        socket.set_read_timeout(Some(ADB_CANCELLATION_POLL_INTERVAL))?;
        socket.set_write_timeout(Some(ADB_CANCELLATION_POLL_INTERVAL))?;
        let mut stream = CancellableAdbStream {
            stream: &mut socket,
            cancellation,
            idle_timeout: ADB_CANCELLABLE_IO_IDLE_TIMEOUT,
        };
        send_service_request(&mut stream, &format!("host:transport-id:{transport_id}"))?;
        send_service_request(&mut stream, &format!("shell,v2,raw:{command}"))?;
        stream.write_all(&close_stdin_frame())?;
        decode_shell_v2_output(&mut stream, stdout_limit, stderr_limit)
    }

    /// Runs a retained helper operation and commits only after its exact READY frame.
    pub(super) fn shell_v2_authorized(
        &self,
        transport_id: u64,
        command: &str,
        operation_id: &str,
        expected_authority_frame: &[u8],
        stdout_limit: usize,
        stderr_limit: usize,
    ) -> Result<ShellV2Output, AdbProtocolError> {
        if command.is_empty()
            || command.len() > super::adb_protocol::MAX_ADB_SHELL_COMMAND_BYTES
            || command.as_bytes().contains(&0)
            || transport_id == 0
        {
            return Err(AdbProtocolError::InvalidService);
        }
        self.require_device_shell_v2(transport_id)?;
        let mut stream = self.open_verified_connection()?;
        send_service_request(&mut stream, &format!("host:transport-id:{transport_id}"))?;
        send_service_request(&mut stream, &format!("shell,v2,raw:{command}"))?;
        authorize_shell_v2_after_ready(
            &mut stream,
            operation_id,
            expected_authority_frame,
            stdout_limit,
            stderr_limit,
        )
    }

    /// Sends bounded binary payload only after the helper authorizes this operation.
    pub(super) fn shell_v2_authorized_with_payload(
        &self,
        transport_id: u64,
        command: &str,
        operation_id: &str,
        expected_authority_frame: &[u8],
        stdout_limit: usize,
        stderr_limit: usize,
        payload: &mut impl Read,
        payload_limit: u64,
    ) -> Result<ShellV2Output, AdbProtocolError> {
        if command.is_empty()
            || command.len() > super::adb_protocol::MAX_ADB_SHELL_COMMAND_BYTES
            || command.as_bytes().contains(&0)
            || transport_id == 0
        {
            return Err(AdbProtocolError::InvalidService);
        }
        self.require_device_shell_v2(transport_id)?;
        let mut stream = self.open_verified_connection()?;
        send_service_request(&mut stream, &format!("host:transport-id:{transport_id}"))?;
        send_service_request(&mut stream, &format!("shell,v2,raw:{command}"))?;
        authorize_shell_v2_after_ready_with_payload(
            &mut stream,
            operation_id,
            expected_authority_frame,
            stdout_limit,
            stderr_limit,
            payload,
            payload_limit,
        )
    }

    fn host_query(&self, service: &str, maximum: usize) -> Result<Vec<u8>, AdbProtocolError> {
        let mut stream = self.open_verified_connection()?;
        host_query_on(&mut stream, service, maximum)
    }

    fn host_query_cancellable(
        &self,
        service: &str,
        maximum: usize,
        cancellation: &CancellationToken,
    ) -> Result<Vec<u8>, AdbProtocolError> {
        let mut stream = self.open_verified_connection()?;
        host_query_cancellable_on(&mut stream, service, maximum, cancellation)
    }

    pub(super) fn shell_v2_authorized_cancellable(
        &self,
        transport_id: u64,
        command: &str,
        operation_id: &str,
        expected_authority_frame: &[u8],
        stdout_limit: usize,
        stderr_limit: usize,
        cancellation: &CancellationToken,
    ) -> Result<ShellV2Output, AdbProtocolError> {
        if command.is_empty()
            || command.len() > super::adb_protocol::MAX_ADB_SHELL_COMMAND_BYTES
            || command.as_bytes().contains(&0)
            || transport_id == 0
        {
            return Err(AdbProtocolError::InvalidService);
        }
        if cancellation.is_requested() {
            return Err(AdbProtocolError::Cancelled);
        }
        self.require_device_shell_v2_cancellable(transport_id, cancellation)?;
        let mut socket = self.open_verified_connection()?;
        socket.set_read_timeout(Some(ADB_CANCELLATION_POLL_INTERVAL))?;
        socket.set_write_timeout(Some(ADB_CANCELLATION_POLL_INTERVAL))?;
        let mut stream = CancellableAdbStream {
            stream: &mut socket,
            cancellation,
            idle_timeout: ADB_CANCELLABLE_IO_IDLE_TIMEOUT,
        };
        send_service_request(&mut stream, &format!("host:transport-id:{transport_id}"))?;
        send_service_request(&mut stream, &format!("shell,v2,raw:{command}"))?;
        authorize_shell_v2_after_ready(
            &mut stream,
            operation_id,
            expected_authority_frame,
            stdout_limit,
            stderr_limit,
        )
    }

    pub(super) fn shell_v2_authorized_with_payload_cancellable(
        &self,
        transport_id: u64,
        command: &str,
        operation_id: &str,
        expected_authority_frame: &[u8],
        stdout_limit: usize,
        stderr_limit: usize,
        payload: &mut impl Read,
        payload_limit: u64,
        cancellation: &CancellationToken,
    ) -> Result<ShellV2Output, AdbProtocolError> {
        let mut ignore_progress = |_| {};
        self.shell_v2_authorized_with_payload_cancellable_and_progress(
            transport_id,
            command,
            operation_id,
            expected_authority_frame,
            stdout_limit,
            stderr_limit,
            payload,
            payload_limit,
            cancellation,
            &mut ignore_progress,
        )
    }

    /// Sends an authorized payload and reports bytes after each completed socket write.
    pub(super) fn shell_v2_authorized_with_payload_cancellable_and_progress(
        &self,
        transport_id: u64,
        command: &str,
        operation_id: &str,
        expected_authority_frame: &[u8],
        stdout_limit: usize,
        stderr_limit: usize,
        payload: &mut impl Read,
        payload_limit: u64,
        cancellation: &CancellationToken,
        on_payload_progress: &mut impl FnMut(u64),
    ) -> Result<ShellV2Output, AdbProtocolError> {
        if command.is_empty()
            || command.len() > super::adb_protocol::MAX_ADB_SHELL_COMMAND_BYTES
            || command.as_bytes().contains(&0)
            || transport_id == 0
        {
            return Err(AdbProtocolError::InvalidService);
        }
        if cancellation.is_requested() {
            return Err(AdbProtocolError::Cancelled);
        }
        self.require_device_shell_v2_cancellable(transport_id, cancellation)?;
        let mut socket = self.open_verified_connection()?;
        socket.set_read_timeout(Some(ADB_CANCELLATION_POLL_INTERVAL))?;
        socket.set_write_timeout(Some(ADB_CANCELLATION_POLL_INTERVAL))?;
        let mut stream = CancellableAdbStream {
            stream: &mut socket,
            cancellation,
            idle_timeout: ADB_CANCELLABLE_IO_IDLE_TIMEOUT,
        };
        send_service_request(&mut stream, &format!("host:transport-id:{transport_id}"))?;
        send_service_request(&mut stream, &format!("shell,v2,raw:{command}"))?;
        authorize_shell_v2_after_ready_with_payload_and_progress(
            &mut stream,
            operation_id,
            expected_authority_frame,
            stdout_limit,
            stderr_limit,
            payload,
            payload_limit,
            on_payload_progress,
        )
    }

    fn open_verified_connection(&self) -> Result<TcpStream, AdbProtocolError> {
        let stream = connect_loopback(self.endpoint)?;
        let process = identify_connected_server(&stream, self.endpoint)?;
        if process != self.process {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }
        Ok(stream)
    }
}

struct CancellableAdbStream<'a> {
    stream: &'a mut TcpStream,
    cancellation: &'a CancellationToken,
    idle_timeout: Duration,
}

impl Read for CancellableAdbStream<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let deadline = Instant::now() + self.idle_timeout;
        loop {
            if self.cancellation.is_requested() {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "ADB operation cancelled",
                ));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "ADB service made no read progress before the idle deadline",
                ));
            }
            self.stream
                .set_read_timeout(Some(remaining.min(ADB_CANCELLATION_POLL_INTERVAL)))?;
            match self.stream.read(buffer) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) && Instant::now() < deadline => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "ADB service made no read progress before the idle deadline",
                    ));
                }
                result => return result,
            }
        }
    }
}

impl Write for CancellableAdbStream<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let deadline = Instant::now() + self.idle_timeout;
        loop {
            if self.cancellation.is_requested() {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "ADB operation cancelled",
                ));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "ADB service made no write progress before the idle deadline",
                ));
            }
            self.stream
                .set_write_timeout(Some(remaining.min(ADB_CANCELLATION_POLL_INTERVAL)))?;
            match self.stream.write(buffer) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) && Instant::now() < deadline => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "ADB service made no write progress before the idle deadline",
                    ));
                }
                result => return result,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.cancellation.is_requested() {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "ADB operation cancelled",
            ));
        }
        self.stream.flush()
    }
}

fn connect_loopback(endpoint: SocketAddr) -> Result<TcpStream, AdbProtocolError> {
    let stream = TcpStream::connect_timeout(&endpoint, ADB_CONNECT_TIMEOUT)?;
    stream.set_read_timeout(Some(ADB_IO_TIMEOUT))?;
    stream.set_write_timeout(Some(ADB_IO_TIMEOUT))?;
    stream.set_nodelay(true)?;
    let peer = stream.peer_addr()?;
    let local = stream.local_addr()?;
    if peer != endpoint || !local.ip().is_loopback() {
        return Err(AdbProtocolError::ServerIdentityUnavailable);
    }
    Ok(stream)
}

fn host_query_on(
    stream: &mut (impl Read + Write),
    service: &str,
    maximum: usize,
) -> Result<Vec<u8>, AdbProtocolError> {
    send_service_request(stream, service)?;
    read_length_prefixed(stream, maximum)
}

/// Reads a bounded ADB host response while checking the Engine cancellation token.
fn host_query_cancellable_on(
    stream: &mut TcpStream,
    service: &str,
    maximum: usize,
    cancellation: &CancellationToken,
) -> Result<Vec<u8>, AdbProtocolError> {
    if cancellation.is_requested() {
        return Err(AdbProtocolError::Cancelled);
    }
    stream.set_read_timeout(Some(ADB_CANCELLATION_POLL_INTERVAL))?;
    stream.set_write_timeout(Some(ADB_CANCELLATION_POLL_INTERVAL))?;
    let mut stream = CancellableAdbStream {
        stream,
        cancellation,
        idle_timeout: ADB_CANCELLABLE_IO_IDLE_TIMEOUT,
    };
    let response = host_query_on(&mut stream, service, maximum);
    if cancellation.is_requested() {
        return Err(AdbProtocolError::Cancelled);
    }
    response
}

fn send_service_request(
    stream: &mut (impl Read + Write),
    service: &str,
) -> Result<(), AdbProtocolError> {
    stream.write_all(&host_service_frame(service)?)?;
    let mut status = [0_u8; 4];
    stream.read_exact(&mut status)?;
    match &status {
        b"OKAY" => Ok(()),
        b"FAIL" => {
            let _ = read_length_prefixed(stream, MAX_SERVICE_ERROR_BYTES)?;
            Err(AdbProtocolError::ServiceRejected)
        }
        _ => Err(AdbProtocolError::MalformedProtocol),
    }
}

fn read_length_prefixed(
    reader: &mut impl Read,
    maximum: usize,
) -> Result<Vec<u8>, AdbProtocolError> {
    let mut length = [0_u8; 4];
    reader.read_exact(&mut length)?;
    let length = std::str::from_utf8(&length).map_err(|_| AdbProtocolError::MalformedProtocol)?;
    if !length.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(AdbProtocolError::MalformedProtocol);
    }
    let length =
        usize::from_str_radix(length, 16).map_err(|_| AdbProtocolError::MalformedProtocol)?;
    if length > maximum {
        return Err(AdbProtocolError::OutputLimitExceeded);
    }
    let mut response = vec![0_u8; length];
    reader.read_exact(&mut response)?;
    Ok(response)
}

fn parse_server_version(bytes: &[u8]) -> Result<u32, AdbProtocolError> {
    if bytes.is_empty() || bytes.len() > 8 || !bytes.iter().all(u8::is_ascii_hexdigit) {
        return Err(AdbProtocolError::MalformedProtocol);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| AdbProtocolError::MalformedProtocol)?;
    let version = u32::from_str_radix(text, 16).map_err(|_| AdbProtocolError::MalformedProtocol)?;
    if version == 0 {
        return Err(AdbProtocolError::MalformedProtocol);
    }
    Ok(version)
}

fn identify_connected_server(
    stream: &TcpStream,
    endpoint: SocketAddr,
) -> Result<ServerProcessIdentity, AdbProtocolError> {
    #[cfg(test)]
    {
        let Some((test_endpoint, process)) = TEST_SERVER.get() else {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        };
        if *test_endpoint != endpoint {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }
        let local = stream.local_addr()?;
        let peer = stream.peer_addr()?;
        if peer != endpoint || !local.ip().is_loopback() {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }
        return Ok(process.clone());
    }
    #[cfg(not(test))]
    {
        let local = stream.local_addr()?;
        let peer = stream.peer_addr()?;
        if peer != endpoint || !local.ip().is_loopback() {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }

        #[cfg(target_os = "linux")]
        {
            return linux::identify(local, peer, endpoint);
        }
        #[cfg(target_os = "macos")]
        {
            return macos::identify(local, peer, endpoint);
        }
        #[cfg(target_os = "windows")]
        {
            return windows::identify(local, peer, endpoint);
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            let _ = (local, peer, endpoint);
            Err(AdbProtocolError::ServerIdentityUnavailable)
        }
    }
}

fn identity_from_process(
    pid: u32,
    start_token: String,
    executable_path: PathBuf,
) -> Result<ServerProcessIdentity, AdbProtocolError> {
    let executable = ExecutableIdentity::read(&executable_path)?;
    #[cfg(target_os = "macos")]
    {
        let process_code_directory_hash = macos_process_code_directory_hash(pid)
            .ok_or(AdbProtocolError::ServerIdentityUnavailable)?;
        if !executable
            .code_directory_hashes
            .contains(&process_code_directory_hash)
        {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }
    }
    Ok(ServerProcessIdentity {
        pid,
        start_token,
        executable_path: executable.path,
        executable_sha256: executable.sha256,
    })
}

#[cfg(target_os = "macos")]
const CS_OPS_CDHASH: u32 = 5;
#[cfg(target_os = "macos")]
const CODE_DIRECTORY_HASH_LENGTH: usize = 20;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn csops(pid: i32, operations: u32, output: *mut std::ffi::c_void, output_length: usize)
        -> i32;
}

#[cfg(target_os = "macos")]
/// Returns the code-directory hash the kernel reports for a running process.
fn macos_process_code_directory_hash(pid: u32) -> Option<[u8; CODE_DIRECTORY_HASH_LENGTH]> {
    let mut hash = [0; CODE_DIRECTORY_HASH_LENGTH];
    let result = unsafe {
        csops(
            pid as i32,
            CS_OPS_CDHASH,
            hash.as_mut_ptr().cast(),
            hash.len(),
        )
    };
    (result == 0).then_some(hash)
}

#[cfg(target_os = "windows")]
mod windows {
    use std::{
        ffi::OsString,
        net::{IpAddr, SocketAddr},
        os::windows::ffi::OsStringExt,
        path::PathBuf,
        slice,
    };

    use windows_sys::Win32::{
        Foundation::{CloseHandle, FILETIME},
        NetworkManagement::IpHelper::{
            GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_ALL,
        },
        Networking::WinSock::AF_INET,
        System::Threading::{
            GetProcessTimes, OpenProcess, QueryFullProcessImageNameW,
            PROCESS_QUERY_LIMITED_INFORMATION,
        },
    };

    use super::{identity_from_process, AdbProtocolError, ServerProcessIdentity};

    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    const MIB_TCP_STATE_ESTAB: u32 = 5;

    pub(super) fn identify(
        local: SocketAddr,
        peer: SocketAddr,
        endpoint: SocketAddr,
    ) -> Result<ServerProcessIdentity, AdbProtocolError> {
        let (IpAddr::V4(local_address), IpAddr::V4(peer_address)) = (local.ip(), peer.ip()) else {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        };
        if peer != endpoint || peer_address.octets() != [127, 0, 0, 1] {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }

        let rows = tcp_rows()?;
        let pid = connected_owner_pid(&rows, local, peer)?;
        process_identity(pid)
    }

    fn connected_owner_pid(
        rows: &[MIB_TCPROW_OWNER_PID],
        local: SocketAddr,
        peer: SocketAddr,
    ) -> Result<u32, AdbProtocolError> {
        let (IpAddr::V4(local_address), IpAddr::V4(peer_address)) = (local.ip(), peer.ip()) else {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        };
        let mut owners = rows.iter().filter_map(|row| {
            (row.dwState == MIB_TCP_STATE_ESTAB
                && ipv4_bytes(row.dwLocalAddr) == peer_address.octets()
                && port_host_order(row.dwLocalPort) == peer.port()
                && ipv4_bytes(row.dwRemoteAddr) == local_address.octets()
                && port_host_order(row.dwRemotePort) == local.port())
            .then_some(row.dwOwningPid)
        });
        let pid = owners
            .next()
            .ok_or(AdbProtocolError::ServerIdentityUnavailable)?;
        if owners.next().is_some() || pid == 0 {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }
        Ok(pid)
    }

    fn tcp_rows() -> Result<Vec<MIB_TCPROW_OWNER_PID>, AdbProtocolError> {
        let mut byte_count = 0_u32;
        let status = unsafe {
            GetExtendedTcpTable(
                std::ptr::null_mut(),
                &mut byte_count,
                0,
                AF_INET as u32,
                TCP_TABLE_OWNER_PID_ALL,
                0,
            )
        };
        if status != ERROR_INSUFFICIENT_BUFFER || byte_count < std::mem::size_of::<u32>() as u32 {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }

        let word_count = (byte_count as usize).div_ceil(std::mem::size_of::<u32>());
        let mut words = vec![0_u32; word_count];
        let status = unsafe {
            GetExtendedTcpTable(
                words.as_mut_ptr().cast(),
                &mut byte_count,
                0,
                AF_INET as u32,
                TCP_TABLE_OWNER_PID_ALL,
                0,
            )
        };
        if status != 0 {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }

        let count = words[0] as usize;
        let required = std::mem::size_of::<u32>()
            .checked_add(
                count
                    .checked_mul(std::mem::size_of::<MIB_TCPROW_OWNER_PID>())
                    .ok_or(AdbProtocolError::ServerIdentityUnavailable)?,
            )
            .ok_or(AdbProtocolError::ServerIdentityUnavailable)?;
        if required > byte_count as usize || required > words.len() * std::mem::size_of::<u32>() {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }
        let rows = unsafe {
            slice::from_raw_parts(words.as_ptr().add(1).cast::<MIB_TCPROW_OWNER_PID>(), count)
        };
        Ok(rows.to_vec())
    }

    fn process_identity(pid: u32) -> Result<ServerProcessIdentity, AdbProtocolError> {
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }

        let identity = inspect_process(process);
        unsafe { CloseHandle(process) };
        let (start_token, executable_path) = identity?;
        identity_from_process(pid, start_token, executable_path)
    }

    fn inspect_process(
        process: windows_sys::Win32::Foundation::HANDLE,
    ) -> Result<(String, PathBuf), AdbProtocolError> {
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        if unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) }
            == 0
        {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }
        let created_at =
            (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        if created_at == 0 {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }

        let mut path = vec![0_u16; 32_768];
        let mut length = path.len() as u32;
        if unsafe { QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &mut length) } == 0
            || length == 0
            || length as usize > path.len()
        {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }
        path.truncate(length as usize);
        Ok((
            created_at.to_string(),
            PathBuf::from(OsString::from_wide(&path)),
        ))
    }

    fn ipv4_bytes(value: u32) -> [u8; 4] {
        value.to_ne_bytes()
    }

    fn port_host_order(value: u32) -> u16 {
        u16::from_be(value as u16)
    }

    #[cfg(test)]
    mod tests {
        use std::{
            net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream},
            process,
        };

        use super::super::ExecutableIdentity;
        use super::*;

        #[test]
        fn connected_tcp_row_binds_server_socket_to_owning_process() {
            let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
                .expect("bind a loopback fixture listener");
            let client = TcpStream::connect(listener.local_addr().unwrap())
                .expect("connect a loopback fixture client");
            let (_server, _) = listener.accept().expect("accept fixture connection");
            let rows = tcp_rows().expect("read Windows TCP ownership table");
            let owner = connected_owner_pid(
                &rows,
                client.local_addr().unwrap(),
                client.peer_addr().unwrap(),
            )
            .expect("match the server-side accepted connection");

            assert_eq!(owner, process::id());
        }

        #[test]
        fn process_identity_binds_image_and_creation_time() {
            let pid = process::id();
            let identity = process_identity(pid).expect("inspect current Windows process");
            let executable = ExecutableIdentity::read(&std::env::current_exe().unwrap())
                .expect("identify test executable");

            assert_eq!(identity.pid, pid);
            assert!(!identity.start_token.is_empty());
            assert_eq!(identity.executable_sha256, executable.sha256);
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        fs,
        net::{IpAddr, SocketAddr},
        path::PathBuf,
    };

    use super::{identity_from_process, AdbProtocolError, ServerProcessIdentity};

    pub(super) fn identify(
        local: SocketAddr,
        peer: SocketAddr,
        endpoint: SocketAddr,
    ) -> Result<ServerProcessIdentity, AdbProtocolError> {
        if peer != endpoint {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }
        let local_v4 = match local.ip() {
            IpAddr::V4(address) => address,
            IpAddr::V6(_) => return Err(AdbProtocolError::ServerIdentityUnavailable),
        };
        let peer_v4 = match peer.ip() {
            IpAddr::V4(address) => address,
            IpAddr::V6(_) => return Err(AdbProtocolError::ServerIdentityUnavailable),
        };
        let inode = connected_socket_inode(peer_v4, peer.port(), local_v4, local.port())?;
        let pids = socket_owners(inode)?;
        if pids.len() != 1 {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }
        let pid = *pids.iter().next().expect("one socket owner was checked");
        let process_root = PathBuf::from("/proc").join(pid.to_string());
        let executable_path = fs::read_link(process_root.join("exe"))?;
        let stat = fs::read_to_string(process_root.join("stat"))?;
        let start_token = process_start_token(&stat)?;
        identity_from_process(pid, start_token, executable_path)
    }

    fn connected_socket_inode(
        local_address: std::net::Ipv4Addr,
        local_port: u16,
        peer_address: std::net::Ipv4Addr,
        peer_port: u16,
    ) -> Result<u64, AdbProtocolError> {
        let table = fs::read_to_string("/proc/net/tcp")?;
        let mut matches = Vec::new();
        for line in table.lines().skip(1) {
            let fields = line.split_ascii_whitespace().collect::<Vec<_>>();
            if fields.len() < 10 || fields[3] != "01" {
                continue;
            }
            if parse_endpoint(fields[1])? == (local_address, local_port)
                && parse_endpoint(fields[2])? == (peer_address, peer_port)
            {
                matches.push(
                    fields[9]
                        .parse::<u64>()
                        .map_err(|_| AdbProtocolError::MalformedProtocol)?,
                );
            }
        }
        if matches.len() != 1 {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }
        Ok(matches[0])
    }

    fn parse_endpoint(text: &str) -> Result<(std::net::Ipv4Addr, u16), AdbProtocolError> {
        let (address, port) = text
            .split_once(':')
            .ok_or(AdbProtocolError::MalformedProtocol)?;
        let address =
            u32::from_str_radix(address, 16).map_err(|_| AdbProtocolError::MalformedProtocol)?;
        let port =
            u16::from_str_radix(port, 16).map_err(|_| AdbProtocolError::MalformedProtocol)?;
        Ok((std::net::Ipv4Addr::from(address.to_le_bytes()), port))
    }

    fn socket_owners(inode: u64) -> Result<std::collections::HashSet<u32>, AdbProtocolError> {
        let mut owners = std::collections::HashSet::new();
        for process in fs::read_dir("/proc")? {
            let process = process?;
            let Some(pid) = process
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            let descriptors = match fs::read_dir(process.path().join("fd")) {
                Ok(descriptors) => descriptors,
                Err(_) => continue,
            };
            for descriptor in descriptors.flatten() {
                if fs::read_link(descriptor.path())
                    .ok()
                    .is_some_and(|target| target.to_string_lossy() == format!("socket:[{inode}]"))
                {
                    owners.insert(pid);
                    break;
                }
            }
        }
        Ok(owners)
    }

    fn process_start_token(stat: &str) -> Result<String, AdbProtocolError> {
        let end = stat.rfind(')').ok_or(AdbProtocolError::MalformedProtocol)?;
        let fields = stat[end + 1..].split_ascii_whitespace().collect::<Vec<_>>();
        let start = fields.get(19).ok_or(AdbProtocolError::MalformedProtocol)?;
        if start.is_empty() || !start.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(AdbProtocolError::MalformedProtocol);
        }
        Ok((*start).to_owned())
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::{net::SocketAddr, process::Command};

    use super::{identity_from_process, AdbProtocolError, ServerProcessIdentity};

    pub(super) fn identify(
        local: SocketAddr,
        peer: SocketAddr,
        endpoint: SocketAddr,
    ) -> Result<ServerProcessIdentity, AdbProtocolError> {
        if !local.is_ipv4() || !peer.is_ipv4() || peer != endpoint {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }
        let expected_socket = format!("{peer}->{}:{}", local.ip(), local.port());
        let interface = format!("-iTCP:{}", endpoint.port());
        let output = Command::new("/usr/sbin/lsof")
            .args(["-nP", "-Fpn", &interface, "-sTCP:ESTABLISHED"])
            .output()
            .map_err(|_| AdbProtocolError::ServerIdentityUnavailable)?;
        if !output.status.success() {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }
        let output =
            std::str::from_utf8(&output.stdout).map_err(|_| AdbProtocolError::MalformedProtocol)?;
        let mut current_pid = None;
        let mut owners = std::collections::HashSet::new();
        for line in output.lines() {
            if let Some(pid) = line.strip_prefix('p') {
                current_pid = pid.parse::<u32>().ok();
            } else if let Some(name) = line.strip_prefix('n') {
                if name == expected_socket {
                    if let Some(pid) = current_pid {
                        owners.insert(pid);
                    }
                }
            }
        }
        if owners.len() != 1 {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }
        let pid = *owners.iter().next().expect("one socket owner was checked");
        let executable_path = process_path(pid)?;
        let start_token = process_start_token(pid)?;
        identity_from_process(pid, start_token, executable_path)
    }

    fn process_path(pid: u32) -> Result<std::path::PathBuf, AdbProtocolError> {
        const PROC_PIDPATHINFO_MAXSIZE: usize = 4096;
        let mut bytes = vec![0_u8; PROC_PIDPATHINFO_MAXSIZE];
        let result =
            unsafe { proc_pidpath(pid as i32, bytes.as_mut_ptr().cast(), bytes.len() as u32) };
        if result <= 0 || result as usize >= bytes.len() {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }
        bytes.truncate(result as usize);
        let path = std::ffi::OsString::from_vec(bytes);
        Ok(path.into())
    }

    fn process_start_token(pid: u32) -> Result<String, AdbProtocolError> {
        let output = Command::new("/bin/ps")
            .args(["-o", "lstart=", "-p", &pid.to_string()])
            .output()
            .map_err(|_| AdbProtocolError::ServerIdentityUnavailable)?;
        if !output.status.success() {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }
        let token = std::str::from_utf8(&output.stdout)
            .map_err(|_| AdbProtocolError::MalformedProtocol)?
            .trim()
            .to_owned();
        if token.is_empty() {
            return Err(AdbProtocolError::ServerIdentityUnavailable);
        }
        Ok(token)
    }

    use std::os::unix::ffi::OsStringExt;

    #[link(name = "proc")]
    extern "C" {
        fn proc_pidpath(pid: i32, buffer: *mut std::ffi::c_void, buffersize: u32) -> i32;
    }
}

#[cfg(test)]
#[path = "adb_server_tests.rs"]
mod tests;
