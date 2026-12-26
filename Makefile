.DEFAULT_GOAL := help
SHELL := /bin/sh

# Rust workspace boundary: the standalone backend workspace.
BACKEND_MANIFEST := crates/emuchef-rust-backend/Cargo.toml

# Backend Cargo test freshness gate: the stamp records a content digest of the
# backend crate's build inputs so `make test` never reuses a stale test binary.
BACKEND_DIR := $(dir $(BACKEND_MANIFEST))
BACKEND_TEST_STAMP := $(BACKEND_DIR)target/.emuchef-cargo-test-source.sha256
BACKEND_TEST_PENDING := $(BACKEND_TEST_STAMP).pending

# Cleanup uses an explicit worktree-local allowlist. The helper is resolved
# beside this Makefile so fixture tests can invoke this exact entrypoint from a
# disposable Git checkout without running cleanup against the developer tree.
CLEANUP_SCRIPT := $(dir $(abspath $(lastword $(MAKEFILE_LIST))))scripts/worktree-cleanup.mjs

.PHONY: help install ensure-deps build test clean clean-preview clean-deep device-qualification-check cargo-test-freshness-check backend-test-fresh emuchef-app config-editor dev qualify-armsx1-emulator

help:
	@printf '%s\n' \
		'Available targets:' \
		'  help          Show this help message' \
		'  build         Build the Rust Engine and Operator CLI' \
		'  test          Run backend and repository checks without either GUI' \
		'  clean-preview Preview recognized Cargo/Tauri cleanup; no changes; idle only' \
		'  clean         Remove known intermediates; preserve bundles/runtime/tracked/unknown; idle only' \
		'  clean-deep    Opt-in warning: remove deps/dist/sidecars/metadata; preserve tracked/unknown; idle only' \
		'  device-qualification-check    Validate device qualification definitions, evidence, and matrix' \
		'  qualify-armsx1-emulator      Opt-in live qualification; requires exact dedicated AVD identity and operator attestation' \
		'  Unavailable while both graphical clients are frozen: install ensure-deps dev emuchef-app config-editor'

install ensure-deps emuchef-app config-editor dev:
	@node scripts/frozen-client.mjs

build:
	cargo build --locked --manifest-path $(BACKEND_MANIFEST)

test: device-qualification-check cargo-test-freshness-check backend-test-fresh
	node --test scripts/worktree-cleanup*.test.mjs
	node --test tools/qualify-armsx1-emulator.test.mjs
	cargo test --locked --manifest-path $(BACKEND_MANIFEST)
	node --test tools/execution-feature-policy.test.mjs
	node --test --experimental-test-coverage \
		--test-coverage-include=scripts/check-python-runtime-retirement.mjs \
		--test-coverage-lines=95 --test-coverage-functions=95 --test-coverage-branches=95 \
		scripts/check-python-runtime-retirement.test.mjs
	node scripts/check-python-runtime-retirement.mjs

# Explicit opt-in only. The runner independently validates an exclusively dedicated AVD.
qualify-armsx1-emulator:
	node --test tools/qualify-armsx1-emulator.test.mjs
	node tools/qualify-armsx1-emulator.mjs

device-qualification-check:
	node --test tools/device-qualification.test.mjs
	node tools/device-qualification.mjs --check

cargo-test-freshness-check:
	node --test tools/cargo-test-freshness.test.mjs

backend-test-fresh:
	@node tools/cargo-test-freshness.mjs $(BACKEND_DIR) $(BACKEND_TEST_STAMP)
	@if [ -f $(BACKEND_TEST_PENDING) ]; then \
		echo 'backend-test-fresh: backend source changed; cleaning emuchef-rust-backend test artifacts'; \
		cargo clean --manifest-path $(BACKEND_MANIFEST) -p emuchef-rust-backend || exit $$?; \
		rm -f $(BACKEND_TEST_PENDING); \
	fi

# Cleanup validates this worktree, scans explicit artifact allowlists, and
# preserves tracked and unknown files. Clean is not guaranteed safe during
# concurrent builds; run it while build/test commands are idle.
clean-preview:
	@node "$(CLEANUP_SCRIPT)" preview

clean:
	@node "$(CLEANUP_SCRIPT)" default

clean-deep:
	@node "$(CLEANUP_SCRIPT)" deep
