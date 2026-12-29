//! Test-only ADB server for the ROM CLI subprocess tests.
//!
//! The fixture uses an ephemeral loopback port and an in-memory destination
//! tree. It exercises the real Engine protocol and safety-state paths without
//! contacting a device or the host ADB server.

use super::CancellationToken;
use base64::Engine as _;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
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
pub(super) const TEST_STORAGE_MOUNT_REPORT: &str = "Disks:\n DiskInfo{disk:179,0}:\n  flags=DEFAULT_PRIMARY size=64000000000 label=null\n  sysPath=/sys/block/sda\n\nVolumes:\n VolumeInfo{emulated;0}:\n  type=EMULATED diskId=disk:179,0 partGuid=null mountFlags=PRIMARY|VISIBLE_FOR_READ|VISIBLE_FOR_WRITE mountUserId=0 state=MOUNTED\n  fsType=null fsUuid=null fsLabel=null\n  path=/storage/emulated/0 internalPath=/data/media/0\n";
pub(super) const TEST_STORAGE_VOLUME_REPORT: &str = "emulated;0 mounted null\n";
pub(super) const TEST_STORAGE_MOUNT_REPORT_WITH_REMOVABLE: &str = "Disks:\n DiskInfo{disk:179,0}:\n  flags=DEFAULT_PRIMARY size=64000000000 label=null\n  sysPath=/sys/block/sda\n DiskInfo{disk:179,64}:\n  flags=SD size=32000000000 label=SDCARD\n  sysPath=/sys/block/mmcblk0\n\nVolumes:\n VolumeInfo{emulated;0}:\n  type=EMULATED diskId=disk:179,0 partGuid=null mountFlags=PRIMARY|VISIBLE_FOR_READ|VISIBLE_FOR_WRITE mountUserId=0 state=MOUNTED\n  fsType=null fsUuid=null fsLabel=null\n  path=/storage/emulated/0 internalPath=/data/media/0\n VolumeInfo{public:179,65}:\n  type=PUBLIC diskId=disk:179,64 partGuid=null mountFlags=VISIBLE_FOR_READ|VISIBLE_FOR_WRITE mountUserId=0 state=MOUNTED\n  fsType=vfat fsUuid=8C4B-1A2F fsLabel=SDCARD\n  path=/storage/8C4B-1A2F internalPath=/mnt/media_rw/8C4B-1A2F\n";
pub(super) const TEST_STORAGE_VOLUME_REPORT_WITH_REMOVABLE: &str =
    "emulated;0 mounted null\npublic:179,65 mounted 8C4B-1A2F\n";
const MAX_REQUEST_BYTES: usize = 64 * 1024;
const MAX_SHELL_PACKET_BYTES: usize = 1024 * 1024;

fn test_device_identity_properties(serial: &str) -> String {
    format!(
        "SERIAL={serial}\nFINGERPRINT=AYANEO/pocket_s_mini/test\nMANUFACTURER=AYANEO\nBRAND=AYANEO\nMODEL=AYANEO Pocket S mini\nPRODUCT=pocket_s_mini\nDEVICE=pocket_s_mini\nBOARD=handheld\nHARDWARE=handheld\n"
    )
}

fn decode_service_command(command: &str) -> io::Result<String> {
    const PREFIX: &str = "decoded_script=$(printf ";
    const SUFFIX: &str = "; printf '.'); eval \"${decoded_script%?}\"";

    let Some(encoded) = command.strip_prefix(PREFIX) else {
        return Ok(command.to_owned());
    };
    let encoded = encoded.strip_suffix(SUFFIX).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "encoded ADB command wrapper is malformed",
        )
    })?;
    let (format, arguments) = parse_encoded_printf_words(encoded)?;
    let decoded = decode_encoded_printf(&format, &arguments)?;
    let decoded = String::from_utf8(decoded)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    expand_compressed_shell_command(&decoded)
}

fn expand_compressed_shell_command(command: &str) -> io::Result<String> {
    let Some((prefix, compressed)) = command.split_once(": EMUCHEF_COMPRESSED_SCRIPT_V1 ") else {
        return Ok(command.to_owned());
    };
    let (digest, encoded_command) = compressed.split_once(';').ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "compressed shell marker malformed",
        )
    })?;
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "compressed shell digest malformed",
        ));
    }
    let encoded_command = encoded_command
        .trim_start()
        .strip_prefix("decoded_command=$(printf '%s' ")
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "compressed shell payload missing",
            )
        })?;
    let (encoded, remaining) = parse_single_quoted_word(encoded_command)?;
    if !remaining.starts_with(" | toybox base64 -d | toybox gzip -dc;") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "compressed shell decoder malformed",
        ));
    }
    let compressed = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut decoder = flate2::read::GzDecoder::new(compressed.as_slice());
    let mut script = Vec::new();
    decoder.read_to_end(&mut script)?;
    if hex::encode(Sha256::digest(&script)) != digest {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "compressed shell digest mismatch",
        ));
    }
    let script = String::from_utf8(script)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(format!("{prefix}{script}"))
}

#[test]
fn compressed_service_script_round_trips_through_test_server() {
    let script = "printf '%s' 'quote \\\\ path café';\n".repeat(700);
    let compressed = super::compressed_shell_command(&script).expect("compress script body");
    let wrapped = format!("AUTH\n{compressed}");
    let service_command = super::encode_adb_service_command(&wrapped).expect("encode service");

    assert_eq!(
        decode_service_command(&service_command).expect("decode compressed service"),
        wrapped.replace(&compressed, &script)
    );
}

fn parse_encoded_printf_words(encoded: &str) -> io::Result<(String, Vec<String>)> {
    let mut cursor = encoded;
    let mut words = Vec::new();
    let (word, rest) = parse_single_quoted_word(cursor)?;
    words.push(word);
    cursor = rest;
    while !cursor.is_empty() {
        let Some(rest) = cursor.strip_prefix(' ') else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "encoded ADB printf arguments are malformed",
            ));
        };
        cursor = rest;
        if cursor.is_empty() {
            break;
        }
        let (word, rest) = parse_single_quoted_word(cursor)?;
        words.push(word);
        cursor = rest;
    }
    if words.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "encoded ADB printf format is missing",
        ));
    }
    let mut words = words.into_iter();
    let format = words.next().expect("encoded printf format was checked");
    Ok((format, words.collect()))
}

fn parse_single_quoted_word(input: &str) -> io::Result<(String, &str)> {
    let bytes = input.as_bytes();
    if bytes.first() != Some(&b'\'') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "encoded ADB printf word is not shell-quoted",
        ));
    }
    let mut value = Vec::new();
    let mut index = 1;
    while index < bytes.len() {
        if bytes[index..].starts_with(b"'\\''") {
            value.push(b'\'');
            index += 4;
        } else if bytes[index] == b'\'' {
            index += 1;
            let value = String::from_utf8(value)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            return Ok((value, &input[index..]));
        } else {
            value.push(bytes[index]);
            index += 1;
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "encoded ADB printf word is unterminated",
    ))
}

fn decode_encoded_printf(format: &str, arguments: &[String]) -> io::Result<Vec<u8>> {
    let bytes = format.as_bytes();
    let mut output = Vec::new();
    let mut argument_index = 0;
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            index += 1;
            let directive = *bytes.get(index).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "encoded printf directive is incomplete",
                )
            })?;
            index += 1;
            let argument = arguments.get(argument_index).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "encoded printf argument is missing",
                )
            })?;
            argument_index += 1;
            match directive {
                b's' => output.extend_from_slice(argument.as_bytes()),
                b'b' => output.extend(decode_octal_argument(argument)?),
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "encoded printf directive is unsupported",
                    ));
                }
            }
        } else if bytes[index..].starts_with(b"\\n") {
            output.push(b'\n');
            index += 2;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "encoded printf format contains an unexpected byte",
            ));
        }
    }
    if argument_index != arguments.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "encoded printf arguments contain extra words",
        ));
    }
    Ok(output)
}

fn decode_octal_argument(argument: &str) -> io::Result<Vec<u8>> {
    let bytes = argument.as_bytes();
    if !bytes.len().is_multiple_of(5) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "encoded printf octal argument has invalid length",
        ));
    }
    let mut decoded = Vec::with_capacity(bytes.len() / 5);
    for chunk in bytes.as_chunks::<5>().0 {
        if chunk[0] != b'\\' || chunk[1] != b'0' || !chunk[2..].iter().all(u8::is_ascii_digit) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "encoded printf octal argument is malformed",
            ));
        }
        let digits = std::str::from_utf8(&chunk[2..])
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let byte = u8::from_str_radix(digits, 8)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        decoded.push(byte);
    }
    Ok(decoded)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ServerBehavior {
    Stable,
    MissingApiLevel,
    MissingProductModel,
    IdentityObservationIncomplete,
    #[cfg(not(target_os = "windows"))]
    ChangeTransportAfterFirstListing,
    ChangeTransportAfterChoice,
    DeviceIdentityChangesBeforeMutation,
    AvdIdentityChangesBeforeMutation,
    DeviceIdentityChangesBeforeDirectory,
    ShellAuthorityChangesBeforeMutation,
    ShellAuthorityChangesBeforeCleanup,
    AbiChangesBeforeHelperExecution,
    HelperChangesAfterReview,
    BootstrapExitBeforeAuthority,
    BootstrapExitAfterAuthorityBeforeReady,
    #[allow(dead_code)]
    DisconnectBeforeCleanupJournalStart,
    #[allow(dead_code)]
    DisconnectBeforeCleanupThenMalformedJournalStatus,
    MalformedJournalStatus,
    ConnectionLossDuringLockAcquisition,
    #[cfg(unix)]
    RemoteWriterContinuesAfterHostDisconnect,
    DelayedReleaseAfterOwnershipChanges,
    ProcessIdReusedByNewOwner,
    CrashDuringLockRelease,
    TerminalEvidencePublicationFails,
    CancelAfterFirstFilePayload,
    FileHelperResponseMismatch,
    PartialPublishFailureAfterWrite,
    LegacyV1PartialPublishFailureOnSecondDispatch,
    CleanupRemainsPending,
    CleanupOwnerMismatch,
}

#[derive(Clone, Debug)]
pub(super) struct ServerSnapshot {
    #[cfg(unix)]
    pub(super) host_requests: Vec<String>,
    pub(super) shell_commands: Vec<String>,
    #[cfg(all(test, restricted_execution_copy_commit_helper))]
    pub(super) shell_service_commands: Vec<String>,
    pub(super) transport_listing_requests: usize,
    pub(super) publish_dispatches: usize,
    #[cfg(unix)]
    pub(super) directory_dispatches: usize,
    pub(super) helper_payload_bytes: usize,
    #[cfg(all(test, restricted_execution_copy_commit_helper))]
    pub(super) helper_replacements: usize,
    #[cfg(unix)]
    pub(super) published_payloads: Vec<Vec<u8>>,
    #[cfg(unix)]
    pub(super) directories: BTreeMap<String, String>,
    #[cfg(unix)]
    pub(super) files: BTreeMap<String, Vec<u8>>,
    #[cfg(unix)]
    pub(super) failures: Vec<String>,
    pub(super) remote_writer_lock_owner: Option<String>,
    #[cfg(unix)]
    pub(super) remote_writer_lock_root_exists: bool,
    #[cfg(unix)]
    pub(super) remote_writer_active: bool,
    #[cfg(all(test, restricted_execution_copy_commit_helper))]
    pub(super) retired_writer_lock_owners: Vec<String>,
    #[cfg(all(test, restricted_execution_copy_commit_helper))]
    pub(super) delayed_release_attempted_owner: Option<String>,
    #[cfg(all(test, restricted_execution_copy_commit_helper))]
    pub(super) delayed_release_preserved_owner: Option<String>,
    #[cfg(unix)]
    pub(super) foreign_staged_owners_digest: Option<String>,
    #[cfg(unix)]
    pub(super) remote_journal_owner_ids: BTreeMap<String, String>,
    #[cfg(all(test, restricted_execution_copy_commit_helper))]
    pub(super) remote_journal_terminals: BTreeMap<String, String>,
    #[cfg(unix)]
    pub(super) helper_root_exists: bool,
}

pub(super) struct FakeAdbServer {
    endpoint: SocketAddr,
    state: Arc<Mutex<ServerState>>,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

struct ServerState {
    serial: String,
    device_listing: Option<Vec<u8>>,
    behavior: ServerBehavior,
    accepted_connections: usize,
    host_requests: Vec<String>,
    shell_commands: Vec<String>,
    shell_service_commands: Vec<String>,
    transport_listing_requests: usize,
    device_listing_on_transport_listing_request: Option<(usize, Vec<u8>)>,
    transient_device_listing_on_transport_listing_request: Option<(usize, Vec<u8>)>,
    catalog_change_on_getprop: Option<(usize, PathBuf, Vec<u8>)>,
    storage_reports_on_transport_listing_request: Option<(usize, Vec<u8>, Vec<u8>)>,
    getprop_count: usize,
    catalog_change_on_storage_probe: Option<(usize, PathBuf, Vec<u8>)>,
    storage_probe_failure_on: Option<usize>,
    storage_probe_count: usize,
    storage_mount_report: Vec<u8>,
    storage_volume_report: Vec<u8>,
    publish_dispatches: usize,
    directory_dispatches: usize,
    helper_payload_bytes: usize,
    helper_replacements: usize,
    cancellation_token: Option<CancellationToken>,
    cancel_after_next_host_request: bool,
    published_payloads: Vec<Vec<u8>>,
    directories: BTreeMap<String, String>,
    files: BTreeMap<String, Vec<u8>>,
    file_identities: BTreeMap<String, String>,
    helper_digest: Option<String>,
    remote_writer_lock_owner: Option<String>,
    remote_writer_lock_root_exists: bool,
    remote_writer_active: bool,
    foreign_staged_owners_digest: Option<String>,
    retired_writer_lock_owners: Vec<String>,
    delayed_release_attempted_owner: Option<String>,
    delayed_release_preserved_owner: Option<String>,
    remote_journals: BTreeMap<String, FakeRemoteJournal>,
    helper_root_exists: bool,
    next_inode: u64,
    failures: Vec<String>,
}

#[derive(Clone, Debug, Default)]
struct FakeRemoteJournal {
    owner_id: Option<String>,
    invocations: BTreeMap<String, Option<i32>>,
    publish_statuses: BTreeMap<String, String>,
    started_invocations: std::collections::BTreeSet<String>,
    transaction_digest: Option<String>,
    terminal: Option<String>,
    cleanup_lock_disposition: Option<String>,
}

fn legacy_v1_publish_status(
    invocation_id: &str,
    phase: &str,
    relative_path: &str,
    payload: &[u8],
    original: Option<&[u8]>,
) -> String {
    let source_sha256 = hex::encode(Sha256::digest(payload));
    let (original_sha256, original_length) = original.map_or_else(
        || ("absent".to_owned(), 0),
        |bytes| (hex::encode(Sha256::digest(bytes)), bytes.len()),
    );
    let (result_sha256, result_length, write_state, flush_state) = if phase == "complete" {
        (
            source_sha256.as_str(),
            payload.len(),
            "complete",
            "complete",
        )
    } else {
        ("unknown", 0, "unknown", "unknown")
    };
    format!(
        "STATUS 1 {invocation_id} publish {phase} {relative_path} {source_sha256} {} {original_sha256} {original_length} {result_sha256} {result_length} {write_state} {flush_state}",
        payload.len()
    )
}

enum AuthorizedCommand {
    Bootstrap {
        operation_id: String,
        top_operation_id: String,
        owner_id: String,
    },
    PublishStream {
        path: String,
        precondition: String,
        digest: String,
        operation_id: String,
        top_operation_id: String,
        owner_id: String,
        length: u64,
    },
    PublishDirectory {
        path: String,
        operation_id: String,
        top_operation_id: String,
        owner_id: String,
    },
    Cleanup {
        operation_id: String,
        cleanup_id: String,
        owner_id: String,
    },
    JournalStatus {
        operation_id: String,
        query_id: String,
        invocation_ids: Vec<String>,
        owner_id: String,
        expected_helper_digest: String,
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
            device_listing: None,
            behavior,
            accepted_connections: 0,
            host_requests: Vec::new(),
            shell_commands: Vec::new(),
            shell_service_commands: Vec::new(),
            transport_listing_requests: 0,
            device_listing_on_transport_listing_request: None,
            transient_device_listing_on_transport_listing_request: None,
            catalog_change_on_getprop: None,
            storage_reports_on_transport_listing_request: None,
            getprop_count: 0,
            catalog_change_on_storage_probe: None,
            storage_probe_failure_on: None,
            storage_probe_count: 0,
            storage_mount_report: TEST_STORAGE_MOUNT_REPORT.as_bytes().to_vec(),
            storage_volume_report: TEST_STORAGE_VOLUME_REPORT.as_bytes().to_vec(),
            publish_dispatches: 0,
            directory_dispatches: 0,
            helper_payload_bytes: 0,
            helper_replacements: 0,
            cancellation_token: None,
            cancel_after_next_host_request: false,
            published_payloads: Vec::new(),
            directories: BTreeMap::new(),
            files: BTreeMap::new(),
            file_identities: BTreeMap::new(),
            helper_digest: None,
            remote_writer_lock_owner: None,
            remote_writer_lock_root_exists: false,
            remote_writer_active: false,
            foreign_staged_owners_digest: None,
            retired_writer_lock_owners: Vec::new(),
            delayed_release_attempted_owner: None,
            delayed_release_preserved_owner: None,
            remote_journals: BTreeMap::new(),
            helper_root_exists: false,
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

    #[cfg(unix)]
    pub(super) fn set_device_listing(&self, listing: Vec<u8>) {
        self.state
            .lock()
            .expect("lock fake ADB state")
            .device_listing = Some(listing);
    }

    #[cfg(unix)]
    pub(super) fn set_foreign_staged_owners_digest(&self, digest: Option<String>) {
        self.state
            .lock()
            .expect("lock fake ADB state")
            .foreign_staged_owners_digest = digest;
    }

    pub(super) fn snapshot(&self) -> ServerSnapshot {
        let state = self.state.lock().expect("lock fake ADB state");
        ServerSnapshot {
            #[cfg(unix)]
            host_requests: state.host_requests.clone(),
            shell_commands: state.shell_commands.clone(),
            #[cfg(all(test, restricted_execution_copy_commit_helper))]
            shell_service_commands: state.shell_service_commands.clone(),
            transport_listing_requests: state.transport_listing_requests,
            publish_dispatches: state.publish_dispatches,
            #[cfg(unix)]
            directory_dispatches: state.directory_dispatches,
            helper_payload_bytes: state.helper_payload_bytes,
            #[cfg(all(test, restricted_execution_copy_commit_helper))]
            helper_replacements: state.helper_replacements,
            #[cfg(unix)]
            published_payloads: state.published_payloads.clone(),
            #[cfg(unix)]
            directories: state.directories.clone(),
            #[cfg(unix)]
            files: state.files.clone(),
            #[cfg(unix)]
            failures: state.failures.clone(),
            remote_writer_lock_owner: state.remote_writer_lock_owner.clone(),
            #[cfg(unix)]
            remote_writer_lock_root_exists: state.remote_writer_lock_root_exists,
            #[cfg(unix)]
            remote_writer_active: state.remote_writer_active,
            #[cfg(all(test, restricted_execution_copy_commit_helper))]
            retired_writer_lock_owners: state.retired_writer_lock_owners.clone(),
            #[cfg(all(test, restricted_execution_copy_commit_helper))]
            delayed_release_attempted_owner: state.delayed_release_attempted_owner.clone(),
            #[cfg(all(test, restricted_execution_copy_commit_helper))]
            delayed_release_preserved_owner: state.delayed_release_preserved_owner.clone(),
            #[cfg(unix)]
            foreign_staged_owners_digest: state.foreign_staged_owners_digest.clone(),
            #[cfg(unix)]
            remote_journal_owner_ids: state
                .remote_journals
                .iter()
                .filter_map(|(operation_id, journal)| {
                    journal
                        .owner_id
                        .as_ref()
                        .map(|owner_id| (operation_id.clone(), owner_id.clone()))
                })
                .collect(),
            #[cfg(all(test, restricted_execution_copy_commit_helper))]
            remote_journal_terminals: state
                .remote_journals
                .iter()
                .filter_map(|(operation_id, journal)| {
                    journal
                        .terminal
                        .as_ref()
                        .map(|terminal| (operation_id.clone(), terminal.clone()))
                })
                .collect(),
            #[cfg(unix)]
            helper_root_exists: state.helper_root_exists,
        }
    }

    #[cfg(unix)]
    pub(super) fn set_behavior(&self, behavior: ServerBehavior) {
        self.state.lock().expect("lock fake ADB state").behavior = behavior;
    }

    pub(super) fn set_cancellation_token(&self, token: CancellationToken) {
        self.state
            .lock()
            .expect("lock fake ADB state")
            .cancellation_token = Some(token);
    }

    pub(super) fn change_catalog_on_storage_probe(
        &self,
        probe_number: usize,
        path: PathBuf,
        contents: Vec<u8>,
    ) {
        let mut state = self.state.lock().expect("lock fake ADB state");
        state.catalog_change_on_storage_probe = Some((probe_number, path, contents));
    }

    pub(super) fn change_catalog_on_getprop(
        &self,
        observation_number: usize,
        path: PathBuf,
        contents: Vec<u8>,
    ) {
        let mut state = self.state.lock().expect("lock fake ADB state");
        state.catalog_change_on_getprop = Some((observation_number, path, contents));
    }

    pub(super) fn change_device_listing_on_transport_listing_request(
        &self,
        request_number: usize,
        listing: Vec<u8>,
    ) {
        self.state
            .lock()
            .expect("lock fake ADB state")
            .device_listing_on_transport_listing_request = Some((request_number, listing));
    }

    pub(super) fn return_transient_device_listing_on_transport_listing_request(
        &self,
        request_number: usize,
        listing: Vec<u8>,
    ) {
        self.state
            .lock()
            .expect("lock fake ADB state")
            .transient_device_listing_on_transport_listing_request =
            Some((request_number, listing));
    }

    pub(super) fn set_storage_reports(&self, mount_report: Vec<u8>, volume_report: Vec<u8>) {
        let mut state = self.state.lock().expect("lock fake ADB state");
        state.storage_mount_report = mount_report;
        state.storage_volume_report = volume_report;
    }

    pub(super) fn change_storage_reports_on_transport_listing_request(
        &self,
        request_number: usize,
        mount_report: Vec<u8>,
        volume_report: Vec<u8>,
    ) {
        self.state
            .lock()
            .expect("lock fake ADB state")
            .storage_reports_on_transport_listing_request =
            Some((request_number, mount_report, volume_report));
    }

    pub(super) fn fail_storage_probe_on(&self, probe_number: usize) {
        self.state
            .lock()
            .expect("lock fake ADB state")
            .storage_probe_failure_on = Some(probe_number);
    }

    pub(super) fn cancel_after_next_host_request(&self) {
        self.state
            .lock()
            .expect("lock fake ADB state")
            .cancel_after_next_host_request = true;
    }
    #[cfg(unix)]
    pub(super) fn mark_remote_quiescent(
        &self,
        operation_id: &str,
        cleaned: bool,
        release_lock: bool,
    ) -> Result<(), String> {
        let mut state = self.state.lock().expect("lock fake ADB state");
        let journal = state
            .remote_journals
            .get_mut(operation_id)
            .ok_or_else(|| "fake remote journal does not exist".to_owned())?;
        if journal
            .invocations
            .values()
            .any(|status| status.is_some_and(|status| status != 0))
        {
            return Err("fake remote journal has an incomplete invocation".to_owned());
        }
        let unfinished = journal
            .invocations
            .iter()
            .filter_map(|(invocation, status)| status.is_none().then_some(invocation.clone()))
            .collect::<Vec<_>>();
        if unfinished
            .iter()
            .any(|invocation| !journal.started_invocations.contains(invocation))
        {
            return Err("fake remote journal has an unstarted invocation".to_owned());
        }
        for invocation in unfinished {
            journal.invocations.insert(invocation, Some(0));
        }
        journal.terminal = Some(if cleaned { "cleaned" } else { "pending" }.to_owned());
        journal.cleanup_lock_disposition = Some(if release_lock {
            "released".to_owned()
        } else {
            "retained".to_owned()
        });
        let cleanup_id = format!("{operation_id}-cleanup");
        journal.started_invocations.insert(cleanup_id.clone());
        journal.invocations.insert(cleanup_id, Some(0));
        state.helper_root_exists = !cleaned;
        if release_lock {
            if let Some(owner) = state.remote_writer_lock_owner.take() {
                state.retired_writer_lock_owners.push(owner);
            }
            state.remote_writer_lock_root_exists = false;
        }
        state.remote_writer_active = false;
        Ok(())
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
        let cancellation = {
            let mut state = shared_state.lock().expect("lock fake ADB state");
            state.host_requests.push(service.clone());
            if state.cancel_after_next_host_request {
                state.cancel_after_next_host_request = false;
                state.cancellation_token.clone()
            } else {
                None
            }
        };
        if let Some(cancellation) = cancellation {
            cancellation.request();
        }
        match service.as_str() {
            "host:version" => {
                write_host_payload(stream, b"0029")?;
                return Ok(());
            }
            "host:devices-l" => {
                let mut transient_listing = None;
                let listing = {
                    let mut state = shared_state.lock().expect("lock fake ADB state");
                    state.transport_listing_requests += 1;
                    if state
                        .storage_reports_on_transport_listing_request
                        .as_ref()
                        .is_some_and(|(number, _, _)| *number == state.transport_listing_requests)
                    {
                        let (_, mount_report, volume_report) = state
                            .storage_reports_on_transport_listing_request
                            .take()
                            .expect("configured storage report change is present");
                        state.storage_mount_report = mount_report;
                        state.storage_volume_report = volume_report;
                    }
                    if state
                        .transient_device_listing_on_transport_listing_request
                        .as_ref()
                        .is_some_and(|(number, _)| *number == state.transport_listing_requests)
                    {
                        let (_, listing) = state
                            .transient_device_listing_on_transport_listing_request
                            .take()
                            .expect("configured transient device listing is present");
                        transient_listing = Some(listing);
                    }
                    if state
                        .device_listing_on_transport_listing_request
                        .as_ref()
                        .is_some_and(|(number, _)| *number == state.transport_listing_requests)
                    {
                        let (_, listing) = state
                            .device_listing_on_transport_listing_request
                            .take()
                            .expect("configured device listing change is present");
                        state.device_listing = Some(listing);
                    }
                    if let Some(listing) = transient_listing.as_ref() {
                        listing.clone()
                    } else if let Some(listing) = &state.device_listing {
                        listing.clone()
                    } else {
                        let transport_changed = match state.behavior {
                            #[cfg(not(target_os = "windows"))]
                            ServerBehavior::ChangeTransportAfterFirstListing => {
                                state.transport_listing_requests > 1
                            }
                            ServerBehavior::ChangeTransportAfterChoice => {
                                state.transport_listing_requests > 2
                            }
                            _ => false,
                        };
                        let transport_id = if transport_changed { 2 } else { 1 };
                        format!(
                            "List of devices attached\n{}\tdevice transport_id:{transport_id}\n",
                            state.serial
                        )
                        .into_bytes()
                    }
                };
                write_host_payload(stream, &listing)?;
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
                let service_command = service.trim_start_matches("shell,v2,raw:").to_owned();
                let command = decode_service_command(&service_command)?;
                let mut state = shared_state.lock().expect("lock fake ADB state");
                state.shell_service_commands.push(service_command);
                state.shell_commands.push(command.clone());
                drop(state);
                if let Some(authorized) = parse_authorized_command(&command) {
                    handle_authorized_shell(stream, shared_state, &command, authorized)?;
                } else {
                    handle_read_only_shell(stream, shared_state, &command)?;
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
        let mut state = shared_state.lock().expect("lock fake ADB state");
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
    if matches!(&operation, AuthorizedCommand::Bootstrap { .. })
        && shared_state.lock().expect("lock fake ADB state").behavior
            == ServerBehavior::BootstrapExitBeforeAuthority
    {
        return write_shell_result(stream, b"", b"flock: Bad file descriptor", 121);
    }

    let operation_id = match &operation {
        AuthorizedCommand::Bootstrap { operation_id, .. }
        | AuthorizedCommand::PublishStream { operation_id, .. }
        | AuthorizedCommand::PublishDirectory { operation_id, .. } => operation_id,
        AuthorizedCommand::Cleanup { cleanup_id, .. } => cleanup_id,
        AuthorizedCommand::JournalStatus { query_id, .. } => query_id,
    };
    let authority = shared_state
        .lock()
        .expect("lock fake ADB state")
        .mutation_authority_frame(operation_id, &operation)?;
    write_shell_frame(stream, 1, &authority)?;
    if matches!(&operation, AuthorizedCommand::Bootstrap { .. })
        && shared_state.lock().expect("lock fake ADB state").behavior
            == ServerBehavior::BootstrapExitAfterAuthorityBeforeReady
    {
        write_shell_result(stream, b"", b"flock: Bad file descriptor", 121)?;
        stream.shutdown(std::net::Shutdown::Write)?;
        let mut premature_input = Vec::new();
        stream.read_to_end(&mut premature_input)?;
        if !premature_input.is_empty() {
            shared_state
                .lock()
                .expect("lock fake ADB state")
                .failures
                .push(format!(
                    "host sent {} shell-v2 input bytes before READY",
                    premature_input.len()
                ));
        }
        return Ok(());
    }
    let ready = format!("READY {operation_id}\n");
    write_shell_frame(stream, 1, ready.as_bytes())?;
    let payload = match read_committed_payload(stream, operation_id) {
        Ok(payload) => payload,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::UnexpectedEof
            ) && matches!(
                shared_state.lock().expect("lock fake ADB state").behavior,
                ServerBehavior::DeviceIdentityChangesBeforeMutation
                    | ServerBehavior::DeviceIdentityChangesBeforeDirectory
                    | ServerBehavior::ShellAuthorityChangesBeforeMutation
                    | ServerBehavior::ShellAuthorityChangesBeforeCleanup
                    | ServerBehavior::AbiChangesBeforeHelperExecution
                    | ServerBehavior::HelperChangesAfterReview
            ) =>
        {
            return Ok(())
        }
        Err(error) => return Err(error),
    };

    if matches!(&operation, AuthorizedCommand::Cleanup { .. }) {
        let mut state = shared_state.lock().expect("lock fake ADB state");
        match state.behavior {
            ServerBehavior::DisconnectBeforeCleanupJournalStart => return Ok(()),
            ServerBehavior::DisconnectBeforeCleanupThenMalformedJournalStatus => {
                state.behavior = ServerBehavior::MalformedJournalStatus;
                return Ok(());
            }
            _ => {}
        }
    }

    let (stdout, disconnect) = {
        let mut state = shared_state.lock().expect("lock fake ADB state");
        match operation {
            AuthorizedCommand::Bootstrap {
                operation_id,
                top_operation_id,
                owner_id,
            } => {
                if state.behavior == ServerBehavior::ProcessIdReusedByNewOwner
                    && !state.remote_writer_lock_root_exists
                {
                    state.remote_writer_lock_root_exists = true;
                    state.remote_writer_lock_owner =
                        Some(format!("stale-owner-pid-{}", std::process::id()));
                }
                if state.remote_writer_lock_root_exists {
                    let previous_owner = state.remote_writer_lock_owner.clone();
                    let previous_quiescent = previous_owner
                        .as_deref()
                        .and_then(|owner| {
                            state
                                .remote_journals
                                .iter()
                                .find(|(_, journal)| journal.owner_id.as_deref() == Some(owner))
                                .map(|(operation, journal)| {
                                    fake_journal_proves_stale_owner_quiescence(operation, journal)
                                })
                        })
                        .unwrap_or(false);
                    if state.remote_writer_active
                        || !previous_quiescent
                        || previous_owner.as_deref() == Some(owner_id.as_str())
                    {
                        state
                            .failures
                            .push("ROM writer lock lacked durable quiescence proof".to_owned());
                        return write_shell_result(
                            stream,
                            b"",
                            b"ROM writer lock lacked durable quiescence proof",
                            1,
                        );
                    }
                    state
                        .retired_writer_lock_owners
                        .push(previous_owner.expect("quiescence proof requires a previous owner"));
                    state.remote_writer_lock_owner = None;
                }
                state.remote_writer_lock_root_exists = true;
                if state.behavior == ServerBehavior::ConnectionLossDuringLockAcquisition {
                    state.remote_writer_active = true;
                    return Ok(());
                }
                state.remote_writer_lock_owner = Some(owner_id.clone());
                let transaction_digest = command
                    .split_once(": EMUCHEF_TRANSACTION_DIGEST ")
                    .and_then(|(_, record)| record.lines().next())
                    .map(str::trim)
                    .filter(|digest| digest.len() == 64)
                    .map(str::to_owned);
                let mut journal = FakeRemoteJournal {
                    owner_id: Some(owner_id),
                    transaction_digest,
                    ..FakeRemoteJournal::default()
                };
                journal.invocations.insert(operation_id.clone(), Some(0));
                journal.started_invocations.insert(operation_id.clone());
                state.remote_journals.insert(top_operation_id, journal);
                state.helper_root_exists = true;
                state.helper_payload_bytes += payload.len();
                state.helper_digest = Some(hex::encode(Sha256::digest(&payload)));
                state.remote_writer_active = false;
                (
                    format!("BOOTSTRAP_OK {operation_id} {TEST_HELPER_ROOT_IDENTITY}\n")
                        .into_bytes(),
                    false,
                )
            }
            AuthorizedCommand::PublishStream {
                path,
                precondition,
                digest,
                operation_id,
                top_operation_id,
                owner_id,
                length,
            } => {
                if !state.remote_writer_lock_root_exists
                    || state.remote_writer_lock_owner.as_deref() != Some(owner_id.as_str())
                {
                    state
                        .failures
                        .push("file publication lacked transaction writer ownership".to_owned());
                    return write_shell_result(stream, b"", b"ROM writer lock owner mismatch", 1);
                }
                let actual_digest = hex::encode(Sha256::digest(&payload));
                if payload.len() as u64 != length || actual_digest != digest {
                    return write_shell_result(
                        stream,
                        b"",
                        b"test helper received unexpected payload",
                        1,
                    );
                }
                if !publication_target_matches_precondition(
                    &path,
                    &precondition,
                    &state.files,
                    &state.file_identities,
                    &state.directories,
                ) {
                    state
                        .failures
                        .push("file publication target precondition changed".to_owned());
                    return write_shell_result(
                        stream,
                        b"",
                        b"file publication target precondition changed",
                        1,
                    );
                }
                let Some(missing_parents) =
                    publication_parent_plan(&path, &state.files, &state.directories)
                else {
                    state
                        .failures
                        .push("file publication parent was not a directory".to_owned());
                    return write_shell_result(
                        stream,
                        b"",
                        b"file publication parent was not a directory",
                        1,
                    );
                };
                let fail_after_publish = state.behavior
                    == ServerBehavior::PartialPublishFailureAfterWrite
                    && state.publish_dispatches == 0;
                let fail_before_publish = state.behavior
                    == ServerBehavior::LegacyV1PartialPublishFailureOnSecondDispatch
                    && state.publish_dispatches == 1;
                let legacy_v1_status = (state.behavior
                    == ServerBehavior::LegacyV1PartialPublishFailureOnSecondDispatch)
                    .then(|| {
                        legacy_v1_publish_status(
                            &operation_id,
                            if fail_before_publish {
                                "failed"
                            } else {
                                "complete"
                            },
                            &path,
                            &payload,
                            state.files.get(&path).map(Vec::as_slice),
                        )
                    });
                state.publish_dispatches += 1;
                state.published_payloads.push(payload.clone());
                if state.behavior == ServerBehavior::FileHelperResponseMismatch {
                    if let Some(journal) = state.remote_journals.get_mut(&top_operation_id) {
                        journal.invocations.insert(operation_id.clone(), Some(37));
                    }
                    state.remote_writer_active = false;
                    return write_shell_result(
                        stream,
                        b"HELPER_STDOUT_MARKER",
                        b"HELPER_STDERR_MARKER",
                        37,
                    );
                }
                if fail_before_publish {
                    if let Some(journal) = state.remote_journals.get_mut(&top_operation_id) {
                        journal.started_invocations.insert(operation_id.clone());
                        journal.invocations.insert(operation_id.clone(), Some(37));
                        journal.publish_statuses.insert(
                            operation_id.clone(),
                            legacy_v1_status
                                .expect("legacy status is recorded for this invocation"),
                        );
                    }
                    state.remote_writer_active = false;
                    return write_shell_result(
                        stream,
                        b"LEGACY_PARTIAL_PUBLISH_MARKER",
                        b"simulated failure before the second publication",
                        37,
                    );
                }
                materialize_publication_parents(&mut state, missing_parents);
                let inode = state.next_inode;
                state.next_inode += 1;
                state
                    .file_identities
                    .insert(path.clone(), format!("8:{inode}"));
                state.directories.remove(&path);
                state.files.insert(path, payload);
                #[cfg(unix)]
                let writer_continues = matches!(
                    state.behavior,
                    ServerBehavior::RemoteWriterContinuesAfterHostDisconnect
                );
                #[cfg(not(unix))]
                let writer_continues = false;
                if let Some(journal) = state.remote_journals.get_mut(&top_operation_id) {
                    journal.started_invocations.insert(operation_id.clone());
                    journal.invocations.insert(
                        operation_id.clone(),
                        if writer_continues {
                            None
                        } else if fail_after_publish {
                            Some(37)
                        } else {
                            Some(0)
                        },
                    );
                    if let Some(status) = legacy_v1_status {
                        journal.publish_statuses.insert(operation_id, status);
                    }
                }
                if state.behavior == ServerBehavior::CancelAfterFirstFilePayload {
                    state
                        .cancellation_token
                        .as_ref()
                        .expect("cancellation test installs the Engine token")
                        .request();
                }
                if fail_after_publish {
                    state.remote_writer_active = false;
                    return write_shell_result(
                        stream,
                        b"PARTIAL_PUBLISH_MARKER",
                        b"simulated failure after publication",
                        37,
                    );
                }
                state.remote_writer_active = writer_continues;
                (
                    format!("APPLIED {digest} {length}\n").into_bytes(),
                    writer_continues,
                )
            }
            AuthorizedCommand::PublishDirectory {
                path,
                operation_id,
                top_operation_id,
                owner_id,
            } => {
                if !state.remote_writer_lock_root_exists
                    || state.remote_writer_lock_owner.as_deref() != Some(owner_id.as_str())
                {
                    state.failures.push(
                        "directory publication lacked transaction writer ownership".to_owned(),
                    );
                    return write_shell_result(stream, b"", b"ROM writer lock owner mismatch", 1);
                }
                if state.directories.contains_key(&path) || state.files.contains_key(&path) {
                    state
                        .failures
                        .push("directory publication target was not absent".to_owned());
                    return write_shell_result(
                        stream,
                        b"",
                        b"directory publication target was not absent",
                        1,
                    );
                }
                let Some(missing_parents) =
                    publication_parent_plan(&path, &state.files, &state.directories)
                else {
                    state
                        .failures
                        .push("directory publication parent was not a directory".to_owned());
                    return write_shell_result(
                        stream,
                        b"",
                        b"directory publication parent was not a directory",
                        1,
                    );
                };
                if let Some(journal) = state.remote_journals.get_mut(&top_operation_id) {
                    journal.started_invocations.insert(operation_id.clone());
                    journal.invocations.insert(operation_id.clone(), Some(0));
                }
                materialize_publication_parents(&mut state, missing_parents);
                let identity = format!("8:{}", state.next_inode);
                state.next_inode += 1;
                state.directories.insert(path, identity);
                state.remote_writer_active = false;
                state.directory_dispatches += 1;
                (
                    format!("DIRECTORY_CREATED {operation_id}\n").into_bytes(),
                    false,
                )
            }
            AuthorizedCommand::Cleanup {
                operation_id,
                cleanup_id,
                owner_id,
            } => {
                if !state.remote_writer_lock_root_exists
                    || state.remote_writer_lock_owner.as_deref() != Some(owner_id.as_str())
                    || state
                        .remote_journals
                        .get(&operation_id)
                        .and_then(|journal| journal.owner_id.as_deref())
                        != Some(owner_id.as_str())
                {
                    state
                        .failures
                        .push("cleanup lacked transaction writer ownership".to_owned());
                    return write_shell_result(stream, b"", b"ROM writer lock owner mismatch", 1);
                }
                if state.behavior == ServerBehavior::DelayedReleaseAfterOwnershipChanges {
                    let Some(delayed_owner) = state.retired_writer_lock_owners.last().cloned()
                    else {
                        state
                            .failures
                            .push("delayed release had no retired owner identity".to_owned());
                        return write_shell_result(
                            stream,
                            b"",
                            b"delayed owner identity was unavailable",
                            1,
                        );
                    };
                    if delayed_owner == owner_id
                        || state.remote_writer_lock_owner.as_deref() != Some(owner_id.as_str())
                    {
                        state
                            .failures
                            .push("delayed release did not belong to a replaced owner".to_owned());
                        return write_shell_result(
                            stream,
                            b"",
                            b"delayed owner identity was ambiguous",
                            1,
                        );
                    }
                    state.delayed_release_attempted_owner = Some(delayed_owner);
                    if state.remote_writer_lock_owner.as_deref()
                        == state.delayed_release_attempted_owner.as_deref()
                    {
                        state.remote_writer_lock_owner = None;
                        state.remote_writer_lock_root_exists = false;
                    }
                    state.delayed_release_preserved_owner = state.remote_writer_lock_owner.clone();
                    if state.delayed_release_preserved_owner.as_deref() != Some(owner_id.as_str()) {
                        state
                            .failures
                            .push("stale owner release changed the current lock owner".to_owned());
                        return write_shell_result(
                            stream,
                            b"",
                            b"stale owner release changed the current lock owner",
                            1,
                        );
                    }
                }
                let behavior = state.behavior;
                let pending = behavior == ServerBehavior::CleanupRemainsPending;
                let invocation_records_complete = state
                    .remote_journals
                    .get(&operation_id)
                    .is_some_and(|journal| {
                        journal
                            .invocations
                            .values()
                            .all(|status| *status == Some(0))
                    });
                if !invocation_records_complete {
                    let invocation_statuses = state
                        .remote_journals
                        .get(&operation_id)
                        .map(|journal| format!("{:?}", journal.invocations))
                        .unwrap_or_else(|| "unavailable".to_owned());
                    let message =
                        format!("ROM invocation journal is incomplete: {invocation_statuses}");
                    return write_shell_result(stream, b"", message.as_bytes(), 1);
                }
                let Some(transaction_digest) = state
                    .remote_journals
                    .get(&operation_id)
                    .and_then(|journal| journal.transaction_digest.clone())
                else {
                    return write_shell_result(
                        stream,
                        b"",
                        b"ROM transaction journal is incomplete",
                        1,
                    );
                };
                let acknowledged_owner_id = if behavior == ServerBehavior::CleanupOwnerMismatch {
                    let mut replacement = owner_id.clone();
                    let final_nibble = replacement.pop().expect("owner identity is non-empty");
                    replacement.push(if final_nibble == '0' { '1' } else { '0' });
                    replacement
                } else {
                    owner_id.clone()
                };
                assert!(super::valid_writer_owner_id(&acknowledged_owner_id));
                if behavior == ServerBehavior::CleanupOwnerMismatch {
                    assert_ne!(acknowledged_owner_id, owner_id);
                }
                let owner_record =
                    format!("OWNER {operation_id} {acknowledged_owner_id} {transaction_digest}");
                let disposition = if pending { "pending" } else { "cleaned" };
                if behavior == ServerBehavior::TerminalEvidencePublicationFails {
                    state
                        .remote_journals
                        .get_mut(&operation_id)
                        .expect("validated fake journal")
                        .started_invocations
                        .insert(cleanup_id);
                    state.remote_writer_active = true;
                    return write_shell_result(
                        stream,
                        b"",
                        b"terminal evidence publication failed",
                        1,
                    );
                }
                {
                    let journal = state
                        .remote_journals
                        .get_mut(&operation_id)
                        .expect("validated fake journal");
                    journal.started_invocations.insert(cleanup_id.clone());
                    journal.terminal = Some(disposition.to_owned());
                }
                state.helper_root_exists = pending;
                if pending {
                    // Cleanup can finish quiescently while reporting that helper artifacts remain.
                    let journal = state
                        .remote_journals
                        .get_mut(&operation_id)
                        .expect("validated fake journal");
                    journal.cleanup_lock_disposition = Some("retained".to_owned());
                    journal.invocations.insert(cleanup_id, Some(0));
                    state.remote_writer_active = false;
                    return write_shell_result(
                        stream,
                        format!("QUIESCENT {operation_id} {owner_record} pending lock=retained\n")
                            .as_bytes(),
                        &[],
                        0,
                    );
                }
                {
                    let journal = state
                        .remote_journals
                        .get_mut(&operation_id)
                        .expect("validated fake journal");
                    journal.invocations.insert(cleanup_id, Some(0));
                    journal.cleanup_lock_disposition = Some("retained".to_owned());
                }
                if behavior == ServerBehavior::CrashDuringLockRelease {
                    state.remote_writer_active = false;
                    return Ok(());
                }
                state.retired_writer_lock_owners.push(owner_id.clone());
                state.remote_writer_lock_owner = None;
                state.remote_writer_lock_root_exists = false;
                state.remote_writer_active = false;
                (
                    format!(
                        "QUIESCENT {operation_id} {owner_record} {disposition} lock=released\n"
                    )
                    .into_bytes(),
                    false,
                )
            }
            AuthorizedCommand::JournalStatus {
                operation_id,
                invocation_ids,
                owner_id,
                expected_helper_digest,
                ..
            } => {
                if state.behavior == ServerBehavior::MalformedJournalStatus {
                    write_shell_result(stream, b"MALFORMED JOURNAL STATUS\n", &[], 0)?;
                    return Ok(());
                }
                let journal = state.remote_journals.get(&operation_id);
                let terminal = journal
                    .and_then(|journal| journal.terminal.as_deref())
                    .unwrap_or("missing");
                let cleanup_id = format!("{operation_id}-cleanup");
                let helpers = if journal.is_none()
                    || journal.is_some_and(|journal| {
                        journal.owner_id.as_deref() == Some(owner_id.as_str())
                            && invocation_ids
                                .iter()
                                .filter(|invocation_id| {
                                    invocation_id.as_str() != cleanup_id.as_str()
                                })
                                .all(|invocation_id| {
                                    journal.started_invocations.contains(invocation_id)
                                        && journal.invocations.get(invocation_id) == Some(&Some(0))
                                })
                    }) {
                    "complete"
                } else {
                    "incomplete"
                };
                let helper_root = if state.helper_root_exists {
                    "present"
                } else {
                    "absent"
                };
                let helper_artifacts = if state.helper_root_exists {
                    if state.helper_digest.as_deref() == Some(expected_helper_digest.as_str()) {
                        "complete"
                    } else {
                        "invalid"
                    }
                } else {
                    "absent"
                };
                let lock = if !state.remote_writer_lock_root_exists {
                    "absent"
                } else if state.remote_writer_lock_owner.is_some() {
                    "owned"
                } else {
                    "empty"
                };
                let owner = if state.remote_writer_lock_root_exists {
                    state.remote_writer_lock_owner.as_deref().unwrap_or("none")
                } else {
                    "none"
                };
                let writer = if state.remote_writer_active {
                    "busy"
                } else {
                    "idle"
                };
                let foreign_staged_owners = if state.remote_writer_active {
                    "unknown"
                } else {
                    state
                        .foreign_staged_owners_digest
                        .as_deref()
                        .unwrap_or("none")
                };
                let transaction = journal
                    .and_then(|journal| journal.transaction_digest.as_deref())
                    .unwrap_or("missing");
                let cleanup_started = journal.is_some_and(|journal| {
                    journal.started_invocations.contains(&cleanup_id)
                        || journal.invocations.contains_key(&cleanup_id)
                });
                let cleanup_complete = journal.is_some_and(|journal| {
                    journal.started_invocations.contains(&cleanup_id)
                        && journal.invocations.get(&cleanup_id) == Some(&Some(0))
                        && matches!(
                            journal.cleanup_lock_disposition.as_deref(),
                            Some("released" | "retained")
                        )
                });
                let cleanup_invocation = if cleanup_complete {
                    "complete"
                } else if cleanup_started {
                    "incomplete"
                } else {
                    "not_started"
                };
                let cleanup_lock = if cleanup_invocation == "not_started" {
                    "not_applicable"
                } else {
                    journal
                        .and_then(|journal| journal.cleanup_lock_disposition.as_deref())
                        .unwrap_or("unknown")
                };
                let statusless_recovery_records = if state.behavior
                    == ServerBehavior::PartialPublishFailureAfterWrite
                {
                    journal
                            .into_iter()
                            .flat_map(|journal| journal.invocations.iter())
                            .filter(|(invocation_id, status)| {
                                invocation_id.starts_with(&format!("{operation_id}-f"))
                                    && invocation_ids
                                        .iter()
                                        .any(|requested| requested == *invocation_id)
                                    && **status == Some(37)
                            })
                            .map(|(invocation_id, _)| {
                                format!(
                                    "PUBLISH_STATUS {invocation_id} missing\nRECOVERY_ROOT {invocation_id} present\nRECOVERY_FILE {invocation_id} stage absent\nRECOVERY_FILE {invocation_id} original absent\n"
                                )
                            })
                            .collect::<String>()
                } else {
                    String::new()
                };
                let legacy_publish_status_records = journal
                    .map(|journal| {
                        invocation_ids
                            .iter()
                            .filter_map(|invocation_id| {
                                let status = journal.publish_statuses.get(invocation_id)?;
                                Some(format!(
 "PUBLISH_STATUS {invocation_id} {status}\nRECOVERY_ROOT {invocation_id} present\nRECOVERY_FILE {invocation_id} stage absent\nRECOVERY_FILE {invocation_id} original absent\n"
                                ))
                            })
                            .collect::<String>()
                    })
                    .unwrap_or_default();
                (
                format!(
                    "JOURNAL {operation_id} owner={owner} lock={lock} writer={writer} terminal={terminal} helpers={helpers} cleanupInvocation={cleanup_invocation} cleanupLock={cleanup_lock} helperRoot={helper_root} helperArtifacts={helper_artifacts} foreignStagedOwners={foreign_staged_owners} transaction={transaction}\n{legacy_publish_status_records}{statusless_recovery_records}"
                )
                .into_bytes(),
                    false,
                )
            }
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

fn valid_helper_relative_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.ends_with('/')
        && !path.contains("//")
        && !path
            .split('/')
            .any(|component| component.is_empty() || matches!(component, "." | ".."))
        && !path.bytes().any(|byte| byte < b' ' || byte == 0x7f)
}

/// Returns missing parents in root-to-leaf order, or `None` when a file blocks the path.
fn publication_parent_plan(
    path: &str,
    files: &BTreeMap<String, Vec<u8>>,
    directories: &BTreeMap<String, String>,
) -> Option<Vec<String>> {
    let Some((parent_path, _)) = path.rsplit_once('/') else {
        return Some(Vec::new());
    };
    let mut missing_parents = Vec::new();
    let mut parent = String::new();
    for (index, component) in parent_path.split('/').enumerate() {
        if index > 0 {
            parent.push('/');
        }
        parent.push_str(component);
        if files.contains_key(&parent) {
            return None;
        }
        if !directories.contains_key(&parent) {
            missing_parents.push(parent.clone());
        }
    }
    Some(missing_parents)
}

/// Checks the file target against the identity and content captured during review.
fn publication_target_matches_precondition(
    path: &str,
    precondition: &str,
    files: &BTreeMap<String, Vec<u8>>,
    file_identities: &BTreeMap<String, String>,
    directories: &BTreeMap<String, String>,
) -> bool {
    let mut fields = precondition.split('|');
    match fields.next() {
        Some("absent") => {
            fields.next().is_none() && !files.contains_key(path) && !directories.contains_key(path)
        }
        Some("file") => {
            let (Some(expected_identity), Some(expected_digest), None) =
                (fields.next(), fields.next(), fields.next())
            else {
                return false;
            };
            let Some(contents) = files.get(path) else {
                return false;
            };
            file_identities.get(path).is_some_and(|identity| {
                identity == expected_identity
                    && hex::encode(Sha256::digest(contents)) == expected_digest
            })
        }
        Some("directory") => {
            let (Some(expected_identity), None) = (fields.next(), fields.next()) else {
                return false;
            };
            directories
                .get(path)
                .is_some_and(|identity| identity == expected_identity)
        }
        _ => false,
    }
}

/// Adds planned parents with consistent identities for file and directory publication.
fn materialize_publication_parents(state: &mut ServerState, parents: Vec<String>) {
    for parent in parents {
        if state.directories.contains_key(&parent) {
            continue;
        }
        let identity = if parent == SETUP_LOCATION {
            TEST_SETUP_LOCATION_IDENTITY.to_owned()
        } else {
            let identity = format!("8:{}", state.next_inode);
            state.next_inode += 1;
            identity
        };
        state.directories.insert(parent, identity);
    }
}

/// Matches the stale-owner evidence rules used after the Engine settles an operation.
fn fake_journal_proves_stale_owner_quiescence(
    operation_id: &str,
    journal: &FakeRemoteJournal,
) -> bool {
    let bootstrap_id = format!("{operation_id}-bootstrap");
    let cleanup_id = format!("{operation_id}-cleanup");
    let file_prefix = format!("{operation_id}-f");
    let directory_prefix = format!("{operation_id}-d");
    let cleanup_started = journal.started_invocations.contains(&cleanup_id);
    let cleanup_is_consistent = if cleanup_started {
        matches!(journal.terminal.as_deref(), Some("cleaned" | "pending"))
            && journal.invocations.get(&cleanup_id) == Some(&Some(0))
            && matches!(
                journal.cleanup_lock_disposition.as_deref(),
                Some("released" | "retained")
            )
    } else {
        journal.terminal.is_none()
            && !journal.invocations.contains_key(&cleanup_id)
            && journal.cleanup_lock_disposition.is_none()
    };

    journal
        .transaction_digest
        .as_deref()
        .is_some_and(super::is_sha256)
        && journal.started_invocations.contains(&bootstrap_id)
        && journal.invocations.get(&bootstrap_id) == Some(&Some(0))
        && cleanup_is_consistent
        && journal
            .invocations
            .keys()
            .all(|invocation| journal.started_invocations.contains(invocation))
        && journal.started_invocations.iter().all(|invocation| {
            if invocation == &bootstrap_id || invocation == &cleanup_id {
                return journal.invocations.get(invocation) == Some(&Some(0));
            }
            let index = invocation
                .strip_prefix(&file_prefix)
                .or_else(|| invocation.strip_prefix(&directory_prefix));
            index.is_some_and(|index| {
                index.len() == 6
                    && index.bytes().all(|byte| byte.is_ascii_digit())
                    && match journal.invocations.get(invocation) {
                        Some(None) => true,
                        Some(Some(status)) => (0..=255).contains(status),
                        None => false,
                    }
            })
        })
}

/// Reports whether another file, directory, or cleanup mutation follows the first file publish.
pub(super) fn later_mutation_dispatched_after_first_file(commands: &[String]) -> bool {
    let mut first_file_seen = false;
    for command in commands {
        match parse_authorized_command(command) {
            Some(AuthorizedCommand::PublishStream { .. }) if first_file_seen => return true,
            Some(AuthorizedCommand::PublishStream { .. }) => first_file_seen = true,
            Some(
                AuthorizedCommand::PublishDirectory { .. } | AuthorizedCommand::Cleanup { .. },
            ) if first_file_seen => {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn owner_id_from_journal_record(command: &str, operation_id: &str) -> Option<String> {
    command.split("OWNER ").skip(1).find_map(|record| {
        let mut fields = record.split_ascii_whitespace();
        if fields.next()? == operation_id {
            fields.next().map(|owner_id| owner_id.to_owned())
        } else {
            None
        }
    })
}

fn parse_authorized_command(command: &str) -> Option<AuthorizedCommand> {
    let (_, suffix) = command.rsplit_once("AUTH-END")?;
    let (_, after_authority) = suffix.split_once(';')?;
    let inner_command = if let Some((mutex_preamble, inner)) =
        after_authority.split_once(": EMUCHEF_WRITER_MUTEX;")
    {
        if !mutex_preamble.contains("toybox flock -n -x 9 9<&9")
            || !mutex_preamble.contains(super::ROM_WRITER_MUTEX_PATH)
        {
            return None;
        }
        inner
    } else if after_authority.contains(": JOURNAL_STATUS ") {
        after_authority
    } else {
        return None;
    };
    let command = inner_command.trim();
    let command = command.strip_prefix("exec ").unwrap_or(command);
    if command.contains("printf 'QUIESCENT ") {
        let output_tail = command.split_once("printf 'QUIESCENT ")?.1;
        let format_end = output_tail.find("' ")?;
        let operation_token = output_tail[format_end + 2..]
            .split([';', '\n'])
            .next()?
            .split_ascii_whitespace()
            .next()?;
        let operation_id = operation_token
            .strip_prefix('\'')
            .and_then(|value| value.strip_suffix('\''))
            .or_else(|| {
                operation_token
                    .strip_prefix('"')
                    .and_then(|value| value.strip_suffix('"'))
            })
            .unwrap_or(operation_token);
        if !super::valid_operation_id(operation_id) {
            return None;
        }
        let owner_id = owner_id_from_journal_record(command, operation_id)?;
        let operation_id = operation_id.to_owned();
        let cleanup_id = format!("{operation_id}-cleanup");
        return Some(AuthorizedCommand::Cleanup {
            operation_id,
            cleanup_id,
            owner_id,
        });
    }
    if let Some((_, status_tail)) = command.split_once(": JOURNAL_STATUS ") {
        let operation_id = status_tail
            .lines()
            .next()?
            .trim_end_matches(';')
            .trim()
            .to_owned();
        let owner_id = owner_id_from_journal_record(command, &operation_id)?;
        let query_id = command
            .strip_prefix("printf 'READY ")?
            .split("\\n'")
            .next()?
            .to_owned();
        let expected_helper_digest = command
            .split_once("if [ \"$helper_digest\" = ")?
            .1
            .split_once(" ]; then helperArtifacts=complete")?
            .0
            .strip_prefix('\'')?
            .strip_suffix('\'')?
            .to_owned();
        if !super::is_sha256(&expected_helper_digest) {
            return None;
        }
        let mut invocation_ids = Vec::new();
        let invocation_suffixes = command
            .split_once("for invocation_token in ")?
            .1
            .split_once("; do")?
            .0;
        for token in invocation_suffixes.split_ascii_whitespace() {
            let token = token.strip_prefix('\'')?.strip_suffix('\'')?;
            if matches!(token, "bootstrap" | "cleanup") {
                invocation_ids.push(format!("{operation_id}-{token}"));
                continue;
            }
            let (kind, digits) = token.split_at(1);
            if !matches!(kind, "f" | "d") {
                return None;
            }
            if let Some((start, end)) = digits.split_once('-') {
                if start.len() != 6
                    || end.len() != 6
                    || !start.bytes().all(|byte| byte.is_ascii_digit())
                    || !end.bytes().all(|byte| byte.is_ascii_digit())
                {
                    return None;
                }
                let start = start.parse::<u32>().ok()?;
                let end = end.parse::<u32>().ok()?;
                if start > end {
                    return None;
                }
                for index in start..=end {
                    invocation_ids.push(format!("{operation_id}-{kind}{index:06}"));
                }
            } else {
                if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
                    return None;
                }
                invocation_ids.push(format!("{operation_id}-{token}"));
            }
        }
        if invocation_ids.iter().any(|id| {
            !super::valid_operation_id(id) || super::invocation_phase(&operation_id, id).is_none()
        }) {
            return None;
        }
        return Some(AuthorizedCommand::JournalStatus {
            operation_id,
            query_id,
            invocation_ids,
            owner_id,
            expected_helper_digest,
        });
    }
    if let Some(rest) = command.strip_prefix("printf 'READY ") {
        let operation_id = rest.split("\\n'").next()?.to_owned();
        let top_operation_id = top_operation_id_from_journal(command)?;
        let owner_id = owner_id_from_journal_record(command, &top_operation_id)?;
        return Some(AuthorizedCommand::Bootstrap {
            operation_id,
            top_operation_id,
            owner_id,
        });
    }
    if let Some((_, rest)) = command.split_once(" publish-stream ") {
        let mut fields = rest.split_ascii_whitespace();
        let path = fields.next()?.trim_matches('\'').to_owned();
        if !valid_helper_relative_path(&path) {
            return None;
        }
        let precondition = fields.next()?.trim_matches('\'').to_owned();
        let digest = fields.next()?.to_owned();
        let operation_id = fields.next()?.to_owned();
        let length_token = fields.next()?;
        let length = length_token
            .strip_suffix(';')
            .unwrap_or(length_token)
            .parse()
            .ok()?;
        let top_operation_id = top_operation_id_from_journal(command)?;
        let owner_id = owner_id_from_journal_record(command, &top_operation_id)?;
        return Some(AuthorizedCommand::PublishStream {
            path,
            precondition,
            digest,
            operation_id,
            top_operation_id,
            owner_id,
            length,
        });
    }
    if let Some((_, rest)) = command.split_once(" publish-directory ") {
        let mut fields = rest.split_ascii_whitespace();
        let path = fields.next()?.trim_matches('\'').to_owned();
        if !valid_helper_relative_path(&path) {
            return None;
        }
        if fields.next()? != "absent" {
            return None;
        }
        let operation_field = fields.next()?;
        let operation_id = operation_field
            .strip_suffix(';')
            .unwrap_or(operation_field)
            .to_owned();
        let top_operation_id = top_operation_id_from_journal(command)?;
        let owner_id = owner_id_from_journal_record(command, &top_operation_id)?;
        return Some(AuthorizedCommand::PublishDirectory {
            path,
            operation_id,
            top_operation_id,
            owner_id,
        });
    }
    None
}

fn top_operation_id_from_journal(command: &str) -> Option<String> {
    command
        .split_once("'DISPATCH ")?
        .1
        .split_ascii_whitespace()
        .next()
        .map(str::to_owned)
}

impl ServerState {
    fn mutation_authority_frame(
        &mut self,
        operation_id: &str,
        operation: &AuthorizedCommand,
    ) -> io::Result<Vec<u8>> {
        let substituted_device = self.behavior
            == ServerBehavior::DeviceIdentityChangesBeforeMutation
            || (self.behavior == ServerBehavior::DeviceIdentityChangesBeforeDirectory
                && matches!(operation, AuthorizedCommand::PublishDirectory { .. }));
        let privilege_changed = self.behavior
            == ServerBehavior::ShellAuthorityChangesBeforeMutation
            || (self.behavior == ServerBehavior::ShellAuthorityChangesBeforeCleanup
                && matches!(operation, AuthorizedCommand::Cleanup { .. }));
        let (uid, context) = if privilege_changed {
            ("0", "u:r:su:s0")
        } else {
            ("2000", "u:r:shell:s0")
        };
        let serial = if substituted_device {
            "substituted-device"
        } else if self.serial == crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL {
            crate::qualification_build::CONTROLLED_ROM_ANDROID_SERIAL
        } else {
            self.serial.as_str()
        };
        let mut properties = test_device_identity_properties(serial);
        if !matches!(operation, AuthorizedCommand::JournalStatus { .. })
            && self.serial.starts_with("emulator-")
        {
            let avd_name = if self.behavior == ServerBehavior::AvdIdentityChangesBeforeMutation {
                "Substituted-AVD"
            } else {
                crate::qualification_build::CONTROLLED_ROM_AVD_NAME
            };
            properties.push_str(&format!("QEMU=1\nAVD_NAME={avd_name}\n"));
        }
        let helper_required = matches!(
            operation,
            AuthorizedCommand::PublishStream { .. } | AuthorizedCommand::PublishDirectory { .. }
        );
        let abi = if helper_required
            && self.behavior == ServerBehavior::AbiChangesBeforeHelperExecution
        {
            "x86_64"
        } else {
            "arm64-v8a"
        };
        let mut helper_digest = if helper_required {
            self.helper_digest.as_deref().unwrap_or_default().to_owned()
        } else {
            String::new()
        };
        if helper_required && self.behavior == ServerBehavior::HelperChangesAfterReview {
            if helper_digest.is_empty() {
                helper_digest = "0".repeat(64);
            } else {
                let replacement = if helper_digest.starts_with('0') {
                    '1'
                } else {
                    '0'
                };
                helper_digest.replace_range(0..1, &replacement.to_string());
            }
            self.helper_digest = Some(helper_digest.clone());
            self.helper_replacements += 1;
        }
        super::service_authority_frame(operation_id, uid, context, abi, &helper_digest, &properties)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    fn read_only_output(&mut self, command: &str) -> io::Result<Vec<u8>> {
        if command == "getprop" {
            self.getprop_count += 1;
            if self
                .catalog_change_on_getprop
                .as_ref()
                .is_some_and(|(number, _, _)| *number == self.getprop_count)
            {
                let (_, path, contents) = self
                    .catalog_change_on_getprop
                    .take()
                    .expect("configured catalog change is present");
                std::fs::write(path, contents)?;
            }
            let model = if self.behavior == ServerBehavior::MissingProductModel {
                ""
            } else {
                "[ro.product.model]: [AYANEO Pocket S mini]\n"
            };
            let api_level = if self.behavior == ServerBehavior::MissingApiLevel {
                ""
            } else {
                "[ro.build.version.sdk]: [33]\n"
            };
            return Ok(format!(
                "[ro.serialno]: [{}]\n[ro.build.fingerprint]: [AYANEO/pocket_s_mini/test]\n[ro.product.manufacturer]: [AYANEO]\n[ro.product.brand]: [AYANEO]\n{}[ro.product.name]: [pocket_s_mini]\n[ro.product.device]: [pocket_s_mini]\n[ro.product.board]: [handheld]\n[ro.hardware]: [handheld]\n[ro.product.cpu.abilist]: [arm64-v8a]\n[ro.build.version.release]: [13]\n{}",
                self.serial, model, api_level
            )
            .into_bytes());
        }
        if command.contains("EMUCHEF_ROM_OWNER_PROBE") {
            let Some(owner_id) = self.remote_writer_lock_owner.as_deref() else {
                return Ok(b"NONE\n".to_vec());
            };
            let Some((operation_id, journal)) = self
                .remote_journals
                .iter()
                .find(|(_, journal)| journal.owner_id.as_deref() == Some(owner_id))
            else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "active fake writer owner has no transaction journal",
                ));
            };
            let Some(transaction_digest) = journal.transaction_digest.as_deref() else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "active fake writer owner has no transaction digest",
                ));
            };
            return Ok(
                format!("OWNER {operation_id} {owner_id} {transaction_digest}\n").into_bytes(),
            );
        }
        if command == super::DEVICE_AVD_IDENTITY_COMMAND {
            if self.behavior == ServerBehavior::IdentityObservationIncomplete {
                return Ok(b"QEMU=1\n".to_vec());
            }
            if !self.serial.starts_with("emulator-") {
                return Ok(b"QEMU=0\nAVD_NAME=\n".to_vec());
            }
            return Ok(format!(
                "QEMU=1\nAVD_NAME={}\n",
                crate::qualification_build::CONTROLLED_ROM_AVD_NAME
            )
            .into_bytes());
        }
        if command == "dumpsys mount" {
            self.storage_probe_count += 1;
            if self.storage_probe_failure_on == Some(self.storage_probe_count) {
                self.storage_probe_failure_on = None;
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "configured fake storage probe failure",
                ));
            }
            if self
                .catalog_change_on_storage_probe
                .as_ref()
                .is_some_and(|(probe_number, _, _)| *probe_number == self.storage_probe_count)
            {
                let (_, path, contents) = self
                    .catalog_change_on_storage_probe
                    .take()
                    .expect("configured catalog change is present");
                std::fs::write(path, contents)?;
            }
            return Ok(self.storage_mount_report.clone());
        }
        if command == "sm list-volumes all" {
            return Ok(self.storage_volume_report.clone());
        }
        if command == "id -u" {
            return Ok(b"2000\n".to_vec());
        }
        if command.starts_with("printf 'SERIAL=%s") {
            let android_serial =
                if self.serial == crate::qualification_build::CONTROLLED_ROM_ADB_SERIAL {
                    crate::qualification_build::CONTROLLED_ROM_ANDROID_SERIAL
                } else {
                    self.serial.as_str()
                };
            return Ok(format!(
                "SERIAL={}\nFINGERPRINT=AYANEO/pocket_s_mini/test\nMANUFACTURER=AYANEO\nBRAND=AYANEO\nMODEL=AYANEO Pocket S mini\nPRODUCT=pocket_s_mini\nDEVICE=pocket_s_mini\nBOARD=handheld\nHARDWARE=handheld\nABIS=arm64-v8a\nRELEASE=13\nSDK=33\n",
                android_serial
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
    // ADB shell-v2 stores the terminal exit status in one byte.
    let exit_code = u8::try_from(exit_code)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    write_shell_frame(stream, 3, &[exit_code])
}

#[cfg(test)]
mod authorized_command_tests {
    use super::{
        decode_service_command, parse_authorized_command, publication_parent_plan,
        publication_target_matches_precondition, AuthorizedCommand,
    };
    use crate::device_probe::DetectedDeviceFacts;
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;

    #[test]
    fn cleanup_classification_uses_operation_argument_not_format_tokens() {
        let operation_id = "rom-test-operation";
        let decoy_operation_id = "rom-decoy-operation";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let decoy_owner_id = format!("writer-{}", "c".repeat(64));
        let transaction_digest = "b".repeat(64);
        let command = format!(
            "AUTH-END; if toybox flock -n -x 9 9<&9 {}; then : EMUCHEF_WRITER_MUTEX; printf 'OWNER {} {} {}\\n'; printf 'OWNER {} {} {}\\n'; printf 'QUIESCENT {} %s state=%s\\n' {} 'idle'; fi",
            super::super::ROM_WRITER_MUTEX_PATH,
            decoy_operation_id,
            decoy_owner_id,
            transaction_digest,
            operation_id,
            owner_id,
            transaction_digest,
            decoy_operation_id,
            operation_id,
        );

        assert!(matches!(
            parse_authorized_command(&command),
            Some(AuthorizedCommand::Cleanup {
                operation_id: parsed_operation_id,
                cleanup_id,
                owner_id: parsed_owner_id,
            }) if parsed_operation_id == operation_id
                && cleanup_id == format!("{operation_id}-cleanup")
                && parsed_owner_id == owner_id
        ));
    }

    #[test]
    fn compact_encoded_journaled_publish_is_classified_as_a_mutation() {
        let top_operation_id = "rom-test-operation";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let invocation_id = "rom-test-invocation";
        let transaction_digest = "a".repeat(64);
        let source_digest = "b".repeat(64);
        let helper_digest = "c".repeat(64);
        let helper_path = "/data/local/tmp/.emuchef-rom/copy-commit";
        let helper_command = super::super::helper_publish_stream_command(
            helper_path,
            "/storage/emulated/0",
            "8:90",
            "/data/local/tmp/.emuchef-rom/stage",
            ".emuchef-rom-recovery/rom-test-operation",
            top_operation_id,
            "game.rom",
            "absent",
            &source_digest,
            invocation_id,
            18,
        );
        let journaled_command = super::super::journaled_mutation_command(
            &helper_command,
            top_operation_id,
            &owner_id,
            invocation_id,
            "publish-file",
            &transaction_digest,
        )
        .unwrap();
        let facts = DetectedDeviceFacts {
            serial: Some("device-test".to_owned()),
            ..DetectedDeviceFacts::default()
        };
        let (service_command, _) = super::super::mutation_service_command(
            &journaled_command,
            top_operation_id,
            &facts,
            "arm64-v8a",
            Some((helper_path, &helper_digest)),
        )
        .unwrap();
        let decoded_command = decode_service_command(&service_command).unwrap();

        assert!(matches!(
            parse_authorized_command(&decoded_command),
            Some(AuthorizedCommand::PublishStream {
                operation_id,
                top_operation_id: parsed_top_operation_id,
                length: 18,
                precondition,
                ..
            }) if operation_id == invocation_id
                && parsed_top_operation_id == top_operation_id
                && precondition == "absent"
        ));
    }

    #[test]
    fn file_publication_requires_the_reviewed_target_identity_and_content() {
        let path = "EmuChef/game.rom";
        let contents = b"old ROM bytes".to_vec();
        let digest = hex::encode(Sha256::digest(&contents));
        let files = BTreeMap::from([(path.to_owned(), contents)]);
        let identities = BTreeMap::from([(path.to_owned(), "8:42".to_owned())]);
        let directories = BTreeMap::new();

        assert!(!publication_target_matches_precondition(
            path,
            "absent",
            &files,
            &identities,
            &directories,
        ));
        assert!(publication_target_matches_precondition(
            path,
            &format!("file|8:42|{digest}"),
            &files,
            &identities,
            &directories,
        ));
        assert!(!publication_target_matches_precondition(
            path,
            &format!("file|8:43|{digest}"),
            &files,
            &identities,
            &directories,
        ));
        assert!(!publication_target_matches_precondition(
            path,
            &format!("file|8:42|{}", "0".repeat(64)),
            &files,
            &identities,
            &directories,
        ));
    }

    #[test]
    fn compact_encoded_journaled_directory_publish_keeps_its_invocation_identity() {
        let top_operation_id = "rom-test-operation";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let invocation_id = "rom-test-directory-invocation";
        let transaction_digest = "a".repeat(64);
        let helper_digest = "c".repeat(64);
        let helper_path = "/data/local/tmp/.emuchef-rom/copy-commit";
        let helper_command = super::super::helper_publish_directory_command(
            helper_path,
            "/storage/emulated/0",
            "8:90",
            "/data/local/tmp/.emuchef-rom/stage",
            "EmuChef/empty",
            invocation_id,
        );
        let journaled_command = super::super::journaled_mutation_command(
            &helper_command,
            top_operation_id,
            &owner_id,
            invocation_id,
            "publish-directory",
            &transaction_digest,
        )
        .unwrap();
        let facts = DetectedDeviceFacts {
            serial: Some("device-test".to_owned()),
            ..DetectedDeviceFacts::default()
        };
        let (service_command, _) = super::super::mutation_service_command(
            &journaled_command,
            top_operation_id,
            &facts,
            "arm64-v8a",
            Some((helper_path, &helper_digest)),
        )
        .unwrap();
        let decoded_command = decode_service_command(&service_command).unwrap();

        assert!(matches!(
            parse_authorized_command(&decoded_command),
            Some(AuthorizedCommand::PublishDirectory {
                path,
                operation_id,
                top_operation_id: parsed_top_operation_id,
                owner_id: parsed_owner_id,
            }) if operation_id == invocation_id
                && path == "EmuChef/empty"
                && parsed_top_operation_id == top_operation_id
                && parsed_owner_id == owner_id
        ));
    }

    #[test]
    fn authorized_directory_publish_rejects_an_absolute_target() {
        let top_operation_id = "rom-test-operation";
        let owner_id = format!("writer-{}", "a".repeat(64));
        let invocation_id = "rom-test-absolute-directory";
        let transaction_digest = "a".repeat(64);
        let helper_digest = "c".repeat(64);
        let helper_path = "/data/local/tmp/.emuchef-rom/copy-commit";
        let helper_command = super::super::helper_publish_directory_command(
            helper_path,
            "/storage/emulated/0",
            "8:90",
            "/data/local/tmp/.emuchef-rom/stage",
            "/EmuChef/empty",
            invocation_id,
        );
        let journaled_command = super::super::journaled_mutation_command(
            &helper_command,
            top_operation_id,
            &owner_id,
            invocation_id,
            "publish-directory",
            &transaction_digest,
        )
        .unwrap();
        let facts = DetectedDeviceFacts {
            serial: Some("device-test".to_owned()),
            ..DetectedDeviceFacts::default()
        };
        let (service_command, _) = super::super::mutation_service_command(
            &journaled_command,
            top_operation_id,
            &facts,
            "arm64-v8a",
            Some((helper_path, &helper_digest)),
        )
        .unwrap();
        let decoded_command = decode_service_command(&service_command).unwrap();

        assert!(parse_authorized_command(&decoded_command).is_none());
    }

    #[test]
    fn publication_parent_plan_lists_missing_directory_ancestors() {
        let files = BTreeMap::new();
        let directories = BTreeMap::new();

        assert_eq!(
            publication_parent_plan("EmuChef/assets/empty", &files, &directories),
            Some(vec!["EmuChef".to_owned(), "EmuChef/assets".to_owned()]),
        );
        assert!(files.is_empty());
        assert!(directories.is_empty());
    }

    #[test]
    fn publication_parent_plan_rejects_file_ancestors_without_changing_state() {
        let files = BTreeMap::from([("EmuChef/assets".to_owned(), b"file".to_vec())]);
        let directories = BTreeMap::new();

        assert!(
            publication_parent_plan("EmuChef/assets/empty/game.rom", &files, &directories,)
                .is_none()
        );
        assert_eq!(files["EmuChef/assets"], b"file");
        assert!(directories.is_empty());
    }

    #[test]
    fn journal_status_parser_extracts_bounded_invocation_ids_from_suffix_list() {
        let operation_id = "rom-operation-17";
        let owner_id = format!("writer-{}", "a".repeat(32));
        let query_id = "reconcile-17";
        let transaction_digest = "b".repeat(64);
        let mut invocation_ids = vec![format!("{operation_id}-bootstrap")];
        invocation_ids.extend((0..254).map(|index| format!("{operation_id}-f{index:06}")));
        invocation_ids.push(format!("{operation_id}-cleanup"));
        let command = super::super::remote_journal_status_command(
            operation_id,
            &owner_id,
            query_id,
            &transaction_digest,
            &"c".repeat(64),
            &format!("/data/local/tmp/.emuchef-rom-journals/{operation_id}"),
            &format!("/data/local/tmp/emuchef-rom-{operation_id}"),
            "/storage/emulated/0",
            "1:2",
            &format!("/storage/emulated/0/.emuchef-rom-recovery/{operation_id}"),
            &invocation_ids,
        )
        .unwrap();
        let facts = DetectedDeviceFacts {
            serial: Some("device-test".to_owned()),
            ..DetectedDeviceFacts::default()
        };
        let (service_command, _) =
            super::super::read_only_service_command(&command, query_id, &facts, "arm64-v8a")
                .unwrap();
        let decoded_command = decode_service_command(&service_command).unwrap();
        let Some(AuthorizedCommand::JournalStatus {
            operation_id: parsed_operation_id,
            query_id: parsed_query_id,
            invocation_ids: parsed_invocation_ids,
            owner_id: parsed_owner_id,
            expected_helper_digest: parsed_helper_digest,
        }) = parse_authorized_command(&decoded_command)
        else {
            panic!("journal status command was not recognized: {decoded_command}");
        };
        assert_eq!(parsed_operation_id, operation_id);
        assert_eq!(parsed_query_id, query_id);
        assert_eq!(parsed_owner_id, owner_id);
        assert_eq!(parsed_helper_digest, "c".repeat(64));
        assert_eq!(parsed_invocation_ids, invocation_ids);
    }
}
