use super::reviewed::{ControlledRun, Effect, ExecutionResult};
use super::test_support::{
    controlled_effect, fixture_directory, make_child_command, result_path, wait_for_exit,
    CHILD_MODE, READY_PATH, RESULT_PATH,
};
use crate::engine::Engine;
use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn os_signal_requests_engine_cancellation_and_stops_a_controlled_effect() {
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
        "cancelled; local tree exited; obligation unresolved"
    );
}

#[test]
fn abrupt_owner_loss_keeps_the_obligation_blocking_after_restart() {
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
        .env(RESULT_PATH, &result_path)
        .spawn()
        .expect("spawn Engine owner-loss child");
    wait_for_ready(&mut owner, &ready_path);
    owner.kill().expect("terminate Engine owner abruptly");
    let status = owner.wait().expect("reap abruptly terminated Engine owner");
    assert!(
        !status.success(),
        "owner loss must terminate the child process"
    );

    // On Unix the orphaned fixture is allowed to exit via its normal test protocol.
    // A Job Object closes the entire fixture tree on Windows.
    fs::write(ready_path.with_extension("release"), b"release").unwrap();
    #[cfg(unix)]
    {
        let done = ready_path.with_extension("done");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            done.exists(),
            "orphaned Unix fixture did not reap its descendant"
        );
    }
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

pub(super) fn run_signal_test_child() {
    let result = run_owned_effect("signal-operation");
    assert_eq!(result, ExecutionResult::Unresolved);
    let raw = fs::read_to_string(fixture_directory().join("process-observation")).unwrap();
    assert!(raw.contains("kind: Cancelled"), "{raw}");
    assert!(raw.contains("cleanup: Confirmed"), "{raw}");
    let engine = Engine::open().unwrap();
    assert!(engine
        .ensure_admission_clear()
        .unwrap_err()
        .to_string()
        .contains("signal-operation"));
    fs::write(
        result_path(),
        "cancelled; local tree exited; obligation unresolved",
    )
    .unwrap();
}

pub(super) fn run_owner_loss_child() {
    assert_eq!(
        run_owned_effect("owner-loss-operation"),
        ExecutionResult::Unresolved
    );
}

fn run_owned_effect(id: &str) -> ExecutionResult {
    let directory = fixture_directory();
    let mut engine = Engine::open().expect("open Engine for owned process");
    let mut effect = controlled_effect(
        &directory,
        id,
        ControlledRun::OwnedProcess {
            program: std::env::current_exe()
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned(),
            args: helper_args("owned_fixture_leader"),
        },
    );
    let Effect::Controlled(ref mut fixture) = effect else {
        unreachable!("cancellation fixture uses a controlled effect")
    };
    fixture.output = directory.join("process-observation");
    let review = engine.review_effect(effect).unwrap();
    let mut consent = engine.consent_to(review).unwrap();
    engine.admit_reviewed(&mut consent).unwrap().outcome()
}

#[test]
#[ignore = "launched by the Engine cancellation regression"]
fn owned_fixture_leader() {
    let ready = PathBuf::from(std::env::var_os(READY_PATH).unwrap());
    let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    #[cfg(unix)]
    {
        let cancelled = cancelled.clone();
        ctrlc::set_handler(move || cancelled.store(true, std::sync::atomic::Ordering::Release))
            .unwrap();
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(helper_args("owned_fixture_descendant"))
        .spawn()
        .unwrap();
    let descendant_ready = ready.with_extension("descendant");
    let deadline = Instant::now() + Duration::from_secs(12);
    while !descendant_ready.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(descendant_ready.exists(), "owned descendant did not start");
    fs::write(&ready, format!("{}", child.id())).unwrap();
    while !cancelled.load(std::sync::atomic::Ordering::Acquire)
        && !ready.with_extension("release").exists()
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(5));
    }
    if child.try_wait().unwrap().is_none() {
        let _ = child.kill();
        child.wait().unwrap();
    }
    fs::write(ready.with_extension("done"), b"descendant reaped").unwrap();
}

#[test]
#[ignore = "launched by the owned process fixture"]
fn owned_fixture_descendant() {
    let path = PathBuf::from(std::env::var_os(READY_PATH).unwrap());
    fs::write(path.with_extension("descendant"), b"ready").unwrap();
    thread::sleep(Duration::from_secs(12));
}

fn helper_args(name: &str) -> Vec<String> {
    vec![
        "--exact".into(),
        format!("engine::cancellation_tests::{name}"),
        "--ignored".into(),
        "--nocapture".into(),
    ]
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
