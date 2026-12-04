use super::{
    admission_tests, cancellation_tests,
    reviewed::{ControlledEffect, ControlledRun, Effect},
    Engine,
};
use std::{
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub(super) const CHILD_MODE: &str = "EMUCHEF_ENGINE_SIGNAL_TEST_CHILD";
pub(super) const READY_PATH: &str = "EMUCHEF_ENGINE_SIGNAL_TEST_READY";
pub(super) const RESULT_PATH: &str = "EMUCHEF_ENGINE_SIGNAL_TEST_RESULT";
pub(super) const FIXTURE: &str = "EMUCHEF_ENGINE_TEST_EFFECT_DIRECTORY";
pub(super) const ROM_CLI_ARGS: &str = "EMUCHEF_ENGINE_TEST_ROM_CLI_ARGS";
pub(super) const ROM_CLI_TEST_ADB_ENDPOINT: &str = "EMUCHEF_ENGINE_TEST_ROM_ADB_ENDPOINT";
pub(super) const ROM_CLI_TEST_ADB_SERVER_PID: &str = "EMUCHEF_ENGINE_TEST_ROM_ADB_SERVER_PID";
pub(super) const ROM_CLI_TEST_ADB_SERVER_EXECUTABLE: &str =
    "EMUCHEF_ENGINE_TEST_ROM_ADB_SERVER_EXECUTABLE";
pub(super) const ROM_CLI_TEST_OPERATION_ID: &str = "EMUCHEF_ENGINE_TEST_ROM_OPERATION_ID";

#[test]
#[ignore = "invoked by cross-process Engine regressions"]
fn engine_subprocess() {
    let mode = std::env::var(CHILD_MODE).expect("Engine fixture mode");
    match mode.as_str() {
        "signal" => cancellation_tests::run_signal_test_child(),
        "owner-loss" => cancellation_tests::run_owner_loss_child(),
        "restart" => run_restart_child(),
        "write-ambiguous-receipt" => admission_tests::run_ambiguous_receipt_child(),
        "revalidate-receipt" => Engine::open()
            .unwrap()
            .ensure_admission_clear()
            .expect("fresh Engine should validate and synchronize the receipt"),
        "review-race" => admission_tests::run_review_race_child(),
        "race-contender" => admission_tests::run_race_contender(),
        "mandatory-sync-failure" => admission_tests::run_mandatory_sync_failure(),
        "check-account-bound-state" => admission_tests::run_account_bound_state_child(),
        "rom-cli" => run_rom_cli_child(),
        "expect-canonical-lock" => {
            let error = Engine::new().ensure_admission_clear().unwrap_err();
            assert!(error
                .to_string()
                .contains("another process holds the Engine lock"));
        }
        "expect-legacy-marker" => {
            let error = Engine::new().ensure_admission_clear().unwrap_err();
            assert!(error.to_string().contains("legacy operation marker"));
        }
        _ => panic!("unknown Engine fixture mode: {mode}"),
    }
}

fn run_rom_cli_child() {
    let args = serde_json::from_str::<Vec<String>>(
        &std::env::var(ROM_CLI_ARGS).expect("ROM CLI arguments"),
    )
    .expect("parse ROM CLI arguments");
    if let Ok(endpoint) = std::env::var(ROM_CLI_TEST_ADB_ENDPOINT) {
        let endpoint = endpoint
            .parse::<SocketAddr>()
            .expect("parse isolated ROM ADB endpoint");
        let server_pid = std::env::var(ROM_CLI_TEST_ADB_SERVER_PID)
            .expect("isolated ADB server PID")
            .parse::<u32>()
            .expect("parse isolated ADB server PID");
        let server_executable = PathBuf::from(
            std::env::var_os(ROM_CLI_TEST_ADB_SERVER_EXECUTABLE)
                .expect("isolated ADB server executable"),
        );
        super::adb_server::install_test_server(endpoint, server_pid, &server_executable)
            .expect("install isolated ROM ADB server identity");
    }
    let output = match std::env::var(ROM_CLI_TEST_OPERATION_ID) {
        Ok(operation_id) => super::rom::run_cli_with_test_operation_id(&args, &operation_id),
        Err(_) => super::rom::run_cli(&args),
    };
    let value = serde_json::json!({
        "exitCode": output.exit_code,
        "stdout": output.stdout,
        "stderr": output.stderr,
    });
    fs::write(
        std::env::var_os(RESULT_PATH).expect("ROM CLI result path"),
        serde_json::to_vec(&value).expect("serialize ROM CLI result"),
    )
    .expect("write ROM CLI result");
}

pub(super) fn result_path() -> PathBuf {
    PathBuf::from(std::env::var_os(RESULT_PATH).expect("result path"))
}

pub(super) fn fixture_directory() -> PathBuf {
    PathBuf::from(std::env::var_os(FIXTURE).expect("fixture directory"))
}

pub(super) fn controlled_effect(directory: &Path, id: &str, run: ControlledRun) -> Effect {
    let input = directory.join(format!("{id}.input"));
    let target = directory.join(format!("{id}.target"));
    fs::write(&input, b"reviewed bytes").unwrap();
    fs::write(&target, b"target identity").unwrap();
    Effect::Controlled(ControlledEffect {
        operation_id: id.into(),
        input,
        target,
        output: directory.join(format!("{id}.output")),
        run,
    })
}

pub(super) fn run_restart_child() {
    let engine = Engine::open().expect("open fresh Engine after owner loss");
    assert!(
        engine
            .ensure_admission_clear()
            .unwrap_err()
            .to_string()
            .contains("remains unresolved"),
        "unresolved work must block admission after restart"
    );
    fs::write(
        std::env::var_os(RESULT_PATH).expect("test parent provides result path"),
        "blocked",
    )
    .expect("report restart admission result");
}

pub(super) fn make_child_command(
    home: &std::path::Path,
    local_app_data: &std::path::Path,
    state_home: &std::path::Path,
) -> Command {
    let mut command = Command::new(std::env::current_exe().expect("locate test executable"));
    command
        .args([
            "--exact",
            "engine::test_support::engine_subprocess",
            "--ignored",
            "--nocapture",
        ])
        .env(FIXTURE, home.parent().expect("fixture parent"))
        .env("HOME", home)
        .env("EMUCHEF_ENGINE_TEST_ACCOUNT_HOME", home)
        .env("USERPROFILE", home)
        .env("APPDATA", home.join("roaming-app-data"))
        .env("LOCALAPPDATA", local_app_data)
        .env("XDG_DATA_HOME", home.join("data-home"))
        .env("XDG_STATE_HOME", state_home)
        .env_remove(ROM_CLI_TEST_ADB_ENDPOINT)
        .env_remove(ROM_CLI_TEST_ADB_SERVER_PID)
        .env_remove(ROM_CLI_TEST_ADB_SERVER_EXECUTABLE)
        .env_remove(ROM_CLI_TEST_OPERATION_ID)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0000_0200);
    }

    command
}

pub(super) fn wait_for_exit(child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = child.try_wait().expect("check Engine fixture") {
            assert!(status.success(), "Engine fixture failed: {status}");
            return;
        }
        if Instant::now() >= deadline {
            child.kill().expect("stop hung Engine fixture");
            panic!("Engine fixture did not exit before its deadline");
        }
        thread::sleep(Duration::from_millis(10));
    }
}
