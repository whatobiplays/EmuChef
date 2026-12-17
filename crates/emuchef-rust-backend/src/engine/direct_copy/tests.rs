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
        "owner" => {
            let root = ResolvedRoot::for_test(d.clone(), false);
            signal(dir, "locked");
            wait(dir, "spawn");
            let mut command = fixture(dir, "client");
            let group = isolate_process_group(&mut command).unwrap();
            let child = spawn_client(&root, command).unwrap();
            signal(dir, "spawned");
            wait(dir, "attach");
            let owned = group.attach_to(child);
            signal(dir, "attached");
            wait(dir, "cancel");
            assert!(owned.cleanup(Duration::from_secs(5)));
            signal(dir, "reaped");
        }
        "client" => {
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
        let temp = tempfile::tempdir().unwrap();
        let d = temp.path();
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
        if mode == "cancel" {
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
}
