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
            "#!/bin/sh\nif [ \"$#\" -eq 5 ] && [ \"$1\" = '-s' ] && [ \"$2\" = 'reviewed-emulator' ] && [ \"$3\" = 'install' ] && [ \"$4\" = '-r' ] && [ \"$5\" = 'fixture.apk' ]; then :; else exit 39; fi\n\
             printf 'READY/1/%s\\n' \"$$\" > {quoted_readiness}\n\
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
    WatchdogCancellation,
}

#[cfg(unix)]
struct ControlledAdbSupervisor {
    readiness: File,
    control: File,
    observer: OwnedProcessObservationHandle,
    operation: ProcessOperation,
    consumed: std::sync::mpsc::Receiver<()>,
    pending_poll: std::sync::mpsc::Receiver<()>,
    sender: Option<crate::owned_process::TestProcessDeadlineSignalSender>,
    watchdog: Option<crate::owned_process::TestProcessDeadlineWatchdog>,
    outcome: ControlledAdbOutcome,
    timeout: std::time::Duration,
}

#[cfg(unix)]
#[derive(Clone)]
struct ControlledAdbEvidence {
    operation_id: crate::owned_process::OwnedProcessOperationId,
    child_pid: u32,
    alive_after_sender_close: Option<bool>,
    deadline_polled_pending_after_sender_close: bool,
}

#[cfg(unix)]
struct ControlledAdbSetup {
    sender: crate::owned_process::TestProcessDeadlineSignalSender,
    watchdog: crate::owned_process::TestProcessDeadlineWatchdog,
    consumed: std::sync::mpsc::Receiver<()>,
    pending_poll: std::sync::mpsc::Receiver<()>,
}

#[cfg(unix)]
enum ControlledAdbRunnerResult {
    Returned(Result<AdbCommandResult, AdbCommandError>),
    Panicked(String),
    NotStarted,
}

#[cfg(unix)]
struct ControlledAdbRunnerThread {
    setup: Option<std::sync::mpsc::Receiver<ControlledAdbSetup>>,
    start: Option<std::sync::mpsc::SyncSender<()>>,
    result_receiver: std::sync::mpsc::Receiver<ControlledAdbRunnerResult>,
    result: Option<ControlledAdbRunnerResult>,
    join: Option<std::thread::JoinHandle<()>>,
    observer: OwnedProcessObservationHandle,
    evidence: Option<ControlledAdbEvidence>,
    cleanup: Option<(crate::owned_process::TestProcessDeadlineWatchdog, File)>,
    cleanup_armed: bool,
}

#[cfg(unix)]
impl ControlledAdbRunnerThread {
    fn spawn(
        mut runner: AdbCommandRunner,
        args: Vec<String>,
        operation: ProcessOperation,
        observer: OwnedProcessObservationHandle,
    ) -> Self {
        let (setup_sender, setup) = std::sync::mpsc::sync_channel(1);
        let (start, start_receiver) = std::sync::mpsc::sync_channel(0);
        let (result_sender, result_receiver) = std::sync::mpsc::sync_channel(1);
        let join = std::thread::spawn(move || {
            let (guard, sender, watchdog, consumed, pending_poll) =
                crate::owned_process::arm_test_process_deadline_signal(operation);
            if setup_sender
                .send(ControlledAdbSetup {
                    sender,
                    watchdog,
                    consumed,
                    pending_poll,
                })
                .is_err()
            {
                return;
            }
            if start_receiver.recv().is_err() {
                drop(guard);
                let _ = result_sender.send(ControlledAdbRunnerResult::NotStarted);
                return;
            }
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                runner.run(args, true, operation)
            }));
            let result = match result {
                Ok(result) => ControlledAdbRunnerResult::Returned(result),
                Err(payload) => {
                    let message = payload
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| {
                            payload
                                .downcast_ref::<&str>()
                                .map(|message| (*message).to_string())
                        })
                        .unwrap_or_else(|| "controlled ADB runner panicked".to_string());
                    ControlledAdbRunnerResult::Panicked(message)
                }
            };
            drop(guard);
            let _ = result_sender.send(result);
        });

        Self {
            setup: Some(setup),
            start: Some(start),
            result_receiver,
            result: None,
            join: Some(join),
            observer,
            evidence: None,
            cleanup: None,
            cleanup_armed: false,
        }
    }

    fn wait_for_setup(
        &mut self,
        timeout: std::time::Duration,
    ) -> Result<ControlledAdbSetup, String> {
        self.setup
            .take()
            .ok_or_else(|| "controlled ADB worker setup was already consumed".to_string())?
            .recv_timeout(timeout)
            .map_err(|error| format!("controlled ADB worker did not arm its deadline: {error}"))
    }

    fn start(&mut self) -> Result<(), String> {
        self.start
            .take()
            .ok_or_else(|| "controlled ADB worker was already started".to_string())?
            .send(())
            .map_err(|_| "controlled ADB worker stopped before execution".to_string())
    }

    fn install_cleanup(
        &mut self,
        watchdog: crate::owned_process::TestProcessDeadlineWatchdog,
        control: File,
    ) {
        assert!(
            self.cleanup.is_none(),
            "controlled cleanup is already installed"
        );
        self.cleanup = Some((watchdog, control));
        self.cleanup_armed = true;
    }

    fn finish(
        &mut self,
        evidence: ControlledAdbEvidence,
        timeout: std::time::Duration,
    ) -> Result<ControlledAdbRunnerResult, String> {
        self.evidence = Some(evidence.clone());
        if self.result.is_none() {
            self.result = Some(
                self.result_receiver
                    .recv_timeout(timeout)
                    .map_err(|error| format!("controlled ADB runner did not settle: {error}"))?,
            );
        }
        match self.result.as_ref() {
            Some(ControlledAdbRunnerResult::Panicked(message)) => {
                return Err(format!("controlled ADB runner panicked: {message}"));
            }
            Some(ControlledAdbRunnerResult::NotStarted) => {
                return Err("controlled ADB runner stopped before execution".to_string());
            }
            Some(ControlledAdbRunnerResult::Returned(_)) => {}
            None => return Err("controlled ADB runner returned no result".to_string()),
        }
        assert_controlled_adb_child_settled(&self.observer, &evidence);
        self.join_worker(std::time::Duration::from_secs(1))?;
        self.cleanup_armed = false;
        self.result
            .take()
            .ok_or_else(|| "controlled ADB runner result was already consumed".to_string())
    }

    fn join_worker(&mut self, timeout: std::time::Duration) -> Result<(), String> {
        use std::time::Instant;

        let started = Instant::now();
        while self.join.as_ref().is_some_and(|join| !join.is_finished()) {
            if started.elapsed() >= timeout {
                return Err("controlled ADB worker did not exit within the join bound".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        if let Some(join) = self.join.take() {
            join.join().map_err(|_| {
                "controlled ADB worker thread panicked after settlement".to_string()
            })?;
        }
        Ok(())
    }

    fn join_after_cancellation_request(&mut self) {
        if self.join_worker(std::time::Duration::from_secs(1)).is_err() && self.join.is_some() {
            eprintln!(
                "controlled ADB worker stayed live after cancellation and FIFO release; aborting instead of detaching it"
            );
            std::process::abort();
        }
    }

    fn rescue(&mut self) {
        use std::io::Write;

        if !self.cleanup_armed {
            return;
        }
        self.cleanup_armed = false;
        if let Some((watchdog, control)) = self.cleanup.as_mut() {
            let _ = watchdog.signal();
            let _ = control.write_all(b"39\n");
        }
    }
}

#[cfg(unix)]
impl Drop for ControlledAdbRunnerThread {
    fn drop(&mut self) {
        if self.join.is_none() {
            return;
        }
        let started = self.start.is_none();
        self.start.take();
        self.rescue();
        if started {
            if self.result.is_none() {
                self.result = self
                    .result_receiver
                    .recv_timeout(std::time::Duration::from_secs(4))
                    .ok();
            }
            self.join_after_cancellation_request();
            if self.result.is_none() {
                self.result = self.result_receiver.try_recv().ok();
            }
            let evidence = self.evidence.clone().or_else(|| {
                self.observer
                    .wait_for_spawned_pid(std::time::Duration::from_secs(1))
                    .ok()
                    .map(|(operation_id, child_pid)| ControlledAdbEvidence {
                        operation_id,
                        child_pid,
                        alive_after_sender_close: None,
                        deadline_polled_pending_after_sender_close: false,
                    })
            });
            match evidence {
                Some(evidence) => {
                    assert!(
                        controlled_adb_child_and_group_are_absent(&evidence),
                        "owned-process cancellation must leave no child or process group"
                    );
                }
                None => {
                    // This branch is reachable only while unwinding or
                    // returning an error. Never treat a missing PID as child
                    // settlement or as successful timeout qualification.
                }
            }
        } else {
            self.join_after_cancellation_request();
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
    use std::io::Write;
    use std::time::Instant;

    let ControlledAdbSupervisor {
        mut readiness,
        mut control,
        observer,
        operation,
        consumed,
        pending_poll,
        mut sender,
        watchdog,
        outcome,
        timeout,
    } = supervisor;
    let started = Instant::now();
    let remaining = || timeout.saturating_sub(started.elapsed());
    consumed
        .recv_timeout(remaining())
        .map_err(|error| format!("matching deadline arm was not consumed: {error}"))?;
    let (operation_id, child_pid) = observer
        .wait_for_spawned_pid(remaining())
        .map_err(|error| format!("owned child spawn was not acknowledged: {error}"))?;
    let mutation_id = observer
        .wait_for_mutation(operation, remaining())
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
        deadline_polled_pending_after_sender_close: false,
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
        ControlledAdbOutcome::CommandFailed | ControlledAdbOutcome::WatchdogCancellation => {
            drop(sender.take());
            pending_poll
                .recv_timeout(remaining())
                .map_err(|error| format!("deadline future did not acknowledge pending poll after sender closure: {error}"))?;
            evidence.deadline_polled_pending_after_sender_close = true;

            let event_count = observer.events().len();
            observer
                .request_liveness_sample(operation_id)
                .map_err(|error| format!("post-closure liveness request failed: {error}"))?;
            let (after_close, terminal) =
                wait_for_controlled_adb_liveness(&observer, operation_id, event_count, remaining())
                    .map_err(|error| format!("post-closure liveness sample failed: {error}"))?;
            evidence.alive_after_sender_close = after_close;
            if after_close != Some(true) || terminal {
                return Err(
                    "sender closure terminated the fixture before the controlled outcome".into(),
                );
            }

            match outcome {
                ControlledAdbOutcome::CommandFailed => control
                    .write_all(b"37\n")
                    .map_err(|error| format!("fixture command-failure release failed: {error}"))?,
                ControlledAdbOutcome::WatchdogCancellation => {
                    if !watchdog
                        .as_ref()
                        .ok_or_else(|| {
                            "owned-process cleanup watchdog was not configured".to_string()
                        })?
                        .signal()
                    {
                        return Err(
                            "owned-process cleanup watchdog did not request cancellation".into(),
                        );
                    }
                }
                ControlledAdbOutcome::Timeout => unreachable!(),
            }
        }
    }
    Ok(evidence)
}

#[cfg(unix)]
fn assert_controlled_adb_child_settled(
    observer: &OwnedProcessObservationHandle,
    evidence: &ControlledAdbEvidence,
) {
    assert!(
        controlled_adb_child_is_settled(observer, evidence),
        "owned child must publish terminal and post-terminal liveness evidence, be reaped, and leave no process group"
    );
}

#[cfg(unix)]
fn controlled_adb_child_is_settled(
    observer: &OwnedProcessObservationHandle,
    evidence: &ControlledAdbEvidence,
) -> bool {
    if observer
        .request_liveness_sample(evidence.operation_id)
        .is_err()
    {
        return false;
    }
    // The owner may publish this requested sample after the request returns.
    // Wait for the post-terminal event within a fixed bound before checking the OS.
    let started = std::time::Instant::now();
    loop {
        let events = observer.events();
        if let Some(terminal_index) = events.iter().rposition(|event| {
            matches!(
                event,
                crate::owned_process::OwnedProcessLifecycleEvent::Terminal {
                    operation_id,
                    ..
                } if *operation_id == evidence.operation_id
            )
        }) {
            if events[terminal_index + 1..].iter().any(|event| {
                matches!(
                    event,
                    crate::owned_process::OwnedProcessLifecycleEvent::LivenessSampled {
                        operation_id,
                        alive: Some(false),
                        terminal_reported: true,
                        ..
                    } if *operation_id == evidence.operation_id
                )
            }) {
                return controlled_adb_child_and_group_are_absent(evidence);
            }
        }
        if started.elapsed() >= std::time::Duration::from_secs(1) {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[cfg(unix)]
fn controlled_adb_child_and_group_are_absent(evidence: &ControlledAdbEvidence) -> bool {
    let child = evidence.child_pid as libc::pid_t;
    let child_status = unsafe { libc::kill(child, 0) };
    let child_error = std::io::Error::last_os_error();
    let group_status = unsafe { libc::kill(-child, 0) };
    let group_error = std::io::Error::last_os_error();
    child_status == -1
        && child_error.raw_os_error() == Some(libc::ESRCH)
        && group_status == -1
        && group_error.raw_os_error() == Some(libc::ESRCH)
}

#[cfg(unix)]
fn run_controlled_adb_case(
    operation: ProcessOperation,
    args: Vec<String>,
    outcome: ControlledAdbOutcome,
) -> Result<
    (
        Result<AdbCommandResult, AdbCommandError>,
        ControlledAdbEvidence,
        bool,
    ),
    String,
> {
    use std::time::Duration;

    const WATCHDOG: Duration = Duration::from_secs(5);
    const RUNNER_SETTLEMENT: Duration = Duration::from_secs(4);

    let ControlledAdbFifoFixture {
        _directory,
        executable,
        readiness,
        control,
    } = create_controlled_adb_fifo_fixture();
    let control_hold = control
        .try_clone()
        .map_err(|error| format!("control FIFO rescue handle could not be cloned: {error}"))?;
    let observer = OwnedProcessObservationHandle::default();
    let executor = ProcessAdbCommandExecutor::with_process_observer(observer.clone());
    let runner = AdbCommandRunner::with_executor(
        executable.to_string_lossy().into_owned(),
        Some("reviewed-emulator".to_string()),
        executor,
    );
    let mut worker = ControlledAdbRunnerThread::spawn(runner, args, operation, observer.clone());
    let setup = worker.wait_for_setup(WATCHDOG)?;
    let watchdog = setup.watchdog.clone();
    worker.install_cleanup(watchdog.clone(), control_hold);
    worker.start()?;

    let evidence = supervise_controlled_adb_fixture(ControlledAdbSupervisor {
        readiness,
        control,
        observer,
        operation,
        consumed: setup.consumed,
        pending_poll: setup.pending_poll,
        sender: Some(setup.sender),
        watchdog: Some(setup.watchdog),
        outcome,
        timeout: WATCHDOG,
    })?;
    let watchdog_requested = watchdog.is_requested();
    let result = worker.finish(evidence.clone(), RUNNER_SETTLEMENT)?;

    let ControlledAdbRunnerResult::Returned(result) = result else {
        return Err("controlled ADB runner did not return a command result".into());
    };
    Ok((result, evidence, watchdog_requested))
}

#[cfg(unix)]
#[test]
fn controlled_adb_supervisor_rejects_missing_child_startup_ack() {
    let fixture = create_controlled_adb_fifo_fixture();
    let (consumed_sender, consumed) = std::sync::mpsc::sync_channel(1);
    consumed_sender
        .send(())
        .expect("simulated matching deadline arm should be consumed");
    let (_pending_poll_sender, pending_poll) = std::sync::mpsc::sync_channel(1);
    let result = supervise_controlled_adb_fixture(ControlledAdbSupervisor {
        readiness: fixture.readiness,
        control: fixture.control,
        observer: OwnedProcessObservationHandle::default(),
        operation: ProcessOperation::ShellMutation,
        consumed,
        pending_poll,
        sender: None,
        watchdog: None,
        outcome: ControlledAdbOutcome::Timeout,
        timeout: std::time::Duration::from_millis(20),
    });

    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("missing child startup acknowledgement must fail closed"),
    };
    assert!(error.contains("owned child spawn was not acknowledged"));
}

#[cfg(unix)]
#[test]
fn mutating_adb_timeout_is_reported_after_child_reaping() {
    let (result, evidence, watchdog_requested) = run_controlled_adb_case(
        ProcessOperation::Install,
        vec!["install".into(), "-r".into(), "fixture.apk".into()],
        ControlledAdbOutcome::Timeout,
    )
    .expect("only a valid live-child handshake can qualify timeout");

    assert!(
        !watchdog_requested,
        "deadline delivery must not use watchdog cancellation"
    );
    assert!(matches!(
        result,
        Err(AdbCommandError::TimedOut {
            cleanup: ProcessCleanup::Confirmed
        })
    ));
    assert!(!evidence.deadline_polled_pending_after_sender_close);
}

#[cfg(unix)]
#[test]
fn dropped_deadline_sender_keeps_adb_command_failure_distinct_from_timeout() {
    let (result, evidence, watchdog_requested) = run_controlled_adb_case(
        ProcessOperation::Install,
        vec!["install".into(), "-r".into(), "fixture.apk".into()],
        ControlledAdbOutcome::CommandFailed,
    )
    .expect("the negative-control handshake should be valid");

    assert_eq!(evidence.alive_after_sender_close, Some(true));
    assert!(evidence.deadline_polled_pending_after_sender_close);
    assert!(
        !watchdog_requested,
        "sender closure must not activate cleanup cancellation"
    );
    assert!(matches!(
        result,
        Err(AdbCommandError::CommandFailed { returncode: 37, .. })
    ));
}

#[cfg(unix)]
#[test]
fn live_child_watchdog_cancels_owned_install_without_qualifying_timeout() {
    let (result, evidence, watchdog_requested) = run_controlled_adb_case(
        ProcessOperation::Install,
        vec!["install".into(), "-r".into(), "fixture.apk".into()],
        ControlledAdbOutcome::WatchdogCancellation,
    )
    .expect("watchdog cleanup must settle the live owned child within its bound");

    assert_eq!(evidence.alive_after_sender_close, Some(true));
    assert!(evidence.deadline_polled_pending_after_sender_close);
    assert!(watchdog_requested);
    assert!(matches!(
        result,
        Err(AdbCommandError::ProcessFailed {
            kind: ProcessFailureKind::Cancelled,
            cleanup: ProcessCleanup::Confirmed
        })
    ));
}
