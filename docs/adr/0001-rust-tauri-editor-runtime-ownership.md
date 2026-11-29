# ADR 0001: Rust Tauri Editor Runtime Ownership

## Status

Accepted

**Applicability:** This decision records the existing, frozen Config Editor and
sidecar implementation. ADR 0014 supersedes its ownership decision for future
product work; no compatibility maintenance or API adaptation is required.

## Decision

The Tauri config editor uses the Rust `emuchef --sidecar` process as its only
backend. The frontend and Tauri shell must not add Python execution, fallback,
or backend selection. Rust owns editor document sessions and the JSONL protocol.
