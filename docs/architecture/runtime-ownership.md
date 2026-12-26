# Runtime Ownership

**Ordinary content target.** Under [ADR 0015](../adr/0015-verified-direct-copy-over-ordinary-adb.md), the Engine uses a thin
Platform-Tools adapter. Every device command selects the reviewed serial
with `-s` and checks for observed identity, transport and volume drift.
Follow ADR 0015 for live-owner exclusion and graceful cancellation.
Report observed file outcomes. A client can outlive the lock after a
crash, so apply ADR 0015's interruption rules. The staging, server binding,
helper, durable dispatch, remote quiescence and settlement rules below
describe existing paths. They do not govern future ordinary copies.
Other routes retain their admission and recovery checks.

**As-built inventory:** This table describes code that exists today. It is not
the target architecture or a statement that a surface remains supported.
Accepted target ownership is in [ADR 0014](../adr/0014-rust-engine-and-operator-cli-ownership.md).
The in-process ROM route is restricted. EmuChef and Config Editor graphical
applications are frozen and retired from active supported use; retain their
source and existing evidence.

| Surface | As-built owner | As-built status |
| --- | --- | --- |
| Existing Rust CLI | Rust | Present as built; target Operator CLI ownership and in-process Engine boundary remain future work. |
| Planner | Rust | Present as built; target Engine owner. |
| Validation | Rust | Present as built; target Engine owner. |
| Executor | Rust | Present as built; target Engine owner. |
| Real-ADB apply | Rust | Legacy route exists as built; cutover and state reconciliation must precede supported Engine mutation. |
| Tauri editor backend | Rust JSONL sidecar | Frozen graphical-client backend; no active use or compatibility maintenance. |
| Phase 0 end-user runtime protocol | Rust JSONL sidecar | Existing backend contract; no pre-v1 compatibility promise for the target Engine. |
| End-user desktop app | React UI with trusted Rust/Tauri bridge | Frozen as-built application; not in active supported use or the target distribution. |
| Platform-Tools import and verification | Rust/Tauri | Existing frozen-client behavior; target Engine uses a user-provided executable and explicit path policy. |
| Device storage discovery and selection | Rust sidecar and Tauri | Existing passive ADB volume observation; target Engine owns resolution and reviewed selection. |
| Catalog source resolution | Rust | Existing bundled/local snapshots; target source policy is defined by ADR 0014. |
| Execution reports and incremental events | Rust JSONL sidecar | Existing in-memory session contract; target Engine owns durable progress, evidence, and recovery. |
| Python runtime | None | Retired; no implementation, package, dependency, or entrypoint is retained |
| Compatibility fixtures | Frozen v1 evidence | No Python regeneration |
| Network artifact download | Rust | Existing implementation; Engine behavior and host qualification remain separate from release evidence. |
| Graphical-client package qualification | Rust/Tauri and local Node tooling | Historical as-built process; retain checks until enforceable publication protection and reviewed replacements exist. |
| End-user update discovery | Rust/Tauri | Existing frozen-client behavior; production trust remains unconfigured and fail-closed. |
| GUI release signing/notarization/manual replacement | External Apple release operation | Evidence applies only to the recorded GUI artifacts; it does not establish Engine or CLI release readiness. |

There is no supported alternate runtime, planner backend selector, fallback,
or secondary product executable. Python is not a repository prerequisite and
does not participate in product verification.

The target Engine owns one ordinary workflow lifecycle and invokes through the
Operator CLI in process. Before enabling its mutating workflow, the legacy
apply/start paths and outstanding safety state must be cut over and reconciled.
The target makes no compatibility promise for the frozen GUI protocols or
pre-v1 CLI, schema, and command interfaces.

The additive `phase0_end_user_runtime` protocol extension is negotiated
explicitly. It exposes product catalog inventory, reviewed-plan digests,
target-bound real and simulated execution, retained snapshots, ordered events,
and cooperative cancellation without adding product behavior to the editor
frontend. Filesystem roots are sidecar startup policy, not `startExecution`
payload fields. Execution retry creates a new attempt; rollback and device-state
undo are not runtime capabilities.

The end-user app launches and negotiates the sidecar independently of ADB.
Platform-Tools availability gates device discovery only. Sidecar-internal DTOs
may carry exact serials and resolved paths; React DTOs use opaque device/review
handles and never contain exact serials, managed executable paths, catalog
roots, or full reviewed plans. The trusted bridge retains target-bound review
snapshots for Phase 2A simulation and default-disabled Phase 2B real execution.
Tauri revalidates the retained target, catalog, canonical digest,
Platform-Tools identity, and unambiguous user-supplied file/directory inputs,
then selects `dry_run` or `real` without accepting mode from React. Its
kind-aware execution-handle store is bounded to one shared active mapping and
the latest shared terminal mapping. Complete snapshots are the UI authority;
incremental events are presentation data only. React receives no sidecar
execution identifier, full plan, real-flow serial representation, output path,
or raw sidecar response.

[Phase 2B guarded real-device execution](../product/phase-2b-guarded-real-execution.md)
defines the implemented trust boundary. The default-off `real-execution` Cargo
feature is the authoritative gate and its availability query exposes only that
policy boolean. Platform-specific packaged evidence and approval remain
external release prerequisites; ordinary builds do not enable real execution.
## Phase 2C authority boundary

React owns presentation and user intent only. Tauri owns native report writing,
retained review/execution associations, remediation projection, and opaque
one-shot launch actions. The Rust sidecar owns authoritative execution reports,
launch-candidate rederivation, target preflight, and the typed ADB launch
operation. One-shot consumption is intentionally not duplicated in the
sidecar; it belongs solely to the Tauri action-handle store.

## Phase 3A saved-configuration boundary

The sidecar owns schema-v3 configuration documents and persistence. Tauri owns
native file dialogs, configuration paths, sidecar document IDs, opaque document
handles, and the private recent-file index. React receives only safe document
names, portable intent, dirty state, validation status, and sanitized
diagnostics.

The saved device-plan value is an authored plan reference, not a generated
execution plan. Opening or reusing a document invalidates prior device facts,
generated plans, digests, reviews, executions, confirmations, and launch
actions. Fresh probe, match, catalog validation, description, planning, and
review are required before execution.

## Phase 3B support and cache boundary

The end-user Tauri app injects its trusted application-data artifact-cache root
when it starts the sidecar. This is app-specific runtime construction; backend
defaults, CLI behavior, and config-editor startup remain unchanged. React never
supplies or receives the root, a cache path, filename, metadata identity,
diagnostics destination, or diagnostics bytes.

The sidecar publishes optional safe metadata beside new default-cache payloads.
Tauri inventories payload plus metadata as one logical opaque entry, includes
both components in size accounting and stale checks, blocks cleanup while
execution use is possible, and owns every filesystem deletion. Unrecognized
files and orphan metadata remain unmanaged and non-removable.

## Phase 3C presentation boundary

React owns semantic HTML, keyboard interaction, focus containment and
restoration, validation summaries, live announcements, progress presentation,
responsive layout, and the sanitized top-level render fallback. These
presentation responsibilities do not authorize React to supply or retain
paths, exact serials, raw sidecar data, reviewed plans, execution modes, cache
roots, diagnostics destinations, or filesystem actions.

Promise-backed frontend prompts have exactly one resolver and a safe cancel
result. Runtime restart, configuration replacement, app reset, unmount, and
error-boundary activation cancel pending presentation requests without
implicitly saving, discarding, deleting, cleaning, or starting execution.
Focus restoration validates the original invoker and otherwise follows the
documented workflow, main-content, and header fallback order. A stale dialog or
native-picker return cannot steal focus from a newer transition.

## Phase 3D recovery boundary

Tauri owns one fixed-path, bounded, versioned recovery record and the
interrupted-session marker. React can submit only portable intent through a
strict DTO; it cannot choose the recovery path or submit device, review,
execution, dialog, cache, diagnostics, or sidecar authority. Atomic writes and
request, draft, and record generations prevent stale replacement or clearing.

Binding persistence follows trusted authored input descriptors. Sensitive and
unclassified values are omitted and represented by key-only re-entry
requirements. `setup_location_ref` values are also omitted because each
reference belongs to one device session and plan; restore requires a fresh
location selection. Other explicitly non-sensitive values follow existing
saved-configuration rules. The source saved configuration is referenced by its
embedded identity rather than a React handle or path. Restore creates fresh
document authority and leaves every device, plan, review, execution,
confirmation, and launch association invalid.

Deferred recovery disposition is independent of current-session dirty state.
Not now survives clean shutdown and is offered on the next launch; explicit
discard, successful save, or an atomic newer dirty generation supersedes it.

## Phase 3E packaging boundary

Tauri resolves the bundled catalog through its release resource directory and
the sidecar beside the packaged main executable. The release probe uses those
same paths and the normal negotiated protocol; it adds no planner, device,
filesystem, or execution authority. The probe report contains only readiness,
catalog-operation, and default-disabled real-execution booleans.

Local qualification deletes the fixed Apple credential allowlist from the
child build environment and explicitly selects ad-hoc signing. Credential
validation occurs only after an operator selects developer-id mode. The local
manifest records safe provenance, normalized executable/resource/configuration
content, and per-build raw identities without environment dumps or credential
values.

The normalized content digest is the repeatability contract. Code-signature
blobs, signing timestamps, DMG container metadata, mtimes, temporary names, and
caller-specific absolute paths are volatile and excluded. Final signed app and
DMG hashes are identities of one produced build and are not asserted to be
stable across rebuilds.

## Phase 4B update-discovery boundary

Rust owns the fixed manifest endpoint, DMG origin/path policy, metadata public
key, no-proxy identity-only HTTP client, bounded response reader, exact
fixed-JSON parser, Ed25519 verification, target/version/expiry policy, retained
candidate, interaction leases, and browser call. React receives display-only
metadata and action availability; it cannot supply or receive an update URL,
key, signature, path, raw manifest, response, or opener argument.

Production trust is a source document containing only schema version 1 and
`configured: false`. This returns a local unconfigured state without network or
browser activity. The browser downloads a DMG only after a user action; EmuChef
does not read or verify that local file. Apple Developer ID, notarization,
stapling, and Gatekeeper remain executable trust. Platform-Tools and all
application-data state remain outside update authority.

The prior in-place updater remains rejected because its pinned public API could
not preserve the required single-response pre-deserialization validation model.
Phase 4B implements manual discovery only, not in-place installation.

## Device storage boundary

Storage discovery is passive. React requests a storage projection for one
opaque device handle. Tauri validates the retained device session and forwards
only the ADB path and serial to the sidecar listDeviceVolumes operation. The
sidecar runs adb devices -l and requires exactly one reported inventory row,
whose projected device must match the requested serial. Rows are counted by
exclusion. Only a narrow set of complete known non-row lines is dropped: the
listing header, known daemon chatter, known adb error lines, and the
"error: device '<serial>' not found" line, each matched whole so any extra
token counts. So a serial with a space, a serial that resembles a diagnostic, a
row with an unexpected trailing token, and a lone token all count. The count
errs high on purpose, which keeps the precondition conservative. A row with an
unrecognized or missing state still counts toward that precondition, so an
attached but unusable device cannot be mistaken for an absent one; it is not
projected into the device list. It then runs dumpsys mount and sm list-volumes
all as argument arrays. It parses the current AOSP Disks:, Volumes:, Records:,
and Primary storage UUID: sections, retains legacy
mDisks/mVolumes/mPrimaryStorageUuid compatibility, and accepts both two-field
legacy and three-field AOSP shell volume lines. Repeated VolumeInfo or DiskInfo
records are accepted while the fields used for classification agree; a repeat
that changes only fields EmuChef does not classify stays accepted. Contradictory
classification evidence and conflicting primary-storage declarations fail
closed. Raw filesystem UUIDs, disk identifiers, and ADB reports remain
sidecar-owned. The private Rust response includes a verified setup mount root
and eligible setup kind for Tauri; Tauri retains those values only in native
storage state. Neither physical roots nor device evidence digests enter the
React projection. An adopted primary volume resolves the stacked emulated volume
through the private volume's disk identity, without relying on the private
volume's mount user. A sole emulated volume with no positive user evidence uses
the assumed-user compatibility fallback. A volume positively associated with a
non-system user, including an explicit emulated;<non-zero> primary declaration,
is ambiguous and is not offered as internal storage. A public primary volume is
promoted to internal storage only when its public-volume classification is
available, which requires supported non-USB media, visible mount evidence, and
agreement with sm list-volumes. Each volume also carries a sidecar continuity
digest over its disk, mount and backing paths, mount flags, mount state, and
filesystem UUID.

Tauri starts storage observations off the main thread. The sidecar verifies
the selected-device inventory before it runs `dumpsys mount` and
`sm list-volumes all` as bounded argument arrays. If the unique `emulated;0`
volume reports only `/storage/emulated`, the same observation runs one bounded,
read-only root probe, and only when system-user association, mounted read-write
state, and both storage reports agree without adopted-storage authority or
conflicting evidence. The probe accepts only a canonical
`/storage/self/primary` result of `/storage/emulated/0` and requires that
directory to pass directory, read, write-permission, and search checks. The
result is not cached separately from its storage observation. These checks
describe access by the ADB probe process; they do not prove that an application
write will succeed. After the sidecar responds, Tauri re-reads the device
session, discards superseded probe responses, and caches one observation for
ten seconds keyed by device handle, session
epoch, runtime generation, and Platform-Tools revision. Cache lookup uses the
request-start time. A successful probe records its fetched_at at probe
completion, and projection and admission apply the ten-second limit at their
current time. After the sidecar request returns, Tauri re-reads the runtime
generation and Platform-Tools revision. A changed value discards the observation,
clears the selection, and returns a fixed stale-context error. An expired
observation is discarded before a busy probe returns. The bridge mints stable
opaque volume handles per handle, epoch, and identity token, plus a
presentation-only key for duplicate non-selectable list entries. The continuity
digest stays in trusted state.

Selection is user intent stored in Tauri only. Admission re-locks state,
revalidates the captured session epoch, identity, the expected observation token,
and the latest per-device selection request sequence. A token that no longer
matches the current trusted observation returns stale_observation and cannot
rebind an older choice to a replacement card. Admission rejects stale, missing,
unsupported, or ambiguous choices. Explicit clearing carries no volume handle or
token and only removes retained intent. Any change of session epoch, inventory
continuity, runtime generation, Platform-Tools revision, or continuity evidence
invalidates both the observation and the selection. A failed probe or a context
failure before the probe also clears the retained selection.
Runtime or device-identity invalidation also clears retained observations,
selections, in-flight probe markers, and notices before a same-handle session
can be redetected. This invalidation does not reset the probe counter or the
per-device selection-request counter, so a late response from the previous
authority cannot match a new request.

React renders the projection in the setup step as labelled storage choices
beside a Not offered as a destination list. It receives product labels and
fixed detail text, opaque device and volume handles, presentation keys, the
observation token and session epoch, each volume's classification, status, and
selectable flag, the discovery status, cached-versus-live evidence, the selected
volume handle, and the fixed selection notice. Radio accessible names contain
only the option label, and detail text is
exposed through aria-describedby. Focus restoration applies only to a still
present option and only while focus remains in the storage surface. A failed
read leaves error announcement to the panel alert. Invalidation notices use one
panel live region. When a read fails, the projection becomes an unavailable state
with no volumes and no selected handle, so a stale checkmark and live-evidence
label cannot remain visible. A stale observation error keeps the current trusted
projection and any newer selection. A mounted volume does not imply writability,
application access, or execution eligibility. A read-only mount stays visible in
the non-destination list with its mount detail. The selection never participates
in planning, review, execution, or real-device authority.

## Setup Location boundary

Setup Locations are named destinations retained by Tauri for a device session
and setup plan. Each location resolves independently from fresh
`listDeviceVolumes` evidence and an opaque volume handle; it does not read or
write T04's single selected-volume slot. The sidecar's setup root and eligible
volume kind are private inputs to Tauri's trusted resolver; the public T04
projection and Setup Location interface omit the physical root. Rust derives
the actual root from current visible-mount evidence. Internal shared storage
normally requires a positively associated system-user volume whose reported
path is exactly `/storage/emulated/0`. If firmware reports the parent
`/storage/emulated`, the sidecar accepts the user-specific root only after the
fresh root probe described above. The parent path and `internalPath` are never
destination roots. Missing or conflicting corroboration leaves the volume
ineligible. Each current mount header identifies a distinct source. Repeated
headers for the selected volume or its private backing make primary authority
ambiguous. The shell report must also agree that the parent-path source is
the only mounted emulated volume for user zero. Built-in or unreported primary
selection rejects duplicate positive user-zero reports and conflicting
user-zero evidence. Adopted-primary
resolution also fails closed when an emulated report conflicts with user-zero
evidence, or its selected user-zero backing is one of multiple positive
user-zero reports.
Removable SD uses the corroborated visible path
`/storage/<safe-volume-id>`. A public volume selected as physical primary
retains that classification and binds as a removable-SD Setup Location.

The trusted binding resolves validated relative components to an Android
absolute path string with forward slashes. Android lexical paths, canonical
identities, and device arguments stay in that path domain and use
component-based validation and containment. Host filesystem paths retain native
`PathBuf` semantics. ADB path bindings used for Android review projection are
validated as POSIX device paths independently of the host OS. The fake-device
adapter maps Android path components beneath its host filesystem root. Ordered
review uses the simulated device path and keeps the native sandbox anchor for
filesystem revalidation. Before publishing the dry-run review, Rust checks
that anchor under the configured fake-device root. The public copy action
shows the location name and relative path. A missing destination component requires a clean
negative result from the Android existence and symlink checks. Generic
Setup Location writer-scope admission validates its canonical scope as an
Android path and uses `PathBuf` only for lexical component comparisons; it
never opens that path through the host filesystem. Other device-path writer
scopes fail closed when host canonicalization cannot classify them as native
absolute paths. Windows path tests cover the Android observation and
precondition handoff; they do not establish Windows real-device mutation
eligibility. Real-device copy mutation continues to fail closed on hosts without
the required no-follow filesystem primitive.

A refresh keeps a location resolved only when its volume kind, root, identity,
continuity evidence, session, runtime generation, and Platform-Tools revision
still match. A mismatch, read-only or unavailable volume, failed probe, or
authority/session invalidation marks the location unresolved (or clears it
with the invalidated device session); it cannot be used to plan or execute.
The ten-second T04 observation lifetime applies to resolving and refreshing
locations. A retained immutable review remains digest-bound after that cache
entry expires, but mutation requires a fresh matching observation.

The typed Recipe reference `setup_location_ref` is accepted only as
`copy_files.dest` for a host directory to device directory copy using `merge`,
`replace`, or directory-style `sync`. Other destination-writing consumers fail
closed. Existing Recipe formats, App Target behavior, and legacy destination
semantics remain unchanged. The plan digest binds each active location's
trusted volume identity and continuity, root, and relative path. The retained
review binds canonical destination scope and reviewed destination preconditions.
Setup Location writers with runtime step-output sources fail review because
their source snapshot cannot be bound before earlier steps execute.
Public review exposes only a Setup Location's name, volume category, relative
path, and effects. Legacy shared-path writers receive a sanitized shared-storage
label and relative suffix when that suffix is known, with a generic label when
it cannot be resolved safely. Physical paths, serials, UUIDs, and
identity/continuity details stay in trusted Rust/Tauri state.

Recipe input description and named-location listing are separate reads. Inputs
announce loading, unavailable, and successfully empty list states and associate
the current state with the Setup Location selector. A location-list failure
does not block Recipe input description or become an empty-list result.

Only active destination writers enter copy review. Distinct Recipes may write
to overlapping App Targets, shared paths, and Setup Locations. The executor
keeps the existing serial plan order and records each overlapping predecessor,
the projected incoming and resulting manifests, operation digest, and exact
deletion set in the immutable reviewed plan. A later operation's own
`merge`, `replace`, or `sync` policy determines whether it updates earlier
files or includes them in its reviewed deletion set. Destination overlap does
not trigger a semantic compatibility check or add a plan dependency.

Overlapping copy destinations within one Recipe remain blocked. Snapshot
preparation and execution-plan admission require every ordered predecessor to
belong to a distinct Recipe.

Before a later overlapping copy mutates, the executor requires complete
successful predecessor reports whose after-manifests match the reviewed
projections. It replays those reports and compares the live destination with
that exact state, including observed entry identity, then applies the later
operation's ordinary source, destination, volume, confinement, and mutation
preconditions. Known earlier EmuChef writes therefore satisfy the state
expected by later reviews; unexplained drift fails the affected operation. A
skipped, failed, partial, uncertain, or mismatched predecessor leaves only its
overlapping later operations without a valid review state. Disjoint operations
remain independently eligible. Unused named locations may overlap.

Shared directory creation still fails when it invalidates a later writer's
reviewed missing-path precondition. An already-existing directory effect may
be shared when the remaining preconditions hold. Unreviewable device-side
extraction effects do not join the ordered copy projection and keep their
existing fail-closed boundary. If an intermediate state cannot be reviewed,
the workflow needs a separate fresh review; execution does not invent one.
Initially absent destination suffixes are eligible only below an existing,
verified directory. Review records each planned directory creation, and
execution rechecks volume continuity, access, confinement, the existing anchor,
and the exact missing suffix before creating one component at a time with the
no-follow directory helper. If a required guard or helper is unavailable,
execution stops before selected-destination mutation. Staging and cleanup are
reported separately, and failures after authorized mutations retain T03's
truthful partial-result semantics. A failed write is reported as `noChange`
only when fresh inspection confirms the destination tree is unchanged and no
directories were created. The sidecar retains one Tauri-issued attempt-sequence
high-water mark per runtime and rejects replay without keeping an unbounded
set of completed attempts. A rejected start retires its matching attempt and
leaves the current session epoch available for a later sequence. Device-session
transitions revoke matching leases before advancing the epoch. Tauri releases
local authority after the corresponding retirement or revocation is
acknowledged. A sidecar restart revokes retained leases through the current
generation before initialization advances it. If that acknowledgement is
missing, Tauri retains the lease and rejects the restart. An unknown execution
mapping, an uncertain terminal copy-commit outcome, or a lost ADB completion
response keeps mutation authority closed until a proven rejection or matching
trusted terminal evidence resolves it. A confirmed local sidecar or ADB child
exit proves host-process termination only; it does not prove that the Android
command stopped. The current request path has no remote operation identity or
completion acknowledgement, and a timeout, closed pipe, or host cleanup cannot
retire authority.

The copy report's `noChange` outcome describes the selected destination; it
does not by itself prove that a timed-out remote operation is quiescent. When
the typed device failure may outlive the local call, execution retains
operation uncertainty and its durable fence even if the destination report
shows no mutation. If a Setup Location destination is verified but staging or
helper cleanup has ambiguous remote completion, the overall copy result is
`uncertain`; it retains the verified after-manifest and cleanup details, and
the mutation lease remains uncertain. Terminal cleanup failures with known
completion remain cleanup warnings, and legacy destination behavior retains
its existing T03 contract.

An unresolved real operation retains its durable fence across execution-store
reset, app-service restart, session reentry, and app relaunch. EmuChef writes the
marker before sending a real execution request and removes it only when the
request is known not to have started or after authoritative terminal evidence;
marker and parent-directory changes are synchronized. At startup, an existing
marker blocks new device work, and an unreadable marker fails closed. On a first
launch, a missing marker means no unresolved operation has been recorded. If a
marker disappears outside EmuChef's managed resolution paths, startup cannot
distinguish that history from a first launch; arbitrary external marker deletion
is not detected. A new device, session, runtime generation, volume, or review
identity alone does not prove that a previous operation stopped. T05 accepts
this blocked state and does not require automatic recovery or an Android-side
operation-identity protocol. Host cleanup may invalidate volatile runtime
observations, but it cannot clear an unresolved-operation fence or authorize a
new write.

If sidecar state is locked or poisoned, cleanup is treated as unconfirmed rather
than waiting for that state while execution-transition locks are held. Recovery
returns an error without invalidating device or review authority and retains
any unresolved-start fence or Setup Location lease.

The T05 threat model excludes independent, uncooperative processes that
concurrently modify the same destination. EmuChef orders its reviewed
mutations, verifies destination preconditions through the supported adapter,
and rejects drift detected by those checks. Global filesystem exclusivity and
atomic compare-and-mutate behavior against unrelated writers are outside this
guarantee. A concurrent external change can race a checked unlinkat or
renameat. Session-lease revocation, volume identity verification, destination
confinement, no-follow traversal, and reviewed destructive-effect bounds
remain required.
### Lost-start admission fence

Before Tauri sends a real execution request, it retains a private operation identity bound to the runtime generation, attempt sequence, device handle, and reviewed plan digest. It also creates and syncs a fixed marker in app data. The marker contains generic state text only; it stores no device handle, plan digest, destination path, or volume identity. A valid execution identity replaces the unresolved-start fence with the normal active execution mapping.

An authoritative session check that fails before Tauri sends `startExecution` clears only the matching unrequested marker and releases the reserved start. A mismatched marker, active worker or lease, or durable-marker removal failure keeps the fence in place. An explicit rejection that proves the request was not accepted also clears the marker. A trusted terminal report clears it only when the report has a known terminal status and no uncertain device operation. Store resets preserve unresolved state. At app startup, a marker or an inability to inspect it blocks new execution. If a start response is lost or lacks a usable identity, Tauri invalidates device and review evidence while retaining the unresolved-operation fence and any in-memory mutation lease. The current ADB path has no remote operation-status query, so an uncertain Android operation remains blocked without automatic recovery.

### Process-group boundary for lost Android operations

A host process group can terminate local EmuChef descendants that remain in
the group. It cannot establish that an Android command has stopped. In the
inspected AOSP shell service, the remote command child calls `setsid`; when its
protocol connection is lost, `adbd` sends `SIGHUP` to the child PID and closes
the streams. This path returns no operation identity or completion
acknowledgement to Tauri. Host process cleanup and runtime-generation ownership
cannot prove Android-side completion after an uncertain remote operation. T05
provides no remote completion query or automatic recovery. Keep the old lease
and generation fenced until the earlier operation is known quiescent; if that
cannot be established, new real runs remain blocked. See [the AOSP shell child setup](https://android.googlesource.com/platform/packages/modules/adb/+/refs/heads/main/daemon/shell_service.cpp#341)
and [protocol-loss handling](https://android.googlesource.com/platform/packages/modules/adb/+/refs/heads/main/daemon/shell_service.cpp#583).

The backend invokes the configured ADB client without assigning a dedicated
EmuChef host-server endpoint. An ADB client can start a host server when none
is running or reuse one that is already running. A newly started server enters
its own session; a reused server is outside the runtime process group. Group
cleanup therefore proves only that local processes still in the owned group
have exited. It does not prove that the ADB server or Android command has
completed, so an uncertain Setup Location lease remains retained until trusted
completion evidence is available.

## Device Profile selection authority

The backend `device_profile_resolution` module evaluates every authored Device Profile against the observed facts before considering its plans. Eligible, incomplete and incompatible are separate outcomes. A known conflict excludes a profile. A plausible incomplete non-generic competitor prevents automatic or explicit model resolution until identification is retried. Generics need complete independent evidence and acknowledgment. Confidence remains display evidence; it never resolves competing profiles. A unique eligible profile may resolve automatically, but multiple plans do not gain an arbitrary catalog-order recommendation.

Tauri retains one bounded resolution and one selected profile in `SessionHandles`. A resolution handle is a compare-and-swap token: changing selection rotates it. The selected profile has a separate opaque handle and setup generation. Its binding includes the device and continuity epoch, normalized identity and eligibility facts including firmware, runtime and Platform-Tools generations, catalog identity and digest, canonical profile match set and material qualification evidence. Observation counters and unordered ABI/tag lists do not create new identity. Qualification's matched profile is evidence, not user confirmation.

Descriptions, input pickers, Setup Locations and review creation require the selected handle and plan family. Native description and review completion recheck that captured authority before retaining contracts, recovery sensitivity or review state. Both execution modes refresh facts and matches, verify catalog integrity and recheck the retained selection before sending the start request. Post-run app launch also revalidates the retained profile. Status, cancellation and report access remain available after selection loss.

The execution store is acquired before the transition gate when both are needed. Automatic selection and explicit switches reject start reservations, active execution, pending mutation leases and unresolved or durable operation fences. Passive invalidation retires setup authority without clearing unresolved execution records. Catalog integrity failure does not adopt a replacement digest.

React presents Choose Device Profile before Choose Setup. Candidate buttons have no default choice: Tab moves focus, while Enter, Space or a click submits the choice directly. Setup starts only after native acceptance. A different selected profile clears plan, Recipes, bindings, Setup Locations, descriptions, review, repair intent and validation state. Saved documents and Recent entries keep their original bytes and identity. Portable intent remains staged until a fresh selection of its originating profile and existing compatibility validation. A saved document whose compatibility baseline no longer agrees cannot activate merely because its plan ID now points to a different profile. Legacy files retain their existing repair rules; the saved schema does not change.
