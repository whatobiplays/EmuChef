//! EmuChef's canonical Rust CLI, executor, planner, validation, and sidecar runtime.
//!
//! The crate exposes the product `emuchef` executable and the one-shot and JSONL
//! protocol surfaces used by the Tauri configuration editor and the additive
//! Phase 0 contract for a future end-user application.

/// Production Android permission catalog and pure classifier.
pub(crate) mod android_permissions;
/// Native authoring-time APK inspection and review DTOs.
pub(crate) mod apk_authoring_inspection;
/// Production APK manifest inspection boundary for hostile APK input.
pub(crate) mod apk_manifest;
pub mod app_definition_admission;
pub mod app_definition_document;
pub mod app_definition_persistence;
mod app_generator_review;
mod artifact_resolver;
mod artifact_store;
mod artifact_transport;
pub mod authored_models;
pub mod catalog;
pub mod catalog_change;
pub mod catalog_refactor;
pub mod catalog_source;
mod cli;
pub mod commands;
pub mod configuration_backups;
pub mod configuration_renderer;
pub(crate) mod device_probe;
pub(crate) mod device_profile_match;
pub(crate) mod device_storage;
pub mod document;
pub mod dto;
mod end_user_runtime;
pub mod engine;
pub mod envelope;
pub mod errors;
pub mod execution_session;
mod executor;
#[cfg(test)]
mod executor_real_adb_tests;
#[cfg(test)]
mod executor_tests;
#[cfg(all(test, unix))]
mod generated_pair_publication_tests;
pub(crate) mod generation;
pub mod jsonl;
pub mod model;
pub mod one_shot;
pub mod operation_fence;
mod owned_process;
pub use owned_process::{isolate_process_group, OwnedProcessGroup, ProcessGroupConfig};
mod plan_digest;
mod planner;
pub(crate) mod planner_device_plan;
mod planner_runtime;
#[cfg(test)]
mod planner_tests;
mod product_catalog;
pub mod protocol;
pub mod qualification_build;
mod raw_request;
#[cfg(test)]
mod recipe_qualification_app_target_tests;
#[cfg(test)]
mod recipe_qualification_armsx1_emulator_tests;
#[cfg(test)]
mod recipe_qualification_armsx1_tests;
#[cfg(test)]
mod recipe_qualification_bios_tests;
#[cfg(test)]
mod recipe_qualification_konkr_pocket_advance_tests;
#[cfg(test)]
mod recipe_qualification_obtainium_tests;
#[cfg(test)]
mod recipe_qualification_retroarch_bios_tests;
#[cfg(test)]
mod recipe_qualification_retroarch_tests;
#[cfg(test)]
mod recipe_qualification_roms_tests;
#[cfg(test)]
mod recipe_qualification_xaniteog_tests;
// The approved authored-only slice keeps resolution unavailable to runtime paths.
#[allow(dead_code)]
pub(crate) mod recommendation_resolver;
pub mod ref_index;
mod remote_release_resolver;
pub mod request;
mod review_projection;
pub mod runtime_configuration;
pub(crate) mod runtime_refs;
pub mod session;
pub mod step_specs;
pub mod storage_targets;
#[cfg(test)]
mod storage_targets_tests;
pub mod trusted_control;
pub mod user_configuration;
pub mod user_configuration_document;
pub mod validation;
pub mod yaml;

#[derive(Debug, PartialEq, Eq)]
/// Captured process output used by the binary and process-level tests.
pub struct ProcessOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Route command-line arguments to either one-shot mode or JSONL sidecar mode.
///
/// `--sidecar` is a strict mode selector. Combining it with a request argument
/// is treated as process-level misuse, so the function returns a non-zero exit
/// code and does not emit a protocol envelope on stdout.
pub fn run_with_args_and_input(args: &[String], input: &str) -> ProcessOutput {
    if args.first().is_some_and(|arg| arg == "--sidecar") {
        if args.len() != 1 {
            return ProcessOutput {
                exit_code: 2,
                stdout: String::new(),
                stderr: "usage: emuchef --sidecar\n".to_string(),
            };
        }
        return ProcessOutput {
            exit_code: 0,
            stdout: jsonl::process_jsonl(input),
            stderr: String::new(),
        };
    }

    if args.first().is_some_and(|arg| cli::is_cli_command(arg)) {
        return cli::run(args);
    }

    one_shot::run(args)
}

mod device_profile_resolution;
