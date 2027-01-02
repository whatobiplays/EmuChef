//! Private ownership boundary for bounded, one-shot host processes.
//!
//! The caller owns the child and both output pipes for the complete operation.
//! A single locally driven future tree observes process exit, output, and the
//! deadline. No executor task, reader thread, or channel producer is created,
//! so dropping a pending local future cannot leave work running after return.

#[cfg(test)]
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::future::Future;
use std::io;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::pin::Pin;
use std::process::ExitStatus;
#[cfg(not(windows))]
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
#[cfg(all(test, unix))]
use std::sync::Condvar;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Instant;
use std::time::{Duration, SystemTime};

use async_io::{block_on, Timer};
#[cfg(not(windows))]
use async_process::ChildStderr;
#[cfg(not(windows))]
use async_process::Command;
use async_process::{Child, ChildStdin, ChildStdout};
use futures_lite::future::{self, poll_fn};
#[cfg(any(
    test,
    feature = "android-copy-commit-helper",
    restricted_execution_copy_commit_helper
))]
use futures_lite::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use futures_lite::io::{AsyncRead, AsyncReadExt};

#[cfg(windows)]
#[path = "owned_process_windows.rs"]
mod windows_process;

pub(crate) const OUTPUT_CAPTURE_LIMIT: usize = 4 * 1024 * 1024;
pub(crate) const CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);
const STREAM_BUFFER_BYTES: usize = 16 * 1024;

#[cfg(test)]
type ProcessDeadlineSignal = Pin<Box<dyn Future<Output = ()> + Send>>;

struct ProcessRunControl<'a> {
    cancellation: Option<&'a crate::engine::CancellationToken>,
    #[cfg(test)]
    controlled_deadline_signal: Option<ProcessDeadlineSignal>,
}

/// Confirms that a command was configured to lead a private host process group.
#[derive(Clone, Copy, Debug)]
/// Token recording that a command was configured to create its own process group.
pub struct ProcessGroupConfig(());

/// Places a command in a new process group on supported Unix systems.
///
/// Attach the returned token to the spawned child to retain an opaque handle
/// for bounded cleanup. Unsupported platforms return None and leave the
/// command unchanged.
pub fn isolate_process_group(command: &mut std::process::Command) -> Option<ProcessGroupConfig> {
    #[cfg(unix)]
    {
        command.process_group(0);
        Some(ProcessGroupConfig(()))
    }
    #[cfg(not(unix))]
    {
        let _ = command;
        None
    }
}

/// Owns a sidecar child and its private process group as one cleanup capability.
///
/// The child remains unreaped while the group termination signal is sent, so its
/// process identifier cannot be recycled as an unrelated group identifier during
/// that mutation. Cleanup consumes this owner; only a read-only group-emptiness
/// check can occur after the exact child has been reaped.
pub struct OwnedProcessGroup {
    child: Child,
    #[cfg(unix)]
    process_group: Option<libc::pid_t>,
}

impl ProcessGroupConfig {
    /// Binds the configured group and spawned child into one cleanup owner.
    pub fn attach_to(self, child: Child) -> OwnedProcessGroup {
        #[cfg(unix)]
        let process_group = libc::pid_t::try_from(child.id())
            .ok()
            .filter(|process_group| *process_group > 0);
        let _ = self;
        OwnedProcessGroup {
            child,
            #[cfg(unix)]
            process_group,
        }
    }
}

impl OwnedProcessGroup {
    /// Retains the child when the host cannot establish a process group.
    pub fn without_group(child: Child) -> Self {
        Self {
            child,
            #[cfg(unix)]
            process_group: None,
        }
    }

    /// Transfers the child's stdin to the sidecar request writer.
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    /// Transfers the child's stdout to the sidecar response reader.
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    /// Terminates and reaps the owned child and group within a bounded interval.
    ///
    /// Returns false when group ownership was unavailable or termination and
    /// emptiness could not both be confirmed. Cleanup consumes this value, so a
    /// later caller cannot signal a recycled process-group identifier.
    pub fn cleanup(mut self, timeout: Duration) -> bool {
        #[cfg(unix)]
        {
            let Some(process_group) = self.process_group.take() else {
                let _ = cleanup_child(&mut self.child, ProcessFailureKind::Wait);
                return false;
            };

            // SAFETY: this owner retains the unreaped child whose PID was assigned
            // as its process-group ID when the child was spawned.
            let _ = unsafe { libc::kill(-process_group, libc::SIGKILL) };
            let child_reaped = cleanup_child(&mut self.child, ProcessFailureKind::Wait).cleanup
                == ProcessCleanup::Confirmed;
            child_reaped && wait_for_process_group_exit(process_group, timeout)
        }

        #[cfg(not(unix))]
        {
            let _ = timeout;
            let _ = cleanup_child(&mut self.child, ProcessFailureKind::Wait);
            false
        }
    }
}

#[cfg(unix)]
fn process_group_exists(process_group: libc::pid_t) -> bool {
    // SAFETY: signal zero only probes group existence. No mutation uses this
    // identifier after the child owner has been consumed and reaped.
    let result = unsafe { libc::kill(-process_group, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(unix)]
fn wait_for_process_group_exit(process_group: libc::pid_t, timeout: Duration) -> bool {
    let started = Instant::now();
    loop {
        if !process_group_exists(process_group) {
            return true;
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return false;
        }
        block_on(Timer::after(remaining.min(Duration::from_millis(10))));
    }
}

#[cfg(test)]
thread_local! {
    /// A one-shot deadline arm belongs only to the current test thread.  It is
    /// consumed by exactly one matching owned-process invocation and cannot
    /// change production deadlines in non-test builds.
    static TEST_PROCESS_DEADLINE: RefCell<Option<(ProcessOperation, TestProcessDeadlineOverride)>> = const { RefCell::new(None) };
}

#[cfg(test)]
enum TestProcessDeadlineOverride {
    Elapsed(Duration),
    Controlled {
        signal: Pin<Box<TestProcessDeadlineSignalFuture>>,
        consumed: std::sync::mpsc::SyncSender<()>,
        cancellation: crate::engine::CancellationToken,
    },
}

#[cfg(test)]
#[derive(Default)]
struct TestProcessDeadlineSignalState {
    fired: bool,
    sender_closed: bool,
    receiver_waker: Option<Waker>,
    closed_sender_pending_poll: Option<std::sync::mpsc::SyncSender<()>>,
}

#[cfg(test)]
struct TestProcessDeadlineSignalFuture {
    state: Arc<Mutex<TestProcessDeadlineSignalState>>,
}

#[cfg(test)]
impl Future for TestProcessDeadlineSignalFuture {
    type Output = ();

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let Ok(mut state) = self.state.lock() else {
            return Poll::Pending;
        };
        if state.fired {
            Poll::Ready(())
        } else {
            state.receiver_waker = Some(context.waker().clone());
            if state.sender_closed {
                if let Some(acknowledgement) = state.closed_sender_pending_poll.take() {
                    let _ = acknowledgement.send(());
                }
            }
            Poll::Pending
        }
    }
}

#[cfg(test)]
pub(crate) struct TestProcessDeadlineSignalSender {
    state: Arc<Mutex<TestProcessDeadlineSignalState>>,
}

#[cfg(test)]
impl TestProcessDeadlineSignalSender {
    #[cfg(unix)]
    pub(crate) fn signal(&self) -> bool {
        signal_test_process_deadline(&self.state)
    }
}

#[cfg(test)]
impl Drop for TestProcessDeadlineSignalSender {
    fn drop(&mut self) {
        let waker = if let Ok(mut state) = self.state.lock() {
            state.sender_closed = true;
            state.receiver_waker.take()
        } else {
            None
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct TestProcessDeadlineWatchdog {
    cancellation: crate::engine::CancellationToken,
}

#[cfg(test)]
impl TestProcessDeadlineWatchdog {
    pub(crate) fn signal(&self) -> bool {
        self.cancellation.request()
    }

    #[cfg(unix)]
    pub(crate) fn is_requested(&self) -> bool {
        self.cancellation.is_requested()
    }
}

#[cfg(all(test, unix))]
fn signal_test_process_deadline(state: &Arc<Mutex<TestProcessDeadlineSignalState>>) -> bool {
    let waker = {
        let Ok(mut state) = state.lock() else {
            return false;
        };
        if state.fired || state.sender_closed {
            return false;
        }
        state.fired = true;
        state.receiver_waker.take()
    };
    if let Some(waker) = waker {
        waker.wake();
    }
    true
}

#[cfg(test)]
/// RAII scope for a test-only deadline override.
///
/// Dropping the guard clears an unconsumed arm, so a qualification or unit test
/// cannot leak a shorter deadline into a later owned-process invocation.
pub(crate) struct TestProcessDeadlineGuard;

#[cfg(test)]
impl Drop for TestProcessDeadlineGuard {
    fn drop(&mut self) {
        TEST_PROCESS_DEADLINE.with(|slot| {
            slot.borrow_mut().take();
        });
    }
}

#[cfg(test)]
/// Arm one matching, thread-local process deadline for a test invocation.
///
/// The production `ProcessOperation::deadline` table remains authoritative in
/// non-test builds. A nonmatching operation leaves this arm available for the
/// intended operation; the matching invocation consumes it exactly once.
pub(crate) fn arm_test_process_deadline(
    operation: ProcessOperation,
    deadline: Duration,
) -> TestProcessDeadlineGuard {
    TEST_PROCESS_DEADLINE.with(|slot| {
        let mut slot = slot.borrow_mut();
        assert!(
            slot.is_none(),
            "a process-deadline arm must be scoped and cannot be replaced"
        );
        *slot = Some((operation, TestProcessDeadlineOverride::Elapsed(deadline)));
    });
    TestProcessDeadlineGuard
}

#[cfg(test)]
/// Arm a deadline that fires only when its sender signals it.
/// Dropping the sender wakes the pending future without resolving it; the
/// separate watchdog requests owned-process cancellation through its token.
pub(crate) fn arm_test_process_deadline_signal(
    operation: ProcessOperation,
) -> (
    TestProcessDeadlineGuard,
    TestProcessDeadlineSignalSender,
    TestProcessDeadlineWatchdog,
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::Receiver<()>,
) {
    let (closed_sender_pending_poll_sender, closed_sender_pending_poll_receiver) =
        std::sync::mpsc::sync_channel(1);
    let state = Arc::new(Mutex::new(TestProcessDeadlineSignalState {
        closed_sender_pending_poll: Some(closed_sender_pending_poll_sender),
        ..TestProcessDeadlineSignalState::default()
    }));
    let cancellation = crate::engine::CancellationToken::new();
    let (consumed_sender, consumed_receiver) = std::sync::mpsc::sync_channel(1);
    TEST_PROCESS_DEADLINE.with(|slot| {
        let mut slot = slot.borrow_mut();
        assert!(
            slot.is_none(),
            "a process-deadline arm must be scoped and cannot be replaced"
        );
        *slot = Some((
            operation,
            TestProcessDeadlineOverride::Controlled {
                signal: Box::pin(TestProcessDeadlineSignalFuture {
                    state: Arc::clone(&state),
                }),
                consumed: consumed_sender,
                cancellation: cancellation.clone(),
            },
        ));
    });
    (
        TestProcessDeadlineGuard,
        TestProcessDeadlineSignalSender {
            state: Arc::clone(&state),
        },
        TestProcessDeadlineWatchdog { cancellation },
        consumed_receiver,
        closed_sender_pending_poll_receiver,
    )
}

#[cfg(test)]
fn take_test_process_deadline_override(
    operation: ProcessOperation,
) -> Option<TestProcessDeadlineOverride> {
    TEST_PROCESS_DEADLINE.with(|slot| {
        let mut slot = slot.borrow_mut();
        match slot.take() {
            Some((armed_operation, override_value)) if armed_operation == operation => {
                if let TestProcessDeadlineOverride::Controlled { consumed, .. } = &override_value {
                    let _ = consumed.send(());
                }
                Some(override_value)
            }
            other => {
                *slot = other;
                None
            }
        }
    })
}

#[cfg(test)]
fn take_test_process_deadline(operation: ProcessOperation) -> Option<Duration> {
    TEST_PROCESS_DEADLINE.with(|slot| {
        let mut slot = slot.borrow_mut();
        match slot.take() {
            Some((armed_operation, TestProcessDeadlineOverride::Elapsed(deadline)))
                if armed_operation == operation =>
            {
                Some(deadline)
            }
            other => {
                *slot = other;
                None
            }
        }
    })
}

#[cfg(test)]
fn process_deadline_for_test(
    operation: ProcessOperation,
) -> (
    Duration,
    Option<ProcessDeadlineSignal>,
    Option<crate::engine::CancellationToken>,
) {
    match take_test_process_deadline_override(operation) {
        Some(TestProcessDeadlineOverride::Elapsed(duration)) => (duration, None, None),
        Some(TestProcessDeadlineOverride::Controlled {
            signal,
            cancellation,
            ..
        }) => (operation.deadline(), Some(signal), Some(cancellation)),
        None => (operation.deadline(), None, None),
    }
}

/// Fixed internal classes for every owned backend ADB process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProcessOperation {
    Probe,
    Predicate,
    RootPreflight,
    Launch,
    ForceStop,
    ShellMutation,
    Install,
    Push,
    DeviceCopy,
    /// Defensive fallback reserved for generic reviewed-plan ADB commands.
    GenericFallback,
}

impl ProcessOperation {
    #[cfg(test)]
    pub(crate) const ALL: [Self; 10] = [
        Self::Probe,
        Self::Predicate,
        Self::RootPreflight,
        Self::Launch,
        Self::ForceStop,
        Self::ShellMutation,
        Self::Install,
        Self::Push,
        Self::DeviceCopy,
        Self::GenericFallback,
    ];

    pub(crate) const fn deadline(self) -> Duration {
        match self {
            Self::Probe
            | Self::Predicate
            | Self::RootPreflight
            | Self::Launch
            | Self::ForceStop => Duration::from_secs(30),
            Self::ShellMutation => Duration::from_secs(120),
            Self::Install | Self::Push | Self::DeviceCopy | Self::GenericFallback => {
                Duration::from_secs(300)
            }
        }
    }

    pub(crate) const fn is_mutating(self) -> bool {
        !matches!(self, Self::Probe | Self::Predicate | Self::RootPreflight)
    }
}

static NEXT_OBSERVED_OPERATION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct OwnedProcessOperationId(u64);

impl OwnedProcessOperationId {
    #[cfg(test)]
    pub(crate) const fn as_u64(self) -> u64 {
        self.0
    }

    #[cfg(test)]
    pub(crate) const fn from_raw_for_test(value: u64) -> Self {
        Self(value)
    }
}

/// The exact monotonic start/deadline pair that drives the owned-process
/// timer. The timer and every qualification clock sample derive from this one
/// captured pair; no second clock authority is created.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DeadlineClockBasis {
    start: Instant,
    /// Wall observation captured adjacent to construction of the authoritative
    /// monotonic start. It is correlation/evidence only: `Instant` remains the
    /// sole deadline authority, and `SystemTime`/`Instant` are not claimed to
    /// have been read literally simultaneously.
    start_wall: SystemTime,
    deadline_at: Instant,
    deadline: Duration,
}

/// A sanitized, run-local monotonic clock sample derived from the exact
/// owned-process deadline basis. Nanoseconds are relative to the basis start
/// and never expose a raw `Instant`, PID, or command.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DeadlineClockSample {
    deadline_clock_ns: u64,
    remaining_ns: u64,
    deadline_reached: bool,
}

/// Build the explicit deadline basis for one owned-process invocation.
///
/// This is semantically equivalent to `async_io::Timer::after(deadline)`,
/// which itself computes `Instant::now().checked_add(deadline)` and falls
/// back to a never-firing timer on overflow.
fn deadline_basis(
    start: Instant,
    start_wall: SystemTime,
    deadline: Duration,
) -> Option<DeadlineClockBasis> {
    start
        .checked_add(deadline)
        .map(|deadline_at| DeadlineClockBasis {
            start,
            start_wall,
            deadline_at,
            deadline,
        })
}

impl DeadlineClockBasis {
    fn sample(&self, now: Instant) -> DeadlineClockSample {
        let elapsed = now.duration_since(self.start);
        let remaining = self.deadline_at.saturating_duration_since(now);
        DeadlineClockSample {
            deadline_clock_ns: u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX),
            remaining_ns: u64::try_from(remaining.as_nanos()).unwrap_or(u64::MAX),
            deadline_reached: now >= self.deadline_at,
        }
    }
}

#[cfg(test)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OwnedProcessLivenessSample {
    pub(crate) operation_id: OwnedProcessOperationId,
    pub(crate) at: SystemTime,
    pub(crate) alive: Option<bool>,
    pub(crate) terminal_reported: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum OwnedProcessLifecycleEvent {
    Spawned {
        operation_id: OwnedProcessOperationId,
        operation: ProcessOperation,
        at: SystemTime,
    },
    MutationStarted {
        operation_id: OwnedProcessOperationId,
        operation: ProcessOperation,
        at: SystemTime,
    },
    LivenessSampled {
        operation_id: OwnedProcessOperationId,
        operation: ProcessOperation,
        at: SystemTime,
        alive: Option<bool>,
        terminal_reported: bool,
    },
    DeadlineReached {
        operation_id: OwnedProcessOperationId,
        operation: ProcessOperation,
        deadline: Duration,
        at: SystemTime,
    },
    DeadlineClockStarted {
        operation_id: OwnedProcessOperationId,
        operation: ProcessOperation,
        deadline_clock_start_ns: u64,
        deadline_ns: u64,
        at: SystemTime,
    },
    DeadlineClockSampled {
        operation_id: OwnedProcessOperationId,
        operation: ProcessOperation,
        at: SystemTime,
        deadline_clock_ns: u64,
        remaining_ns: u64,
        deadline_reached: bool,
        owner_reported: bool,
    },
    Terminal {
        operation_id: OwnedProcessOperationId,
        operation: ProcessOperation,
        at: SystemTime,
    },
}

#[cfg(test)]
impl OwnedProcessLifecycleEvent {
    pub(crate) const fn operation_id(&self) -> OwnedProcessOperationId {
        match self {
            Self::Spawned { operation_id, .. }
            | Self::MutationStarted { operation_id, .. }
            | Self::LivenessSampled { operation_id, .. }
            | Self::DeadlineReached { operation_id, .. }
            | Self::DeadlineClockStarted { operation_id, .. }
            | Self::DeadlineClockSampled { operation_id, .. }
            | Self::Terminal { operation_id, .. } => *operation_id,
        }
    }

    pub(crate) const fn operation(&self) -> ProcessOperation {
        match self {
            Self::Spawned { operation, .. }
            | Self::MutationStarted { operation, .. }
            | Self::LivenessSampled { operation, .. }
            | Self::DeadlineReached { operation, .. }
            | Self::DeadlineClockStarted { operation, .. }
            | Self::DeadlineClockSampled { operation, .. }
            | Self::Terminal { operation, .. } => *operation,
        }
    }

    pub(crate) const fn at(&self) -> SystemTime {
        match self {
            Self::Spawned { at, .. }
            | Self::MutationStarted { at, .. }
            | Self::LivenessSampled { at, .. }
            | Self::DeadlineReached { at, .. }
            | Self::DeadlineClockStarted { at, .. }
            | Self::DeadlineClockSampled { at, .. }
            | Self::Terminal { at, .. } => *at,
        }
    }
}

#[derive(Debug, Default)]
struct OwnedProcessObservationState {
    events: Vec<OwnedProcessLifecycleEvent>,
    liveness_request: Option<OwnedProcessOperationId>,
    owner_waker: Option<Waker>,
    deadline_basis: HashMap<OwnedProcessOperationId, DeadlineClockBasis>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct OwnedProcessObservationHandle {
    state: Arc<Mutex<OwnedProcessObservationState>>,
    #[cfg(all(test, unix))]
    spawned_pids: SpawnedProcessPids,
}

#[cfg(all(test, unix))]
type SpawnedProcessPids = Arc<(Mutex<Vec<(OwnedProcessOperationId, u32)>>, Condvar)>;

impl OwnedProcessObservationHandle {
    #[cfg(test)]
    pub(crate) fn events(&self) -> Vec<OwnedProcessLifecycleEvent> {
        self.state
            .lock()
            .map(|state| state.events.clone())
            .unwrap_or_default()
    }

    #[cfg(all(test, unix))]
    pub(crate) fn wait_for_spawned_pid(
        &self,
        timeout: Duration,
    ) -> Result<(OwnedProcessOperationId, u32), String> {
        let deadline = Instant::now() + timeout;
        let (state, changed) = &*self.spawned_pids;
        let mut spawned = state
            .lock()
            .map_err(|_| "owned-process spawn acknowledgment is unavailable".to_string())?;
        loop {
            if let Some(spawned) = spawned.first().copied() {
                return Ok(spawned);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("owned-process spawn acknowledgment timed out".to_string());
            }
            let (next, result) = changed
                .wait_timeout(spawned, remaining)
                .map_err(|_| "owned-process spawn acknowledgment is unavailable".to_string())?;
            spawned = next;
            if result.timed_out() && spawned.is_empty() {
                return Err("owned-process spawn acknowledgment timed out".to_string());
            }
        }
    }

    #[cfg(all(test, unix))]
    fn acknowledge_spawned_pid(&self, operation_id: OwnedProcessOperationId, pid: u32) {
        let (state, changed) = &*self.spawned_pids;
        if let Ok(mut spawned) = state.lock() {
            spawned.push((operation_id, pid));
            changed.notify_all();
        }
    }

    #[cfg(test)]
    pub(crate) fn wait_for_mutation(
        &self,
        operation: ProcessOperation,
        timeout: Duration,
    ) -> Result<OwnedProcessOperationId, String> {
        let started = Instant::now();
        loop {
            let result = self
                .state
                .lock()
                .map_err(|_| "owned-process observation state is unavailable".to_string())?
                .events
                .iter()
                .find_map(|event| match event {
                    OwnedProcessLifecycleEvent::MutationStarted {
                        operation_id,
                        operation: observed,
                        ..
                    } if *observed == operation => Some(*operation_id),
                    _ => None,
                });
            if let Some(operation_id) = result {
                return Ok(operation_id);
            }
            if started.elapsed() >= timeout {
                return Err("owned-process mutation observation timed out".to_string());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(test)]
    pub(crate) fn request_liveness_sample(
        &self,
        operation_id: OwnedProcessOperationId,
    ) -> Result<(), String> {
        let waker = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| "owned-process observation state is unavailable".to_string())?;
            let terminal_operation = state.events.iter().find_map(|event| match event {
                OwnedProcessLifecycleEvent::Terminal {
                    operation_id: observed,
                    operation,
                    ..
                } if *observed == operation_id => Some(*operation),
                _ => None,
            });
            if let Some(operation) = terminal_operation {
                state
                    .events
                    .push(OwnedProcessLifecycleEvent::LivenessSampled {
                        operation_id,
                        operation,
                        at: SystemTime::now(),
                        alive: Some(false),
                        terminal_reported: true,
                    });
                None
            } else {
                if state.liveness_request.replace(operation_id).is_some() {
                    return Err("owned-process liveness request is already pending".to_string());
                }
                state.owner_waker.clone()
            }
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn wait_for_liveness(
        &self,
        operation_id: OwnedProcessOperationId,
        timeout: Duration,
    ) -> Result<OwnedProcessLivenessSample, String> {
        let started = Instant::now();
        loop {
            let sample = self
                .state
                .lock()
                .map_err(|_| "owned-process observation state is unavailable".to_string())?
                .events
                .iter()
                .find_map(|event| match event {
                    OwnedProcessLifecycleEvent::LivenessSampled {
                        operation_id: observed,
                        at,
                        alive,
                        terminal_reported,
                        ..
                    } if *observed == operation_id => Some(OwnedProcessLivenessSample {
                        operation_id,
                        at: *at,
                        alive: *alive,
                        terminal_reported: *terminal_reported,
                    }),
                    _ => None,
                });
            if let Some(sample) = sample {
                return Ok(sample);
            }
            if started.elapsed() >= timeout {
                return Err("owned-process liveness observation timed out".to_string());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn record(&self, event: OwnedProcessLifecycleEvent) {
        if let Ok(mut state) = self.state.lock() {
            state.events.push(event);
        }
    }

    /// Install the exact deadline basis for one owned-process invocation.
    /// The owner calls this once, at the same instant the timer is
    /// constructed, so the timer and every later clock sample share the same
    /// monotonic start/deadline pair.
    fn install_deadline_basis(
        &self,
        operation_id: OwnedProcessOperationId,
        operation: ProcessOperation,
        basis: Option<DeadlineClockBasis>,
    ) {
        let Some(basis) = basis else {
            return;
        };
        if let Ok(mut state) = self.state.lock() {
            if state.deadline_basis.contains_key(&operation_id) {
                return;
            }
            state.deadline_basis.insert(operation_id, basis);
            state
                .events
                .push(OwnedProcessLifecycleEvent::DeadlineClockStarted {
                    operation_id,
                    operation,
                    deadline_clock_start_ns: 0,
                    deadline_ns: u64::try_from(basis.deadline.as_nanos()).unwrap_or(u64::MAX),
                    at: basis.start_wall,
                });
        }
    }

    /// Derive a sanitized sample from the exact retained deadline basis.
    ///
    /// The sample is computed from `Instant::now()` against the shared basis,
    /// so it remains available even after the owned-process owner has observed
    /// terminal state (for example immediately after host wake).
    ///
    /// The operation is atomic and fail closed: one successful state lock
    /// resolves the exact basis, captures the monotonic sample and its
    /// corresponding wall timestamp at the same sampling point, appends
    /// exactly one `DeadlineClockSampled` event, and returns `Ok(())` only
    /// after that event is present. A poisoned or unavailable observation
    /// state returns `Err` and never reports sampling success.
    #[cfg(test)]
    pub(crate) fn request_deadline_clock_sample(
        &self,
        operation_id: OwnedProcessOperationId,
    ) -> Result<(), String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "owned-process observation state is unavailable".to_string())?;
        let basis = state
            .deadline_basis
            .get(&operation_id)
            .copied()
            .ok_or_else(|| "owned-process deadline-clock basis is unavailable".to_string())?;
        let operation = state.events.iter().find_map(|event| match event {
            OwnedProcessLifecycleEvent::Spawned {
                operation_id: observed,
                operation,
                ..
            } if *observed == operation_id => Some(*operation),
            _ => None,
        });
        let operation = operation
            .ok_or_else(|| "owned-process deadline-clock operation is unavailable".to_string())?;
        let sample = basis.sample(Instant::now());
        let at = SystemTime::now();
        state
            .events
            .push(OwnedProcessLifecycleEvent::DeadlineClockSampled {
                operation_id,
                operation,
                at,
                deadline_clock_ns: sample.deadline_clock_ns,
                remaining_ns: sample.remaining_ns,
                deadline_reached: sample.deadline_reached,
                owner_reported: false,
            });
        let published = matches!(
            state.events.last(),
            Some(OwnedProcessLifecycleEvent::DeadlineClockSampled {
                operation_id: observed,
                owner_reported: false,
                ..
            }) if *observed == operation_id
        );
        if published {
            Ok(())
        } else {
            Err("owned-process deadline-clock sample was not published".to_string())
        }
    }

    fn record_terminal(&self, operation_id: OwnedProcessOperationId, operation: ProcessOperation) {
        if let Ok(mut state) = self.state.lock() {
            let at = SystemTime::now();
            state.events.push(OwnedProcessLifecycleEvent::Terminal {
                operation_id,
                operation,
                at,
            });
            if let Some(basis) = state.deadline_basis.get(&operation_id).copied() {
                let sample = basis.sample(Instant::now());
                state
                    .events
                    .push(OwnedProcessLifecycleEvent::DeadlineClockSampled {
                        operation_id,
                        operation,
                        at,
                        deadline_clock_ns: sample.deadline_clock_ns,
                        remaining_ns: sample.remaining_ns,
                        deadline_reached: sample.deadline_reached,
                        owner_reported: true,
                    });
            }
            if state.liveness_request == Some(operation_id) {
                state.liveness_request = None;
                state
                    .events
                    .push(OwnedProcessLifecycleEvent::LivenessSampled {
                        operation_id,
                        operation,
                        at,
                        alive: Some(false),
                        terminal_reported: true,
                    });
            }
        }
    }

    fn register_owner_waker(&self, waker: &Waker) {
        if let Ok(mut state) = self.state.lock() {
            state.owner_waker = Some(waker.clone());
        }
    }

    fn take_liveness_request(&self, operation_id: OwnedProcessOperationId) -> bool {
        self.state
            .lock()
            .map(|mut state| {
                if state.liveness_request == Some(operation_id) {
                    state.liveness_request = None;
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false)
    }

    fn terminal_reported(&self, operation_id: OwnedProcessOperationId) -> bool {
        self.state
            .lock()
            .map(|state| {
                state.events.iter().any(|event| {
                    matches!(
                        event,
                        OwnedProcessLifecycleEvent::Terminal {
                            operation_id: observed,
                            ..
                        } if *observed == operation_id
                    )
                })
            })
            .unwrap_or(false)
    }
}

#[derive(Clone, Debug)]
struct OwnedProcessObservationContext {
    handle: OwnedProcessObservationHandle,
    operation_id: OwnedProcessOperationId,
    operation: ProcessOperation,
}

impl OwnedProcessObservationContext {
    fn begin(handle: OwnedProcessObservationHandle, operation: ProcessOperation) -> Self {
        let operation_id = OwnedProcessOperationId(
            NEXT_OBSERVED_OPERATION_ID.fetch_add(1, AtomicOrdering::Relaxed),
        );
        let context = Self {
            handle,
            operation_id,
            operation,
        };
        context.handle.record(OwnedProcessLifecycleEvent::Spawned {
            operation_id,
            operation,
            at: SystemTime::now(),
        });
        context
    }

    fn mutation_started(&self) {
        if self.operation.is_mutating() {
            self.handle
                .record(OwnedProcessLifecycleEvent::MutationStarted {
                    operation_id: self.operation_id,
                    operation: self.operation,
                    at: SystemTime::now(),
                });
        }
    }

    fn sample_liveness(&self, alive: Option<bool>) {
        self.handle
            .record(OwnedProcessLifecycleEvent::LivenessSampled {
                operation_id: self.operation_id,
                operation: self.operation,
                at: SystemTime::now(),
                alive,
                terminal_reported: self.handle.terminal_reported(self.operation_id),
            });
    }

    fn deadline_reached(&self, deadline: Duration) {
        self.handle
            .record(OwnedProcessLifecycleEvent::DeadlineReached {
                operation_id: self.operation_id,
                operation: self.operation,
                deadline,
                at: SystemTime::now(),
            });
    }

    fn install_deadline_basis(&self, basis: Option<DeadlineClockBasis>) {
        self.handle
            .install_deadline_basis(self.operation_id, self.operation, basis);
    }

    fn terminal(&self) {
        self.handle
            .record_terminal(self.operation_id, self.operation);
    }
}

/// Stable reason why an owned process did not produce a usable result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProcessFailureKind {
    Spawn,
    Wait,
    StdoutRead,
    StderrRead,
    StdoutOverflow,
    StderrOverflow,
    TimedOut,
    Cancelled,
    DescendantsRemain,
    ReaderJoin,
    #[allow(dead_code)]
    ProtocolReady,
    #[allow(dead_code)]
    ProtocolWrite,
    #[allow(dead_code)]
    ProtocolCommitPreparation,
}

/// Whether child reap and local I/O completion were confirmed before return.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProcessCleanup {
    NotRequired,
    Confirmed,
    Uncertain,
}

/// Process failure together with independent lifecycle-cleanup evidence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OwnedProcessError {
    pub(crate) kind: ProcessFailureKind,
    pub(crate) cleanup: ProcessCleanup,
}

impl OwnedProcessError {
    fn new(kind: ProcessFailureKind, cleanup: ProcessCleanup) -> Self {
        Self { kind, cleanup }
    }
}

#[cfg(windows)]
#[derive(Debug)]
struct SupervisionSetupFailure(ProcessCleanup, io::Error);

#[cfg(windows)]
impl std::fmt::Display for SupervisionSetupFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "cannot supervise the newly created process: {}",
            self.1
        )
    }
}

#[cfg(windows)]
impl std::error::Error for SupervisionSetupFailure {}

fn spawn_failure(_error: io::Error) -> OwnedProcessError {
    #[cfg(windows)]
    if let Some(failure) = _error
        .get_ref()
        .and_then(|source| source.downcast_ref::<SupervisionSetupFailure>())
    {
        return OwnedProcessError::new(ProcessFailureKind::Spawn, failure.0);
    }
    OwnedProcessError::new(ProcessFailureKind::Spawn, ProcessCleanup::NotRequired)
}

/// Bounded output and exit status from a fully settled one-shot child process.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CapturedProcessOutput {
    pub(crate) status_code: Option<i32>,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutputStream {
    Stdout,
    Stderr,
}

impl OutputStream {
    const fn read_failure(self) -> ProcessFailureKind {
        match self {
            Self::Stdout => ProcessFailureKind::StdoutRead,
            Self::Stderr => ProcessFailureKind::StderrRead,
        }
    }

    const fn overflow_failure(self) -> ProcessFailureKind {
        match self {
            Self::Stdout => ProcessFailureKind::StdoutOverflow,
            Self::Stderr => ProcessFailureKind::StderrOverflow,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StreamCapture {
    bytes: Vec<u8>,
}

/// Read one pipe until EOF or a fatal bounded-output condition.
///
/// The retained prefix never exceeds `OUTPUT_CAPTURE_LIMIT`. Once the limit is
/// crossed the owner stops the process; the remainder is deliberately not
/// retained or allocated.
async fn capture_stream<R: AsyncRead + Unpin>(
    mut reader: R,
    stream: OutputStream,
) -> Result<StreamCapture, ProcessFailureKind> {
    let mut retained = Vec::with_capacity(OUTPUT_CAPTURE_LIMIT.min(64 * 1024));
    let mut buffer = [0_u8; STREAM_BUFFER_BYTES];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => return Ok(StreamCapture { bytes: retained }),
            Ok(count) => {
                let remaining = OUTPUT_CAPTURE_LIMIT.saturating_sub(retained.len());
                let retained_count = count.min(remaining);
                retained.extend_from_slice(&buffer[..retained_count]);
                if count > remaining {
                    return Err(stream.overflow_failure());
                }
            }
            Err(_) => return Err(stream.read_failure()),
        }
    }
}

async fn read_streams<Stdout, Stderr>(
    stdout: Stdout,
    stderr: Stderr,
) -> Result<(StreamCapture, StreamCapture), ProcessFailureKind>
where
    Stdout: AsyncRead + Unpin,
    Stderr: AsyncRead + Unpin,
{
    let mut stdout_future = Box::pin(capture_stream(stdout, OutputStream::Stdout));
    let mut stderr_future = Box::pin(capture_stream(stderr, OutputStream::Stderr));
    let mut stdout_result = None;
    let mut stderr_result = None;

    poll_fn(|context| {
        if stdout_result.is_none() {
            if let Poll::Ready(result) = stdout_future.as_mut().poll(context) {
                match result {
                    Ok(capture) => stdout_result = Some(capture),
                    Err(error) => return Poll::Ready(Err(error)),
                }
            }
        }
        if stderr_result.is_none() {
            if let Poll::Ready(result) = stderr_future.as_mut().poll(context) {
                match result {
                    Ok(capture) => stderr_result = Some(capture),
                    Err(error) => return Poll::Ready(Err(error)),
                }
            }
        }
        match (stdout_result.take(), stderr_result.take()) {
            (Some(stdout), Some(stderr)) => Poll::Ready(Ok((stdout, stderr))),
            (stdout, stderr) => {
                stdout_result = stdout;
                stderr_result = stderr;
                Poll::Pending
            }
        }
    })
    .await
}

#[cfg(any(
    test,
    feature = "android-copy-commit-helper",
    restricted_execution_copy_commit_helper
))]
async fn read_ready_commit_streams<F, Stdin, Stdout, Stderr>(
    stdout: Stdout,
    stderr: Stderr,
    mut stdin: Stdin,
    expected_ready: Vec<u8>,
    commit_frame: Vec<u8>,
    before_commit: F,
) -> Result<(StreamCapture, StreamCapture), ProcessFailureKind>
where
    F: FnOnce() -> Result<(), ProcessFailureKind>,
    Stdin: AsyncWrite + Unpin,
    Stdout: AsyncRead + Unpin,
    Stderr: AsyncRead + Unpin,
{
    let stdout_future = async move {
        let mut reader = BufReader::new(stdout);
        let mut ready_line = Vec::new();
        let count = reader
            .read_until(b'\n', &mut ready_line)
            .await
            .map_err(|_| ProcessFailureKind::ProtocolReady)?;
        if count == 0 || ready_line != expected_ready {
            return Err(ProcessFailureKind::ProtocolReady);
        }
        if ready_line.len() > OUTPUT_CAPTURE_LIMIT {
            return Err(ProcessFailureKind::StdoutOverflow);
        }

        before_commit()?;
        stdin
            .write_all(&commit_frame)
            .await
            .map_err(|_| ProcessFailureKind::ProtocolWrite)?;
        stdin
            .flush()
            .await
            .map_err(|_| ProcessFailureKind::ProtocolWrite)?;
        drop(stdin);

        let remaining = capture_stream(reader, OutputStream::Stdout).await?;
        if ready_line.len().saturating_add(remaining.bytes.len()) > OUTPUT_CAPTURE_LIMIT {
            return Err(ProcessFailureKind::StdoutOverflow);
        }
        ready_line.extend_from_slice(&remaining.bytes);
        Ok(StreamCapture { bytes: ready_line })
    };
    let stderr_future = capture_stream(stderr, OutputStream::Stderr);
    let (stdout, stderr) = future::zip(stdout_future, stderr_future).await;
    Ok((stdout?, stderr?))
}

enum ProcessEvent {
    Exited(Result<i32, ()>),
    Output(Result<(StreamCapture, StreamCapture), ProcessFailureKind>),
    TimedOut,
    Cancelled,
}

/// Poll process output, exit status, and deadline in their established
/// precedence order. Keeping the arbitration here lets unit tests supply
/// deterministic futures while the production loop uses the same decision
/// path.
fn poll_process_event<O, S, T>(
    context: &mut Context<'_>,
    mut output_future: Pin<&mut O>,
    sampled_status: &mut Option<Result<i32, ()>>,
    mut status_future: Pin<&mut S>,
    mut deadline_signal: Pin<&mut T>,
    map_status: impl FnOnce(S::Output) -> Result<i32, ()>,
) -> Poll<ProcessEvent>
where
    O: Future<Output = Result<(StreamCapture, StreamCapture), ProcessFailureKind>>,
    S: Future + ?Sized,
    T: Future,
{
    if let Poll::Ready(result) = output_future.as_mut().poll(context) {
        return Poll::Ready(ProcessEvent::Output(result));
    }
    if let Some(result) = sampled_status.take() {
        return Poll::Ready(ProcessEvent::Exited(result));
    }
    if let Poll::Ready(result) = status_future.as_mut().poll(context) {
        return Poll::Ready(ProcessEvent::Exited(map_status(result)));
    }
    if deadline_signal.as_mut().poll(context).is_ready() {
        return Poll::Ready(ProcessEvent::TimedOut);
    }
    Poll::Pending
}

enum SettledOutput {
    Complete(Result<(StreamCapture, StreamCapture), ProcessFailureKind>),
    TimedOut,
}

enum SettledStatus {
    Complete(Result<i32, ()>),
    TimedOut,
}

async fn settle_output(
    mut output_future: Pin<
        Box<impl Future<Output = Result<(StreamCapture, StreamCapture), ProcessFailureKind>>>,
    >,
) -> SettledOutput {
    let mut timer = Box::pin(Timer::after(CLEANUP_TIMEOUT));
    poll_fn(|context| {
        if let Poll::Ready(result) = output_future.as_mut().poll(context) {
            return Poll::Ready(SettledOutput::Complete(result));
        }
        if timer.as_mut().poll(context).is_ready() {
            return Poll::Ready(SettledOutput::TimedOut);
        }
        Poll::Pending
    })
    .await
}

async fn settle_status<S>(mut status_future: Pin<Box<S>>) -> SettledStatus
where
    S: Future<Output = io::Result<ExitStatus>> + ?Sized,
{
    let mut timer = Box::pin(Timer::after(CLEANUP_TIMEOUT));
    poll_fn(|context| {
        if let Poll::Ready(result) = status_future.as_mut().poll(context) {
            return Poll::Ready(SettledStatus::Complete(
                result
                    .map(|status| status.code().unwrap_or(-1))
                    .map_err(|_| ()),
            ));
        }
        if timer.as_mut().poll(context).is_ready() {
            return Poll::Ready(SettledStatus::TimedOut);
        }
        Poll::Pending
    })
    .await
}

pub(super) enum ProcessStdin {
    Null,
    #[allow(dead_code)]
    Piped,
    File(File),
}

#[cfg(not(windows))]
type OwnedProcessStdin = ChildStdin;
#[cfg(windows)]
type OwnedProcessStdin = windows_process::WindowsPipeWriter;
#[cfg(not(windows))]
type OwnedProcessStdout = ChildStdout;
#[cfg(windows)]
type OwnedProcessStdout = windows_process::WindowsPipeReader;
#[cfg(not(windows))]
type OwnedProcessStderr = ChildStderr;
#[cfg(windows)]
type OwnedProcessStderr = windows_process::WindowsPipeReader;

struct SpawnedOwnedProcess {
    child: OwnedProcessChild,
    // The test and optional helper protocol drivers consume this pipe.
    #[allow(dead_code)]
    stdin: Option<OwnedProcessStdin>,
    stdout: Option<OwnedProcessStdout>,
    stderr: Option<OwnedProcessStderr>,
}

#[cfg(not(windows))]
struct OwnedProcessChild {
    child: Child,
    #[cfg(unix)]
    group: libc::pid_t,
    #[cfg(unix)]
    may_signal_group: bool,
}
#[cfg(windows)]
struct OwnedProcessChild(windows_process::WindowsChild);

#[cfg(unix)]
impl Drop for OwnedProcessChild {
    fn drop(&mut self) {
        if self.may_signal_group {
            let _ = self.signal_group(libc::SIGKILL);
        }
    }
}

impl OwnedProcessChild {
    fn try_status(&mut self) -> io::Result<Option<ExitStatus>> {
        #[cfg(windows)]
        return self.0.try_status();
        #[cfg(not(windows))]
        {
            let status = self.child.try_status();
            #[cfg(unix)]
            if !matches!(status, Ok(None)) {
                self.may_signal_group = false;
            }
            status
        }
    }

    #[cfg(unix)]
    fn signal_group(&self, signal: libc::c_int) -> io::Result<()> {
        if !self.may_signal_group {
            return Err(io::Error::other(
                "the process group leader was already collected",
            ));
        }
        // The live or unreaped child pins the positive PGID until it is collected.
        let result = unsafe { libc::kill(-self.group, signal) };
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(error)
        }
    }

    #[cfg(unix)]
    fn leader_has_exited(&self) -> io::Result<bool> {
        // WNOWAIT leaves the exact leader unreaped, so its PID still pins the
        // group while we terminate descendants before collecting its status.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let status = unsafe {
            libc::waitid(
                libc::P_PID,
                self.group as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if status != 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(error);
        }
        Ok(unsafe { info.si_pid() } == self.group)
    }

    fn kill(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        return self.signal_group(libc::SIGKILL);
        #[cfg(windows)]
        return self.0.kill();
        #[cfg(not(any(unix, windows)))]
        self.child.kill()
    }

    fn status(&mut self) -> Pin<Box<dyn Future<Output = io::Result<ExitStatus>> + '_>> {
        #[cfg(windows)]
        return Box::pin(self.0.status());
        #[cfg(unix)]
        return Box::pin(async {
            while self.may_signal_group {
                match self.leader_has_exited() {
                    Ok(false) => Timer::after(Duration::from_millis(10)).await,
                    Ok(true) => {
                        let _ = self.signal_group(libc::SIGKILL);
                        break;
                    }
                    Err(error) => {
                        // A failed waitid observation alone says nothing about
                        // ownership. Signal only if the exact child can still
                        // be observed running without collecting its status.
                        if matches!(self.child.try_status(), Ok(None)) {
                            let _ = self.signal_group(libc::SIGKILL);
                        }
                        self.may_signal_group = false;
                        return Err(error);
                    }
                };
            }
            self.may_signal_group = false;
            self.child.status().await
        });
        #[cfg(not(any(unix, windows)))]
        Box::pin(self.child.status())
    }

    fn local_tree_is_empty(&self) -> bool {
        #[cfg(unix)]
        return !process_group_exists(self.group);
        #[cfg(windows)]
        return self.0.job_is_empty().unwrap_or(false);
        #[cfg(not(any(unix, windows)))]
        false
    }
}

#[cfg(windows)]
fn spawn_owned_process(
    program: &str,
    args: &[String],
    stdin: ProcessStdin,
) -> io::Result<SpawnedOwnedProcess> {
    let parts = windows_process::spawn(program, args, stdin)?;
    Ok(SpawnedOwnedProcess {
        child: OwnedProcessChild(parts.child),
        stdin: parts.stdin,
        stdout: Some(parts.stdout),
        stderr: Some(parts.stderr),
    })
}

#[cfg(not(windows))]
fn spawn_owned_process(
    program: &str,
    args: &[String],
    stdin: ProcessStdin,
) -> io::Result<SpawnedOwnedProcess> {
    let stdin = match stdin {
        ProcessStdin::Null => Stdio::null(),
        ProcessStdin::Piped => Stdio::piped(),
        ProcessStdin::File(file) => Stdio::from(file),
    };
    let mut command = std::process::Command::new(program);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = Command::from(command)
        .args(args)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    #[cfg(unix)]
    let group = libc::pid_t::try_from(child.id())
        .ok()
        .filter(|pid| *pid > 0)
        .ok_or_else(|| {
            let _ = cleanup_child(&mut child, ProcessFailureKind::Spawn);
            io::Error::other("owned child did not have a positive group identity")
        })?;
    Ok(SpawnedOwnedProcess {
        stdin: child.stdin.take(),
        stdout: child.stdout.take(),
        stderr: child.stderr.take(),
        child: OwnedProcessChild {
            child,
            #[cfg(unix)]
            group,
            #[cfg(unix)]
            may_signal_group: true,
        },
    })
}

fn cleanup_child(child: &mut Child, primary: ProcessFailureKind) -> OwnedProcessError {
    let already_reaped = child.try_status().ok().flatten().is_some();
    let reaped = if already_reaped {
        true
    } else {
        let _ = child.kill();
        if child.try_status().ok().flatten().is_some() {
            true
        } else {
            block_on(async {
                future::race(async { child.status().await.is_ok() }, async {
                    Timer::after(CLEANUP_TIMEOUT).await;
                    false
                })
                .await
            })
        }
    };
    OwnedProcessError::new(
        primary,
        if reaped {
            ProcessCleanup::Confirmed
        } else {
            ProcessCleanup::Uncertain
        },
    )
}

fn cleanup_owned_process_child(
    child: &mut OwnedProcessChild,
    primary: ProcessFailureKind,
) -> OwnedProcessError {
    // Signal before any wait that could release the Unix group leader's PID.
    let _ = child.kill();
    let already_reaped = child.try_status().ok().flatten().is_some();
    let reaped = if already_reaped {
        true
    } else {
        if child.try_status().ok().flatten().is_some() {
            true
        } else {
            block_on(async {
                future::race(async { child.status().await.is_ok() }, async {
                    Timer::after(CLEANUP_TIMEOUT).await;
                    false
                })
                .await
            })
        }
    };
    OwnedProcessError::new(
        primary,
        if reaped && block_on(wait_for_local_tree_exit(child)) {
            ProcessCleanup::Confirmed
        } else {
            ProcessCleanup::Uncertain
        },
    )
}

async fn wait_for_local_tree_exit(child: &OwnedProcessChild) -> bool {
    let deadline = Instant::now() + CLEANUP_TIMEOUT;
    while !child.local_tree_is_empty() {
        if Instant::now() >= deadline {
            return false;
        }
        Timer::after(Duration::from_millis(10)).await;
    }
    true
}

fn completed_output(
    status_code: i32,
    stdout: StreamCapture,
    stderr: StreamCapture,
    local_tree_exited: bool,
) -> Result<CapturedProcessOutput, OwnedProcessError> {
    if !local_tree_exited {
        return Err(OwnedProcessError::new(
            ProcessFailureKind::DescendantsRemain,
            ProcessCleanup::Uncertain,
        ));
    }
    Ok(CapturedProcessOutput {
        status_code: Some(status_code),
        stdout: stdout.bytes,
        stderr: stderr.bytes,
    })
}

async fn run_child<Stdout, Stderr>(
    child: OwnedProcessChild,
    stdout: Stdout,
    stderr: Stderr,
    deadline: Duration,
    observation: Option<OwnedProcessObservationContext>,
    cancellation: Option<&crate::engine::CancellationToken>,
) -> Result<CapturedProcessOutput, OwnedProcessError>
where
    Stdout: AsyncRead + Unpin,
    Stderr: AsyncRead + Unpin,
{
    // Capture the wall observation adjacent to the authoritative monotonic
    // start so DeadlineClockStarted.at correlates with actual timer-basis
    // construction rather than later observer installation.
    let start_wall = SystemTime::now();
    let deadline_clock_start = Instant::now();
    let deadline_basis = deadline_basis(deadline_clock_start, start_wall, deadline);
    let timer = deadline_basis.map_or_else(Timer::never, |basis| Timer::at(basis.deadline_at));
    if let Some(observation) = observation.as_ref() {
        observation.install_deadline_basis(deadline_basis);
    }
    run_child_with_deadline_signal(
        child,
        stdout,
        stderr,
        timer,
        Some(deadline),
        observation,
        cancellation,
    )
    .await
}

async fn run_child_with_deadline_signal<D, Stdout, Stderr>(
    child: OwnedProcessChild,
    stdout: Stdout,
    stderr: Stderr,
    deadline_signal: D,
    deadline: Option<Duration>,
    observation: Option<OwnedProcessObservationContext>,
    cancellation: Option<&crate::engine::CancellationToken>,
) -> Result<CapturedProcessOutput, OwnedProcessError>
where
    D: Future,
    Stdout: AsyncRead + Unpin,
    Stderr: AsyncRead + Unpin,
{
    run_child_with_output_future(
        child,
        read_streams(stdout, stderr),
        deadline_signal,
        deadline,
        observation,
        cancellation,
    )
    .await
}

async fn run_child_with_output_future<D, O>(
    mut child: OwnedProcessChild,
    output: O,
    deadline_signal: D,
    deadline: Option<Duration>,
    observation: Option<OwnedProcessObservationContext>,
    cancellation: Option<&crate::engine::CancellationToken>,
) -> Result<CapturedProcessOutput, OwnedProcessError>
where
    D: Future,
    O: Future<Output = Result<(StreamCapture, StreamCapture), ProcessFailureKind>>,
{
    let mut status_future = child.status();
    let mut output_future = Box::pin(output);
    let mut timer = Box::pin(deadline_signal);
    let mut sampled_status = None;
    let mut cancellation_poll = Timer::interval(Duration::from_millis(10));

    let event = poll_fn(|context| {
        if let Some(observation) = observation.as_ref() {
            observation.handle.register_owner_waker(context.waker());
            if observation
                .handle
                .take_liveness_request(observation.operation_id)
            {
                match status_future.as_mut().poll(context) {
                    Poll::Ready(result) => {
                        observation.sample_liveness(Some(false));
                        sampled_status = Some(
                            result
                                .map(|status| status.code().unwrap_or(-1))
                                .map_err(|_| ()),
                        );
                    }
                    Poll::Pending => observation.sample_liveness(Some(true)),
                }
            }
        }
        match poll_process_event(
            context,
            output_future.as_mut(),
            &mut sampled_status,
            status_future.as_mut(),
            timer.as_mut(),
            |result| {
                result
                    .map(|status| status.code().unwrap_or(-1))
                    .map_err(|_| ())
            },
        ) {
            Poll::Ready(ProcessEvent::TimedOut) => {
                if let (Some(deadline), Some(observation)) = (deadline, observation.as_ref()) {
                    observation.deadline_reached(deadline);
                }
                Poll::Ready(ProcessEvent::TimedOut)
            }
            Poll::Pending if cancellation.is_some_and(|token| token.is_requested()) => {
                Poll::Ready(ProcessEvent::Cancelled)
            }
            Poll::Pending => {
                if cancellation.is_some() {
                    let _ = Pin::new(&mut cancellation_poll).poll(context);
                }
                Poll::Pending
            }
            other => other,
        }
    })
    .await;

    match event {
        ProcessEvent::Output(result) => {
            drop(output_future);
            match result {
                Err(kind) => {
                    drop(status_future);
                    Err(cleanup_owned_process_child(&mut child, kind))
                }
                Ok((stdout, stderr)) => {
                    drop(timer);
                    let settled_status = if let Some(result) = sampled_status.take() {
                        drop(status_future);
                        SettledStatus::Complete(result)
                    } else {
                        settle_status(status_future).await
                    };
                    match settled_status {
                        SettledStatus::Complete(Ok(status_code)) => completed_output(
                            status_code,
                            stdout,
                            stderr,
                            wait_for_local_tree_exit(&child).await,
                        ),
                        SettledStatus::Complete(Err(())) => Err(cleanup_owned_process_child(
                            &mut child,
                            ProcessFailureKind::Wait,
                        )),
                        SettledStatus::TimedOut => Err(cleanup_owned_process_child(
                            &mut child,
                            ProcessFailureKind::TimedOut,
                        )),
                    }
                }
            }
        }
        ProcessEvent::Exited(result) => {
            drop(status_future);
            match result {
                Err(()) => {
                    drop(output_future);
                    Err(cleanup_owned_process_child(
                        &mut child,
                        ProcessFailureKind::Wait,
                    ))
                }
                Ok(status_code) => match settle_output(output_future).await {
                    SettledOutput::Complete(Ok((stdout, stderr))) => completed_output(
                        status_code,
                        stdout,
                        stderr,
                        wait_for_local_tree_exit(&child).await,
                    ),
                    SettledOutput::Complete(Err(kind)) => {
                        Err(cleanup_owned_process_child(&mut child, kind))
                    }
                    SettledOutput::TimedOut => Err(cleanup_owned_process_child(
                        &mut child,
                        ProcessFailureKind::ReaderJoin,
                    )),
                },
            }
        }
        ProcessEvent::Cancelled => {
            drop(status_future);
            drop(output_future);
            #[cfg(unix)]
            if child.signal_group(libc::SIGTERM).is_ok() {
                Timer::after(Duration::from_millis(250)).await;
            }
            Err(cleanup_owned_process_child(
                &mut child,
                ProcessFailureKind::Cancelled,
            ))
        }
        ProcessEvent::TimedOut => {
            drop(status_future);
            drop(output_future);
            Err(cleanup_owned_process_child(
                &mut child,
                ProcessFailureKind::TimedOut,
            ))
        }
    }
}

#[cfg(test)]
fn run_owned_process_with_deadline(
    program: &str,
    args: &[String],
    deadline: Duration,
    operation: ProcessOperation,
) -> Result<CapturedProcessOutput, OwnedProcessError> {
    run_owned_process_with_deadline_and_observer(program, args, deadline, operation, None)
}

#[cfg(test)]
fn run_owned_process_with_deadline_and_observer(
    program: &str,
    args: &[String],
    deadline: Duration,
    operation: ProcessOperation,
    observer: Option<OwnedProcessObservationHandle>,
) -> Result<CapturedProcessOutput, OwnedProcessError> {
    run_owned_process_with_deadline_and_observer_and_stdin(
        program,
        args,
        deadline,
        operation,
        observer,
        ProcessStdin::Null,
        ProcessRunControl {
            cancellation: None,
            #[cfg(test)]
            controlled_deadline_signal: None,
        },
    )
}

fn run_owned_process_with_deadline_and_observer_and_stdin(
    program: &str,
    args: &[String],
    deadline: Duration,
    operation: ProcessOperation,
    observer: Option<OwnedProcessObservationHandle>,
    stdin: ProcessStdin,
    control: ProcessRunControl<'_>,
) -> Result<CapturedProcessOutput, OwnedProcessError> {
    let SpawnedOwnedProcess {
        mut child,
        stdin: _,
        mut stdout,
        mut stderr,
    } = spawn_owned_process(program, args, stdin).map_err(spawn_failure)?;
    let observation =
        observer.map(|observer| OwnedProcessObservationContext::begin(observer, operation));
    #[cfg(all(test, unix))]
    if let Some(observation) = observation.as_ref() {
        observation
            .handle
            .acknowledge_spawned_pid(observation.operation_id, child.child.id());
    }
    let stdout = match stdout.take() {
        Some(stdout) => stdout,
        None => {
            let error = cleanup_owned_process_child(&mut child, ProcessFailureKind::Spawn);
            if let Some(observation) = observation.as_ref() {
                observation.terminal();
            }
            return Err(error);
        }
    };
    let stderr = match stderr.take() {
        Some(stderr) => stderr,
        None => {
            let error = cleanup_owned_process_child(&mut child, ProcessFailureKind::Spawn);
            if let Some(observation) = observation.as_ref() {
                observation.terminal();
            }
            return Err(error);
        }
    };
    if let Some(observation) = observation.as_ref() {
        observation.mutation_started();
    }
    #[cfg(test)]
    let result = match control.controlled_deadline_signal {
        Some(deadline_signal) => block_on(run_child_with_deadline_signal(
            child,
            stdout,
            stderr,
            deadline_signal,
            None,
            observation.clone(),
            control.cancellation,
        )),
        None => block_on(run_child(
            child,
            stdout,
            stderr,
            deadline,
            observation.clone(),
            control.cancellation,
        )),
    };
    #[cfg(not(test))]
    let result = block_on(run_child(
        child,
        stdout,
        stderr,
        deadline,
        observation.clone(),
        control.cancellation,
    ));
    if let Some(observation) = observation.as_ref() {
        observation.terminal();
    }
    result
}

#[cfg(test)]
/// Run an owned child with an injected deadline future for timer tests.
fn run_owned_process_with_deadline_signal<D: Future + 'static>(
    program: &str,
    args: &[String],
    deadline_signal: D,
) -> Result<CapturedProcessOutput, OwnedProcessError> {
    let SpawnedOwnedProcess {
        mut child,
        stdin: _,
        mut stdout,
        mut stderr,
    } = spawn_owned_process(program, args, ProcessStdin::Null).map_err(spawn_failure)?;
    let stdout = stdout
        .take()
        .ok_or_else(|| cleanup_owned_process_child(&mut child, ProcessFailureKind::Spawn))?;
    let stderr = stderr
        .take()
        .ok_or_else(|| cleanup_owned_process_child(&mut child, ProcessFailureKind::Spawn))?;
    block_on(run_child_with_deadline_signal(
        child,
        stdout,
        stderr,
        deadline_signal,
        None,
        None,
        None,
    ))
}

#[cfg(test)]
pub(crate) fn run_owned_process_cancelable(
    program: &str,
    args: &[String],
    cancellation: &crate::engine::CancellationToken,
) -> Result<CapturedProcessOutput, OwnedProcessError> {
    run_owned_process_with_deadline_and_observer_and_stdin(
        program,
        args,
        Duration::from_secs(20),
        ProcessOperation::Probe,
        None,
        ProcessStdin::Null,
        ProcessRunControl {
            cancellation: Some(cancellation),
            controlled_deadline_signal: None,
        },
    )
}

/// Execute one command without a shell and retain explicit ownership until its
/// process and local I/O have reached a bounded terminal lifecycle result.
pub(crate) fn run_owned_process(
    program: &str,
    args: &[String],
    operation: ProcessOperation,
) -> Result<CapturedProcessOutput, OwnedProcessError> {
    #[cfg(not(test))]
    let deadline = operation.deadline();
    #[cfg(test)]
    let (deadline, controlled_deadline_signal, controlled_cancellation) =
        process_deadline_for_test(operation);
    #[cfg(test)]
    let cancellation = controlled_cancellation.as_ref();
    #[cfg(not(test))]
    let cancellation = None;
    let control = ProcessRunControl {
        cancellation,
        #[cfg(test)]
        controlled_deadline_signal,
    };
    run_owned_process_with_deadline_and_observer_and_stdin(
        program,
        args,
        deadline,
        operation,
        None,
        ProcessStdin::Null,
        control,
    )
}

/// Run one owned child with a preopened file attached directly to its stdin.
pub(crate) fn run_owned_process_with_stdin_file(
    program: &str,
    args: &[String],
    operation: ProcessOperation,
    stdin: File,
) -> Result<CapturedProcessOutput, OwnedProcessError> {
    #[cfg(not(test))]
    let deadline = operation.deadline();
    #[cfg(test)]
    let (deadline, controlled_deadline_signal, controlled_cancellation) =
        process_deadline_for_test(operation);
    #[cfg(test)]
    let cancellation = controlled_cancellation.as_ref();
    #[cfg(not(test))]
    let cancellation = None;
    let control = ProcessRunControl {
        cancellation,
        #[cfg(test)]
        controlled_deadline_signal,
    };
    run_owned_process_with_deadline_and_observer_and_stdin(
        program,
        args,
        deadline,
        operation,
        None,
        ProcessStdin::File(stdin),
        control,
    )
}

/// Own one child while it waits for READY, persists commit intent, and sends COMMIT.
#[cfg(any(
    test,
    feature = "android-copy-commit-helper",
    restricted_execution_copy_commit_helper
))]
pub(crate) fn run_owned_process_with_ready_commit<F>(
    program: &str,
    args: &[String],
    operation: ProcessOperation,
    expected_ready: &[u8],
    commit_frame: &[u8],
    before_commit: F,
) -> Result<CapturedProcessOutput, OwnedProcessError>
where
    F: FnOnce() -> Result<(), ProcessFailureKind>,
{
    run_owned_process_with_ready_commit_and_observer(
        program,
        args,
        operation,
        expected_ready,
        commit_frame,
        None,
        before_commit,
    )
}

#[cfg(test)]
pub(crate) fn run_owned_process_observed_with_ready_commit<F>(
    program: &str,
    args: &[String],
    operation: ProcessOperation,
    expected_ready: &[u8],
    commit_frame: &[u8],
    observer: OwnedProcessObservationHandle,
    before_commit: F,
) -> Result<CapturedProcessOutput, OwnedProcessError>
where
    F: FnOnce() -> Result<(), ProcessFailureKind>,
{
    run_owned_process_with_ready_commit_and_observer(
        program,
        args,
        operation,
        expected_ready,
        commit_frame,
        Some(observer),
        before_commit,
    )
}

#[cfg(any(
    test,
    feature = "android-copy-commit-helper",
    restricted_execution_copy_commit_helper
))]
fn run_owned_process_with_ready_commit_and_observer<F>(
    program: &str,
    args: &[String],
    operation: ProcessOperation,
    expected_ready: &[u8],
    commit_frame: &[u8],
    observer: Option<OwnedProcessObservationHandle>,
    before_commit: F,
) -> Result<CapturedProcessOutput, OwnedProcessError>
where
    F: FnOnce() -> Result<(), ProcessFailureKind>,
{
    if expected_ready.is_empty()
        || expected_ready.len() > 128
        || !expected_ready.ends_with(b"\n")
        || commit_frame.is_empty()
        || commit_frame.len() > 128
        || !commit_frame.ends_with(b"\n")
    {
        return Err(OwnedProcessError::new(
            ProcessFailureKind::ProtocolReady,
            ProcessCleanup::NotRequired,
        ));
    }

    let SpawnedOwnedProcess {
        mut child,
        mut stdin,
        mut stdout,
        mut stderr,
    } = spawn_owned_process(program, args, ProcessStdin::Piped).map_err(spawn_failure)?;
    let observation =
        observer.map(|observer| OwnedProcessObservationContext::begin(observer, operation));
    let stdin = match stdin.take() {
        Some(stdin) => stdin,
        None => {
            let error = cleanup_owned_process_child(&mut child, ProcessFailureKind::Spawn);
            if let Some(observation) = observation.as_ref() {
                observation.terminal();
            }
            return Err(error);
        }
    };
    let stdout = match stdout.take() {
        Some(stdout) => stdout,
        None => {
            let error = cleanup_owned_process_child(&mut child, ProcessFailureKind::Spawn);
            if let Some(observation) = observation.as_ref() {
                observation.terminal();
            }
            return Err(error);
        }
    };
    let stderr = match stderr.take() {
        Some(stderr) => stderr,
        None => {
            let error = cleanup_owned_process_child(&mut child, ProcessFailureKind::Spawn);
            if let Some(observation) = observation.as_ref() {
                observation.terminal();
            }
            return Err(error);
        }
    };
    if let Some(observation) = observation.as_ref() {
        observation.mutation_started();
    }

    #[cfg(test)]
    let (deadline, controlled_deadline_signal, controlled_cancellation) =
        process_deadline_for_test(operation);
    #[cfg(not(test))]
    let deadline = operation.deadline();
    #[cfg(test)]
    let (timer, deadline_value, deadline_basis) = if controlled_deadline_signal.is_some() {
        (Timer::never(), None, None)
    } else {
        let start_wall = SystemTime::now();
        let deadline_clock_start = Instant::now();
        let deadline_basis = deadline_basis(deadline_clock_start, start_wall, deadline);
        (
            deadline_basis.map_or_else(Timer::never, |basis| Timer::at(basis.deadline_at)),
            Some(deadline),
            deadline_basis,
        )
    };
    #[cfg(not(test))]
    let (timer, deadline_value, deadline_basis) = {
        let start_wall = SystemTime::now();
        let deadline_clock_start = Instant::now();
        let deadline_basis = deadline_basis(deadline_clock_start, start_wall, deadline);
        (
            deadline_basis.map_or_else(Timer::never, |basis| Timer::at(basis.deadline_at)),
            Some(deadline),
            deadline_basis,
        )
    };
    if let Some(observation) = observation.as_ref() {
        observation.install_deadline_basis(deadline_basis);
    }
    let output_future = read_ready_commit_streams(
        stdout,
        stderr,
        stdin,
        expected_ready.to_vec(),
        commit_frame.to_vec(),
        before_commit,
    );
    #[cfg(test)]
    let result = match controlled_deadline_signal {
        Some(deadline_signal) => block_on(run_child_with_output_future(
            child,
            output_future,
            deadline_signal,
            deadline_value,
            observation.clone(),
            controlled_cancellation.as_ref(),
        )),
        None => block_on(run_child_with_output_future(
            child,
            output_future,
            timer,
            deadline_value,
            observation.clone(),
            controlled_cancellation.as_ref(),
        )),
    };
    #[cfg(not(test))]
    let result = block_on(run_child_with_output_future(
        child,
        output_future,
        timer,
        deadline_value,
        observation.clone(),
        None,
    ));
    if let Some(observation) = observation.as_ref() {
        observation.terminal();
    }
    result
}

#[cfg(test)]
pub(crate) fn run_owned_process_observed(
    program: &str,
    args: &[String],
    operation: ProcessOperation,
    observer: OwnedProcessObservationHandle,
) -> Result<CapturedProcessOutput, OwnedProcessError> {
    let (deadline, controlled_deadline_signal, controlled_cancellation) =
        process_deadline_for_test(operation);
    run_owned_process_with_deadline_and_observer_and_stdin(
        program,
        args,
        deadline,
        operation,
        Some(observer),
        ProcessStdin::Null,
        ProcessRunControl {
            cancellation: controlled_cancellation.as_ref(),
            controlled_deadline_signal,
        },
    )
}

#[cfg(test)]
pub(crate) fn run_owned_process_observed_with_stdin_file(
    program: &str,
    args: &[String],
    operation: ProcessOperation,
    observer: OwnedProcessObservationHandle,
    stdin: File,
) -> Result<CapturedProcessOutput, OwnedProcessError> {
    let (deadline, controlled_deadline_signal, controlled_cancellation) =
        process_deadline_for_test(operation);
    run_owned_process_with_deadline_and_observer_and_stdin(
        program,
        args,
        deadline,
        operation,
        Some(observer),
        ProcessStdin::File(stdin),
        ProcessRunControl {
            cancellation: controlled_cancellation.as_ref(),
            controlled_deadline_signal,
        },
    )
}

#[cfg(test)]
fn run_owned_process_observed_for_test(
    program: &str,
    args: &[String],
    deadline: Duration,
    operation: ProcessOperation,
    observer: OwnedProcessObservationHandle,
) -> Result<CapturedProcessOutput, OwnedProcessError> {
    run_owned_process_with_deadline_and_observer(program, args, deadline, operation, Some(observer))
}

#[cfg(test)]
fn run_owned_process_for_test(
    program: &str,
    args: &[String],
    deadline: Duration,
) -> Result<CapturedProcessOutput, OwnedProcessError> {
    run_owned_process_with_deadline(program, args, deadline, ProcessOperation::Probe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn process_group_cleanup_signals_the_configured_child_group() {
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args(["-c", "ps -o pgid= -p $$; exec sleep 60"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let group = isolate_process_group(&mut command)
            .expect("Unix process group isolation should be available");
        let child = Command::from(command)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("the helper process should start");
        let child_id = child.id();
        let mut owned = group.attach_to(child);
        let stdout = owned
            .take_stdout()
            .expect("the helper should have a process-group output pipe");
        let mut group_line = Vec::new();
        block_on(BufReader::new(stdout).read_until(b'\n', &mut group_line))
            .expect("the helper should report its process group");
        let reported_group = std::str::from_utf8(&group_line)
            .expect("the process group should be text")
            .trim()
            .parse::<u32>()
            .expect("the helper should report a numeric process group");
        assert_eq!(reported_group, child_id);
        assert!(
            owned.cleanup(Duration::from_secs(2)),
            "cleanup should terminate and reap the isolated child group"
        );
    }

    #[cfg(unix)]
    #[test]
    fn shared_runner_stops_descendants_when_the_leader_exits_first() {
        let temp = tempfile::tempdir().unwrap();
        let sentinel = temp.path().join("descendant-finished");
        let result = run_owned_process_for_test(
            "/bin/sh",
            &[
                "-c".into(),
                "(sleep 1; : > \"$1\") </dev/null >/dev/null 2>&1 & exit 0".into(),
                "fixture".into(),
                sentinel.to_str().unwrap().into(),
            ],
            Duration::from_secs(5),
        );
        if let Err(error) = result {
            assert_eq!(error.kind, ProcessFailureKind::DescendantsRemain);
            assert_eq!(error.cleanup, ProcessCleanup::Uncertain);
        }
        // Some hosts keep an orphaned zombie in the group until its new
        // parent reaps it. The descendant must never reach the sentinel write.
        std::thread::sleep(Duration::from_millis(1100));
        assert!(!sentinel.exists());
    }

    #[cfg(unix)]
    #[test]
    fn owned_process_can_stream_from_a_preopened_file() {
        use std::io::Write;

        let payload = b"reviewed staged file contents";
        let mut source = tempfile::NamedTempFile::new().unwrap();
        source.write_all(payload).unwrap();
        source.flush().unwrap();

        let output = run_owned_process_with_stdin_file(
            "/bin/cat",
            &[],
            ProcessOperation::DeviceCopy,
            File::open(source.path()).unwrap(),
        )
        .expect("the owned child should read the preopened file");

        assert_eq!(output.stdout, payload);
        assert_eq!(output.status_code, Some(0));
    }

    #[cfg(unix)]
    #[test]
    fn ready_commit_waits_for_persistence_callback_before_sending_commit() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let callback_ran = AtomicBool::new(false);
        let output = run_owned_process_with_ready_commit(
            "/bin/sh",
            &[
                "-c".to_string(),
                "printf 'READY op-42\\n'; IFS= read -r frame; printf 'ACK %s\\n' \"$frame\""
                    .to_string(),
            ],
            ProcessOperation::DeviceCopy,
            b"READY op-42\n",
            b"COMMIT op-42\n",
            || {
                callback_ran.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .expect("the child should receive COMMIT after the durable callback");

        assert!(callback_ran.load(Ordering::SeqCst));
        assert_eq!(output.status_code, Some(0));
        assert_eq!(output.stdout, b"READY op-42\nACK COMMIT op-42\n");
    }

    #[test]
    fn fixed_operation_deadlines_cover_the_exhaustive_inventory() {
        let actual = ProcessOperation::ALL
            .into_iter()
            .map(|operation| (operation, operation.deadline()))
            .collect::<Vec<_>>();
        assert_eq!(
            actual,
            vec![
                (ProcessOperation::Probe, Duration::from_secs(30)),
                (ProcessOperation::Predicate, Duration::from_secs(30)),
                (ProcessOperation::RootPreflight, Duration::from_secs(30)),
                (ProcessOperation::Launch, Duration::from_secs(30)),
                (ProcessOperation::ForceStop, Duration::from_secs(30)),
                (ProcessOperation::ShellMutation, Duration::from_secs(120)),
                (ProcessOperation::Install, Duration::from_secs(300)),
                (ProcessOperation::Push, Duration::from_secs(300)),
                (ProcessOperation::DeviceCopy, Duration::from_secs(300)),
                (ProcessOperation::GenericFallback, Duration::from_secs(300)),
            ]
        );
    }

    #[test]
    fn scoped_deadline_override_is_consumed_once_for_matching_operation() {
        let expected = Duration::from_millis(10);
        let _deadline = arm_test_process_deadline(ProcessOperation::DeviceCopy, expected);

        assert_eq!(
            take_test_process_deadline(ProcessOperation::DeviceCopy),
            Some(expected)
        );
        assert_eq!(
            take_test_process_deadline(ProcessOperation::DeviceCopy),
            None,
            "a matching deadline arm is consumed exactly once"
        );
    }

    #[test]
    fn controlled_deadline_signal_is_consumed_once_for_matching_operation() {
        let (_guard, _sender, _watchdog, consumed, _pending_poll) =
            arm_test_process_deadline_signal(ProcessOperation::DeviceCopy);

        assert!(take_test_process_deadline_override(ProcessOperation::Probe).is_none());
        assert!(consumed.recv_timeout(Duration::from_millis(1)).is_err());

        let selected = take_test_process_deadline_override(ProcessOperation::DeviceCopy)
            .expect("the matching operation should consume its signal arm");
        assert!(matches!(
            selected,
            TestProcessDeadlineOverride::Controlled { .. }
        ));
        consumed
            .recv_timeout(Duration::from_secs(1))
            .expect("the matching operation should acknowledge arm consumption");
        assert!(take_test_process_deadline_override(ProcessOperation::DeviceCopy).is_none());
    }

    #[test]
    fn dropping_controlled_deadline_sender_leaves_signal_pending() {
        let (_guard, sender, _watchdog, consumed, _pending_poll) =
            arm_test_process_deadline_signal(ProcessOperation::DeviceCopy);
        let TestProcessDeadlineOverride::Controlled { mut signal, .. } =
            take_test_process_deadline_override(ProcessOperation::DeviceCopy)
                .expect("the matching operation should consume its signal arm")
        else {
            panic!("the controlled arm should contain a signal future");
        };
        consumed
            .recv_timeout(Duration::from_secs(1))
            .expect("the matching operation should acknowledge arm consumption");

        drop(sender);
        let remains_pending = block_on(poll_fn(|context| {
            Poll::Ready(signal.as_mut().poll(context).is_pending())
        }));
        assert!(
            remains_pending,
            "sender closure must not resolve the deadline as a timeout"
        );
    }

    #[test]
    fn controlled_deadline_watchdog_does_not_resolve_deadline_future() {
        let (_guard, _sender, watchdog, consumed, _pending_poll) =
            arm_test_process_deadline_signal(ProcessOperation::DeviceCopy);
        let TestProcessDeadlineOverride::Controlled { mut signal, .. } =
            take_test_process_deadline_override(ProcessOperation::DeviceCopy)
                .expect("the matching operation should consume its signal arm")
        else {
            panic!("the controlled arm should contain a signal future");
        };
        consumed
            .recv_timeout(Duration::from_secs(1))
            .expect("the matching operation should acknowledge arm consumption");

        let fired = watchdog.signal();
        let remains_pending = block_on(poll_fn(|context| {
            Poll::Ready(signal.as_mut().poll(context).is_pending())
        }));

        assert!(fired, "the cleanup watchdog should activate");
        assert!(
            remains_pending,
            "watchdog cleanup must not resolve the injected deadline future"
        );
    }

    #[test]
    fn controlled_deadline_signal_is_thread_local() {
        let (armed_sender, armed_receiver) = std::sync::mpsc::sync_channel(0);
        let (continue_sender, continue_receiver) = std::sync::mpsc::sync_channel(0);
        let worker = std::thread::spawn(move || {
            let (_guard, _sender, _watchdog, consumed, _pending_poll) =
                arm_test_process_deadline_signal(ProcessOperation::DeviceCopy);
            armed_sender
                .send(())
                .expect("the parent should receive the arm synchronization");
            continue_receiver
                .recv()
                .expect("the parent should release the worker");
            let selected = take_test_process_deadline_override(ProcessOperation::DeviceCopy);
            consumed
                .recv_timeout(Duration::from_secs(1))
                .expect("the worker should acknowledge its own arm consumption");
            matches!(
                selected,
                Some(TestProcessDeadlineOverride::Controlled { .. })
            )
        });

        armed_receiver
            .recv()
            .expect("the worker should arm its own thread-local deadline");
        assert!(take_test_process_deadline_override(ProcessOperation::DeviceCopy).is_none());
        continue_sender
            .send(())
            .expect("the worker should be released to consume its arm");
        assert!(worker.join().expect("worker should finish"));
    }

    #[test]
    fn conflicting_deadline_arms_preserve_the_original_arm() {
        let duration_guard =
            arm_test_process_deadline(ProcessOperation::DeviceCopy, Duration::from_millis(10));
        let conflict = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            arm_test_process_deadline_signal(ProcessOperation::DeviceCopy)
        }));
        assert!(conflict.is_err());
        match take_test_process_deadline_override(ProcessOperation::DeviceCopy) {
            Some(TestProcessDeadlineOverride::Elapsed(deadline)) => {
                assert_eq!(deadline, Duration::from_millis(10));
            }
            _ => panic!("the original duration arm should remain available"),
        }
        drop(duration_guard);

        let (_signal_guard, _sender, _watchdog, consumed, _pending_poll) =
            arm_test_process_deadline_signal(ProcessOperation::DeviceCopy);
        let conflict = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            arm_test_process_deadline(ProcessOperation::DeviceCopy, Duration::from_millis(10))
        }));
        assert!(conflict.is_err());
        assert!(matches!(
            take_test_process_deadline_override(ProcessOperation::DeviceCopy),
            Some(TestProcessDeadlineOverride::Controlled { .. })
        ));
        consumed
            .recv_timeout(Duration::from_secs(1))
            .expect("the original signal arm should remain available");
    }

    #[test]
    fn controlled_deadline_guard_clears_after_unwind() {
        let _ = std::panic::catch_unwind(|| {
            let (_guard, _sender, _watchdog, _consumed, _pending_poll) =
                arm_test_process_deadline_signal(ProcessOperation::DeviceCopy);
            panic!("exercise controlled deadline guard unwinding");
        });

        assert!(take_test_process_deadline_override(ProcessOperation::DeviceCopy).is_none());
    }

    #[test]
    fn scoped_deadline_override_does_not_affect_nonmatching_operation() {
        let expected = Duration::from_millis(10);
        let _deadline = arm_test_process_deadline(ProcessOperation::DeviceCopy, expected);

        assert_eq!(
            take_test_process_deadline(ProcessOperation::Probe),
            None,
            "a nonmatching operation must leave the arm available"
        );
        assert_eq!(
            take_test_process_deadline(ProcessOperation::DeviceCopy),
            Some(expected)
        );
    }

    #[test]
    fn dropping_unused_deadline_override_removes_it() {
        let deadline =
            arm_test_process_deadline(ProcessOperation::DeviceCopy, Duration::from_millis(10));
        drop(deadline);

        assert_eq!(
            take_test_process_deadline(ProcessOperation::DeviceCopy),
            None,
            "dropping an unused guard must clear its thread-local arm"
        );
    }

    #[test]
    fn dropping_unused_controlled_deadline_guard_removes_its_arm() {
        let (guard, _sender, _watchdog, _consumed, _pending_poll) =
            arm_test_process_deadline_signal(ProcessOperation::DeviceCopy);
        drop(guard);

        assert!(take_test_process_deadline_override(ProcessOperation::DeviceCopy).is_none());
    }

    #[test]
    fn deadline_override_is_thread_local() {
        let (armed_sender, armed_receiver) = std::sync::mpsc::sync_channel(0);
        let (continue_sender, continue_receiver) = std::sync::mpsc::sync_channel(0);
        let worker = std::thread::spawn(move || {
            let _deadline =
                arm_test_process_deadline(ProcessOperation::DeviceCopy, Duration::from_millis(10));
            armed_sender
                .send(())
                .expect("the parent should receive the arm synchronization");
            continue_receiver
                .recv()
                .expect("the parent should release the worker");
            take_test_process_deadline(ProcessOperation::DeviceCopy)
        });

        armed_receiver
            .recv()
            .expect("the worker should arm its own thread-local deadline");
        assert_eq!(
            take_test_process_deadline(ProcessOperation::DeviceCopy),
            None,
            "the worker's arm must not be visible on the parent thread"
        );
        continue_sender
            .send(())
            .expect("the worker should be released to consume its arm");
        assert_eq!(
            worker.join().expect("worker should finish"),
            Some(Duration::from_millis(10))
        );
    }

    #[test]
    fn timed_out_process_reports_timeout_with_cleanup_evidence() {
        let executable = std::env::current_exe().expect("test executable should be available");
        let error = run_owned_process_for_test(
            executable
                .to_str()
                .expect("test executable should be utf-8"),
            &[
                "--exact".to_string(),
                "owned_process::tests::timeout_helper".to_string(),
                "--ignored".to_string(),
                "--nocapture".to_string(),
            ],
            Duration::from_millis(100),
        )
        .expect_err("the helper must exceed the test deadline");

        assert_eq!(error.kind, ProcessFailureKind::TimedOut);
        assert!(matches!(
            error.cleanup,
            ProcessCleanup::Confirmed | ProcessCleanup::Uncertain
        ));
    }

    #[test]
    fn completed_process_returns_status_and_bounded_output() {
        let executable = std::env::current_exe().expect("test executable should be available");
        let output = run_owned_process_for_test(
            executable
                .to_str()
                .expect("test executable should be utf-8"),
            &[
                "--exact".to_string(),
                "owned_process::tests::normal_helper".to_string(),
                "--ignored".to_string(),
                "--nocapture".to_string(),
            ],
            Duration::from_secs(2),
        )
        .expect("the helper should complete");

        assert_eq!(output.status_code, Some(0));
        assert!(output
            .stdout
            .windows(b"normal-helper\n".len())
            .any(|window| { window == b"normal-helper\n" }));
        assert!(output.stdout.len() <= OUTPUT_CAPTURE_LIMIT);
        assert!(output.stderr.len() <= OUTPUT_CAPTURE_LIMIT);
    }

    #[test]
    fn output_overflow_is_distinct_from_timeout() {
        let executable = std::env::current_exe().expect("test executable should be available");
        let error = run_owned_process_for_test(
            executable
                .to_str()
                .expect("test executable should be utf-8"),
            &[
                "--exact".to_string(),
                "owned_process::tests::overflow_helper".to_string(),
                "--ignored".to_string(),
                "--nocapture".to_string(),
            ],
            Duration::from_secs(2),
        )
        .expect_err("the helper must exceed the retained output bound");

        assert_eq!(error.kind, ProcessFailureKind::StdoutOverflow);
        assert!(matches!(
            error.cleanup,
            ProcessCleanup::Confirmed | ProcessCleanup::Uncertain
        ));
    }

    #[test]
    fn controlled_elapsed_jump_triggers_timeout_and_reaps_owned_child() {
        let executable = std::env::current_exe().expect("test executable should be available");
        let error = run_owned_process_with_deadline_signal(
            executable
                .to_str()
                .expect("test executable should be utf-8"),
            &[
                "--exact".to_string(),
                "owned_process::tests::timeout_helper".to_string(),
                "--ignored".to_string(),
                "--nocapture".to_string(),
            ],
            ElapsedJumpTimer::default(),
        )
        .expect_err("the simulated elapsed-time jump must trigger the deadline");

        assert_eq!(error.kind, ProcessFailureKind::TimedOut);
        assert!(matches!(
            error.cleanup,
            ProcessCleanup::Confirmed | ProcessCleanup::Uncertain
        ));
    }

    #[test]
    fn deadline_override_clears_after_unwind() {
        let _ = std::panic::catch_unwind(|| {
            let _deadline =
                arm_test_process_deadline(ProcessOperation::DeviceCopy, Duration::from_millis(10));
            panic!("exercise deadline guard unwinding");
        });

        assert_eq!(
            take_test_process_deadline(ProcessOperation::DeviceCopy),
            None,
            "unwinding must drop the guard and clear its thread-local arm"
        );
    }

    #[test]
    fn output_error_precedes_sampled_completion_and_ready_deadline() {
        let mut output_future = Box::pin(future::ready(Err::<(StreamCapture, StreamCapture), _>(
            ProcessFailureKind::StdoutOverflow,
        )));
        let mut sampled_status = Some(Ok(7));
        let mut status_future = Box::pin(future::ready(Ok::<i32, ()>(0)));
        let mut deadline_signal = Box::pin(future::ready(()));

        let event = block_on(poll_fn(|context| {
            poll_process_event(
                context,
                output_future.as_mut(),
                &mut sampled_status,
                status_future.as_mut(),
                deadline_signal.as_mut(),
                |result| result,
            )
        }));

        assert!(matches!(
            event,
            ProcessEvent::Output(Err(ProcessFailureKind::StdoutOverflow))
        ));
    }

    #[test]
    fn process_completion_precedes_a_simultaneously_ready_deadline() {
        let mut output_future = Box::pin(future::pending::<
            Result<(StreamCapture, StreamCapture), ProcessFailureKind>,
        >());
        let mut sampled_status = None;
        let mut status_future = Box::pin(future::ready(Ok::<i32, ()>(23)));
        let mut deadline_signal = Box::pin(future::ready(()));

        let event = block_on(poll_fn(|context| {
            poll_process_event(
                context,
                output_future.as_mut(),
                &mut sampled_status,
                status_future.as_mut(),
                deadline_signal.as_mut(),
                |result| result,
            )
        }));

        assert!(matches!(event, ProcessEvent::Exited(Ok(23))));
    }

    #[test]
    fn timeout_is_selected_only_when_output_and_process_are_pending() {
        let mut output_future = Box::pin(future::pending::<
            Result<(StreamCapture, StreamCapture), ProcessFailureKind>,
        >());
        let mut sampled_status = None;
        let mut status_future = Box::pin(future::pending::<Result<i32, ()>>());
        let mut deadline_signal = Box::pin(future::ready(()));

        let event = block_on(poll_fn(|context| {
            poll_process_event(
                context,
                output_future.as_mut(),
                &mut sampled_status,
                status_future.as_mut(),
                deadline_signal.as_mut(),
                |result| result,
            )
        }));

        assert!(matches!(event, ProcessEvent::TimedOut));
    }

    #[test]
    fn observed_child_preserves_one_identity_and_event_order() {
        let observer = OwnedProcessObservationHandle::default();
        let executable = std::env::current_exe().expect("test executable should be available");
        let worker_observer = observer.clone();
        let worker = std::thread::spawn(move || {
            run_owned_process_observed(
                executable
                    .to_str()
                    .expect("test executable should be utf-8"),
                &[
                    "--exact".to_string(),
                    "owned_process::tests::observed_helper".to_string(),
                    "--ignored".to_string(),
                    "--nocapture".to_string(),
                ],
                ProcessOperation::DeviceCopy,
                worker_observer,
            )
        });

        let operation_id = observer
            .wait_for_mutation(ProcessOperation::DeviceCopy, Duration::from_secs(2))
            .expect("the observed mutation should start");
        observer
            .request_liveness_sample(operation_id)
            .expect("the exact child liveness sample should be requested");
        let sample = observer
            .wait_for_liveness(operation_id, Duration::from_secs(2))
            .expect("the exact child liveness sample should complete");
        assert_eq!(sample.operation_id, operation_id);
        assert_eq!(sample.alive, Some(true));
        assert!(!sample.terminal_reported);

        let result = worker
            .join()
            .expect("observed helper thread should finish")
            .expect("observed helper should complete");
        assert_eq!(result.status_code, Some(0));

        let events = observer.events();
        let matching = events
            .iter()
            .filter(|event| event.operation_id() == operation_id)
            .collect::<Vec<_>>();
        assert_eq!(matching.len(), 6);
        assert!(matches!(
            matching[0],
            OwnedProcessLifecycleEvent::Spawned { .. }
        ));
        assert!(matches!(
            matching[1],
            OwnedProcessLifecycleEvent::MutationStarted { .. }
        ));
        assert!(matches!(
            matching[2],
            OwnedProcessLifecycleEvent::DeadlineClockStarted { .. }
        ));
        assert!(matches!(
            matching[3],
            OwnedProcessLifecycleEvent::LivenessSampled {
                alive: Some(true),
                ..
            }
        ));
        assert!(matches!(
            matching[4],
            OwnedProcessLifecycleEvent::Terminal { .. }
        ));
        assert!(matches!(
            matching[5],
            OwnedProcessLifecycleEvent::DeadlineClockSampled {
                owner_reported: true,
                ..
            }
        ));
        assert!(matching.windows(2).all(|pair| pair[0].at() <= pair[1].at()));
    }

    #[test]
    fn completed_child_cannot_be_sampled_as_alive() {
        let observer = OwnedProcessObservationHandle::default();
        let executable = std::env::current_exe().expect("test executable should be available");
        let output = run_owned_process_observed_for_test(
            executable
                .to_str()
                .expect("test executable should be utf-8"),
            &[
                "--exact".to_string(),
                "owned_process::tests::normal_helper".to_string(),
                "--ignored".to_string(),
                "--nocapture".to_string(),
            ],
            Duration::from_secs(2),
            ProcessOperation::DeviceCopy,
            observer.clone(),
        )
        .expect("the observed helper should complete");
        assert_eq!(output.status_code, Some(0));

        let operation_id = observer
            .wait_for_mutation(ProcessOperation::DeviceCopy, Duration::from_secs(1))
            .expect("the completed mutation should remain observable");
        observer
            .request_liveness_sample(operation_id)
            .expect("the terminal sample should be recorded");
        let sample = observer
            .wait_for_liveness(operation_id, Duration::from_secs(1))
            .expect("the terminal sample should be available");
        assert_eq!(sample.alive, Some(false));
        assert!(sample.terminal_reported);
        assert!(!observer
            .events()
            .iter()
            .any(|event| { matches!(event, OwnedProcessLifecycleEvent::DeadlineReached { .. }) }));
    }

    #[test]
    fn observed_timeout_preserves_cleanup_and_emits_terminal() {
        let observer = OwnedProcessObservationHandle::default();
        let executable = std::env::current_exe().expect("test executable should be available");
        let _deadline =
            arm_test_process_deadline(ProcessOperation::DeviceCopy, Duration::from_millis(100));
        let error = run_owned_process_observed(
            executable
                .to_str()
                .expect("test executable should be utf-8"),
            &[
                "--exact".to_string(),
                "owned_process::tests::timeout_helper".to_string(),
                "--ignored".to_string(),
                "--nocapture".to_string(),
            ],
            ProcessOperation::DeviceCopy,
            observer.clone(),
        )
        .expect_err("the observed helper must exceed the test deadline");

        assert_eq!(error.kind, ProcessFailureKind::TimedOut);
        assert!(matches!(
            error.cleanup,
            ProcessCleanup::Confirmed | ProcessCleanup::Uncertain
        ));
        assert!(observer
            .events()
            .iter()
            .any(|event| matches!(event, OwnedProcessLifecycleEvent::Terminal { .. })));
        let events = observer.events();
        let timeout_index = events
            .iter()
            .position(|event| matches!(event, OwnedProcessLifecycleEvent::DeadlineReached { .. }))
            .expect("the actual timer transition should be observed");
        let terminal_index = events
            .iter()
            .position(|event| matches!(event, OwnedProcessLifecycleEvent::Terminal { .. }))
            .expect("terminal cleanup should be observed");
        assert!(timeout_index < terminal_index);
        assert_eq!(
            events[timeout_index].operation_id(),
            events[terminal_index].operation_id()
        );
    }

    #[test]
    fn observation_debug_output_contains_no_command_or_pid_data() {
        let observer = OwnedProcessObservationHandle::default();
        let executable = std::env::current_exe().expect("test executable should be available");
        let output = run_owned_process_observed_for_test(
            executable
                .to_str()
                .expect("test executable should be utf-8"),
            &[
                "--exact".to_string(),
                "owned_process::tests::normal_helper".to_string(),
                "--ignored".to_string(),
                "--nocapture".to_string(),
            ],
            Duration::from_secs(2),
            ProcessOperation::DeviceCopy,
            observer.clone(),
        )
        .expect("the observed helper should complete");
        assert_eq!(output.status_code, Some(0));

        let debug = format!("{:?}", observer.events()).to_ascii_lowercase();
        assert!(!debug.contains("--exact"));
        assert!(!debug.contains("normal_helper"));
        assert!(!debug.contains("pid"));
    }

    #[test]
    fn deadline_basis_captures_one_exact_start_deadline_pair_and_never_fires_on_overflow() {
        let start = Instant::now();
        let start_wall = SystemTime::now();
        let basis = deadline_basis(start, start_wall, Duration::from_secs(7))
            .expect("a finite deadline must produce an exact basis");
        assert_eq!(basis.start, start);
        assert_eq!(basis.start_wall, start_wall);
        assert_eq!(basis.deadline, Duration::from_secs(7));
        assert_eq!(basis.deadline_at, start + Duration::from_secs(7));
        assert!(
            deadline_basis(Instant::now(), SystemTime::now(), Duration::MAX).is_none(),
            "an overflowing deadline must preserve the never-fire timer fallback"
        );
    }

    #[test]
    fn observed_process_records_one_deadline_clock_basis_and_consistent_samples() {
        let observer = OwnedProcessObservationHandle::default();
        let executable = std::env::current_exe().expect("test executable should be available");
        let worker_observer = observer.clone();
        let worker = std::thread::spawn(move || {
            run_owned_process_observed(
                executable
                    .to_str()
                    .expect("test executable should be utf-8"),
                &[
                    "--exact".to_string(),
                    "owned_process::tests::observed_helper".to_string(),
                    "--ignored".to_string(),
                    "--nocapture".to_string(),
                ],
                ProcessOperation::DeviceCopy,
                worker_observer,
            )
        });

        let operation_id = observer
            .wait_for_mutation(ProcessOperation::DeviceCopy, Duration::from_secs(2))
            .expect("the observed mutation should start");
        observer
            .request_liveness_sample(operation_id)
            .expect("the exact child liveness sample should be requested");
        observer
            .wait_for_liveness(operation_id, Duration::from_secs(2))
            .expect("the exact child liveness sample should complete");
        observer
            .request_deadline_clock_sample(operation_id)
            .expect("the exact deadline-clock sample should be requested");

        worker
            .join()
            .expect("observed helper thread should finish")
            .expect("observed helper should complete");

        let events = observer.events();
        let starts = events
            .iter()
            .filter_map(|event| match event {
                OwnedProcessLifecycleEvent::DeadlineClockStarted {
                    operation_id: observed,
                    operation,
                    deadline_clock_start_ns,
                    deadline_ns,
                    ..
                } if *observed == operation_id => {
                    Some((*operation, *deadline_clock_start_ns, *deadline_ns))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(starts.len(), 1);
        let (operation, start_ns, deadline_ns) = starts[0];
        assert_eq!(operation, ProcessOperation::DeviceCopy);
        assert_eq!(start_ns, 0, "the run-local origin must be zero");
        assert_eq!(
            deadline_ns,
            u64::try_from(ProcessOperation::DeviceCopy.deadline().as_nanos())
                .expect("the production deadline must fit u64 nanoseconds")
        );

        let samples = events
            .iter()
            .filter_map(|event| match event {
                OwnedProcessLifecycleEvent::DeadlineClockSampled {
                    operation_id: observed,
                    deadline_clock_ns,
                    remaining_ns,
                    deadline_reached,
                    owner_reported,
                    ..
                } if *observed == operation_id => Some((
                    *deadline_clock_ns,
                    *remaining_ns,
                    *deadline_reached,
                    *owner_reported,
                )),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            samples.len() >= 2,
            "a requested and an owner terminal sample are required"
        );
        let requested = samples
            .iter()
            .find(|(_, _, _, owner_reported)| !*owner_reported)
            .expect("a watcher-requested sample must be recorded");
        let terminal = samples
            .iter()
            .find(|(_, _, _, owner_reported)| *owner_reported)
            .expect("an owner terminal sample must be recorded");
        assert!(
            requested.0 <= terminal.0,
            "both samples must advance on the same exact deadline basis"
        );
        assert!(
            requested.1 >= terminal.1,
            "remaining budget must be non-increasing while the observed clock advances"
        );
        assert!(
            !terminal.2,
            "a completed child must not claim the deadline was reached"
        );
    }

    #[test]
    fn deadline_clock_sample_survives_owner_terminal_for_the_post_wake_race() {
        let observer = OwnedProcessObservationHandle::default();
        let executable = std::env::current_exe().expect("test executable should be available");
        let _deadline =
            arm_test_process_deadline(ProcessOperation::DeviceCopy, Duration::from_millis(100));
        let error = run_owned_process_observed(
            executable
                .to_str()
                .expect("test executable should be utf-8"),
            &[
                "--exact".to_string(),
                "owned_process::tests::timeout_helper".to_string(),
                "--ignored".to_string(),
                "--nocapture".to_string(),
            ],
            ProcessOperation::DeviceCopy,
            observer.clone(),
        )
        .expect_err("the observed helper must exceed the test deadline");
        assert_eq!(error.kind, ProcessFailureKind::TimedOut);

        let operation_id = observer
            .events()
            .iter()
            .find_map(|event| match event {
                OwnedProcessLifecycleEvent::DeadlineClockStarted { operation_id, .. } => {
                    Some(*operation_id)
                }
                _ => None,
            })
            .expect("a deadline-clock basis should have been installed");
        observer
            .request_deadline_clock_sample(operation_id)
            .expect("a post-terminal sample must still derive from the retained exact basis");

        let events = observer.events();
        let terminal_index = events
            .iter()
            .position(|event| matches!(event, OwnedProcessLifecycleEvent::Terminal { .. }))
            .expect("the owner terminal event must be recorded");
        let sample_index = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    OwnedProcessLifecycleEvent::DeadlineClockSampled {
                        owner_reported: false,
                        ..
                    }
                )
            })
            .expect("the post-terminal requested sample must be recorded");
        assert!(
            terminal_index < sample_index,
            "the retained basis must allow sampling after the owner terminal"
        );
        let (clock_ns, reached) = match &events[sample_index] {
            OwnedProcessLifecycleEvent::DeadlineClockSampled {
                deadline_clock_ns,
                deadline_reached,
                ..
            } => (*deadline_clock_ns, *deadline_reached),
            _ => unreachable!("sample_index must select a sampled event"),
        };
        assert!(
            clock_ns >= 100_000_000,
            "the post-terminal sample must be at or past the deadline"
        );
        assert!(
            reached,
            "the post-terminal sample must observe the deadline as reached"
        );
    }

    #[test]
    fn observed_process_completion_returns_success_and_records_terminal_deadline_sample() {
        let observer = OwnedProcessObservationHandle::default();
        let executable = std::env::current_exe().expect("test executable should be available");
        let output = run_owned_process_observed_for_test(
            executable
                .to_str()
                .expect("test executable should be utf-8"),
            &[
                "--exact".to_string(),
                "owned_process::tests::normal_helper".to_string(),
                "--ignored".to_string(),
                "--nocapture".to_string(),
            ],
            Duration::from_secs(2),
            ProcessOperation::DeviceCopy,
            observer.clone(),
        )
        .expect("normal helper should complete within the test deadline");
        assert_eq!(output.status_code, Some(0));
        assert!(
            !observer
                .events()
                .iter()
                .any(|event| matches!(event, OwnedProcessLifecycleEvent::DeadlineReached { .. })),
            "completion observed by the owner before the timer must win without a deadline event"
        );
        assert!(
            observer.events().iter().any(|event| {
                matches!(
                    event,
                    OwnedProcessLifecycleEvent::DeadlineClockSampled {
                        owner_reported: true,
                        ..
                    }
                )
            }),
            "the owner terminal deadline-clock sample must be recorded"
        );
    }

    #[test]
    fn observed_timeout_records_owner_deadline_and_terminal_clock_sample() {
        let observer = OwnedProcessObservationHandle::default();
        let executable = std::env::current_exe().expect("test executable should be available");
        let _deadline =
            arm_test_process_deadline(ProcessOperation::DeviceCopy, Duration::from_millis(100));
        let error = run_owned_process_observed(
            executable
                .to_str()
                .expect("test executable should be utf-8"),
            &[
                "--exact".to_string(),
                "owned_process::tests::timeout_helper".to_string(),
                "--ignored".to_string(),
                "--nocapture".to_string(),
            ],
            ProcessOperation::DeviceCopy,
            observer.clone(),
        )
        .expect_err("the observed helper must exceed the test deadline");
        assert_eq!(error.kind, ProcessFailureKind::TimedOut);

        let events = observer.events();
        let deadline_index = events
            .iter()
            .position(|event| matches!(event, OwnedProcessLifecycleEvent::DeadlineReached { .. }))
            .expect("the owner-recorded deadline event must be present");
        let terminal_sample_index = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    OwnedProcessLifecycleEvent::DeadlineClockSampled {
                        owner_reported: true,
                        ..
                    }
                )
            })
            .expect("the owner terminal deadline-clock sample must be present");
        let terminal_index = events
            .iter()
            .position(|event| matches!(event, OwnedProcessLifecycleEvent::Terminal { .. }))
            .expect("the terminal event must be present");
        assert!(
            deadline_index < terminal_index,
            "DeadlineReached must precede terminal cleanup"
        );
        let (clock_ns, reached) = match &events[terminal_sample_index] {
            OwnedProcessLifecycleEvent::DeadlineClockSampled {
                deadline_clock_ns,
                deadline_reached,
                ..
            } => (*deadline_clock_ns, *deadline_reached),
            _ => unreachable!("terminal_sample_index must select a sampled event"),
        };
        assert!(
            clock_ns >= 100_000_000,
            "the timeout terminal sample must be at or past the deadline"
        );
        assert!(
            reached,
            "the timeout terminal sample must observe the deadline as reached"
        );
    }

    #[test]
    fn deadline_clock_sample_without_an_exact_basis_is_rejected() {
        let observer = OwnedProcessObservationHandle::default();
        let error = observer
            .request_deadline_clock_sample(OwnedProcessOperationId::from_raw_for_test(1))
            .expect_err("a sample without the exact shared deadline basis must be rejected");
        assert!(
            error.contains("basis"),
            "the rejection must name the missing exact basis: {error}"
        );
    }

    #[test]
    fn deadline_clock_sample_request_publishes_exactly_one_event() {
        let observer = OwnedProcessObservationHandle::default();
        let operation_id = OwnedProcessOperationId::from_raw_for_test(510);
        observer.record(OwnedProcessLifecycleEvent::Spawned {
            operation_id,
            operation: ProcessOperation::DeviceCopy,
            at: SystemTime::now(),
        });
        let basis = deadline_basis(Instant::now(), SystemTime::now(), Duration::from_secs(120))
            .expect("a finite deadline must produce a basis");
        observer.install_deadline_basis(operation_id, ProcessOperation::DeviceCopy, Some(basis));
        observer
            .request_deadline_clock_sample(operation_id)
            .expect("a sample with an exact basis must publish");
        let samples = observer
            .events()
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    OwnedProcessLifecycleEvent::DeadlineClockSampled {
                        owner_reported: false,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(
            samples, 1,
            "one successful sampling request must publish exactly one sampled event"
        );
    }

    #[test]
    fn deadline_clock_sample_pairs_wall_and_monotonic_values_at_one_sampling_point() {
        let observer = OwnedProcessObservationHandle::default();
        let operation_id = OwnedProcessOperationId::from_raw_for_test(511);
        observer.record(OwnedProcessLifecycleEvent::Spawned {
            operation_id,
            operation: ProcessOperation::DeviceCopy,
            at: SystemTime::now(),
        });
        let start = Instant::now();
        let basis = deadline_basis(start, SystemTime::now(), Duration::from_secs(120))
            .expect("a finite deadline must produce a basis");
        observer.install_deadline_basis(operation_id, ProcessOperation::DeviceCopy, Some(basis));
        let wall_before = SystemTime::now();
        let instant_before = Instant::now();
        observer
            .request_deadline_clock_sample(operation_id)
            .expect("a sample with an exact basis must publish");
        let wall_after = SystemTime::now();
        let instant_after = Instant::now();
        let (at, deadline_clock_ns) = observer
            .events()
            .iter()
            .find_map(|event| match event {
                OwnedProcessLifecycleEvent::DeadlineClockSampled {
                    operation_id: observed,
                    at,
                    deadline_clock_ns,
                    ..
                } if *observed == operation_id => Some((*at, *deadline_clock_ns)),
                _ => None,
            })
            .expect("the sampling request must publish its event");
        assert!(
            wall_before <= at && at <= wall_after,
            "the published wall timestamp must fall inside the sampling operation"
        );
        let ns_before = u64::try_from(instant_before.duration_since(start).as_nanos())
            .expect("bounded elapsed nanoseconds");
        let ns_after = u64::try_from(instant_after.duration_since(start).as_nanos())
            .expect("bounded elapsed nanoseconds");
        assert!(
            ns_before <= deadline_clock_ns && deadline_clock_ns <= ns_after,
            "the published monotonic value must fall inside the same sampling operation"
        );
    }

    #[test]
    fn deadline_clock_sample_with_unavailable_state_fails_closed() {
        let observer = OwnedProcessObservationHandle::default();
        let operation_id = OwnedProcessOperationId::from_raw_for_test(512);
        observer.record(OwnedProcessLifecycleEvent::Spawned {
            operation_id,
            operation: ProcessOperation::DeviceCopy,
            at: SystemTime::now(),
        });
        let basis = deadline_basis(Instant::now(), SystemTime::now(), Duration::from_secs(120))
            .expect("a finite deadline must produce a basis");
        observer.install_deadline_basis(operation_id, ProcessOperation::DeviceCopy, Some(basis));
        let _ = std::panic::catch_unwind(|| {
            let _guard = observer
                .state
                .lock()
                .expect("state should lock for poisoning");
            panic!("poison the observation state");
        });
        let error = observer
            .request_deadline_clock_sample(operation_id)
            .expect_err("a poisoned observation state must not report sampling success");
        assert!(
            error.contains("unavailable"),
            "the rejection must name the unavailable state: {error}"
        );
        assert_eq!(
            observer
                .events()
                .iter()
                .filter(|event| {
                    matches!(
                        event,
                        OwnedProcessLifecycleEvent::DeadlineClockSampled {
                            owner_reported: false,
                            ..
                        }
                    )
                })
                .count(),
            0,
            "a failed sampling request must not publish a sample"
        );
    }

    #[test]
    fn deadline_clock_started_at_uses_the_retained_basis_wall_observation() {
        let observer = OwnedProcessObservationHandle::default();
        let operation_id = OwnedProcessOperationId::from_raw_for_test(513);
        let start_wall = SystemTime::now();
        let start = Instant::now();
        let basis = deadline_basis(start, start_wall, Duration::from_secs(120))
            .expect("a finite deadline must produce a basis");
        // Deliberately separate basis construction from observer installation
        // so a later SystemTime::now() inside install would be distinguishable.
        std::thread::sleep(Duration::from_millis(25));
        observer.install_deadline_basis(operation_id, ProcessOperation::DeviceCopy, Some(basis));
        let (origin_ns, deadline_ns, at) = observer
            .events()
            .iter()
            .find_map(|event| match event {
                OwnedProcessLifecycleEvent::DeadlineClockStarted {
                    operation_id: observed,
                    deadline_clock_start_ns,
                    deadline_ns,
                    at,
                    ..
                } if *observed == operation_id => {
                    Some((*deadline_clock_start_ns, *deadline_ns, *at))
                }
                _ => None,
            })
            .expect("the clock start event must be published");
        assert_eq!(
            at, start_wall,
            "DeadlineClockStarted.at must be the wall observation retained with basis construction"
        );
        assert_eq!(
            origin_ns, 0,
            "the run-local monotonic origin must remain zero"
        );
        assert_eq!(
            deadline_ns,
            u64::try_from(Duration::from_secs(120).as_nanos())
                .expect("the deadline must fit u64 nanoseconds")
        );
    }

    #[test]
    fn poisoned_observation_state_does_not_alter_the_owned_process_result() {
        let observer = OwnedProcessObservationHandle::default();
        let _ = std::panic::catch_unwind(|| {
            let _guard = observer
                .state
                .lock()
                .expect("state should lock for poisoning");
            panic!("poison the observation state");
        });
        let executable = std::env::current_exe().expect("test executable should be available");
        let output = run_owned_process_observed_for_test(
            executable
                .to_str()
                .expect("test executable should be utf-8"),
            &[
                "--exact".to_string(),
                "owned_process::tests::normal_helper".to_string(),
                "--ignored".to_string(),
                "--nocapture".to_string(),
            ],
            Duration::from_secs(2),
            ProcessOperation::DeviceCopy,
            observer.clone(),
        )
        .expect("a poisoned observer must never replace the owned-process result");
        assert_eq!(output.status_code, Some(0));
    }

    #[derive(Default)]
    struct ElapsedJumpTimer {
        polled: bool,
    }

    impl Future for ElapsedJumpTimer {
        type Output = ();

        fn poll(
            mut self: Pin<&mut Self>,
            context: &mut std::task::Context<'_>,
        ) -> Poll<Self::Output> {
            if self.polled {
                Poll::Ready(())
            } else {
                self.polled = true;
                context.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }

    #[test]
    #[ignore]
    fn observed_helper() {
        std::thread::sleep(Duration::from_millis(500));
        println!("observed-helper");
    }

    #[test]
    #[ignore]
    fn timeout_helper() {
        std::thread::sleep(Duration::from_secs(60));
    }

    #[test]
    #[ignore]
    fn normal_helper() {
        println!("normal-helper");
    }

    #[test]
    #[ignore]
    fn short_helper() {
        std::thread::sleep(Duration::from_millis(50));
        println!("short-helper");
    }

    #[test]
    #[ignore]
    fn overflow_helper() {
        use std::io::Write;

        let bytes = vec![b'x'; OUTPUT_CAPTURE_LIMIT + 1];
        std::io::stdout()
            .write_all(&bytes)
            .expect("overflow helper output should be writable");
        std::io::stdout()
            .flush()
            .expect("overflow helper output should flush");
        std::thread::sleep(Duration::from_secs(60));
    }
}
