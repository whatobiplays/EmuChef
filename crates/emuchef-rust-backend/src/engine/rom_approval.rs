//! Reads the owner-managed approval for one restricted ROM CLI artifact.

use std::{
    fs::File,
    io::{self, Read},
    sync::OnceLock,
};

#[cfg(any(
    test,
    all(feature = "real-execution", feature = "android-copy-commit-helper"),
    restricted_execution_copy_commit_helper
))]
use std::collections::BTreeSet;
#[cfg(test)]
use std::path::Path;
#[cfg(any(
    target_os = "linux",
    test,
    all(feature = "real-execution", feature = "android-copy-commit-helper"),
    restricted_execution_copy_commit_helper
))]
use std::path::PathBuf;

#[cfg(any(
    test,
    all(feature = "real-execution", feature = "android-copy-commit-helper"),
    restricted_execution_copy_commit_helper
))]
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[cfg(any(
    test,
    all(feature = "real-execution", feature = "android-copy-commit-helper"),
    restricted_execution_copy_commit_helper
))]
use super::account::AccountDirectories;

#[cfg(any(
    test,
    all(feature = "real-execution", feature = "android-copy-commit-helper"),
    restricted_execution_copy_commit_helper
))]
const APPROVAL_FILE_NAME: &str = "rom-candidate-approval.json";
static RUNNING_EXECUTABLE_SHA256: OnceLock<Result<String, (io::ErrorKind, String)>> =
    OnceLock::new();

#[cfg(target_os = "macos")]
#[repr(C)]
// proc_regionwithpathinfo starts with proc_regioninfo before vnode_info_path.
struct ProcRegionInfo {
    _prefix: [u32; 4],
    _offset: u64,
    _fields: [u32; 14],
    _address: u64,
    _size: u64,
}

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy)]
struct VnodeStatIdentity {
    device: u32,
    _mode: u16,
    _links: u16,
    inode: u64,
}

#[cfg(target_os = "macos")]
#[link(name = "proc")]
unsafe extern "C" {
    fn proc_pidinfo(
        pid: i32,
        flavor: i32,
        arg: u64,
        buffer: *mut std::ffi::c_void,
        buffersize: i32,
    ) -> i32;
}

#[cfg(target_os = "macos")]
#[link(name = "System")]
unsafe extern "C" {
    fn _dyld_get_image_header(image_index: u32) -> *const std::ffi::c_void;
}

#[cfg(any(
    test,
    all(feature = "real-execution", feature = "android-copy-commit-helper"),
    restricted_execution_copy_commit_helper
))]
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "lowercase")]
enum ApprovedOperation {
    Add,
    Update,
}

#[cfg(any(
    test,
    all(feature = "real-execution", feature = "android-copy-commit-helper"),
    restricted_execution_copy_commit_helper
))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ApprovalDocument {
    schema_version: u8,
    cli_sha256: String,
    target_stable_identity_sha256: String,
    allowed_operations: Vec<ApprovedOperation>,
}

#[cfg(any(
    test,
    all(feature = "real-execution", feature = "android-copy-commit-helper"),
    restricted_execution_copy_commit_helper
))]
#[derive(Debug)]
pub(super) struct CandidateApproval {
    cli_sha256: String,
    target_stable_identity_sha256: String,
    allowed_operations: BTreeSet<ApprovedOperation>,
}

#[cfg(any(
    test,
    all(feature = "real-execution", feature = "android-copy-commit-helper"),
    restricted_execution_copy_commit_helper
))]
impl CandidateApproval {
    pub(super) fn parse(contents: &str) -> Result<Self, String> {
        let document: ApprovalDocument = serde_json::from_str(contents)
            .map_err(|error| format!("invalid approval record: {error}"))?;
        if document.schema_version != 1 {
            return Err("unsupported approval schema version".to_owned());
        }
        let cli_sha256 = validate_sha256(&document.cli_sha256)?;
        let target_stable_identity_sha256 =
            validate_sha256(&document.target_stable_identity_sha256)?;
        if document.allowed_operations.is_empty() {
            return Err("approval must allow at least one operation".to_owned());
        }
        let mut allowed_operations = BTreeSet::new();
        for operation in document.allowed_operations {
            if !allowed_operations.insert(operation) {
                return Err("approval contains a duplicate operation".to_owned());
            }
        }
        Ok(Self {
            cli_sha256,
            target_stable_identity_sha256,
            allowed_operations,
        })
    }

    #[cfg(test)]
    pub(super) fn authorizes(
        &self,
        cli_sha256: &str,
        target_sha256: &str,
        operation: &str,
    ) -> bool {
        self.cli_sha256 == cli_sha256
            && self.target_stable_identity_sha256 == target_sha256
            && ApprovedOperation::parse(operation)
                .is_some_and(|operation| self.allowed_operations.contains(&operation))
    }

    fn ineligibility_reason(
        &self,
        cli_sha256: &str,
        target_sha256: &str,
        operation: &str,
    ) -> Option<&'static str> {
        if self.cli_sha256 != cli_sha256 {
            return Some("owner approval does not match this CLI artifact");
        }
        if self.target_stable_identity_sha256 != target_sha256 {
            return Some("owner approval does not match the selected Android identity");
        }
        if !ApprovedOperation::parse(operation)
            .is_some_and(|operation| self.allowed_operations.contains(&operation))
        {
            return Some("owner approval does not allow this ROM operation");
        }
        None
    }
}

#[cfg(any(
    test,
    all(feature = "real-execution", feature = "android-copy-commit-helper"),
    restricted_execution_copy_commit_helper
))]
impl ApprovedOperation {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "add" => Some(Self::Add),
            "update" => Some(Self::Update),
            _ => None,
        }
    }
}

#[cfg(any(
    test,
    all(feature = "real-execution", feature = "android-copy-commit-helper"),
    restricted_execution_copy_commit_helper
))]
fn validate_sha256(value: &str) -> Result<String, String> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err("approval digests must be 64 lowercase hexadecimal characters".to_owned());
    }
    Ok(value.to_owned())
}

/// Returns the executable digest captured for this process.
pub(super) fn current_executable_sha256() -> io::Result<String> {
    let result = RUNNING_EXECUTABLE_SHA256.get_or_init(|| {
        read_running_executable_sha256().map_err(|error| (error.kind(), error.to_string()))
    });
    match result {
        Ok(digest) => Ok(digest.clone()),
        Err((kind, message)) => Err(io::Error::new(*kind, message.clone())),
    }
}

pub(super) fn initialize_running_executable_identity() -> io::Result<()> {
    current_executable_sha256().map(|_| ())
}

fn read_running_executable_sha256() -> io::Result<String> {
    #[cfg(target_os = "linux")]
    let executable = PathBuf::from("/proc/self/exe");
    #[cfg(not(target_os = "linux"))]
    let executable = std::env::current_exe()?;
    let mut file = File::open(executable)?;
    #[cfg(target_os = "macos")]
    verify_macos_running_image(&file)?;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 32 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(hex::encode(digest.finalize()))
}

#[cfg(target_os = "macos")]
/// Confirms that the opened file is the vnode backing the mapped main image.
fn verify_macos_running_image(file: &File) -> io::Result<()> {
    use std::{mem::size_of, os::unix::fs::MetadataExt};

    let image_header = unsafe { _dyld_get_image_header(0) };
    if image_header.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cannot locate the running macOS executable image",
        ));
    }

    let mut region = [0_u8; 2048];
    const PROC_PIDREGIONPATHINFO: i32 = 8;
    let result = unsafe {
        proc_pidinfo(
            std::process::id() as i32,
            PROC_PIDREGIONPATHINFO,
            image_header as usize as u64,
            region.as_mut_ptr().cast(),
            region.len() as i32,
        )
    };
    let identity_offset = size_of::<ProcRegionInfo>();
    if result < 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "cannot verify the mapped macOS executable vnode: {}",
                io::Error::last_os_error()
            ),
        ));
    }
    if (result as usize) < identity_offset + size_of::<VnodeStatIdentity>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cannot identify the vnode backing the running macOS executable",
        ));
    }

    let mapped_image = unsafe {
        region
            .as_ptr()
            .add(identity_offset)
            .cast::<VnodeStatIdentity>()
            .read_unaligned()
    };
    let opened_file = file.metadata()?;
    if u64::from(mapped_image.device) != opened_file.dev()
        || mapped_image.inode != opened_file.ino()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the executable path does not identify the running macOS image",
        ));
    }
    Ok(())
}

#[cfg(any(
    all(feature = "real-execution", feature = "android-copy-commit-helper"),
    restricted_execution_copy_commit_helper
))]
pub(super) fn current_approval_ineligibility_reason(
    cli_sha256: &str,
    target_sha256: &str,
    operation: &str,
) -> Option<String> {
    let path = match current_approval_path() {
        Ok(path) => path,
        Err(_) => return Some("owner approval location is unavailable".to_owned()),
    };
    approval_ineligibility_reason_at(&path, cli_sha256, target_sha256, operation)
}

#[cfg(any(
    test,
    all(feature = "real-execution", feature = "android-copy-commit-helper"),
    restricted_execution_copy_commit_helper
))]
fn approval_ineligibility_reason_at(
    path: &std::path::Path,
    cli_sha256: &str,
    target_sha256: &str,
    operation: &str,
) -> Option<String> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(_) => return Some("owner approval record is missing or unreadable".to_owned()),
    };
    let approval = match CandidateApproval::parse(&contents) {
        Ok(approval) => approval,
        Err(error) => return Some(format!("owner approval record is invalid: {error}")),
    };
    approval
        .ineligibility_reason(cli_sha256, target_sha256, operation)
        .map(str::to_owned)
}

#[cfg(any(
    all(feature = "real-execution", feature = "android-copy-commit-helper"),
    restricted_execution_copy_commit_helper
))]
fn current_approval_path() -> io::Result<PathBuf> {
    let directories = AccountDirectories::current()?;
    approval_path_for_account(&directories)
}

#[cfg(any(
    test,
    all(feature = "real-execution", feature = "android-copy-commit-helper"),
    restricted_execution_copy_commit_helper
))]
fn approval_path_for_account(directories: &AccountDirectories) -> io::Result<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        Ok(directories
            .home
            .join("Library")
            .join("Application Support")
            .join("EmuChef")
            .join(APPROVAL_FILE_NAME))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(directories
            .home
            .join(".config")
            .join("EmuChef")
            .join(APPROVAL_FILE_NAME))
    }
    #[cfg(windows)]
    {
        directories
            .local_app_data
            .as_ref()
            .map(|path| path.join("EmuChef").join(APPROVAL_FILE_NAME))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "account config directory missing")
            })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = directories;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "candidate approval is unavailable on this host",
        ))
    }
}

#[cfg(test)]
pub(super) fn test_approval_path(home: &Path) -> io::Result<PathBuf> {
    let directories = AccountDirectories {
        home: home.to_owned(),
        local_app_data: Some(home.join("local-app-data")),
        roaming_app_data: Some(home.join("roaming-app-data")),
    };
    approval_path_for_account(&directories)
}

#[cfg(test)]
mod tests {
    use super::{
        approval_ineligibility_reason_at, current_executable_sha256, test_approval_path,
        CandidateApproval, APPROVAL_FILE_NAME,
    };
    use sha2::{Digest, Sha256};
    use std::{fs, path::Path};
    #[cfg(not(windows))]
    use std::{
        io::{BufRead, BufReader, Read, Write},
        path::PathBuf,
        process::{Command, Stdio},
    };

    const CLI: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const TARGET: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn valid_record(operations: &str) -> String {
        format!(
            r#"{{"schemaVersion":1,"cliSha256":"{CLI}","targetStableIdentitySha256":"{TARGET}","allowedOperations":{operations}}}"#
        )
    }

    #[test]
    fn exact_candidate_target_and_operation_are_approved() {
        let record = CandidateApproval::parse(&valid_record(r#"["add","update"]"#))
            .expect("valid owner approval record");

        assert!(record.authorizes(CLI, TARGET, "add"));
        assert!(record.authorizes(CLI, TARGET, "update"));
        assert!(!record.authorizes(CLI, TARGET, "delete"));
        assert!(!record.authorizes(&"c".repeat(64), TARGET, "add"));
        assert!(!record.authorizes(CLI, &"c".repeat(64), "add"));
    }

    #[test]
    fn malformed_and_ambiguous_approval_records_are_rejected() {
        let invalid = [
            valid_record(r#"["add","add"]"#),
            valid_record("[]"),
            valid_record(r#"["add","delete"]"#),
            valid_record(r#"["update"]"#).replace("\"schemaVersion\":1", "\"schemaVersion\":2"),
            valid_record(r#"["update"]"#).replace(CLI, &"A".repeat(64)),
            valid_record(r#"["update"]"#).replace(
                "\"allowedOperations\"",
                "\"extra\":true,\"allowedOperations\"",
            ),
            valid_record(r#"["update"]"#).replace(
                "\"schemaVersion\":1",
                "\"schemaVersion\":1,\"schemaVersion\":1",
            ),
        ];
        for record in invalid {
            assert!(
                CandidateApproval::parse(&record).is_err(),
                "accepted {record}"
            );
        }
    }

    #[test]
    fn executable_digest_comes_from_the_running_process_image() {
        let executable = std::env::current_exe().expect("test executable path");
        let expected = hex::encode(Sha256::digest(
            fs::read(executable).expect("test executable"),
        ));
        assert_eq!(
            current_executable_sha256().expect("running executable digest"),
            expected
        );
    }

    #[cfg(unix)]
    #[test]
    fn executable_digest_does_not_follow_a_replaced_path() {
        const CHILD_MODE: &str = "EMUCHEF_TEST_EXECUTABLE_IDENTITY_REPLACEMENT_CHILD";
        const CHILD_PATH: &str = "EMUCHEF_TEST_EXECUTABLE_IDENTITY_REPLACEMENT_PATH";
        const TEST_NAME: &str =
            "engine::rom_approval::tests::executable_digest_does_not_follow_a_replaced_path";

        if std::env::var_os(CHILD_MODE).is_some() {
            let initial = current_executable_sha256().expect("capture running executable");
            println!("EXECUTABLE_IDENTITY_READY:{initial}");
            std::io::stdout().flush().unwrap();

            let mut resume = String::new();
            std::io::stdin().lock().read_line(&mut resume).unwrap();
            assert_eq!(resume.trim(), "continue");
            assert_eq!(
                current_executable_sha256().expect("read captured executable identity"),
                initial,
                "replacing the executable pathname changed the running process identity"
            );
            let replacement_path = PathBuf::from(
                std::env::var_os(CHILD_PATH).expect("parent supplies replacement path"),
            );
            let replacement_sha256 = hex::encode(Sha256::digest(
                fs::read(replacement_path).expect("read replacement artifact"),
            ));
            let replacement_approval = CandidateApproval::parse(&format!(
                r#"{{"schemaVersion":1,"cliSha256":"{replacement_sha256}","targetStableIdentitySha256":"{TARGET}","allowedOperations":["add"]}}"#
            ))
            .expect("valid replacement approval fixture");
            let refusal = replacement_approval.ineligibility_reason(
                &current_executable_sha256().unwrap(),
                TARGET,
                "add",
            );
            assert!(
                refusal.is_some(),
                "replacement artifact approval passed against the running executable"
            );
            return;
        }

        let temporary = tempfile::tempdir().unwrap();
        let source = std::env::current_exe().expect("test executable path");
        let running_path = temporary.path().join("running-test-executable");
        let replacement_path = temporary.path().join("replacement-artifact");
        fs::copy(source, &running_path).expect("copy test executable");
        fs::write(&replacement_path, b"replacement executable artifact")
            .expect("write replacement artifact");
        let mut child = Command::new(&running_path)
            .arg("--exact")
            .arg(TEST_NAME)
            .arg("--nocapture")
            .env(CHILD_MODE, "1")
            .env(CHILD_PATH, &running_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start copied test executable");
        let mut child_stdin = child.stdin.take().unwrap();
        let mut child_stdout = BufReader::new(child.stdout.take().unwrap());
        let mut ready = String::new();
        loop {
            ready.clear();
            assert_ne!(
                child_stdout.read_line(&mut ready).unwrap(),
                0,
                "child exited before capturing its executable identity"
            );
            if ready.starts_with("EXECUTABLE_IDENTITY_READY:") {
                break;
            }
        }

        fs::rename(&replacement_path, &running_path).expect("replace running executable path");
        writeln!(child_stdin, "continue").unwrap();
        child_stdin.flush().unwrap();
        drop(child_stdin);
        let mut remaining_output = String::new();
        child_stdout
            .read_to_string(&mut remaining_output)
            .expect("drain identity test child output");
        drop(child_stdout);
        let status = child.wait().expect("wait for identity test child");
        assert!(status.success(), "identity test child failed: {status}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn executable_digest_fails_closed_when_path_was_replaced_before_capture() {
        const CHILD_MODE: &str = "EMUCHEF_TEST_EXECUTABLE_IDENTITY_PRECAPTURE_CHILD";
        const TEST_NAME: &str = "engine::rom_approval::tests::executable_digest_fails_closed_when_path_was_replaced_before_capture";

        if std::env::var_os(CHILD_MODE).is_some() {
            println!("EXECUTABLE_IDENTITY_READY");
            std::io::stdout().flush().unwrap();
            let mut resume = String::new();
            std::io::stdin().lock().read_line(&mut resume).unwrap();
            assert_eq!(resume.trim(), "continue");
            let error = current_executable_sha256()
                .expect_err("replacement artifact must not identify the mapped executable");
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
            return;
        }

        let temporary = tempfile::tempdir().unwrap();
        let source = std::env::current_exe().expect("test executable path");
        let running_path = temporary.path().join("running-test-executable");
        let replacement_path = temporary.path().join("replacement-artifact");
        fs::copy(source, &running_path).expect("copy test executable");
        fs::write(&replacement_path, b"replacement executable artifact")
            .expect("write replacement artifact");
        let mut child = Command::new(&running_path)
            .arg("--exact")
            .arg(TEST_NAME)
            .arg("--nocapture")
            .env(CHILD_MODE, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start copied test executable");
        let mut child_stdin = child.stdin.take().unwrap();
        let mut child_stdout = BufReader::new(child.stdout.take().unwrap());
        let mut ready = String::new();
        loop {
            ready.clear();
            assert_ne!(
                child_stdout.read_line(&mut ready).unwrap(),
                0,
                "child exited before waiting for pathname replacement"
            );
            if ready.starts_with("EXECUTABLE_IDENTITY_READY") {
                break;
            }
        }

        fs::rename(&replacement_path, &running_path).expect("replace running executable path");
        writeln!(child_stdin, "continue").unwrap();
        child_stdin.flush().unwrap();
        drop(child_stdin);
        let mut remaining_output = String::new();
        child_stdout
            .read_to_string(&mut remaining_output)
            .expect("drain identity test child output");
        drop(child_stdout);
        let status = child.wait().expect("wait for identity test child");
        assert!(status.success(), "identity test child failed: {status}");
    }

    #[test]
    fn approval_path_uses_the_fixed_account_configuration_location() {
        let home = Path::new("/account-home");
        let path = test_approval_path(home).expect("account approval path");
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some(APPROVAL_FILE_NAME)
        );
        #[cfg(target_os = "macos")]
        assert_eq!(
            path,
            home.join("Library/Application Support/EmuChef")
                .join(APPROVAL_FILE_NAME)
        );
        #[cfg(target_os = "linux")]
        assert_eq!(path, home.join(".config/EmuChef").join(APPROVAL_FILE_NAME));
        #[cfg(windows)]
        assert_eq!(
            path,
            home.join("local-app-data/EmuChef").join(APPROVAL_FILE_NAME)
        );
    }

    #[test]
    fn removing_approval_is_observed_on_the_next_admission_check() {
        let home = tempfile::tempdir().unwrap();
        let path = test_approval_path(home.path()).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, valid_record(r#"["add"]"#)).unwrap();

        assert_eq!(
            approval_ineligibility_reason_at(&path, CLI, TARGET, "add"),
            None
        );
        fs::remove_file(&path).unwrap();
        assert!(approval_ineligibility_reason_at(&path, CLI, TARGET, "add")
            .unwrap()
            .contains("missing or unreadable"));
    }
}
