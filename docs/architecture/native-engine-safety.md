# Native Engine safety and ownership

**Ordinary content target.** Under [ADR 0015](../adr/0015-verified-direct-copy-over-ordinary-adb.md), the Engine uses a thin
Platform-Tools adapter. Every device command selects the reviewed serial
with `-s` and checks for observed identity, transport and volume drift.
Follow ADR 0015 for live-owner exclusion and graceful cancellation.
Report observed file outcomes. A client can outlive the lock after a
crash, so apply ADR 0015's interruption rules. The staging, server binding,
helper, durable dispatch, remote quiescence and settlement rules below
describe existing paths. They do not govern future ordinary copies.
Other routes retain their admission and recovery checks.

The Rust backend keeps one Engine for each invocation. The Engine retains the operation proposed for review and accepts consent for that review. An operator may consider the review while other invocations have access to the mutation lock.

## Account and state directory

The state store uses the OS account's home or known folders. On Unix, the Engine asks the account database for the effective UID's home. On Windows, it uses the Windows known folder API. Invocation overrides for `HOME`, `USERPROFILE`, `APPDATA`, or `LOCALAPPDATA` cannot select a new account anchor.

| Platform | Engine state directory |
| --- | --- |
| macOS | Account home under `Library/Application Support/EmuChef/Engine` |
| Windows | Account Local AppData under `EmuChef/Engine` |
| Linux | `$XDG_STATE_HOME/emuchef/engine`, with `~/.local/state/emuchef/engine` as the fallback |

On Linux, a custom `XDG_STATE_HOME` and every ancestor of the selected Engine root must be trusted and protected from renaming by untrusted local accounts. An untrusted local account that can rename an ancestor is outside the Engine state-root threat model.

The per-account Linux anchor is fixed under the trusted account home. Under its permanent lock, the first invocation checks the configured and fallback roots for existing safety state. Without initialization intent, existing state in either root blocks startup. If initialization was interrupted, the durable intent identifies the directory to resume. A completed binding can only be restored to the root recorded in its witness. A missing directory or permanent lock after initialization blocks admission. Deliberate deletion of the entire anchor is outside this contract.

Legacy marker discovery starts with the same account information. Linux checks the trusted fallback data root and the current absolute XDG data root. Previously configured, unknown XDG data paths require separate inspection. A present marker or an inspection error blocks admission, and the Engine preserves the original record.

## Reviewed admission and settlement

Admission acquires mutation exclusion, inspects the durable store and legacy markers, and observes the reviewed operation again. The Engine checks that consent belongs to the retained review and that the retained inputs and target still match. It writes and synchronizes an immutable obligation before consuming consent and dispatching. A persistence failure prevents dispatch. Reviews and consent exist only in memory for their invocation.

A verified terminal observation records what the Engine established about the exact admitted operation. Only that observation can produce an immutable settlement receipt. A reason string, expected digest, source label, or local cleanup flag supplied by a caller cannot clear an obligation. Earlier receipt versions that lacked this authority remain on disk and block admission. Fresh admission revalidates and synchronizes visible receipts under mutation exclusion, including after an ambiguous directory sync error.

The controlled foundation tests can establish pre-dispatch cancellation or a completed local fixture write. Local process exit and group cleanup cannot establish device quiescence. Real recovery needs a trusted device or transport observation for the exact operation.

## Process ownership

The first supported operating system termination event requests Engine cancellation. Further termination exits the owner. The cancelable host process path observes the token and handles its process tree. On Unix the runner starts the child in a private process group. It signals the group only while the exact leader is live or unreaped. After collecting the leader, the runner can check group emptiness. A group member that escapes cannot be proven quiescent by this check. On Windows the process is assigned to its Job Object at creation. The runner can check active job membership after terminating the job.

The runner drains stdout and stderr asynchronously with size and time bounds. The ready/commit protocol uses the same ownership and supervision, with its existing commit and settlement ordering. Abrupt Engine loss and orderly cancellation are tested separately. An unproven local or remote outcome leaves the durable obligation unresolved.

## Identity and evidence

The ADB observation boundary resolves the explicit executable or searches absolute entries on `PATH` if no executable was supplied. It binds the canonical path and executable digest, the loopback endpoint, the transport ID and serial, and the observed hardware serial and firmware fingerprint. It checks that the inventory and executable still match after observation. Platform-Tools and the shared local server are operator supplied.

Android destinations use slash-separated Android paths on every host. Portable relative paths can include spaces and reject traversal and ambiguous separators. Host path mapping stays under the chosen host root.

The restricted candidate reports its source identity, Cargo lock digest, compile features, target, toolchain, verified helper identities, and the digest of the running CLI through `emuchef --engine-artifact-identity`. The matrix independently reads the binary and the lockfile, verifies the report, and records the Engine source tree from Git. Each embedded Android helper must match its build digest and target ELF architecture. Its NDK, compiler, and linker are build prerequisites.

Optional qualification export runs after mandatory settlement. A failed export leaves the recorded execution outcome intact.

## Runtime boundary

The CLI and sidecar reject production device mutation. Planning, validation, dry runs, authored catalog edits, and local recovery remain available. The current restricted ROM workflow connects concrete device review, consent, dispatch, progress, and trusted remote reconciliation using these foundations. Physical qualification and production eligibility require separate decisions.
