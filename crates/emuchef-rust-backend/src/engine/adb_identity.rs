//! Read-only ADB identity checks used before a workflow can retain device authority.

use sha2::{Digest, Sha256};
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
};

#[cfg(target_os = "macos")]
use std::{os::unix::fs::MetadataExt, process::Command};

use crate::device_probe::{CommandRunner, ProcessCommandRunner};
use crate::end_user_runtime::list_adb_devices_with_runner;

const LOOPBACK_ARGS: [&str; 4] = ["-H", "127.0.0.1", "-P", "5037"];

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ExecutableIdentity {
    pub(super) path: PathBuf,
    pub(super) sha256: [u8; 32],
    #[cfg(target_os = "macos")]
    /// Hashes of the signed code directories in supported macOS executable slices.
    /// Engine compares the process's kernel-reported hash with this list.
    pub(super) code_directory_hashes: Vec<[u8; 20]>,
}

impl ExecutableIdentity {
    pub(super) fn resolve(explicit: Option<&Path>, search: Option<&OsStr>) -> io::Result<Self> {
        if let Some(path) = explicit {
            if !path.is_absolute() {
                return Err(invalid("explicit ADB executable path must be absolute"));
            }
            return Self::read(path);
        }
        let name = if cfg!(windows) { "adb.exe" } else { "adb" };
        for directory in search.into_iter().flat_map(std::env::split_paths) {
            if directory.is_absolute() {
                if let Ok(identity) = Self::read(&directory.join(name)) {
                    return Ok(identity);
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "ADB is unavailable; supply Android Platform-Tools",
        ))
    }

    pub(super) fn read(path: &Path) -> io::Result<Self> {
        let path = path.canonicalize()?;
        let mut file = File::open(&path)?;
        let metadata_before = file.metadata()?;
        if !metadata_before.is_file() {
            return Err(invalid("ADB executable must be a regular file"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata_before.permissions().mode() & 0o111 == 0 {
                return Err(invalid("ADB file is not executable"));
            }
        }
        #[cfg(windows)]
        if !path
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            return Err(invalid("ADB executable must be a Windows .exe file"));
        }
        let mut digest = Sha256::new();
        let mut buffer = [0_u8; 32 * 1024];
        loop {
            let size = file.read(&mut buffer)?;
            if size == 0 {
                break;
            }
            digest.update(&buffer[..size]);
        }
        #[cfg(target_os = "macos")]
        let code_directory_hashes = macos_code_directory_hashes(&path);
        #[cfg(target_os = "macos")]
        {
            let metadata_after = file.metadata()?;
            let path_metadata = path.metadata()?;
            if !same_macos_file(&metadata_before, &metadata_after)
                || !same_macos_file(&metadata_before, &path_metadata)
            {
                return Err(invalid(
                    "ADB executable changed while its identity was being read",
                ));
            }
        }
        Ok(Self {
            path,
            sha256: digest.finalize().into(),
            #[cfg(target_os = "macos")]
            code_directory_hashes,
        })
    }
}

#[cfg(target_os = "macos")]
/// Reads code-directory hashes from the supported macOS executable slices.
fn macos_code_directory_hashes(path: &Path) -> Vec<[u8; 20]> {
    let mut hashes = Vec::new();
    for architecture in ["arm64", "x86_64"] {
        let Ok(output) = Command::new("/usr/bin/codesign")
            .args(["--display", "--verbose=4", "--arch", architecture])
            .arg(path)
            .output()
        else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let output_text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        for line in output_text.lines() {
            if let Some(value) = line.strip_prefix("CDHash=") {
                if let Some(hash) = parse_code_directory_hash(value) {
                    hashes.push(hash);
                }
            }
        }
    }
    hashes.sort_unstable();
    hashes.dedup();
    hashes
}

#[cfg(target_os = "macos")]
fn parse_code_directory_hash(value: &str) -> Option<[u8; 20]> {
    let value = value.trim();
    if value.len() != 40 || !value.is_ascii() {
        return None;
    }
    let mut hash = [0; 20];
    for (index, byte) in hash.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(hash)
}

#[cfg(target_os = "macos")]
fn same_macos_file(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
    left.dev() == right.dev()
        && left.ino() == right.ino()
        && left.len() == right.len()
        && left.mtime() == right.mtime()
        && left.mtime_nsec() == right.mtime_nsec()
        && left.ctime() == right.ctime()
        && left.ctime_nsec() == right.ctime_nsec()
}

/// Pins the executable bytes, selected transport, and device identity at the local ADB endpoint.
#[derive(Debug, Eq, PartialEq)]
pub struct AdbIdentity {
    executable: ExecutableIdentity,
    serial: String,
    transport: u64,
    fingerprint: String,
    hardware_serial: String,
}

impl AdbIdentity {
    /// Returns a stable digest for the selected ADB executable and device session.
    pub(super) fn session_identity_digest(&self) -> io::Result<String> {
        let executable_path = self
            .executable
            .path
            .to_str()
            .ok_or_else(|| invalid("ADB path is not valid UTF-8"))?;
        let mut digest = Sha256::new();
        digest.update(b"emuchef-adb-session-identity-v1\0");
        update_identity_field(&mut digest, executable_path.as_bytes());
        update_identity_field(&mut digest, &self.executable.sha256);
        update_identity_field(&mut digest, self.serial.as_bytes());
        update_identity_field(&mut digest, &self.transport.to_be_bytes());
        update_identity_field(&mut digest, self.fingerprint.as_bytes());
        update_identity_field(&mut digest, self.hardware_serial.as_bytes());
        #[cfg(target_os = "macos")]
        for code_directory_hash in &self.executable.code_directory_hashes {
            update_identity_field(&mut digest, code_directory_hash);
        }
        Ok(hex::encode(digest.finalize()))
    }

    pub(super) fn observe(path: Option<&Path>, serial: &str) -> io::Result<Self> {
        let search = std::env::var_os("PATH");
        let executable = ExecutableIdentity::resolve(path, search.as_deref())?;
        let program = executable
            .path
            .to_str()
            .ok_or_else(|| invalid("ADB path is not valid UTF-8"))?;
        let output = ProcessCommandRunner
            .run(&[program.into(), "version".into()])
            .map_err(|_| invalid("cannot read the selected ADB client version"))?;
        let protocol = output
            .stdout
            .lines()
            .find_map(|line| line.strip_prefix("Android Debug Bridge version 1.0."))
            .and_then(|version| version.trim().parse().ok())
            .filter(|_| output.status_code == Some(0))
            .ok_or_else(|| invalid("cannot verify the selected ADB client version"))?;
        let identity = Self::observe_with(path, search, serial, &ExistingServerRunner(protocol))?;
        if identity.executable != executable {
            return Err(invalid("ADB executable changed during observation"));
        }
        Ok(identity)
    }

    /// Builds an identity fixture without contacting an ADB server.
    #[cfg(all(test, unix))]
    pub(super) fn for_test(path: &Path, serial: &str) -> io::Result<Self> {
        if serial.is_empty() || serial.chars().any(char::is_whitespace) {
            return Err(invalid("ADB device serial is missing or invalid"));
        }
        Ok(Self {
            executable: ExecutableIdentity::read(path)?,
            serial: serial.to_owned(),
            transport: 1,
            fingerprint: "test-fingerprint".to_owned(),
            hardware_serial: "test-hardware-serial".to_owned(),
        })
    }

    pub(super) fn revalidate(&self, path: Option<&Path>) -> io::Result<()> {
        self.compare(Self::observe(path, &self.serial)?)
    }

    #[cfg(test)]
    fn revalidate_with(
        &self,
        path: Option<&Path>,
        search: Option<OsString>,
        runner: &impl CommandRunner,
    ) -> io::Result<()> {
        self.compare(Self::observe_with(path, search, &self.serial, runner)?)
    }

    fn compare(&self, fresh: Self) -> io::Result<()> {
        if fresh != *self {
            return Err(invalid(
                "ADB executable or reviewed device transport changed",
            ));
        }
        Ok(())
    }

    fn observe_with(
        path: Option<&Path>,
        search: Option<OsString>,
        serial: &str,
        runner: &impl CommandRunner,
    ) -> io::Result<Self> {
        if serial.is_empty() || serial.chars().any(char::is_whitespace) {
            return Err(invalid("ADB device serial is missing or invalid"));
        }
        let executable = ExecutableIdentity::resolve(path, search.as_deref())?;
        let program = executable
            .path
            .to_str()
            .ok_or_else(|| invalid("ADB path is not valid UTF-8"))?;
        let runner = LoopbackRunner(runner);
        let transport = inventory_transport(program, serial, &runner)?;
        let args = [
            program,
            "-s",
            serial,
            "-t",
            &transport.to_string(),
            "shell",
            "getprop",
        ]
        .map(str::to_owned);
        let output = runner
            .run(&args)
            .map_err(|_| invalid("cannot verify ADB device identity"))?;
        if output.status_code != Some(0) {
            return Err(invalid("cannot verify ADB device identity"));
        }
        let property = |name: &str| {
            let prefix = format!("[{name}]: [");
            let mut values = output
                .stdout
                .lines()
                .filter_map(|line| line.strip_prefix(&prefix)?.strip_suffix(']'));
            let value = values.next().filter(|value| !value.is_empty());
            if values.next().is_some() {
                return Err(invalid("ADB device identity is ambiguous"));
            }
            value
                .map(str::to_owned)
                .ok_or_else(|| invalid("ADB device identity is incomplete"))
        };
        let fingerprint = property("ro.build.fingerprint")?;
        let hardware_serial = property("ro.serialno")?;
        if inventory_transport(program, serial, &runner)? != transport
            || ExecutableIdentity::resolve(path, search.as_deref())? != executable
        {
            return Err(invalid(
                "ADB executable or device transport changed during observation",
            ));
        }
        Ok(Self {
            executable,
            serial: serial.into(),
            transport,
            fingerprint,
            hardware_serial,
        })
    }
}

fn update_identity_field(digest: &mut Sha256, value: &[u8]) {
    digest.update((value.len() as u64).to_be_bytes());
    digest.update(value);
}

struct LoopbackRunner<'a, R>(&'a R);

struct ExistingServerRunner(u16);

impl CommandRunner for ExistingServerRunner {
    fn run(
        &self,
        argv: &[String],
    ) -> Result<crate::device_probe::CommandOutput, crate::device_probe::DeviceProbeError> {
        use std::{
            net::{Ipv4Addr, SocketAddr, TcpStream},
            time::Duration,
        };
        let timeout = Duration::from_secs(1);
        let observed = (|| -> io::Result<_> {
            let mut stream = TcpStream::connect_timeout(
                &SocketAddr::from((Ipv4Addr::LOCALHOST, 5037)),
                timeout,
            )?;
            stream.set_read_timeout(Some(timeout))?;
            stream.set_write_timeout(Some(timeout))?;
            read_server_protocol(&mut stream)
        })();
        if observed.ok() != Some(self.0) {
            return Err(crate::device_probe::DeviceProbeError::Unavailable {
                message: "the existing local ADB server is unavailable or incompatible".into(),
            });
        }
        ProcessCommandRunner.run(argv)
    }
}

fn read_server_protocol(stream: &mut (impl Read + io::Write)) -> io::Result<u16> {
    stream.write_all(b"000chost:version")?;
    let mut header = [0_u8; 8];
    stream.read_exact(&mut header)?;
    if header != *b"OKAY0004" {
        return Err(invalid(
            "local ADB server returned an invalid protocol version",
        ));
    }
    let mut version = [0_u8; 4];
    stream.read_exact(&mut version)?;
    std::str::from_utf8(&version)
        .ok()
        .and_then(|version| u16::from_str_radix(version, 16).ok())
        .ok_or_else(|| invalid("local ADB server returned an invalid protocol version"))
}

impl<R: CommandRunner> CommandRunner for LoopbackRunner<'_, R> {
    fn run(
        &self,
        argv: &[String],
    ) -> Result<crate::device_probe::CommandOutput, crate::device_probe::DeviceProbeError> {
        let mut command = vec![argv[0].clone()];
        command.extend(LOOPBACK_ARGS.map(str::to_owned));
        command.extend_from_slice(&argv[1..]);
        self.0.run(&command)
    }
}

fn inventory_transport(
    program: &str,
    serial: &str,
    runner: &impl CommandRunner,
) -> io::Result<u64> {
    let result = list_adb_devices_with_runner(program, runner)
        .map_err(|_| invalid("ADB device inventory unavailable"))?;
    let devices = result["devices"]
        .as_array()
        .ok_or_else(|| invalid("ADB inventory is missing"))?;
    let mut matches = devices
        .iter()
        .filter(|entry| entry["serial"].as_str() == Some(serial));
    let selected = matches
        .next()
        .filter(|entry| entry["state"] == "available")
        .ok_or_else(|| invalid("reviewed ADB device is unavailable"))?;
    let transport = selected["transportId"]
        .as_str()
        .and_then(|id| id.parse::<u64>().ok())
        .filter(|id| *id > 0 && *id <= i64::MAX as u64)
        .ok_or_else(|| invalid("reviewed ADB transport has no usable identifier"))?;
    let transport_text = transport.to_string();
    if matches.next().is_some()
        || devices
            .iter()
            .filter(|entry| entry["transportId"] == transport_text)
            .count()
            != 1
    {
        return Err(invalid("reviewed ADB transport is ambiguous"));
    }
    Ok(transport)
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device_probe::{CommandOutput, DeviceProbeError};

    #[test]
    fn server_version_probe_is_read_only_and_rejects_bad_framing() {
        let mut happy = vec![0; 16];
        happy.extend_from_slice(b"OKAY00040029");
        let mut stream = io::Cursor::new(happy);
        assert_eq!(read_server_protocol(&mut stream).unwrap(), 41);
        assert_eq!(&stream.into_inner()[..16], b"000chost:version");

        let mut wrong = vec![0; 16];
        wrong.extend_from_slice(b"OKAY0003");
        assert!(read_server_protocol(&mut io::Cursor::new(wrong)).is_err());
    }

    struct Inventory {
        first_id: u64,
        second_id: u64,
        fingerprint: &'static str,
        observations: std::cell::Cell<usize>,
    }

    impl Inventory {
        fn device(first_id: u64, second_id: u64, fingerprint: &'static str) -> Self {
            Self {
                first_id,
                second_id,
                fingerprint,
                observations: 0.into(),
            }
        }
    }

    impl CommandRunner for Inventory {
        fn run(&self, argv: &[String]) -> Result<CommandOutput, DeviceProbeError> {
            assert_eq!(&argv[1..5], LOOPBACK_ARGS);
            let observed = self.observations.get();
            self.observations.set(observed + 1);
            let stdout = match observed {
                0 | 2 => {
                    assert_eq!(&argv[5..], ["devices", "-l"]);
                    let id = if observed == 0 {
                        self.first_id
                    } else {
                        self.second_id
                    };
                    format!("List of devices attached\nserial-1 device transport_id:{id}\n")
                }
                1 => {
                    assert_eq!(
                        &argv[5..],
                        [
                            "-s",
                            "serial-1",
                            "-t",
                            &self.first_id.to_string(),
                            "shell",
                            "getprop"
                        ]
                    );
                    format!(
                        "[ro.build.fingerprint]: [{}]\n[ro.serialno]: [hardware-1]\n",
                        self.fingerprint
                    )
                }
                _ => panic!("unexpected ADB invocation"),
            };
            Ok(CommandOutput {
                status_code: Some(0),
                stdout,
                stderr: String::new(),
            })
        }
    }

    fn fake_adb(directory: &Path) -> PathBuf {
        let path = directory.join(if cfg!(windows) { "adb.exe" } else { "adb" });
        std::fs::write(&path, b"fixture ADB executable").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        path
    }

    #[test]
    fn explicit_invalid_path_cannot_fall_back_to_adb_in_path() {
        let root = tempfile::tempdir().unwrap();
        let executable = fake_adb(root.path());
        let search = std::env::join_paths([root.path()]).unwrap();
        assert_eq!(
            ExecutableIdentity::resolve(None, Some(&search))
                .unwrap()
                .path,
            executable.canonicalize().unwrap()
        );
        assert!(
            ExecutableIdentity::resolve(Some(&root.path().join("missing")), Some(&search)).is_err()
        );
    }

    #[test]
    fn review_rejects_adb_replacement_and_transport_or_fingerprint_changes() {
        let root = tempfile::tempdir().unwrap();
        let executable = fake_adb(root.path());
        let original = AdbIdentity::observe_with(
            Some(&executable),
            None,
            "serial-1",
            &Inventory::device(7, 7, "first"),
        )
        .unwrap();
        original
            .revalidate_with(Some(&executable), None, &Inventory::device(7, 7, "first"))
            .unwrap();
        assert!(original
            .revalidate_with(Some(&executable), None, &Inventory::device(7, 8, "first"))
            .is_err());
        assert!(original
            .revalidate_with(Some(&executable), None, &Inventory::device(8, 8, "first"))
            .is_err());
        assert!(original
            .revalidate_with(
                Some(&executable),
                None,
                &Inventory::device(7, 7, "other firmware")
            )
            .is_err());
        std::fs::write(&executable, b"changed executable bytes").unwrap();
        assert!(original
            .revalidate_with(Some(&executable), None, &Inventory::device(7, 7, "first"))
            .is_err());
    }

    #[test]
    fn session_identity_digest_binds_the_selected_transport_and_firmware() {
        let root = tempfile::tempdir().unwrap();
        let executable = fake_adb(root.path());
        let first = AdbIdentity::observe_with(
            Some(&executable),
            None,
            "serial-1",
            &Inventory::device(7, 7, "first firmware"),
        )
        .unwrap();
        let same_session = AdbIdentity::observe_with(
            Some(&executable),
            None,
            "serial-1",
            &Inventory::device(7, 7, "first firmware"),
        )
        .unwrap();
        let changed_transport = AdbIdentity::observe_with(
            Some(&executable),
            None,
            "serial-1",
            &Inventory::device(8, 8, "first firmware"),
        )
        .unwrap();
        let changed_firmware = AdbIdentity::observe_with(
            Some(&executable),
            None,
            "serial-1",
            &Inventory::device(7, 7, "other firmware"),
        )
        .unwrap();

        assert_eq!(
            first.session_identity_digest().unwrap(),
            same_session.session_identity_digest().unwrap()
        );
        assert_ne!(
            first.session_identity_digest().unwrap(),
            changed_transport.session_identity_digest().unwrap()
        );
        assert_ne!(
            first.session_identity_digest().unwrap(),
            changed_firmware.session_identity_digest().unwrap()
        );
    }
}
