//! Test support for deterministic deadline qualification through the owned ADB runner.
//! The FIFO readiness record and liveness sample are tied to the same owned child.

use super::*;

#[cfg(unix)]
fn create_controlled_adb_fifo_fixture() -> ControlledAdbFifoFixture {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let directory = tempfile::tempdir().expect("fake ADB directory should be created");
    let executable = directory.path().join("controlled-mutating-adb");
    let readiness_fifo = directory.path().join("readiness.fifo");
    let control_fifo = directory.path().join("control.fifo");
    for path in [&readiness_fifo, &control_fifo] {
        let path = CString::new(path.as_os_str().as_bytes())
            .expect("FIFO paths should not contain NUL bytes");
        let result = unsafe { libc::mkfifo(path.as_ptr(), 0o600) };
        assert_eq!(result, 0, "FIFO fixture should be created");
    }

    let quoted_readiness = shell_quote(readiness_fifo.to_string_lossy().as_ref());
    let quoted_control = shell_quote(control_fifo.to_string_lossy().as_ref());
    std::fs::write(
        &executable,
        format!(
            "#!/bin/sh\nprintf 'READY/1/%s\\n' \"$$\" > {quoted_readiness}\n\
             IFS= read -r exit_code < {quoted_control}\n\
             case \"$exit_code\" in 37) exit 37 ;; *) exit 39 ;; esac\n"
        ),
    )
    .expect("fake ADB script should be written");
    let mut permissions = std::fs::metadata(&executable)
        .expect("fake ADB script metadata should be readable")
        .permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&executable, permissions)
        .expect("fake ADB script should be executable");

    let readiness = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&readiness_fifo)
        .expect("readiness FIFO should be ready before the child starts");
    let control = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&control_fifo)
        .expect("control FIFO should remain open without polling");

    ControlledAdbFifoFixture {
        _directory: directory,
        executable,
        readiness,
        control,
    }
}

#[cfg(unix)]
struct ControlledAdbFifoFixture {
    _directory: tempfile::TempDir,
    executable: std::path::PathBuf,
    readiness: File,
    control: File,
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum ControlledAdbOutcome {
    Timeout,
    CommandFailed,
}

#[cfg(unix)]
struct ControlledAdbSupervisor {
    readiness: File,
    control: File,
    observer: OwnedProcessObservationHandle,
    consumed: std::sync::mpsc::Receiver<()>,
    sender: Option<crate::owned_process::TestProcessDeadlineSignalSender>,
    watchdog: crate::owned_process::TestProcessDeadlineWatchdog,
    settled: std::sync::mpsc::Receiver<bool>,
    outcome: ControlledAdbOutcome,
    timeout: std::time::Duration,
}

#[cfg(unix)]
struct ControlledAdbEvidence {
    operation_id: crate::owned_process::OwnedProcessOperationId,
    child_pid: u32,
    alive_after_sender_close: Option<bool>,
}

#[cfg(unix)]
/// Keeps the fixture fail-safe active until the owned runner confirms settlement.
struct ControlledAdbCleanup {
    watchdog: crate::owned_process::TestProcessDeadlineWatchdog,
    control: File,
    armed: bool,
}

#[cfg(unix)]
impl ControlledAdbCleanup {
    /// Release the command without disarming the failure cleanup.
    fn release(&mut self, frame: &[u8]) -> std::io::Result<()> {
        use std::io::Write;

        self.control.write_all(frame)
    }

    fn finish_after_runner_settlement(&mut self) {
        self.armed = false;
    }
}

#[cfg(unix)]
impl Drop for ControlledAdbCleanup {
    fn drop(&mut self) {
        use std::io::Write;

        if self.armed {
            let _ = self.watchdog.signal();
            let _ = self.control.write_all(b"39\n");
        }
    }
}

#[cfg(unix)]
fn wait_for_controlled_adb_readiness(
    readiness: &mut File,
    timeout: std::time::Duration,
) -> Result<Vec<u8>, String> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::time::Instant;

    const MAX_RECORD_BYTES: usize = 128;
    let deadline = Instant::now() + timeout;
    let mut record = Vec::new();
    let mut buffer = [0_u8; MAX_RECORD_BYTES];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(if record.is_empty() {
                "fixture did not publish a readiness record before the watchdog".to_string()
            } else {
                format!("fixture readiness record was partial at the watchdog: {record:?}")
            });
        }
        let mut descriptor = libc::pollfd {
            fd: readiness.as_raw_fd(),
            events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
            revents: 0,
        };
        let timeout_ms = remaining.as_millis().clamp(1, 25) as libc::c_int;
        let ready = unsafe { libc::poll(&mut descriptor, 1, timeout_ms) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("readiness FIFO poll failed: {error}"));
        }
        if ready == 0 {
            continue;
        }
        match readiness.read(&mut buffer) {
            Ok(0) if record.is_empty() => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Ok(0) => return Err("fixture closed the readiness FIFO with a partial record".into()),
            Ok(count) => {
                record.extend_from_slice(&buffer[..count]);
                if record.len() > MAX_RECORD_BYTES {
                    return Err("fixture readiness record exceeded its bound".into());
                }
                if record.contains(&b'\n') {
                    if record.last() != Some(&b'\n') || record[..record.len() - 1].contains(&b'\n')
                    {
                        return Err("fixture readiness FIFO contained extra record data".into());
                    }
                    return Ok(record);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(format!("readiness FIFO read failed: {error}")),
        }
    }
}

#[cfg(unix)]
fn validate_controlled_adb_readiness_record(record: &[u8], child_pid: u32) -> Result<(), String> {
    let expected = format!("READY/1/{child_pid}\n");
    if record == expected.as_bytes() {
        Ok(())
    } else {
        Err("readiness record was malformed or named a different child".into())
    }
}

#[cfg(unix)]
fn controlled_adb_test_pipe() -> (File, File) {
    use std::os::fd::FromRawFd;

    let mut descriptors = [-1; 2];
    let result = unsafe { libc::pipe(descriptors.as_mut_ptr()) };
    assert_eq!(result, 0, "readiness test pipe should be created");
    unsafe {
        (
            File::from_raw_fd(descriptors[0]),
            File::from_raw_fd(descriptors[1]),
        )
    }
}

#[cfg(unix)]
#[test]
fn controlled_adb_readiness_rejects_partial_records_and_premature_eof() {
    use std::io::Write;
    use std::time::Duration;

    let (mut readiness, mut writer) = controlled_adb_test_pipe();
    writer
        .write_all(b"READY/1/42")
        .expect("partial readiness record should be written");
    drop(writer);
    let error = wait_for_controlled_adb_readiness(&mut readiness, Duration::from_millis(100))
        .expect_err("EOF after a partial record must fail the handshake");
    assert!(error.contains("partial record"));

    let (mut readiness, writer) = controlled_adb_test_pipe();
    drop(writer);
    let error = wait_for_controlled_adb_readiness(&mut readiness, Duration::from_millis(20))
        .expect_err("EOF before readiness must not qualify a timeout");
    assert!(error.contains("did not publish a readiness record"));
}

#[cfg(unix)]
#[test]
fn controlled_adb_readiness_rejects_malformed_records_and_pid_mismatch() {
    assert!(validate_controlled_adb_readiness_record(b"READY/2/42\n", 42).is_err());
    assert!(validate_controlled_adb_readiness_record(b"READY/1/43\n", 42).is_err());
    assert!(validate_controlled_adb_readiness_record(b"READY/1/42\n", 42).is_ok());
}

#[cfg(unix)]
fn wait_for_controlled_adb_liveness(
    observer: &OwnedProcessObservationHandle,
    operation_id: crate::owned_process::OwnedProcessOperationId,
    after_event: usize,
    timeout: std::time::Duration,
) -> Result<(Option<bool>, bool), String> {
    use std::time::Instant;

    let started = Instant::now();
    loop {
        for event in observer.events().into_iter().skip(after_event) {
            if let crate::owned_process::OwnedProcessLifecycleEvent::LivenessSampled {
                operation_id: observed,
                alive,
                terminal_reported,
                ..
            } = event
            {
                if observed == operation_id {
                    return Ok((alive, terminal_reported));
                }
            }
        }
        if started.elapsed() >= timeout {
            return Err("owned-child liveness sample timed out".to_string());
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[cfg(unix)]
fn supervise_controlled_adb_fixture(
    supervisor: ControlledAdbSupervisor,
) -> Result<ControlledAdbEvidence, String> {
    use std::time::{Duration, Instant};

    let ControlledAdbSupervisor {
        mut readiness,
        control,
        observer,
        consumed,
        mut sender,
        watchdog,
        settled,
        outcome,
        timeout,
    } = supervisor;
    let started = Instant::now();
    let mut cleanup = ControlledAdbCleanup {
        watchdog,
        control,
        armed: true,
    };
    let result = (|| {
        let remaining = || timeout.saturating_sub(started.elapsed());
        consumed
            .recv_timeout(remaining())
            .map_err(|error| format!("matching deadline arm was not consumed: {error}"))?;
        let (operation_id, child_pid) = observer
            .wait_for_spawned_pid(remaining())
            .map_err(|error| format!("owned child spawn was not acknowledged: {error}"))?;
        let mutation_id = observer
            .wait_for_mutation(ProcessOperation::ShellMutation, remaining())
            .map_err(|error| format!("mutating ADB operation did not start: {error}"))?;
        if mutation_id != operation_id {
            return Err("spawn and mutation events did not share one operation ID".into());
        }

        let record = wait_for_controlled_adb_readiness(&mut readiness, remaining())?;
        validate_controlled_adb_readiness_record(&record, child_pid)?;
        let event_count = observer.events().len();
        observer
            .request_liveness_sample(operation_id)
            .map_err(|error| format!("owned-child liveness request failed: {error}"))?;
        let (live, terminal) =
            wait_for_controlled_adb_liveness(&observer, operation_id, event_count, remaining())
                .map_err(|error| format!("owned-child liveness sample failed: {error}"))?;
        if live != Some(true) || terminal {
            return Err("fixture was not confirmed alive under its owned operation".into());
        }

        let mut evidence = ControlledAdbEvidence {
            operation_id,
            child_pid,
            alive_after_sender_close: None,
        };
        match outcome {
            ControlledAdbOutcome::Timeout => {
                let sender = sender
                    .take()
                    .ok_or_else(|| "controlled timeout sender was already closed".to_string())?;
                if !sender.signal() {
                    return Err("controlled deadline signal could not be delivered".into());
                }
                drop(sender);
            }
            ControlledAdbOutcome::CommandFailed => {
                drop(sender.take());
                std::thread::sleep(Duration::from_millis(50));
                let event_count = observer.events().len();
                observer
                    .request_liveness_sample(operation_id)
                    .map_err(|error| format!("post-closure liveness request failed: {error}"))?;
                let (after_close, terminal) = wait_for_controlled_adb_liveness(
                    &observer,
                    operation_id,
                    event_count,
                    remaining(),
                )
                .map_err(|error| format!("post-closure liveness sample failed: {error}"))?;
                evidence.alive_after_sender_close = after_close;
                if after_close != Some(true) || terminal {
                    return Err(
                        "sender closure terminated the fixture before command failure".into(),
                    );
                }
                cleanup
                    .release(b"37\n")
                    .map_err(|error| format!("fixture command-failure release failed: {error}"))?;
            }
        }
        Ok(evidence)
    })();
    match result {
        Ok(evidence) => match settled.recv_timeout(timeout.saturating_sub(started.elapsed())) {
            Ok(true) => {
                cleanup.finish_after_runner_settlement();
                Ok(evidence)
            }
            Ok(false) => Err("owned ADB runner returned without confirmed settlement".into()),
            Err(error) => Err(format!(
                "owned ADB runner did not settle before the watchdog: {error}"
            )),
        },
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn assert_controlled_adb_child_settled(
    observer: &OwnedProcessObservationHandle,
    evidence: &ControlledAdbEvidence,
) {
    observer
        .request_liveness_sample(evidence.operation_id)
        .expect("terminal operation should accept an exact liveness sample");
    let events = observer.events();
    let terminal_index = events
        .iter()
        .rposition(|event| {
            matches!(
                event,
                crate::owned_process::OwnedProcessLifecycleEvent::Terminal {
                    operation_id,
                    ..
                } if *operation_id == evidence.operation_id
            )
        })
        .expect("the owned operation should publish its terminal event");
    assert!(events[terminal_index + 1..].iter().any(|event| {
        matches!(
            event,
            crate::owned_process::OwnedProcessLifecycleEvent::LivenessSampled {
                operation_id,
                alive: Some(false),
                terminal_reported: true,
                ..
            } if *operation_id == evidence.operation_id
        )
    }));

    let child = evidence.child_pid as libc::pid_t;
    let child_status = unsafe { libc::kill(child, 0) };
    assert_eq!(
        child_status, -1,
        "the owned child PID should be absent after bounded reaping"
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH),
        "the child PID check should report no such process"
    );
    let group_status = unsafe { libc::kill(-child, 0) };
    assert_eq!(group_status, -1, "the owned process group should be empty");
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH),
        "the process-group check should report no such group"
    );
}

#[cfg(unix)]
#[test]
fn controlled_adb_supervisor_rejects_missing_child_startup_ack() {
    let fixture = create_controlled_adb_fifo_fixture();
    let (guard, sender, watchdog, _unused_consumed) =
        crate::owned_process::arm_test_process_deadline_signal(ProcessOperation::ShellMutation);
    let (consumed_sender, consumed) = std::sync::mpsc::sync_channel(1);
    consumed_sender
        .send(())
        .expect("simulated matching deadline arm should be consumed");
    let (_settled_sender, settled) = std::sync::mpsc::sync_channel(1);

    let result = supervise_controlled_adb_fixture(ControlledAdbSupervisor {
        readiness: fixture.readiness,
        control: fixture.control,
        observer: OwnedProcessObservationHandle::default(),
        consumed,
        sender: Some(sender),
        watchdog,
        settled,
        outcome: ControlledAdbOutcome::Timeout,
        timeout: std::time::Duration::from_millis(20),
    });
    drop(guard);

    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("missing child startup acknowledgement must fail closed"),
    };
    assert!(error.contains("owned child spawn was not acknowledged"));
}

#[cfg(unix)]
#[test]
fn mutating_adb_timeout_is_reported_after_child_reaping() {
    use std::time::Duration;

    const WATCHDOG: Duration = Duration::from_secs(5);
    let fixture = create_controlled_adb_fifo_fixture();
    let mut control_hold = fixture
        .control
        .try_clone()
        .expect("control FIFO hold should be clonable");
    let observer = OwnedProcessObservationHandle::default();
    let executor = ProcessAdbCommandExecutor::with_process_observer(observer.clone());
    let mut runner = AdbCommandRunner::with_executor(
        fixture.executable.to_string_lossy().into_owned(),
        Some("reviewed-emulator".to_string()),
        executor,
    );
    let (guard, sender, watchdog, consumed) =
        crate::owned_process::arm_test_process_deadline_signal(ProcessOperation::ShellMutation);
    let rescue_watchdog = watchdog.clone();
    let supervisor_observer = observer.clone();
    let (settled_sender, settled) = std::sync::mpsc::sync_channel(1);
    let (supervision_sender, supervision_receiver) = std::sync::mpsc::sync_channel(1);
    let supervisor = std::thread::spawn(move || {
        let result = supervise_controlled_adb_fixture(ControlledAdbSupervisor {
            readiness: fixture.readiness,
            control: fixture.control,
            observer: supervisor_observer,
            consumed,
            sender: Some(sender),
            watchdog,
            settled,
            outcome: ControlledAdbOutcome::Timeout,
            timeout: WATCHDOG,
        });
        let _ = supervision_sender.send(result);
    });

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        runner.run(
            vec!["shell".to_string(), "mutate".to_string()],
            true,
            ProcessOperation::ShellMutation,
        )
    }));
    let runner_settled = matches!(
        &result,
        Ok(Err(AdbCommandError::TimedOut {
            cleanup: ProcessCleanup::Confirmed
        }))
    );
    let _ = settled_sender.send(runner_settled);
    if !runner_settled {
        let _ = rescue_watchdog.signal();
        use std::io::Write;
        let _ = control_hold.write_all(b"39\n");
    }
    let supervision = match supervision_receiver.recv_timeout(WATCHDOG + Duration::from_secs(1)) {
        Ok(supervision) => {
            supervisor
                .join()
                .expect("fixture supervisor should exit after reporting settlement");
            supervision
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            supervisor
                .join()
                .expect("fixture supervisor should not panic");
            panic!("fixture supervisor exited without reporting settlement");
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            let _ = rescue_watchdog.signal();
            use std::io::Write;
            let _ = control_hold.write_all(b"39\n");
            match supervision_receiver.recv_timeout(Duration::from_secs(1)) {
                Ok(supervision) => {
                    supervisor
                        .join()
                        .expect("fixture supervisor should exit after rescue");
                    supervision
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    supervisor
                        .join()
                        .expect("fixture supervisor should not panic after rescue");
                    panic!("fixture supervisor exited without reporting after rescue");
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    std::process::abort();
                }
            }
        }
    };
    drop(control_hold);
    drop(guard);
    let result = match result {
        Ok(result) => result,
        Err(payload) => std::panic::resume_unwind(payload),
    };
    let evidence = supervision.expect("only a valid live-child handshake can qualify timeout");
    assert!(matches!(
        result,
        Err(AdbCommandError::TimedOut {
            cleanup: ProcessCleanup::Confirmed
        })
    ));
    assert_controlled_adb_child_settled(&observer, &evidence);
}

#[cfg(unix)]
#[test]
fn dropped_deadline_sender_keeps_adb_command_failure_distinct_from_timeout() {
    use std::time::Duration;

    const WATCHDOG: Duration = Duration::from_secs(5);
    let fixture = create_controlled_adb_fifo_fixture();
    let mut control_hold = fixture
        .control
        .try_clone()
        .expect("control FIFO hold should be clonable");
    let observer = OwnedProcessObservationHandle::default();
    let executor = ProcessAdbCommandExecutor::with_process_observer(observer.clone());
    let mut runner = AdbCommandRunner::with_executor(
        fixture.executable.to_string_lossy().into_owned(),
        Some("reviewed-emulator".to_string()),
        executor,
    );
    let (guard, sender, watchdog, consumed) =
        crate::owned_process::arm_test_process_deadline_signal(ProcessOperation::ShellMutation);
    let rescue_watchdog = watchdog.clone();
    let supervisor_observer = observer.clone();
    let (settled_sender, settled) = std::sync::mpsc::sync_channel(1);
    let (supervision_sender, supervision_receiver) = std::sync::mpsc::sync_channel(1);
    let supervisor = std::thread::spawn(move || {
        let result = supervise_controlled_adb_fixture(ControlledAdbSupervisor {
            readiness: fixture.readiness,
            control: fixture.control,
            observer: supervisor_observer,
            consumed,
            sender: Some(sender),
            watchdog,
            settled,
            outcome: ControlledAdbOutcome::CommandFailed,
            timeout: WATCHDOG,
        });
        let _ = supervision_sender.send(result);
    });

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        runner.run(
            vec!["shell".to_string(), "mutate".to_string()],
            true,
            ProcessOperation::ShellMutation,
        )
    }));
    let runner_settled = matches!(
        &result,
        Ok(Err(AdbCommandError::CommandFailed { returncode: 37, .. }))
    );
    let _ = settled_sender.send(runner_settled);
    if !runner_settled {
        let _ = rescue_watchdog.signal();
        use std::io::Write;
        let _ = control_hold.write_all(b"39\n");
    }
    let supervision = match supervision_receiver.recv_timeout(WATCHDOG + Duration::from_secs(1)) {
        Ok(supervision) => {
            supervisor
                .join()
                .expect("fixture supervisor should exit after reporting settlement");
            supervision
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            supervisor
                .join()
                .expect("fixture supervisor should not panic");
            panic!("fixture supervisor exited without reporting settlement");
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            let _ = rescue_watchdog.signal();
            use std::io::Write;
            let _ = control_hold.write_all(b"39\n");
            match supervision_receiver.recv_timeout(Duration::from_secs(1)) {
                Ok(supervision) => {
                    supervisor
                        .join()
                        .expect("fixture supervisor should exit after rescue");
                    supervision
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    supervisor
                        .join()
                        .expect("fixture supervisor should not panic after rescue");
                    panic!("fixture supervisor exited without reporting after rescue");
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    std::process::abort();
                }
            }
        }
    };
    drop(control_hold);
    drop(guard);
    let result = match result {
        Ok(result) => result,
        Err(payload) => std::panic::resume_unwind(payload),
    };
    let evidence = supervision.expect("the negative-control handshake should be valid");
    assert_eq!(evidence.alive_after_sender_close, Some(true));
    assert!(matches!(
        result,
        Err(AdbCommandError::CommandFailed { returncode: 37, .. })
    ));
    assert_controlled_adb_child_settled(&observer, &evidence);
}
