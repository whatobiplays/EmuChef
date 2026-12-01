# Native Engine safety and ownership

The Rust backend owns device-mutation admission through one in-process `Engine` per invocation. An Engine resolves the user's state directory when it opens and holds a per-user operating-system file lock until it is dropped. Lock contention reports the Engine as busy. The Engine does not use a daemon, IPC service, database, or separate lifecycle controller.

## State directory

The state directory is selected from the platform's user-scoped application state location:

| Platform | State directory |
| --- | --- |
| macOS | `~/Library/Application Support/EmuChef/Engine` |
| Windows | `%LOCALAPPDATA%/EmuChef/Engine` |
| Linux | `$XDG_STATE_HOME/emuchef/engine`, or `~/.local/state/emuchef/engine` when XDG state is unset |

On Linux, a fixed per-account anchor records initialization intent and a witness for the chosen state root. If the XDG setting later changes, the binding can be restored only to the previously witnessed directory. If that established directory is missing, startup fails closed instead of creating a new one. Deleting the entire anchor is outside the protection offered by this design.

On macOS and Windows, the state root is fixed. Once initialized, a missing directory is an error. Startup does not recreate it and discard its prior safety state.

Startup checks whether the root witness and permanent lock exist, then acquires the per-user lock before reading witness contents or creating or validating the Engine state directory. A witnessed root with a missing lock fails closed without recreating the lock.

## Admission records

The safety-state primitives represent each operation with an immutable obligation and, after completion, an immutable receipt bound to that obligation. Their admission contract publishes and synchronizes the obligation before dispatch. A receipt includes terminal evidence for remote work and records whether local cleanup completed. The operating system reporting that a child process exited is not evidence that a remote device operation has stopped.

The Engine exposes `admit_operation` and `settle_operation` while it holds mutation exclusion. Admission checks existing legacy markers and safety records before it persists an obligation. Settlement validates terminal evidence and persists the matching receipt. The CLI does not yet connect these methods to review, consent revalidation, or device dispatch, so real device mutation remains disabled. After an ambiguous directory-sync error, the safety store rereads persisted records before deciding whether an operation remains unresolved.

Malformed, tampered, orphaned, or unresolved records block admission. The store does not provide a database, force-clear command, or general recovery framework. Records are written without replacement; directory synchronization uses platform primitives, and a platform that cannot establish the required durability fails closed.

## Process ownership

The CLI connects supported termination events to the active Engine's cancellation token. The first event requests graceful cancellation; another event exits the process. The signal handler never forwards events directly to child processes. Engine-owned execution code decides how to stop its child. The current production mutation path does not consume the token; a controlled effect tests the signal boundary. The process runner keeps asynchronous supervision, bounded concurrent output draining, and its existing deadlines. On Windows, it creates the child with a Job Object assigned at process creation and restricts inherited handles. The Job Object closes with the owning Engine process. Owner loss and graceful cancellation remain distinct outcomes, and neither proves that a device-side operation has quiesced.

## Qualification build provenance

Qualification sidecars expose provenance through the exact command `emuchef --qualification-build-provenance`. The result binds source identity, backend features, build host and target, Rust compiler version, Android NDK revision, helper compiler and linker versions, and both embedded helper targets and SHA-256 digests. The helper targets are `aarch64-linux-android24` and `x86_64-linux-android24`.

The NDK, helper compiler, and linker describe how the candidate was built. They remain separate from runtime prerequisites, which describe what a user needs to run the sidecar.

## Runtime boundary

Real device mutation remains disabled at the CLI and sidecar entry points until a later implementation provides the complete reviewed-admission and dispatch contract. Planning, validation, and dry runs remain available. Authored catalog edits, local recovery evidence, backups, and execution history are not cleared by Engine initialization or cache cleanup.

The Engine safety store and platform process adapters have focused tests. Native Windows behavior and the full macOS, Windows, and Linux feature matrix must be confirmed by their native CI jobs before their platform-specific guarantees are treated as verified.
