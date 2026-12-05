//! Reads the owner-managed approval for one restricted ROM CLI artifact.

use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, Read},
    path::PathBuf,
};

#[cfg(test)]
use std::path::Path;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::account::AccountDirectories;

const APPROVAL_FILE_NAME: &str = "rom-candidate-approval.json";

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "lowercase")]
enum ApprovedOperation {
    Add,
    Update,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ApprovalDocument {
    schema_version: u8,
    cli_sha256: String,
    target_stable_identity_sha256: String,
    allowed_operations: Vec<ApprovedOperation>,
}

#[derive(Debug)]
pub(super) struct CandidateApproval {
    cli_sha256: String,
    target_stable_identity_sha256: String,
    allowed_operations: BTreeSet<ApprovedOperation>,
}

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

impl ApprovedOperation {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "add" => Some(Self::Add),
            "update" => Some(Self::Update),
            _ => None,
        }
    }
}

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

/// Returns the digest of the executable image selected by the running process.
pub(super) fn current_executable_sha256() -> io::Result<String> {
    let executable = std::env::current_exe()?;
    let mut file = File::open(executable)?;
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

fn current_approval_path() -> io::Result<PathBuf> {
    let directories = AccountDirectories::current()?;
    approval_path_for_account(&directories)
}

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
