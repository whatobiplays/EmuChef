use crate::engine::Engine;
use crate::engine::{OperationObligation, SettlementEvidence};
use std::fs;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const CHILD_MODE: &str = "EMUCHEF_ENGINE_SIGNAL_TEST_CHILD";
const READY_PATH: &str = "EMUCHEF_ENGINE_SIGNAL_TEST_READY";
const RESULT_PATH: &str = "EMUCHEF_ENGINE_SIGNAL_TEST_RESULT";

#[test]
fn os_signal_requests_engine_cancellation_and_stops_a_controlled_effect() {
    if let Some(mode) = std::env::var_os(CHILD_MODE).and_then(|mode| mode.into_string().ok()) {
        if mode == "signal" {
            run_signal_test_child();
        } else if mode == "owner-loss" {
            run_owner_loss_child();
        } else if mode == "restart" {
            run_restart_child();
        } else if mode == "write-ambiguous-receipt" {
            run_ambiguous_receipt_child();
        } else if mode == "revalidate-receipt" {
            let engine = Engine::open().expect("open fresh Engine after receipt sync failure");
            engine
                .ensure_admission_clear()
                .expect("fresh process should validate and synchronize the receipt");
        } else {
            panic!("unknown child mode: {mode}");
        }
        return;
    }

    let temp = tempfile::tempdir().expect("create temporary signal-test directory");
    let home = temp.path().join("home");
    let local_app_data = temp.path().join("local-app-data");
    let state_home = temp.path().join("state-home");
    fs::create_dir_all(&home).expect("create temporary home");
    fs::create_dir_all(&local_app_data).expect("create temporary app-data root");
    fs::create_dir_all(&state_home).expect("create temporary state root");
    let ready_path = temp.path().join("ready");
    let result_path = temp.path().join("result");

    #[cfg(windows)]
    let _console = windows_signal::ensure_console();

    #[cfg(windows)]
    let _console = windows_signal::ensure_console();

    let mut child = make_child_command(&home, &local_app_data, &state_home)
        .env(CHILD_MODE, "signal")
        .env(READY_PATH, &ready_path)
        .env(RESULT_PATH, &result_path)
        .spawn()
        .expect("spawn signal-test child");
    wait_for_ready(&mut child, &ready_path);
    send_cancellation_signal(&child);
    wait_for_exit(&mut child);

    assert_eq!(
        fs::read_to_string(result_path).expect("controlled effect should report its outcome"),
        "cancelled"
    );
}

#[test]
fn abrupt_owner_loss_keeps_the_obligation_blocking_after_restart() {
    if let Some(mode) = std::env::var_os(CHILD_MODE).and_then(|mode| mode.into_string().ok()) {
        if mode == "owner-loss" {
            run_owner_loss_child();
        } else if mode == "restart" {
            run_restart_child();
        } else {
            panic!("unexpected child mode: {mode}");
        }
        return;
    }

    let temp = tempfile::tempdir().expect("create temporary owner-loss directory");
    let home = temp.path().join("home");
    let local_app_data = temp.path().join("local-app-data");
    let state_home = temp.path().join("state-home");
    fs::create_dir_all(&home).expect("create temporary home");
    fs::create_dir_all(&local_app_data).expect("create temporary app-data root");
    fs::create_dir_all(&state_home).expect("create temporary state root");
    let ready_path = temp.path().join("owner-ready");
    let result_path = temp.path().join("restart-result");

    let mut owner = make_child_command(&home, &local_app_data, &state_home)
        .env(CHILD_MODE, "owner-loss")
        .env(READY_PATH, &ready_path)
        .spawn()
        .expect("spawn Engine owner-loss child");
    wait_for_ready(&mut owner, &ready_path);
    owner.kill().expect("terminate Engine owner abruptly");
    let status = owner.wait().expect("reap abruptly terminated Engine owner");
    assert!(
        !status.success(),
        "owner loss must terminate the child process"
    );

    let status = make_child_command(&home, &local_app_data, &state_home)
        .env(CHILD_MODE, "restart")
        .env(RESULT_PATH, &result_path)
        .status()
        .expect("start a fresh Engine after owner loss");
    assert!(
        status.success(),
        "fresh Engine should report blocked admission"
    );
    assert_eq!(
        fs::read_to_string(result_path).expect("restart child should report its result"),
        "blocked"
    );
}

#[test]
fn a_fresh_engine_process_revalidates_a_receipt_after_ambiguous_sync_failure() {
    let temp = tempfile::tempdir().expect("create temporary Engine account");
    let home = temp.path().join("home");
    let local_app_data = temp.path().join("local-app-data");
    let state_home = temp.path().join("state-home");
    for path in [&home, &local_app_data, &state_home] {
        fs::create_dir(path).expect("create temporary Engine account directory");
    }

    for mode in ["write-ambiguous-receipt", "revalidate-receipt"] {
        let mut child = make_child_command(&home, &local_app_data, &state_home)
            .env(CHILD_MODE, mode)
            .spawn()
            .expect("spawn fresh Engine process");
        wait_for_exit(&mut child);
    }
}

fn run_ambiguous_receipt_child() {
    let mut engine = Engine::open().expect("open Engine before receipt sync failure");
    let obligation = OperationObligation::new("receipt-operation", "a".repeat(64), "b".repeat(64))
        .expect("create receipt-test obligation");
    engine
        .admit_operation(obligation)
        .expect("persist obligation before controlled work");
    engine.safety_state.fail_next_receipt_directory_sync();
    let error = engine
        .settle_operation(
            "receipt-operation",
            SettlementEvidence::NotDispatched {
                reason: "the operation stopped before dispatch".to_owned(),
            },
        )
        .expect_err("receipt directory synchronization should fail after write");
    assert!(error
        .to_string()
        .contains("injected directory synchronization failure"));
}

fn run_signal_test_child() {
    let mut engine = Engine::open().expect("open Engine and install CLI signal handling");
    engine
        .admit_operation(
            OperationObligation::new("signal-operation", "a".repeat(64), "b".repeat(64))
                .expect("create valid signal-test obligation"),
        )
        .expect("persist obligation before the controlled effect");
    let cancellation = engine.cancellation_token();
    fs::write(
        std::env::var_os(READY_PATH).expect("test parent provides ready path"),
        "ready",
    )
    .expect("publish signal-test readiness");

    let deadline = Instant::now() + Duration::from_secs(15);
    while !cancellation.is_requested() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        cancellation.is_requested(),
        "Engine should receive the OS signal"
    );
    engine
        .settle_operation(
            "signal-operation",
            SettlementEvidence::NotDispatched {
                reason: "the controlled effect stopped before dispatch".to_owned(),
            },
        )
        .expect("persist terminal evidence for the controlled effect");
    engine
        .ensure_admission_clear()
        .expect("settled controlled effect should leave admission clear");
    fs::write(
        std::env::var_os(RESULT_PATH).expect("test parent provides result path"),
        "cancelled",
    )
    .expect("controlled effect should report cancellation");
}

fn run_owner_loss_child() {
    let mut engine = Engine::open().expect("open Engine before simulated owner loss");
    let obligation =
        OperationObligation::new("owner-loss-operation", "e".repeat(64), "f".repeat(64))
            .expect("create valid test obligation");
    engine
        .admit_operation(obligation)
        .expect("persist the obligation before controlled work");
    fs::write(
        std::env::var_os(READY_PATH).expect("test parent provides ready path"),
        "ready",
    )
    .expect("publish owner-loss readiness");

    loop {
        thread::sleep(Duration::from_secs(1));
    }
}

fn run_restart_child() {
    let engine = Engine::open().expect("open fresh Engine after owner loss");
    assert!(
        engine.ensure_admission_clear().is_err(),
        "unresolved work must block admission after restart"
    );
    fs::write(
        std::env::var_os(RESULT_PATH).expect("test parent provides result path"),
        "blocked",
    )
    .expect("report restart admission result");
}

fn make_child_command(
    home: &std::path::Path,
    local_app_data: &std::path::Path,
    state_home: &std::path::Path,
) -> Command {
    let mut command = Command::new(std::env::current_exe().expect("locate test executable"));
    command
        .args([
            "--exact",
            "engine::cancellation_tests::os_signal_requests_engine_cancellation_and_stops_a_controlled_effect",
            "--nocapture",
        ])
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("APPDATA", home.join("roaming-app-data"))
        .env("LOCALAPPDATA", local_app_data)
        .env("XDG_DATA_HOME", home.join("data-home"))
        .env("XDG_STATE_HOME", state_home)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(windows_signal::CREATE_NEW_PROCESS_GROUP);
    }

    command
}

fn wait_for_ready(child: &mut Child, ready_path: &std::path::Path) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready_path.exists() {
        if let Some(status) = child.try_wait().expect("check signal-test child") {
            panic!("signal-test child exited before readiness: {status}");
        }
        assert!(
            Instant::now() < deadline,
            "signal-test child did not become ready"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_exit(child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = child.try_wait().expect("check signal-test child") {
            assert!(status.success(), "signal-test child failed: {status}");
            return;
        }
        if Instant::now() >= deadline {
            child.kill().expect("stop hung signal-test child");
            panic!("signal-test child did not exit after cancellation");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
fn send_cancellation_signal(child: &Child) {
    let result = unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(result, 0, "send SIGTERM to signal-test child");
}

#[cfg(windows)]
fn send_cancellation_signal(child: &Child) {
    windows_signal::send_ctrl_break(child.id());
}

#[cfg(windows)]
mod windows_signal {
    use std::io;

    pub const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CTRL_BREAK_EVENT: u32 = 1;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AllocConsole() -> i32;
        fn FreeConsole() -> i32;
        fn GetConsoleCP() -> u32;
        fn GenerateConsoleCtrlEvent(event: u32, process_group_id: u32) -> i32;
    }

    pub struct ConsoleGuard {
        allocated: bool,
    }

    impl Drop for ConsoleGuard {
        fn drop(&mut self) {
            if self.allocated {
                unsafe { FreeConsole() };
            }
        }
    }

    pub fn ensure_console() -> ConsoleGuard {
        let allocated = unsafe {
            if GetConsoleCP() == 0 {
                if AllocConsole() == 0 {
                    panic!(
                        "allocate a console for signal delivery: {}",
                        io::Error::last_os_error()
                    );
                }
                true
            } else {
                false
            }
        };
        ConsoleGuard { allocated }
    }

    pub fn send_ctrl_break(process_group_id: u32) {
        let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, process_group_id) };
        assert_eq!(sent, 1, "deliver CTRL_BREAK_EVENT to signal-test child");
    }
}
