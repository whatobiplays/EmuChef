use super::*;
use crate::owned_process::isolate_process_group;
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

fn signal(dir: &Path, key: &str) {
    fs::write(dir.join(key), b"ready").unwrap();
}
fn wait(dir: &Path, key: &str) {
    let start = Instant::now();
    while !dir.join(key).exists() {
        assert!(start.elapsed() < Duration::from_secs(20), "missing {key}");
        std::thread::sleep(Duration::from_millis(5));
    }
}
fn fixture(dir: &Path, role: &str) -> Command {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args([
        "--ignored",
        "--exact",
        "engine::direct_copy::tests::participant",
    ])
    .env("EMU_FIXTURE_DIR", dir)
    .env("EMU_FIXTURE_ROLE", role)
    .stdin(Stdio::null());
    c
}

#[test]
#[ignore = "launched by the native exclusion test"]
fn participant() {
    let d = PathBuf::from(std::env::var_os("EMU_FIXTURE_DIR").unwrap());
    let dir = d.as_path();
    match std::env::var("EMU_FIXTURE_ROLE").unwrap().as_str() {
        "cancel-owner" => {
            use crate::owned_process::{
                run_owned_process_cancelable, ProcessCleanup, ProcessFailureKind,
            };
            let root = ResolvedRoot::for_test(d.clone(), false);
            signal(dir, "locked");
            wait(dir, "spawn");
            let token = crate::engine::CancellationToken::new();
            let cancel = token.clone();
            let worker = std::thread::spawn(move || {
                run_owned_process_cancelable(
                    std::env::current_exe().unwrap().to_str().unwrap(),
                    &[
                        "--exact".into(),
                        "engine::direct_copy::tests::cancellable_client".into(),
                        "--ignored".into(),
                    ],
                    &token,
                )
            });
            wait(dir, "cancel");
            assert!(cancel.request());
            let Err(error) = worker.join().unwrap() else {
                panic!("client escaped cancellation")
            };
            assert_eq!(error.kind, ProcessFailureKind::Cancelled);
            assert_eq!(error.cleanup, ProcessCleanup::Confirmed);
            signal(dir, "reaped");
            wait(dir, "release");
            drop(root);
        }
        "owner" => {
            let root = ResolvedRoot::for_test(d.clone(), false);
            signal(dir, "locked");
            wait(dir, "spawn");
            let mut command = fixture(dir, "client");
            let group = isolate_process_group(&mut command).unwrap();
            let mut child = spawn_client(&root, command).unwrap();
            signal(dir, "spawned");
            wait(dir, "attach");
            if dir.join("normal-exit").exists() {
                signal(dir, "attached");
                let start = Instant::now();
                loop {
                    if let Some(status) = child.try_status().unwrap() {
                        assert!(status.success());
                        break;
                    }
                    assert!(start.elapsed() < Duration::from_secs(20));
                    std::thread::sleep(Duration::from_millis(5));
                }
            } else {
                let owned = group.attach_to(child);
                signal(dir, "attached");
                wait(dir, "cancel");
                assert!(owned.cleanup(Duration::from_secs(5)));
            }
            signal(dir, "reaped");
            if dir.join("replace-input").exists() {
                wait(dir, "release");
            }
            drop(root);
        }
        "client" => {
            if dir.join("replace-input").exists() {
                use std::os::{
                    fd::{AsFd, AsRawFd},
                    unix::fs::MetadataExt,
                };
                let identity = |file: File| {
                    let meta = file.metadata().unwrap();
                    (meta.dev(), meta.ino())
                };
                let input = || {
                    identity(File::from(
                        std::io::stdin().as_fd().try_clone_to_owned().unwrap(),
                    ))
                };
                assert_eq!(
                    input(),
                    identity(File::open(dir.join("mutation.lock")).unwrap())
                );
                let null = File::open("/dev/null").unwrap();
                // SAFETY: replace only this fixture process's inherited stdin.
                assert_eq!(
                    unsafe { libc::dup2(null.as_raw_fd(), libc::STDIN_FILENO) },
                    0
                );
                assert_eq!(input(), identity(null));
                signal(dir, "replaced");
            }
            // Simulate an independent service launch with its own standard streams.
            // A replacement must also be outside the client's termination group.
            use std::os::unix::process::CommandExt;
            let mut first = fixture(dir, "first").process_group(0).spawn().unwrap();
            assert!(first.wait().unwrap().success());
            let mut second = fixture(dir, "second").process_group(0).spawn().unwrap();
            signal(dir, "client-ready");
            wait(dir, "act");
            signal(dir, "acted");
            wait(dir, "finish");
            // The fixture outlives the client and exits on a separate barrier.
            assert!(second.try_wait().unwrap().is_none());
        }
        "first" => {
            signal(dir, "started");
            wait(dir, "restart");
        }
        "second" => {
            signal(dir, "restarted");
            wait(dir, "ping");
            signal(dir, "alive");
            wait(dir, "shutdown");
            signal(dir, "done");
        }
        _ => panic!("unknown role"),
    }
}

fn blocked(dir: &Path) {
    let lock = File::open(dir.join("mutation.lock")).unwrap();
    assert!(matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)));
}
#[test]
fn local_client_exclusion() {
    for mode in ["before-attach", "after-attach", "cancel"] {
        exercise(mode);
    }
}

#[test]
fn live_owner_after_stdin_replacement() {
    exercise("normal-exit");
}

#[test]
fn graceful_cancellation_after_stdin_replacement() {
    exercise("cancel-replaced");
}

fn exercise(mode: &str) {
    let temp = tempfile::tempdir().unwrap();
    let d = temp.path();
    let replace = matches!(mode, "normal-exit" | "cancel-replaced");
    if replace {
        signal(d, "replace-input");
    }
    if mode == "normal-exit" {
        signal(d, "normal-exit");
    }
    let mut owner = fixture(d, "owner").spawn().unwrap();
    wait(d, "locked");
    blocked(d);
    signal(d, "spawn");
    wait(d, "spawned");
    blocked(d);
    if mode != "before-attach" {
        signal(d, "attach");
        wait(d, "attached");
    }
    wait(d, "started");
    signal(d, "restart");
    wait(d, "restarted");
    wait(d, "client-ready");
    if replace {
        wait(d, "replaced");
        blocked(d);
        signal(d, "act");
        wait(d, "acted");
        blocked(d);
        signal(
            d,
            if mode == "normal-exit" {
                "finish"
            } else {
                "cancel"
            },
        );
        wait(d, "reaped");
        blocked(d);
        signal(d, "release");
        assert!(owner.wait().unwrap().success());
    } else if mode == "cancel" {
        signal(d, "cancel");
        assert!(owner.wait().unwrap().success());
        wait(d, "reaped");
    } else {
        owner.kill().unwrap();
        assert!(!owner.wait().unwrap().success());
        blocked(d);
        signal(d, "act");
        wait(d, "acted");
        blocked(d);
        signal(d, "finish");
    }
    let file = File::open(d.join("mutation.lock")).unwrap();
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(fs::TryLockError::WouldBlock) if start.elapsed() < Duration::from_secs(5) => {
                std::thread::sleep(Duration::from_millis(5))
            }
            err => panic!("lease not released: {err:?}"),
        }
    }
    signal(d, "ping");
    wait(d, "alive");
    signal(d, "shutdown");
    wait(d, "done");
    println!("{mode}: exclusion, release and independent restart verified");
}

#[test]
#[ignore = "launched through the cancellable runner"]
fn cancellable_client() {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    let d = PathBuf::from(std::env::var_os("EMU_FIXTURE_DIR").unwrap());
    let input = File::open(d.join("input")).unwrap();
    // SAFETY: this isolated helper replaces its own null stdin.
    assert_eq!(
        unsafe { libc::dup2(input.as_raw_fd(), libc::STDIN_FILENO) },
        0
    );
    let mut bytes = [0; 5];
    std::io::stdin().read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, b"ready");
    signal(&d, "replaced");
    wait(&d, "act");
    signal(&d, "acted");
    wait(&d, "never-finish");
}

#[test]
fn cancellation_request_after_stdin_replacement() {
    let temp = tempfile::tempdir().unwrap();
    let d = temp.path();
    signal(d, "input");
    let mut owner = fixture(d, "cancel-owner").spawn().unwrap();
    wait(d, "locked");
    blocked(d);
    signal(d, "spawn");
    wait(d, "replaced");
    blocked(d);
    signal(d, "act");
    wait(d, "acted");
    blocked(d);
    signal(d, "cancel");
    wait(d, "reaped");
    blocked(d);
    signal(d, "release");
    assert!(owner.wait().unwrap().success());
    File::open(d.join("mutation.lock"))
        .unwrap()
        .try_lock()
        .unwrap();
}
