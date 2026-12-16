# Phase 6D.6 Physical Interruption Qualification

**Evidence scope.** Retain the procedures and results below for their
original workflows. They cannot qualify [ADR 0015](../adr/0015-verified-direct-copy-over-ordinary-adb.md). For ordinary ROMs use
the [planned operator procedure](../manual/device-qualification-operator.md)
after cutover and separate approval. No live interruption, storage fill or
recovery exercise is due solely for retired guarantees. Independent device,
lifecycle and release obligations remain open where applicable.

**Owner:** EmuChef proper / Shared Runtime
**Status:** In progress. Accepted passing physical evidence exists for
`cancellation_active`, `cancellation_boundary`, `usb_disconnect_active`,
`usb_disconnect_boundary`, `device_unauthorized`, `identity_stability`,
`root_revocation`, `low_storage`, `operation_timeout`,
`host_sleep_before_deadline`, and `host_sleep_after_deadline`; the two
host-sleep repetitions for each scenario are historical passes limited to the
recorded Pocket S2 Pro build. Earlier qualification notes record passing
backend and Tauri denied-warning Clippy runs under default and real-execution
configurations. Implementation commit `b921eb9e2ec756a055dc864024bea7ee68af5286` passed strict all-target backend Clippy in all 14 hosted Linux, macOS, and Windows feature lanes. Earlier Phase 6D strict all-target Clippy runs failed on baseline (`140c838a`) and its candidate with the same pre-existing diagnostics.
The host-sleep deadline-clock observability seam is no longer structurally blocked.
`identity_replacement` repetitions 1–2 and `ui_smoke_composite` repetitions
1–2 remain missing. `device_offline` remains conditional diagnostic evidence.
The repository-default validator currently stops on a stale checked-in
UI-binding index that is also stale at the clean baseline. A temporary index
under `/tmp` verifies the record disposition without changing the tracked
index. The validator remains authoritative for accepted and missing
repetitions; the historical host-sleep records do not establish current-release
or other-device qualification.

## Contract

Phase 6D.6 closes the remaining interruption-policy slice without introducing
checkpointing, resume, replay, rollback, automatic retry/reconnect, persistent
execution, a public timeout, a new serialized status, or a host sleep plugin.
Real execution remains compile-time gated and disabled in ordinary production
builds. The production path under qualification is a reviewed
`ExecutionPlan` executed by `ExecutorRunner<RealAdbDevice>`.

The ignored harness is fail-closed. It validates the global and phase opt-ins,
one exact scenario, repetition `1` or `2`, one exact selected serial, the
`com.emuchef.fixture` package allowlist, the committed fixture roots, and an
empty test-owned sentinel directory before querying ADB. Root, storage,
authorization-reset, same-serial replacement, and host-sleep cases have extra
opt-ins. The runner lifecycle callback alone is not proof that an active
mutation child is alive. Active interruption records require exact run,
operation, child, spawn, mutation-start, pre-action liveness, action, and
terminal evidence. The harness binds a production-owned observation to the
first reviewed host `Push` and exposes `active-ready` only after sampling the
exact child alive. Same-serial replacement polls successful ADB inventory
observations rather than treating an operator marker as transition evidence.
Authorization qualification runs at a safe boundary: after the first reviewed
operation completes, the operator revokes trust and forces a same-serial
reconnect; the harness requires a real absence interval and a genuine
`unauthorized` row before releasing the second operation. The terminal branch
may be the transport classifier's `device_unauthorized`, or
`device_identity_unverified` when the production pre-operation identity guard
fails first. The identity branch qualifies only with the same independently
measured authorization chronology; generic identity failure cannot be
relabelled. The active-session attempt and the pre-expansion safe-boundary
attempt remain non-passing audit evidence under their exact historical
contracts.
Every operator checkpoint is bounded to ten minutes; a missing, stale,
malformed, or aborted marker is blocked rather than passed.

## Automated contract evidence

The production storage classifier recognizes only bounded completed ADB output
with anchored ENOSPC evidence. It accepts the stable issue code
`device_storage_exhausted` for stdout or stderr and either completed exit code,
while preserving timeout, process/output, transport, identity, and root
precedence. Storage failure enters the existing device fail-stop path: prior
evidence and conservative possible-partial-change reporting remain, later
device/host work remains pending for terminal **Not attempted** projection, the
active execution slot is released, and no deletion, retry, or continuation is
attempted. Tauri projects only:

> The device ran out of storage during execution.

Recovery requires freeing device storage, fresh qualification, a newly
generated and reviewed plan, and a new execution; the old execution cannot
resume.

`executor::adb::controlled_deadline_test_support::mutating_adb_timeout_is_reported_after_child_reaping`
drives the checked ADB runner with a controlled signal on the same thread that
invokes the matching operation. Its FIFO readiness record must name the PID
acknowledged by the owned-process test hook, and the operation-bound liveness
sample must confirm that child alive before the signal is sent. The test
requires confirmed cleanup, a terminal lifecycle event, and an absent child
and process group.
`dropped_deadline_sender_keeps_adb_command_failure_distinct_from_timeout`
closes the sender while the child remains alive, then releases the child to exit
with status 37 and requires checked `CommandFailed` classification.

The deadline arbiter tests retain output-error precedence and completion before
a simultaneously ready deadline: `output_error_precedes_sampled_completion_and_ready_deadline`,
`process_completion_precedes_a_simultaneously_ready_deadline`, and
`timeout_is_selected_only_when_output_and_process_are_pending`. The native
`async_io::Timer` path remains covered by `timed_out_process_reports_timeout_with_cleanup_evidence`,
`process_executor_times_out_and_reaps_a_sleeping_fake_adb_binary`,
`process_executor_times_out_and_reaps_a_fake_preflight_child`, and
`adb_preflight_times_out_and_reaps_a_fake_sleeping_child`. Signal-arm tests
cover one-shot matching, sender abandonment, thread isolation, conflicting
arms, and unwind cleanup. Delayed polling cannot turn a child that already
exited into an active operation or timeout. Production still uses the fixed
`async_io::Timer` deadlines; in particular, `ProcessOperation::DeviceCopy`
remains 300 seconds.

The controlled fixture is one owned shell process. It uses shell built-ins to
write `READY/1/<pid>` to a readiness FIFO, then blocks in `read` on a control
FIFO. It has no polling loop or spawned descendants. The test keeps a parent
handle to the control FIFO open until the checked ADB call returns, so closing
the supervisor's handle cannot make the child exit before deadline arbitration.
The supervisor has a five-second handshake budget after a separately bounded
five-second setup wait. The handshake observes matching arm consumption, the
owned child PID, the matching mutation event, a complete readiness record
naming that PID, and an operation-bound live sample. Partial records, EOF,
oversized or malformed records, startup failure, missing events, or a dead or
terminal child fail the handshake.

On normal completion, `finish` waits up to four seconds for the runner result,
checks terminal and post-terminal liveness events plus OS-level child and
process-group absence, then waits up to one second for the worker to exit before
joining it. If supervision fails or unwinds after the worker starts, `Drop`
signals the independent cancellation watchdog and writes status 39 to the
control FIFO. It waits up to four seconds for the runner result, then up to one
second for the worker to exit. If the spawn event has not supplied a PID, it
waits up to one additional second for that acknowledgment. After worker exit,
an acknowledged child PID and its process group must be absent. Missing startup
or cleanup evidence cannot qualify a timeout. If the worker remains live past
its bound, the test process aborts; the fixture does not block on an unfinished
join handle or detach a live worker. An unstarted worker exits when `Drop`
closes its start channel, with the same one-second worker bound. The worker
catches a runner panic and reports it as a `Panicked` result.

Owned-process cancellation sends SIGTERM, escalates to SIGKILL when needed, and
allows up to two seconds for child reaping and two seconds for local
process-group settlement. A successful timeout requires `TimedOut` with
confirmed cleanup, a terminal lifecycle event, a later `alive: false` sample,
and OS checks showing that both the child PID and its process group are absent.
The failure-path tests
`controlled_adb_readiness_rejects_partial_records_and_premature_eof`,
`controlled_adb_readiness_rejects_malformed_records_and_pid_mismatch`, and
`controlled_adb_supervisor_rejects_missing_child_startup_ack` ensure incomplete
or invalid readiness and missing startup evidence cannot qualify a timeout.

The dropped-sender control uses the same checked ADB runner, `Install`
operation, and fake invocation (`-s reviewed-emulator install -r
fixture.apk`). It uses the same consumed-arm, PID, readiness, and live-child
handshake. After closing the sender, the test waits for the injected deadline
future to acknowledge a poll while remaining pending, then takes another
operation-bound liveness sample. It requires the child to remain alive before
releasing exit status 37. The call must return `CommandFailed` with return code
37. This shows sender closure leaves the deadline pending and the control
result cannot precede the readiness handshake.

Local regression tests also cover cancellation
(`os_signal_requests_engine_cancellation_and_stops_a_controlled_effect`),
identity replacement (`review_rejects_adb_replacement_and_transport_or_fingerprint_changes`),
root revocation (`completed_root_probe_classifies_denied_and_unavailable_as_revoked`;
`root_authority_failure_after_completed_mutation_uses_exact_private_marker`),
and storage classification
(`completed_storage_evidence_is_classified_from_stdout_and_stderr`;
`file_push_uses_writable_dd_fsync_and_classifies_delayed_storage_exhaustion`).
These tests establish local Engine behavior and classification only. The
durable-state tests `a_local_process_exit_cannot_be_used_as_remote_quiescence_evidence`,
`missing_remote_quiescence_keeps_cleanup_unresolved`, and
`a_reviewed_admission_rechecks_state_after_another_operation_becomes_unresolved`
keep remote quiescence separate from local process settlement. None of these
host tests replaces physical evidence. Sidecar loss stays terminal
`runtime_session_lost`/`execution_unavailable`; it never creates a second owner
or an automatic resume path.

## Controlled physical-path harness

`crates/emuchef-rust-backend/src/executor_real_adb_tests/physical_interruption_qualification.rs`
contains one ignored entry point supporting thirteen physical scenarios.
Twelve are mandatory closure cases and `device_offline` is conditional
diagnostic evidence:

- cancellation during an active atomic operation and at a safe boundary;
- USB disconnect during an operation and at a boundary;
- a mandatory safe-boundary authorization-reset/reconnect transition and a
  conditional real-offline transition when a reviewed device-specific procedure
  exists;
- stable identity/reconnect and same-serial replacement (replacement remains
  explicitly unqualified if appropriate hardware is unavailable);
- root revocation between two privileged atomic commands, followed by a
  bounded `cleanup-ready` checkpoint after root authority is restored;
- a physical `operation_timeout` repetition using the exact hard-coded private
  `/dev/zero -> /dev/null` device copy as the reviewed `DeviceCopy` source and
  destination, with a fixed 15-second `#[cfg(test)]` scoped deadline; the exact
  child is sampled alive before the real timer transition, and confirmed
  kill/reap cleanup plus clean run-scope cleanup are required;
- deterministic owned-process timeout regression evidence, which remains
  automated evidence and cannot be promoted by relabeling;
- low storage using only a fixture-owned destination and a one-GiB reserve;
- host sleep before and after the fixed deadline; and
- development-build Tauri/React recovery smoke for cancellation, transport,
  root, storage, and host sleep.

Each mutating attempt begins from clean fixture state, creates a unique
run-scoped fixture directory, and runs under the same RAII guard that owns the
production execution-session slot. Evidence carries unique run, scope,
sentinel, nonce, slot, record path, trace path, canonical record digest, and
trace digest identities; create-new writes prevent overwriting an earlier
attempt. The harness records a terminal step summary and performs bounded
cleanup independently from the operation outcome. The low-storage case proves at least 4 GiB initial free
space (bounded to 5,308,416 KiB so the filler remains safe), creates and
verifies a fixture-owned 1 GiB recovery reserve before its bounded 4 GiB
maximum filler, and leaves 64 MiB of cleanup headroom. The first reviewed copy
uses a generated 128 MiB host fixture payload so the destination receives
genuine ENOSPC without consuming the recovery reserve. Payload, filler,
sentinel, and reserve are removed only within that run scope. Cleanup proves
the reserve and final free capacity were restored; inability to prove ownership
or restoration blocks the repetition.
Raw serials, paths, command output, credentials, and payloads never enter
evidence.

`tools/device-storage-preflight.mjs` provides separate operator preflight support
for devices whose initial free space exceeds the low-storage harness maximum.
Its immutable `phase-6d6-low-storage` profile requires one exact authorized ADB
device and the fixture package, verifies that Downloads and the qualification
destination share the same reported filesystem and mount, and writes only
non-sparse device-local chunks under the marked
`/sdcard/Download/EmuChefStoragePreflight/phase-6d6-low-storage` directory.
Preparation is explicit, resumable, and remeasured after every chunk; status and
dry-run are non-mutating. Cleanup requires the exact marker and recognized
chunk names, removes only that directory, synchronizes the device, and verifies
absence. This allocation is not physical evidence, is not production execution,
and remains outside the harness-owned run scope. It stays in place across both
low-storage repetitions and is removed separately afterward.

ADB offline is normally a transient transport initialization or failure state
rather than a generally controllable physical condition. The harness, schema,
and validator retain full support for truthful offline attempts, but absence of
a reproducible `device → offline → device` procedure does not block closure.
The two USB-disconnect scenarios provide the mandatory active and boundary
physical transport evidence.

## Evidence contract

`docs/testing/phase-6d6/evidence-schema.json` is the strict machine-readable
record contract. `evidence-template.json` is illustrative only and is never
counted as a physical repetition. The dependency-free
`tools/phase-6d6-evidence.mjs` validator checks the authoritative per-scenario
contract, exact gates, expected issue and step/Not-attempted accounting,
partial-change and authority disposition, observable active-slot release,
sentinel chronology/uniqueness, low-storage reserve facts, cleanup ownership,
residual state, sanitization, duplicate repetitions, and matrix completeness.
`tools/phase-6d6-result.mjs` parses the run-local RESULT schema and rejects
missing tests, unauthorized changed files, or a false Phase 6D closure. The
evidence validator intentionally exits successfully with an explicit “valid
but incomplete” result when the evidence directory is empty so CI can verify
the harness without touching ADB. The host-only storage-preflight test exercises
`df` and ADB parsing, profile bounds, chunk planning, ownership, resume,
consumption-delta checks, CLI gates, and exact cleanup scope without touching a
device.

Host-sleep evidence can pass only when it records the deadline clock at start,
before sleep, after wake, and terminal; remaining budget on both sides of the
suspension; wall suspension; tolerance and rationale; phase; terminal outcome;
and host/toolchain facts. Classification is derived from clock advancement and
budget consumption, never from completion or timeout. The harness exposes the
exact owned-process deadline-clock seam and records the clock samples; physical
host-sleep repetitions remain unqualified beyond the recorded Pocket S2 Pro
build. The four accepted historical repetitions do not establish current-release
or other-device qualification. A
transport failure, indeterminate/contradictory timing, or missing marker is
blocked rather than treated as timer evidence. Development-build UI smoke is a
mandatory pair of composite records; each repetition contains cancellation,
transport, root, storage, and host-sleep/runtime-loss subcases with distinct
backend run/trace bindings, sub-run identities, canonical UI-state artifacts,
artifact digests, exact authored projections, and sanitized observations. The
transport subcase must bind to a passing active or boundary USB-disconnect
record; conditional offline evidence cannot satisfy the mandatory UI binding.

The development UI-smoke binding/capture bridge is implemented as a gated
development-only path. The dependency-free validator derives and verifies the
checked-in `docs/testing/phase-6d6/ui-binding-index.json`, which contains only
UI-contract-compatible passing physical bindings plus source and raw
evidence/trace digests; default validation is read-only and explicit
regeneration writes the index only after the base evidence contract passes.
Tauri resolves the repository roots itself and independently verifies the
index self digest, source digests, raw evidence/trace bytes, and the parsed
run/record/trace identities before projecting a fixed terminal report through
the production real-execution projection. React receives only opaque handles
and sanitized labels. Capture writes a canonical create-new `ui_state_capture`
artifact under `docs/testing/phase-6d6/evidence/ui/` bound to the exact backend
run/trace and trusted development-build identity. The application never creates
the operator observation or the final `ui_smoke_composite` record, and no
UI-smoke repetition has been run or counted.
The UI binding is narrower than the accepted evidence set: only the two
accepted `usb_disconnect_active` records with `device_transport_lost` currently
satisfy the mandatory transport UI contract. Passing `usb_disconnect_boundary`
records reporting `device_disconnected` are accepted physical evidence but are
not UI-contract-compatible and remain excluded.

Every genuine attempt must record scenario/repetition, timestamp, commit, host
OS/version/architecture, Platform-Tools revision, sanitized identity and
device facts, root version only for root cases, fixture checksum, exact opt-ins
with the serial redacted, the fixed harness command, preparation/operator
action, observed execution success, the contract snapshot, scenario facts,
sentinel chronology, observed issue code, exact step-state counts, partial-
change possibility, authority invalidation, an observable active-slot release,
cleanup ownership digests/outcome, residual-state result, storage reserve facts
when applicable, outcome, and sanitized notes. Each mandatory case is complete
only after two clean passing records. A failed, skipped, blocked, or absent
mandatory record keeps Phase 6D open. Conditional offline records remain valid
audit evidence but do not affect completeness. Failed or blocked records remain
valid audit evidence when they truthfully report non-clean cleanup or residual
state; they are never counted as passing repetitions.

## Current disposition

Accepted passing physical evidence exists for `cancellation_active`,
`cancellation_boundary`, `usb_disconnect_active`, `usb_disconnect_boundary`,
`device_unauthorized`, `identity_stability`, `root_revocation`, `low_storage`,
`operation_timeout`, and the two host-sleep scenarios, with two historical
repetitions per host-sleep scenario on the recorded Pocket S2 Pro build.
The mandatory matrix and both UI-smoke repetitions remain incomplete:
`identity_replacement` repetitions 1–2 and `ui_smoke_composite` repetitions
1–2 are missing. `device_offline` is conditional diagnostic evidence and may
remain unqualified without blocking closure; any attempted offline record must
still satisfy the full evidence contract. Earlier qualification notes record
passing backend and Tauri `clippy -D warnings` gates under the default and
`real-execution` feature sets at isolated clean `HEAD` (`b8bf14a`), including
resolution of the then-reproduced findings in `adb.rs`, `sidecar.rs`,
`device_qualification.rs`, `execution.rs`, and `commands.rs`. The earlier Phase 6D run found the same pre-existing strict all-target backend Clippy failures on its
clean baseline (`140c838a`) and candidate.
Manual UI-smoke
qualification remains deferred until the required
compatible host-sleep physical binding exists and the operator chooses to
perform that work. Same-serial replacement still requires suitable hardware
or explicit owner acceptance.
Phase 6D remains **In progress**. The remaining manual/physical Phase 6D.6
qualification is deferred by owner decision, not waived; Phase 6E is in
progress for automated qualification foundation work only. Signing,
notarization, packaged-GUI, and release qualification remain outside this
slice.
