# ADR 0015: Verified Direct Copy over ordinary ADB

**Status:** Accepted target. Implementation, cutover and qualification are pending.
This decision supersedes the ordinary content transfer portions of
[ADR 0008](0008-explicit-copy-intents.md) and
[ADR 0014](0014-rust-engine-and-operator-cli-ownership.md).

## Decision and risk

The Rust Engine will copy each reviewed file directly to its final path
with user-provided Platform-Tools. The first scope is ROM Add or Update
Copy on internal shared storage through the in-process Operator CLI.
BIOS, portable SD, destructive modes and other workflows need separate
implementation and qualification. The current restricted ROM route uses
a custom server client, helper and recovery protocol. It cannot qualify
this design. Production execution stays off.

**A failed replacement can destroy the only original.** Before consent,
tell the operator that content may disappear, change, remain incomplete
or become unusable during or after copying. EmuChef makes no content
backup and offers no waiver, rollback or repair. The operator must keep
apps, tools and other hosts from changing the sources, destinations or
their path components, avoid using incomplete files and avoid overlapping
possibly active remote work after interruption. There is no automatic
app stop, device lock, atomic check and write, remote completion guarantee
or promise of persistence through power loss.

Internal shared storage is a primary destination. On the tested KONKR
FUSE parent, no-replace rename to an absent target and the attempted
quarantine move returned `EINVAL`. A requested mode of `0700` became
`2770` and quarantine did not isolate same-UID writes. The experiment
was incomplete. These observations cannot characterize all Android
storage. Requiring a second device payload excludes otherwise viable
replacements near capacity. Pulling originals to the host adds storage,
traffic and recovery complexity. Rejecting shared storage altogether
would exclude the intended use. An unchecked push cannot prove integrity.

## Review and admission

The Engine owns discovery, eligibility, planning, review, admission,
execution, cancellation and results. The CLI supplies typed intent,
guidance, one-use consent, signals and progress. Bind the immutable
regular-file manifest (paths, sizes and SHA-256), selected serial,
observed device and transport facts, current Profile, logical volume,
resolved Setup Location, intent, strategy, exact leaves, presence and
type, required parent creation, potential overwrites and warnings.
Require explicit session selection among competing non-generic Profiles.
Revalidate under account exclusion and at command and file boundaries,
including removable volume continuity. Never redirect or silently rebind.

Use a thin injectable adapter for typed discovery, properties, storage,
directories, push and verification. Resolve the executable deterministically,
reject an invalid explicit path, bind its identity and control environment
and endpoint. Use structured host arguments, bounded and tested Android
shell encoding and strict response parsing. Expose no arbitrary shell.
Inventory may enumerate devices. Every device command, including probes,
uses only `adb -s <serial>` with the exact unambiguous selected serial.
Never select by numeric transport ID or combine selectors. A restarted
server can reuse an ID for another device. Reject missing or duplicate
serials and stop on observed identity or transport drift. The serial
cannot protect against undetectable same-serial substitution or spoofing.

During read-only discovery, exercise required operations where possible.
For instance, hash the three bytes `abc` without a newline on Android.
Require successful status and the exact parsed SHA-256
`ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad`.
Explain missing, denied, malformed or failed capabilities early. Reuse
observations only within the same verified context. Check actual volume,
readable paths and observable access at selection. Do not write probes
or infer future writability from a probe. Block known impossible work.
Use observed capabilities without helper-specific API, ABI, private mode
or rename requirements. No privilege escalation or Profile promotion.

## File effects

1. Process files serially in deterministic dependency order. Resolve
   directory inputs to exact Android leaves before review. Confine
   normalized paths to the chosen root. Check ancestors and leaf, reject
   traversal, links that escape confinement, unsupported names or types,
   ambiguous aliases, case collisions and file/directory conflicts.
   Accept canonical storage aliases only on the same verified volume.
   Create only required reviewed parents and verify type and confinement.
   Never clear conflicts, change permissions or let ADB append a basename
   to an unexpected directory.
2. Recheck native source path, regular type, size and digest against
   review before comparison and immediately before transfer. Reject
   detected changes even if the destination matches the old source.
   Recheck destination presence and type before writing. Reject a new
   leaf, a missing reviewed file or a type change. Replacement permission
   covers the reviewed regular file path even if its bytes changed.
   An absent-path check cannot provide configuration Create's no-clobber
   guarantee.
3. At execution compare an existing file's size, then its device SHA-256
   for equal lengths. Skip a match. Replacement requires either a valid size mismatch or, for equal
   sizes, a successful hash command with a strictly parsed unequal digest.
   Failed, malformed or ambiguous observations never authorize overwrite.
   Refuse a
   push if verification is known to be unavailable. Show available space
   and estimates when obtainable. Missing or low estimates, allocation,
   reclaim and reserve calculations cannot veto an eligible push.
4. Use one ordinary `push` per file. No recursive push, source staging,
   custom stream, pull, temporary payload, parking, rename or cleanup of
   partial content. After success check the exact regular leaf's size
   and SHA-256 computed on Android against the reviewed manifest. Only
   the digest and bounded response need cross back. Verify intended files
   without hashing the whole library. This observation says nothing
   about later changes or emulator access.

| Observation | File result |
| --- | --- |
| Equal size and digest before push | Already Matching |
| Successful push and equal size and digest | Verified |
| Rejected precondition, definite push failure or observed mismatch | Failed |
| Interrupted push without a definitive result or unavailable verification after success | Unverified |
| Failed prerequisite or stopped scheduling | Not Attempted |

Record reasons, dispatch, possible changes and directory effects separately.
A rejected file had no push. Even a failed push may have changed bytes.
Continue independent files after isolated source, permission, verification,
quota or space failures. Skip dependents of a failed directory. Stop on
cancellation, offline or unauthorized device, disconnect, context or
volume loss, uncertain local ownership or any failure that cannot safely
be isolated. A diagnostic string alone cannot establish session health.

Preserve completed results. Report counts and termination independently.
Success requires every intended file Verified or Already Matching and
all other required effects successful. Some successful files with any
unsuccessful requirement give Partial Success. Otherwise report failure
or incomplete work as observed. Bound sensitive details and optional
exports. A crash can leave no result. Never infer no change or reconstruct
success on restart.

Add or Update (`merge`) never targets destination-only entries. Source
wins at reviewed overlaps. Replace Destination (`replace`) replaces only
the selected file or tree. Mirror (`sync`) makes the selected tree match
the source. Neither destructive mode is enabled here. Both require exact
reviewed destination-only deletions, separately reported and revalidated
against the target immediately before deletion. Skip deletion unless all
required transfers verified or matched. No recursive clear, parent or
sibling expansion, or substitution of `push --sync` for Mirror.

## Ownership and interruption

While the Engine is alive, maintain same-account host exclusion across
spawn and handoff until every owned local mutating command has exited
and the Engine has reaped it. Block conflicting work if ownership is
uncertain. Check all applicable outstanding obligations at admission.

After abrupt Engine death, a surviving local client may outlive the
lock and overlap a later operation. A synthetic child that replaced
stdin remained active after the lock became available. This failed the
original crash-exclusion requirement. It shows why an inherited descriptor
cannot guarantee exclusion and establishes nothing about actual ADB
behavior. Lock availability proves neither local exit nor remote
completion or destination integrity.

Support responsive cancellation through discovery, hashing, transfer
and verification. Report phases and available ADB progress, bound output
and use operation-specific limits. A silent hash need not be stalled.
On cancellation, stop scheduling, terminate owned commands and reap
them before releasing exclusion. Never manage the shared ADB server
or tie exclusion to its lifetime. Local exit and readback cannot prove
remote quiescence.

Warn operators that local or remote writes may continue after interruption.
Before conflicting work, the operator must wait for possible writers to
stop and restore exclusive use. A fresh invocation must inspect current
state and obtain renewed consent, subject to all remaining gates. No
automatic attach, reconnect, retry, resume, re-review or restoration.

## Cutover

Before removing the last reader, changing admission around old state or
allowing affected new device effects, require a separate, reviewed,
one-time disposition of exact legacy records and artifacts. Preserve
evidence, user data, protected originals and unresolved or unknown state.
Do not force-clear, replay or assume cleanup authority.

Audit actual consumers and remove obsolete ROM protocols, server
attestation, helper, locks, journals, durable pre-dispatch records,
receipts, reconciliation and cleanup commands through their parsers,
build producers, dependencies, fixtures and tests. No fallback strategy,
permanent migration or frozen-client compatibility layer. Retain shared
parts only for demonstrated obligations. Coordinate reports, validators,
native runners and publication checks against the actual candidate.

[Configuration recovery](0010-per-file-configuration-recovery.md),
[race-safe Create](0012-retroarch-config-create-policy-boundary.md),
managed properties, app quiescence, [OEM invocation admission and closure](0011-oem-assisted-privileged-execution.md),
direct root and other effects retain their safeguards. Restricted candidate
approval, Engine consent, native eligibility and exact release authorization
remain separate. See [qualification obligations](../product/qualification-obligations.md).
