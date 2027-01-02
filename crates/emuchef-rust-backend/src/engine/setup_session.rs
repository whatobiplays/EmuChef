//! Request-scoped device selection for saved setup preparation.
//!
//! A session keeps one admitted profile and plan inventory, binds operator
//! choices to the observed device and catalog, and checks continuity through
//! the same pinned ADB server. It reads saved setup through the read-only V3
//! loader and never writes saved setup files.

use super::adb_server::DirectAdbServer;
use crate::catalog_source::{capture_saved_setup_catalog, CatalogIdentity, CatalogSnapshot};
use crate::device_probe::{detected_facts_from_getprop_output, DetectedDeviceFacts};
use crate::device_storage::{DeviceVolume, VolumeKind as DeviceVolumeKind, VolumeStatus};
use crate::executor::adb::{
    probe_root_with_route, ProcessAdbCommandExecutor, RootProbeEvidence, RootProbeOutcome,
};
use crate::planner_device_plan::DevicePlanInventory;
use crate::runtime_configuration::UserConfigurationSource;
use crate::storage_targets::StorageTargetVolumeKind;
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

mod library;

const GETPROP_STDOUT_LIMIT: usize = 1024 * 1024;
const GETPROP_STDERR_LIMIT: usize = 16 * 1024;
static NEXT_OFFER_ID: AtomicU64 = AtomicU64::new(1);

pub(super) fn run_setup_cli(args: &[String]) -> crate::ProcessOutput {
    let stdin = io::stdin();
    let stderr = io::stderr();
    run_setup_cli_with_io(args, &mut stdin.lock(), &mut stderr.lock())
}

fn run_setup_cli_with_io<R: BufRead, W: Write>(
    args: &[String],
    input: &mut R,
    output: &mut W,
) -> crate::ProcessOutput {
    let error = |message: String, exit_code| crate::ProcessOutput {
        exit_code,
        stdout: String::new(),
        stderr: format!("{message}\n"),
    };
    if args.first().map(String::as_str) == Some("config") {
        if args.get(1).map(String::as_str) == Some("library") {
            return library::run(&args[2..], input, output);
        }
        if args.get(1).map(String::as_str) != Some("apply") {
            return error(crate::engine::configuration_apply::USAGE.to_string(), 2);
        }
        return run_configuration_apply_cli_with_io(&args[2..], input, output);
    }
    if args.first().map(String::as_str) != Some("describe") {
        return error(setup_usage().to_string(), 2);
    }
    let options = match SetupCliOptions::parse(&args[1..]) {
        Ok(options) => options,
        Err(message) => return error(message, 2),
    };
    match describe_saved_setup(options, input, output) {
        Ok(value) => crate::ProcessOutput {
            exit_code: 0,
            stdout: format!("{}\n", serde_json::to_string(&value).unwrap_or_default()),
            stderr: String::new(),
        },
        Err((code, message, details)) => error(
            serde_json::to_string(&json!({"code": code, "message": message, "details": details}))
                .unwrap_or_else(|_| message.to_string()),
            if code == "setup_selection_required" {
                3
            } else {
                1
            },
        ),
    }
}

fn run_configuration_apply_cli_with_io<R: BufRead, W: Write>(
    args: &[String],
    input: &mut R,
    output: &mut W,
) -> crate::ProcessOutput {
    let options = match crate::engine::configuration_apply::ApplyOptions::parse(args) {
        Ok(options) => options,
        Err(()) => return setup_apply_failure(2, crate::engine::configuration_apply::USAGE),
    };
    let request = match crate::engine::configuration_apply::read_request(&options.request_path) {
        Ok(request) => request,
        Err(()) => return setup_apply_failure(2, "configuration request is invalid"),
    };
    if !crate::engine::configuration_apply::request_version_is_supported(&request) {
        return setup_apply_failure(2, "unsupported configuration request version");
    }

    let mut engine = match crate::engine::Engine::open() {
        Ok(engine) => engine,
        Err(_) => return setup_apply_failure(1, "Engine admission is unavailable"),
    };
    if engine.ensure_admission_clear().is_err() {
        return setup_apply_failure(1, "Engine admission is blocked by unresolved work");
    }
    let backup_preference = match engine.configuration_backup_preference() {
        Ok(preference) => preference,
        Err(_) => {
            return setup_apply_failure(1, "Engine configuration backup preference is unavailable")
        }
    };
    let catalog = match CatalogSnapshot::legacy_local(&options.catalog_root) {
        Ok(catalog) => catalog,
        Err(_) => return setup_apply_failure(1, "Catalog source is unavailable"),
    };
    let captured = match capture_saved_setup_catalog(catalog.root()) {
        Ok(captured) => captured,
        Err(error) => return setup_apply_failure(1, error.code()),
    };
    let admitted =
        match crate::runtime_configuration::ConfirmedSavedCatalog::from_captured(captured) {
            Ok(admitted) => admitted,
            Err(error) => return setup_apply_failure(1, error.code()),
        };
    let server = match DirectAdbServer::connect(Some(&options.adb_path)) {
        Ok(server) => server,
        Err(_) => return setup_apply_failure(1, "The pinned ADB server could not be observed"),
    };
    let catalog_observation = match CatalogObservation::new(
        catalog.identity().cloned(),
        admitted.captured().content_sha256(),
    ) {
        Ok(observation) => observation,
        Err(_) => return setup_apply_failure(1, "Catalog identity does not match its content"),
    };
    let session = match SetupSession::begin(
        &server,
        &options.serial,
        admitted.inventory().clone(),
        catalog_observation,
    ) {
        Ok(session) => session,
        Err(_) => return setup_apply_failure(1, "Current setup observation is unavailable"),
    };
    let serial = options.serial.clone();
    let expected_transport_id = session.observation.device.transport_id;
    let mut observe = || {
        SessionObservation::capture_with_catalog(&server, &serial, || {
            current_catalog_observation(&catalog).map_err(|_| SessionError::ObservationUnavailable)
        })
    };
    let mut observe_storage = || {
        let transport = server
            .select_transport_for_serial(&serial)
            .map_err(|_| SessionError::ObservationUnavailable)?;
        if transport.transport_id != expected_transport_id {
            return Err(SessionError::SessionChanged);
        }
        let volumes = super::rom::inspect_device_volumes(&server, &transport)
            .map_err(|_| SessionError::StorageEvidenceUnavailable)?;
        let current_transport = server
            .select_transport_for_serial(&serial)
            .map_err(|_| SessionError::ObservationUnavailable)?;
        if current_transport.serial != serial
            || current_transport.transport_id != expected_transport_id
        {
            return Err(SessionError::SessionChanged);
        }
        Ok(volumes)
    };
    let mut observations = SetupObservationCallbacks {
        session: &mut observe,
        storage: &mut observe_storage,
    };
    let prepared = match prepare_confirmed_setup_from_admitted_session_with_restore(
        options.configuration_root.clone(),
        UserConfigurationSource::Reference(options.saved_reference.clone()),
        &catalog,
        &admitted,
        session,
        request.restore_original_operation_id.as_deref(),
        (input, output, None),
        &mut observations,
    ) {
        Ok(PreparedSetupResult::Ready(prepared)) => *prepared,
        Ok(PreparedSetupResult::Blank { .. }) => {
            return setup_apply_failure(1, "The selected saved setup has no configuration to apply")
        }
        Err((code, message, details)) => return setup_apply_error(code, &message, details, 1),
    };
    let selected_serial = prepared.session.observation.device.serial.clone();
    let prepared_configuration = prepared.prepared.clone();
    let confirmation = prepared.confirmation.clone();
    let facts_serial = prepared.facts.serial.clone();
    let catalog_sha256 = hex::encode(admitted.captured().content_sha256());
    let mut prepared = prepared;
    let mut root_probe = |adb_path: &str, serial: &str| {
        let mut executor = ProcessAdbCommandExecutor::default();
        probe_root_with_route(&mut executor, adb_path, serial)
    };
    let expected_adb_path = options.adb_path.to_string_lossy().into_owned();
    let expected_serial = selected_serial.clone();
    let mut app_process_probe =
        |adb_path: &str,
         package_id: &str,
         android_user_id: u32,
         target: &crate::planner::TargetDeviceBinding| {
            if adb_path != expected_adb_path || target.serial != expected_serial {
                return Err("selected app target does not match the active setup session".into());
            }
            let mut device = crate::executor::adb::RealAdbDevice::new(
                adb_path.to_owned(),
                Some(target.serial.clone()),
            );
            device.app_process_running_for_user(package_id, android_user_id)
        };
    let mut revalidate_setup = || revalidate_prepared_setup(&mut prepared, &mut observations);
    run_prepared_configuration_apply_with(
        &mut engine,
        request,
        &prepared_configuration,
        &confirmation,
        facts_serial.as_deref(),
        &selected_serial,
        &catalog_sha256,
        &options,
        backup_preference,
        &mut root_probe,
        &mut revalidate_setup,
        &mut app_process_probe,
        crate::engine::configuration_apply::prepare_effect_from_confirmed_setup,
        |engine, review| engine.consent_to(review),
        |engine, consent| engine.admit_reviewed(consent),
    )
}

/// Applies a configuration request using one freshly prepared setup session.
/// The callbacks let the CLI use its live adapters and host tests use isolated fakes.
/// It verifies the bound package is stopped before review and after consent; an
/// unavailable process check blocks admission. A config step with declared
/// prerequisites is refused when the session cannot prove they are complete.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_prepared_configuration_apply_with<P, R, Q, B, C, A, CE, AE>(
    engine: &mut crate::engine::Engine,
    request: crate::engine::configuration_apply::ConfigurationApplyRequest,
    prepared: &crate::runtime_configuration::PreparedConfiguration,
    confirmation: &crate::runtime_configuration::CurrentProfileConfirmation,
    facts_serial: Option<&str>,
    selected_serial: &str,
    catalog_sha256: &str,
    options: &crate::engine::configuration_apply::ApplyOptions,
    backup_preference: super::recovery_originals::BackupPreference,
    mut root_probe: P,
    mut revalidate_setup: R,
    mut app_process_probe: Q,
    mut prepare_effect: B,
    consent_to: C,
    admit_reviewed: A,
) -> crate::ProcessOutput
where
    P: FnMut(&str, &str) -> RootProbeEvidence,
    R: FnMut() -> Result<(), (&'static str, String, Value)>,
    Q: FnMut(&str, &str, u32, &crate::planner::TargetDeviceBinding) -> Result<bool, String>,
    B: FnMut(
        crate::engine::configuration_apply::ConfigurationApplyRequest,
        crate::planner::ExecutionPlan,
        &crate::runtime_configuration::PreparedConfiguration,
        &crate::runtime_configuration::CurrentProfileConfirmation,
        &str,
        PathBuf,
        super::recovery_originals::BackupPreference,
    )
        -> Result<crate::engine::configuration_apply::ConfigurationApplyEffect, &'static str>,
    C: FnMut(
        &crate::engine::Engine,
        super::reviewed::Review,
    ) -> Result<super::reviewed::Consent, CE>,
    A: FnMut(
        &mut crate::engine::Engine,
        &mut super::reviewed::Consent,
    ) -> Result<super::reviewed::FinishedOperation, AE>,
{
    let restore_original_operation_id = request.restore_original_operation_id.clone();
    let Some(device_plan_parts) = prepared.device_plan_parts.as_ref() else {
        return setup_apply_failure(1, "configuration_write_route_unavailable");
    };
    if device_plan_parts.device_profile_ref != confirmation.profile_id
        || device_plan_parts.device_plan_ref != confirmation.device_plan_id
        || !device_plan_parts.runtime_capabilities.root_shell
        || !device_plan_parts.runtime_capabilities.app_data_write
        || selected_serial != options.serial
        || facts_serial != Some(selected_serial)
    {
        return setup_apply_failure(1, "configuration_write_route_unavailable");
    }
    let Some(adb_path) = options.adb_path.to_str() else {
        return setup_apply_failure(1, "configuration_write_route_unavailable");
    };
    let profile_capabilities = device_plan_parts.runtime_capabilities.clone();
    let initial_probe = root_probe(adb_path, selected_serial);
    let runtime_availability = match configuration_apply_runtime_capability_availability(
        &profile_capabilities,
        &initial_probe,
    ) {
        Ok(availability) => availability,
        Err(code) => return setup_apply_failure(1, code),
    };
    if let Err((code, message, details)) = revalidate_setup() {
        return setup_apply_error(code, &message, details, 1);
    }
    let planned = match crate::runtime_configuration::plan_confirmed_saved_configuration_for_apply(
        prepared,
        confirmation,
        runtime_availability.clone(),
        backup_preference.enabled,
        restore_original_operation_id.as_deref(),
    ) {
        Ok(planned) => planned,
        Err(error) => return setup_apply_failure(1, error.code()),
    };
    let Some(mut plan) = planned.plan else {
        let code = planned
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.severity == "error")
            .map(|diagnostic| diagnostic.code.as_str())
            .unwrap_or("configuration_apply_plan_unavailable");
        return setup_apply_failure(1, code);
    };
    let mut configuration_steps = std::mem::take(&mut plan.steps)
        .into_iter()
        .filter(|step| {
            step.type_name == "copy_files"
                && step.app_id.as_deref() == Some("retroarch")
                && crate::executor::retroarch_config_write_artifact_for_review(step).is_some()
        })
        .collect::<Vec<_>>();
    if configuration_steps.len() != 1 {
        return setup_apply_failure(1, "configuration_apply_plan_unavailable");
    }
    let configuration_step = configuration_steps.remove(0);
    if !configuration_step.dependencies.is_empty() {
        return setup_apply_failure(1, "configuration_apply_prerequisite_unverified");
    }
    plan.steps.push(configuration_step);
    let Some(target_device) = plan.target_device.clone() else {
        return setup_apply_failure(1, "configuration_write_route_unavailable");
    };
    if target_device.serial != selected_serial {
        return setup_apply_failure(1, "configuration_write_route_unavailable");
    }
    let request_for_waiver = request.clone();
    let plan_for_waiver = plan.clone();
    let mut effect = match prepare_effect(
        request,
        plan,
        prepared,
        confirmation,
        catalog_sha256,
        options.adb_path.clone(),
        backup_preference,
    ) {
        Ok(effect) => effect,
        Err(message) => return setup_apply_failure(1, message),
    };
    if let Some(operation_id) = restore_original_operation_id.as_deref() {
        let target = effect.recovery_original_target();
        let original = match engine.read_configuration_backup_for_target(operation_id, &target) {
            Ok(original) => original,
            Err(_) => return setup_apply_failure(1, "configuration_recovery_original_unavailable"),
        };
        if effect.use_recovery_original(original).is_err() {
            return setup_apply_failure(1, "configuration_recovery_original_incompatible");
        }
    }
    let (package_id, android_user_id) = effect.target_app_process_binding();
    let package_id = package_id.to_owned();
    if let Err((code, message, details)) = revalidate_setup() {
        return setup_apply_error(code, &message, details, 1);
    }
    let initial_app_process =
        app_process_probe(adb_path, &package_id, android_user_id, &target_device);
    if let Err((code, message, details)) = revalidate_setup() {
        return setup_apply_error(code, &message, details, 1);
    }
    match initial_app_process {
        Ok(false) => {}
        Ok(true) => return setup_apply_failure(1, "configuration_apply_app_running"),
        Err(_) => return setup_apply_failure(1, "configuration_apply_app_process_unverified"),
    }
    let expected_runtime_availability = runtime_availability;
    let selected_serial = selected_serial.to_owned();
    let adb_path = adb_path.to_owned();
    let revalidate = || {
        revalidate_setup().map_err(|(code, _, _)| code.to_string())?;
        let current_probe = root_probe(&adb_path, &selected_serial);
        revalidate_setup().map_err(|(code, _, _)| code.to_string())?;
        revalidate_configuration_apply_root_route(
            &profile_capabilities,
            &expected_runtime_availability,
            &current_probe,
        )
        .map_err(str::to_owned)?;
        let app_running =
            app_process_probe(&adb_path, &package_id, android_user_id, &target_device)
                .map_err(|_| "configuration_apply_app_process_unverified".to_owned())?;
        revalidate_setup().map_err(|(code, _, _)| code.to_string())?;
        if app_running {
            return Err("configuration_apply_app_running".to_owned());
        }
        Ok(())
    };
    let mut prepare_backup_waiver =
        |engine: &mut crate::engine::Engine,
         evidence: crate::engine::configuration_apply::ConfigurationBackupFailureEvidence,
         failed_review_digest: &str| {
            let mut effect = prepare_effect(
                request_for_waiver.clone(),
                plan_for_waiver.clone(),
                prepared,
                confirmation,
                catalog_sha256,
                options.adb_path.clone(),
                backup_preference,
            )?;
            if let Some(operation_id) = restore_original_operation_id.as_deref() {
                let target = effect.recovery_original_target();
                let original = engine
                    .read_configuration_backup_for_target(operation_id, &target)
                    .map_err(|_| "configuration recovery original is unavailable")?;
                effect.use_recovery_original(original)?;
            }
            effect.apply_backup_failure_waiver(evidence, failed_review_digest)?;
            Ok(effect)
        };
    crate::engine::configuration_apply::review_and_apply_with_hooks(
        engine,
        effect,
        options,
        revalidate,
        (
            |review, approved_digest| {
                super::rom::confirm_configuration_review(review, approved_digest).map_err(|_| ())
            },
            &mut prepare_backup_waiver,
        ),
        consent_to,
        admit_reviewed,
    )
}

/// Combines the selected profile's app-data support with the current root probe.
/// The profile supplies capability support; the probe supplies a live root route.
pub(super) fn configuration_apply_runtime_capability_availability(
    profile_capabilities: &crate::planner::RuntimeCapabilities,
    root_probe: &RootProbeEvidence,
) -> Result<crate::runtime_configuration::RuntimeCapabilityAvailability, &'static str> {
    if !profile_capabilities.root_shell || !profile_capabilities.app_data_write {
        return Err("configuration_write_route_unavailable");
    }
    match (&root_probe.outcome, root_probe.route) {
        (RootProbeOutcome::Granted, Some(route)) => Ok(
            crate::runtime_configuration::RuntimeCapabilityAvailability {
                root_shell: true,
                app_data_write: profile_capabilities.app_data_write,
                root_shell_route: Some(route),
            },
        ),
        _ => Err("configuration_write_route_unavailable"),
    }
}

/// Requires the reviewed route and capability facts to remain current.
pub(super) fn revalidate_configuration_apply_root_route(
    profile_capabilities: &crate::planner::RuntimeCapabilities,
    expected: &crate::runtime_configuration::RuntimeCapabilityAvailability,
    root_probe: &RootProbeEvidence,
) -> Result<(), &'static str> {
    let current =
        configuration_apply_runtime_capability_availability(profile_capabilities, root_probe)?;
    if &current != expected {
        return Err("configuration_write_route_changed");
    }
    Ok(())
}

fn setup_apply_failure(exit_code: i32, message: &str) -> crate::ProcessOutput {
    crate::ProcessOutput {
        exit_code,
        stdout: String::new(),
        stderr: format!("{message}\n"),
    }
}

fn setup_apply_error(
    code: &str,
    message: &str,
    details: Value,
    exit_code: i32,
) -> crate::ProcessOutput {
    let value = json!({"code": code, "message": message, "details": details});
    crate::ProcessOutput {
        exit_code,
        stdout: String::new(),
        stderr: format!("{}\n", serde_json::to_string(&value).unwrap_or_default()),
    }
}

#[derive(Clone, Debug)]
struct SetupCliOptions {
    catalog_root: PathBuf,
    configuration_root: Option<PathBuf>,
    saved_reference: String,
    adb_path: Option<PathBuf>,
    serial: String,
}

impl SetupCliOptions {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut values = std::collections::BTreeMap::new();
        let mut index = 0;
        while index < args.len() {
            let flag = args[index].as_str();
            let value = args
                .get(index + 1)
                .ok_or_else(|| format!("{flag} requires a value"))?;
            if !matches!(
                flag,
                "--catalog-root" | "--saved" | "--serial" | "--adb" | "--config-root"
            ) || values.insert(flag.to_string(), value.clone()).is_some()
            {
                return Err(format!("invalid or repeated option '{flag}'"));
            }
            index += 2;
        }
        let required = |name: &str| {
            values
                .get(name)
                .cloned()
                .ok_or_else(|| format!("{name} is required"))
        };
        Ok(Self {
            catalog_root: PathBuf::from(required("--catalog-root")?),
            configuration_root: values.get("--config-root").map(PathBuf::from),
            saved_reference: required("--saved")?,
            adb_path: values.get("--adb").map(PathBuf::from),
            serial: required("--serial")?,
        })
    }
}

fn setup_usage() -> &'static str {
    "usage: emuchef engine setup describe --catalog-root PATH --saved REF --serial SERIAL [--adb PATH] [--config-root PATH]"
}

fn describe_saved_setup<R: BufRead, W: Write>(
    options: SetupCliOptions,
    input: &mut R,
    output: &mut W,
) -> Result<Value, (&'static str, String, Value)> {
    let engine = crate::engine::Engine::open_read_only();
    engine.ensure_existing_admission_clear().map_err(|_| {
        (
            "engine_admission_blocked",
            "Existing Engine state blocks this description.".to_string(),
            Value::Null,
        )
    })?;
    let catalog = CatalogSnapshot::legacy_local(&options.catalog_root).map_err(|_| {
        (
            "catalog_unavailable",
            "Catalog source is unavailable.".to_string(),
            Value::Null,
        )
    })?;
    let captured = capture_saved_setup_catalog(catalog.root()).map_err(|error| {
        (
            error.code(),
            "Catalog source could not be captured.".to_string(),
            Value::Null,
        )
    })?;
    let admitted = crate::runtime_configuration::ConfirmedSavedCatalog::from_captured(captured)
        .map_err(|error| {
            (
                error.code(),
                "Catalog contents could not be admitted for setup.".to_string(),
                error
                    .diagnostic_count()
                    .map_or(Value::Null, |count| json!({"diagnosticCount": count})),
            )
        })?;
    let server = DirectAdbServer::connect(options.adb_path.as_deref()).map_err(|_| {
        (
            "device_observation_unavailable",
            "The pinned ADB server could not be observed.".to_string(),
            Value::Null,
        )
    })?;
    let catalog_observation = CatalogObservation::new(
        catalog.identity().cloned(),
        admitted.captured().content_sha256(),
    )
    .map_err(|_| {
        (
            "catalog_unavailable",
            "Catalog identity does not match its content".to_string(),
            Value::Null,
        )
    })?;
    let session = SetupSession::begin(
        &server,
        &options.serial,
        admitted.inventory().clone(),
        catalog_observation.clone(),
    )
    .map_err(|error| {
        (
            "setup_observation_unavailable",
            format!("{error:?}"),
            Value::Null,
        )
    })?;
    let serial = options.serial.clone();
    let expected_transport_id = session.observation.device.transport_id;
    let mut observe = || {
        engine
            .ensure_existing_admission_clear()
            .map_err(|_| SessionError::AdmissionBlocked)?;
        let observation = SessionObservation::capture_with_catalog(&server, &serial, || {
            current_catalog_observation(&catalog).map_err(|_| SessionError::ObservationUnavailable)
        })?;
        engine
            .ensure_existing_admission_clear()
            .map_err(|_| SessionError::AdmissionBlocked)?;
        Ok(observation)
    };
    let mut observe_storage = || observe_setup_storage(&server, &serial, expected_transport_id);
    let mut observations = SetupObservationCallbacks {
        session: &mut observe,
        storage: &mut observe_storage,
    };
    describe_saved_setup_from_admitted_session(
        options,
        &catalog,
        &admitted,
        session,
        input,
        output,
        &mut observations,
    )
}

fn observe_setup_storage(
    server: &DirectAdbServer,
    serial: &str,
    expected_transport_id: u64,
) -> Result<Vec<DeviceVolume>, SessionError> {
    let transport = server
        .select_transport_for_serial(serial)
        .map_err(|_| SessionError::ObservationUnavailable)?;
    if transport.transport_id != expected_transport_id {
        return Err(SessionError::SessionChanged);
    }
    let volumes = super::rom::inspect_device_volumes(server, &transport)
        .map_err(|_| SessionError::StorageEvidenceUnavailable)?;
    let current_transport = server
        .select_transport_for_serial(serial)
        .map_err(|_| SessionError::ObservationUnavailable)?;
    if current_transport.serial != serial || current_transport.transport_id != expected_transport_id
    {
        return Err(SessionError::SessionChanged);
    }
    Ok(volumes)
}

/// Supplies fresh device and storage evidence during one CLI invocation.
struct SetupObservationCallbacks<'a, F, G> {
    session: &'a mut F,
    storage: &'a mut G,
}

fn describe_saved_setup_from_admitted_session<R, W, F, G>(
    options: SetupCliOptions,
    catalog: &CatalogSnapshot,
    admitted: &crate::runtime_configuration::ConfirmedSavedCatalog,
    session: SetupSession,
    input: &mut R,
    output: &mut W,
    observations: &mut SetupObservationCallbacks<'_, F, G>,
) -> Result<Value, (&'static str, String, Value)>
where
    R: BufRead,
    W: Write,
    F: FnMut() -> Result<SessionObservation, SessionError>,
    G: FnMut() -> Result<Vec<DeviceVolume>, SessionError>,
{
    let prepared = prepare_confirmed_setup_from_admitted_session(
        options.configuration_root,
        UserConfigurationSource::Reference(options.saved_reference),
        catalog,
        admitted,
        session,
        (input, output, None),
        observations,
    )?;
    let prepared = match prepared {
        PreparedSetupResult::Ready(prepared) => *prepared,
        PreparedSetupResult::Blank { selection, facts } => {
            let facts = *facts;
            let identity = sanitized_selection_identity(&selection, facts.serial.as_deref());
            return Ok(json!({
                "status": "blank_setup",
                "profileId": identity["profileId"],
                "devicePlan": identity["devicePlan"],
                "selectedRecipes": [],
                "currentDevice": safe_device_facts(&facts),
            }));
        }
    };
    let description =
        crate::runtime_configuration::project_configuration_description(prepared.prepared.clone());
    sanitized_description_with_external_templates(
        &description,
        &prepared.selection,
        &prepared.facts,
        &prepared.setup_locations,
        &prepared.prepared.external_template_captures,
    )
    .map_err(|error| ("description_serialization_failed", error, Value::Null))
}

struct PreparedSetupContext {
    session: SetupSession,
    selection: SetupSelection,
    facts: crate::device_probe::DetectedDeviceFacts,
    confirmation: crate::runtime_configuration::CurrentProfileConfirmation,
    prepared: crate::runtime_configuration::PreparedConfiguration,
    setup_locations: Vec<SelectedSetupLocation>,
}

enum PreparedSetupResult {
    Blank {
        selection: SetupSelection,
        facts: Box<crate::device_probe::DetectedDeviceFacts>,
    },
    Ready(Box<PreparedSetupContext>),
}

fn prepare_confirmed_setup_from_admitted_session<R, W, F, G>(
    configuration_root: Option<PathBuf>,
    setup_input: UserConfigurationSource,
    catalog: &CatalogSnapshot,
    admitted: &crate::runtime_configuration::ConfirmedSavedCatalog,
    session: SetupSession,
    io: (
        &mut R,
        &mut W,
        Option<&crate::runtime_configuration::ConfirmedExternalTemplateCapture>,
    ),
    observations: &mut SetupObservationCallbacks<'_, F, G>,
) -> Result<PreparedSetupResult, (&'static str, String, Value)>
where
    R: BufRead,
    W: Write,
    F: FnMut() -> Result<SessionObservation, SessionError>,
    G: FnMut() -> Result<Vec<DeviceVolume>, SessionError>,
{
    prepare_confirmed_setup_from_admitted_session_with_restore(
        configuration_root,
        setup_input,
        catalog,
        admitted,
        session,
        None,
        io,
        observations,
    )
}

#[allow(clippy::too_many_arguments)]
fn prepare_confirmed_setup_from_admitted_session_with_restore<R, W, F, G>(
    configuration_root: Option<PathBuf>,
    setup_input: UserConfigurationSource,
    catalog: &CatalogSnapshot,
    admitted: &crate::runtime_configuration::ConfirmedSavedCatalog,
    mut session: SetupSession,
    restore_original_operation_id: Option<&str>,
    io: (
        &mut R,
        &mut W,
        Option<&crate::runtime_configuration::ConfirmedExternalTemplateCapture>,
    ),
    observations: &mut SetupObservationCallbacks<'_, F, G>,
) -> Result<PreparedSetupResult, (&'static str, String, Value)>
where
    R: BufRead,
    W: Write,
    F: FnMut() -> Result<SessionObservation, SessionError>,
    G: FnMut() -> Result<Vec<DeviceVolume>, SessionError>,
{
    let (input, output, verified_library_template) = io;
    let selection = match session.accept_automatic_after_observation((observations.session)()) {
        Ok(selection) => selection.clone(),
        Err(SessionError::ChoiceRequired) => {
            let choice = read_offer_choice(&session, input, output)?;
            session
                .accept_choice_after_observation((observations.session)(), &choice)
                .map_err(setup_session_error)?
                .clone()
        }
        Err(error) => return Err(setup_session_error(error)),
    };
    let saved = match setup_input {
        UserConfigurationSource::Inline(saved) => *saved,
        UserConfigurationSource::Reference(saved_reference) => {
            crate::user_configuration::load_user_configuration_reference(
                configuration_root.as_deref(),
                &saved_reference,
            )
            .map_err(|error| {
                (
                    error.code,
                    "Saved setup could not be loaded.".to_string(),
                    Value::Null,
                )
            })?
            .1
        }
    };
    let facts = session.facts().clone();
    let confirmation = crate::runtime_configuration::CurrentProfileConfirmation {
        profile_id: selection.profile_id.clone(),
        device_plan_id: selection.plan_id.clone(),
        catalog: catalog.clone(),
        facts: facts.clone(),
    };
    let mut request = crate::runtime_configuration::ConfigurationContextRequest {
        catalog: catalog.clone(),
        configuration_root,
        user_configuration: Some(
            crate::runtime_configuration::UserConfigurationSource::Inline(Box::new(saved.clone())),
        ),
        device_plan: Some(selection.plan_id.clone()),
        selected_recipes: Some(saved.selected_recipes.clone()),
        explicit_bindings: Default::default(),
        device_context: Some(crate::runtime_configuration::DeviceContextOverride {
            manufacturer: facts.manufacturer.clone(),
            model: facts.model.clone(),
            android_version: facts.android_version,
            android_api_level: facts.android_api_level,
            device_tags: None,
        }),
        target_device: Some(crate::planner::TargetDeviceBinding {
            serial: facts.serial.clone().unwrap_or_default(),
            manufacturer: facts.manufacturer.clone(),
            model: facts.model.clone(),
            android_api_level: facts.android_api_level,
        }),
        runtime_capability_availability: None,
    };
    let initial_prepared =
        crate::runtime_configuration::prepare_confirmed_saved_configuration_from_catalog_with_templates(
            request.clone(),
            saved.clone(),
            &confirmation,
            admitted,
            None,
            verified_library_template,
            restore_original_operation_id,
        );
    let initial_prepared = match initial_prepared {
        Ok(prepared) => prepared,
        Err("saved_setup_blank") => {
            session
                .revalidate_before_result_after_observation((observations.session)())
                .map_err(setup_session_error)?;
            return Ok(PreparedSetupResult::Blank {
                selection,
                facts: Box::new(facts),
            });
        }
        Err(code) => return Err((code, setup_error_message(code).to_string(), Value::Null)),
    };
    let retained_templates = initial_prepared.external_template_captures.clone();
    let initial_description =
        crate::runtime_configuration::project_configuration_description(initial_prepared.clone());
    let location_inputs = setup_location_inputs(&initial_description);
    let mut setup_locations = Vec::new();
    let prepared = if location_inputs.is_empty() {
        initial_prepared
    } else {
        let volumes = (observations.storage)().map_err(setup_session_error)?;
        let locations = read_setup_location_selections(
            &location_inputs,
            &volumes,
            session.offer.offer_id.0,
            input,
            output,
        )
        .map_err(|(code, message, mut details)| {
            sanitize_typed_projection(&mut details, facts.serial.as_deref());
            (code, message, details)
        })?;
        session
            .revalidate_before_result_after_observation((observations.session)())
            .map_err(setup_session_error)?;
        let selected_volumes = (observations.storage)().map_err(setup_session_error)?;
        if !selected_locations_match_volumes(&locations, &selected_volumes) {
            return Err(storage_reselection_required(
                &locations,
                facts.serial.as_deref(),
            ));
        }
        for location in &locations {
            request.explicit_bindings.insert(
                location.input.key.clone(),
                Value::String(location.id.clone()),
            );
        }
        setup_locations = locations;
        match crate::runtime_configuration::prepare_confirmed_saved_configuration_from_catalog_with_templates(
            request,
            saved,
            &confirmation,
            admitted,
            Some(&retained_templates),
            verified_library_template,
            restore_original_operation_id,
        ) {
            Ok(prepared) => prepared,
            Err("saved_setup_blank") => {
                session
                    .revalidate_before_result_after_observation((observations.session)())
                    .map_err(setup_session_error)?;
                return Ok(PreparedSetupResult::Blank {
                    selection,
                    facts: Box::new(facts),
                });
            }
            Err(code) => return Err((code, setup_error_message(code).to_string(), Value::Null)),
        }
    };
    let prepared = PreparedSetupContext {
        session,
        selection,
        facts,
        confirmation,
        prepared,
        setup_locations,
    };
    let mut prepared = prepared;
    revalidate_prepared_setup(&mut prepared, observations)?;
    Ok(PreparedSetupResult::Ready(Box::new(prepared)))
}

fn revalidate_prepared_setup<F, G>(
    prepared: &mut PreparedSetupContext,
    observations: &mut SetupObservationCallbacks<'_, F, G>,
) -> Result<(), (&'static str, String, Value)>
where
    F: FnMut() -> Result<SessionObservation, SessionError>,
    G: FnMut() -> Result<Vec<DeviceVolume>, SessionError>,
{
    prepared
        .session
        .revalidate_before_result_after_observation((observations.session)())
        .map_err(setup_session_error)?;
    if !prepared.setup_locations.is_empty() {
        let current_volumes = (observations.storage)().map_err(setup_session_error)?;
        if !selected_locations_match_volumes(&prepared.setup_locations, &current_volumes) {
            return Err(storage_reselection_required(
                &prepared.setup_locations,
                prepared.facts.serial.as_deref(),
            ));
        }
        prepared
            .session
            .revalidate_before_result_after_observation((observations.session)())
            .map_err(setup_session_error)?;
        let final_volumes = (observations.storage)().map_err(setup_session_error)?;
        if !selected_locations_match_volumes(&prepared.setup_locations, &final_volumes) {
            return Err(storage_reselection_required(
                &prepared.setup_locations,
                prepared.facts.serial.as_deref(),
            ));
        }
        prepared
            .session
            .revalidate_before_result_after_observation((observations.session)())
            .map_err(setup_session_error)?;
    }
    crate::runtime_configuration::revalidate_confirmed_external_templates(
        &prepared.prepared.external_template_captures,
    )
    .map_err(|code| (code, setup_error_message(code).to_string(), Value::Null))?;
    Ok(())
}

fn current_catalog_observation(
    catalog: &CatalogSnapshot,
) -> Result<CatalogObservation, (&'static str, String, Value)> {
    let captured = capture_saved_setup_catalog(catalog.root()).map_err(|error| {
        (
            error.code(),
            "Catalog source could not be revalidated.".to_string(),
            Value::Null,
        )
    })?;
    CatalogObservation::new(catalog.identity().cloned(), captured.content_sha256()).map_err(|_| {
        (
            "catalog_integrity_mismatch",
            "Catalog source identity no longer matches its content.".to_string(),
            Value::Null,
        )
    })
}

fn read_offer_choice<R: BufRead, W: Write>(
    session: &SetupSession,
    input: &mut R,
    output: &mut W,
) -> Result<SetupChoice, (&'static str, String, Value)> {
    let details = offer_details(session.offer(), session.facts().serial.as_deref());
    writeln!(output, "Choose a profile and plan from this offer:")
        .and_then(|_| {
            for choice in session.offer().choices() {
                writeln!(
                    output,
                    "  {} ({}) / {} ({}){}",
                    terminal_safe_display_text(&choice.profile_id),
                    terminal_safe_display_text(&choice.profile_name),
                    terminal_safe_display_text(&choice.plan_id),
                    terminal_safe_display_text(&choice.plan_name),
                    if choice.generic { " [generic]" } else { "" }
                )?;
            }
            writeln!(output, "Enter: <profile-id> <plan-id> [ack-generic]")?;
            output.flush()
        })
        .map_err(|_| {
            (
                "setup_choice_unavailable",
                "The current offer could not be displayed.".to_string(),
                Value::Null,
            )
        })?;
    let mut line = String::new();
    let bytes = input.read_line(&mut line).map_err(|_| {
        (
            "setup_choice_unavailable",
            "The current offer response could not be read.".to_string(),
            details.clone(),
        )
    })?;
    if bytes == 0 {
        return Err((
            "setup_selection_required",
            "An affirmative choice for this offer is required.".to_string(),
            details,
        ));
    }
    let tokens = line.split_whitespace().collect::<Vec<_>>();
    let (profile_id, plan_id, acknowledge_generic) = match tokens.as_slice() {
        [profile_id, plan_id] => (*profile_id, *plan_id, false),
        [profile_id, plan_id, "ack-generic"] => (*profile_id, *plan_id, true),
        _ => {
            return Err((
                "setup_choice_invalid",
                "Enter one offered profile and plan, with ack-generic for a generic profile."
                    .to_string(),
                details,
            ));
        }
    };
    session
        .offer()
        .choice_for(
            session.offer().offer_id(),
            profile_id,
            plan_id,
            acknowledge_generic,
        )
        .map_err(|error| {
            (
                "setup_choice_invalid",
                setup_session_error_message(error).to_string(),
                details,
            )
        })
}

fn terminal_safe_display_text(value: &str) -> String {
    if contains_absolute_path(value) {
        return "[omitted]".to_string();
    }
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if character.is_control() {
            escaped.extend(character.escape_default());
        } else {
            escaped.push(character);
        }
    }
    escaped
}

fn offer_details(offer: &SetupOffer, serial: Option<&str>) -> Value {
    let mut dynamic_details = json!({
        "incompleteProfileIds": offer.incomplete_profile_ids,
        "choices": offer.choices().iter().map(|choice| json!({
            "profileId": choice.profile_id,
            "profileName": choice.profile_name,
            "planId": choice.plan_id,
            "planName": choice.plan_name,
            "generic": choice.generic,
        })).collect::<Vec<_>>(),
    });
    sanitize_typed_projection(&mut dynamic_details, serial);
    json!({
        "resolutionStatus": offer.resolution_status,
        "requiresExplicitChoice": offer.resolver_requires_explicit_choice,
        "requiresPlanSelection": offer.requires_plan_selection,
        "incompleteProfileIds": dynamic_details["incompleteProfileIds"],
        "choices": dynamic_details["choices"],
    })
}

fn sanitized_selection_identity(selection: &SetupSelection, serial: Option<&str>) -> Value {
    let mut identity = json!({
        "profileId": selection.profile_id,
        "devicePlan": selection.plan_id,
    });
    sanitize_typed_projection(&mut identity, serial);
    identity
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SetupLocationInput {
    key: String,
    label: String,
}

/// A logical location choice paired with the observed volume that supports it.
#[derive(Debug)]
struct SelectedSetupLocation {
    input: SetupLocationInput,
    id: String,
    name: String,
    volume_kind: StorageTargetVolumeKind,
    relative_path: String,
    observed_volume: DeviceVolume,
}

fn setup_location_inputs(
    description: &crate::runtime_configuration::ConfigurationDescription,
) -> Vec<SetupLocationInput> {
    description
        .inputs
        .iter()
        .filter_map(|input| {
            let object = input.as_object()?;
            if object.get("type").and_then(Value::as_str) != Some("setup_location_ref") {
                return None;
            }
            let required = object
                .get("required")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_value = object.get("value").is_some_and(|value| !value.is_null());
            if !required && !has_value {
                return None;
            }
            let recipe_id = object.get("recipeId")?.as_str()?.to_string();
            let input_id = object.get("inputId")?.as_str()?.to_string();
            let key = object
                .get("key")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("{recipe_id}/{input_id}"));
            Some(SetupLocationInput {
                key,
                label: object
                    .get("label")
                    .and_then(Value::as_str)
                    .filter(|label| !label.is_empty())
                    .unwrap_or(&input_id)
                    .to_string(),
            })
        })
        .collect()
}

fn read_setup_location_selections<R: BufRead, W: Write>(
    inputs: &[SetupLocationInput],
    volumes: &[DeviceVolume],
    offer_id: u64,
    input: &mut R,
    output: &mut W,
) -> Result<Vec<SelectedSetupLocation>, (&'static str, String, Value)> {
    let candidates = volumes
        .iter()
        .filter(|volume| volume.status == VolumeStatus::Available)
        .filter(|volume| {
            matches!(
                volume.setup_location_kind,
                Some(DeviceVolumeKind::InternalShared | DeviceVolumeKind::RemovableSd)
            ) && volume.mount_root.is_some()
                && !volume.identity_token.is_empty()
                && !volume.continuity_token.is_empty()
                && volumes
                    .iter()
                    .filter(|other| other.identity_token == volume.identity_token)
                    .count()
                    == 1
        })
        .collect::<Vec<_>>();

    let mut selected = Vec::with_capacity(inputs.len());
    for (index, setup_input) in inputs.iter().enumerate() {
        if candidates.is_empty() {
            return Err((
                "setup_storage_reselection_required",
                "No current supported storage volume is available for this setup input."
                    .to_string(),
                json!({"inputKey": setup_input.key, "availableChoiceCount": 0}),
            ));
        }
        let labels = setup_volume_labels(&candidates).ok_or_else(|| {
            (
                "setup_storage_reselection_required",
                "Current storage choices cannot be distinguished safely.".to_string(),
                json!({"inputKey": setup_input.key}),
            )
        })?;

        writeln!(
            output,
            "Choose current storage for {}:",
            terminal_safe_display_text(&setup_input.label)
        )
        .and_then(|_| {
            for (choice_index, label) in labels.iter().enumerate() {
                writeln!(output, "  {}. {label}", choice_index + 1)?;
            }
            write!(output, "Enter a volume number [1-{}]: ", labels.len())?;
            output.flush()
        })
        .map_err(|_| {
            (
                "setup_storage_choice_unavailable",
                "The current storage choices could not be displayed.".to_string(),
                json!({"inputKey": setup_input.key}),
            )
        })?;
        let mut line = String::new();
        let bytes = input.read_line(&mut line).map_err(|_| {
            (
                "setup_storage_choice_unavailable",
                "The storage choice could not be read.".to_string(),
                json!({"inputKey": setup_input.key}),
            )
        })?;
        if bytes == 0 {
            return Err((
                "setup_storage_reselection_required",
                "A fresh storage choice is required for this setup input.".to_string(),
                json!({"inputKey": setup_input.key, "choices": labels}),
            ));
        }
        let choice = line
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|choice| (1..=candidates.len()).contains(choice))
            .ok_or_else(|| {
                (
                    "setup_storage_choice_invalid",
                    "Choose one storage number from the current offer.".to_string(),
                    json!({"inputKey": setup_input.key, "choices": labels}),
                )
            })?;

        write!(output, "Relative folder under this volume [EmuChef]: ")
            .and_then(|_| output.flush())
            .map_err(|_| {
                (
                    "setup_storage_choice_unavailable",
                    "The storage folder prompt could not be displayed.".to_string(),
                    json!({"inputKey": setup_input.key}),
                )
            })?;
        line.clear();
        let bytes = input.read_line(&mut line).map_err(|_| {
            (
                "setup_storage_choice_unavailable",
                "The storage folder could not be read.".to_string(),
                json!({"inputKey": setup_input.key}),
            )
        })?;
        if bytes == 0 {
            return Err((
                "setup_storage_reselection_required",
                "A fresh storage folder is required for this setup input.".to_string(),
                json!({"inputKey": setup_input.key}),
            ));
        }
        let relative_path = if line.trim().is_empty() {
            "EmuChef"
        } else {
            line.trim()
        };
        let volume = candidates[choice - 1];
        let location =
            setup_location_selection(setup_input, volume, offer_id, index, relative_path).map_err(
                |_| {
                    (
                        "setup_storage_choice_invalid",
                        "The selected storage folder is invalid.".to_string(),
                        json!({"inputKey": setup_input.key}),
                    )
                },
            )?;
        selected.push(SelectedSetupLocation {
            input: setup_input.clone(),
            id: location.id,
            name: location.name,
            volume_kind: location.volume_kind,
            relative_path: location.relative_path,
            observed_volume: location.observed_volume,
        });
    }
    Ok(selected)
}

/// Show indexed removable-volume choices without displaying their mount identifiers.
fn setup_volume_labels(candidates: &[&DeviceVolume]) -> Option<Vec<String>> {
    let mut removable_index = 0;
    let mut removable_names = std::collections::BTreeSet::new();
    let labels = candidates
        .iter()
        .map(|volume| match volume.setup_location_kind {
            Some(DeviceVolumeKind::InternalShared) => Some("Internal shared storage".to_string()),
            Some(DeviceVolumeKind::RemovableSd) => {
                removable_index += 1;
                let mount_name = volume
                    .mount_root
                    .as_deref()?
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()?;
                if mount_name.is_empty()
                    || mount_name.len() > 64
                    || !mount_name.chars().all(|character| {
                        character.is_ascii_alphanumeric() || "-_.".contains(character)
                    })
                    || !removable_names.insert(mount_name.to_string())
                {
                    return None;
                }
                Some(format!("Removable SD storage {removable_index}"))
            }
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    let unique = labels.iter().collect::<std::collections::BTreeSet<_>>();
    (unique.len() == labels.len()).then_some(labels)
}

fn setup_location_selection(
    input: &SetupLocationInput,
    volume: &DeviceVolume,
    offer_id: u64,
    input_index: usize,
    relative_path: &str,
) -> Result<SelectedSetupLocation, String> {
    let volume_kind = match volume.setup_location_kind {
        Some(DeviceVolumeKind::InternalShared) => StorageTargetVolumeKind::InternalShared,
        Some(DeviceVolumeKind::RemovableSd) => StorageTargetVolumeKind::RemovableSd,
        _ => return Err("unsupported storage volume".to_string()),
    };
    let mount_root = volume
        .mount_root
        .as_deref()
        .ok_or_else(|| "storage root is unavailable".to_string())?;
    crate::storage_targets::validate_volume_root(volume_kind, mount_root)?;
    let name = crate::storage_targets::validate_setup_location_name(match volume_kind {
        StorageTargetVolumeKind::InternalShared => "Internal shared storage",
        StorageTargetVolumeKind::RemovableSd => "Removable SD storage",
    })?;
    let relative_path = crate::storage_targets::validate_relative_location_path(relative_path)?;
    Ok(SelectedSetupLocation {
        input: input.clone(),
        id: format!("setup-session-{offer_id}-{}", input_index + 1),
        name,
        volume_kind,
        relative_path,
        observed_volume: volume.clone(),
    })
}

fn selected_locations_match_volumes(
    selected: &[SelectedSetupLocation],
    current_volumes: &[DeviceVolume],
) -> bool {
    selected.iter().all(|location| {
        let mut current = current_volumes
            .iter()
            .filter(|volume| volume.identity_token == location.observed_volume.identity_token);
        current
            .next()
            .is_some_and(|volume| volume == &location.observed_volume && current.next().is_none())
    })
}

fn storage_reselection_required(
    selected: &[SelectedSetupLocation],
    serial: Option<&str>,
) -> (&'static str, String, Value) {
    let mut details = json!({
        "inputKeys": selected
            .iter()
            .map(|location| location.input.key.clone())
            .collect::<Vec<_>>()
    });
    sanitize_typed_projection(&mut details, serial);
    (
        "setup_storage_reselection_required",
        "Selected storage changed; choose current storage again.".to_string(),
        details,
    )
}

fn setup_session_error(error: SessionError) -> (&'static str, String, Value) {
    (
        match error {
            SessionError::ChoiceRequired => "setup_selection_required",
            SessionError::AdmissionBlocked => "engine_admission_blocked",
            SessionError::StorageEvidenceUnavailable => "setup_storage_reselection_required",
            _ => "setup_session_changed",
        },
        setup_session_error_message(error).to_string(),
        Value::Null,
    )
}

fn setup_session_error_message(error: SessionError) -> &'static str {
    match error {
        SessionError::CatalogEvidenceInvalid => "Catalog evidence is invalid.",
        SessionError::ObservationUnavailable => "Current device evidence is unavailable.",
        SessionError::StorageEvidenceUnavailable => {
            "Current storage evidence is unavailable; choose current storage again."
        }
        SessionError::ResolverUnavailable => "Device profile resolution is unavailable.",
        SessionError::OfferIdentityExhausted => "A current selection offer could not be created.",
        SessionError::OfferChanged => "The selection offer is stale.",
        SessionError::SelectionAlreadyAccepted => "A selection was already accepted.",
        SessionError::ChoiceRequired => "An affirmative choice for the current offer is required.",
        SessionError::ChoiceNotOffered => {
            "The selected profile and plan are not in the current offer."
        }
        SessionError::GenericAcknowledgementRequired => {
            "Generic profile limitations must be acknowledged."
        }
        SessionError::AdmissionBlocked => "Existing Engine state blocks this description.",
        SessionError::SessionChanged => "Device or catalog evidence changed during selection.",
    }
}

fn setup_error_message(code: &'static str) -> &'static str {
    match code {
        "profile_confirmation_required" => "Current profile confirmation is required.",
        "profile_confirmation_stale" => "Current profile confirmation is stale.",
        "saved_device_plan_mismatch" => "Saved setup requires plan reselection or repair.",
        "saved_configuration_repair_required" => "Saved setup requires explicit repair.",
        "saved_recipe_selection_mismatch" => "Saved recipe selection changed.",
        "profile_identification_incomplete" => "Profile evidence is incomplete.",
        "confirmed_profile_ineligible" => "The selected profile is not currently eligible.",
        "profile_eligibility_unavailable" => "Current profile eligibility is unavailable.",
        _ => "Saved setup could not be prepared against current facts.",
    }
}

fn safe_device_facts(facts: &DetectedDeviceFacts) -> Value {
    sanitize_json(
        json!({
            "manufacturer": facts.manufacturer,
            "model": facts.model,
            "androidVersion": facts.android_version,
            "androidApiLevel": facts.android_api_level,
        }),
        facts.serial.as_deref().filter(|serial| !serial.is_empty()),
    )
}

#[cfg(test)]
fn sanitized_description(
    description: &crate::runtime_configuration::ConfigurationDescription,
    selection: &SetupSelection,
    facts: &DetectedDeviceFacts,
    setup_locations: &[SelectedSetupLocation],
) -> Result<Value, String> {
    sanitized_description_with_external_templates(
        description,
        selection,
        facts,
        setup_locations,
        &[],
    )
}

fn sanitized_description_with_external_templates(
    description: &crate::runtime_configuration::ConfigurationDescription,
    selection: &SetupSelection,
    facts: &DetectedDeviceFacts,
    setup_locations: &[SelectedSetupLocation],
    external_templates: &[crate::runtime_configuration::ConfirmedExternalTemplateCapture],
) -> Result<Value, String> {
    let value = serde_json::to_value(description)
        .map_err(|_| "Description could not be serialized.".to_string())?;
    let serial = facts.serial.as_deref().filter(|value| !value.is_empty());
    let mut recipe_options = json!(description.recipe_options);
    sanitize_projection_rows(
        &mut recipe_options,
        serial,
        &["value"],
        &["contentRequirements", "unavailableCapabilities"],
    );
    let mut inputs = json!(description.inputs);
    let file_input_keys = external_templates
        .iter()
        .map(|capture| format!("{}/{}", capture.recipe_id, capture.input_id))
        .collect::<std::collections::BTreeSet<_>>();
    sanitize_input_projection(&mut inputs, serial, &file_input_keys);
    redact_sensitive_values(&mut inputs, &["value", "default"]);
    redact_sensitive_input_options(&mut inputs);
    redact_sensitive_input_diagnostics(&mut inputs);
    let sensitive_input_keys = description
        .inputs
        .iter()
        .filter(|input| input.get("sensitive").and_then(Value::as_bool) == Some(true))
        .filter_map(|input| input.get("key").and_then(Value::as_str).map(str::to_owned))
        .collect::<std::collections::BTreeSet<_>>();
    let mut diagnostics = json!(description.diagnostics);
    redact_sensitive_diagnostic_payloads(&mut diagnostics, &sensitive_input_keys);
    redact_file_input_diagnostic_payloads(&mut diagnostics, &file_input_keys);
    let mut managed_property_recommendations = json!(description.managed_property_recommendations);
    redact_sensitive_values(
        &mut managed_property_recommendations,
        &["value", "overrideValue"],
    );
    sanitize_projection_rows(
        &mut managed_property_recommendations,
        serial,
        &["value", "overrideValue"],
        &["tier"],
    );
    let mut identity = json!({
        "profileId": selection.profile_id,
        "devicePlan": description.device_plan,
        "selectedRecipes": description.selected_recipes,
        "expandedRecipes": description.expanded_recipes,
    });
    sanitize_typed_projection(&mut identity, serial);
    Ok(json!({
        "status": "ready",
        "catalog": sanitize_json(value.get("catalog").cloned().unwrap_or(Value::Null), serial),
        "profileId": identity["profileId"],
        "devicePlan": identity["devicePlan"],
        "selectedRecipes": identity["selectedRecipes"],
        "expandedRecipes": identity["expandedRecipes"],
        "recipeOptions": recipe_options,
        "inputs": inputs,
        "managedPropertyRecommendations": managed_property_recommendations,
        "diagnostics": sanitize_json(diagnostics, serial),
        "setupLocations": setup_locations
            .iter()
            .map(|location| {
                let mut fields = json!({
                    "key": location.input.key,
                    "reference": location.id,
                    "name": location.name,
                    "folder": location.relative_path,
                });
                sanitize_typed_projection(&mut fields, serial);
                json!({
                    "key": fields["key"],
                    "reference": fields["reference"],
                    "name": fields["name"],
                    "volumeKind": storage_volume_kind_name(location.volume_kind),
                    "folder": fields["folder"],
                    "scope": "currentInvocationOnly",
                })
            })
            .collect::<Vec<_>>(),
        "currentDevice": safe_device_facts(facts),
    }))
}

fn redact_sensitive_values(value: &mut Value, fields: &[&str]) {
    let Some(items) = value.as_array_mut() else {
        return;
    };
    for item in items {
        if item.get("sensitive").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        if let Some(object) = item.as_object_mut() {
            for field in fields {
                if object.contains_key(*field) {
                    object.insert((*field).to_string(), Value::Null);
                }
            }
        }
    }
}

/// Omit option values and labels for sensitive inputs because labels can repeat the secret.
fn redact_sensitive_input_options(value: &mut Value) {
    let Some(inputs) = value.as_array_mut() else {
        return;
    };
    for input in inputs {
        if input.get("sensitive").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let Some(options) = input.get_mut("options").and_then(Value::as_array_mut) else {
            continue;
        };
        for option in options {
            let Some(fields) = option.as_object_mut() else {
                continue;
            };
            for field in ["value", "label"] {
                if fields.contains_key(field) {
                    fields.insert(field.to_string(), Value::Null);
                }
            }
        }
    }
}

fn redact_sensitive_diagnostic_payloads(
    value: &mut Value,
    sensitive_input_keys: &std::collections::BTreeSet<String>,
) {
    let Some(rows) = value.as_array_mut() else {
        return;
    };
    for row in rows {
        let key_match = row
            .get("key")
            .and_then(Value::as_str)
            .is_some_and(|key| sensitive_input_keys.contains(key));
        let diagnostic_input_id = row
            .get("details")
            .and_then(|details| details.get("input_id"))
            .and_then(Value::as_str);
        let sensitive_id_match = row
            .get("key")
            .and_then(Value::as_str)
            .zip(diagnostic_input_id)
            .is_some_and(|(recipe_id, input_id)| {
                sensitive_input_keys.contains(&format!("{recipe_id}/{input_id}"))
            });
        if !key_match && !sensitive_id_match {
            continue;
        }
        if let Some(details) = row.get_mut("details").and_then(Value::as_object_mut) {
            if details.contains_key("expected") {
                details.insert("expected".to_string(), Value::Null);
            }
        }
    }
}

fn redact_file_input_diagnostic_payloads(
    value: &mut Value,
    file_input_keys: &std::collections::BTreeSet<String>,
) {
    let Some(rows) = value.as_array_mut() else {
        return;
    };
    for row in rows {
        let key = row.get("key").and_then(Value::as_str);
        let diagnostic_input_id = row
            .get("details")
            .and_then(|details| details.get("input_id"))
            .and_then(Value::as_str);
        let related_matches = row
            .get("details")
            .and_then(|details| details.get("related_key"))
            .and_then(Value::as_str)
            .is_some_and(|related_key| file_input_keys.contains(related_key));
        let input_matches = key.is_some_and(|key| file_input_keys.contains(key))
            || diagnostic_input_id.is_some_and(|input_id| file_input_keys.contains(input_id));
        if !input_matches && !related_matches {
            continue;
        }
        if let Some(object) = row.as_object_mut() {
            if input_matches && object.contains_key("key") {
                object.insert("key".to_string(), Value::String("[omitted]".to_string()));
            }
            if object.contains_key("message") {
                object.insert(
                    "message".to_string(),
                    Value::String("Input diagnostic details omitted.".to_string()),
                );
            }
            if object.contains_key("details") {
                object.insert("details".to_string(), json!({}));
            }
        }
    }
}

fn redact_sensitive_input_diagnostics(inputs: &mut Value) {
    let Some(inputs) = inputs.as_array_mut() else {
        return;
    };
    for input in inputs {
        if input.get("sensitive").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let Some(rows) = input.get_mut("diagnostics").and_then(Value::as_array_mut) else {
            continue;
        };
        for row in rows {
            if let Some(details) = row.get_mut("details").and_then(Value::as_object_mut) {
                if details.contains_key("expected") {
                    details.insert("expected".to_string(), Value::Null);
                }
            }
        }
    }
}

/// Keep fixed input fields while sanitizing authored values and diagnostic payloads.
fn sanitize_input_projection(
    value: &mut Value,
    serial: Option<&str>,
    external_template_keys: &std::collections::BTreeSet<String>,
) {
    let Some(inputs) = value.as_array_mut() else {
        return;
    };
    for input in inputs {
        let Some(object) = input.as_object_mut() else {
            continue;
        };
        let is_external_template = object
            .get("key")
            .and_then(Value::as_str)
            .is_some_and(|key| external_template_keys.contains(key));
        for (field, value) in object {
            if is_external_template
                && matches!(
                    field.as_str(),
                    "id" | "recipeId" | "inputId" | "key" | "label" | "value" | "default"
                )
            {
                *value = Value::String("[omitted]".to_string());
                continue;
            }
            match field.as_str() {
                "diagnostics" if is_external_template => *value = Value::Array(Vec::new()),
                "options" if is_external_template => *value = Value::Array(Vec::new()),
                "diagnostics" => {
                    redact_file_input_diagnostic_payloads(value, external_template_keys);
                    *value = sanitize_json(value.clone(), serial);
                }
                "value" | "default" | "metadata" => {
                    sanitize_authored_value_projection(value, serial)
                }
                "options" => sanitize_projection_rows(value, serial, &["value"], &[]),
                "valueSource" | "effectiveConfigurationSource" => {}
                _ => sanitize_typed_projection(value, serial),
            }
        }
    }
}

/// Sanitize typed values while retaining every fixed field name.
fn sanitize_typed_projection(value: &mut Value, serial: Option<&str>) {
    match value {
        Value::Object(object) => {
            for value in object.values_mut() {
                sanitize_typed_projection(value, serial);
            }
        }
        Value::Array(values) => {
            for value in values {
                sanitize_typed_projection(value, serial);
            }
        }
        Value::String(text)
            if serial.is_some_and(|serial| text.contains(serial))
                || contains_absolute_path(text) =>
        {
            *text = "[omitted]".to_string();
        }
        Value::String(_) | Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Filter host-specific keys only inside authored maps, where keys are user data.
fn sanitize_authored_value_projection(value: &mut Value, serial: Option<&str>) {
    match value {
        Value::Object(object) => {
            object.retain(|key, _| {
                !serial.is_some_and(|serial| key.contains(serial)) && !contains_absolute_path(key)
            });
            for value in object.values_mut() {
                sanitize_authored_value_projection(value, serial);
            }
        }
        Value::Array(values) => {
            for value in values {
                sanitize_authored_value_projection(value, serial);
            }
        }
        Value::String(text)
            if serial.is_some_and(|serial| text.contains(serial))
                || contains_absolute_path(text) =>
        {
            *text = "[omitted]".to_string();
        }
        Value::String(_) | Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Sanitize fixed rows by value, with authored map filtering for designated value fields.
fn sanitize_projection_rows(
    value: &mut Value,
    serial: Option<&str>,
    authored_fields: &[&str],
    preserved_fields: &[&str],
) {
    let Some(rows) = value.as_array_mut() else {
        sanitize_typed_projection(value, serial);
        return;
    };
    for row in rows {
        let Some(fields) = row.as_object_mut() else {
            sanitize_typed_projection(row, serial);
            continue;
        };
        for (field, value) in fields {
            if preserved_fields.contains(&field.as_str()) {
                continue;
            } else if authored_fields.contains(&field.as_str()) {
                sanitize_authored_value_projection(value, serial);
            } else {
                sanitize_typed_projection(value, serial);
            }
        }
    }
}

fn storage_volume_kind_name(kind: StorageTargetVolumeKind) -> &'static str {
    match kind {
        StorageTargetVolumeKind::InternalShared => "internalShared",
        StorageTargetVolumeKind::RemovableSd => "removableSd",
    }
}

fn sanitize_json(value: Value, serial: Option<&str>) -> Value {
    match value {
        Value::Object(object) => Value::Object(
            object
                .into_iter()
                .filter(|(key, _)| {
                    let normalized = key.to_ascii_lowercase().replace('_', "");
                    !normalized.contains("serial")
                        && !normalized.contains("transport")
                        && !normalized.contains("path")
                        && normalized != "file"
                        && !normalized.contains("filename")
                        && normalized != "targetdevice"
                })
                .map(|(key, value)| (key, sanitize_json(value, serial)))
                .collect(),
        ),
        Value::Array(values) => Value::Array(
            values
                .into_iter()
                .map(|value| sanitize_json(value, serial))
                .collect(),
        ),
        Value::String(value) => {
            if serial.is_some_and(|serial| value.contains(serial)) || contains_absolute_path(&value)
            {
                Value::String("[omitted]".to_string())
            } else {
                Value::String(value)
            }
        }
        other => other,
    }
}

fn contains_absolute_path(value: &str) -> bool {
    let mut previous = None;
    let mut previous_non_whitespace = None;
    let mut previous_non_whitespace_index = None;
    let mut whitespace_root_pending = false;
    value.char_indices().any(|(index, character)| {
        if whitespace_root_pending && character == '/' {
            let next_is_whitespace = value[index + 1..]
                .chars()
                .next()
                .is_some_and(char::is_whitespace);
            if next_is_whitespace {
                whitespace_root_pending = false;
            } else {
                return true;
            }
        }
        let path_boundary = index == 0
            || previous.is_some_and(|previous: char| {
                previous.is_whitespace()
                    || ['=', ':', '(', '[', '{', '\'', '"', '`', ',', ';'].contains(&previous)
            });
        let standalone_path_context = character == '/'
            && previous.is_some_and(char::is_whitespace)
            && previous_non_whitespace_index.is_some_and(|end| {
                end > 0
                    && value.get(end - 1..end + 1).is_some_and(|word| {
                        word.eq_ignore_ascii_case("to") || word.eq_ignore_ascii_case("at")
                    })
                    && (end == 1
                        || value[..end - 1]
                            .chars()
                            .next_back()
                            .is_some_and(char::is_whitespace))
            });
        let explicit_path_context = index == 0
            || (character == '/' && previous_non_whitespace.is_none())
            || previous_non_whitespace.is_some_and(|previous| {
                matches!(previous, '=' | ':' | '(' | '[' | '{' | '\'' | '"' | '`')
            })
            || standalone_path_context;
        let path_candidate = path_boundary && !is_non_file_uri_authority_separator(value, index);
        let suffix = &value[index..];
        let whitespace_root = path_candidate
            && suffix.starts_with('/')
            && !explicit_path_context
            && suffix[1..].chars().next().is_some_and(char::is_whitespace);
        let found = path_candidate
            && !whitespace_root
            && looks_like_absolute_path(suffix, explicit_path_context);
        whitespace_root_pending |= whitespace_root;
        previous = Some(character);
        if !character.is_whitespace() {
            previous_non_whitespace = Some(character);
            previous_non_whitespace_index = Some(index);
        }
        found
    })
}

/// Recognize a URI authority separator without treating a file URI as safe.
fn is_non_file_uri_authority_separator(value: &str, index: usize) -> bool {
    if !value[index..].starts_with("//") {
        return false;
    }
    let Some(prefix) = value[..index].strip_suffix(':') else {
        return false;
    };
    let scheme_start = prefix
        .char_indices()
        .rev()
        .find(|(_, character)| {
            !character.is_ascii_alphanumeric() && !['+', '.', '-'].contains(character)
        })
        .map_or(0, |(position, character)| position + character.len_utf8());
    let scheme = &prefix[scheme_start..];
    scheme
        .chars()
        .next()
        .is_some_and(|character| character.is_ascii_alphabetic())
        && scheme.chars().all(|character| {
            character.is_ascii_alphanumeric() || ['+', '.', '-'].contains(&character)
        })
        && !scheme.eq_ignore_ascii_case("file")
}

fn looks_like_absolute_path(value: &str, explicit_path_context: bool) -> bool {
    (value.starts_with('/')
        && (explicit_path_context || !value[1..].chars().next().is_some_and(char::is_whitespace)))
        || value.starts_with("\\\\")
        || (value.len() >= 3
            && value.as_bytes()[0].is_ascii_alphabetic()
            && value.as_bytes()[1] == b':'
            && matches!(value.as_bytes()[2], b'\\' | b'/'))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CatalogObservation {
    identity: Option<CatalogIdentity>,
    content_sha256: [u8; 32],
}

impl CatalogObservation {
    /// Records the digest of the exact catalog content admitted by the caller.
    ///
    /// When the source identity carries a digest, it must describe the same
    /// bytes. The caller remains responsible for measuring the source and for
    /// retaining the records parsed from those bytes.
    #[allow(dead_code)]
    pub(super) fn new(
        identity: Option<CatalogIdentity>,
        content_sha256: [u8; 32],
    ) -> Result<Self, SessionError> {
        if let Some(digest) = identity
            .as_ref()
            .and_then(|value| value.content_digest.as_ref())
        {
            if digest.algorithm != "sha256" || digest.value != hex::encode(content_sha256) {
                return Err(SessionError::CatalogEvidenceInvalid);
            }
        }
        Ok(Self {
            identity,
            content_sha256,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct DeviceObservation {
    server_identity: String,
    serial: String,
    transport_id: u64,
    facts: DetectedDeviceFacts,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SessionObservation {
    device: DeviceObservation,
    catalog: CatalogObservation,
}

impl SessionObservation {
    fn capture(
        server: &DirectAdbServer,
        serial: &str,
        catalog: CatalogObservation,
    ) -> Result<Self, SessionError> {
        Ok(Self {
            device: Self::capture_device(server, serial)?,
            catalog,
        })
    }

    fn capture_with_catalog<F>(
        server: &DirectAdbServer,
        serial: &str,
        capture_saved_setup_catalog: F,
    ) -> Result<Self, SessionError>
    where
        F: FnOnce() -> Result<CatalogObservation, SessionError>,
    {
        let device = Self::capture_device(server, serial)?;
        let catalog = capture_saved_setup_catalog()?;
        let selected = server
            .select_transport_for_serial(serial)
            .map_err(|_| SessionError::ObservationUnavailable)?;
        if selected.serial != device.serial
            || selected.transport_id != device.transport_id
            || device.server_identity != server.identity_digest()
        {
            return Err(SessionError::SessionChanged);
        }
        Ok(Self { device, catalog })
    }

    fn capture_device(
        server: &DirectAdbServer,
        serial: &str,
    ) -> Result<DeviceObservation, SessionError> {
        let selected = server
            .select_transport_for_serial(serial)
            .map_err(|_| SessionError::ObservationUnavailable)?;
        let output = server
            .shell_v2(
                selected.transport_id,
                "getprop",
                GETPROP_STDOUT_LIMIT,
                GETPROP_STDERR_LIMIT,
            )
            .map_err(|_| SessionError::ObservationUnavailable)?;
        if output.exit_code != 0 {
            return Err(SessionError::ObservationUnavailable);
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let facts = detected_facts_from_getprop_output(&stdout, Some(selected.serial.clone()));
        Ok(DeviceObservation {
            server_identity: server.identity_digest(),
            serial: selected.serial,
            transport_id: selected.transport_id,
            facts,
        })
    }

    fn matches(&self, current: &Self) -> bool {
        self == current
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SessionError {
    #[allow(dead_code)]
    CatalogEvidenceInvalid,
    ObservationUnavailable,
    StorageEvidenceUnavailable,
    ResolverUnavailable,
    OfferIdentityExhausted,
    OfferChanged,
    SelectionAlreadyAccepted,
    ChoiceRequired,
    ChoiceNotOffered,
    GenericAcknowledgementRequired,
    SessionChanged,
    AdmissionBlocked,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct SetupOption {
    pub(super) profile_id: String,
    pub(super) profile_name: String,
    pub(super) plan_id: String,
    pub(super) plan_name: String,
    pub(super) generic: bool,
    requires_explicit_choice: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// A selection response tied to the offer that produced it.
pub(super) struct SetupChoice {
    offer_id: OfferId,
    pub(super) profile_id: String,
    pub(super) plan_id: String,
    pub(super) acknowledge_generic_limitations: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
/// In-memory correlation ID used to reject a response from an older offer.
pub(super) struct OfferId(u64);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct SetupSelection {
    pub(super) profile_id: String,
    pub(super) plan_id: String,
    pub(super) generic_limitations_acknowledged: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Resolver-backed choices and the reason automatic selection is unavailable.
pub(super) struct SetupOffer {
    pub(super) resolution_status: ResolverStatus,
    pub(super) resolver_requires_explicit_choice: bool,
    pub(super) requires_plan_selection: bool,
    pub(super) blocked: bool,
    pub(super) incomplete_profile_ids: Vec<String>,
    offer_id: OfferId,
    automatic: Option<SetupSelection>,
    choices: Vec<SetupOption>,
}

impl SetupOffer {
    fn from_resolver(resolution: ResolverResult) -> Result<Self, SessionError> {
        let incomplete_competitor = resolution.resolution_status == ResolverStatus::Incomplete;
        let incomplete_profile_ids = resolution
            .profiles
            .iter()
            .filter(|profile| profile.eligibility == ResolverEligibility::Incomplete)
            .map(|profile| profile.profile_id.clone())
            .collect();
        let mut choices = Vec::new();
        for profile in resolution.profiles {
            if profile.eligibility != ResolverEligibility::Eligible
                || (incomplete_competitor && !profile.generic)
            {
                continue;
            }
            if !crate::authored_models::is_valid_identifier(&profile.profile_id) {
                return Err(SessionError::ResolverUnavailable);
            }
            for plan in profile.plans {
                if !crate::authored_models::is_valid_identifier(&plan.plan_id) {
                    return Err(SessionError::ResolverUnavailable);
                }
                if plan.profile_id != profile.profile_id {
                    return Err(SessionError::ResolverUnavailable);
                }
                choices.push(SetupOption {
                    profile_id: profile.profile_id.clone(),
                    profile_name: profile.profile_name.clone(),
                    plan_id: plan.plan_id,
                    plan_name: plan.name,
                    generic: profile.generic,
                    requires_explicit_choice: profile.requires_explicit_choice,
                });
            }
        }

        let automatic = if resolution.resolution_status == ResolverStatus::Resolved
            && !resolution.requires_explicit_choice
        {
            resolution
                .selected_profile_id
                .as_ref()
                .zip(resolution.recommended_plan_id.as_ref())
                .and_then(|(profile_id, plan_id)| {
                    choices
                        .iter()
                        .find(|option| {
                            &option.profile_id == profile_id
                                && &option.plan_id == plan_id
                                && !option.generic
                                && !option.requires_explicit_choice
                        })
                        .map(|option| SetupSelection {
                            profile_id: option.profile_id.clone(),
                            plan_id: option.plan_id.clone(),
                            generic_limitations_acknowledged: false,
                        })
                })
        } else {
            None
        };
        let requires_plan_selection = resolution.resolution_status == ResolverStatus::Resolved
            && !resolution.requires_explicit_choice
            && resolution
                .selected_profile_id
                .as_ref()
                .is_some_and(|profile_id| {
                    automatic.is_none()
                        && choices
                            .iter()
                            .any(|option| option.profile_id == *profile_id)
                });
        let offer_id = OfferId(next_offer_id()?);

        Ok(Self {
            resolution_status: resolution.resolution_status,
            resolver_requires_explicit_choice: resolution.requires_explicit_choice,
            requires_plan_selection,
            blocked: resolution.blocked,
            incomplete_profile_ids,
            offer_id,
            automatic,
            choices,
        })
    }

    #[allow(dead_code)]
    pub(super) fn choices(&self) -> &[SetupOption] {
        &self.choices
    }

    #[allow(dead_code)]
    pub(super) fn offer_id(&self) -> OfferId {
        self.offer_id
    }

    #[allow(dead_code)]
    pub(super) fn choice_for(
        &self,
        offer_id: OfferId,
        profile_id: &str,
        plan_id: &str,
        acknowledge_generic_limitations: bool,
    ) -> Result<SetupChoice, SessionError> {
        if offer_id != self.offer_id {
            return Err(SessionError::OfferChanged);
        }
        let option = self
            .choices
            .iter()
            .find(|option| option.profile_id == profile_id && option.plan_id == plan_id)
            .ok_or(SessionError::ChoiceNotOffered)?;
        if option.generic && !acknowledge_generic_limitations {
            return Err(SessionError::GenericAcknowledgementRequired);
        }
        Ok(SetupChoice {
            offer_id,
            profile_id: profile_id.to_string(),
            plan_id: plan_id.to_string(),
            acknowledge_generic_limitations,
        })
    }

    fn automatic_selection(&self) -> Result<SetupSelection, SessionError> {
        if let Some(selection) = self.automatic.clone() {
            return Ok(selection);
        }
        Err(if self.choices.is_empty() {
            SessionError::ChoiceNotOffered
        } else {
            SessionError::ChoiceRequired
        })
    }

    fn select(&self, choice: &SetupChoice) -> Result<SetupSelection, SessionError> {
        if choice.offer_id != self.offer_id {
            return Err(SessionError::OfferChanged);
        }
        let option = self
            .choices
            .iter()
            .find(|option| {
                option.profile_id == choice.profile_id && option.plan_id == choice.plan_id
            })
            .ok_or(SessionError::ChoiceNotOffered)?;
        if option.generic && !choice.acknowledge_generic_limitations {
            return Err(SessionError::GenericAcknowledgementRequired);
        }
        Ok(SetupSelection {
            profile_id: option.profile_id.clone(),
            plan_id: option.plan_id.clone(),
            generic_limitations_acknowledged: option.generic
                && choice.acknowledge_generic_limitations,
        })
    }
}

fn next_offer_id() -> Result<u64, SessionError> {
    loop {
        let current = NEXT_OFFER_ID.load(Ordering::Relaxed);
        let next = current
            .checked_add(1)
            .ok_or(SessionError::OfferIdentityExhausted)?;
        if NEXT_OFFER_ID
            .compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            return Ok(current);
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResolverResult {
    resolution_status: ResolverStatus,
    selected_profile_id: Option<String>,
    recommended_plan_id: Option<String>,
    requires_explicit_choice: bool,
    blocked: bool,
    profiles: Vec<ResolvedProfile>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ResolverStatus {
    Resolved,
    ChoiceRequired,
    Incomplete,
    Unsupported,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum ResolverEligibility {
    Eligible,
    Incomplete,
    Incompatible,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResolvedProfile {
    profile_id: String,
    profile_name: String,
    eligibility: ResolverEligibility,
    generic: bool,
    requires_explicit_choice: bool,
    plans: Vec<ResolvedPlan>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResolvedPlan {
    plan_id: String,
    name: String,
    profile_id: String,
}

#[allow(dead_code)]
/// Holds one device observation and one accepted selection for a request.
pub(super) struct SetupSession {
    observation: SessionObservation,
    offer: SetupOffer,
    inventory: DevicePlanInventory,
    selected: Option<SetupSelection>,
    invalidated: bool,
}

#[allow(dead_code)]
impl SetupSession {
    /// Opens one offer from an already admitted profile and plan inventory.
    pub(super) fn begin(
        server: &DirectAdbServer,
        serial: &str,
        inventory: DevicePlanInventory,
        catalog: CatalogObservation,
    ) -> Result<Self, SessionError> {
        let observation = SessionObservation::capture(server, serial, catalog)?;
        Self::from_observation(inventory, observation)
    }

    fn from_observation(
        inventory: DevicePlanInventory,
        observation: SessionObservation,
    ) -> Result<Self, SessionError> {
        let resolution = inventory
            .match_device(&observation.device.facts)
            .map_err(|_| SessionError::ResolverUnavailable)?;
        let resolution = serde_json::from_value::<ResolverResult>(resolution)
            .map_err(|_| SessionError::ResolverUnavailable)?;
        let offer = SetupOffer::from_resolver(resolution)?;
        Ok(Self {
            observation,
            offer,
            inventory,
            selected: None,
            invalidated: false,
        })
    }

    pub(super) fn offer(&self) -> &SetupOffer {
        &self.offer
    }

    pub(super) fn facts(&self) -> &DetectedDeviceFacts {
        &self.observation.device.facts
    }

    pub(super) fn inventory(&self) -> &DevicePlanInventory {
        &self.inventory
    }

    /// Rechecks the pinned server, transport, device facts, and catalog evidence.
    pub(super) fn accept_automatic(
        &mut self,
        server: &DirectAdbServer,
        current_catalog: CatalogObservation,
    ) -> Result<&SetupSelection, SessionError> {
        let current =
            SessionObservation::capture(server, &self.observation.device.serial, current_catalog);
        self.accept_automatic_after_observation(current)
    }

    fn accept_automatic_after_observation(
        &mut self,
        current: Result<SessionObservation, SessionError>,
    ) -> Result<&SetupSelection, SessionError> {
        self.revalidate(current)?;
        if self.selected.is_some() {
            return Err(SessionError::SelectionAlreadyAccepted);
        }
        self.commit_selection(self.offer.automatic_selection()?)
    }

    /// Rechecks the current observation before accepting an offered choice.
    pub(super) fn accept_choice(
        &mut self,
        server: &DirectAdbServer,
        current_catalog: CatalogObservation,
        choice: &SetupChoice,
    ) -> Result<&SetupSelection, SessionError> {
        let current =
            SessionObservation::capture(server, &self.observation.device.serial, current_catalog);
        self.accept_choice_after_observation(current, choice)
    }

    fn accept_choice_after_observation(
        &mut self,
        current: Result<SessionObservation, SessionError>,
        choice: &SetupChoice,
    ) -> Result<&SetupSelection, SessionError> {
        self.revalidate(current)?;
        if self.selected.is_some() {
            return Err(SessionError::SelectionAlreadyAccepted);
        }
        self.commit_selection(self.offer.select(choice)?)
    }

    fn commit_selection(
        &mut self,
        selection: SetupSelection,
    ) -> Result<&SetupSelection, SessionError> {
        if self.selected.is_some() {
            return Err(SessionError::SelectionAlreadyAccepted);
        }
        self.selected = Some(selection);
        self.selected
            .as_ref()
            .ok_or(SessionError::SelectionAlreadyAccepted)
    }

    /// Rechecks continuity before a caller publishes a prepared description.
    pub(super) fn revalidate_before_result(
        &mut self,
        server: &DirectAdbServer,
        current_catalog: CatalogObservation,
    ) -> Result<&SetupSelection, SessionError> {
        let current =
            SessionObservation::capture(server, &self.observation.device.serial, current_catalog);
        self.revalidate_before_result_after_observation(current)
    }

    fn revalidate_before_result_after_observation(
        &mut self,
        current: Result<SessionObservation, SessionError>,
    ) -> Result<&SetupSelection, SessionError> {
        self.revalidate(current)?;
        self.selected.as_ref().ok_or(SessionError::ChoiceRequired)
    }

    fn revalidate(
        &mut self,
        current: Result<SessionObservation, SessionError>,
    ) -> Result<(), SessionError> {
        if self.invalidated {
            return Err(SessionError::SessionChanged);
        }
        let current = match current {
            Ok(current) => current,
            Err(SessionError::AdmissionBlocked) => {
                self.invalidated = true;
                return Err(SessionError::AdmissionBlocked);
            }
            Err(_) => {
                self.invalidated = true;
                return Err(SessionError::SessionChanged);
            }
        };
        if !self.observation.matches(&current) {
            self.invalidated = true;
            return Err(SessionError::SessionChanged);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog_source::{CatalogContentDigest, CatalogSourceKind};
    use crate::executor::adb::{FakeAdbCommandExecutor, RootProbeOutcome};
    use std::fs;
    use std::path::Path;

    const CAPABILITIES: &str = "capability_defaults:\n  adb_available: true\n  apk_install: true\n  shared_storage_write: true\n  app_launch: true\n  shell_command: true\n  package_remove_for_user: false\n  root_shell: false\n  app_data_write: false\n";

    fn write_profile(root: &Path, id: &str, criteria: &str, metadata: &str) {
        fs::write(
            root.join("device_profiles").join(format!("{id}.yaml")),
            format!(
                "schema_version: 1\nkind: device_profile\nid: {id}\nname: {id}\nmatch:\n{criteria}\n{CAPABILITIES}{metadata}"
            ),
        )
        .unwrap();
    }

    fn write_plan(root: &Path, id: &str, profile_id: &str) {
        fs::write(
            root.join("device_plans").join(format!("{id}.yaml")),
            format!(
                "schema_version: 1\nkind: device_plan\nid: {id}\nname: {id}\ndevice_profile_ref: {profile_id}\n"
            ),
        )
        .unwrap();
    }

    fn root() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("apps")).unwrap();
        fs::create_dir(root.path().join("recipes")).unwrap();
        fs::create_dir(root.path().join("device_profiles")).unwrap();
        fs::create_dir(root.path().join("device_plans")).unwrap();
        root
    }

    fn facts() -> DetectedDeviceFacts {
        DetectedDeviceFacts {
            serial: Some("device-1".to_string()),
            manufacturer: Some("ARBOR".to_string()),
            android_api_level: None,
            ..DetectedDeviceFacts::default()
        }
    }

    fn available_internal_volume(identity: char, continuity: char) -> DeviceVolume {
        DeviceVolume {
            identity_token: identity.to_string().repeat(32),
            continuity_token: continuity.to_string().repeat(32),
            kind: DeviceVolumeKind::InternalShared,
            status: VolumeStatus::Available,
            mount_state: crate::device_storage::VolumeMountState::MountedRw,
            setup_location_kind: Some(DeviceVolumeKind::InternalShared),
            mount_root: Some("/storage/emulated/0".to_string()),
            reasons: Vec::new(),
        }
    }

    fn available_removable_volume(
        identity: char,
        continuity: char,
        mount_root: &str,
    ) -> DeviceVolume {
        DeviceVolume {
            identity_token: identity.to_string().repeat(32),
            continuity_token: continuity.to_string().repeat(32),
            kind: DeviceVolumeKind::RemovableSd,
            status: VolumeStatus::Available,
            mount_state: crate::device_storage::VolumeMountState::MountedRw,
            setup_location_kind: Some(DeviceVolumeKind::RemovableSd),
            mount_root: Some(mount_root.to_string()),
            reasons: Vec::new(),
        }
    }

    #[test]
    fn removable_storage_prompt_distinguishes_mounts_without_showing_identifiers() {
        let setup_input = SetupLocationInput {
            key: "shared.recipe/destination".to_string(),
            label: "ROM destination".to_string(),
        };
        let volumes = vec![
            available_removable_volume('a', 'b', "/storage/ABCD-1234"),
            available_removable_volume('c', 'd', "/storage/5678-EFAB"),
        ];
        let mut input = io::Cursor::new(b"2\nSavegames\n".to_vec());
        let mut output = Vec::new();
        let selected =
            read_setup_location_selections(&[setup_input], &volumes, 1, &mut input, &mut output)
                .unwrap();

        let prompt = String::from_utf8(output).unwrap();
        assert!(prompt.contains("Removable SD storage 1"));
        assert!(prompt.contains("Removable SD storage 2"));
        assert!(!prompt.contains("ABCD-1234"));
        assert!(!prompt.contains("5678-EFAB"));
        assert!(!prompt.contains("/storage/"));
        assert_eq!(
            selected[0].observed_volume.mount_root.as_deref(),
            Some("/storage/5678-EFAB")
        );
        assert_eq!(selected[0].relative_path, "Savegames");
    }

    #[test]
    fn storage_choice_prompt_escapes_control_characters_in_authored_input_labels() {
        let setup_input = SetupLocationInput {
            key: "shared.recipe/destination".to_string(),
            label: "ROM \u{1b}[2Jdestination".to_string(),
        };
        let volumes = vec![available_internal_volume('a', 'b')];
        let mut input = io::Cursor::new(b"1\nSavegames\n".to_vec());
        let mut output = Vec::new();

        read_setup_location_selections(&[setup_input], &volumes, 1, &mut input, &mut output)
            .unwrap();

        let prompt = String::from_utf8(output).unwrap();
        assert!(prompt.contains("Choose current storage for ROM \\u{1b}[2Jdestination:"));
        assert!(!prompt.contains('\u{1b}'));
    }

    #[test]
    fn storage_choice_prompt_omits_path_like_authored_input_labels() {
        let setup_input = SetupLocationInput {
            key: "shared.recipe/destination".to_string(),
            label: "/private/secret-label".to_string(),
        };
        let volumes = vec![available_internal_volume('a', 'b')];
        let mut input = io::Cursor::new(b"1\nSavegames\n".to_vec());
        let mut output = Vec::new();

        read_setup_location_selections(&[setup_input], &volumes, 1, &mut input, &mut output)
            .unwrap();

        let prompt = String::from_utf8(output).unwrap();
        assert!(prompt.contains("Choose current storage for [omitted]:"));
        assert!(!prompt.contains("/private/"));
        assert!(!prompt.contains("secret-label"));
    }

    #[test]
    fn storage_choice_prompt_preserves_slash_separated_prose() {
        let setup_input = SetupLocationInput {
            key: "shared.recipe/destination".to_string(),
            label: "ROM / SD / USB destination".to_string(),
        };
        let volumes = vec![available_internal_volume('a', 'b')];
        let mut input = io::Cursor::new(b"1\nSavegames\n".to_vec());
        let mut output = Vec::new();

        read_setup_location_selections(&[setup_input], &volumes, 1, &mut input, &mut output)
            .unwrap();

        let prompt = String::from_utf8(output).unwrap();
        assert!(prompt.contains("Choose current storage for ROM / SD / USB destination:"));
        assert_eq!(
            terminal_safe_display_text("Potato / ROM / SD destination"),
            "Potato / ROM / SD destination"
        );
        assert_eq!(
            terminal_safe_display_text("Format / ROM / SD destination"),
            "Format / ROM / SD destination"
        );
        assert_eq!(
            terminal_safe_display_text("/private/secret-label"),
            "[omitted]"
        );
        assert_eq!(terminal_safe_display_text(" / private/ROMs"), "[omitted]");
        assert_eq!(terminal_safe_display_text(" / private / ROMs"), "[omitted]");
        assert_eq!(terminal_safe_display_text("/ private/ROMs"), "[omitted]");
        assert_eq!(terminal_safe_display_text("Path: / private"), "[omitted]");
        assert_eq!(
            terminal_safe_display_text("Install to / private / ROMs"),
            "[omitted]"
        );
        assert_eq!(
            terminal_safe_display_text("Install at / private / ROMs"),
            "[omitted]"
        );
        assert_eq!(
            terminal_safe_display_text("Install to / private/ROMs"),
            "[omitted]"
        );
        assert_eq!(
            terminal_safe_display_text(r"C:\ROM Library\Disc 1"),
            "[omitted]"
        );
        assert_eq!(
            terminal_safe_display_text(r"\\server\share\ROMs"),
            "[omitted]"
        );
        assert_eq!(
            terminal_safe_display_text("file:///private/ROMs"),
            "[omitted]"
        );
        assert_eq!(
            terminal_safe_display_text("https://example.test/storage/guide"),
            "https://example.test/storage/guide"
        );
    }

    #[test]
    fn current_device_projection_keeps_ordinary_text_and_omits_serial_bearing_values() {
        let mut current = facts();
        current.manufacturer = Some("Example Labs".to_string());
        current.model = Some("Pocket Console".to_string());
        let ordinary = safe_device_facts(&current);
        assert_eq!(ordinary["manufacturer"], "Example Labs");
        assert_eq!(ordinary["model"], "Pocket Console");

        current.model = Some("device-1 internal model tag".to_string());
        let sanitized = safe_device_facts(&current);
        assert_eq!(sanitized["manufacturer"], "Example Labs");
        assert_eq!(sanitized["model"], "[omitted]");
    }

    #[test]
    fn duplicate_removable_mount_names_require_storage_reselection() {
        let setup_input = SetupLocationInput {
            key: "shared.recipe/destination".to_string(),
            label: "ROM destination".to_string(),
        };
        let volumes = vec![
            available_removable_volume('a', 'b', "/storage/ABCD-1234"),
            available_removable_volume('c', 'd', "/other/ABCD-1234"),
        ];
        let mut input = io::Cursor::new(b"1\nSavegames\n".to_vec());
        let mut output = Vec::new();
        let result =
            read_setup_location_selections(&[setup_input], &volumes, 1, &mut input, &mut output);

        assert_eq!(result.unwrap_err().0, "setup_storage_reselection_required");
        assert!(
            output.is_empty(),
            "indistinguishable volumes must not be offered"
        );
    }

    #[test]
    fn confirmed_catalog_rejects_duplicate_recipe_ids_with_conflicting_bindings() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        write_recommendation_saved_setup(&temp, root.path(), Some(("setting", false)), false);

        let duplicate = fs::read_to_string(root.path().join("recipes/shared.yaml"))
            .unwrap()
            .replace("    setting: setting\n", "    setting: mode\n");
        assert_ne!(
            duplicate,
            fs::read_to_string(root.path().join("recipes/shared.yaml")).unwrap()
        );
        fs::write(root.path().join("recipes/shared-copy.yaml"), duplicate).unwrap();

        let captured = capture_saved_setup_catalog(root.path()).unwrap();
        let loaded =
            crate::planner::load_top_level_recipes_from_captured_catalog(&captured).unwrap();
        let duplicates = loaded
            .iter()
            .filter(|recipe| recipe.id == "shared.recipe")
            .collect::<Vec<_>>();
        assert_eq!(duplicates.len(), 2);
        assert_ne!(
            duplicates[0].config.as_ref().unwrap().variables["setting"],
            duplicates[1].config.as_ref().unwrap().variables["setting"]
        );

        let error = crate::runtime_configuration::ConfirmedSavedCatalog::from_captured(captured)
            .err()
            .expect("conflicting duplicate recipe identities must be rejected");
        assert_eq!(error.code(), "recipe_catalog_ambiguous");
    }

    #[test]
    fn joined_cli_rejects_removed_removable_choice_while_internal_storage_remains() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, saved_bytes) = write_saved_v3_setup(&temp, root.path(), true);
        let catalog = CatalogSnapshot::legacy_local(root.path()).unwrap();
        let captured = capture_saved_setup_catalog(catalog.root()).unwrap();
        let admitted =
            crate::runtime_configuration::ConfirmedSavedCatalog::from_captured(captured.clone())
                .unwrap();
        let mut current_facts = facts();
        current_facts.model = Some("AlphaDevice".to_string());
        let initial = session_observation_from_capture(current_facts.clone(), &captured);
        let session =
            SetupSession::from_observation(admitted.inventory().clone(), initial).unwrap();
        let options = SetupCliOptions {
            catalog_root: root.path().to_path_buf(),
            configuration_root: Some(temp.path().join("user-configurations")),
            saved_reference: "saved.alpha".to_string(),
            adb_path: None,
            serial: "device-1".to_string(),
        };
        let mut input = io::Cursor::new(b"profile.alpha plan.alpha\n2\nSavegames\n".to_vec());
        let mut prompt = Vec::new();
        let mut observe_current = || {
            Ok(session_observation_from_capture(
                current_facts.clone(),
                &captured,
            ))
        };
        let mut storage_calls = 0;
        let mut observe_storage = || {
            storage_calls += 1;
            if storage_calls == 1 {
                Ok(vec![
                    available_internal_volume('a', 'b'),
                    available_removable_volume('c', 'd', "/storage/ABCD-1234"),
                ])
            } else {
                Ok(vec![available_internal_volume('a', 'b')])
            }
        };
        let result = describe_saved_setup_from_admitted_session(
            options,
            &catalog,
            &admitted,
            session,
            &mut input,
            &mut prompt,
            &mut SetupObservationCallbacks {
                session: &mut observe_current,
                storage: &mut observe_storage,
            },
        );

        assert_eq!(result.unwrap_err().0, "setup_storage_reselection_required");
        assert!(String::from_utf8(prompt)
            .unwrap()
            .contains("Removable SD storage 1"));
        assert_eq!(storage_calls, 2);
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn ambiguous_setup_volume_identity_requires_reselection() {
        let setup_input = SetupLocationInput {
            key: "shared.recipe/destination".to_string(),
            label: "ROM destination".to_string(),
        };
        let volume = available_internal_volume('a', 'b');
        let mut input = io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::new();
        let result = read_setup_location_selections(
            &[setup_input],
            &[volume.clone(), volume],
            1,
            &mut input,
            &mut output,
        );
        assert_eq!(result.unwrap_err().0, "setup_storage_reselection_required");
        assert!(output.is_empty(), "ambiguous volumes must not be offered");
    }

    fn observation(facts: DetectedDeviceFacts) -> SessionObservation {
        SessionObservation {
            device: DeviceObservation {
                server_identity: "server-generation-a".to_string(),
                serial: "device-1".to_string(),
                transport_id: 17,
                facts,
            },
            catalog: CatalogObservation::new(None, [0x41; 32]).unwrap(),
        }
    }

    fn session(inventory: DevicePlanInventory, facts: DetectedDeviceFacts) -> SetupSession {
        SetupSession::from_observation(inventory, observation(facts)).unwrap()
    }

    #[test]
    fn singleton_explicit_profile_has_no_automatic_selection() {
        let root = root();
        write_profile(
            root.path(),
            "profile.explicit",
            "  manufacturer_contains: [ARBOR]\n",
            "metadata:\n  automatic_profile_matching: false\n",
        );
        write_plan(root.path(), "plan.explicit", "profile.explicit");

        let session = session(DevicePlanInventory::load(root.path()).unwrap(), facts());

        assert_eq!(session.offer().choices().len(), 1);
        assert!(session.offer().resolver_requires_explicit_choice);
        assert_eq!(
            session.offer().automatic_selection(),
            Err(SessionError::ChoiceRequired)
        );
        assert_eq!(session.facts().android_api_level, None);
    }

    #[test]
    fn compatible_profiles_require_a_choice_bound_to_an_offered_plan() {
        let root = root();
        for profile_id in ["profile.alpha", "profile.beta"] {
            write_profile(
                root.path(),
                profile_id,
                "  manufacturer_contains: [ARBOR]\n",
                "",
            );
            write_plan(
                root.path(),
                &profile_id.replace("profile", "plan"),
                profile_id,
            );
        }

        let session = session(DevicePlanInventory::load(root.path()).unwrap(), facts());

        assert_eq!(session.offer().choices().len(), 2);
        assert_eq!(
            session.offer().automatic_selection(),
            Err(SessionError::ChoiceRequired)
        );
        assert_eq!(
            session.offer().choice_for(
                session.offer().offer_id(),
                "profile.alpha",
                "plan.beta",
                false,
            ),
            Err(SessionError::ChoiceNotOffered)
        );
    }

    #[test]
    fn incomplete_competitor_blocks_model_choice_and_generic_requires_acknowledgement() {
        let root = root();
        write_profile(
            root.path(),
            "profile.complete",
            "  manufacturer_contains: [ARBOR]\n",
            "",
        );
        write_profile(
            root.path(),
            "profile.incomplete",
            "  manufacturer_contains: [ARBOR]\n  brand_contains: [ARBOR]\n",
            "",
        );
        write_profile(
            root.path(),
            "profile.generic",
            "  manufacturer_contains: [ARBOR]\n",
            "metadata:\n  safe_generic: true\n",
        );
        write_plan(root.path(), "plan.complete", "profile.complete");
        write_plan(root.path(), "plan.generic", "profile.generic");

        let session = session(DevicePlanInventory::load(root.path()).unwrap(), facts());

        assert_eq!(
            session.offer().resolution_status,
            ResolverStatus::Incomplete
        );
        assert!(!session.offer().blocked);
        assert_eq!(
            session.offer().incomplete_profile_ids,
            vec!["profile.incomplete".to_string()]
        );
        assert_eq!(session.offer().choices().len(), 1);
        assert_eq!(session.offer().choices()[0].profile_id, "profile.generic");
        assert_eq!(
            session.offer().choice_for(
                session.offer().offer_id(),
                "profile.complete",
                "plan.complete",
                false,
            ),
            Err(SessionError::ChoiceNotOffered)
        );
        assert_eq!(
            session.offer().choice_for(
                session.offer().offer_id(),
                "profile.generic",
                "plan.generic",
                false,
            ),
            Err(SessionError::GenericAcknowledgementRequired)
        );
        let choice = session
            .offer()
            .choice_for(
                session.offer().offer_id(),
                "profile.generic",
                "plan.generic",
                true,
            )
            .unwrap();
        assert_eq!(
            session.offer().select(&choice),
            Ok(SetupSelection {
                profile_id: "profile.generic".to_string(),
                plan_id: "plan.generic".to_string(),
                generic_limitations_acknowledged: true,
            })
        );
    }

    #[test]
    fn ordinary_eligible_singleton_is_selected_from_resolver_recommendation() {
        let root = root();
        write_profile(
            root.path(),
            "profile.alpha",
            "  manufacturer_contains: [ARBOR]\n",
            "",
        );
        write_plan(root.path(), "plan.alpha", "profile.alpha");

        let session = session(DevicePlanInventory::load(root.path()).unwrap(), facts());

        assert_eq!(
            session.offer().automatic_selection(),
            Ok(SetupSelection {
                profile_id: "profile.alpha".to_string(),
                plan_id: "plan.alpha".to_string(),
                generic_limitations_acknowledged: false,
            })
        );
        assert!(!session.offer().resolver_requires_explicit_choice);
        assert!(!session.offer().requires_plan_selection);
    }

    #[test]
    fn automatically_resolved_profile_with_multiple_plans_requires_plan_selection_only() {
        let root = root();
        write_profile(
            root.path(),
            "profile.alpha",
            "  manufacturer_contains: [ARBOR]\n",
            "",
        );
        write_plan(root.path(), "plan.alpha.one", "profile.alpha");
        write_plan(root.path(), "plan.alpha.two", "profile.alpha");

        let session = session(DevicePlanInventory::load(root.path()).unwrap(), facts());

        assert_eq!(session.offer().resolution_status, ResolverStatus::Resolved);
        assert!(!session.offer().resolver_requires_explicit_choice);
        assert!(session.offer().requires_plan_selection);
        assert_eq!(session.offer().choices().len(), 2);
        assert_eq!(
            session.offer().automatic_selection(),
            Err(SessionError::ChoiceRequired)
        );
    }

    #[test]
    fn second_choice_cannot_replace_the_selection_used_for_preparation() {
        let root = root();
        for profile_id in ["profile.alpha", "profile.beta"] {
            write_profile(
                root.path(),
                profile_id,
                "  manufacturer_contains: [ARBOR]\n",
                "",
            );
            write_plan(
                root.path(),
                &profile_id.replace("profile", "plan"),
                profile_id,
            );
        }
        let mut session = session(DevicePlanInventory::load(root.path()).unwrap(), facts());
        let alpha = session
            .offer()
            .choice_for(
                session.offer().offer_id(),
                "profile.alpha",
                "plan.alpha",
                false,
            )
            .unwrap();
        let beta = session
            .offer()
            .choice_for(
                session.offer().offer_id(),
                "profile.beta",
                "plan.beta",
                false,
            )
            .unwrap();
        let current = Ok(session.observation.clone());
        assert_eq!(
            session
                .accept_choice_after_observation(current, &alpha)
                .unwrap()
                .profile_id,
            "profile.alpha"
        );
        assert_eq!(
            session.accept_choice_after_observation(Ok(session.observation.clone()), &beta),
            Err(SessionError::SelectionAlreadyAccepted)
        );
    }

    #[test]
    fn choice_from_an_older_offer_is_rejected_when_options_are_unchanged() {
        let root = root();
        write_profile(
            root.path(),
            "profile.explicit",
            "  manufacturer_contains: [ARBOR]\n",
            "metadata:\n  automatic_profile_matching: false\n",
        );
        write_plan(root.path(), "plan.explicit", "profile.explicit");
        let inventory = DevicePlanInventory::load(root.path()).unwrap();
        let first = session(inventory.clone(), facts());
        let stale = first
            .offer()
            .choice_for(
                first.offer().offer_id(),
                "profile.explicit",
                "plan.explicit",
                false,
            )
            .unwrap();
        let second = session(inventory, facts());

        assert_eq!(
            second.offer().choices(),
            first.offer().choices(),
            "the fixture must preserve the apparent choices"
        );
        assert_ne!(second.offer().offer_id(), stale.offer_id);
        assert_eq!(
            second.offer().select(&stale),
            Err(SessionError::OfferChanged)
        );
    }

    #[test]
    fn acceptance_and_final_result_paths_fail_closed_on_drift_or_observation_failure() {
        let root = root();
        write_profile(
            root.path(),
            "profile.explicit",
            "  manufacturer_contains: [ARBOR]\n",
            "metadata:\n  automatic_profile_matching: false\n",
        );
        write_plan(root.path(), "plan.explicit", "profile.explicit");
        let mut failed_session = session(DevicePlanInventory::load(root.path()).unwrap(), facts());
        let failed_choice = failed_session
            .offer()
            .choice_for(
                failed_session.offer().offer_id(),
                "profile.explicit",
                "plan.explicit",
                false,
            )
            .unwrap();
        let mut changed = failed_session.observation.clone();
        changed.device.transport_id += 1;
        assert_eq!(
            failed_session.accept_choice_after_observation(Ok(changed), &failed_choice),
            Err(SessionError::SessionChanged)
        );

        let mut failed_session = session(DevicePlanInventory::load(root.path()).unwrap(), facts());
        let failed_choice = failed_session
            .offer()
            .choice_for(
                failed_session.offer().offer_id(),
                "profile.explicit",
                "plan.explicit",
                false,
            )
            .unwrap();
        let original = failed_session.observation.clone();
        failed_session
            .accept_choice_after_observation(Ok(original.clone()), &failed_choice)
            .unwrap();
        assert_eq!(
            failed_session.revalidate_before_result_after_observation(Err(
                SessionError::ObservationUnavailable
            )),
            Err(SessionError::SessionChanged)
        );

        let mut failed_session = session(DevicePlanInventory::load(root.path()).unwrap(), facts());
        let failed_choice = failed_session
            .offer()
            .choice_for(
                failed_session.offer().offer_id(),
                "profile.explicit",
                "plan.explicit",
                false,
            )
            .unwrap();
        let original = failed_session.observation.clone();
        failed_session
            .accept_choice_after_observation(Ok(original.clone()), &failed_choice)
            .unwrap();
        let mut changed = original;
        changed.device.facts.android_api_level = Some(35);
        assert_eq!(
            failed_session.revalidate_before_result_after_observation(Ok(changed)),
            Err(SessionError::SessionChanged)
        );

        let mut failed_session = session(DevicePlanInventory::load(root.path()).unwrap(), facts());
        let failed_choice = failed_session
            .offer()
            .choice_for(
                failed_session.offer().offer_id(),
                "profile.explicit",
                "plan.explicit",
                false,
            )
            .unwrap();
        let original = failed_session.observation.clone();
        failed_session
            .accept_choice_after_observation(Ok(original.clone()), &failed_choice)
            .unwrap();
        let mut changed = original;
        changed.catalog.content_sha256 = [0x42; 32];
        assert_eq!(
            failed_session.revalidate_before_result_after_observation(Ok(changed)),
            Err(SessionError::SessionChanged)
        );

        let mut failed_session = session(DevicePlanInventory::load(root.path()).unwrap(), facts());
        let failed_choice = failed_session
            .offer()
            .choice_for(
                failed_session.offer().offer_id(),
                "profile.explicit",
                "plan.explicit",
                false,
            )
            .unwrap();
        let original = failed_session.observation.clone();
        failed_session
            .accept_choice_after_observation(Ok(original.clone()), &failed_choice)
            .unwrap();
        assert!(failed_session
            .revalidate_before_result_after_observation(Ok(original))
            .is_ok());
    }

    #[test]
    fn offer_uses_retained_inventory_after_catalog_files_change() {
        let root = root();
        write_profile(
            root.path(),
            "profile.alpha",
            "  manufacturer_contains: [ARBOR]\n",
            "",
        );
        write_plan(root.path(), "plan.alpha", "profile.alpha");
        let captured = capture_saved_setup_catalog(root.path()).unwrap();
        let inventory = DevicePlanInventory::from_captured_catalog(&captured).unwrap();

        write_profile(
            root.path(),
            "profile.alpha",
            "  manufacturer_contains: [OTHER]\n",
            "",
        );
        let session = session(inventory, facts());

        assert_eq!(session.offer().choices().len(), 1);
        assert_eq!(session.offer().choices()[0].profile_id, "profile.alpha");
        let retained_resolution = session.inventory().match_device(session.facts()).unwrap();
        assert_eq!(
            retained_resolution["profiles"][0]["profileId"],
            "profile.alpha"
        );
    }

    #[test]
    fn catalog_change_and_revert_uses_retained_offer_while_persistent_change_invalidates_it() {
        let root = root();
        write_profile(
            root.path(),
            "profile.explicit",
            "  manufacturer_contains: [ARBOR]\n",
            "metadata:\n  automatic_profile_matching: false\n",
        );
        write_plan(root.path(), "plan.explicit", "profile.explicit");
        let original_profile =
            fs::read(root.path().join("device_profiles/profile.explicit.yaml")).unwrap();
        let captured = capture_saved_setup_catalog(root.path()).unwrap();
        let inventory = DevicePlanInventory::from_captured_catalog(&captured).unwrap();
        let catalog = CatalogObservation::new(None, captured.content_sha256()).unwrap();
        let original = SessionObservation {
            device: DeviceObservation {
                server_identity: "server-generation-a".to_string(),
                serial: "device-1".to_string(),
                transport_id: 17,
                facts: facts(),
            },
            catalog,
        };

        let mut reverted_session =
            SetupSession::from_observation(inventory.clone(), original.clone()).unwrap();
        let reverted_choice = reverted_session
            .offer()
            .choice_for(
                reverted_session.offer().offer_id(),
                "profile.explicit",
                "plan.explicit",
                false,
            )
            .unwrap();
        reverted_session
            .accept_choice_after_observation(Ok(original.clone()), &reverted_choice)
            .unwrap();
        write_profile(
            root.path(),
            "profile.explicit",
            "  manufacturer_contains: [OTHER]\n",
            "metadata:\n  automatic_profile_matching: false\n",
        );
        fs::write(
            root.path().join("device_profiles/profile.explicit.yaml"),
            &original_profile,
        )
        .unwrap();
        let reverted_catalog =
            current_catalog_observation(&CatalogSnapshot::legacy_local(root.path()).unwrap())
                .unwrap();
        assert_eq!(reverted_catalog, original.catalog);
        assert!(reverted_session
            .revalidate_before_result_after_observation(Ok(SessionObservation {
                catalog: reverted_catalog,
                ..original.clone()
            }))
            .is_ok());

        let mut changed_session =
            SetupSession::from_observation(inventory, original.clone()).unwrap();
        let changed_choice = changed_session
            .offer()
            .choice_for(
                changed_session.offer().offer_id(),
                "profile.explicit",
                "plan.explicit",
                false,
            )
            .unwrap();
        changed_session
            .accept_choice_after_observation(Ok(original.clone()), &changed_choice)
            .unwrap();
        write_profile(
            root.path(),
            "profile.explicit",
            "  manufacturer_contains: [OTHER]\n",
            "metadata:\n  automatic_profile_matching: false\n",
        );
        let changed_catalog =
            current_catalog_observation(&CatalogSnapshot::legacy_local(root.path()).unwrap())
                .unwrap();
        assert_eq!(
            changed_session.revalidate_before_result_after_observation(Ok(SessionObservation {
                catalog: changed_catalog,
                ..original.clone()
            })),
            Err(SessionError::SessionChanged)
        );
    }

    #[test]
    fn cli_offer_escapes_control_characters_in_catalog_display_names() {
        let root = root();
        write_profile(
            root.path(),
            "profile.alpha",
            "  model_patterns: ['^AlphaDevice$']\n",
            "",
        );
        write_plan(root.path(), "plan.alpha", "profile.alpha");

        let profile_path = root.path().join("device_profiles/profile.alpha.yaml");
        let profile = fs::read_to_string(&profile_path)
            .unwrap()
            .replace("name: profile.alpha", "name: \"Alpha\\u001b[2JName\"");
        fs::write(profile_path, profile).unwrap();
        let plan_path = root.path().join("device_plans/plan.alpha.yaml");
        let plan = fs::read_to_string(&plan_path)
            .unwrap()
            .replace("name: plan.alpha", "name: \"Plan\\u001b[2JName\"");
        fs::write(plan_path, plan).unwrap();

        let mut selected_facts = facts();
        selected_facts.model = Some("AlphaDevice".to_string());
        let inventory = DevicePlanInventory::load(root.path()).unwrap();
        let session = session(inventory, selected_facts);
        let mut input = io::Cursor::new(b"profile.alpha plan.alpha\n".to_vec());
        let mut output = Vec::new();

        let choice = read_offer_choice(&session, &mut input, &mut output).unwrap();
        let prompt = String::from_utf8(output).unwrap();

        assert_eq!(choice.profile_id, "profile.alpha");
        assert_eq!(choice.plan_id, "plan.alpha");
        assert!(prompt.contains("Alpha\\u{1b}[2JName"));
        assert!(prompt.contains("Plan\\u{1b}[2JName"));
        assert!(!prompt.contains('\u{1b}'));
    }

    #[test]
    fn cli_offer_rejects_authored_ids_outside_identifier_grammar() {
        let root = root();
        write_profile(
            root.path(),
            "profile.alpha",
            "  model_patterns: ['^AlphaDevice$']\n",
            "",
        );
        write_plan(root.path(), "plan.alpha", "profile.alpha");

        let profile_path = root.path().join("device_profiles/profile.alpha.yaml");
        let profile = fs::read_to_string(&profile_path)
            .unwrap()
            .replace("id: profile.alpha", "id: \"profile.bad id\"");
        fs::write(profile_path, profile).unwrap();
        let plan_path = root.path().join("device_plans/plan.alpha.yaml");
        let plan = fs::read_to_string(&plan_path).unwrap();
        fs::write(&plan_path, plan).unwrap();
        let mut selected_facts = facts();
        selected_facts.model = Some("AlphaDevice".to_string());
        let inventory = DevicePlanInventory::load(root.path()).unwrap();
        assert!(SetupSession::from_observation(inventory, observation(selected_facts)).is_err());

        write_profile(
            root.path(),
            "profile.alpha",
            "  model_patterns: ['^AlphaDevice$']\n",
            "",
        );
        let plan = fs::read_to_string(&plan_path)
            .unwrap()
            .replace("id: plan.alpha", "id: \"plan.bad id\"");
        fs::write(plan_path, plan).unwrap();
        let mut selected_facts = facts();
        selected_facts.model = Some("AlphaDevice".to_string());
        let inventory = DevicePlanInventory::load(root.path()).unwrap();
        assert!(SetupSession::from_observation(inventory, observation(selected_facts)).is_err());
    }

    #[test]
    fn cli_choice_is_read_from_the_current_offer_and_rejects_profile_flags() {
        let root = root();
        for (profile, model) in [
            ("profile.alpha", "AlphaDevice"),
            ("profile.beta", "BetaDevice"),
        ] {
            write_profile(
                root.path(),
                profile,
                &format!("  model_patterns: ['^{model}$']\n"),
                "",
            );
            write_plan(root.path(), &profile.replace("profile", "plan"), profile);
        }
        let mut selected_facts = facts();
        selected_facts.model = Some("AlphaDevice".to_string());
        let inventory = DevicePlanInventory::load(root.path()).unwrap();
        let mut session = session(inventory, selected_facts);
        let mut input = io::Cursor::new(b"profile.alpha plan.alpha\n".to_vec());
        let mut output = Vec::new();
        let choice = read_offer_choice(&session, &mut input, &mut output).unwrap();
        assert_eq!(choice.offer_id, session.offer().offer_id());
        assert_eq!(choice.profile_id, "profile.alpha");
        assert_eq!(choice.plan_id, "plan.alpha");
        assert!(session
            .accept_choice_after_observation(Ok(session.observation.clone()), &choice)
            .is_ok());
        assert!(String::from_utf8(output)
            .unwrap()
            .contains("Enter: <profile-id> <plan-id> [ack-generic]"));

        let error = SetupCliOptions::parse(&[
            "--catalog-root".to_string(),
            "/catalog".to_string(),
            "--saved".to_string(),
            "saved.alpha".to_string(),
            "--serial".to_string(),
            "device-1".to_string(),
            "--profile".to_string(),
            "profile.alpha".to_string(),
        ])
        .unwrap_err();
        assert!(error.contains("--profile"));
    }

    #[test]
    fn cli_description_projection_omits_serial_and_filesystem_paths() {
        let serial = "plan";
        let description = crate::runtime_configuration::ConfigurationDescription {
            catalog: None,
            target_device: Some(crate::runtime_configuration::ConfigurationTargetDevice {
                serial: serial.to_string(),
                manufacturer: Some("ARBOR".to_string()),
                model: Some("AlphaDevice".to_string()),
                android_api_level: Some(35),
            }),
            device_plan: format!("plan.{serial}.private"),
            selected_recipes: vec![
                format!("recipe.{serial}.private"),
                "shared.recipe".to_string(),
            ],
            expanded_recipes: vec![
                format!("recipe.{serial}.private"),
                "shared.recipe".to_string(),
            ],
            recipe_options: vec![json!({
                "planId": "plan.option",
                "label": "Ordinary option",
                "value": {"plan-private": "plan-value", "ordinary": "kept"},
                "contentRequirements": ["rom_content"],
                "unavailableCapabilities": ["root_shell"],
            })],
            inputs: vec![
                json!({"key":"sensitive-token","sensitive":true,"value":"actual-secret","default":"secret-default"}),
                json!({"key":"ordinary-mode","sensitive":false,"value":"safe","default":"safe-default","valueSource":"explicit","effectiveConfigurationSource":"explicit"}),
                json!({"key":"ordinary-map","sensitive":false,"value":{"plan-private":"omitted","ordinary":"kept"},"default":{},"metadata":{"plan-private":"omitted","ordinary":"kept"}}),
                json!({
                    "id":"template_file-private",
                    "recipeId":"shared.recipe-private",
                    "inputId":"template_file-private",
                    "key":"shared.recipe-private/template_file-private",
                    "type":"file",
                    "sensitive":false,
                    "value":"private-template/relative-source.cfg",
                    "default":"private-template/relative-default.cfg",
                    "diagnostics":[{
                        "severity":"error",
                        "code":"template_input_invalid",
                        "message":"private-template/relative-source.cfg contained raw-template-secret",
                        "key":"shared.recipe-private/template_file-private",
                        "details":{"input_id":"shared.recipe-private/template_file-private"}
                    }]
                }),
            ],
            diagnostics: vec![
                crate::runtime_configuration::RuntimeConfigurationDiagnostic {
                    severity: "warning",
                    code: "fixture_warning".to_string(),
                    message: format!("Input came from /private/{serial}/catalog.yaml"),
                    key: Some("shared.recipe/value".to_string()),
                    provenance: None,
                    details: json!({"file": "recipes/shared.yaml", "path": "/private/catalog"}),
                },
                crate::runtime_configuration::RuntimeConfigurationDiagnostic {
                    severity: "error",
                    code: "fixture_error".to_string(),
                    message: "Could not read file=/private/catalog/app.yaml".to_string(),
                    key: None,
                    provenance: None,
                    details: json!({}),
                },
                crate::runtime_configuration::RuntimeConfigurationDiagnostic {
                    severity: "warning",
                    code: "quoted_path".to_string(),
                    message: "Mount: `/storage/ABCD-1234`".to_string(),
                    key: None,
                    provenance: None,
                    details: json!({}),
                },
                crate::runtime_configuration::RuntimeConfigurationDiagnostic {
                    severity: "warning",
                    code: "unquoted_path".to_string(),
                    message: "Mount: /storage/ABCD-1234".to_string(),
                    key: None,
                    provenance: None,
                    details: json!({}),
                },
                crate::runtime_configuration::RuntimeConfigurationDiagnostic {
                    severity: "info",
                    code: "documentation_link".to_string(),
                    message: "See https://example.test/storage/guide".to_string(),
                    key: None,
                    provenance: None,
                    details: json!({}),
                },
                crate::runtime_configuration::RuntimeConfigurationDiagnostic {
                    severity: "error",
                    code: "template_input_invalid".to_string(),
                    message: "private-template/relative-source.cfg contained raw-template-secret"
                        .to_string(),
                    key: Some("shared.recipe-private/template_file-private".to_string()),
                    provenance: None,
                    details: json!({
                        "input_id": "shared.recipe-private/template_file-private",
                        "source": "private-template/relative-source.cfg",
                        "contents": "raw-template-secret"
                    }),
                },
            ],
            managed_property_recommendations: Vec::new(),
        };
        let selection = SetupSelection {
            profile_id: format!("profile.{serial}.private"),
            plan_id: format!("plan.{serial}.private"),
            generic_limitations_acknowledged: false,
        };
        let mut projection_facts = facts();
        projection_facts.serial = Some(serial.to_string());

        let setup_locations = [
            SelectedSetupLocation {
                input: SetupLocationInput {
                    key: format!("destination-{serial}"),
                    label: format!("Storage {serial}"),
                },
                id: format!("session-{serial}"),
                name: format!("Volume {serial}"),
                volume_kind: StorageTargetVolumeKind::InternalShared,
                relative_path: format!("folder-{serial}"),
                observed_volume: available_internal_volume('a', 'b'),
            },
            SelectedSetupLocation {
                input: SetupLocationInput {
                    key: "ordinary-folder".into(),
                    label: "Ordinary folder".into(),
                },
                id: "session-2".into(),
                name: "Internal shared storage".into(),
                volume_kind: StorageTargetVolumeKind::InternalShared,
                relative_path: "Savegames".into(),
                observed_volume: available_internal_volume('c', 'd'),
            },
        ];
        let external_template = tempfile::NamedTempFile::new().unwrap();
        let retained_template =
            crate::runtime_configuration::ConfirmedExternalTemplateCapture::capture(
                "shared.recipe-private",
                "template_file-private",
                external_template.path().to_path_buf(),
            )
            .unwrap();
        let projected = sanitized_description_with_external_templates(
            &description,
            &selection,
            &projection_facts,
            &setup_locations,
            &[retained_template],
        )
        .unwrap();
        let output = projected.to_string();
        for private_value in [
            "profile.plan.private",
            "plan.plan.private",
            "recipe.plan.private",
            "destination-plan",
            "session-plan",
            "plan-choice",
        ] {
            assert!(!output.contains(private_value));
        }
        assert!(!output.contains("/private"));
        assert!(!output.contains("recipes/shared.yaml"));
        assert!(projected.get("targetDevice").is_none());
        assert_eq!(projected["diagnostics"][1]["message"], "[omitted]");
        assert_eq!(projected["diagnostics"][2]["message"], "[omitted]");
        assert_eq!(projected["diagnostics"][3]["message"], "[omitted]");
        assert_eq!(
            projected["diagnostics"][4]["message"],
            "See https://example.test/storage/guide"
        );
        assert_eq!(projected["status"], "ready");
        assert_eq!(projected["profileId"], "[omitted]");
        assert_eq!(projected["devicePlan"], "[omitted]");
        let output = projected.to_string();
        for private_value in [
            "private-template/relative-source.cfg",
            "private-template/relative-default.cfg",
            "raw-template-secret",
            "shared.recipe-private/template_file-private",
            "template_file-private",
        ] {
            assert!(!output.contains(private_value));
        }
        assert_eq!(projected["inputs"][3]["key"], "[omitted]");
        assert_eq!(projected["inputs"][3]["value"], "[omitted]");
        assert!(projected["inputs"][3]["diagnostics"]
            .as_array()
            .unwrap()
            .is_empty());
        assert_eq!(
            projected["diagnostics"][5]["code"],
            "template_input_invalid"
        );
        assert_eq!(
            projected["diagnostics"][5]["message"],
            "Input diagnostic details omitted."
        );
        assert_eq!(projected["diagnostics"][5]["details"], json!({}));
        assert_eq!(projected["selectedRecipes"][0], "[omitted]");
        assert_eq!(projected["selectedRecipes"][1], "shared.recipe");
        assert_eq!(projected["expandedRecipes"][0], "[omitted]");
        assert_eq!(projected["expandedRecipes"][1], "shared.recipe");
        assert_eq!(projected["recipeOptions"][0]["planId"], "[omitted]");
        assert_eq!(projected["recipeOptions"][0]["label"], "Ordinary option");
        assert_eq!(
            projected["recipeOptions"][0]["value"],
            json!({"ordinary": "kept"})
        );
        assert_eq!(
            projected["recipeOptions"][0]["contentRequirements"],
            json!(["rom_content"])
        );
        assert_eq!(
            projected["recipeOptions"][0]["unavailableCapabilities"],
            json!(["root_shell"])
        );
        assert_eq!(projected["setupLocations"][0]["key"], "[omitted]");
        assert_eq!(projected["setupLocations"][0]["reference"], "[omitted]");
        assert_eq!(projected["setupLocations"][0]["name"], "[omitted]");
        assert_eq!(projected["setupLocations"][0]["folder"], "[omitted]");
        assert_eq!(projected["setupLocations"][1]["key"], "ordinary-folder");
        assert_eq!(projected["setupLocations"][1]["reference"], "session-2");
        assert_eq!(
            projected["setupLocations"][1]["name"],
            "Internal shared storage"
        );
        assert_eq!(projected["setupLocations"][1]["folder"], "Savegames");
        assert_eq!(
            projected["setupLocations"][1]["scope"],
            "currentInvocationOnly"
        );
        assert!(projected["setupLocations"][0].get("volumeKind").is_some());
        assert_eq!(projected["inputs"][0]["value"], Value::Null);
        assert_eq!(projected["inputs"][0]["default"], Value::Null);
        assert_eq!(projected["inputs"][1]["default"], "safe-default");
        assert_eq!(projected["inputs"][2]["value"], json!({"ordinary": "kept"}));
        assert_eq!(
            projected["inputs"][2]["metadata"],
            json!({"ordinary": "kept"})
        );

        let mut explicit_facts = facts();
        explicit_facts.serial = Some("explicit".to_string());
        let explicit_projection =
            sanitized_description(&description, &selection, &explicit_facts, &setup_locations)
                .unwrap();
        assert_eq!(explicit_projection["inputs"][1]["valueSource"], "explicit");
        assert_eq!(
            explicit_projection["inputs"][1]["effectiveConfigurationSource"],
            "explicit"
        );

        let mut sensitive_description = description.clone();
        sensitive_description.managed_property_recommendations = vec![
            crate::runtime_configuration::ManagedPropertyRecommendationDescription {
                profile_id: "profile.alpha".to_string(),
                plan_id: "plan.alpha".to_string(),
                recipe_id: "shared.recipe".to_string(),
                app_id: "test.app".to_string(),
                configuration_id: "main".to_string(),
                property_id: "sensitive.mode".to_string(),
                value: json!("private-value"),
                tier: "exact_model",
                explicit: true,
                override_recipe_id: Some("shared.recipe".to_string()),
                override_value: Some(json!("private-override")),
                sensitive: true,
            },
            crate::runtime_configuration::ManagedPropertyRecommendationDescription {
                profile_id: "profile.alpha".to_string(),
                plan_id: "plan.alpha".to_string(),
                recipe_id: "shared.recipe".to_string(),
                app_id: "test.app".to_string(),
                configuration_id: "main".to_string(),
                property_id: "display_mode".to_string(),
                value: json!("safe-value"),
                tier: "brand",
                explicit: false,
                override_recipe_id: None,
                override_value: Some(json!("safe-override")),
                sensitive: false,
            },
        ];
        let mut sensitive_facts = facts();
        sensitive_facts.serial = Some("sensitive".to_string());
        let sensitive_projection = sanitized_description(
            &sensitive_description,
            &selection,
            &sensitive_facts,
            &setup_locations,
        )
        .unwrap();
        let sensitive_recommendation = &sensitive_projection["managedPropertyRecommendations"][0];
        assert_eq!(sensitive_recommendation["sensitive"], true);
        assert_eq!(sensitive_recommendation["tier"], "exact_model");
        assert!(sensitive_recommendation["value"].is_null());
        assert!(sensitive_recommendation["overrideValue"].is_null());
        let ordinary_recommendation = &sensitive_projection["managedPropertyRecommendations"][1];
        assert_eq!(ordinary_recommendation["sensitive"], false);
        assert_eq!(ordinary_recommendation["tier"], "brand");
        assert_eq!(ordinary_recommendation["value"], "safe-value");
        assert_eq!(ordinary_recommendation["overrideValue"], "safe-override");

        let mut brand_facts = facts();
        brand_facts.serial = Some("brand".to_string());
        let brand_projection = sanitized_description(
            &sensitive_description,
            &selection,
            &brand_facts,
            &setup_locations,
        )
        .unwrap();
        assert_eq!(
            brand_projection["managedPropertyRecommendations"][1]["tier"],
            "brand"
        );
    }

    #[test]
    fn cli_projection_redacts_only_retained_external_template_path_identity() {
        let target = std::env::current_dir().unwrap().join("target");
        std::fs::create_dir_all(&target).unwrap();
        let mut file = tempfile::NamedTempFile::new_in(&target).unwrap();
        std::io::Write::write_all(&mut file, b"synthetic-template-bytes").unwrap();
        let relative_path = file
            .path()
            .strip_prefix(std::env::current_dir().unwrap())
            .unwrap();
        let relative_value = relative_path.to_string_lossy().into_owned();
        let capture = crate::runtime_configuration::ConfirmedExternalTemplateCapture::capture(
            "shared.recipe",
            "template_file",
            relative_path.to_path_buf(),
        )
        .unwrap();
        let description = crate::runtime_configuration::ConfigurationDescription {
            catalog: None,
            target_device: None,
            device_plan: "plan.alpha".into(),
            selected_recipes: vec!["shared.recipe".into()],
            expanded_recipes: vec!["shared.recipe".into()],
            recipe_options: Vec::new(),
            inputs: vec![
                json!({"id":"template_file","recipeId":"shared.recipe","inputId":"template_file","key":"shared.recipe/template_file","type":"file","value":relative_value,"default":"relative-default.cfg","diagnostics":[{"code":"bad_template","message":relative_value,"key":"shared.recipe/template_file","details":{"input_id":"shared.recipe/template_file"}}]}),
                json!({"id":"ordinary_path","recipeId":"other.recipe","inputId":"ordinary_path","key":"other.recipe/ordinary_path","type":"path","value":"/private/synthetic/ordinary.cfg","diagnostics":[{"code":"binding_path_reused","message":"relative-template.cfg raw-template-bytes","key":"other.recipe/ordinary_path","details":{"related_key":"shared.recipe/template_file","source":"relative-template.cfg","contents":"raw-template-bytes"}},{"code":"binding_path_reused","message":"safe reuse detail","key":"other.recipe/ordinary_path","details":{"related_key":"other.recipe/ordinary_path","source":"safe"}}]}),
            ],
            diagnostics: vec![
                crate::runtime_configuration::RuntimeConfigurationDiagnostic {
                    severity: "error",
                    code: "bad_template".into(),
                    message: relative_value.clone(),
                    key: Some("shared.recipe/template_file".into()),
                    provenance: None,
                    details: json!({"input_id":"shared.recipe/template_file","contents":"synthetic-template-bytes"}),
                },
                crate::runtime_configuration::RuntimeConfigurationDiagnostic {
                    severity: "warning",
                    code: "binding_path_reused".into(),
                    message: "relative-template.cfg raw-template-bytes".into(),
                    key: Some("other.recipe/ordinary_path".into()),
                    provenance: None,
                    details: json!({"related_key":"shared.recipe/template_file","source":"relative-template.cfg","contents":"raw-template-bytes"}),
                },
                crate::runtime_configuration::RuntimeConfigurationDiagnostic {
                    severity: "warning",
                    code: "binding_path_reused".into(),
                    message: "safe reuse detail".into(),
                    key: Some("other.recipe/ordinary_path".into()),
                    provenance: None,
                    details: json!({"related_key":"other.recipe/ordinary_path","source":"safe"}),
                },
            ],
            managed_property_recommendations: Vec::new(),
        };
        let result = sanitized_description_with_external_templates(
            &description,
            &SetupSelection {
                profile_id: "profile.alpha".into(),
                plan_id: "plan.alpha".into(),
                generic_limitations_acknowledged: false,
            },
            &facts(),
            &[],
            &[capture],
        )
        .unwrap();
        let output = result.to_string();
        assert!(!output.contains(&relative_value));
        assert!(!output.contains("synthetic-template-bytes"));
        assert_eq!(result["inputs"][0]["inputId"], "[omitted]");
        assert_eq!(result["inputs"][1]["inputId"], "ordinary_path");
        assert_eq!(result["diagnostics"][0]["code"], "bad_template");
        assert_eq!(result["diagnostics"][0]["details"], json!({}));
        assert_eq!(result["diagnostics"][1]["code"], "binding_path_reused");
        assert_eq!(
            result["diagnostics"][1]["key"],
            "other.recipe/ordinary_path"
        );
        assert_eq!(
            result["diagnostics"][1]["message"],
            "Input diagnostic details omitted."
        );
        assert_eq!(result["diagnostics"][1]["details"], json!({}));
        assert_eq!(result["diagnostics"][2]["code"], "binding_path_reused");
        assert_eq!(result["diagnostics"][2]["message"], "safe reuse detail");
        assert_eq!(
            result["inputs"][1]["diagnostics"][0]["code"],
            "binding_path_reused"
        );
        assert_eq!(
            result["inputs"][1]["diagnostics"][0]["key"],
            "other.recipe/ordinary_path"
        );
        assert_eq!(
            result["inputs"][1]["diagnostics"][0]["message"],
            "Input diagnostic details omitted."
        );
        assert_eq!(result["inputs"][1]["diagnostics"][0]["details"], json!({}));
        assert_eq!(
            result["inputs"][1]["diagnostics"][1]["code"],
            "binding_path_reused"
        );
        assert_eq!(
            result["inputs"][1]["diagnostics"][1]["message"],
            "safe reuse detail"
        );
        assert_eq!(
            result["inputs"][1]["diagnostics"][1]["details"]["source"],
            "safe"
        );
    }

    #[test]
    fn external_template_projection_omits_only_external_input_labels() {
        let temp = tempfile::tempdir().unwrap();
        let template_path = temp.path().join("private-template.cfg");
        std::fs::write(&template_path, b"synthetic-template-bytes").unwrap();
        let capture_default =
            crate::runtime_configuration::ConfirmedExternalTemplateCapture::capture(
                "shared.recipe",
                "private-template",
                template_path.clone(),
            )
            .unwrap();
        let capture_explicit =
            crate::runtime_configuration::ConfirmedExternalTemplateCapture::capture(
                "shared.recipe",
                "custom-template",
                template_path,
            )
            .unwrap();
        let description = crate::runtime_configuration::ConfigurationDescription {
            catalog: None,
            target_device: None,
            device_plan: "plan.alpha".into(),
            selected_recipes: vec!["shared.recipe".into()],
            expanded_recipes: vec!["shared.recipe".into()],
            recipe_options: Vec::new(),
            inputs: vec![
                json!({"id":"private-template","recipeId":"shared.recipe","inputId":"private-template","key":"shared.recipe/private-template","label":"private-template","type":"file","value":"private-template.cfg","options":[{"value":"private-template.cfg","label":"private-template.cfg"}]}),
                json!({"id":"custom-template","recipeId":"shared.recipe","inputId":"custom-template","key":"shared.recipe/custom-template","label":"Public template label","type":"file","value":"private-template.cfg","options":[{"value":"private-template.cfg","label":"private-template.cfg"}]}),
                json!({"id":"ordinary-file","recipeId":"other.recipe","inputId":"ordinary-file","key":"other.recipe/ordinary-file","label":"Ordinary file label","type":"file","value":"ordinary.cfg","options":[{"value":"ordinary.cfg","label":"ordinary.cfg"}]}),
            ],
            diagnostics: Vec::new(),
            managed_property_recommendations: Vec::new(),
        };

        let result = sanitized_description_with_external_templates(
            &description,
            &SetupSelection {
                profile_id: "profile.alpha".into(),
                plan_id: "plan.alpha".into(),
                generic_limitations_acknowledged: false,
            },
            &facts(),
            &[],
            &[capture_default, capture_explicit],
        )
        .unwrap();

        assert_eq!(result["inputs"][0]["label"], "[omitted]");
        assert_eq!(result["inputs"][1]["label"], "[omitted]");
        assert_eq!(result["inputs"][2]["label"], "Ordinary file label");
        assert_eq!(result["inputs"][0]["options"], json!([]));
        assert_eq!(result["inputs"][1]["options"], json!([]));
        assert_eq!(result["inputs"][2]["options"][0]["value"], "ordinary.cfg");
        assert!(!result.to_string().contains("private-template"));
    }

    #[test]
    fn catalog_identity_digest_must_match_admitted_content() {
        let identity = CatalogIdentity {
            source_kind: CatalogSourceKind::LocalDirectory,
            source_id: "local-test".to_string(),
            version: None,
            cache_key: None,
            content_digest: Some(CatalogContentDigest::sha256(hex::encode([0x41; 32]))),
        };

        assert!(CatalogObservation::new(Some(identity.clone()), [0x41; 32]).is_ok());
        assert_eq!(
            CatalogObservation::new(Some(identity), [0x42; 32]),
            Err(SessionError::CatalogEvidenceInvalid)
        );
    }

    fn write_saved_v3_setup(
        temp: &tempfile::TempDir,
        catalog_root: &Path,
        with_setup_location: bool,
    ) -> (PathBuf, Vec<u8>) {
        let setup_location_input = if with_setup_location {
            " destination:\n  type: setup_location_ref\n  role: rom_destination\n  label: ROM destination\n  required: true\n  default: null\n"
        } else {
            ""
        };
        fs::write(
            catalog_root.join("recipes/shared.yaml"),
            format!(
                "schema_version: 1\nkind: recipe\nid: shared.recipe\nname: Shared recipe\nrecipe_dependencies: []\nprovides: {{features: []}}\ninputs:\n value:\n  type: string\n  role: mode\n  label: Value\n  required: false\n  default: default-value\n{setup_location_input}artifacts: {{}}\nartifact_groups: {{}}\nsteps: []\n"
            ),
        )
        .unwrap();
        for profile in ["profile.alpha", "profile.beta"] {
            write_profile(
                catalog_root,
                profile,
                "  manufacturer_contains: [ARBOR]\n",
                "",
            );
            let plan = profile.replace("profile", "plan");
            fs::write(
                catalog_root.join(format!("device_plans/{plan}.yaml")),
                format!(
                    "schema_version: 1\nkind: device_plan\nid: {plan}\nname: {plan}\ndevice_profile_ref: {profile}\nrecipes:\n - recipe_ref: shared.recipe\n   selected_by_default: true\n"
                ),
            )
            .unwrap();
        }
        let config_root = temp.path().join("user-configurations");
        fs::create_dir_all(&config_root).unwrap();
        let saved_path = config_root.join("saved.alpha.yaml");
        let mut saved = crate::user_configuration::parse_user_configuration(
            "schema_version: 3\nkind: user_configuration\nid: saved.alpha\nname: Saved Alpha\ndevice_plan: plan.alpha\nselected_recipes: [shared.recipe]\nbindings:\n shared.recipe/value: {value: saved-value}\ncompatibility:\n device_plan: {id: plan.alpha, label: Alpha, fingerprint: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa}\n recipes: []\n",
        )
        .unwrap();
        crate::user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &saved_path,
            catalog_root,
        )
        .unwrap();
        let bytes = crate::user_configuration::emit_user_configuration_yaml(&saved).unwrap();
        fs::write(&saved_path, &bytes).unwrap();
        (saved_path, bytes.into_bytes())
    }

    fn write_saved_v3_setup_with_template(
        temp: &tempfile::TempDir,
        catalog_root: &Path,
    ) -> (PathBuf, Vec<u8>, PathBuf) {
        let (saved_path, _) = write_saved_v3_setup(temp, catalog_root, true);
        fs::remove_file(catalog_root.join("device_profiles/profile.beta.yaml")).unwrap();
        fs::remove_file(catalog_root.join("device_plans/plan.beta.yaml")).unwrap();
        fs::create_dir_all(catalog_root.join("apps/test.app")).unwrap();
        fs::write(
            catalog_root.join("apps/test.app/default.cfg"),
            "frame_limit=30\n",
        )
        .unwrap();
        fs::write(
            catalog_root.join("apps/test.app.yaml"),
            "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\ncategory: emulator\npackage_id: com.example.test\ntargets:\n  config:\n    kind: file\n    location: external_app_data\n    path: files/test.cfg\nconfigurations:\n  main:\n    format: key_value/v1\n    target: config\n    templates:\n      default:\n        path: test.app/default.cfg\n        variables: {}\n    managed_properties: {}\n",
        )
        .unwrap();
        let template_path = catalog_root.join("apps/test.app/default.cfg");
        let recipe_path = catalog_root.join("recipes/shared.yaml");
        let mut recipe = fs::read_to_string(&recipe_path).unwrap();
        recipe.push_str(
            "config:\n  app_ref: test.app\n  configuration: main\n  target: config\n  base:\n    template: default\n  variables: {}\n",
        );
        fs::write(recipe_path, recipe).unwrap();
        let mut saved = crate::user_configuration::parse_user_configuration(
            &fs::read_to_string(&saved_path).unwrap(),
        )
        .unwrap();
        crate::user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &saved_path,
            catalog_root,
        )
        .unwrap();
        let bytes = crate::user_configuration::emit_user_configuration_yaml(&saved).unwrap();
        fs::write(&saved_path, &bytes).unwrap();
        (saved_path, bytes.into_bytes(), template_path)
    }

    fn write_recommendation_saved_setup(
        temp: &tempfile::TempDir,
        catalog_root: &Path,
        explicit_override: Option<(&str, bool)>,
        same_name_variable_elsewhere: bool,
    ) -> (PathBuf, Vec<u8>) {
        fs::create_dir_all(catalog_root.join("apps/test.app")).unwrap();
        fs::write(
            catalog_root.join("apps/test.app.yaml"),
            "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\ncategory: emulator\npackage_id: com.example.test\ntargets:\n  config:\n    kind: file\n    location: external_app_data\n    path: files/test.cfg\nconfigurations:\n  main:\n    format: key_value/v1\n    target: config\n    templates:\n      default:\n        path: test.app/default.cfg\n        variables: {setting: boolean, profile_mode: boolean}\n    managed_properties:\n      setting:\n        path: [mode]\n        type: boolean\n        default: false\n",
        )
        .unwrap();
        let template = if same_name_variable_elsewhere {
            "other={{emuchef:setting}}\nmode={{emuchef:profile_mode}}\n"
        } else {
            "mode={{emuchef:profile_mode}}\n"
        };
        fs::write(catalog_root.join("apps/test.app/default.cfg"), template).unwrap();
        fs::write(
            catalog_root.join("recipes/shared.yaml"),
            "schema_version: 1\nkind: recipe\nid: shared.recipe\nname: Shared recipe\nrecipe_dependencies: []\nprovides: {features: []}\ninputs:\n  setting:\n    type: boolean\n    required: false\n    default: false\n  mode:\n    type: boolean\n    required: false\n    default: false\nartifacts: {}\nsteps: []\nconfig:\n  app_ref: test.app\n  configuration: main\n  target: config\n  base:\n    template: default\n  variables:\n    setting: setting\n    profile_mode: mode\n",
        )
        .unwrap();
        for profile in ["profile.alpha", "profile.beta"] {
            write_profile(
                catalog_root,
                profile,
                "  manufacturer_contains: [ARBOR]\n",
                "",
            );
            let plan = profile.replace("profile", "plan");
            fs::write(
                catalog_root.join(format!("device_plans/{plan}.yaml")),
                format!(
                    "schema_version: 1\nkind: device_plan\nid: {plan}\nname: {plan}\ndevice_profile_ref: {profile}\nrecipes:\n - recipe_ref: shared.recipe\n   selected_by_default: true\nrecommendations:\n - recipe_ref: shared.recipe\n   property_id: setting\n   tier: exact_model\n   matcher: AlphaDevice\n   value: true\n - recipe_ref: shared.recipe\n   property_id: setting\n   tier: brand\n   matcher: ARBOR\n   value: false\n"
                ),
            )
            .unwrap();
        }

        let bindings = match explicit_override {
            Some((input_id, value)) => {
                format!("bindings:\n  shared.recipe/{input_id}: {{value: {value}}}\n")
            }
            None => "bindings: {}\n".to_string(),
        };
        let config_root = temp.path().join("user-configurations");
        fs::create_dir_all(&config_root).unwrap();
        let saved_path = config_root.join("saved.alpha.yaml");
        let mut saved = crate::user_configuration::parse_user_configuration(&format!(
            "schema_version: 3\nkind: user_configuration\nid: saved.alpha\nname: Saved Alpha\ndevice_plan: plan.alpha\nselected_recipes: [shared.recipe]\n{bindings}compatibility:\n device_plan: {{id: plan.alpha, label: Alpha, fingerprint: {}}}\n recipes: []\n",
            "a".repeat(64),
        ))
        .unwrap();
        crate::user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &saved_path,
            catalog_root,
        )
        .unwrap();
        let bytes = crate::user_configuration::emit_user_configuration_yaml(&saved).unwrap();
        fs::write(&saved_path, &bytes).unwrap();
        (saved_path, bytes.into_bytes())
    }

    fn add_shared_recommendation_recipe(catalog_root: &Path, saved_path: &Path) -> Vec<u8> {
        fs::write(
            catalog_root.join("recipes/other.yaml"),
            "schema_version: 1\nkind: recipe\nid: other.recipe\nname: Other recipe\nrecipe_dependencies: []\nprovides: {features: []}\ninputs:\n  mode_b:\n    type: boolean\n    required: false\n    default: false\nartifacts: {}\nsteps: []\nconfig:\n  app_ref: test.app\n  configuration: main\n  target: config\n  base:\n    template: default\n  variables:\n    profile_mode: mode_b\n",
        )
        .unwrap();
        fs::write(
            catalog_root.join("device_plans/plan.alpha.yaml"),
            "schema_version: 1\nkind: device_plan\nid: plan.alpha\nname: plan.alpha\ndevice_profile_ref: profile.alpha\nrecipes:\n - recipe_ref: shared.recipe\n   selected_by_default: true\n - recipe_ref: other.recipe\n   selected_by_default: true\nrecommendations:\n - recipe_ref: shared.recipe\n   property_id: setting\n   tier: exact_model\n   matcher: AlphaDevice\n   value: true\n - recipe_ref: shared.recipe\n   property_id: setting\n   tier: brand\n   matcher: ARBOR\n   value: false\n - recipe_ref: other.recipe\n   property_id: setting\n   tier: exact_model\n   matcher: AlphaDevice\n   value: true\n",
        )
        .unwrap();
        let mut saved = crate::user_configuration::parse_user_configuration(
            &fs::read_to_string(saved_path).unwrap(),
        )
        .unwrap();
        saved.selected_recipes.push("other.recipe".to_string());
        crate::user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            saved_path,
            catalog_root,
        )
        .unwrap();
        let bytes = crate::user_configuration::emit_user_configuration_yaml(&saved).unwrap();
        fs::write(saved_path, &bytes).unwrap();
        bytes.into_bytes()
    }

    fn clear_plan_recommendations(catalog_root: &Path, saved_path: &Path) -> Vec<u8> {
        for plan_id in ["plan.alpha", "plan.beta"] {
            let plan_path = catalog_root.join(format!("device_plans/{plan_id}.yaml"));
            let mut plan: serde_yaml::Value =
                serde_yaml::from_str(&fs::read_to_string(&plan_path).unwrap()).unwrap();
            plan["recommendations"] = serde_yaml::Value::Sequence(Vec::new());
            fs::write(plan_path, serde_yaml::to_string(&plan).unwrap()).unwrap();
        }
        let mut saved = crate::user_configuration::parse_user_configuration(
            &fs::read_to_string(saved_path).unwrap(),
        )
        .unwrap();
        crate::user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            saved_path,
            catalog_root,
        )
        .unwrap();
        let bytes = crate::user_configuration::emit_user_configuration_yaml(&saved).unwrap();
        fs::write(saved_path, &bytes).unwrap();
        bytes.into_bytes()
    }

    fn save_other_recipe_override(catalog_root: &Path, saved_path: &Path, value: bool) -> Vec<u8> {
        let mut saved = crate::user_configuration::parse_user_configuration(
            &fs::read_to_string(saved_path).unwrap(),
        )
        .unwrap();
        saved
            .bindings
            .insert("other.recipe/mode_b".to_string(), json!(value));
        crate::user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            saved_path,
            catalog_root,
        )
        .unwrap();
        let bytes = crate::user_configuration::emit_user_configuration_yaml(&saved).unwrap();
        fs::write(saved_path, &bytes).unwrap();
        bytes.into_bytes()
    }

    fn try_describe_from_current_fixture(
        temp: &tempfile::TempDir,
        catalog_root: &Path,
        input_bytes: &[u8],
    ) -> Result<Value, (&'static str, String, Value)> {
        let configuration_root = temp.path().join("user-configurations");
        let catalog = CatalogSnapshot::legacy_local(catalog_root).unwrap();
        let captured = capture_saved_setup_catalog(catalog.root()).unwrap();
        let admitted =
            crate::runtime_configuration::ConfirmedSavedCatalog::from_captured(captured.clone())
                .unwrap();
        let mut current_facts = facts();
        current_facts.model = Some("AlphaDevice".to_string());
        let observation = session_observation_from_capture(current_facts.clone(), &captured);
        let session =
            SetupSession::from_observation(admitted.inventory().clone(), observation).unwrap();
        let options = SetupCliOptions {
            catalog_root: catalog_root.to_path_buf(),
            configuration_root: Some(configuration_root),
            saved_reference: "saved.alpha".to_string(),
            adb_path: None,
            serial: "device-1".to_string(),
        };
        let mut input = io::Cursor::new(input_bytes.to_vec());
        let mut prompt = Vec::new();
        let mut observe_current = || {
            Ok(session_observation_from_capture(
                current_facts.clone(),
                &captured,
            ))
        };
        let mut observe_storage = || Ok(Vec::new());
        describe_saved_setup_from_admitted_session(
            options,
            &catalog,
            &admitted,
            session,
            &mut input,
            &mut prompt,
            &mut SetupObservationCallbacks {
                session: &mut observe_current,
                storage: &mut observe_storage,
            },
        )
    }

    fn describe_from_current_fixture(
        temp: &tempfile::TempDir,
        catalog_root: &Path,
        input_bytes: &[u8],
    ) -> Value {
        try_describe_from_current_fixture(temp, catalog_root, input_bytes)
            .unwrap_or_else(|error| panic!("joined fixture failed: {} {}", error.0, error.1))
    }

    fn session_observation_from_capture(
        facts: DetectedDeviceFacts,
        captured: &crate::catalog_source::CapturedCatalog,
    ) -> SessionObservation {
        SessionObservation {
            device: DeviceObservation {
                server_identity: "server-generation-a".to_string(),
                serial: facts.serial.clone().unwrap_or_default(),
                transport_id: 17,
                facts,
            },
            catalog: CatalogObservation::new(None, captured.content_sha256()).unwrap(),
        }
    }

    #[test]
    fn joined_cli_session_uses_retained_catalog_and_rejects_live_change() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, saved_bytes) = write_saved_v3_setup(&temp, root.path(), false);
        let catalog = CatalogSnapshot::legacy_local(root.path()).unwrap();
        let captured = capture_saved_setup_catalog(catalog.root()).unwrap();
        let admitted =
            crate::runtime_configuration::ConfirmedSavedCatalog::from_captured(captured.clone())
                .unwrap();
        let inventory = admitted.inventory().clone();
        let mut alpha_facts = facts();
        alpha_facts.model = Some("AlphaDevice".to_string());
        let initial = session_observation_from_capture(alpha_facts.clone(), &captured);
        let alpha_session =
            SetupSession::from_observation(inventory.clone(), initial.clone()).unwrap();
        let mut options = SetupCliOptions {
            catalog_root: root.path().to_path_buf(),
            configuration_root: Some(temp.path().join("user-configurations")),
            saved_reference: "saved.alpha".to_string(),
            adb_path: None,
            serial: "device-1".to_string(),
        };
        let mut input = io::Cursor::new(b"profile.alpha plan.alpha\n".to_vec());
        let mut prompt = Vec::new();

        fs::write(
            root.path().join("device_profiles/profile.alpha.yaml"),
            "changed content that is reverted before the next observation\n",
        )
        .unwrap();
        write_profile(
            root.path(),
            "profile.alpha",
            "  manufacturer_contains: [ARBOR]\n",
            "",
        );
        let reverted = capture_saved_setup_catalog(catalog.root()).unwrap();
        assert_eq!(reverted.content_sha256(), captured.content_sha256());
        let mut observe_reverted = || {
            Ok(session_observation_from_capture(
                alpha_facts.clone(),
                &reverted,
            ))
        };
        let mut observe_storage = || Ok(Vec::new());
        let ready = describe_saved_setup_from_admitted_session(
            options.clone(),
            &catalog,
            &admitted,
            alpha_session,
            &mut input,
            &mut prompt,
            &mut SetupObservationCallbacks {
                session: &mut observe_reverted,
                storage: &mut observe_storage,
            },
        )
        .unwrap();
        assert_eq!(ready["status"], "ready");
        assert_eq!(ready["devicePlan"], "plan.alpha");
        assert!(!ready.to_string().contains("device-1"));
        assert_eq!(fs::read(&saved_path).unwrap(), saved_bytes);

        options.configuration_root = Some(temp.path().join("user-configurations"));
        let alpha_session = SetupSession::from_observation(inventory.clone(), initial).unwrap();
        let mut input = io::Cursor::new(b"profile.alpha plan.alpha\n".to_vec());
        let mut prompt = Vec::new();
        write_profile(
            root.path(),
            "profile.alpha",
            "  model_patterns: ['^OtherDevice$']\n",
            "",
        );
        let changed = capture_saved_setup_catalog(catalog.root()).unwrap();
        let mut observe_changed = || {
            Ok(session_observation_from_capture(
                alpha_facts.clone(),
                &changed,
            ))
        };
        let mut observe_storage = || Ok(Vec::new());
        let result = describe_saved_setup_from_admitted_session(
            options,
            &catalog,
            &admitted,
            alpha_session,
            &mut input,
            &mut prompt,
            &mut SetupObservationCallbacks {
                session: &mut observe_changed,
                storage: &mut observe_storage,
            },
        );
        assert_eq!(result.unwrap_err().0, "setup_session_changed");
        assert_eq!(fs::read(&saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn a_new_engine_obligation_after_the_offer_blocks_saved_setup_admission() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, saved_bytes) = write_saved_v3_setup(&temp, root.path(), false);
        let catalog = CatalogSnapshot::legacy_local(root.path()).unwrap();
        let captured = capture_saved_setup_catalog(catalog.root()).unwrap();
        let admitted =
            crate::runtime_configuration::ConfirmedSavedCatalog::from_captured(captured.clone())
                .unwrap();
        let current_facts = facts();
        let observation = session_observation_from_capture(current_facts, &captured);
        let session =
            SetupSession::from_observation(admitted.inventory().clone(), observation.clone())
                .unwrap();
        let options = SetupCliOptions {
            catalog_root: root.path().to_path_buf(),
            configuration_root: Some(temp.path().join("user-configurations")),
            saved_reference: "saved.alpha".to_string(),
            adb_path: None,
            serial: "device-1".to_string(),
        };
        let mut input = io::Cursor::new(b"profile.alpha plan.alpha\n".to_vec());
        let mut prompt = Vec::new();
        let mut observation_count = 0;
        let mut observe_current = || {
            observation_count += 1;
            if observation_count == 2 {
                return Err(SessionError::AdmissionBlocked);
            }
            Ok(observation.clone())
        };
        let mut observe_storage = || -> Result<Vec<DeviceVolume>, SessionError> {
            panic!("a blocked Engine obligation must stop before storage selection")
        };
        let result = describe_saved_setup_from_admitted_session(
            options,
            &catalog,
            &admitted,
            session,
            &mut input,
            &mut prompt,
            &mut SetupObservationCallbacks {
                session: &mut observe_current,
                storage: &mut observe_storage,
            },
        );

        assert_eq!(result.unwrap_err().0, "engine_admission_blocked");
        assert_eq!(observation_count, 2);
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn joined_preparation_uses_admitted_template_across_catalog_change_windows() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, saved_bytes, template_path) =
            write_saved_v3_setup_with_template(&temp, root.path());
        let template_a = fs::read(&template_path).unwrap();
        let oversized_template =
            vec![b'x'; crate::authored_models::MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT + 1];
        let catalog = CatalogSnapshot::legacy_local(root.path()).unwrap();
        let captured = capture_saved_setup_catalog(catalog.root()).unwrap();
        let admitted =
            crate::runtime_configuration::ConfirmedSavedCatalog::from_captured(captured.clone())
                .unwrap();
        let initial_inventory_digest = admitted.captured().content_sha256();
        let current_facts = facts();
        let initial = session_observation_from_capture(current_facts.clone(), &captured);
        let options = SetupCliOptions {
            catalog_root: root.path().to_path_buf(),
            configuration_root: Some(temp.path().join("user-configurations")),
            saved_reference: "saved.alpha".to_string(),
            adb_path: None,
            serial: "device-1".to_string(),
        };
        let config_names_before = fs::read_dir(options.configuration_root.as_ref().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>();

        #[derive(Clone, Copy)]
        enum CatalogChange {
            RestoredReplacement,
            MissingThenOversized,
            PersistentReplacement,
        }
        let run_with_catalog_drift = |change: CatalogChange| {
            let session =
                SetupSession::from_observation(admitted.inventory().clone(), initial.clone())
                    .unwrap();
            let mut input = io::Cursor::new(b"1\nSavegames\n".to_vec());
            let mut prompt = Vec::new();
            let mut session_calls = 0;
            let mut observe_current = || {
                session_calls += 1;
                if matches!(change, CatalogChange::MissingThenOversized) && session_calls == 1 {
                    let live = capture_saved_setup_catalog(catalog.root()).unwrap();
                    fs::remove_file(&template_path).unwrap();
                    return Ok(session_observation_from_capture(
                        current_facts.clone(),
                        &live,
                    ));
                }
                if matches!(change, CatalogChange::MissingThenOversized) && session_calls == 2 {
                    fs::write(&template_path, &template_a).unwrap();
                }
                if matches!(
                    change,
                    CatalogChange::RestoredReplacement | CatalogChange::MissingThenOversized
                ) && session_calls == 3
                {
                    fs::write(&template_path, &template_a).unwrap();
                }
                let live = capture_saved_setup_catalog(catalog.root()).unwrap();
                Ok(session_observation_from_capture(
                    current_facts.clone(),
                    &live,
                ))
            };
            let mut storage_calls = 0;
            let mut observe_storage = || {
                storage_calls += 1;
                if storage_calls == 2 {
                    if matches!(change, CatalogChange::MissingThenOversized) {
                        fs::write(&template_path, &oversized_template).unwrap();
                    } else {
                        fs::write(&template_path, "frame_limit=31\n").unwrap();
                    }
                }
                Ok(vec![available_internal_volume('a', 'b')])
            };
            let result = describe_saved_setup_from_admitted_session(
                options.clone(),
                &catalog,
                &admitted,
                session,
                &mut input,
                &mut prompt,
                &mut SetupObservationCallbacks {
                    session: &mut observe_current,
                    storage: &mut observe_storage,
                },
            );
            (result, session_calls, storage_calls)
        };

        let (ready, session_calls, storage_calls) =
            run_with_catalog_drift(CatalogChange::RestoredReplacement);
        assert_eq!(ready.unwrap()["status"], "ready");
        assert_eq!(session_calls, 5);
        assert_eq!(storage_calls, 4);
        assert_eq!(fs::read(&saved_path).unwrap(), saved_bytes);
        assert_eq!(fs::read(&template_path).unwrap(), template_a);
        assert_eq!(
            admitted.captured().content_sha256(),
            initial_inventory_digest
        );
        let config_names_after = fs::read_dir(options.configuration_root.as_ref().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(config_names_after, config_names_before);

        let (transient, _, _) = run_with_catalog_drift(CatalogChange::MissingThenOversized);
        assert_eq!(transient.unwrap()["status"], "ready");
        assert_eq!(fs::read(&saved_path).unwrap(), saved_bytes);
        assert_eq!(fs::read(&template_path).unwrap(), template_a);

        let (changed, _, _) = run_with_catalog_drift(CatalogChange::PersistentReplacement);
        assert_eq!(changed.unwrap_err().0, "setup_session_changed");
        assert_eq!(fs::read(&saved_path).unwrap(), saved_bytes);
        assert_eq!(fs::read(&template_path).unwrap(), b"frame_limit=31\n");
        let config_names_after_change = fs::read_dir(options.configuration_root.as_ref().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(config_names_after_change, config_names_before);
    }

    #[test]
    fn joined_saved_setup_resolves_template_case_using_catalog_filesystem() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (_saved_path, _, physical_template) =
            write_saved_v3_setup_with_template(&temp, root.path());
        let app_path = root.path().join("apps/test.app.yaml");
        let app_source = fs::read_to_string(&app_path)
            .unwrap()
            .replace("test.app/default.cfg", "test.app/DeFaUlT.cfg");
        fs::write(&app_path, &app_source).unwrap();
        let captured = capture_saved_setup_catalog(root.path()).unwrap();
        let app = crate::authored_models::parse_app_definition_yaml(
            std::str::from_utf8(captured.file("apps/test.app.yaml").unwrap()).unwrap(),
        )
        .unwrap();
        let template_path_in_app = app.configurations["main"].templates["default"].path.clone();
        let authored_template = root.path().join("apps").join(&template_path_in_app);
        let mixed_case_path_exists = authored_template.exists();
        let alias_resolves_to_template = mixed_case_path_exists
            && fs::canonicalize(&authored_template)
                .ok()
                .zip(fs::canonicalize(&physical_template).ok())
                .is_some_and(|(authored, physical)| authored == physical);
        if alias_resolves_to_template {
            let mut saved = crate::user_configuration::parse_user_configuration(
                &fs::read_to_string(&_saved_path).unwrap(),
            )
            .unwrap();
            crate::user_configuration::prepare_configuration_for_v3_write(
                &mut saved,
                &_saved_path,
                root.path(),
            )
            .unwrap();
            fs::write(
                &_saved_path,
                crate::user_configuration::emit_user_configuration_yaml(&saved).unwrap(),
            )
            .unwrap();
        }
        let recipe_path = root.path().join("recipes/shared.yaml");
        let recipe_yaml: serde_yaml::Value =
            serde_yaml::from_slice(captured.file("recipes/shared.yaml").unwrap()).unwrap();
        let recipe =
            crate::yaml::parse_recipe_mapping(recipe_yaml.as_mapping().unwrap(), &recipe_path)
                .unwrap();
        let contract =
            crate::configuration_renderer::selected_template_contract_from_captured_catalog(
                &app, &recipe, &captured,
            );

        if alias_resolves_to_template {
            let contract = contract.unwrap();
            assert_eq!(contract["contents"]["entries"]["frame_limit"], 30);
        } else {
            assert_eq!(contract.unwrap_err().code(), "render_template_unavailable");
            assert!(!mixed_case_path_exists);
            fs::write(
                root.path().join("apps/test.app/DeFaUlT.cfg"),
                "frame_limit=31\n",
            )
            .unwrap();
            let distinct_app_source = app_source.replace(
                "    templates:\n      default:\n        path: test.app/DeFaUlT.cfg",
                "    templates:\n      default:\n        path: test.app/DeFaUlT.cfg\n        variables: {}\n      lower:\n        path: test.app/default.cfg",
            );
            fs::write(&app_path, distinct_app_source).unwrap();
            let mut saved = crate::user_configuration::parse_user_configuration(
                &fs::read_to_string(&_saved_path).unwrap(),
            )
            .unwrap();
            crate::user_configuration::prepare_configuration_for_v3_write(
                &mut saved,
                &_saved_path,
                root.path(),
            )
            .unwrap();
            fs::write(
                &_saved_path,
                crate::user_configuration::emit_user_configuration_yaml(&saved).unwrap(),
            )
            .unwrap();
            let distinct_capture = capture_saved_setup_catalog(root.path()).unwrap();
            assert_eq!(
                distinct_capture.file("apps/test.app/default.cfg"),
                Some(b"frame_limit=30\n".as_slice())
            );
            assert_eq!(
                distinct_capture.file("apps/test.app/DeFaUlT.cfg"),
                Some(b"frame_limit=31\n".as_slice())
            );
        }

        let missing_source = app_source.replace(&template_path_in_app, "test.app/missing.cfg");
        fs::write(app_path, missing_source).unwrap();
        let missing_capture = capture_saved_setup_catalog(root.path()).unwrap();
        let missing_app = crate::authored_models::parse_app_definition_yaml(
            std::str::from_utf8(missing_capture.file("apps/test.app.yaml").unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(
            crate::configuration_renderer::selected_template_contract_from_captured_catalog(
                &missing_app,
                &recipe,
                &missing_capture,
            )
            .unwrap_err()
            .code(),
            "render_template_unavailable"
        );
    }

    #[test]
    fn joined_cli_session_blanks_for_a_proven_different_profile() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, saved_bytes) = write_saved_v3_setup(&temp, root.path(), false);
        write_profile(
            root.path(),
            "profile.plan.beta",
            "  manufacturer_contains: [ARBOR]\n",
            "",
        );
        write_plan(root.path(), "plan.beta.private", "profile.plan.beta");
        let catalog = CatalogSnapshot::legacy_local(root.path()).unwrap();
        let captured = capture_saved_setup_catalog(catalog.root()).unwrap();
        let admitted =
            crate::runtime_configuration::ConfirmedSavedCatalog::from_captured(captured.clone())
                .unwrap();
        let mut beta_facts = facts();
        beta_facts.serial = Some("plan".to_string());
        beta_facts.model = Some("BetaDevice".to_string());
        let initial = session_observation_from_capture(beta_facts.clone(), &captured);
        let session =
            SetupSession::from_observation(admitted.inventory().clone(), initial).unwrap();
        let options = SetupCliOptions {
            catalog_root: root.path().to_path_buf(),
            configuration_root: Some(temp.path().join("user-configurations")),
            saved_reference: "saved.alpha".to_string(),
            adb_path: None,
            serial: "plan".to_string(),
        };
        let mut input = io::Cursor::new(b"profile.plan.beta plan.beta.private\n".to_vec());
        let mut prompt = Vec::new();
        let mut observe_current = || {
            Ok(session_observation_from_capture(
                beta_facts.clone(),
                &captured,
            ))
        };
        let mut observe_storage = || -> Result<Vec<DeviceVolume>, SessionError> {
            panic!("a proven different profile must return before storage observation")
        };

        let blank = describe_saved_setup_from_admitted_session(
            options,
            &catalog,
            &admitted,
            session,
            &mut input,
            &mut prompt,
            &mut SetupObservationCallbacks {
                session: &mut observe_current,
                storage: &mut observe_storage,
            },
        )
        .unwrap();
        assert_eq!(blank["status"], "blank_setup");
        assert_eq!(blank["profileId"], "[omitted]");
        assert_eq!(blank["devicePlan"], "[omitted]");
        assert_eq!(blank["selectedRecipes"], json!([]));
        assert!(!blank.to_string().contains("plan"));
        assert_eq!(fs::read(&saved_path).unwrap(), saved_bytes);
        let prompt_text = String::from_utf8(prompt).unwrap();
        assert!(prompt_text.contains("profile.plan.beta"));
        assert!(prompt_text.contains("plan.beta.private"));
    }

    #[test]
    fn joined_cli_offer_error_sanitizes_dynamic_values_and_keeps_prompt_selectable() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let _ = write_saved_v3_setup(&temp, root.path(), false);
        write_profile(
            root.path(),
            "profile.plan.generic",
            "  manufacturer_contains: [ARBOR]\n",
            "metadata:\n  safe_generic: true\n",
        );
        write_plan(root.path(), "plan.plan.generic", "profile.plan.generic");
        write_profile(
            root.path(),
            "profile.ordinary.generic",
            "  manufacturer_contains: [ARBOR]\n",
            "metadata:\n  safe_generic: true\n",
        );
        write_plan(root.path(), "safe.generic", "profile.ordinary.generic");
        write_profile(
            root.path(),
            "profile.plan.incomplete",
            "  manufacturer_contains: [ARBOR]\n  brand_contains: [ARBOR]\n",
            "",
        );

        let catalog = CatalogSnapshot::legacy_local(root.path()).unwrap();
        let captured = capture_saved_setup_catalog(catalog.root()).unwrap();
        let admitted =
            crate::runtime_configuration::ConfirmedSavedCatalog::from_captured(captured.clone())
                .unwrap();
        let mut current_facts = facts();
        current_facts.serial = Some("plan".to_string());
        let initial = session_observation_from_capture(current_facts.clone(), &captured);
        let session =
            SetupSession::from_observation(admitted.inventory().clone(), initial).unwrap();
        let options = SetupCliOptions {
            catalog_root: root.path().to_path_buf(),
            configuration_root: Some(temp.path().join("user-configurations")),
            saved_reference: "saved.alpha".to_string(),
            adb_path: None,
            serial: "plan".to_string(),
        };
        let mut input = io::Cursor::new(Vec::new());
        let mut prompt = Vec::new();
        let mut observe_current = || {
            Ok(session_observation_from_capture(
                current_facts.clone(),
                &captured,
            ))
        };
        let mut observe_storage = || -> Result<Vec<DeviceVolume>, SessionError> {
            panic!("an unanswered profile choice must stop before storage observation")
        };

        let (code, _, details) = describe_saved_setup_from_admitted_session(
            options,
            &catalog,
            &admitted,
            session,
            &mut input,
            &mut prompt,
            &mut SetupObservationCallbacks {
                session: &mut observe_current,
                storage: &mut observe_storage,
            },
        )
        .unwrap_err();

        assert_eq!(code, "setup_selection_required");
        assert_eq!(details["incompleteProfileIds"], json!(["[omitted]"]));
        assert!(details["requiresExplicitChoice"].as_bool().unwrap());
        assert!(details["resolutionStatus"].is_string());
        let choices = details["choices"].as_array().unwrap();
        let private_choice = choices
            .iter()
            .find(|choice| choice["profileId"] == "[omitted]")
            .unwrap();
        assert_eq!(private_choice["profileName"], "[omitted]");
        assert_eq!(private_choice["planId"], "[omitted]");
        assert_eq!(private_choice["planName"], "[omitted]");
        assert_eq!(private_choice["generic"], true);
        let ordinary_choice = choices
            .iter()
            .find(|choice| choice["profileId"] == "profile.ordinary.generic")
            .unwrap();
        assert_eq!(ordinary_choice["profileName"], "profile.ordinary.generic");
        assert_eq!(ordinary_choice["planId"], "safe.generic");
        assert_eq!(ordinary_choice["planName"], "safe.generic");
        assert!(!details.to_string().contains("profile.plan.generic"));
        assert!(!details.to_string().contains("plan.plan.generic"));
        let prompt_text = String::from_utf8(prompt).unwrap();
        assert!(prompt_text.contains("profile.plan.generic"));
        assert!(prompt_text.contains("plan.plan.generic"));
    }

    #[test]
    fn joined_cli_description_preserves_explicit_managed_property_override() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, saved_bytes) =
            write_recommendation_saved_setup(&temp, root.path(), Some(("mode", false)), false);
        let catalog = CatalogSnapshot::legacy_local(root.path()).unwrap();
        let captured = capture_saved_setup_catalog(catalog.root()).unwrap();
        let admitted =
            crate::runtime_configuration::ConfirmedSavedCatalog::from_captured(captured.clone())
                .unwrap();
        let mut alpha_facts = facts();
        alpha_facts.model = Some("AlphaDevice".to_string());
        let initial = session_observation_from_capture(alpha_facts.clone(), &captured);
        let session =
            SetupSession::from_observation(admitted.inventory().clone(), initial).unwrap();
        let options = SetupCliOptions {
            catalog_root: root.path().to_path_buf(),
            configuration_root: Some(temp.path().join("user-configurations")),
            saved_reference: "saved.alpha".to_string(),
            adb_path: None,
            serial: "device-1".to_string(),
        };
        let mut input = io::Cursor::new(b"profile.alpha plan.alpha\n".to_vec());
        let mut prompt = Vec::new();
        let mut observe_current = || {
            Ok(session_observation_from_capture(
                alpha_facts.clone(),
                &captured,
            ))
        };
        let mut observe_storage = || Ok(Vec::new());
        let description = describe_saved_setup_from_admitted_session(
            options,
            &catalog,
            &admitted,
            session,
            &mut input,
            &mut prompt,
            &mut SetupObservationCallbacks {
                session: &mut observe_current,
                storage: &mut observe_storage,
            },
        )
        .unwrap();

        assert_eq!(description["status"], "ready");
        assert_eq!(
            description["managedPropertyRecommendations"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let recommendation = &description["managedPropertyRecommendations"][0];
        assert_eq!(recommendation["value"], false);
        assert_eq!(recommendation["explicit"], true);
        assert_eq!(recommendation["tier"], "exact_model");
        assert_eq!(recommendation["profileId"], "profile.alpha");
        assert_eq!(recommendation["planId"], "plan.alpha");
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn joined_cli_description_does_not_attribute_input_replaced_by_recipe_property_operation() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, _) =
            write_recommendation_saved_setup(&temp, root.path(), Some(("mode", false)), false);

        let recipe_path = root.path().join("recipes/shared.yaml");
        let mut recipe: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&recipe_path).unwrap()).unwrap();
        recipe["config"]["properties"] =
            serde_yaml::from_str("setting:\n  override:\n    value: true\n").unwrap();
        fs::write(&recipe_path, serde_yaml::to_string(&recipe).unwrap()).unwrap();

        let mut saved = crate::user_configuration::parse_user_configuration(
            &fs::read_to_string(&saved_path).unwrap(),
        )
        .unwrap();
        crate::user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &saved_path,
            root.path(),
        )
        .unwrap();
        let saved_bytes = crate::user_configuration::emit_user_configuration_yaml(&saved)
            .unwrap()
            .into_bytes();
        fs::write(&saved_path, &saved_bytes).unwrap();

        let description =
            describe_from_current_fixture(&temp, root.path(), b"profile.alpha plan.alpha\n");

        assert_eq!(description["status"], "ready");
        let input = description["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|input| input["recipeId"] == "shared.recipe" && input["inputId"] == "mode")
            .unwrap();
        assert_eq!(input["value"], false);

        let recommendation = &description["managedPropertyRecommendations"][0];
        assert_eq!(recommendation["value"], true);
        assert_eq!(recommendation["explicit"], false);
        assert_eq!(recommendation["tier"], "exact_model");
        assert!(recommendation.get("overrideRecipeId").is_none());
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn joined_cli_description_keeps_override_recipe_provenance_when_plan_winner_differs() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, _) =
            write_recommendation_saved_setup(&temp, root.path(), Some(("mode", false)), false);
        let saved_bytes = add_shared_recommendation_recipe(root.path(), &saved_path);
        let catalog = CatalogSnapshot::legacy_local(root.path()).unwrap();
        let captured = capture_saved_setup_catalog(catalog.root()).unwrap();
        let admitted =
            crate::runtime_configuration::ConfirmedSavedCatalog::from_captured(captured.clone())
                .unwrap();
        let mut current_facts = facts();
        current_facts.model = Some("AlphaDevice".to_string());
        let initial = session_observation_from_capture(current_facts.clone(), &captured);
        let session =
            SetupSession::from_observation(admitted.inventory().clone(), initial).unwrap();
        let options = SetupCliOptions {
            catalog_root: root.path().to_path_buf(),
            configuration_root: Some(temp.path().join("user-configurations")),
            saved_reference: "saved.alpha".to_string(),
            adb_path: None,
            serial: "device-1".to_string(),
        };
        let mut input = io::Cursor::new(b"profile.alpha plan.alpha\n".to_vec());
        let mut prompt = Vec::new();
        let mut observe_current = || {
            Ok(session_observation_from_capture(
                current_facts.clone(),
                &captured,
            ))
        };
        let mut observe_storage = || Ok(Vec::new());
        let description = describe_saved_setup_from_admitted_session(
            options,
            &catalog,
            &admitted,
            session,
            &mut input,
            &mut prompt,
            &mut SetupObservationCallbacks {
                session: &mut observe_current,
                storage: &mut observe_storage,
            },
        )
        .unwrap();

        let recommendation = &description["managedPropertyRecommendations"][0];
        assert_eq!(recommendation["value"], false);
        assert_eq!(recommendation["explicit"], true);
        assert_eq!(recommendation["recipeId"], "other.recipe");
        assert_eq!(recommendation["overrideRecipeId"], "shared.recipe");
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn explicit_saved_mapping_survives_when_plan_has_no_recommendations() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, _) =
            write_recommendation_saved_setup(&temp, root.path(), Some(("mode", false)), false);
        let _ = add_shared_recommendation_recipe(root.path(), &saved_path);
        let saved_bytes = clear_plan_recommendations(root.path(), &saved_path);
        let catalog = CatalogSnapshot::legacy_local(root.path()).unwrap();
        let captured = capture_saved_setup_catalog(catalog.root()).unwrap();
        let admitted =
            crate::runtime_configuration::ConfirmedSavedCatalog::from_captured(captured.clone())
                .unwrap();
        let mut current_facts = facts();
        current_facts.model = Some("AlphaDevice".to_string());
        let observation = session_observation_from_capture(current_facts.clone(), &captured);
        let session =
            SetupSession::from_observation(admitted.inventory().clone(), observation).unwrap();
        let options = SetupCliOptions {
            catalog_root: root.path().to_path_buf(),
            configuration_root: Some(temp.path().join("user-configurations")),
            saved_reference: "saved.alpha".to_string(),
            adb_path: None,
            serial: "device-1".to_string(),
        };
        let mut input = io::Cursor::new(b"profile.alpha plan.alpha\n".to_vec());
        let mut prompt = Vec::new();
        let mut observe_current = || {
            Ok(session_observation_from_capture(
                current_facts.clone(),
                &captured,
            ))
        };
        let mut observe_storage = || Ok(Vec::new());
        let description = describe_saved_setup_from_admitted_session(
            options,
            &catalog,
            &admitted,
            session,
            &mut input,
            &mut prompt,
            &mut SetupObservationCallbacks {
                session: &mut observe_current,
                storage: &mut observe_storage,
            },
        )
        .unwrap();

        let recommendation = &description["managedPropertyRecommendations"][0];
        assert_eq!(recommendation["value"], false);
        assert_eq!(recommendation["explicit"], true);
        assert_eq!(recommendation["tier"], "explicit_saved");
        assert_eq!(recommendation["overrideRecipeId"], "shared.recipe");
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn explicit_saved_mapping_with_invalid_property_value_requires_repair() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, _) =
            write_recommendation_saved_setup(&temp, root.path(), Some(("mode", false)), false);

        let app_path = root.path().join("apps/test.app.yaml");
        let mut app: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&app_path).unwrap()).unwrap();
        app["configurations"]["main"]["managed_properties"]["setting"]["default"] =
            serde_yaml::Value::Bool(true);
        app["configurations"]["main"]["managed_properties"]["setting"]["validators"]
            ["allowed_values"] = serde_yaml::Value::Sequence(vec![serde_yaml::Value::Bool(true)]);
        fs::write(&app_path, serde_yaml::to_string(&app).unwrap()).unwrap();
        let saved_bytes = clear_plan_recommendations(root.path(), &saved_path);

        let result =
            try_describe_from_current_fixture(&temp, root.path(), b"profile.alpha plan.alpha\n");

        assert_eq!(result.unwrap_err().0, "saved_configuration_repair_required");
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn shared_property_overrides_follow_deterministic_selected_recipe_order() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, _) =
            write_recommendation_saved_setup(&temp, root.path(), Some(("mode", false)), false);
        let _ = add_shared_recommendation_recipe(root.path(), &saved_path);

        for (other_value, expected_value) in [(false, false), (true, true)] {
            let saved_bytes = save_other_recipe_override(root.path(), &saved_path, other_value);
            let description =
                describe_from_current_fixture(&temp, root.path(), b"profile.alpha plan.alpha\n");
            let recommendation = &description["managedPropertyRecommendations"][0];
            assert_eq!(recommendation["value"], expected_value);
            assert_eq!(recommendation["explicit"], true);
            assert_eq!(recommendation["overrideRecipeId"], "other.recipe");
            assert_eq!(recommendation["sensitive"], false);
            assert_eq!(fs::read(&saved_path).unwrap(), saved_bytes);
        }
    }

    fn mark_shared_mode_sensitive(root: &Path) {
        let path = root.join("recipes/shared.yaml");
        let mut recipe: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        recipe["inputs"]["mode"]["sensitive"] = serde_yaml::Value::Bool(true);
        fs::write(path, serde_yaml::to_string(&recipe).unwrap()).unwrap();
    }

    #[test]
    fn mixed_sensitive_shared_property_recommendation_cannot_be_downgraded() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, _) =
            write_recommendation_saved_setup(&temp, root.path(), Some(("mode", false)), false);
        mark_shared_mode_sensitive(root.path());
        let _ = add_shared_recommendation_recipe(root.path(), &saved_path);
        let _ = save_other_recipe_override(root.path(), &saved_path, true);

        let description =
            describe_from_current_fixture(&temp, root.path(), b"profile.alpha plan.alpha\n");
        let recommendation = &description["managedPropertyRecommendations"][0];
        assert_eq!(recommendation["recipeId"], "other.recipe");
        assert_eq!(recommendation["overrideRecipeId"], "other.recipe");
        assert_eq!(recommendation["sensitive"], true);
        assert!(recommendation["value"].is_null());
        assert!(recommendation["overrideValue"].is_null());
    }

    #[test]
    fn mixed_sensitive_shared_property_saved_only_value_cannot_be_downgraded() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, _) =
            write_recommendation_saved_setup(&temp, root.path(), Some(("mode", false)), false);
        mark_shared_mode_sensitive(root.path());
        let _ = add_shared_recommendation_recipe(root.path(), &saved_path);
        let _ = save_other_recipe_override(root.path(), &saved_path, true);
        let _ = clear_plan_recommendations(root.path(), &saved_path);

        let description =
            describe_from_current_fixture(&temp, root.path(), b"profile.alpha plan.alpha\n");
        let recommendation = &description["managedPropertyRecommendations"][0];
        assert_eq!(recommendation["tier"], "explicit_saved");
        assert_eq!(recommendation["sensitive"], true);
        assert!(recommendation["value"].is_null());
        assert!(recommendation["overrideValue"].is_null());
    }

    #[test]
    fn joined_saved_setup_accepts_a_supported_json_template_asset() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, _) = write_recommendation_saved_setup(&temp, root.path(), None, false);
        let app_path = root.path().join("apps/test.app.yaml");
        let app = fs::read_to_string(&app_path).unwrap();
        let app = app
            .replace("format: key_value/v1", "format: json/v1")
            .replace("test.app/default.cfg", "test.app/default.json");
        fs::write(app_path, app).unwrap();
        fs::write(
            root.path().join("apps/test.app/default.json"),
            "{\"mode\":\"{{emuchef:profile_mode}}\"}\n",
        )
        .unwrap();
        let mut saved = crate::user_configuration::parse_user_configuration(
            &fs::read_to_string(&saved_path).unwrap(),
        )
        .unwrap();
        crate::user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &saved_path,
            root.path(),
        )
        .unwrap();
        let bytes = crate::user_configuration::emit_user_configuration_yaml(&saved).unwrap();
        fs::write(&saved_path, bytes).unwrap();

        let description =
            describe_from_current_fixture(&temp, root.path(), b"profile.alpha plan.alpha\n");

        assert_eq!(description["status"], "ready");
        assert_eq!(description["profileId"], "profile.alpha");
        assert!(description["managedPropertyRecommendations"].is_array());
    }

    #[test]
    fn native_description_redacts_sensitive_saved_input_values() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, _) =
            write_recommendation_saved_setup(&temp, root.path(), Some(("mode", false)), false);
        let recipe_path = root.path().join("recipes/shared.yaml");
        let mut recipe: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&recipe_path).unwrap()).unwrap();
        recipe["inputs"]["mode"]["sensitive"] = serde_yaml::Value::Bool(true);
        fs::write(recipe_path, serde_yaml::to_string(&recipe).unwrap()).unwrap();
        let mut saved = crate::user_configuration::parse_user_configuration(
            &fs::read_to_string(&saved_path).unwrap(),
        )
        .unwrap();
        crate::user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &saved_path,
            root.path(),
        )
        .unwrap();
        fs::write(
            &saved_path,
            crate::user_configuration::emit_user_configuration_yaml(&saved).unwrap(),
        )
        .unwrap();

        let description =
            describe_from_current_fixture(&temp, root.path(), b"profile.alpha plan.alpha\n");

        let input = description["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|input| input["recipeId"] == "shared.recipe" && input["inputId"] == "mode")
            .unwrap();
        assert_eq!(input["sensitive"], true);
        assert!(input["value"].is_null());
        let recommendation = &description["managedPropertyRecommendations"][0];
        assert_eq!(recommendation["sensitive"], true);
        assert!(recommendation["value"].is_null());
        assert!(recommendation["overrideValue"].is_null());
    }

    #[test]
    fn native_description_redacts_sensitive_recommendation_without_saved_override() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, _) = write_recommendation_saved_setup(&temp, root.path(), None, false);
        let recipe_path = root.path().join("recipes/shared.yaml");
        let mut recipe: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&recipe_path).unwrap()).unwrap();
        recipe["inputs"]["mode"]["sensitive"] = serde_yaml::Value::Bool(true);
        fs::write(&recipe_path, serde_yaml::to_string(&recipe).unwrap()).unwrap();

        let mut saved = crate::user_configuration::parse_user_configuration(
            &fs::read_to_string(&saved_path).unwrap(),
        )
        .unwrap();
        crate::user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &saved_path,
            root.path(),
        )
        .unwrap();
        fs::write(
            &saved_path,
            crate::user_configuration::emit_user_configuration_yaml(&saved).unwrap(),
        )
        .unwrap();

        let description =
            describe_from_current_fixture(&temp, root.path(), b"profile.alpha plan.alpha\n");
        let recommendation = description["managedPropertyRecommendations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|recommendation| recommendation["propertyId"] == "setting")
            .unwrap();
        assert_eq!(recommendation["sensitive"], true);
        assert!(recommendation["value"].is_null());
        assert!(!recommendation["explicit"].as_bool().unwrap());
    }

    #[test]
    fn native_description_redacts_sensitive_enum_diagnostics_only() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, _) = write_saved_v3_setup(&temp, root.path(), false);
        let recipe_path = root.path().join("recipes/shared.yaml");
        let mut recipe: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&recipe_path).unwrap()).unwrap();
        recipe["inputs"]["value"] = serde_yaml::from_str(
            "type: enum\nrequired: false\ndefault: secret-choice\nsensitive: true\noptions:\n  - value: secret-choice\n",
        )
        .unwrap();
        recipe["inputs"]["ordinary_choice"] = serde_yaml::from_str(
            "type: enum\nrequired: false\ndefault: safe-choice\noptions:\n  - value: safe-choice\n",
        )
        .unwrap();
        fs::write(&recipe_path, serde_yaml::to_string(&recipe).unwrap()).unwrap();
        for plan_id in ["plan.alpha", "plan.beta"] {
            let plan_path = root.path().join(format!("device_plans/{plan_id}.yaml"));
            let mut plan: serde_yaml::Value =
                serde_yaml::from_str(&fs::read_to_string(&plan_path).unwrap()).unwrap();
            plan["overrides"] = serde_yaml::from_str(
                "shared.recipe/value: invalid-secret\nshared.recipe/ordinary_choice: invalid-ordinary\n",
            )
            .unwrap();
            fs::write(plan_path, serde_yaml::to_string(&plan).unwrap()).unwrap();
        }
        let mut saved = crate::user_configuration::parse_user_configuration(
            &fs::read_to_string(&saved_path).unwrap(),
        )
        .unwrap();
        saved.bindings.shift_remove("shared.recipe/value");
        saved.bindings.shift_remove("shared.recipe/ordinary_choice");
        crate::user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &saved_path,
            root.path(),
        )
        .unwrap();
        fs::write(
            &saved_path,
            crate::user_configuration::emit_user_configuration_yaml(&saved).unwrap(),
        )
        .unwrap();

        let description =
            describe_from_current_fixture(&temp, root.path(), b"profile.alpha plan.alpha\n");

        let sensitive = description["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|input| input["key"] == "shared.recipe/value")
            .unwrap();
        let ordinary = description["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|input| input["key"] == "shared.recipe/ordinary_choice")
            .unwrap();
        assert_eq!(sensitive["sensitive"], true);
        assert!(!sensitive["diagnostics"].as_array().unwrap().is_empty());
        assert_eq!(
            sensitive["diagnostics"][0]["details"]["expected"],
            Value::Null
        );
        assert_eq!(ordinary["sensitive"], false);
        assert_eq!(
            ordinary["diagnostics"][0]["details"]["expected"],
            json!(["safe-choice"])
        );

        let sensitive_top_level = description["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|diagnostic| diagnostic["key"] == "shared.recipe/value")
            .unwrap();
        let ordinary_top_level = description["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|diagnostic| diagnostic["key"] == "shared.recipe/ordinary_choice")
            .unwrap();
        assert_eq!(sensitive_top_level["code"], "binding_validation_failed");
        assert_eq!(sensitive_top_level["details"]["expected"], Value::Null);
        assert_eq!(
            ordinary_top_level["details"]["expected"],
            json!(["safe-choice"])
        );
    }

    #[test]
    fn native_description_omits_sensitive_option_values_and_derived_labels() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, _) = write_saved_v3_setup(&temp, root.path(), false);
        let recipe_path = root.path().join("recipes/shared.yaml");
        let mut recipe: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&recipe_path).unwrap()).unwrap();
        recipe["inputs"]["value"] = serde_yaml::from_str(
            "type: enum\nrole: mode\nlabel: Sensitive choice\nrequired: false\ndefault: secret-choice\nsensitive: true\noptions:\n  - value: secret-choice\n",
        )
        .unwrap();
        recipe["inputs"]["ordinary_choice"] = serde_yaml::from_str(
            "type: enum\nrequired: false\ndefault: safe-choice\noptions:\n  - value: safe-choice\n",
        )
        .unwrap();
        fs::write(&recipe_path, serde_yaml::to_string(&recipe).unwrap()).unwrap();

        let mut saved = crate::user_configuration::parse_user_configuration(
            &fs::read_to_string(&saved_path).unwrap(),
        )
        .unwrap();
        saved
            .bindings
            .insert("shared.recipe/value".to_string(), json!("secret-choice"));
        crate::user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &saved_path,
            root.path(),
        )
        .unwrap();
        fs::write(
            &saved_path,
            crate::user_configuration::emit_user_configuration_yaml(&saved).unwrap(),
        )
        .unwrap();

        let description =
            describe_from_current_fixture(&temp, root.path(), b"profile.alpha plan.alpha\n");

        let sensitive = description["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|input| input["recipeId"] == "shared.recipe" && input["inputId"] == "value")
            .unwrap();
        assert_eq!(sensitive["sensitive"], true);
        assert!(sensitive["value"].is_null());
        assert!(sensitive["default"].is_null());
        assert_eq!(sensitive["options"].as_array().unwrap().len(), 1);
        assert!(sensitive["options"][0]["value"].is_null());
        assert!(sensitive["options"][0]["label"].is_null());

        let ordinary = description["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|input| {
                input["recipeId"] == "shared.recipe" && input["inputId"] == "ordinary_choice"
            })
            .unwrap();
        assert_eq!(ordinary["sensitive"], false);
        assert_eq!(ordinary["options"][0]["value"], "safe-choice");
        assert_eq!(ordinary["options"][0]["label"], "safe-choice");
    }

    #[test]
    fn joined_cli_description_preserves_safe_values_and_omits_paths_and_serials() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, _) = write_saved_v3_setup(&temp, root.path(), false);
        let recipe_path = root.path().join("recipes/shared.yaml");
        let mut recipe: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&recipe_path).unwrap()).unwrap();
        recipe["inputs"]["endpoint"] =
            serde_yaml::from_str("type: string\nrequired: false\ndefault: ''\n").unwrap();
        recipe["inputs"]["settings"] =
            serde_yaml::from_str("type: object\nrequired: false\ndefault: {}\n").unwrap();
        recipe["inputs"]["local_path"] =
            serde_yaml::from_str("type: path\nrequired: false\ndefault: ''\n").unwrap();
        recipe["inputs"]["device_serial"] =
            serde_yaml::from_str("type: string\nrequired: false\ndefault: ''\n").unwrap();
        fs::write(&recipe_path, serde_yaml::to_string(&recipe).unwrap()).unwrap();

        let mut saved = crate::user_configuration::parse_user_configuration(
            &fs::read_to_string(&saved_path).unwrap(),
        )
        .unwrap();
        saved.bindings.insert(
            "shared.recipe/endpoint".to_string(),
            json!("https://example.com/catalog"),
        );
        saved.bindings.insert(
            "shared.recipe/settings".to_string(),
            json!({"pathStyle": "compact"}),
        );
        saved.bindings.insert(
            "shared.recipe/local_path".to_string(),
            json!("/private/source.cfg"),
        );
        saved
            .bindings
            .insert("shared.recipe/device_serial".to_string(), json!("device-1"));
        crate::user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &saved_path,
            root.path(),
        )
        .unwrap();
        let saved_bytes = crate::user_configuration::emit_user_configuration_yaml(&saved)
            .unwrap()
            .into_bytes();
        fs::write(&saved_path, &saved_bytes).unwrap();

        let description =
            describe_from_current_fixture(&temp, root.path(), b"profile.alpha plan.alpha\n");
        let input_value = |id: &str| {
            description["inputs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|input| input["recipeId"] == "shared.recipe" && input["inputId"] == id)
                .unwrap()["value"]
                .clone()
        };

        assert_eq!(input_value("endpoint"), "https://example.com/catalog");
        assert_eq!(input_value("settings"), json!({"pathStyle": "compact"}));
        let local_path = description["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|input| input["type"] == "path")
            .unwrap();
        assert_eq!(local_path["inputId"], "local_path");
        assert_eq!(local_path["value"], "[omitted]");
        assert_eq!(input_value("device_serial"), "[omitted]");
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn invalid_saved_input_requires_explicit_repair_before_ready_description() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, _) =
            write_recommendation_saved_setup(&temp, root.path(), Some(("mode", false)), false);
        let mut saved = crate::user_configuration::parse_user_configuration(
            &fs::read_to_string(&saved_path).unwrap(),
        )
        .unwrap();
        saved
            .bindings
            .insert("shared.recipe/mode".to_string(), json!("not-a-boolean"));
        crate::user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &saved_path,
            root.path(),
        )
        .unwrap();
        fs::write(
            &saved_path,
            crate::user_configuration::emit_user_configuration_yaml(&saved).unwrap(),
        )
        .unwrap();

        let result =
            try_describe_from_current_fixture(&temp, root.path(), b"profile.alpha plan.alpha\n");

        assert_eq!(result.unwrap_err().0, "saved_configuration_repair_required");
    }

    #[test]
    fn joined_cli_description_resolves_absent_managed_property_from_current_facts() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, saved_bytes) =
            write_recommendation_saved_setup(&temp, root.path(), None, false);
        let catalog = CatalogSnapshot::legacy_local(root.path()).unwrap();
        let captured = capture_saved_setup_catalog(catalog.root()).unwrap();
        let admitted =
            crate::runtime_configuration::ConfirmedSavedCatalog::from_captured(captured.clone())
                .unwrap();
        let mut current_facts = facts();
        current_facts.model = Some("OtherDevice".to_string());
        current_facts.brand = Some("ARBOR".to_string());
        let initial = session_observation_from_capture(current_facts.clone(), &captured);
        let session =
            SetupSession::from_observation(admitted.inventory().clone(), initial).unwrap();
        let options = SetupCliOptions {
            catalog_root: root.path().to_path_buf(),
            configuration_root: Some(temp.path().join("user-configurations")),
            saved_reference: "saved.alpha".to_string(),
            adb_path: None,
            serial: "device-1".to_string(),
        };
        let mut input = io::Cursor::new(b"profile.alpha plan.alpha\n".to_vec());
        let mut prompt = Vec::new();
        let mut observe_current = || {
            Ok(session_observation_from_capture(
                current_facts.clone(),
                &captured,
            ))
        };
        let mut observe_storage = || Ok(Vec::new());
        let description = describe_saved_setup_from_admitted_session(
            options,
            &catalog,
            &admitted,
            session,
            &mut input,
            &mut prompt,
            &mut SetupObservationCallbacks {
                session: &mut observe_current,
                storage: &mut observe_storage,
            },
        )
        .unwrap();

        assert_eq!(
            description["managedPropertyRecommendations"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let recommendation = &description["managedPropertyRecommendations"][0];
        assert_eq!(recommendation["value"], false);
        assert_eq!(recommendation["explicit"], false);
        assert_eq!(recommendation["tier"], "brand");
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn saved_input_with_property_name_at_another_template_path_is_not_misreported() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, saved_bytes) =
            write_recommendation_saved_setup(&temp, root.path(), Some(("setting", false)), true);
        let catalog = CatalogSnapshot::legacy_local(root.path()).unwrap();
        let captured = capture_saved_setup_catalog(catalog.root()).unwrap();
        let admitted =
            crate::runtime_configuration::ConfirmedSavedCatalog::from_captured(captured.clone())
                .unwrap();
        let mut current_facts = facts();
        current_facts.model = Some("AlphaDevice".to_string());
        let initial = session_observation_from_capture(current_facts.clone(), &captured);
        let session =
            SetupSession::from_observation(admitted.inventory().clone(), initial).unwrap();
        let options = SetupCliOptions {
            catalog_root: root.path().to_path_buf(),
            configuration_root: Some(temp.path().join("user-configurations")),
            saved_reference: "saved.alpha".to_string(),
            adb_path: None,
            serial: "device-1".to_string(),
        };
        let mut input = io::Cursor::new(b"profile.alpha plan.alpha\n".to_vec());
        let mut prompt = Vec::new();
        let mut observe_current = || {
            Ok(session_observation_from_capture(
                current_facts.clone(),
                &captured,
            ))
        };
        let mut observe_storage = || Ok(Vec::new());
        let description = describe_saved_setup_from_admitted_session(
            options,
            &catalog,
            &admitted,
            session,
            &mut input,
            &mut prompt,
            &mut SetupObservationCallbacks {
                session: &mut observe_current,
                storage: &mut observe_storage,
            },
        )
        .unwrap();

        let recommendation = &description["managedPropertyRecommendations"][0];
        assert_eq!(recommendation["value"], true);
        assert_eq!(recommendation["explicit"], false);
        assert_eq!(recommendation["tier"], "exact_model");
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn joined_cli_session_requires_and_revalidates_current_setup_storage() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, _) = write_saved_v3_setup(&temp, root.path(), true);
        let recipe_path = root.path().join("recipes/shared.yaml");
        let recipe = fs::read_to_string(&recipe_path)
            .unwrap()
            .replace(" destination:", " destination-Key:")
            .replace("label: ROM destination", "label: ROM Key destination");
        fs::write(&recipe_path, recipe).unwrap();
        let mut saved = crate::user_configuration::parse_user_configuration(
            &fs::read_to_string(&saved_path).unwrap(),
        )
        .unwrap();
        crate::user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &saved_path,
            root.path(),
        )
        .unwrap();
        let saved_bytes = crate::user_configuration::emit_user_configuration_yaml(&saved)
            .unwrap()
            .into_bytes();
        fs::write(&saved_path, &saved_bytes).unwrap();
        let catalog = CatalogSnapshot::legacy_local(root.path()).unwrap();
        let captured = capture_saved_setup_catalog(catalog.root()).unwrap();
        let admitted =
            crate::runtime_configuration::ConfirmedSavedCatalog::from_captured(captured.clone())
                .unwrap();
        let inventory = admitted.inventory().clone();
        let mut current_facts = facts();
        current_facts.serial = Some("Key".to_string());
        let initial = session_observation_from_capture(current_facts.clone(), &captured);
        let options = SetupCliOptions {
            catalog_root: root.path().to_path_buf(),
            configuration_root: Some(temp.path().join("user-configurations")),
            saved_reference: "saved.alpha".to_string(),
            adb_path: None,
            serial: "Key".to_string(),
        };

        let mut no_storage_choice = io::Cursor::new(b"profile.alpha plan.alpha\n".to_vec());
        let mut prompt = Vec::new();
        let mut observe_current = || {
            Ok(session_observation_from_capture(
                current_facts.clone(),
                &captured,
            ))
        };
        let mut observe_storage = || Ok(vec![available_internal_volume('a', 'b')]);
        let no_choice = describe_saved_setup_from_admitted_session(
            options.clone(),
            &catalog,
            &admitted,
            SetupSession::from_observation(inventory.clone(), initial.clone()).unwrap(),
            &mut no_storage_choice,
            &mut prompt,
            &mut SetupObservationCallbacks {
                session: &mut observe_current,
                storage: &mut observe_storage,
            },
        );
        let (no_choice_code, _, no_choice_details) = no_choice.unwrap_err();
        assert_eq!(no_choice_code, "setup_storage_reselection_required");
        assert_eq!(no_choice_details["inputKey"], "[omitted]");
        assert_eq!(
            no_choice_details["choices"],
            json!(["Internal shared storage"])
        );
        assert!(String::from_utf8(prompt)
            .unwrap()
            .contains("ROM Key destination"));
        assert_eq!(fs::read(&saved_path).unwrap(), saved_bytes);

        let mut selected = io::Cursor::new(b"profile.alpha plan.alpha\n1\nEmuChef\n".to_vec());
        let mut prompt = Vec::new();
        let mut observed = 0;
        let mut observe_current = || {
            Ok(session_observation_from_capture(
                current_facts.clone(),
                &captured,
            ))
        };
        let mut observe_storage = || {
            observed += 1;
            Ok(vec![available_internal_volume('a', 'b')])
        };
        let ready = describe_saved_setup_from_admitted_session(
            options.clone(),
            &catalog,
            &admitted,
            SetupSession::from_observation(inventory.clone(), initial.clone()).unwrap(),
            &mut selected,
            &mut prompt,
            &mut SetupObservationCallbacks {
                session: &mut observe_current,
                storage: &mut observe_storage,
            },
        )
        .unwrap();
        assert_eq!(ready["status"], "ready");
        assert_eq!(ready["setupLocations"][0]["volumeKind"], "internalShared");
        assert_eq!(ready["setupLocations"][0]["folder"], "EmuChef");
        let selected_reference = ready["setupLocations"][0]["reference"].as_str().unwrap();
        assert!(ready["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|input| { input["key"] == "[omitted]" && input["value"] == selected_reference }));
        assert_eq!(
            observed, 4,
            "storage must be checked after choice and before publishing"
        );
        assert!(!ready.to_string().contains("/storage/emulated/0"));
        assert_eq!(fs::read(&saved_path).unwrap(), saved_bytes);

        let mut unavailable_storage_choice =
            io::Cursor::new(b"profile.alpha plan.alpha\n1\nEmuChef\n".to_vec());
        let mut prompt = Vec::new();
        let storage_calls = std::cell::Cell::new(0);
        let mut observe_current = || {
            Ok(session_observation_from_capture(
                current_facts.clone(),
                &captured,
            ))
        };
        let mut observe_storage = || {
            let call = storage_calls.get() + 1;
            storage_calls.set(call);
            if call == 1 {
                Ok(vec![available_internal_volume('a', 'b')])
            } else {
                Err(SessionError::StorageEvidenceUnavailable)
            }
        };
        let unavailable_storage_result = describe_saved_setup_from_admitted_session(
            options.clone(),
            &catalog,
            &admitted,
            SetupSession::from_observation(inventory.clone(), initial.clone()).unwrap(),
            &mut unavailable_storage_choice,
            &mut prompt,
            &mut SetupObservationCallbacks {
                session: &mut observe_current,
                storage: &mut observe_storage,
            },
        );
        assert_eq!(
            unavailable_storage_result.unwrap_err().0,
            "setup_storage_reselection_required"
        );
        assert_eq!(storage_calls.get(), 2);
        assert_eq!(fs::read(&saved_path).unwrap(), saved_bytes);

        let mut changed = io::Cursor::new(b"profile.alpha plan.alpha\n1\nEmuChef\n".to_vec());
        let mut prompt = Vec::new();
        let mut observations = 0;
        let mut observe_current = || {
            Ok(session_observation_from_capture(
                current_facts.clone(),
                &captured,
            ))
        };
        let mut observe_storage = || {
            observations += 1;
            Ok(vec![if observations < 3 {
                available_internal_volume('a', 'b')
            } else {
                available_internal_volume('c', 'd')
            }])
        };
        let changed_result = describe_saved_setup_from_admitted_session(
            options.clone(),
            &catalog,
            &admitted,
            SetupSession::from_observation(inventory.clone(), initial.clone()).unwrap(),
            &mut changed,
            &mut prompt,
            &mut SetupObservationCallbacks {
                session: &mut observe_current,
                storage: &mut observe_storage,
            },
        );
        let (changed_code, _, changed_details) = changed_result.unwrap_err();
        assert_eq!(changed_code, "setup_storage_reselection_required");
        assert_eq!(changed_details["inputKeys"], json!(["[omitted]"]));
        assert_eq!(observations, 3);
        assert_eq!(fs::read(&saved_path).unwrap(), saved_bytes);

        let mut changed_during_choice =
            io::Cursor::new(b"profile.alpha plan.alpha\n1\nEmuChef\n".to_vec());
        let mut prompt = Vec::new();
        let mut observations = 0;
        let mut observe_current = || {
            Ok(session_observation_from_capture(
                current_facts.clone(),
                &captured,
            ))
        };
        let mut observe_storage = || {
            observations += 1;
            Ok(vec![if observations == 1 {
                available_internal_volume('a', 'b')
            } else {
                available_internal_volume('c', 'd')
            }])
        };
        let changed_during_choice_result = describe_saved_setup_from_admitted_session(
            options.clone(),
            &catalog,
            &admitted,
            SetupSession::from_observation(inventory.clone(), initial.clone()).unwrap(),
            &mut changed_during_choice,
            &mut prompt,
            &mut SetupObservationCallbacks {
                session: &mut observe_current,
                storage: &mut observe_storage,
            },
        );
        assert_eq!(
            changed_during_choice_result.unwrap_err().0,
            "setup_storage_reselection_required"
        );
        assert_eq!(observations, 2);
        assert_eq!(fs::read(&saved_path).unwrap(), saved_bytes);

        let mut changed_during_final_volume_probe =
            io::Cursor::new(b"profile.alpha plan.alpha\n1\nEmuChef\n".to_vec());
        let mut prompt = Vec::new();
        let storage_calls = std::cell::Cell::new(0);
        let mut observe_current = || {
            let mut latest_facts = current_facts.clone();
            if storage_calls.get() >= 3 {
                latest_facts.model = Some("Changed during storage probe".to_string());
            }
            Ok(session_observation_from_capture(latest_facts, &captured))
        };
        let mut observe_storage = || {
            storage_calls.set(storage_calls.get() + 1);
            Ok(vec![available_internal_volume('a', 'b')])
        };
        let changed_during_final_probe_result = describe_saved_setup_from_admitted_session(
            options,
            &catalog,
            &admitted,
            SetupSession::from_observation(inventory, initial).unwrap(),
            &mut changed_during_final_volume_probe,
            &mut prompt,
            &mut SetupObservationCallbacks {
                session: &mut observe_current,
                storage: &mut observe_storage,
            },
        );
        assert_eq!(
            changed_during_final_probe_result.unwrap_err().0,
            "setup_session_changed"
        );
        assert_eq!(storage_calls.get(), 3);
        assert_eq!(fs::read(&saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn joined_cli_rejects_external_template_change_during_storage_prompt() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, _) = write_saved_v3_setup(&temp, root.path(), true);
        let template_path = temp.path().join("synthetic-base.cfg");
        fs::write(&template_path, "mode={{emuchef:mode}}\n").unwrap();
        let recipe_path = root.path().join("recipes/shared.yaml");
        let mut recipe: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&recipe_path).unwrap()).unwrap();
        recipe["inputs"]["template_file"] = serde_yaml::from_str(
            "type: file\nrole: generic\nlabel: Template file\nrequired: true\nmultiple: false\ndefault: null\n",
        )
        .unwrap();
        recipe["inputs"]["mode"] = serde_yaml::from_str(
            "type: boolean\nrole: generic\nlabel: Mode\nrequired: false\ndefault: true\n",
        )
        .unwrap();
        recipe["config"] = serde_yaml::from_str(
            "app_ref: test.app\nconfiguration: main\ntarget: config\nbase: {input: template_file, variables: {mode: boolean}}\nvariables: {mode: mode}\nproperties: {}\nunmanaged_literals: []\n",
        )
        .unwrap();
        fs::write(&recipe_path, serde_yaml::to_string(&recipe).unwrap()).unwrap();
        fs::write(
            root.path().join("apps/test.app.yaml"),
            "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\ncategory: emulator\npackage_id: com.example.test\ntargets: {config: {kind: file, location: app_data, path: files/test.cfg}}\nconfigurations:\n  main:\n    format: key_value/v1\n    target: config\n    templates: {}\n    managed_properties:\n      mode: {path: [mode], type: boolean, default: true}\n",
        )
        .unwrap();
        let mut saved = crate::user_configuration::parse_user_configuration(
            &fs::read_to_string(&saved_path).unwrap(),
        )
        .unwrap();
        saved.bindings.insert(
            "shared.recipe/template_file".into(),
            json!(template_path.to_string_lossy()),
        );
        saved
            .bindings
            .insert("shared.recipe/mode".into(), json!(false));
        crate::user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &saved_path,
            root.path(),
        )
        .unwrap();
        let saved_bytes = crate::user_configuration::emit_user_configuration_yaml(&saved)
            .unwrap()
            .into_bytes();
        fs::write(&saved_path, &saved_bytes).unwrap();
        let catalog = CatalogSnapshot::legacy_local(root.path()).unwrap();
        let captured = capture_saved_setup_catalog(catalog.root()).unwrap();
        let admitted =
            crate::runtime_configuration::ConfirmedSavedCatalog::from_captured(captured.clone())
                .unwrap();
        let inventory = admitted.inventory().clone();
        let mut current_facts = facts();
        current_facts.model = Some("AlphaDevice".into());
        let initial = session_observation_from_capture(current_facts.clone(), &captured);
        let options = SetupCliOptions {
            catalog_root: root.path().to_path_buf(),
            configuration_root: Some(temp.path().join("user-configurations")),
            saved_reference: "saved.alpha".into(),
            adb_path: None,
            serial: "device-1".into(),
        };
        let mut input = io::Cursor::new(b"profile.alpha plan.alpha\n1\nEmuChef\n".to_vec());
        let mut prompt = Vec::new();
        let changed = std::cell::Cell::new(false);
        let mut observe_current = || {
            Ok(session_observation_from_capture(
                current_facts.clone(),
                &captured,
            ))
        };
        let mut observe_storage = || {
            if !changed.replace(true) {
                fs::write(&template_path, "mode=true\n").unwrap();
            }
            Ok(vec![available_internal_volume('a', 'b')])
        };
        let result = describe_saved_setup_from_admitted_session(
            options,
            &catalog,
            &admitted,
            SetupSession::from_observation(inventory, initial).unwrap(),
            &mut input,
            &mut prompt,
            &mut SetupObservationCallbacks {
                session: &mut observe_current,
                storage: &mut observe_storage,
            },
        );
        assert!(changed.get());
        assert_eq!(result.unwrap_err().0, "saved_configuration_repair_required");
        assert_eq!(fs::read(&template_path).unwrap(), b"mode=true\n");
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn joined_cli_revalidates_external_template_on_final_no_storage_observation() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, _) = write_saved_v3_setup(&temp, root.path(), false);
        let template_path = temp.path().join("synthetic-base.cfg");
        fs::write(&template_path, "mode={{emuchef:mode}}\n").unwrap();
        let recipe_path = root.path().join("recipes/shared.yaml");
        let mut recipe: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&recipe_path).unwrap()).unwrap();
        recipe["inputs"]["template_file"] = serde_yaml::from_str(
            "type: file\nrole: generic\nlabel: Template file\nrequired: true\nmultiple: false\ndefault: null\n",
        )
        .unwrap();
        recipe["inputs"]["mode"] = serde_yaml::from_str(
            "type: boolean\nrole: generic\nlabel: Mode\nrequired: false\ndefault: true\n",
        )
        .unwrap();
        recipe["config"] = serde_yaml::from_str(
            "app_ref: test.app\nconfiguration: main\ntarget: config\nbase: {input: template_file, variables: {mode: boolean}}\nvariables: {mode: mode}\nproperties: {}\nunmanaged_literals: []\n",
        )
        .unwrap();
        fs::write(&recipe_path, serde_yaml::to_string(&recipe).unwrap()).unwrap();
        fs::write(
            root.path().join("apps/test.app.yaml"),
            "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\ncategory: emulator\npackage_id: com.example.test\ntargets: {config: {kind: file, location: app_data, path: files/test.cfg}}\nconfigurations:\n  main:\n    format: key_value/v1\n    target: config\n    templates: {}\n    managed_properties:\n      mode: {path: [mode], type: boolean, default: true}\n",
        )
        .unwrap();
        let mut saved = crate::user_configuration::parse_user_configuration(
            &fs::read_to_string(&saved_path).unwrap(),
        )
        .unwrap();
        saved.bindings.insert(
            "shared.recipe/template_file".into(),
            json!(template_path.to_string_lossy()),
        );
        saved
            .bindings
            .insert("shared.recipe/mode".into(), json!(false));
        crate::user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &saved_path,
            root.path(),
        )
        .unwrap();
        let saved_bytes = crate::user_configuration::emit_user_configuration_yaml(&saved)
            .unwrap()
            .into_bytes();
        fs::write(&saved_path, &saved_bytes).unwrap();
        let catalog = CatalogSnapshot::legacy_local(root.path()).unwrap();
        let captured = capture_saved_setup_catalog(catalog.root()).unwrap();
        let admitted =
            crate::runtime_configuration::ConfirmedSavedCatalog::from_captured(captured.clone())
                .unwrap();
        let inventory = admitted.inventory().clone();
        let mut current_facts = facts();
        current_facts.model = Some("AlphaDevice".into());
        let initial = session_observation_from_capture(current_facts.clone(), &captured);
        let options = SetupCliOptions {
            catalog_root: root.path().to_path_buf(),
            configuration_root: Some(temp.path().join("user-configurations")),
            saved_reference: "saved.alpha".into(),
            adb_path: None,
            serial: "device-1".into(),
        };
        let mut input = io::Cursor::new(b"profile.alpha plan.alpha\n".to_vec());
        let mut prompt = Vec::new();
        let session_observations = std::cell::Cell::new(0usize);
        let mut observe_current = || {
            let next = session_observations.get() + 1;
            session_observations.set(next);
            if next == 3 {
                fs::write(&template_path, "mode=true\n").unwrap();
            }
            Ok(session_observation_from_capture(
                current_facts.clone(),
                &captured,
            ))
        };
        let mut observe_storage = || -> Result<Vec<DeviceVolume>, SessionError> {
            panic!("no-storage fixture must not observe storage")
        };
        let result = describe_saved_setup_from_admitted_session(
            options,
            &catalog,
            &admitted,
            SetupSession::from_observation(inventory, initial).unwrap(),
            &mut input,
            &mut prompt,
            &mut SetupObservationCallbacks {
                session: &mut observe_current,
                storage: &mut observe_storage,
            },
        );
        assert_eq!(session_observations.get(), 3);
        assert_eq!(result.unwrap_err().0, "saved_configuration_repair_required");
        assert_eq!(fs::read(&template_path).unwrap(), b"mode=true\n");
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn joined_cli_storage_error_sanitizes_dynamic_details_and_keeps_prompt_raw() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, _) = write_saved_v3_setup(&temp, root.path(), true);
        let recipe_path = root.path().join("recipes/shared.yaml");
        let recipe = fs::read_to_string(&recipe_path)
            .unwrap()
            .replace(" destination:", " destination-choices:")
            .replace("label: ROM destination", "label: ROM choices destination");
        fs::write(&recipe_path, recipe).unwrap();
        let mut saved = crate::user_configuration::parse_user_configuration(
            &fs::read_to_string(&saved_path).unwrap(),
        )
        .unwrap();
        crate::user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &saved_path,
            root.path(),
        )
        .unwrap();
        fs::write(
            &saved_path,
            crate::user_configuration::emit_user_configuration_yaml(&saved).unwrap(),
        )
        .unwrap();

        let catalog = CatalogSnapshot::legacy_local(root.path()).unwrap();
        let captured = capture_saved_setup_catalog(catalog.root()).unwrap();
        let admitted =
            crate::runtime_configuration::ConfirmedSavedCatalog::from_captured(captured.clone())
                .unwrap();
        let mut current_facts = facts();
        current_facts.serial = Some("choices".to_string());
        current_facts.model = Some("AlphaDevice".to_string());
        let initial = session_observation_from_capture(current_facts.clone(), &captured);
        let session =
            SetupSession::from_observation(admitted.inventory().clone(), initial).unwrap();
        let options = SetupCliOptions {
            catalog_root: root.path().to_path_buf(),
            configuration_root: Some(temp.path().join("user-configurations")),
            saved_reference: "saved.alpha".to_string(),
            adb_path: None,
            serial: "choices".to_string(),
        };
        let mut input = io::Cursor::new(b"profile.alpha plan.alpha\n".to_vec());
        let mut prompt = Vec::new();
        let mut observe_current = || {
            Ok(session_observation_from_capture(
                current_facts.clone(),
                &captured,
            ))
        };
        let volumes = vec![
            available_internal_volume('a', 'b'),
            available_removable_volume('c', 'd', "/storage/0000-0000/choices"),
        ];
        let mut observe_storage = || Ok(volumes.clone());

        let (code, _, details) = describe_saved_setup_from_admitted_session(
            options,
            &catalog,
            &admitted,
            session,
            &mut input,
            &mut prompt,
            &mut SetupObservationCallbacks {
                session: &mut observe_current,
                storage: &mut observe_storage,
            },
        )
        .unwrap_err();

        assert_eq!(code, "setup_storage_reselection_required");
        assert_eq!(details["inputKey"], "[omitted]");
        assert!(details["choices"].is_array());
        assert_eq!(details["choices"][0], "Internal shared storage");
        assert_eq!(details["choices"][1], "Removable SD storage 1");
        assert!(!details
            .to_string()
            .contains("shared.recipe/destination-choices"));
        let prompt_text = String::from_utf8(prompt).unwrap();
        assert!(prompt_text.contains("ROM choices destination"));
        assert!(prompt_text.contains("choices"));
    }

    #[test]
    fn joined_cli_description_accepts_setup_location_reference_for_managed_path() {
        let temp = tempfile::tempdir().unwrap();
        let root = root();
        let (saved_path, _, template_path) = write_saved_v3_setup_with_template(&temp, root.path());
        fs::write(&template_path, "install_path={{emuchef:destination}}\n").unwrap();
        fs::write(
            root.path().join("apps/test.app.yaml"),
            "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\ncategory: emulator\npackage_id: com.example.test\ntargets:\n  config:\n    kind: file\n    location: external_app_data\n    path: files/test.cfg\nconfigurations:\n  main:\n    format: key_value/v1\n    target: config\n    templates:\n      default:\n        path: test.app/default.cfg\n        variables: {destination: device_path}\n    managed_properties:\n      install_path:\n        path: [install_path]\n        type: string\n        default: /storage/emulated/0/Savegames\n        validators: {min_length: 20}\n",
        )
        .unwrap();
        let recipe_path = root.path().join("recipes/shared.yaml");
        let mut recipe: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&recipe_path).unwrap()).unwrap();
        recipe["config"]["variables"] = serde_yaml::from_str("destination: destination\n").unwrap();
        fs::write(&recipe_path, serde_yaml::to_string(&recipe).unwrap()).unwrap();
        let mut saved = crate::user_configuration::parse_user_configuration(
            &fs::read_to_string(&saved_path).unwrap(),
        )
        .unwrap();
        saved
            .bindings
            .insert("shared.recipe/destination".into(), json!("old-location"));
        crate::user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &saved_path,
            root.path(),
        )
        .unwrap();
        let saved_bytes = crate::user_configuration::emit_user_configuration_yaml(&saved)
            .unwrap()
            .into_bytes();
        fs::write(&saved_path, &saved_bytes).unwrap();

        let catalog = CatalogSnapshot::legacy_local(root.path()).unwrap();
        let captured = capture_saved_setup_catalog(catalog.root()).unwrap();
        let admitted =
            crate::runtime_configuration::ConfirmedSavedCatalog::from_captured(captured.clone())
                .unwrap();
        let current_facts = facts();
        let initial = session_observation_from_capture(current_facts.clone(), &captured);
        let options = SetupCliOptions {
            catalog_root: root.path().to_path_buf(),
            configuration_root: Some(temp.path().join("user-configurations")),
            saved_reference: "saved.alpha".into(),
            adb_path: None,
            serial: "device-1".into(),
        };
        let mut input = io::Cursor::new(b"1\nSavegames\n".to_vec());
        let mut prompt = Vec::new();
        let mut observe_current = || {
            Ok(session_observation_from_capture(
                current_facts.clone(),
                &captured,
            ))
        };
        let mut observe_storage = || Ok(vec![available_internal_volume('a', 'b')]);
        let description = describe_saved_setup_from_admitted_session(
            options,
            &catalog,
            &admitted,
            SetupSession::from_observation(admitted.inventory().clone(), initial).unwrap(),
            &mut input,
            &mut prompt,
            &mut SetupObservationCallbacks {
                session: &mut observe_current,
                storage: &mut observe_storage,
            },
        )
        .unwrap_or_else(|error| {
            panic!(
                "joined setup fixture failed: {error:?}; prompt={}",
                String::from_utf8_lossy(&prompt)
            )
        });
        assert_eq!(description["status"], "ready");
        assert_eq!(description["setupLocations"][0]["folder"], "Savegames");
        let reference = description["setupLocations"][0]["reference"]
            .as_str()
            .unwrap();
        assert!(description["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|input| {
                input["key"] == "shared.recipe/destination"
                    && input["value"] == reference
                    && input["valueSource"] == "explicit"
            }));
        assert!(description["managedPropertyRecommendations"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["propertyId"] != "install_path"));
        assert_eq!(fs::read(saved_path).unwrap(), saved_bytes);
    }

    #[test]
    fn configuration_apply_capability_requires_profile_support_and_live_route() {
        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(0, "uid=0(root) gid=0(root) context=u:r:su:s0\n", "");
        let probe = probe_root_with_route(&mut executor, "fake-adb", "selected-device");
        assert_eq!(probe.outcome, RootProbeOutcome::Granted);
        assert_eq!(probe.route, Some(crate::planner::RootShellRoute::SuCommand));

        let profile = crate::planner::RuntimeCapabilities {
            adb_available: true,
            apk_install: true,
            shared_storage_write: true,
            app_launch: true,
            shell_command: true,
            package_remove_for_user: false,
            root_shell: true,
            app_data_write: true,
            root_shell_route: None,
        };
        let availability =
            configuration_apply_runtime_capability_availability(&profile, &probe).unwrap();
        assert!(availability.root_shell);
        assert!(availability.app_data_write);
        assert_eq!(availability.root_shell_route, probe.route);

        let profile_without_app_data_write = crate::planner::RuntimeCapabilities {
            app_data_write: false,
            ..profile.clone()
        };
        assert_eq!(
            configuration_apply_runtime_capability_availability(
                &profile_without_app_data_write,
                &probe,
            ),
            Err("configuration_write_route_unavailable")
        );

        for probe in [
            RootProbeEvidence {
                outcome: RootProbeOutcome::Denied,
                route: None,
            },
            RootProbeEvidence {
                outcome: RootProbeOutcome::Unavailable,
                route: None,
            },
            RootProbeEvidence {
                outcome: RootProbeOutcome::CheckFailed {
                    reason: crate::executor::adb::RootProbeFailureReason::Transport,
                    message: "The device connection failed during root access check.",
                },
                route: None,
            },
        ] {
            assert_eq!(
                configuration_apply_runtime_capability_availability(&profile, &probe),
                Err("configuration_write_route_unavailable")
            );
        }
    }

    #[test]
    fn configuration_apply_rejects_a_changed_root_route_after_review() {
        let profile = crate::planner::RuntimeCapabilities {
            adb_available: true,
            apk_install: true,
            shared_storage_write: true,
            app_launch: true,
            shell_command: true,
            package_remove_for_user: false,
            root_shell: true,
            app_data_write: true,
            root_shell_route: None,
        };
        let reviewed = RootProbeEvidence {
            outcome: RootProbeOutcome::Granted,
            route: Some(crate::planner::RootShellRoute::SuCommand),
        };
        let expected =
            configuration_apply_runtime_capability_availability(&profile, &reviewed).unwrap();

        let mut executor = FakeAdbCommandExecutor::default();
        executor.push_completed(1, "", "su: invalid uid/gid '-c'\n");
        executor.push_completed(0, "uid=0(root) gid=0(root) context=u:r:su:s0\n", "");
        let current = probe_root_with_route(&mut executor, "fake-adb", "selected-device");
        assert_eq!(current.route, Some(crate::planner::RootShellRoute::SuZero));
        assert_eq!(
            revalidate_configuration_apply_root_route(&profile, &expected, &current),
            Err("configuration_write_route_changed")
        );
    }
}
