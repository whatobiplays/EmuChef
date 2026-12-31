#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use base64::Engine as _;
use tempfile::TempDir;

const FROZEN_BYTES: &[u8] = b"video_threaded=false\ncustom=kept\n";

struct HelperHarness {
    _directory: TempDir,
    executable: PathBuf,
    selected_root: PathBuf,
    stage_root: PathBuf,
}

impl HelperHarness {
    fn new() -> Self {
        Self::build(false, false)
    }

    fn new_with_linkat_denied() -> Self {
        Self::build(true, false)
    }

    fn new_shared_storage() -> Self {
        Self::build(false, true)
    }

    fn build(linkat_denied: bool, shared_storage: bool) -> Self {
        let directory = tempfile::tempdir().expect("helper test directory should be created");
        let executable = directory.path().join("copy-commit-helper");
        let source =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("src/executor/copy_commit_helper.c");
        let mut compiler = Command::new("cc");
        compiler
            .args(["-std=c11", "-Wall", "-Wextra", "-Werror"])
            .arg("-DEMUCHEF_COPY_COMMIT_HELPER_TEST");
        if linkat_denied {
            compiler
                .arg("-Dlinkat=emuchef_test_linkat")
                .arg("-DEMUCHEF_COPY_COMMIT_HELPER_TEST_DENY_LINKAT");
        }
        if shared_storage {
            compiler.arg("-DEMUCHEF_COPY_COMMIT_HELPER_TEST_SHARED_STORAGE");
        }
        let status = compiler
            .arg(source)
            .arg("-o")
            .arg(&executable)
            .status()
            .expect("host C compiler should be available for helper contract tests");
        assert!(status.success(), "the selected-root helper should compile");

        let selected_root = directory.path().join("selected-root");
        let stage_root = directory.path().join("stage");
        fs::create_dir(&selected_root).expect("selected root should be created");
        fs::create_dir(&stage_root).expect("staging directory should be created");
        fs::write(stage_root.join("retroarch.cfg"), FROZEN_BYTES)
            .expect("staged configuration should be written");

        Self {
            _directory: directory,
            executable,
            selected_root: fs::canonicalize(selected_root).unwrap(),
            stage_root: fs::canonicalize(stage_root).unwrap(),
        }
    }

    fn digest(&self) -> String {
        crate::runtime_configuration::sha256_hex(FROZEN_BYTES)
    }

    fn read_configuration(&self) -> Output {
        let metadata = fs::metadata(&self.selected_root).unwrap();
        let expected_identity = format!("{}:{}", metadata.dev(), metadata.ino());
        Command::new(&self.executable)
            .arg(&self.selected_root)
            .arg(&self.selected_root)
            .arg(expected_identity)
            .arg(&self.stage_root)
            .arg("read-file")
            .arg("retroarch.cfg")
            .arg("regular")
            .output()
            .unwrap()
    }

    fn invoke_replace(
        &self,
        operation_id: &str,
        original: &[u8],
        replacement: &[u8],
        commit: bool,
    ) -> Output {
        fs::write(self.stage_root.join("retroarch.cfg"), replacement).unwrap();
        let metadata = fs::metadata(&self.selected_root).unwrap();
        let expected_identity = format!("{}:{}", metadata.dev(), metadata.ino());
        let mut child = Command::new(&self.executable)
            .arg(&self.selected_root)
            .arg(&self.selected_root)
            .arg(expected_identity)
            .arg(&self.stage_root)
            .arg("replace-file")
            .arg("retroarch.cfg")
            .arg(crate::runtime_configuration::sha256_hex(original))
            .arg(original.len().to_string())
            .arg(crate::runtime_configuration::sha256_hex(replacement))
            .arg(operation_id)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let mut stdout_reader = BufReader::new(child.stdout.take().unwrap());
        let mut ready_frame = String::new();
        stdout_reader.read_line(&mut ready_frame).unwrap();
        if commit && ready_frame == format!("READY {operation_id}\n") {
            let mut stdin = child.stdin.take().unwrap();
            writeln!(stdin, "COMMIT {operation_id}").unwrap();
            stdin.flush().unwrap();
        } else {
            drop(child.stdin.take());
        }

        let mut stdout = ready_frame.into_bytes();
        stdout_reader.read_to_end(&mut stdout).unwrap();
        let status = child.wait().unwrap();
        let mut stderr = Vec::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_end(&mut stderr)
            .unwrap();
        Output {
            status,
            stdout,
            stderr,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn invoke_stream(
        &self,
        operation_id: &str,
        relative_path: &str,
        precondition: &str,
        payload: &[u8],
        replace_destination_before_publish: bool,
        insert_absent_target_after_precondition: bool,
        rollback_race: Option<&str>,
    ) -> Output {
        self.invoke_stream_with_controls(
            operation_id,
            relative_path,
            precondition,
            payload,
            replace_destination_before_publish,
            insert_absent_target_after_precondition,
            rollback_race,
            false,
            false,
            false,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn invoke_stream_with_controls(
        &self,
        operation_id: &str,
        relative_path: &str,
        precondition: &str,
        payload: &[u8],
        replace_destination_before_publish: bool,
        insert_absent_target_after_precondition: bool,
        rollback_race: Option<&str>,
        disable_exchange: bool,
        crash_after_park: bool,
        fail_noreplace_probe: bool,
        crash_during_probe: bool,
    ) -> Output {
        let metadata = fs::metadata(&self.selected_root).unwrap();
        let selected_identity = format!("{}:{}", metadata.dev(), metadata.ino());
        let source_digest = crate::runtime_configuration::sha256_hex(payload);
        let mut command = Command::new(&self.executable);
        command
            .env_remove("EMU_CHEF_TEST_PUBLISH_STREAM_DESTINATION_RACE")
            .env_remove("EMU_CHEF_TEST_PUBLISH_STREAM_ABSENT_TARGET_RACE")
            .env_remove("EMU_CHEF_TEST_PUBLISH_STREAM_ROLLBACK_RACE")
            .env_remove("EMU_CHEF_TEST_DISABLE_RENAME_EXCHANGE")
            .env_remove("EMU_CHEF_TEST_EXIT_AFTER_ORIGINAL_PARK")
            .env_remove("EMU_CHEF_TEST_FAIL_NOREPLACE_CAPABILITY_PROBE")
            .env_remove("EMU_CHEF_TEST_EXIT_DURING_RENAME_PROBE");
        if replace_destination_before_publish {
            command.env("EMU_CHEF_TEST_PUBLISH_STREAM_DESTINATION_RACE", "1");
        }
        if insert_absent_target_after_precondition {
            command.env("EMU_CHEF_TEST_PUBLISH_STREAM_ABSENT_TARGET_RACE", "1");
        }
        if let Some(rollback_race) = rollback_race {
            command.env("EMU_CHEF_TEST_PUBLISH_STREAM_ROLLBACK_RACE", rollback_race);
        }
        if disable_exchange {
            command.env("EMU_CHEF_TEST_DISABLE_RENAME_EXCHANGE", "1");
        }
        if crash_after_park {
            command.env("EMU_CHEF_TEST_EXIT_AFTER_ORIGINAL_PARK", "1");
        }
        if fail_noreplace_probe {
            command.env("EMU_CHEF_TEST_FAIL_NOREPLACE_CAPABILITY_PROBE", "1");
        }
        if crash_during_probe {
            command.env("EMU_CHEF_TEST_EXIT_DURING_RENAME_PROBE", "1");
        }
        let mut child = command
            .arg(&self.selected_root)
            .arg(&self.selected_root)
            .arg(selected_identity)
            .arg(&self.stage_root)
            .arg("publish-stream")
            .arg(relative_path)
            .arg(precondition)
            .arg(source_digest)
            .arg(operation_id)
            .arg(payload.len().to_string())
            .arg(format!(".emuchef-rom-recovery/{operation_id}"))
            .arg(operation_id)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("ROM helper process should start");
        let mut stdout_reader = BufReader::new(child.stdout.take().unwrap());
        let mut ready_frame = String::new();
        stdout_reader.read_line(&mut ready_frame).unwrap();
        if ready_frame == format!("READY {operation_id}\n") {
            let mut stdin = child.stdin.take().unwrap();
            let mut committed_payload = format!("COMMIT {operation_id}\n").into_bytes();
            committed_payload.extend_from_slice(payload);
            stdin.write_all(&committed_payload).unwrap();
            drop(stdin);
        } else {
            drop(child.stdin.take());
        }
        let mut stdout = ready_frame.into_bytes();
        stdout_reader.read_to_end(&mut stdout).unwrap();
        let status = child.wait().unwrap();
        let mut stderr = Vec::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_end(&mut stderr)
            .unwrap();
        Output {
            status,
            stdout,
            stderr,
        }
    }

    fn invoke_stream_with_recovery_owner(
        &self,
        invocation_id: &str,
        recovery_owner_id: &str,
        relative_path: &str,
        payload: &[u8],
    ) -> Output {
        let metadata = fs::metadata(&self.selected_root).unwrap();
        let selected_identity = format!("{}:{}", metadata.dev(), metadata.ino());
        let source_digest = crate::runtime_configuration::sha256_hex(payload);
        let mut child = Command::new(&self.executable)
            .arg(&self.selected_root)
            .arg(&self.selected_root)
            .arg(selected_identity)
            .arg(&self.stage_root)
            .arg("publish-stream")
            .arg(relative_path)
            .arg("absent")
            .arg(source_digest)
            .arg(invocation_id)
            .arg(payload.len().to_string())
            .arg(format!(".emuchef-rom-recovery/{recovery_owner_id}"))
            .arg(recovery_owner_id)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("ROM helper process should start");
        let mut stdout_reader = BufReader::new(child.stdout.take().unwrap());
        let mut ready_frame = String::new();
        stdout_reader.read_line(&mut ready_frame).unwrap();
        let mut stdout = ready_frame.into_bytes();
        if stdout.starts_with(format!("READY {invocation_id}\n").as_bytes()) {
            let mut stdin = child.stdin.take().unwrap();
            let mut committed_payload = format!("COMMIT {invocation_id}\n").into_bytes();
            committed_payload.extend_from_slice(payload);
            stdin.write_all(&committed_payload).unwrap();
            drop(stdin);
        } else {
            drop(child.stdin.take());
        }
        stdout_reader.read_to_end(&mut stdout).unwrap();
        let status = child.wait().unwrap();
        let mut stderr = Vec::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_end(&mut stderr)
            .unwrap();
        Output {
            status,
            stdout,
            stderr,
        }
    }

    fn invoke_directory(
        &self,
        operation_id: &str,
        commit_id: &str,
        relative_path: &str,
        precondition: &str,
    ) -> Output {
        let metadata = fs::metadata(&self.selected_root).unwrap();
        let selected_identity = format!("{}:{}", metadata.dev(), metadata.ino());
        let mut child = Command::new(&self.executable)
            .arg(&self.selected_root)
            .arg(&self.selected_root)
            .arg(selected_identity)
            .arg(&self.stage_root)
            .arg("publish-directory")
            .arg(relative_path)
            .arg(precondition)
            .arg(operation_id)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("ROM directory helper process should start");
        let mut stdout_reader = BufReader::new(child.stdout.take().unwrap());
        let mut ready_frame = String::new();
        stdout_reader.read_line(&mut ready_frame).unwrap();
        if ready_frame == format!("READY {operation_id}\n") {
            let mut stdin = child.stdin.take().unwrap();
            writeln!(stdin, "COMMIT {commit_id}").unwrap();
        } else {
            drop(child.stdin.take());
        }
        let mut stdout = ready_frame.into_bytes();
        stdout_reader.read_to_end(&mut stdout).unwrap();
        let status = child.wait().unwrap();
        let mut stderr = Vec::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_end(&mut stderr)
            .unwrap();
        Output {
            status,
            stdout,
            stderr,
        }
    }

    fn invoke(
        &self,
        race: Option<&str>,
        partial_write: bool,
        digest: Option<&str>,
        identity: Option<&str>,
    ) -> Output {
        self.invoke_create(
            "create-test-operation",
            Some("create-test-operation"),
            race,
            partial_write,
            digest,
            identity,
            None,
        )
        .0
    }

    #[allow(clippy::too_many_arguments)]
    fn invoke_create(
        &self,
        operation_id: &str,
        commit_id: Option<&str>,
        race: Option<&str>,
        partial_write: bool,
        digest: Option<&str>,
        identity: Option<&str>,
        final_readback_race: Option<&str>,
    ) -> (Output, bool) {
        let metadata = fs::metadata(&self.selected_root).unwrap();
        let expected_identity = format!("{}:{}", metadata.dev(), metadata.ino());
        let expected_digest = digest.map(str::to_string).unwrap_or_else(|| self.digest());
        let mut command = Command::new(&self.executable);
        command
            .arg(&self.selected_root)
            .arg(&self.selected_root)
            .arg(identity.unwrap_or(&expected_identity))
            .arg(&self.stage_root)
            .arg("create-file")
            .arg("retroarch.cfg")
            .arg("absent")
            .arg(expected_digest)
            .arg(operation_id);
        if let Some(race) = race {
            command.env("EMU_CHEF_TEST_FINAL_OPEN_RACE", race);
        }
        if partial_write {
            command.env("EMU_CHEF_TEST_PARTIAL_FINAL_WRITE", "1");
        }
        if let Some(race) = final_readback_race {
            command.env("EMU_CHEF_TEST_FINAL_READBACK_RACE", race);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("helper process should start");
        let mut stdout_reader = BufReader::new(child.stdout.take().unwrap());
        let mut ready_frame = String::new();
        stdout_reader.read_line(&mut ready_frame).unwrap();
        let target_exists_at_ready = self.target().exists();
        if let Some(commit_id) =
            commit_id.filter(|_| ready_frame == format!("READY {operation_id}\n"))
        {
            let mut stdin = child.stdin.take().unwrap();
            writeln!(stdin, "COMMIT {commit_id}").unwrap();
            stdin.flush().unwrap();
        } else {
            drop(child.stdin.take());
        }
        let mut stdout = ready_frame.into_bytes();
        stdout_reader.read_to_end(&mut stdout).unwrap();
        let status = child.wait().unwrap();
        let mut stderr = Vec::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_end(&mut stderr)
            .unwrap();
        (
            Output {
                status,
                stdout,
                stderr,
            },
            target_exists_at_ready,
        )
    }

    fn invoke_final_readback_fifo_race(&self) -> Output {
        self.invoke_create(
            "create-readback-race",
            Some("create-readback-race"),
            None,
            false,
            None,
            None,
            Some("fifo"),
        )
        .0
    }

    fn target(&self) -> PathBuf {
        self.selected_root.join("retroarch.cfg")
    }

    fn recovery_root(&self, operation_id: &str) -> PathBuf {
        self.selected_root
            .join(".emuchef-rom-recovery")
            .join(operation_id)
    }

    fn operation_status(&self, operation_id: &str) -> Output {
        self.operation_status_version(operation_id, "v1")
    }

    fn assert_completed_status_retained(&self, operation_id: &str, status: &Output) {
        assert!(status.status.success());
        assert!(String::from_utf8_lossy(&status.stdout).contains(" complete retroarch.cfg "));
        let path = self
            .stage_root
            .join(format!(".operation-{operation_id}.v1"));
        assert_eq!(fs::read(&path).unwrap(), status.stdout);
        fs::remove_file(self.stage_root.join("retroarch.cfg")).unwrap();
        assert_eq!(
            fs::remove_dir(&self.stage_root).unwrap_err().kind(),
            std::io::ErrorKind::DirectoryNotEmpty
        );
        fs::remove_file(path).unwrap();
        fs::remove_dir(&self.stage_root).unwrap();
    }

    fn operation_status_version(&self, operation_id: &str, version: &str) -> Output {
        let metadata = fs::metadata(&self.selected_root).unwrap();
        let expected_identity = format!("{}:{}", metadata.dev(), metadata.ino());
        Command::new(&self.executable)
            .arg(&self.selected_root)
            .arg(&self.selected_root)
            .arg(expected_identity)
            .arg(&self.stage_root)
            .arg("operation-status")
            .arg(operation_id)
            .arg(version)
            .output()
            .expect("operation status query should complete")
    }
}

#[test]
fn selected_root_helper_reads_only_the_existing_regular_retroarch_config() {
    let harness = HelperHarness::new();
    let original = b"video_threaded=true\ncustom=original\n";
    fs::write(harness.selected_root.join("retroarch.cfg"), original).unwrap();

    let output = harness.read_configuration();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let (header, encoded) = stdout.split_once('\n').unwrap();
    let mut fields = header.split_whitespace();
    assert_eq!(fields.next(), Some("READ"));
    assert_eq!(
        fields.next().and_then(|value| value.parse::<usize>().ok()),
        Some(original.len())
    );
    assert_eq!(
        fields.next(),
        Some(crate::runtime_configuration::sha256_hex(original).as_str())
    );
    assert_eq!(fields.next(), None);
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(encoded.trim())
            .unwrap(),
        original
    );
}

#[test]
fn selected_root_helper_replaces_the_existing_config_after_operation_bound_commit() {
    let harness = HelperHarness::new();
    let original = b"video_threaded=true\ncustom=original\n";
    let replacement = b"video_threaded=false\ncustom=replaced\n";
    let destination = harness.selected_root.join("retroarch.cfg");
    fs::write(&destination, original).unwrap();
    let original_inode = fs::metadata(&destination).unwrap().ino();

    let output = harness.invoke_replace("replace-operation", original, replacement, true);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(&destination).unwrap(), replacement);
    assert_eq!(fs::metadata(&destination).unwrap().ino(), original_inode);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!(
            "READY replace-operation\nREPLACED {} {} write=complete flush=complete\n",
            replacement.len(),
            crate::runtime_configuration::sha256_hex(replacement)
        )
    );
    harness.assert_completed_status_retained(
        "replace-operation",
        &harness.operation_status("replace-operation"),
    );
}

#[test]
fn selected_root_helper_supports_the_reviewed_two_mebibyte_config_limit() {
    let harness = HelperHarness::new();
    let maximum = 2 * 1024 * 1024;
    let original = vec![b'o'; maximum];
    let replacement = vec![b'n'; maximum];
    fs::write(harness.target(), &original).unwrap();

    let output = harness.invoke_replace("replace-large-config", &original, &replacement, true);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(harness.target()).unwrap(), replacement);
    assert!(String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|line| line.starts_with("REPLACED ")));

    let oversized = vec![b'x'; maximum + 1];
    let output = harness.invoke_replace("reject-oversized-config", &replacement, &oversized, true);

    assert!(!output.status.success());
    assert_eq!(fs::read(harness.target()).unwrap(), replacement);
}

#[test]
fn selected_root_helper_rejects_a_symlinked_retroarch_config_read() {
    let harness = HelperHarness::new();
    let outside = harness._directory.path().join("outside-config");
    fs::write(&outside, b"private data").unwrap();
    std::os::unix::fs::symlink(&outside, harness.selected_root.join("retroarch.cfg")).unwrap();

    let output = harness.read_configuration();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}

#[test]
fn selected_root_helper_creates_and_reads_back_exact_frozen_bytes() {
    let harness = HelperHarness::new();
    let output = harness.invoke(None, false, None, None);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(harness.target()).unwrap(), FROZEN_BYTES);
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains(&harness.digest()));
    assert!(stdout.contains(&FROZEN_BYTES.len().to_string()));
}

#[test]
fn selected_root_helper_waits_for_matching_create_commit_before_mutation() {
    let harness = HelperHarness::new();
    let (output, target_exists_at_ready) = harness.invoke_create(
        "create-operation",
        Some("create-operation"),
        None,
        false,
        None,
        None,
        None,
    );

    assert!(!target_exists_at_ready, "target changed before COMMIT");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        stdout,
        format!(
            "READY create-operation\nCREATED {} {} write=complete flush=complete\n",
            FROZEN_BYTES.len(),
            harness.digest()
        )
    );
    let status = harness.operation_status("create-operation");
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    assert_eq!(
        std::str::from_utf8(&status.stdout).unwrap(),
        format!(
            "STATUS 1 create-operation create complete retroarch.cfg {} {} absent 0 {} {} complete complete\n",
            harness.digest(),
            FROZEN_BYTES.len(),
            harness.digest(),
            FROZEN_BYTES.len(),
        )
    );
    harness.assert_completed_status_retained("create-operation", &status);
}

#[test]
fn selected_root_helper_rejects_a_mismatched_create_commit() {
    let harness = HelperHarness::new();
    let (output, target_exists_at_ready) = harness.invoke_create(
        "create-operation",
        Some("another-operation"),
        None,
        false,
        None,
        None,
        None,
    );

    assert!(!target_exists_at_ready, "target changed before COMMIT");
    assert!(!output.status.success());
    assert!(!harness.target().exists());
    let status = harness.operation_status("create-operation");
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    assert!(String::from_utf8(status.stdout)
        .unwrap()
        .contains(" create aborted retroarch.cfg "));
}

#[test]
fn configuration_helper_records_an_exact_abort_on_eof_after_ready() {
    let harness = HelperHarness::new();
    let (create, _) = harness.invoke_create("no-create", None, None, false, None, None, None);
    assert_eq!(create.stdout, b"READY no-create\n");
    assert!(!create.status.success());
    assert!(!harness.target().exists());
    let original = b"owner configuration";
    fs::write(harness.target(), original).unwrap();
    let replace = harness.invoke_replace("no-replace", original, FROZEN_BYTES, false);
    assert_eq!(replace.stdout, b"READY no-replace\n");
    assert!(!replace.status.success());
    assert_eq!(fs::read(harness.target()).unwrap(), original);
    for (action, prior) in [
        ("create", "absent 0".to_owned()),
        (
            "replace",
            format!(
                "{} {}",
                crate::runtime_configuration::sha256_hex(original),
                original.len()
            ),
        ),
    ] {
        let status = harness.operation_status(&format!("no-{action}"));
        assert!(status.status.success());
        assert_eq!(String::from_utf8(status.stdout).unwrap(), format!(
            "STATUS 1 no-{action} {action} aborted retroarch.cfg {} {} {prior} unknown 0 none none\n",
            harness.digest(), FROZEN_BYTES.len()
        ));
    }
}

#[test]
fn configuration_helper_records_an_exact_abort_for_target_drift_before_ready() {
    let harness = HelperHarness::new();
    let reviewed = b"original";
    let current = b"modified";
    fs::write(harness.target(), current).unwrap();
    let (create, _) = harness.invoke_create("early-create", None, None, false, None, None, None);
    assert_eq!(create.status.code(), Some(10));
    assert!(create.stdout.is_empty());
    assert_eq!(fs::read(harness.target()).unwrap(), current);
    let replace = harness.invoke_replace("early-replace", reviewed, FROZEN_BYTES, true);
    assert_eq!(replace.status.code(), Some(1));
    assert!(replace.stdout.is_empty());
    assert_eq!(fs::read(harness.target()).unwrap(), current);
    for (action, prior) in [
        ("create", "absent 0".to_owned()),
        (
            "replace",
            format!(
                "{} {}",
                crate::runtime_configuration::sha256_hex(reviewed),
                reviewed.len()
            ),
        ),
    ] {
        let status = harness.operation_status(&format!("early-{action}"));
        assert!(status.status.success(), "{action} missing abort evidence");
        assert_eq!(String::from_utf8(status.stdout).unwrap(), format!(
            "STATUS 1 early-{action} {action} aborted retroarch.cfg {} {} {prior} unknown 0 none none\n",
            harness.digest(), FROZEN_BYTES.len()
        ));
    }
}

#[test]
fn selected_root_helper_preserves_initial_and_racing_targets() {
    let initially_present = HelperHarness::new();
    let existing_bytes = b"owner configuration";
    fs::write(initially_present.target(), existing_bytes).unwrap();
    let output = initially_present.invoke(None, false, None, None);
    assert_eq!(output.status.code(), Some(10));
    assert_eq!(
        fs::read(initially_present.target()).unwrap(),
        existing_bytes
    );

    let appears_during_final_open = HelperHarness::new();
    let output = appears_during_final_open.invoke(Some("file"), false, None, None);
    assert_eq!(output.status.code(), Some(10));
    assert_eq!(
        fs::read(appears_during_final_open.target()).unwrap(),
        b"concurrent target"
    );

    let symlink_appears_during_final_open = HelperHarness::new();
    let output = symlink_appears_during_final_open.invoke(Some("symlink"), false, None, None);
    assert_eq!(output.status.code(), Some(10));
    assert!(
        fs::symlink_metadata(symlink_appears_during_final_open.target())
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn selected_root_helper_rejects_stale_identity_and_staged_hash() {
    let stale_identity = HelperHarness::new();
    let output = stale_identity.invoke(None, false, None, Some("1:1"));
    assert!(!output.status.success());
    assert!(!stale_identity.target().exists());

    let wrong_digest = HelperHarness::new();
    let output = wrong_digest.invoke(None, false, Some(&"0".repeat(64)), None);
    assert_eq!(output.status.code(), Some(11));
    assert!(!wrong_digest.target().exists());
}

#[test]
fn selected_root_helper_reports_partial_bytes_without_removing_them() {
    let harness = HelperHarness::new();
    let output = harness.invoke(None, true, None, None);

    assert_eq!(output.status.code(), Some(12));
    assert_eq!(fs::read(harness.target()).unwrap(), b"partial");
}

#[test]
fn selected_root_helper_rejects_fifo_replacement_during_final_readback() {
    let harness = HelperHarness::new();
    let output = harness.invoke_final_readback_fifo_race();

    assert_eq!(output.status.code(), Some(12));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("validate final configuration length"),
        "unexpected helper failure: {stderr}"
    );
    assert!(fs::symlink_metadata(harness.target())
        .unwrap()
        .file_type()
        .is_fifo());
}

#[test]
fn selected_root_helper_creates_a_directory_only_after_matching_commit() {
    let harness = HelperHarness::new();
    fs::create_dir(harness.selected_root.join("nested")).unwrap();
    let target = harness.selected_root.join("nested/empty");

    let rejected = harness.invoke_directory(
        "rom-directory-1",
        "wrong-operation",
        "nested/empty",
        "absent",
    );
    assert!(!rejected.status.success());
    assert!(
        !target.exists(),
        "directory mutation requires matching COMMIT"
    );

    let applied = harness.invoke_directory(
        "rom-directory-2",
        "rom-directory-2",
        "nested/empty",
        "absent",
    );
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert_eq!(
        String::from_utf8(applied.stdout).unwrap(),
        "READY rom-directory-2\nDIRECTORY_CREATED rom-directory-2\n"
    );
    assert!(target.is_dir());
}

#[test]
fn selected_root_helper_creates_missing_directory_parents_after_matching_commit() {
    let harness = HelperHarness::new();
    let target = harness.selected_root.join("new/location/empty");

    let rejected = harness.invoke_directory(
        "rom-directory-parent-1",
        "wrong-operation",
        "new/location/empty",
        "absent",
    );
    assert!(!rejected.status.success());
    assert!(!harness.selected_root.join("new").exists());

    let applied = harness.invoke_directory(
        "rom-directory-parent-2",
        "rom-directory-parent-2",
        "new/location/empty",
        "absent",
    );
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert!(target.is_dir());
    assert!(harness.selected_root.join("new/location").is_dir());
}

#[test]
fn selected_root_helper_does_not_create_directory_parents_beneath_a_symlink() {
    let harness = HelperHarness::new();
    let outside = harness._directory.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let link = harness.selected_root.join("linked");
    std::os::unix::fs::symlink(&outside, &link).unwrap();

    let result = harness.invoke_directory(
        "rom-directory-link",
        "rom-directory-link",
        "linked/new/empty",
        "absent",
    );
    assert!(!result.status.success());
    assert!(!outside.join("new").exists());
    assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
}

#[test]
fn selected_root_helper_streams_and_journals_one_rom_after_matching_commit() {
    let harness = HelperHarness::new();
    fs::write(
        harness.selected_root.join("sentinel.txt"),
        b"keep destination-only data",
    )
    .unwrap();
    let payload = b"ROM bytes with\0binary data";
    let output = harness.invoke_stream(
        "rom-operation-1",
        "nested/game.rom",
        "absent",
        payload,
        false,
        false,
        None,
    );

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.starts_with("READY rom-operation-1\n"));
    assert!(stdout.contains(&format!(
        "APPLIED {} {}\n",
        crate::runtime_configuration::sha256_hex(payload),
        payload.len()
    )));
    assert_eq!(
        fs::read(harness.selected_root.join("nested/game.rom")).unwrap(),
        payload
    );
    assert_eq!(
        fs::read(harness.selected_root.join("sentinel.txt")).unwrap(),
        b"keep destination-only data"
    );

    let status = harness.operation_status_version("rom-operation-1", "v2");
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status = String::from_utf8(status.stdout).unwrap();
    assert!(status.starts_with("STATUS 2 rom-operation-1 publish complete "));
    assert!(status.contains(" .stage-rom-operation-1 "));
    assert!(status.contains(" .original-rom-operation-1 "));
    assert!(
        status.ends_with(" complete complete exchange=0\n")
            || status.ends_with(" complete complete exchange=1\n")
    );
}

#[test]
fn selected_root_helper_accepts_parent_bound_shared_storage_recovery_permissions() {
    let harness = HelperHarness::new_shared_storage();
    let recovery_parent = harness.selected_root.join(".emuchef-rom-recovery");
    fs::create_dir(&recovery_parent).unwrap();
    fs::set_permissions(&recovery_parent, fs::Permissions::from_mode(0o2770)).unwrap();

    let target = harness.selected_root.join("game.gb");
    let original = b"original shared-storage ROM";
    let replacement = b"replacement shared-storage ROM";
    fs::write(&target, original).unwrap();
    let metadata = fs::metadata(&target).unwrap();
    let precondition = format!(
        "file|{}:{}|{}",
        metadata.dev(),
        metadata.ino(),
        crate::runtime_configuration::sha256_hex(original)
    );
    let operation_id = "rom-shared-storage-recovery";
    let output = harness.invoke_stream(
        operation_id,
        "game.gb",
        &precondition,
        replacement,
        false,
        false,
        None,
    );

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(target).unwrap(), replacement);
    let recovery = harness.recovery_root(operation_id);
    let recovery_metadata = fs::metadata(&recovery).unwrap();
    assert_eq!(recovery_metadata.uid(), metadata.uid());
    assert_eq!(recovery_metadata.gid(), metadata.gid());
    assert_eq!(
        fs::read(recovery.join(format!(".original-{operation_id}"))).unwrap(),
        original
    );
}

#[test]
fn v2_operation_status_distinguishes_missing_from_invalid_status() {
    let harness = HelperHarness::new();
    let missing_v2 = harness.operation_status_version("missing-operation", "v2");
    assert!(
        missing_v2.status.success(),
        "{}",
        String::from_utf8_lossy(&missing_v2.stderr)
    );
    assert_eq!(String::from_utf8(missing_v2.stdout).unwrap(), "missing\n");

    let missing_v1 = harness.operation_status_version("missing-operation", "v1");
    assert!(!missing_v1.status.success());

    fs::write(
        harness.stage_root.join(".operation-corrupt-operation.v2"),
        b"broken status\n",
    )
    .unwrap();
    let corrupt_v2 = harness.operation_status_version("corrupt-operation", "v2");
    assert!(!corrupt_v2.status.success());
    assert_ne!(String::from_utf8(corrupt_v2.stdout).unwrap(), "missing\n");
}

#[test]
fn selected_root_helper_publishes_absent_rom_when_hard_links_are_denied() {
    let harness = HelperHarness::new_with_linkat_denied();
    let payload = b"ROM bytes on shared storage";
    let target = harness.selected_root.join("nested/game.rom");

    let output = harness.invoke_stream(
        "rom-add-hardlink-denied",
        "nested/game.rom",
        "absent",
        payload,
        false,
        false,
        None,
    );

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(target).unwrap(), payload);
    assert!(String::from_utf8_lossy(&output.stdout).contains("APPLIED "));
}

#[test]
fn selected_root_helper_updates_only_the_reviewed_existing_rom() {
    let harness = HelperHarness::new();
    let parent = harness.selected_root.join("library");
    fs::create_dir(&parent).unwrap();
    let target = parent.join("game.rom");
    let original = b"old ROM bytes";
    let replacement = b"new ROM bytes";
    fs::write(&target, original).unwrap();
    let metadata = fs::metadata(&target).unwrap();
    let precondition = format!(
        "file|{}:{}|{}",
        metadata.dev(),
        metadata.ino(),
        crate::runtime_configuration::sha256_hex(original)
    );

    let output = harness.invoke_stream(
        "rom-update-1",
        "library/game.rom",
        &precondition,
        replacement,
        false,
        false,
        None,
    );

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(&target).unwrap(), replacement);
}

#[test]
fn selected_root_helper_records_interrupted_fallback_publish_for_reconciliation() {
    let harness = HelperHarness::new();
    let parent = harness.selected_root.join("library");
    fs::create_dir(&parent).unwrap();
    let target = parent.join("game.gb");
    let original = b"reviewed destination bytes";
    let replacement = b"reviewed source bytes";
    fs::write(&target, original).unwrap();
    let metadata = fs::metadata(&target).unwrap();
    let precondition = format!(
        "file|{}:{}|{}",
        metadata.dev(),
        metadata.ino(),
        crate::runtime_configuration::sha256_hex(original)
    );
    let operation_id = "rom-interrupted-fallback-publish";

    let output = harness.invoke_stream_with_controls(
        operation_id,
        "library/game.gb",
        &precondition,
        replacement,
        false,
        false,
        None,
        true,
        true,
        false,
        false,
    );

    assert_eq!(output.status.code(), Some(93));
    assert!(
        !target.exists(),
        "fallback interruption leaves a temporary gap"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("APPLIED "));
    let recovery_root = harness.recovery_root(operation_id);
    assert_eq!(
        fs::read(recovery_root.join(format!(".stage-{operation_id}"))).unwrap(),
        replacement
    );
    assert_eq!(
        fs::read(recovery_root.join(format!(".original-{operation_id}"))).unwrap(),
        original
    );

    let status = harness.operation_status_version(operation_id, "v2");
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status = String::from_utf8(status.stdout).unwrap();
    assert!(status.starts_with(&format!("STATUS 2 {operation_id} publish prepared ")));
    assert!(status.contains(&format!(".stage-{operation_id}")));
    assert!(status.contains(&format!(".original-{operation_id}")));
}

#[test]
fn selected_root_helper_retains_the_displaced_rom_outside_the_destination_tree() {
    let harness = HelperHarness::new();
    let parent = harness.selected_root.join("library");
    fs::create_dir(&parent).unwrap();
    let target = parent.join("game.rom");
    let original = b"original ROM bytes retained until union verification";
    let replacement = b"reviewed replacement ROM bytes";
    fs::write(&target, original).unwrap();
    let metadata = fs::metadata(&target).unwrap();
    let precondition = format!(
        "file|{}:{}|{}",
        metadata.dev(),
        metadata.ino(),
        crate::runtime_configuration::sha256_hex(original)
    );
    let operation_id = "rom-update-retained-original";

    let output = harness.invoke_stream_with_controls(
        operation_id,
        "library/game.rom",
        &precondition,
        replacement,
        false,
        false,
        None,
        true,
        false,
        false,
        false,
    );

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(target).unwrap(), replacement);
    assert_eq!(
        fs::read(
            harness
                .recovery_root(operation_id)
                .join(format!(".original-{operation_id}"))
        )
        .unwrap(),
        original
    );
}

#[test]
fn selected_root_helper_fallback_refuses_an_occupied_destination_after_parking() {
    let harness = HelperHarness::new();
    let parent = harness.selected_root.join("library");
    fs::create_dir(&parent).unwrap();
    let target = parent.join("game.rom");
    let original = b"reviewed original ROM bytes";
    let replacement = b"reviewed replacement ROM bytes";
    let occupied = b"unexpected destination after original park";
    fs::write(&target, original).unwrap();
    let metadata = fs::metadata(&target).unwrap();
    let precondition = format!(
        "file|{}:{}|{}",
        metadata.dev(),
        metadata.ino(),
        crate::runtime_configuration::sha256_hex(original)
    );
    let operation_id = "rom-update-no-replace-occupied";

    let output = harness.invoke_stream_with_controls(
        operation_id,
        "library/game.rom",
        &precondition,
        replacement,
        false,
        false,
        Some("after-park"),
        true,
        false,
        false,
        false,
    );

    assert!(
        !output.status.success(),
        "no-replace publication must reject an occupied destination"
    );
    assert_eq!(fs::read(&target).unwrap(), occupied);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("APPLIED "));
    let recovery_root = harness.recovery_root(operation_id);
    assert_eq!(
        fs::read(recovery_root.join(format!(".original-{operation_id}"))).unwrap(),
        original
    );
    assert_eq!(
        fs::read(recovery_root.join(format!(".stage-{operation_id}"))).unwrap(),
        replacement
    );
}

#[test]
fn selected_root_helper_preserves_destination_changed_after_final_precondition() {
    let harness = HelperHarness::new();
    let parent = harness.selected_root.join("library");
    fs::create_dir(&parent).unwrap();
    let target = parent.join("game.rom");
    let reviewed = b"reviewed ROM bytes";
    let concurrent = b"concurrent ROM bytes";
    let replacement = b"candidate ROM bytes";
    fs::write(&target, reviewed).unwrap();
    let metadata = fs::metadata(&target).unwrap();
    let precondition = format!(
        "file|{}:{}|{}",
        metadata.dev(),
        metadata.ino(),
        crate::runtime_configuration::sha256_hex(reviewed)
    );

    let output = harness.invoke_stream(
        "rom-update-raced",
        "library/game.rom",
        &precondition,
        replacement,
        true,
        false,
        None,
    );

    assert!(
        !output.status.success(),
        "a destination that changed after review must not be overwritten"
    );
    assert_eq!(fs::read(&target).unwrap(), concurrent);
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("APPLIED "),
        "a stale destination must not receive a success receipt"
    );
}

#[test]
fn failed_rename_capability_probe_removes_its_temporary_entries() {
    let harness = HelperHarness::new();
    let parent = harness.selected_root.join("library");
    fs::create_dir(&parent).unwrap();
    let operation_id = "rom-rename-capability-probe-failure";
    let output = harness.invoke_stream_with_controls(
        operation_id,
        "library/game.rom",
        "absent",
        b"reviewed source bytes",
        false,
        false,
        None,
        false,
        false,
        true,
        false,
    );

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("probe successful no-replace publication"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for probe_name in [
        format!(".rename-probe-{operation_id}-exchange-source"),
        format!(".rename-probe-{operation_id}-noreplace-source"),
        format!(".rename-probe-{operation_id}-occupied-source"),
    ] {
        assert!(
            !parent.join(probe_name).exists(),
            "failed capability probe must clean its exact destination entries"
        );
    }
    let recovery_root = harness.recovery_root(operation_id);
    assert!(!recovery_root
        .join(format!(".rename-probe-{operation_id}-exchange-target"))
        .exists());
    assert!(!recovery_root
        .join(format!(".rename-probe-{operation_id}-noreplace-target"))
        .exists());
    assert!(!parent.join("game.rom").exists());
}

#[test]
fn interrupted_rename_capability_probe_leaves_exact_operation_entries() {
    let harness = HelperHarness::new();
    let parent = harness.selected_root.join("library");
    fs::create_dir(&parent).unwrap();
    let operation_id = "rom-rename-capability-probe-interrupted";
    let output = harness.invoke_stream_with_controls(
        operation_id,
        "library/game.rom",
        "absent",
        b"reviewed source bytes",
        false,
        false,
        None,
        false,
        false,
        false,
        true,
    );

    assert_eq!(output.status.code(), Some(94));
    let operation_status = harness.operation_status_version(operation_id, "v2");
    assert!(operation_status.status.success());
    assert!(String::from_utf8(operation_status.stdout)
        .unwrap()
        .starts_with(&format!("STATUS 2 {operation_id} publish probe_pending ")));
    assert_eq!(
        fs::read(parent.join(format!(".rename-probe-{operation_id}-exchange-source"))).unwrap(),
        b"exchange-source\n",
        "the interrupted probe must leave its exact destination-side evidence"
    );
    let recovery_root = harness.recovery_root(operation_id);
    assert_eq!(
        fs::read(recovery_root.join(format!(".rename-probe-{operation_id}-exchange-target")))
            .unwrap(),
        b"exchange-target\n"
    );
    assert!(!parent.join("game.rom").exists());
}

#[test]
fn rename_capability_probe_is_reused_across_directories_on_one_filesystem() {
    let harness = HelperHarness::new();
    fs::create_dir(harness.selected_root.join("first")).unwrap();
    fs::create_dir(harness.selected_root.join("second")).unwrap();
    let recovery_owner_id = "rom-filesystem-capability-scope";

    let first = harness.invoke_stream_with_recovery_owner(
        "rom-filesystem-capability-scope-f000001",
        recovery_owner_id,
        "first/game.gb",
        b"first payload",
    );
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );

    let second = harness.invoke_stream_with_recovery_owner(
        "rom-filesystem-capability-scope-f000002",
        recovery_owner_id,
        "second/game.gb",
        b"second payload",
    );
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );

    let recovery_root = harness.recovery_root(recovery_owner_id);
    let capability_records = fs::read_dir(&recovery_root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".capabilities-"))
        .collect::<Vec<_>>();
    assert_eq!(capability_records.len(), 1);
    assert!(capability_records[0].ends_with(".v4"));
    assert_eq!(
        fs::read(harness.selected_root.join("first/game.gb")).unwrap(),
        b"first payload"
    );
    assert_eq!(
        fs::read(harness.selected_root.join("second/game.gb")).unwrap(),
        b"second payload"
    );
}

#[test]
fn selected_root_helper_exchange_restores_a_raced_in_destination() {
    let harness = HelperHarness::new();
    let parent = harness.selected_root.join("library");
    fs::create_dir(&parent).unwrap();
    let target = parent.join("game.rom");
    let reviewed = b"reviewed ROM bytes";
    let concurrent = b"concurrent ROM bytes";
    let replacement = b"candidate ROM bytes";
    fs::write(&target, reviewed).unwrap();
    let metadata = fs::metadata(&target).unwrap();
    let precondition = format!(
        "file|{}:{}|{}",
        metadata.dev(),
        metadata.ino(),
        crate::runtime_configuration::sha256_hex(reviewed)
    );
    let operation_id = "rom-update-exchange-raced";

    let output = harness.invoke_stream(
        operation_id,
        "library/game.rom",
        &precondition,
        replacement,
        false,
        false,
        Some("identity-replacement"),
    );
    let operation_status = fs::read_to_string(
        harness
            .stage_root
            .join(format!(".operation-{operation_id}.v2")),
    )
    .unwrap();
    if operation_status.contains("exchange=0") {
        eprintln!("rename exchange is unsupported on this filesystem; fallback race path ran");
    } else {
        assert!(operation_status.contains("exchange=1"));
    }

    assert!(!output.status.success());
    assert_eq!(fs::read(&target).unwrap(), concurrent);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("APPLIED "));
    let recovery_root = harness.recovery_root(operation_id);
    assert_eq!(
        fs::read(recovery_root.join(format!(".stage-{operation_id}"))).unwrap(),
        replacement
    );
    assert!(!recovery_root
        .join(format!(".original-{operation_id}"))
        .exists());
    let capability_records = fs::read_dir(&recovery_root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".capabilities-"))
        .collect::<Vec<_>>();
    assert_eq!(capability_records.len(), 1);
    assert!(capability_records[0].ends_with(".v4"));
    let target_parent = target.parent().unwrap();
    let destination_metadata = fs::metadata(target_parent).unwrap();
    let recovery_metadata = fs::metadata(&recovery_root).unwrap();
    let exchange = if operation_status.contains("exchange=1") {
        "1"
    } else {
        "0"
    };
    assert_eq!(
        fs::read_to_string(recovery_root.join(&capability_records[0])).unwrap(),
        format!(
            "CAPABILITIES 4 destination_fs={} recovery_fs={} exchange={} noreplace=1\n",
            destination_metadata.dev(),
            recovery_metadata.dev(),
            exchange,
        )
    );
    assert!(!fs::read_dir(target_parent).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".rename-capability-probe-")
    }));
}

#[test]
fn selected_root_helper_does_not_replace_absent_target_that_appears_before_publication() {
    let harness = HelperHarness::new();
    let payload = b"candidate ROM bytes";
    let target = harness.selected_root.join("nested/game.rom");

    let output = harness.invoke_stream(
        "rom-add-raced-absent",
        "nested/game.rom",
        "absent",
        payload,
        false,
        true,
        None,
    );

    assert!(
        !output.status.success(),
        "a target created after the final precondition must remain untouched"
    );
    assert_eq!(fs::read(&target).unwrap(), b"concurrent ROM bytes");
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("APPLIED "),
        "a raced target must not receive a success receipt"
    );
}

#[test]
fn selected_root_helper_preserves_destination_changed_during_rollback() {
    let harness = HelperHarness::new();
    let parent = harness.selected_root.join("library");
    fs::create_dir(&parent).unwrap();
    let target = parent.join("game.rom");
    let reviewed = b"reviewed ROM bytes";
    let before_rollback = b"concurrent bytes before rollback";
    let during_rollback = b"concurrent bytes during rollback";
    let replacement = b"candidate ROM bytes";
    fs::write(&target, reviewed).unwrap();
    let metadata = fs::metadata(&target).unwrap();
    let precondition = format!(
        "file|{}:{}|{}",
        metadata.dev(),
        metadata.ino(),
        crate::runtime_configuration::sha256_hex(reviewed)
    );

    let output = harness.invoke_stream(
        "rom-update-rollback-raced",
        "library/game.rom",
        &precondition,
        replacement,
        false,
        false,
        Some("during"),
    );

    assert!(
        !output.status.success(),
        "a destination changed during rollback must not be reported as applied"
    );
    assert_eq!(fs::read(&target).unwrap(), during_rollback);
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("APPLIED "),
        "a destination changed during rollback must not receive a success receipt"
    );
    let recovery_root = harness.recovery_root("rom-update-rollback-raced");
    let retained_entry = fs::read_dir(&recovery_root)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| fs::read(path).is_ok_and(|bytes| bytes == before_rollback))
        .expect("the pre-rollback destination must remain recoverable");
    assert_eq!(fs::read(retained_entry).unwrap(), before_rollback);
}

#[test]
fn selected_root_helper_restores_destination_changed_before_exchange() {
    let harness = HelperHarness::new();
    let parent = harness.selected_root.join("library");
    fs::create_dir(&parent).unwrap();
    let target = parent.join("game.rom");
    let reviewed = b"reviewed ROM bytes";
    let changed = b"concurrent bytes before rollback";
    let replacement = b"candidate ROM bytes";
    fs::write(&target, reviewed).unwrap();
    let metadata = fs::metadata(&target).unwrap();
    let precondition = format!(
        "file|{}:{}|{}",
        metadata.dev(),
        metadata.ino(),
        crate::runtime_configuration::sha256_hex(reviewed)
    );

    let output = harness.invoke_stream(
        "rom-update-stale-before-exchange",
        "library/game.rom",
        &precondition,
        replacement,
        false,
        false,
        Some("before"),
    );

    assert!(!output.status.success());
    assert_eq!(fs::read(&target).unwrap(), changed);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("APPLIED "));
}
