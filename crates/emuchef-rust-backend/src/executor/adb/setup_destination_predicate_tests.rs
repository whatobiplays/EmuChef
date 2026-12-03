use super::{
    AdbCommandError, AdbCommandExecutor, AdbCommandResult, RealAdbDevice,
    StorageEvidenceCommandRunner, ADB_COMMAND_FAILURE_MESSAGE,
};
use crate::device_storage::list_device_volumes_with_runner;
use crate::executor::copy_commit::AndroidCopyCommitDevice;
use crate::executor::{
    inspect_android_setup_destination, verify_setup_destination_precondition_with_device,
    DeviceOperationKind,
};
use crate::owned_process::ProcessOperation;
use crate::storage_targets::{StorageTargetBinding, StorageTargetVolumeKind};
use std::cell::RefCell;
use std::collections::HashMap;

const SERIAL: &str = "reviewed-device";
const ROOT: &str = "/storage/emulated/0";
const GAMES: &str = "/storage/emulated/0/Games";
const GAMES_LINK: &str = "test -L /storage/emulated/0/Games";
const LEAF_EXISTS: &str = "test -e /storage/emulated/0/Games/New";
const LEAF_LINK: &str = "test -L /storage/emulated/0/Games/New";
const MOUNT: &str = "Volumes:
 VolumeInfo{emulated;0}:
  type=EMULATED mountUserId=0 state=MOUNTED
  path=/storage/emulated/0
Primary storage UUID: private
";

type Reply = (i32, &'static str, &'static str);
const TRUE: Reply = (0, "", "");
const FALSE: Reply = (1, "", "");

#[derive(Debug)]
struct DestinationCommands {
    shell: HashMap<&'static str, Reply>,
}

impl AdbCommandExecutor for DestinationCommands {
    fn run_for(
        &mut self,
        args: &[String],
        operation: ProcessOperation,
    ) -> Result<AdbCommandResult, AdbCommandError> {
        let argv: Vec<_> = args.iter().map(String::as_str).collect();
        let (returncode, stdout, stderr) = match (operation, argv.as_slice()) {
            (ProcessOperation::Probe, ["adb", "devices", "-l"]) => (
                0,
                "List of devices attached\nreviewed-device\tdevice transport_id:1\n",
                "",
            ),
            (ProcessOperation::Probe, ["adb", "-s", SERIAL, "shell", "dumpsys", "mount"]) => {
                (0, MOUNT, "")
            }
            (
                ProcessOperation::Probe,
                ["adb", "-s", SERIAL, "shell", "sm", "list-volumes", "all"],
            ) => (0, "emulated;0 mounted null\n", ""),
            (ProcessOperation::Predicate, ["adb", "-s", SERIAL, "shell", command]) => {
                self.shell[*command]
            }
            _ => panic!("unexpected {operation:?} command {args:?}"),
        };
        Ok(AdbCommandResult {
            args: args.to_vec(),
            returncode,
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
        })
    }
}

fn setup_destination() -> (RealAdbDevice<DestinationCommands>, StorageTargetBinding) {
    let commands = DestinationCommands {
        shell: HashMap::from([
            ("id -u", (0, "2000", "")),
            ("readlink /sdcard", (0, "/storage/self/primary", "")),
            ("readlink /storage/self/primary", (0, ROOT, "")),
            ("readlink -f /storage/emulated/0", (0, ROOT, "")),
            ("readlink -f /storage/emulated/0/Games", (0, GAMES, "")),
            ("stat -c %d:%i /storage/emulated", (0, "253:1", "")),
            ("stat -c %d:%i /storage/emulated/0", (0, "253:2", "")),
            ("stat -c %d:%i /storage/emulated/0/Games", (0, "253:3", "")),
            ("test -d /storage/emulated/0", TRUE),
            ("test -w /storage/emulated/0", TRUE),
            ("test -d /storage/emulated/0/Games", TRUE),
            ("test -e /storage/emulated/0/Games", TRUE),
            (GAMES_LINK, FALSE),
            (LEAF_EXISTS, FALSE),
            (LEAF_LINK, FALSE),
        ]),
    };
    let mut device = RealAdbDevice::with_executor("adb", Some(SERIAL), commands);
    let runner = StorageEvidenceCommandRunner {
        runner: RefCell::new(&mut device.runner),
    };
    let observation = list_device_volumes_with_runner("adb", SERIAL, &runner).unwrap();
    let volume = &observation["volumes"][0];
    let binding = StorageTargetBinding {
        id: "games".into(),
        device_plan: "plan.test".into(),
        session_epoch: 1,
        name: "Games".into(),
        relative_path: "Games/New".into(),
        volume_handle: "1".repeat(32),
        volume_kind: StorageTargetVolumeKind::InternalShared,
        mount_root: volume["mountRoot"].as_str().unwrap().into(),
        volume_identity: volume["identityToken"].as_str().unwrap().into(),
        volume_continuity: volume["continuityToken"].as_str().unwrap().into(),
        observation_token: observation["observationToken"].as_str().unwrap().into(),
    };
    (device, binding)
}

#[test]
fn probe_errors_reject_reviewed_absence() {
    let (mut device, binding) = setup_destination();
    let (reviewed, _) = inspect_android_setup_destination(&mut device, &binding).unwrap();
    for command in [LEAF_EXISTS, LEAF_LINK] {
        for reply in [
            (2, "", ""),
            (1, "", "Permission denied"),
            (1, "Permission denied", ""),
            (0, "", "unexpected diagnostic"),
        ] {
            device.runner.executor.shell.insert(command, reply);
            let inspection = inspect_android_setup_destination(&mut device, &binding);
            assert_eq!(
                inspection.unwrap_err(),
                ADB_COMMAND_FAILURE_MESSAGE,
                "{command} {reply:?}"
            );
            let recheck =
                verify_setup_destination_precondition_with_device(&mut device, &binding, &reviewed);
            assert_eq!(
                recheck.unwrap_err(),
                ADB_COMMAND_FAILURE_MESSAGE,
                "{command} {reply:?}"
            );
            let adapter_recheck = AndroidCopyCommitDevice::verify_setup_destination_precondition(
                &mut device,
                &binding,
                &reviewed,
            );
            assert_eq!(
                adapter_recheck.unwrap_err().kind,
                DeviceOperationKind::CommandFailed,
                "{command} {reply:?}"
            );
        }
        device.runner.executor.shell.insert(command, FALSE);
    }
}

#[test]
fn clean_predicates_distinguish_present_missing_and_symlink_components() {
    let (mut device, binding) = setup_destination();
    let (reviewed, manifest) = inspect_android_setup_destination(&mut device, &binding).unwrap();
    assert_eq!(reviewed.existing_anchor_path, GAMES);
    assert_eq!(reviewed.missing_components, ["New"]);
    assert!(manifest.is_empty());
    AndroidCopyCommitDevice::verify_setup_destination_precondition(
        &mut device,
        &binding,
        &reviewed,
    )
    .expect("the copy adapter should accept the reviewed missing child");

    // Games exists. Its missing child also needs a link check to rule out a dangling link.
    for command in [GAMES_LINK, LEAF_LINK] {
        device.runner.executor.shell.insert(command, TRUE);
        let error = inspect_android_setup_destination(&mut device, &binding).unwrap_err();
        assert_eq!(
            error, "Setup Location destination contains a symbolic link",
            "{command}"
        );
        device.runner.executor.shell.insert(command, FALSE);
    }
}

#[test]
fn public_projection_uses_the_observed_android_anchor() {
    use crate::execution_session::SetupLocationReviewSource;
    use crate::request::sanitize_setup_location_copy_action;
    use serde_json::json;

    let (mut device, binding) = setup_destination();
    let (observed, _) = inspect_android_setup_destination(&mut device, &binding).unwrap();
    let destination = binding.destination_path().unwrap();
    let raw = json!({
        "deviceLocation": destination,
        "copyChanges": {"selectedBoundary": destination}
    });
    let mut action = raw.clone();
    let android = SetupLocationReviewSource::Android;
    sanitize_setup_location_copy_action(&mut action, &binding, &observed, &android).unwrap();
    assert_eq!(
        action,
        json!({
            "copyChanges": {"selectedBoundary": "Games (Internal storage) /Games/New; create missing directories: New"}
        })
    );

    let native = tempfile::tempdir().unwrap();
    let native_anchor = native.path().join("storage/emulated/0/Games");
    for other in [
        native_anchor.to_str().unwrap(),
        "/storage/emulated/1/Games",
        destination.as_str(),
    ] {
        let mut changed = observed.clone();
        changed.existing_anchor_path = other.to_string();
        assert!(sanitize_setup_location_copy_action(
            &mut raw.clone(),
            &binding,
            &changed,
            &android
        )
        .is_err());
    }
    let mut leaking = raw;
    leaking["description"] = json!(observed.existing_anchor_binding);
    assert!(
        sanitize_setup_location_copy_action(&mut leaking, &binding, &observed, &android).is_err()
    );
}
