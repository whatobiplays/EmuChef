# ADR 0002: Rust Planner CLI Output Contract

## Status

Accepted

**Applicability:** The output contract below describes current CLI behavior. It
does not promise pre-v1 compatibility for future Engine commands, schemas, or
protocols; see ADR 0014.

## Decision

`emuchef plan` emits a concise human-readable summary by default, structured
YAML with `--verbose`, and structured YAML to `--output`. Planning validation
results, stdout/stderr placement, and exit codes are stable CLI contracts.
Generated plan ids use `plan.<device-plan>.001`.
