//! Exercise the account lock and the native job runner without a device.
use super::{root::ResolvedRoot, CancellationToken};
use crate::owned_process::{
    run_owned_process_cancelable, ProcessCleanup, ProcessFailureKind, CLEANUP_TIMEOUT,
};
use std::{
    fs::{self, File},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
};

fn mark(d: &Path, key: &str) {
    fs::write(d.join(key), b"ready").unwrap();
}
fn wait(d: &Path, key: &str) {
    let start = Instant::now();
    while !d.join(key).exists() {
        assert!(start.elapsed() < Duration::from_secs(15), "missing {key}");
        thread::sleep(Duration::from_millis(5));
    }
}
fn args(role: &str) -> Vec<String> {
    vec![
        "--ignored".into(),
        "--exact".into(),
        format!("engine::direct_copy_windows_tests::{role}"),
    ]
}
fn helper(role: &str, d: &Path) -> Command {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args(args(role))
        .env("EMU_FIXTURE_DIR", d)
        .stdin(Stdio::null());
    c
}
fn directory() -> PathBuf {
    std::env::var_os("EMU_FIXTURE_DIR").unwrap().into()
}

#[test]
#[ignore]
fn owner() {
    let d = directory();
    let root = ResolvedRoot::for_test(d.clone(), false);
    mark(&d, "locked");
    wait(&d, "spawn");
    let token = CancellationToken::new();
    let cancel = token.clone();
    let worker = thread::spawn(move || {
        run_owned_process_cancelable(
            std::env::current_exe().unwrap().to_str().unwrap(),
            &args("client"),
            &token,
        )
    });
    if d.join("cancel-mode").exists() {
        wait(&d, "cancel");
        assert!(cancel.request());
        let Err(error) = worker.join().unwrap() else {
            panic!("expected cancellation")
        };
        assert_eq!(error.kind, ProcessFailureKind::Cancelled);
        assert_eq!(error.cleanup, ProcessCleanup::Confirmed);
    } else {
        assert_eq!(worker.join().unwrap().unwrap().status_code, Some(0));
    }
    mark(&d, "completed");
    wait(&d, "release");
    drop(root);
}

#[test]
#[ignore]
fn client() {
    let d = directory();
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> RawHandle;
        fn SetStdHandle(which: u32, handle: RawHandle) -> i32;
    }
    const INPUT: u32 = -10i32 as u32;
    let replacement = File::open(d.join("input")).unwrap();
    // SAFETY: this isolated helper owns the inherited NUL handle. No other
    // thread reads stdin. Keep its replacement open until the helper exits.
    unsafe {
        let old = GetStdHandle(INPUT);
        assert!(!old.is_null() && old as isize != -1);
        assert_ne!(old, replacement.as_raw_handle());
        assert_ne!(SetStdHandle(INPUT, replacement.as_raw_handle()), 0);
        assert_eq!(GetStdHandle(INPUT), replacement.as_raw_handle());
        drop(OwnedHandle::from_raw_handle(old));
    }
    fs::write(d.join("pid"), std::process::id().to_string()).unwrap();
    let mut child = helper("descendant", &d).spawn().unwrap();
    fs::write(d.join("child"), child.id().to_string()).unwrap();
    mark(&d, "replaced");
    wait(&d, "act");
    mark(&d, "acted");
    wait(&d, "finish");
    assert!(child.wait().unwrap().success());
}
#[test]
#[ignore]
fn descendant() {
    let d = directory();
    mark(&d, "running");
    wait(&d, "finish");
}
#[test]
#[ignore]
fn server() {
    let d = directory();
    mark(&d, "ready");
    wait(&d, "ping");
    mark(&d, "alive");
    wait(&d, "stop");
}

fn exercise(cancel: bool) {
    let temp = tempfile::tempdir().unwrap();
    let d = temp.path();
    mark(d, "input");
    if cancel {
        mark(d, "cancel-mode");
    }
    // A sibling started before the client job cannot inherit that job.
    let mut service = helper("server", d).spawn().unwrap();
    wait(d, "ready");
    let mut owner = helper("owner", d).spawn().unwrap();
    wait(d, "locked");
    let lock = File::open(d.join("mutation.lock")).unwrap();
    let blocked = || assert!(matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)));
    blocked();
    mark(d, "spawn");
    wait(d, "replaced");
    wait(d, "running");
    blocked();
    let processes = ["pid", "child"].map(|key| {
        let pid = fs::read_to_string(d.join(key)).unwrap().parse().unwrap();
        // SAFETY: open a wait-only handle while the process is at its barrier.
        unsafe {
            let raw = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            assert!(!raw.is_null());
            let handle = OwnedHandle::from_raw_handle(raw);
            assert_eq!(WaitForSingleObject(handle.as_raw_handle(), 0), 258);
            handle
        }
    });
    mark(d, "act");
    wait(d, "acted");
    blocked();
    mark(d, if cancel { "cancel" } else { "finish" });
    wait(d, "completed");
    // Job termination is asynchronous; observe each original process handle under the
    // supervisor's existing cleanup bound before releasing the fixture barriers.
    let cleanup_deadline = Instant::now() + CLEANUP_TIMEOUT;
    for (name, process) in ["client", "descendant"].into_iter().zip(processes) {
        // SAFETY: the retained handle identifies the original process until it is closed.
        let start = Instant::now();
        let remaining = cleanup_deadline.saturating_duration_since(start);
        let timeout_ms = remaining.as_millis().min(u128::from(u32::MAX)) as u32;
        let outcome = unsafe { WaitForSingleObject(process.as_raw_handle(), timeout_ms) };
        assert_eq!(
            outcome,
            0,
            "{name} process wait returned {outcome} after {:?} (cleanup bound {CLEANUP_TIMEOUT:?})",
            start.elapsed()
        );
    }
    blocked();
    mark(d, "release");
    assert!(owner.wait().unwrap().success());
    // Windows can finish releasing a closed file lock after process exit.
    let start = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(fs::TryLockError::WouldBlock) if start.elapsed() < Duration::from_secs(5) => {
                thread::sleep(Duration::from_millis(5))
            }
            Err(error) => panic!("account lock still unavailable: {error:?}"),
        }
    }
    mark(d, "ping");
    wait(d, "alive");
    mark(d, "stop");
    assert!(service.wait().unwrap().success());
}

#[test]
fn live_owner_after_stdin_replacement() {
    exercise(false);
}
#[test]
fn graceful_cancellation_after_stdin_replacement() {
    exercise(true);
}
