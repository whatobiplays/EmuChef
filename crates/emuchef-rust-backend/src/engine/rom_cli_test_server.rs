//! Test-only ADB server for the ROM CLI subprocess tests.
//!
//! The fixture uses an ephemeral loopback port and an in-memory destination
//! tree. It exercises the real Engine protocol and safety-state paths without
//! contacting a device or the host ADB server.

use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const SELECTED_ROOT: &str = "/storage/emulated/0";
const SETUP_LOCATION: &str = "EmuChef";
const TEST_DEVICE_ROOT_IDENTITY: &str = "8:90";
const TEST_SETUP_LOCATION_IDENTITY: &str = "8:101";
const TEST_HELPER_ROOT_IDENTITY: &str = "8:200";
const MAX_REQUEST_BYTES: usize = 64 * 1024;
const MAX_SHELL_PACKET_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ServerBehavior {
    Stable,
    ChangeTransportAfterFirstListing,
    DisconnectAfterPublishDispatch,
}

#[derive(Clone, Debug)]
pub(super) struct ServerSnapshot {
    pub(super) accepted_connections: usize,
    pub(super) host_requests: Vec<String>,
    pub(super) shell_commands: Vec<String>,
    pub(super) transport_listing_requests: usize,
    pub(super) publish_dispatches: usize,
    pub(super) helper_payload_bytes: usize,
    pub(super) published_payloads: Vec<Vec<u8>>,
    pub(super) files: BTreeMap<String, Vec<u8>>,
    pub(super) failures: Vec<String>,
}

pub(super) struct FakeAdbServer {
    endpoint: SocketAddr,
    state: Arc<Mutex<ServerState>>,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

struct ServerState {
    serial: String,
    behavior: ServerBehavior,
    accepted_connections: usize,
    host_requests: Vec<String>,
    shell_commands: Vec<String>,
    transport_listing_requests: usize,
    publish_dispatches: usize,
    helper_payload_bytes: usize,
    published_payloads: Vec<Vec<u8>>,
    directories: BTreeMap<String, String>,
    files: BTreeMap<String, Vec<u8>>,
    file_identities: BTreeMap<String, String>,
    next_inode: u64,
    failures: Vec<String>,
}

enum AuthorizedCommand {
    Bootstrap {
        operation_id: String,
    },
    PublishStream {
        path: String,
        digest: String,
        operation_id: String,
        length: u64,
    },
    PublishDirectory {
        operation_id: String,
    },
}

impl FakeAdbServer {
    pub(super) fn start(
        serial: &str,
        behavior: ServerBehavior,
        initial_files: Vec<(String, Vec<u8>)>,
    ) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .expect("bind the fake ADB server to an ephemeral loopback port");
        let endpoint = listener.local_addr().expect("read fake ADB endpoint");
        assert!(endpoint.ip().is_loopback());
        assert_ne!(endpoint.port(), 5037);
        listener
            .set_nonblocking(true)
            .expect("make the fake ADB listener stoppable");

        let mut state = ServerState {
            serial: serial.to_owned(),
            behavior,
            accepted_connections: 0,
            host_requests: Vec::new(),
            shell_commands: Vec::new(),
            transport_listing_requests: 0,
            publish_dispatches: 0,
            helper_payload_bytes: 0,
            published_payloads: Vec::new(),
            directories: BTreeMap::new(),
            files: BTreeMap::new(),
            file_identities: BTreeMap::new(),
            next_inode: 102,
            failures: Vec::new(),
        };
        if initial_files
            .iter()
            .any(|(path, _)| path.starts_with("EmuChef/"))
        {
            state.directories.insert(
                SETUP_LOCATION.to_owned(),
                TEST_SETUP_LOCATION_IDENTITY.to_owned(),
            );
        }
        for (path, contents) in initial_files {
            let inode = state.next_inode;
            state.next_inode += 1;
            state
                .file_identities
                .insert(path.clone(), format!("8:{inode}"));
            state.files.insert(path, contents);
        }

        let state = Arc::new(Mutex::new(state));
        let shutdown = Arc::new(AtomicBool::new(false));
        let worker_state = Arc::clone(&state);
        let worker_shutdown = Arc::clone(&shutdown);
        let thread = thread::spawn(move || {
            while !worker_shutdown.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        worker_state
                            .lock()
                            .expect("lock fake ADB state")
                            .accepted_connections += 1;
                        if let Err(error) = stream.set_nonblocking(false) {
                            worker_state
                                .lock()
                                .expect("lock fake ADB state")
                                .failures
                                .push(error.to_string());
                            continue;
                        }
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
                        if let Err(error) = handle_connection(&mut stream, &worker_state) {
                            worker_state
                                .lock()
                                .expect("lock fake ADB state")
                                .failures
                                .push(error.to_string());
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => {
                        worker_state
                            .lock()
                            .expect("lock fake ADB state")
                            .failures
                            .push(error.to_string());
                        break;
                    }
                }
            }
        });

        Self {
            endpoint,
            state,
            shutdown,
            thread: Some(thread),
        }
    }

    pub(super) fn endpoint(&self) -> SocketAddr {
        self.endpoint
    }

    pub(super) fn snapshot(&self) -> ServerSnapshot {
        let state = self.state.lock().expect("lock fake ADB state");
        ServerSnapshot {
            accepted_connections: state.accepted_connections,
            host_requests: state.host_requests.clone(),
            shell_commands: state.shell_commands.clone(),
            transport_listing_requests: state.transport_listing_requests,
            publish_dispatches: state.publish_dispatches,
            helper_payload_bytes: state.helper_payload_bytes,
            published_payloads: state.published_payloads.clone(),
            files: state.files.clone(),
            failures: state.failures.clone(),
        }
    }
}

impl Drop for FakeAdbServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.endpoint);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn handle_connection(
    stream: &mut TcpStream,
    shared_state: &Arc<Mutex<ServerState>>,
) -> io::Result<()> {
    loop {
        let Some(service) = read_adb_service(stream)? else {
            return Ok(());
        };
        shared_state
            .lock()
            .expect("lock fake ADB state")
            .host_requests
            .push(service.clone());
        match service.as_str() {
            "host:version" => {
                write_host_payload(stream, b"0029")?;
                return Ok(());
            }
            "host:devices-l" => {
                let listing = {
                    let mut state = shared_state.lock().expect("lock fake ADB state");
                    state.transport_listing_requests += 1;
                    let transport_id = if state.behavior
                        == ServerBehavior::ChangeTransportAfterFirstListing
                        && state.transport_listing_requests > 1
                    {
                        2
                    } else {
                        1
                    };
                    format!(
                        "List of devices attached\n{}\tdevice transport_id:{transport_id}\n",
                        state.serial
                    )
                };
                write_host_payload(stream, listing.as_bytes())?;
                return Ok(());
            }
            service
                if service.starts_with("host-transport-id:") && service.ends_with(":features") =>
            {
                write_host_payload(stream, b"shell_v2")?;
                return Ok(());
            }
            service if service.starts_with("host:transport-id:") => {
                stream.write_all(b"OKAY")?;
            }
            service if service.starts_with("shell,v2,raw:") => {
                stream.write_all(b"OKAY")?;
                let command = service.trim_start_matches("shell,v2,raw:");
                shared_state
                    .lock()
                    .expect("lock fake ADB state")
                    .shell_commands
                    .push(command.to_owned());
                if let Some(authorized) = parse_authorized_command(command) {
                    handle_authorized_shell(stream, shared_state, command, authorized)?;
                } else {
                    handle_read_only_shell(stream, shared_state, command)?;
                }
                return Ok(());
            }
            _ => {
                let message = b"unsupported test ADB service";
                stream.write_all(b"FAIL")?;
                stream.write_all(format!("{:04X}", message.len()).as_bytes())?;
                stream.write_all(message)?;
                return Ok(());
            }
        }
    }
}

fn handle_read_only_shell(
    stream: &mut TcpStream,
    shared_state: &Arc<Mutex<ServerState>>,
    command: &str,
) -> io::Result<()> {
    let Some((channel, payload)) = read_shell_packet(stream)? else {
        return Ok(());
    };
    if channel != 4 || !payload.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "read-only shell did not close stdin",
        ));
    }
    let response = {
        let state = shared_state.lock().expect("lock fake ADB state");
        state.read_only_output(command)
    };
    match response {
        Ok(output) => write_shell_result(stream, &output, &[], 0),
        Err(error) => Err(error),
    }
}

fn handle_authorized_shell(
    stream: &mut TcpStream,
    shared_state: &Arc<Mutex<ServerState>>,
    command: &str,
    operation: AuthorizedCommand,
) -> io::Result<()> {
    let operation_id = match &operation {
        AuthorizedCommand::Bootstrap { operation_id }
        | AuthorizedCommand::PublishStream { operation_id, .. }
        | AuthorizedCommand::PublishDirectory { operation_id } => operation_id,
    };
    let ready = format!("READY {operation_id}\n");
    write_shell_frame(stream, 1, ready.as_bytes())?;
    let payload = read_committed_payload(stream, operation_id)?;

    let (stdout, disconnect) = {
        let mut state = shared_state.lock().expect("lock fake ADB state");
        match operation {
            AuthorizedCommand::Bootstrap { operation_id } => {
                state.helper_payload_bytes += payload.len();
                (
                    format!("BOOTSTRAP_OK {operation_id} {TEST_HELPER_ROOT_IDENTITY}\n")
                        .into_bytes(),
                    false,
                )
            }
            AuthorizedCommand::PublishStream {
                path,
                digest,
                operation_id: _,
                length,
            } => {
                let actual_digest = hex::encode(Sha256::digest(&payload));
                if payload.len() as u64 != length || actual_digest != digest {
                    return write_shell_result(
                        stream,
                        b"",
                        b"test helper received unexpected payload",
                        1,
                    );
                }
                state.publish_dispatches += 1;
                state.published_payloads.push(payload.clone());
                state.directories.insert(
                    SETUP_LOCATION.to_owned(),
                    TEST_SETUP_LOCATION_IDENTITY.to_owned(),
                );
                if !state.file_identities.contains_key(&path) {
                    let inode = state.next_inode;
                    state.next_inode += 1;
                    state
                        .file_identities
                        .insert(path.clone(), format!("8:{inode}"));
                }
                state.files.insert(path, payload);
                (
                    format!("APPLIED {digest} {length}\n").into_bytes(),
                    state.behavior == ServerBehavior::DisconnectAfterPublishDispatch,
                )
            }
            AuthorizedCommand::PublishDirectory { operation_id } => (
                format!("DIRECTORY_CREATED {operation_id}\n").into_bytes(),
                false,
            ),
        }
    };

    if disconnect {
        return Ok(());
    }
    let _ = command;
    write_shell_result(stream, &stdout, &[], 0)
}

fn read_committed_payload(stream: &mut TcpStream, operation_id: &str) -> io::Result<Vec<u8>> {
    let expected_commit = format!("COMMIT {operation_id}\n");
    let mut committed = false;
    let mut payload = Vec::new();
    loop {
        let Some((channel, bytes)) = read_shell_packet(stream)? else {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "client disconnected before helper input completed",
            ));
        };
        match channel {
            0 if !committed && bytes == expected_commit.as_bytes() => committed = true,
            0 if committed => {
                if payload.len().saturating_add(bytes.len()) > 8 * MAX_SHELL_PACKET_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "test helper input exceeded its bound",
                    ));
                }
                payload.extend_from_slice(&bytes);
            }
            4 if committed && bytes.is_empty() => return Ok(payload),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "client sent an invalid shell-v2 commit stream",
                ));
            }
        }
    }
}

fn parse_authorized_command(command: &str) -> Option<AuthorizedCommand> {
    if let Some(rest) = command.strip_prefix("printf 'READY ") {
        let operation_id = rest.split("\\n'").next()?.to_owned();
        return Some(AuthorizedCommand::Bootstrap { operation_id });
    }
    if let Some((_, rest)) = command.split_once(" publish-stream ") {
        let mut fields = rest.split_ascii_whitespace();
        let path = fields.next()?.trim_matches('\'').to_owned();
        let _precondition = fields.next()?;
        let digest = fields.next()?.to_owned();
        let operation_id = fields.next()?.to_owned();
        let length = fields.next()?.parse().ok()?;
        return Some(AuthorizedCommand::PublishStream {
            path,
            digest,
            operation_id,
            length,
        });
    }
    if let Some((_, rest)) = command.split_once(" publish-directory ") {
        let mut fields = rest.split_ascii_whitespace();
        let _precondition = fields.next()?;
        let operation_id = fields.next()?.to_owned();
        return Some(AuthorizedCommand::PublishDirectory { operation_id });
    }
    None
}

impl ServerState {
    fn read_only_output(&self, command: &str) -> io::Result<Vec<u8>> {
        if command == "id -u" {
            return Ok(b"2000\n".to_vec());
        }
        if command.starts_with("printf 'SERIAL=%s") {
            return Ok(format!(
                "SERIAL={}\nFINGERPRINT=AYANEO/pocket_s_mini/test\nMANUFACTURER=AYANEO\nBRAND=AYANEO\nMODEL=AYANEO Pocket S mini\nPRODUCT=pocket_s_mini\nDEVICE=pocket_s_mini\nBOARD=handheld\nHARDWARE=handheld\nABIS=arm64-v8a\nRELEASE=13\nSDK=33\n",
                self.serial
            )
            .into_bytes());
        }
        if command.contains("toybox stat -c '%d:%i' '/storage/emulated/0'") {
            return Ok(format!("{TEST_DEVICE_ROOT_IDENTITY}\n").into_bytes());
        }
        if command.starts_with("toybox find ") {
            return self.destination_manifest(command);
        }
        if command.contains("printf 'CLEANED ") {
            let start = command.find("printf 'CLEANED ").ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "cleanup acknowledgement missing",
                )
            })? + "printf 'CLEANED ".len();
            let operation_id = command[start..].split("\\n'").next().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "cleanup acknowledgement missing",
                )
            })?;
            return Ok(format!("CLEANED {operation_id}\n").into_bytes());
        }
        if command.starts_with("set -e;") {
            let target = command
                .split_once("p='")
                .and_then(|(_, value)| value.split_once('\'').map(|(path, _)| path))
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "destination path missing")
                })?;
            return self.destination_entry(target);
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported read-only test shell command: {command}"),
        ))
    }

    fn destination_entry(&self, absolute_path: &str) -> io::Result<Vec<u8>> {
        let relative = absolute_path
            .strip_prefix(&format!("{SELECTED_ROOT}/"))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "destination escaped selected root",
                )
            })?;
        if let Some(identity) = self.directories.get(relative) {
            return Ok(format!("DIRECTORY {identity}\n").into_bytes());
        }
        if let Some(contents) = self.files.get(relative) {
            let identity = self.file_identities.get(relative).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "destination file identity missing",
                )
            })?;
            return Ok(format!(
                "FILE {identity} {} {}\n",
                contents.len(),
                hex::encode(Sha256::digest(contents))
            )
            .into_bytes());
        }
        Ok(b"ABSENT\n".to_vec())
    }

    fn destination_manifest(&self, command: &str) -> io::Result<Vec<u8>> {
        let quoted = command
            .strip_prefix("toybox find '")
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "manifest root missing"))?;
        let destination = quoted
            .split_once('\'')
            .map(|(path, _)| path)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "manifest root is malformed")
            })?;
        let relative_root = destination
            .strip_prefix(&format!("{SELECTED_ROOT}/"))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "manifest escaped selected root")
            })?;
        let prefix = format!("{relative_root}/");
        let mut output = String::new();
        for (path, contents) in &self.files {
            let Some(relative) = path.strip_prefix(&prefix) else {
                continue;
            };
            let identity = self.file_identities.get(path).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "manifest file identity missing")
            })?;
            output.push_str(&format!(
                "{destination}/{relative}\tFILE\t{identity}\t{}\t{}\n",
                contents.len(),
                hex::encode(Sha256::digest(contents))
            ));
        }
        for (path, identity) in &self.directories {
            let Some(relative) = path.strip_prefix(&prefix) else {
                continue;
            };
            output.push_str(&format!(
                "{destination}/{relative}\tDIRECTORY\t{identity}\n"
            ));
        }
        Ok(output.into_bytes())
    }
}

fn read_adb_service(stream: &mut TcpStream) -> io::Result<Option<String>> {
    let mut header = [0_u8; 4];
    match stream.read(&mut header[..1])? {
        0 => return Ok(None),
        1 => {}
        _ => unreachable!("one-byte read cannot return more than one byte"),
    }
    stream.read_exact(&mut header[1..])?;
    let length = usize::from_str_radix(
        std::str::from_utf8(&header)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
        16,
    )
    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if length > MAX_REQUEST_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ADB service request exceeded its bound",
        ));
    }
    let mut bytes = vec![0_u8; length];
    stream.read_exact(&mut bytes)?;
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn write_host_payload(stream: &mut TcpStream, payload: &[u8]) -> io::Result<()> {
    stream.write_all(b"OKAY")?;
    stream.write_all(format!("{:04X}", payload.len()).as_bytes())?;
    stream.write_all(payload)
}

fn read_shell_packet(stream: &mut TcpStream) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut channel = [0_u8; 1];
    match stream.read(&mut channel)? {
        0 => return Ok(None),
        1 => {}
        _ => unreachable!("one-byte read cannot return more than one byte"),
    }
    let mut length_bytes = [0_u8; 4];
    stream.read_exact(&mut length_bytes)?;
    let length = u32::from_le_bytes(length_bytes) as usize;
    if length > MAX_SHELL_PACKET_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "shell-v2 packet exceeded its bound",
        ));
    }
    let mut payload = vec![0_u8; length];
    stream.read_exact(&mut payload)?;
    Ok(Some((channel[0], payload)))
}

fn write_shell_frame(stream: &mut TcpStream, channel: u8, payload: &[u8]) -> io::Result<()> {
    let length = u32::try_from(payload.len())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    stream.write_all(&[channel])?;
    stream.write_all(&length.to_le_bytes())?;
    stream.write_all(payload)
}

fn write_shell_result(
    stream: &mut TcpStream,
    stdout: &[u8],
    stderr: &[u8],
    exit_code: i32,
) -> io::Result<()> {
    if !stdout.is_empty() {
        write_shell_frame(stream, 1, stdout)?;
    }
    if !stderr.is_empty() {
        write_shell_frame(stream, 2, stderr)?;
    }
    write_shell_frame(stream, 3, &exit_code.to_le_bytes())
}
