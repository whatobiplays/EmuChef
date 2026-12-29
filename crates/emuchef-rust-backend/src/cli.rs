use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value as JsonValue;
use serde_yaml::Value as YamlValue;

use crate::artifact_resolver::file_url_to_path;
use crate::catalog_source::CatalogIdentity;
use crate::device_probe::{CommandRunner, ProcessCommandRunner};
use crate::executor::{
    adb::RealAdbDevice, ExecutionProgressEvent, ExecutionRunResult, ExecutorAdapters,
    ExecutorDevice, ExecutorRunner, ProgressPhase, ProgressStatus, StepRunStatus,
};
use crate::model::OrderedMap;
use crate::planner::{
    DeviceContext, ExecutionAppSnapshot, ExecutionArtifact, ExecutionArtifactSource,
    ExecutionInputValue, ExecutionParamValue, ExecutionPlan, ExecutionPlanSource,
    ExecutionRecipeSnapshot, ExecutionStep, ExecutionStepCondition, ExecutionStepConstraints,
    PlanningResult, PlanningStatus, RuntimeCapabilities, RuntimeValue as PlanRuntimeValue,
    TargetDeviceBinding,
};
use crate::planner_runtime::{plan_with_adb_runner, ExplicitDeviceContext, PlanningRequest};
use crate::{validation, yaml, ProcessOutput};

const CLI_COMMANDS: &[&str] = &[
    "plan",
    "recommendations",
    "validate",
    "apply",
    "engine",
    "-h",
    "--help",
];

#[cfg(test)]
#[path = "cli_rom_tests.rs"]
mod rom_cli_tests;

pub(crate) fn is_cli_command(arg: &str) -> bool {
    CLI_COMMANDS.contains(&arg)
}

pub(crate) fn run(args: &[String]) -> ProcessOutput {
    match args.first().map(String::as_str) {
        Some("plan") => run_plan(&args[1..]),
        Some("recommendations") => run_recommendations(&args[1..]),
        Some("validate") => run_validate(&args[1..]),
        Some("apply") => run_apply(&args[1..]),
        Some("engine") => crate::engine::Engine::run_rom_cli(&args[1..]),
        Some("-h" | "--help") => ProcessOutput {
            exit_code: 0,
            stdout: format!("{}\n", cli_usage()),
            stderr: String::new(),
        },
        _ => ProcessOutput {
            exit_code: 2,
            stdout: String::new(),
            stderr: format!("{}\n", cli_usage()),
        },
    }
}

#[derive(Debug, Default)]
struct RecommendationCliConfig {
    authored_root: String,
    profile: Option<String>,
    device_plan: Option<String>,
    manufacturer: Option<String>,
    brand: Option<String>,
    model: Option<String>,
    android_version: Option<String>,
    android_api_level: Option<String>,
    overrides: Vec<String>,
    restores: Vec<String>,
}

fn run_recommendations(args: &[String]) -> ProcessOutput {
    let config = match parse_recommendation_args(args) {
        Ok(config) => config,
        Err(output) => return output,
    };
    match project_recommendations(&config) {
        Ok(value) => ProcessOutput {
            exit_code: 0,
            stdout: format!(
                "{}\n",
                serde_json::to_string_pretty(&value).expect("JSON value serializes")
            ),
            stderr: String::new(),
        },
        Err(code) => ProcessOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("Error: {code}\n"),
        },
    }
}

fn parse_recommendation_args(args: &[String]) -> Result<RecommendationCliConfig, ProcessOutput> {
    let usage = recommendation_usage();
    let mut config = RecommendationCliConfig {
        authored_root: "authored".to_string(),
        ..Default::default()
    };
    let mut index = 0;
    while index < args.len() {
        let option = args[index].as_str();
        if matches!(
            option,
            "--authored-root"
                | "--profile"
                | "--device-plan"
                | "--manufacturer"
                | "--brand"
                | "--model"
                | "--android-version"
                | "--android-api-level"
                | "--override"
                | "--restore"
        ) {
            index += 1;
            let Some(value) = args.get(index) else {
                return Err(usage_error(
                    usage,
                    &format!(
                        "emuchef recommendations: error: argument {option}: expected one argument"
                    ),
                ));
            };
            match option {
                "--authored-root" => config.authored_root = value.clone(),
                "--profile" => config.profile = Some(value.clone()),
                "--device-plan" => config.device_plan = Some(value.clone()),
                "--manufacturer" => config.manufacturer = Some(value.clone()),
                "--brand" => config.brand = Some(value.clone()),
                "--model" => config.model = Some(value.clone()),
                "--android-version" => config.android_version = Some(value.clone()),
                "--android-api-level" => config.android_api_level = Some(value.clone()),
                "--override" => config.overrides.push(value.clone()),
                "--restore" => config.restores.push(value.clone()),
                _ => unreachable!(),
            }
        } else if matches!(option, "-h" | "--help") {
            return Err(ProcessOutput {
                exit_code: 0,
                stdout: format!("{usage}\n"),
                stderr: String::new(),
            });
        } else {
            return Err(usage_error(
                usage,
                &format!("emuchef recommendations: error: unrecognized arguments: {option}"),
            ));
        }
        index += 1;
    }
    if config.profile.is_none() || config.device_plan.is_none() || config.model.is_none() {
        return Err(usage_error(
            usage,
            "emuchef recommendations: error: --profile, --device-plan, and --model are required",
        ));
    }
    Ok(config)
}

fn project_recommendations(config: &RecommendationCliConfig) -> Result<JsonValue, &'static str> {
    let root = PathBuf::from(&config.authored_root);
    let snapshot = crate::catalog_source::CatalogSnapshot::legacy_local(&root)
        .map_err(|_| "recommendation_catalog_invalid")?;
    let facts = crate::device_probe::DetectedDeviceFacts {
        manufacturer: config.manufacturer.clone(),
        brand: config.brand.clone(),
        model: config.model.clone(),
        android_version: config
            .android_version
            .as_deref()
            .and_then(|value| value.parse().ok()),
        android_api_level: config
            .android_api_level
            .as_deref()
            .and_then(|value| value.parse().ok()),
        ..Default::default()
    };
    if (config.android_version.is_some() && facts.android_version.is_none())
        || (config.android_api_level.is_some() && facts.android_api_level.is_none())
        || facts
            .android_api_level
            .is_some_and(|api_level| api_level <= 0)
    {
        return Err("recommendation_facts_invalid");
    }
    let matched = crate::device_profile_resolution::match_device(&snapshot, &facts)
        .map_err(|_| "recommendation_profile_matching_failed")?;
    let profiles = matched
        .get("profiles")
        .and_then(JsonValue::as_array)
        .ok_or("recommendation_profile_matching_failed")?;
    let selected = profiles
        .iter()
        .find(|profile| profile["profileId"] == config.profile.as_deref().unwrap_or_default())
        .ok_or("recommendation_profile_not_found")?;
    if selected["eligibility"] != "eligible" {
        return Err("recommendation_profile_ineligible");
    }
    if selected["generic"] == true && selected["requiresExplicitChoice"] != true {
        return Err("recommendation_profile_choice_required");
    }
    let plan_id = config.device_plan.as_deref().unwrap_or_default();
    if !selected["plans"]
        .as_array()
        .is_some_and(|plans| plans.iter().any(|plan| plan["planId"] == plan_id))
    {
        return Err("recommendation_plan_profile_mismatch");
    }
    let recipes = crate::planner::load_top_level_recipes(snapshot.root())
        .map_err(|_| "recommendation_recipe_catalog_invalid")?;
    let parts =
        crate::planner_device_plan::load_planner_input_parts(snapshot.root(), plan_id, &recipes)
            .map_err(|_| "recommendation_plan_invalid")?;
    if parts.device_profile_ref != config.profile.as_deref().unwrap_or_default() {
        return Err("recommendation_plan_profile_mismatch");
    }
    let recommendations =
        crate::planner_device_plan::load_plan_recommendations(snapshot.root(), plan_id)
            .map_err(|_| "recommendation_plan_invalid")?;
    let app_catalog = crate::catalog::load_app_definition_catalog(snapshot.root());
    if !app_catalog.diagnostics.is_empty() {
        return Err("recommendation_app_catalog_invalid");
    }
    let apps = app_catalog
        .entries
        .into_iter()
        .map(|(_, app)| app)
        .collect::<Vec<_>>();
    if recommendations
        .iter()
        .any(|entry| !parts.recipe_refs.contains(&entry.recipe_ref))
    {
        return Err("recommendation_recipe_not_in_plan");
    }
    crate::recommendation_resolver::validate_plan_recommendations(
        &recommendations,
        &recipes,
        &apps,
    )
    .map_err(|_| "recommendation_authored_data_invalid")?;
    let mut device_context = parts.device_context.clone();
    if let Some(manufacturer) = &facts.manufacturer {
        device_context.manufacturer = manufacturer.clone();
    }
    if let Some(model) = &facts.model {
        device_context.model = model.clone();
    }
    if let Some(android_version) = facts.android_version {
        device_context.android_version = android_version;
    }
    if let Some(android_api_level) = facts.android_api_level {
        device_context.android_api_level = Some(android_api_level);
    }
    let planner_input = crate::planner::PlannerInput {
        recipes: recipes.clone(),
        selected_recipe_refs: parts.selected_recipe_refs.clone(),
        explicit_input_bindings: OrderedMap::new(),
        user_configuration_bindings: OrderedMap::new(),
        device_plan_input_bindings: parts.device_plan_input_bindings.clone(),
        plan_id: format!("recommendations:{plan_id}"),
        device_plan_ref: parts.device_plan_ref.clone(),
        device_profile_ref: parts.device_profile_ref.clone(),
        device_context,
        runtime_capabilities: parts.runtime_capabilities.clone(),
        config_write_destination: None,
        catalog_identity: None,
        target_device: None,
        device_plan_presentation: Some(crate::planner::ExecutionDevicePlanSnapshot {
            id: parts.device_plan_ref.clone(),
            name: parts.device_plan_name.clone(),
            description: parts.device_plan_description.clone(),
        }),
    };
    let compatibility =
        crate::planner::plan_execution_for_recipe_availability(planner_input, &apps);
    let recipe_order = compatibility
        .execution_plan
        .ok_or("recommendation_plan_incompatible")?
        .source
        .expanded_recipe_refs;
    let context = crate::recommendation_resolver::RecommendationContext {
        profile_id: &parts.device_profile_ref,
        plan_id,
        model: config.model.as_deref().unwrap_or_default(),
        brand: config.brand.as_deref().unwrap_or_default(),
    };
    let mut explicit = BTreeMap::new();
    let mut requested_destinations = std::collections::BTreeSet::new();
    for raw in &config.overrides {
        let (source, raw_value) = raw
            .split_once('=')
            .ok_or("recommendation_override_invalid")?;
        let (recipe_id, property_id) = source
            .split_once('/')
            .ok_or("recommendation_override_invalid")?;
        if recipe_id.is_empty() || property_id.is_empty() {
            return Err("recommendation_override_invalid");
        }
        let entry = recommendations
            .iter()
            .find(|entry| entry.recipe_ref == recipe_id && entry.property_id == property_id)
            .ok_or("recommendation_override_unknown")?;
        let identity =
            crate::recommendation_resolver::managed_property_identity(entry, &recipes, &apps)
                .map_err(|_| "recommendation_override_invalid")?;
        if !recipe_order.contains(&entry.recipe_ref) {
            return Err("recommendation_override_inactive");
        }
        requested_destinations.insert(identity.clone());
        let value = serde_json::from_str(raw_value)
            .unwrap_or_else(|_| JsonValue::String(raw_value.to_string()));
        if explicit.insert(identity, value).is_some() {
            return Err("recommendation_override_duplicate");
        }
    }
    for raw in &config.restores {
        let (recipe_id, property_id) = raw
            .split_once('/')
            .ok_or("recommendation_restore_invalid")?;
        let entry = recommendations
            .iter()
            .find(|entry| entry.recipe_ref == recipe_id && entry.property_id == property_id)
            .ok_or("recommendation_restore_unknown")?;
        let identity =
            crate::recommendation_resolver::managed_property_identity(entry, &recipes, &apps)
                .map_err(|_| "recommendation_restore_invalid")?;
        if !recipe_order.contains(&entry.recipe_ref) {
            return Err("recommendation_restore_inactive");
        }
        requested_destinations.insert(identity.clone());
        crate::recommendation_resolver::restore_recommendation(&identity, &mut explicit);
    }
    let resolved = crate::recommendation_resolver::resolve_recommendations(
        context,
        &recommendations,
        &recipes,
        &recipe_order,
        &apps,
        &explicit,
    )
    .map_err(|error| match error {
        crate::recommendation_resolver::RecommendationError::AmbiguousMatch => {
            "recommendation_match_ambiguous"
        }
        crate::recommendation_resolver::RecommendationError::InvalidValue => {
            "recommendation_value_invalid"
        }
        _ => "recommendation_authored_data_invalid",
    })?;
    if requested_destinations
        .iter()
        .any(|destination| !resolved.contains_key(destination))
    {
        return Err("recommendation_destination_unresolved");
    }
    let values = resolved.into_iter().map(|(identity, value)| serde_json::json!({
        "destination": {"appId": identity.app_id, "targetId": identity.target_id, "path": identity.path},
        "value": value.value,
        "source": {"profileId": value.provenance.profile_id, "planId": value.provenance.plan_id,
            "recipeId": value.provenance.recipe_id, "appId": value.provenance.app_id,
            "configurationId": value.provenance.configuration_id, "propertyId": value.provenance.property_id,
            "tier": match value.provenance.tier {
                crate::planner_device_plan::RecommendationTier::ExactModel => "exact_model",
                crate::planner_device_plan::RecommendationTier::Brand => "brand",
                crate::planner_device_plan::RecommendationTier::Generic => "generic",
            }, "explicit": value.provenance.explicit}
    })).collect::<Vec<_>>();
    Ok(
        serde_json::json!({"readOnly": true, "operationalAuthority": false, "profileId": parts.device_profile_ref, "planId": plan_id, "recommendations": values}),
    )
}

#[derive(Debug, Default)]
struct PlanCliConfig {
    authored_root: String,
    configuration_root: Option<String>,
    user_configuration: Option<String>,
    device_plan: Option<String>,
    recipes: Vec<String>,
    clear_recipes: bool,
    bindings: Vec<String>,
    manufacturer: Option<String>,
    model: Option<String>,
    android_version: Option<String>,
    device_tags: Vec<String>,
    adb: Option<String>,
    serial: Option<String>,
    output: Option<String>,
    verbose: bool,
}

fn run_plan(args: &[String]) -> ProcessOutput {
    run_plan_with_adb_runner(args, &ProcessCommandRunner)
}

fn run_plan_with_adb_runner<R: CommandRunner>(args: &[String], adb_runner: &R) -> ProcessOutput {
    let config = match parse_plan_args(args) {
        Ok(config) => config,
        Err(output) => return output,
    };
    let request = match planning_request(&config) {
        Ok(request) => request,
        Err(output) => return output,
    };
    let result = match plan_with_adb_runner(request, adb_runner) {
        Ok(result) => result,
        Err(output) => return output,
    };
    format_plan_result(result, &config)
}

fn parse_plan_args(args: &[String]) -> Result<PlanCliConfig, ProcessOutput> {
    let mut config = PlanCliConfig {
        authored_root: "authored".to_string(),
        ..PlanCliConfig::default()
    };
    let mut index = 0;
    while index < args.len() {
        let option = args[index].as_str();
        match option {
            "--authored-root"
            | "--configuration-root"
            | "--user-configuration"
            | "--device-plan"
            | "--recipe"
            | "--bind"
            | "--manufacturer"
            | "--model"
            | "--android-version"
            | "--device-tag"
            | "--adb"
            | "--serial"
            | "--output" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err(usage_error(
                        plan_usage(),
                        &format!("emuchef plan: error: argument {option}: expected one argument"),
                    ));
                };
                match option {
                    "--authored-root" => config.authored_root = value.clone(),
                    "--configuration-root" => config.configuration_root = Some(value.clone()),
                    "--user-configuration" => config.user_configuration = Some(value.clone()),
                    "--device-plan" => config.device_plan = Some(value.clone()),
                    "--recipe" => config.recipes.push(value.clone()),
                    "--bind" => config.bindings.push(value.clone()),
                    "--manufacturer" => config.manufacturer = Some(value.clone()),
                    "--model" => config.model = Some(value.clone()),
                    "--android-version" => config.android_version = Some(value.clone()),
                    "--device-tag" => config.device_tags.push(value.clone()),
                    "--adb" => config.adb = Some(value.clone()),
                    "--serial" => config.serial = Some(value.clone()),
                    "--output" => config.output = Some(value.clone()),
                    _ => unreachable!("matched plan option should be handled"),
                }
            }
            "--clear-recipes" => config.clear_recipes = true,
            "--verbose" => config.verbose = true,
            "--debug" | "--ops" => {
                return Err(usage_error(
                    plan_usage(),
                    &format!("emuchef plan: error: {option} is not supported by the Rust CLI"),
                ));
            }
            "-h" | "--help" => {
                return Err(ProcessOutput {
                    exit_code: 0,
                    stdout: format!("{}\n", plan_usage()),
                    stderr: String::new(),
                });
            }
            value => {
                return Err(usage_error(
                    plan_usage(),
                    &format!("emuchef plan: error: unrecognized arguments: {value}"),
                ));
            }
        }
        index += 1;
    }
    if config.clear_recipes && !config.recipes.is_empty() {
        return Err(usage_error(
            plan_usage(),
            "emuchef plan: error: --clear-recipes cannot be combined with --recipe",
        ));
    }
    if config.device_plan.is_none() && config.user_configuration.is_none() {
        return Err(usage_error(
            plan_usage(),
            "emuchef plan: error: one of --device-plan or --user-configuration is required",
        ));
    }
    Ok(config)
}

fn planning_request(config: &PlanCliConfig) -> Result<PlanningRequest, ProcessOutput> {
    let android_version = config
        .android_version
        .as_deref()
        .map(|value| {
            value
                .parse::<i64>()
                .ok()
                .filter(|version| *version >= 0)
                .ok_or_else(|| {
                    usage_error(
                        plan_usage(),
                        "emuchef plan: error: --android-version must be a non-negative integer",
                    )
                })
        })
        .transpose()?;
    let adb_probe = (config.adb.is_some() || config.serial.is_some()).then(|| {
        crate::device_probe::AdbProbeConfig {
            adb_path: config.adb.clone().unwrap_or_else(|| "adb".to_string()),
            serial: config.serial.clone(),
        }
    });
    Ok(PlanningRequest {
        authored_root: PathBuf::from(&config.authored_root),
        configuration_root: config.configuration_root.as_deref().map(PathBuf::from),
        user_configuration: config.user_configuration.clone(),
        device_plan: config.device_plan.clone(),
        selected_recipes: if config.clear_recipes {
            Some(Vec::new())
        } else if config.recipes.is_empty() {
            None
        } else {
            Some(config.recipes.clone())
        },
        explicit_input_bindings: parse_plan_bindings(&config.bindings)?,
        explicit_context: ExplicitDeviceContext {
            manufacturer: config.manufacturer.clone(),
            model: config.model.clone(),
            android_version,
            device_tags: config.device_tags.clone(),
        },
        adb_probe,
    })
}

fn parse_plan_bindings(raw_bindings: &[String]) -> Result<OrderedMap<JsonValue>, ProcessOutput> {
    let mut parsed = OrderedMap::new();
    for raw_binding in raw_bindings {
        let Some((binding_ref, raw_value)) = raw_binding.split_once('=') else {
            return Err(invalid_plan_binding(raw_binding));
        };
        let Some((recipe_ref, input_id)) = binding_ref.split_once('/') else {
            return Err(invalid_plan_binding(raw_binding));
        };
        if recipe_ref.is_empty() || input_id.is_empty() || input_id.contains('/') {
            return Err(invalid_plan_binding(raw_binding));
        }
        if parsed.contains_key(binding_ref) {
            return Err(usage_error(
                plan_usage(),
                &format!(
                    "emuchef plan: error: Duplicate --bind key: '{binding_ref}'. Each binding key may be supplied at most once."
                ),
            ));
        }
        let value = serde_json::from_str(raw_value)
            .unwrap_or_else(|_| JsonValue::String(raw_value.to_string()));
        parsed.insert(binding_ref.to_string(), value);
    }
    Ok(parsed)
}

fn invalid_plan_binding(raw_binding: &str) -> ProcessOutput {
    usage_error(
        plan_usage(),
        &format!(
            "emuchef plan: error: Invalid --bind value: '{raw_binding}'. Expected <recipe_ref>/<input_id>=<value>."
        ),
    )
}

fn format_plan_result(result: PlanningResult, config: &PlanCliConfig) -> ProcessOutput {
    let yaml = match serde_yaml::to_string(&result) {
        Ok(yaml) => yaml,
        Err(error) => {
            return ProcessOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("Error: failed to serialize planning result: {error}\n"),
            };
        }
    };
    if let Some(output) = config.output.as_deref() {
        if let Err(error) = fs::write(output, &yaml) {
            return ProcessOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("Error: failed to write planning result: {error}\n"),
            };
        }
    }
    let exit_code =
        if matches!(result.status, PlanningStatus::Success) && result.execution_plan.is_some() {
            0
        } else {
            1
        };
    ProcessOutput {
        exit_code,
        stdout: if config.verbose {
            yaml
        } else {
            format_planning_summary(&result, config.output.as_deref())
        },
        stderr: String::new(),
    }
}

fn format_planning_summary(result: &PlanningResult, output_path: Option<&str>) -> String {
    let status = match result.status {
        PlanningStatus::Success => "success",
        PlanningStatus::Warning => "warning",
        PlanningStatus::Error => "error",
    };
    let mut lines = vec![format!("Planning status: {status}")];
    if let Some(output_path) = output_path {
        let path = PathBuf::from(output_path);
        let display = path.canonicalize().unwrap_or(path);
        lines.push(format!("Wrote planning result: {}", display.display()));
    }
    if let Some(plan) = &result.execution_plan {
        lines.push(format!("Execution plan: {}", plan.id));
        lines.push("Runnable steps:".to_string());
        lines.extend(bullet_lines(
            &plan
                .steps
                .iter()
                .map(|step| step.id.clone())
                .collect::<Vec<_>>(),
        ));
    }
    if !result.warnings.is_empty() {
        lines.push("Warnings:".to_string());
        lines.extend(bullet_lines(
            &result
                .warnings
                .iter()
                .map(|warning| format!("{}: {}", warning.code, warning.message))
                .collect::<Vec<_>>(),
        ));
    }
    if !result.errors.is_empty() {
        lines.push("Errors:".to_string());
        lines.extend(bullet_lines(
            &result
                .errors
                .iter()
                .map(|error| format!("{}: {}", error.code, error.message))
                .collect::<Vec<_>>(),
        ));
    }
    format!("{}\n", lines.join("\n"))
}

fn run_validate(args: &[String]) -> ProcessOutput {
    let mut authored_root: Option<String> = None;
    let mut path: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--authored-root" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return usage_error(
                        validate_usage(),
                        "emuchef validate: error: argument --authored-root: expected one argument",
                    );
                };
                authored_root = Some(value.clone());
            }
            "--verbose" | "--debug" => {
                return ProcessOutput {
                    exit_code: 2,
                    stdout: String::new(),
                    stderr: format!(
                        "Error: Rust validate does not support {}; remove the option and retry.\n",
                        args[index]
                    ),
                };
            }
            "--adb" => {
                return ProcessOutput {
                    exit_code: 2,
                    stdout: String::new(),
                    stderr: "Error: Rust validate does not accept --adb.\n".to_string(),
                };
            }
            "-h" | "--help" => {
                return ProcessOutput {
                    exit_code: 0,
                    stdout: format!("{}\n", validate_usage()),
                    stderr: String::new(),
                };
            }
            value if value.starts_with('-') => {
                return usage_error(
                    validate_usage(),
                    &format!("emuchef validate: error: unrecognized arguments: {value}"),
                );
            }
            value => {
                if path.is_some() {
                    return usage_error(
                        validate_usage(),
                        &format!("emuchef validate: error: unrecognized arguments: {value}"),
                    );
                }
                path = Some(value.to_string());
            }
        }
        index += 1;
    }

    let Some(target) = path else {
        let Some(authored_root) = authored_root else {
            return usage_error(
                validate_usage(),
                "emuchef validate: error: requires an explicit recipe path or --authored-root for catalog validation",
            );
        };
        let result = validate_authored_root(&PathBuf::from(authored_root));
        let exit_code = if result.has_errors() { 1 } else { 0 };
        return ProcessOutput {
            exit_code,
            stdout: format_validation_summary(&result),
            stderr: String::new(),
        };
    };
    let target_path = PathBuf::from(&target);
    let authored_root_path = authored_root.as_deref().map(PathBuf::from);
    if target_path.is_dir() {
        return ProcessOutput {
            exit_code: 2,
            stdout: String::new(),
            stderr: "Error: Rust validate supports recipe files only; directory/catalog validation is not supported.\n"
                .to_string(),
        };
    }
    let result = validate_single_path(&target_path, authored_root_path.as_deref());
    let exit_code = if result.has_errors() { 1 } else { 0 };
    ProcessOutput {
        exit_code,
        stdout: format_validation_summary(&result),
        stderr: String::new(),
    }
}

#[derive(Debug)]
struct ApplyCliConfig {
    plan_file: String,
    dry_run: bool,
}

fn run_apply(args: &[String]) -> ProcessOutput {
    run_apply_with_real_device_factory(args, RealAdbDevice::new)
}

fn run_apply_with_real_device_factory<D, F>(args: &[String], _factory: F) -> ProcessOutput
where
    D: ExecutorDevice,
    F: FnOnce(String, Option<String>) -> D,
{
    let config = match parse_apply_args(args) {
        Ok(config) => config,
        Err(output) => return output,
    };
    let plan_path = PathBuf::from(&config.plan_file);
    let plan = match load_execution_plan_file(&plan_path) {
        Ok(plan) => plan,
        Err(CliError::IoNotFound { path }) => {
            return ProcessOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!(
                    "FileNotFoundError: [Errno 2] No such file or directory: '{}'\n",
                    path.display()
                ),
            };
        }
        Err(error) => {
            return ProcessOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("Error: {error}\n"),
            };
        }
    };
    if crate::plan_digest::execution_plan_digest(&plan).is_err() {
        return ProcessOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: "Error: execution plan could not be canonically hashed before apply\n"
                .to_string(),
        };
    }
    if let Err(artifact_code) = crate::planner::validate_execution_plan_local_input_bindings(&plan)
    {
        return ProcessOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("Error: {artifact_code}: Local input binding is invalid.\n"),
        };
    }
    let workspace = apply_workspace(&plan_path, &plan);
    let admission_sandbox = crate::executor::SandboxRoots {
        runtime_root: workspace.runtime_root.clone(),
        cache_root: workspace.cache_root.clone(),
        fake_device_root: workspace.fake_device_root.clone(),
        read_only_roots: workspace.read_only_roots.clone(),
    };
    if let Err(artifact_code) = crate::executor::admit_plan_local_inputs(&plan, &admission_sandbox)
    {
        return ProcessOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("Error: {artifact_code}: Local input admission failed.\n"),
        };
    }
    if config.dry_run {
        let adapters = ExecutorAdapters::with_sandbox_roots(
            workspace.runtime_root,
            workspace.cache_root,
            workspace.fake_device_root.clone(),
            workspace.read_only_roots,
        );
        let output = execute_apply_plan(&plan, adapters, true);
        let _ = fs::remove_dir_all(workspace.fake_device_root);
        output
    } else {
        let admission =
            crate::engine::Engine::open().and_then(|engine| engine.ensure_admission_clear());
        let stderr = match admission {
            Ok(()) => {
                "Error: real apply remains disabled until an Engine-authorized workflow is available.\n"
                    .to_string()
            }
            Err(error) => format!(
                "Error: Engine admission check failed; real apply remains disabled: {error}\n"
            ),
        };
        ProcessOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr,
        }
    }
}

fn parse_apply_args(args: &[String]) -> Result<ApplyCliConfig, ProcessOutput> {
    let mut plan_file: Option<String> = None;
    let mut dry_run = false;
    let mut index = 0;
    while index < args.len() {
        let option = args[index].as_str();
        match option {
            "--plan-file" | "--adb" | "--serial" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err(usage_error(
                        apply_usage(),
                        &format!("emuchef apply: error: argument {option}: expected one argument"),
                    ));
                };
                match option {
                    "--plan-file" => plan_file = Some(value.clone()),
                    "--adb" | "--serial" => {}
                    _ => unreachable!("matched apply option should be handled"),
                }
            }
            "--dry-run" => dry_run = true,
            "--verbose" | "--debug" => {
                return Err(usage_error(
                    apply_usage(),
                    &format!("emuchef apply: error: {option} is not supported by the Rust CLI"),
                ));
            }
            "-h" | "--help" => {
                return Err(ProcessOutput {
                    exit_code: 0,
                    stdout: format!("{}\n", apply_usage()),
                    stderr: String::new(),
                });
            }
            value => {
                return Err(usage_error(
                    apply_usage(),
                    &format!("emuchef apply: error: unrecognized arguments: {value}"),
                ));
            }
        }
        index += 1;
    }

    let Some(plan_file) = plan_file else {
        return Err(usage_error(
            apply_usage(),
            "emuchef apply: error: the following arguments are required: --plan-file",
        ));
    };
    Ok(ApplyCliConfig { plan_file, dry_run })
}

#[derive(Debug)]
struct ApplyWorkspace {
    runtime_root: PathBuf,
    cache_root: PathBuf,
    fake_device_root: PathBuf,
    read_only_roots: Vec<PathBuf>,
}

fn apply_workspace(plan_path: &Path, plan: &ExecutionPlan) -> ApplyWorkspace {
    static NEXT_DRY_RUN_ID: AtomicU64 = AtomicU64::new(0);
    let workdir = plan_path.parent().unwrap_or_else(|| Path::new("."));
    let runtime_root = workdir.join(".emuchef_runtime");
    let cache_root = workdir.join(".emuchef_cache").join("artifacts");
    let fake_device_root = runtime_root.join(format!(
        "dry-run-device-{}-{}",
        std::process::id(),
        NEXT_DRY_RUN_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let mut read_only_roots = vec![workdir.to_path_buf()];
    if let Ok(cwd) = std::env::current_dir() {
        read_only_roots.push(cwd);
    }
    for input in &plan.inputs {
        if input.value.location.as_deref() != Some("host") {
            continue;
        }
        match input.value.type_name.as_str() {
            "file_path" | "directory_path" => {
                if let Some(path) = input.value.value.as_str() {
                    read_only_roots.push(PathBuf::from(path));
                }
            }
            "path_list" => {
                read_only_roots.extend(
                    input
                        .value
                        .value
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(JsonValue::as_str)
                        .map(PathBuf::from),
                );
            }
            _ => {}
        }
    }
    read_only_roots.extend(
        plan.artifacts
            .iter()
            .filter_map(|artifact| match &artifact.source {
                ExecutionArtifactSource::RemoteFile { url } => file_url_to_path(url),
                ExecutionArtifactSource::LocalInput { .. }
                | ExecutionArtifactSource::DirectUrl { .. }
                | ExecutionArtifactSource::RemoteRelease { .. } => None,
            }),
    );
    ApplyWorkspace {
        runtime_root,
        cache_root,
        fake_device_root,
        read_only_roots,
    }
}

fn execute_apply_plan<D: ExecutorDevice>(
    plan: &ExecutionPlan,
    adapters: ExecutorAdapters<D>,
    dry_run: bool,
) -> ProcessOutput {
    let mut stdout = String::new();
    let mut runner = ExecutorRunner::new(adapters);
    let result = runner.run_with_progress(plan, |event| {
        stdout.push_str(&format_execution_progress_event(&event, dry_run));
    });
    stdout.push_str(&format_execution_summary(&result, dry_run));
    ProcessOutput {
        exit_code: if result.success { 0 } else { 1 },
        stdout,
        stderr: format_execution_errors(&result),
    }
}

#[derive(Debug)]
struct ValidationCliResult {
    validated_paths: Vec<String>,
    diagnostics: Vec<JsonValue>,
}

impl ValidationCliResult {
    fn has_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|diagnostic| diagnostic["severity"] == "error")
    }

    fn has_warnings(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|diagnostic| diagnostic["severity"] == "warning")
    }
}

fn validate_single_path(path: &Path, authored_root: Option<&Path>) -> ValidationCliResult {
    let result = validation::validate_recipe_path_result(path, authored_root);
    ValidationCliResult {
        validated_paths: vec![yaml::resolved_path_string(path)],
        diagnostics: result["diagnostics"]
            .as_array()
            .cloned()
            .unwrap_or_default(),
    }
}

fn validate_authored_root(authored_root: &Path) -> ValidationCliResult {
    let (validated_paths, diagnostics) = crate::catalog::validate_authored_root(authored_root);
    ValidationCliResult {
        validated_paths,
        diagnostics,
    }
}

fn format_validation_summary(result: &ValidationCliResult) -> String {
    let status = if result.has_errors() {
        "error"
    } else if result.has_warnings() {
        "warning"
    } else {
        "success"
    };
    let mut lines = vec![
        format!("Validation status: {status}"),
        "Validated paths:".to_string(),
    ];
    lines.extend(bullet_lines(&result.validated_paths));
    let grouped = group_validation_issues(result);
    if !grouped.is_empty() {
        lines.push("Issues:".to_string());
        for (file_path, diagnostics) in grouped {
            lines.push(file_path);
            for diagnostic in diagnostics {
                lines.push(format!(
                    "  - {}: {}",
                    string_field(diagnostic, "code"),
                    string_field(diagnostic, "message")
                ));
                let field = string_field(diagnostic, "field");
                if !field.is_empty() {
                    lines.push(format!("    field: {field}"));
                }
            }
        }
    }
    lines.push(format!(
        "Errors: {}",
        result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic["severity"] == "error")
            .count()
    ));
    lines.join("\n") + "\n"
}

fn group_validation_issues(result: &ValidationCliResult) -> BTreeMap<String, Vec<&JsonValue>> {
    let mut grouped = BTreeMap::<String, Vec<&JsonValue>>::new();
    for diagnostic in &result.diagnostics {
        let file = string_field(diagnostic, "file");
        grouped
            .entry(if file.is_empty() {
                "(unknown file)".to_string()
            } else {
                file
            })
            .or_default()
            .push(diagnostic);
    }
    grouped
}

fn bullet_lines(items: &[String]) -> Vec<String> {
    if items.is_empty() {
        vec!["- (none)".to_string()]
    } else {
        items.iter().map(|item| format!("- {item}")).collect()
    }
}

fn format_execution_progress_event(event: &ExecutionProgressEvent, dry_run: bool) -> String {
    if event.phase == ProgressPhase::Finished {
        let status = match event.status {
            Some(ProgressStatus::Skipped) => "skipped",
            Some(ProgressStatus::Blocked) => "blocked",
            Some(ProgressStatus::Succeeded) => "succeeded",
            Some(ProgressStatus::Failed) => "failed",
            Some(ProgressStatus::Cancelled) => "cancelled",
            None => "finished",
        };
        return format!(
            "[{}/{}] {}: {status}\n",
            event.step_index, event.total_steps, event.step_name
        );
    }

    let mut phase_label = match event.phase {
        ProgressPhase::CheckingSkipConditions => "checking skip conditions",
        ProgressPhase::Executing => "executing",
        ProgressPhase::Verifying => "verifying",
        ProgressPhase::Finished => unreachable!(),
    };
    if dry_run && event.phase == ProgressPhase::Executing {
        phase_label = "executing (dry-run)";
    }
    format!(
        "[{}/{}] {}: {phase_label}\n",
        event.step_index, event.total_steps, event.step_name
    )
}

fn format_execution_summary(result: &ExecutionRunResult, dry_run: bool) -> String {
    let prefix = if dry_run { "Dry run" } else { "Execution" };
    let succeeded = count_steps(result, StepRunStatus::Executed);
    let skipped = count_steps(result, StepRunStatus::Skipped);
    let blocked = count_steps(result, StepRunStatus::Blocked);
    let failed = count_steps(result, StepRunStatus::Failed);
    let cancelled = count_steps(result, StepRunStatus::Cancelled);
    let not_run = result.total_steps.saturating_sub(result.steps.len());
    let mut lines = vec![
        format!(
            "{prefix}: {}",
            if result.success { "success" } else { "failed" }
        ),
        format!("- total: {}", result.total_steps),
        format!("- succeeded: {succeeded}"),
        format!("- skipped: {skipped}"),
        format!("- blocked: {blocked}"),
        format!("- failed: {failed}"),
        format!("- not run: {not_run}"),
    ];
    if cancelled > 0 {
        lines.insert(lines.len() - 1, format!("- cancelled: {cancelled}"));
    }
    let permission_results = collect_permission_results(result);
    if !permission_results.is_empty() {
        let permission_executed = permission_results
            .iter()
            .filter(|record| string_field(record, "status") == "executed")
            .count();
        let permission_not_applicable = permission_results
            .iter()
            .filter(|record| string_field(record, "status") == "not_applicable")
            .count();
        let permission_failed = permission_results
            .iter()
            .filter(|record| string_field(record, "status") == "failed")
            .count();
        lines.extend([
            "Permission actions:".to_string(),
            format!("- executed: {permission_executed}"),
            format!("- not_applicable: {permission_not_applicable}"),
            format!("- failed: {permission_failed}"),
        ]);
        lines.extend(
            permission_results
                .iter()
                .map(|record| format!("- {}", format_permission_result(record))),
        );
    }
    lines.join("\n") + "\n"
}

fn count_steps(result: &ExecutionRunResult, status: StepRunStatus) -> usize {
    result
        .steps
        .iter()
        .filter(|record| record.status == status)
        .count()
}

fn collect_permission_results(result: &ExecutionRunResult) -> Vec<&JsonValue> {
    let mut records = Vec::new();
    for step in &result.steps {
        let Some(output) = step.outputs.get("permission_results") else {
            continue;
        };
        let Some(actions) = output.value.get("actions").and_then(JsonValue::as_array) else {
            continue;
        };
        records.extend(actions);
    }
    records
}

fn format_permission_result(record: &JsonValue) -> String {
    let kind = non_empty_or(string_field(record, "kind"), "permission");
    let package_name = string_field(record, "package_name");
    let permission = string_field(record, "permission");
    let op = string_field(record, "op");
    let action_name = if !permission.is_empty() {
        permission
    } else if !op.is_empty() {
        op
    } else {
        kind.clone()
    };
    let detail = format!("{kind} {package_name} {action_name}")
        .trim()
        .to_string();
    let provenance = format!(
        "{} -> {}:{}",
        string_field(record, "step_id"),
        string_field(record, "source_recipe_id"),
        string_field(record, "source_section")
    );
    let message = string_field(record, "message");
    if message.is_empty() {
        format!(
            "{}: {detail} ({provenance})",
            string_field(record, "status")
        )
    } else {
        format!(
            "{}: {detail} ({provenance}) - {message}",
            string_field(record, "status")
        )
    }
}

fn format_execution_errors(result: &ExecutionRunResult) -> String {
    let mut stderr = String::new();
    for record in &result.steps {
        if record.status == StepRunStatus::Failed {
            stderr.push_str(&format!(
                "ERROR emuchef.executor.runner: Step failed: {}\n",
                record.step_id
            ));
            if let Some(message) = &record.message {
                stderr.push_str(&format!("ValueError: {message}\n"));
            }
        }
    }
    stderr
}

#[derive(Debug)]
enum CliError {
    IoNotFound { path: PathBuf },
    Message(String),
}

impl std::fmt::Display for CliError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CliError::IoNotFound { path } => {
                write!(formatter, "File not found: {}", path.display())
            }
            CliError::Message(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for CliError {}

fn load_execution_plan_file(path: &Path) -> Result<ExecutionPlan, CliError> {
    let text = fs::read_to_string(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            CliError::IoNotFound {
                path: path.to_path_buf(),
            }
        } else {
            CliError::Message(error.to_string())
        }
    })?;
    let mut raw = serde_yaml::from_str::<YamlValue>(&text)
        .map_err(|error| CliError::Message(error.to_string()))?;
    let raw_mapping = as_mapping(
        &raw,
        "Execution plan file must contain a top-level mapping.",
    )?;
    if string_value(raw_mapping, "kind") == "planning_result" {
        raw = raw_mapping
            .get(yaml_key("execution_plan"))
            .cloned()
            .ok_or_else(|| {
                CliError::Message("Planning result does not contain an execution_plan.".to_string())
            })?;
        as_mapping(&raw, "planning_result.execution_plan must be a mapping.")?;
    }
    let mapping = as_mapping(
        &raw,
        "Execution plan file must contain a top-level mapping.",
    )?;
    if string_value(mapping, "kind") != "execution_plan" {
        return Err(CliError::Message(format!(
            "Unsupported plan kind: {:?}",
            optional_string_value(mapping, "kind")
        )));
    }
    parse_execution_plan(mapping)
}

fn parse_execution_plan(data: &serde_yaml::Mapping) -> Result<ExecutionPlan, CliError> {
    let source = mapping_value(data, "source")?;
    let device_context = mapping_value(data, "device_context")?;
    let runtime_capabilities = mapping_value(data, "runtime_capabilities")?;
    let steps = parse_steps(data)?;
    let recipes = parse_recipe_snapshots(data, &steps)?;
    let apps = parse_apps(data)?;
    let device_plan = data
        .get(yaml_key("device_plan"))
        .map(|value| {
            serde_json::from_value(yaml_to_json(value)?).map_err(|error| {
                CliError::Message(format!("Invalid device plan snapshot: {error}"))
            })
        })
        .transpose()?;
    let resolved_inputs = match data.get(yaml_key("resolved_inputs")) {
        Some(value) => serde_json::from_value(yaml_to_json(value)?).map_err(|error| {
            CliError::Message(format!("Invalid resolved input snapshots: {error}"))
        })?,
        None => Vec::new(),
    };
    let copy_commit_snapshots = match data.get(yaml_key("copy_commit_snapshots")) {
        Some(value) => serde_json::from_value(yaml_to_json(value)?).map_err(|error| {
            CliError::Message(format!("Invalid reviewed copy snapshots: {error}"))
        })?,
        None => Vec::new(),
    };
    Ok(ExecutionPlan {
        id: required_string(data, "id")?,
        source: ExecutionPlanSource {
            device_profile_ref: required_string(source, "device_profile_ref")?,
            device_plan_ref: required_string(source, "device_plan_ref")?,
            selected_recipe_refs: string_list(source, "selected_recipe_refs")?,
            expanded_recipe_refs: string_list(source, "expanded_recipe_refs")?,
            catalog: source
                .get(yaml_key("catalog"))
                .map(parse_catalog_identity)
                .transpose()?,
        },
        device_plan,
        recipes,
        apps,
        resolved_inputs,
        copy_commit_snapshots,
        target_device: data
            .get(yaml_key("target_device"))
            .map(parse_target_device)
            .transpose()?,
        device_context: DeviceContext {
            manufacturer: required_string(device_context, "manufacturer")?,
            model: required_string(device_context, "model")?,
            android_version: required_i64(device_context, "android_version")?,
            android_api_level: optional_i64(device_context, "android_api_level")?,
            device_tags: string_list(device_context, "device_tags")?,
            root_shell_mode: device_context
                .get(yaml_key("root_shell_mode"))
                .map(|value| {
                    serde_json::from_value(yaml_to_json(value)?).map_err(|error| {
                        CliError::Message(format!("Invalid reviewed root shell mode: {error}"))
                    })
                })
                .transpose()?,
        },
        runtime_capabilities: RuntimeCapabilities {
            adb_available: required_bool(runtime_capabilities, "adb_available")?,
            apk_install: required_bool(runtime_capabilities, "apk_install")?,
            shared_storage_write: required_bool(runtime_capabilities, "shared_storage_write")?,
            app_launch: required_bool(runtime_capabilities, "app_launch")?,
            shell_command: required_bool(runtime_capabilities, "shell_command")?,
            package_remove_for_user: required_bool(
                runtime_capabilities,
                "package_remove_for_user",
            )?,
            root_shell: required_bool(runtime_capabilities, "root_shell")?,
            app_data_write: required_bool(runtime_capabilities, "app_data_write")?,
            root_shell_route: runtime_capabilities
                .get(yaml_key("root_shell_route"))
                .map(|value| {
                    serde_json::from_value(yaml_to_json(value)?).map_err(|error| {
                        CliError::Message(format!("Invalid reviewed root shell route: {error}"))
                    })
                })
                .transpose()?,
        },
        inputs: parse_inputs(data)?,
        artifacts: parse_artifacts(data)?,
        steps,
        schema_version: required_i64(data, "schema_version")?,
        kind: "execution_plan",
    })
}

/// Decode a product protocol plan using the same compatibility parser as CLI
/// apply, including fallback notes and legacy plans without recipe snapshots.
pub(crate) fn parse_execution_plan_json(value: &JsonValue) -> Result<ExecutionPlan, String> {
    let yaml = serde_yaml::to_value(value).map_err(|error| error.to_string())?;
    let mapping = as_mapping(&yaml, "Execution plan must be an object.")
        .map_err(|error| error.to_string())?;
    if string_value(mapping, "kind") != "execution_plan" {
        return Err("Execution plan kind must be 'execution_plan'.".to_string());
    }
    parse_execution_plan(mapping).map_err(|error| error.to_string())
}

fn parse_catalog_identity(value: &YamlValue) -> Result<CatalogIdentity, CliError> {
    serde_json::from_value(yaml_to_json(value)?)
        .map_err(|error| CliError::Message(format!("Invalid catalog identity: {error}")))
}

fn parse_target_device(value: &YamlValue) -> Result<TargetDeviceBinding, CliError> {
    let mapping = as_mapping(value, "target_device must be a mapping")?;
    Ok(TargetDeviceBinding {
        serial: required_string(mapping, "serial")?,
        manufacturer: optional_string_value(mapping, "manufacturer"),
        model: optional_string_value(mapping, "model"),
        android_api_level: optional_i64(mapping, "android_api_level")?,
    })
}

fn parse_recipe_snapshots(
    data: &serde_yaml::Mapping,
    steps: &[ExecutionStep],
) -> Result<Vec<ExecutionRecipeSnapshot>, CliError> {
    if let Some(value) = data.get(yaml_key("recipes")) {
        let items = value
            .as_sequence()
            .ok_or_else(|| CliError::Message("execution recipes must be a list".to_string()))?;
        return items
            .iter()
            .map(|item| {
                let mapping = as_mapping(item, "execution recipe must be a mapping")?;
                Ok(ExecutionRecipeSnapshot {
                    id: required_string(mapping, "id")?,
                    name: required_string(mapping, "name")?,
                    description: optional_string_value(mapping, "description"),
                })
            })
            .collect();
    }

    let mut recipes = Vec::new();
    for step in steps {
        if recipes
            .iter()
            .any(|recipe: &ExecutionRecipeSnapshot| recipe.id == step.recipe_ref)
        {
            continue;
        }
        recipes.push(ExecutionRecipeSnapshot {
            id: step.recipe_ref.clone(),
            name: step.recipe_ref.clone(),
            description: None,
        });
    }
    Ok(recipes)
}

fn parse_inputs(data: &serde_yaml::Mapping) -> Result<Vec<ExecutionInputValue>, CliError> {
    sequence_value(data, "inputs")?
        .iter()
        .map(|item| {
            let mapping = as_mapping(item, "execution input must be a mapping")?;
            let value = mapping_value(mapping, "value")?;
            let raw_value = value.get(yaml_key("value")).ok_or_else(|| {
                CliError::Message("Execution input value missing value.".to_string())
            })?;
            Ok(ExecutionInputValue {
                id: required_string(mapping, "id")?,
                value: PlanRuntimeValue {
                    type_name: required_string(value, "type")?,
                    value: yaml_to_json(raw_value)?,
                    location: optional_string_value(value, "location"),
                },
            })
        })
        .collect()
}

fn parse_artifacts(data: &serde_yaml::Mapping) -> Result<Vec<ExecutionArtifact>, CliError> {
    sequence_value(data, "artifacts")?
        .iter()
        .map(|item| {
            let mapping = as_mapping(item, "execution artifact must be a mapping")?;
            let source = match optional_mapping_value(mapping, "source")? {
                Some(source) => match required_string(source, "kind")?.as_str() {
                    "remote_file" => ExecutionArtifactSource::RemoteFile {
                        url: required_string(source, "url")?,
                    },
                    "direct_url" => ExecutionArtifactSource::DirectUrl {
                        url: required_string(source, "url")?,
                        sha256: match source.get(yaml_key("sha256")) {
                            None | Some(YamlValue::Null) => None,
                            Some(value) => Some(
                                value
                                    .as_str()
                                    .ok_or_else(|| {
                                        CliError::Message(
                                            "execution artifact sha256 must be a string"
                                                .to_string(),
                                        )
                                    })?
                                    .to_string(),
                            ),
                        },
                    },
                    "local_input" => ExecutionArtifactSource::LocalInput {
                        input_id: required_string(source, "input_id")?,
                    },
                    "remote_release" => {
                        let asset_pattern = match source.get(yaml_key("asset_pattern")) {
                            None | Some(YamlValue::Null) => None,
                            Some(YamlValue::String(value)) => Some(value.clone()),
                            Some(_) => {
                                return Err(CliError::Message(
                                    "execution artifact asset_pattern must be a string".to_string(),
                                ));
                            }
                        };
                        let invert_asset_pattern =
                            match source.get(yaml_key("invert_asset_pattern")) {
                                None | Some(YamlValue::Null) => false,
                                Some(YamlValue::Bool(value)) => *value,
                                Some(_) => {
                                    return Err(CliError::Message(
                                        "execution artifact invert_asset_pattern must be a boolean"
                                            .to_string(),
                                    ));
                                }
                            };
                        ExecutionArtifactSource::RemoteRelease {
                            provider: required_string(source, "provider")?,
                            service_origin: required_string(source, "service_origin")?,
                            repository: required_string(source, "repository")?,
                            include_prereleases: required_bool(source, "include_prereleases")?,
                            asset_pattern,
                            invert_asset_pattern,
                        }
                    }
                    _ => {
                        return Err(CliError::Message(
                            "execution artifact source kind is unsupported".to_string(),
                        ));
                    }
                },
                None => ExecutionArtifactSource::RemoteFile {
                    url: required_string(mapping, "url")?,
                },
            };
            let app_provenance = optional_mapping_value(mapping, "app_provenance")?
                .map(|provenance| {
                    Ok(crate::planner::ExecutionArtifactAppProvenance {
                        app_id: required_string(provenance, "app_id")?,
                        artifact_id: required_string(provenance, "artifact_id")?,
                        kind: required_string(provenance, "kind")?,
                    })
                })
                .transpose()?;
            Ok(ExecutionArtifact {
                id: required_string(mapping, "id")?,
                type_name: required_string(mapping, "type")?,
                source,
                cache: required_string(mapping, "cache")?,
                app_provenance,
            })
        })
        .collect()
}

fn parse_apps(data: &serde_yaml::Mapping) -> Result<Vec<ExecutionAppSnapshot>, CliError> {
    let Some(value) = data.get(yaml_key("apps")) else {
        return Ok(Vec::new());
    };
    let YamlValue::Sequence(apps) = value else {
        return Err(CliError::Message(
            "execution plan apps must be a list".to_string(),
        ));
    };
    apps.iter()
        .map(|item| {
            let app = as_mapping(item, "execution app must be a mapping")?;
            Ok(ExecutionAppSnapshot {
                id: required_string(app, "id")?,
                name: required_string(app, "name")?,
                description: optional_string_value(app, "description"),
                category: optional_string_value(app, "category"),
                package_id: required_string(app, "package_id")?,
            })
        })
        .collect()
}

fn parse_steps(data: &serde_yaml::Mapping) -> Result<Vec<ExecutionStep>, CliError> {
    sequence_value(data, "steps")?
        .iter()
        .map(|item| {
            let mapping = as_mapping(item, "execution step must be a mapping")?;
            let constraints = optional_mapping_value(mapping, "constraints")?;
            let permission_plan = mapping
                .get(yaml_key("permission_plan"))
                .map(parse_permission_plan)
                .transpose()?;
            let id = required_string(mapping, "id")?;
            let type_name = required_string(mapping, "type")?;
            let name = required_string(mapping, "name")?;
            Ok(ExecutionStep {
                id: id.clone(),
                recipe_ref: required_string(mapping, "recipe_ref")?,
                app_id: optional_string_value(mapping, "app_id"),
                type_name: type_name.clone(),
                name: name.clone(),
                note: crate::planner::normalized_plan_step_note(
                    optional_string_value(mapping, "note").as_deref(),
                    &name,
                    &type_name,
                    &id,
                ),
                dependencies: string_list(mapping, "dependencies")?,
                constraints: ExecutionStepConstraints {
                    capabilities: constraints
                        .map(|value| string_list(value, "capabilities"))
                        .transpose()?
                        .unwrap_or_default(),
                    conflicts_with: constraints
                        .map(|value| string_list(value, "conflicts_with"))
                        .transpose()?
                        .unwrap_or_default(),
                },
                permission_plan,
                params: parse_params(mapping)?,
                skip_if: parse_conditions(mapping, "skip_if")?,
                verify: parse_conditions(mapping, "verify")?,
            })
        })
        .collect()
}

fn parse_permission_plan(value: &YamlValue) -> Result<crate::planner::PermissionPlan, CliError> {
    serde_json::from_value(yaml_to_json(value)?).map_err(|error| {
        CliError::Message(format!(
            "Execution step permission_plan is invalid: {error}"
        ))
    })
}

fn parse_params(
    mapping: &serde_yaml::Mapping,
) -> Result<OrderedMap<ExecutionParamValue>, CliError> {
    let Some(params) = optional_mapping_value(mapping, "params")? else {
        return Ok(OrderedMap::new());
    };
    let mut parsed = OrderedMap::new();
    for (key, value) in params {
        let Some(key) = key.as_str() else {
            return Err(CliError::Message(
                "execution step param keys must be strings".to_string(),
            ));
        };
        parsed.insert(key.to_string(), parse_param_value(value)?);
    }
    Ok(parsed)
}

fn parse_param_value(value: &YamlValue) -> Result<ExecutionParamValue, CliError> {
    if let YamlValue::Mapping(mapping) = value {
        if mapping.len() == 1 {
            if let Some(ref_value) = mapping.get(yaml_key("ref")).and_then(YamlValue::as_str) {
                return Ok(ExecutionParamValue::Ref {
                    ref_value: ref_value.to_string(),
                });
            }
            if let Some(value) = mapping.get(yaml_key("value")) {
                return Ok(ExecutionParamValue::Literal {
                    value: yaml_to_json(value)?,
                });
            }
        }
    }
    Ok(ExecutionParamValue::Literal {
        value: yaml_to_json(value)?,
    })
}

fn parse_conditions(
    mapping: &serde_yaml::Mapping,
    key: &str,
) -> Result<Vec<ExecutionStepCondition>, CliError> {
    sequence_value(mapping, key)?
        .iter()
        .map(|item| {
            let condition = as_mapping(item, "execution condition must be a mapping")?;
            let mut params = OrderedMap::new();
            if let Some(raw_params) = optional_mapping_value(condition, "params")? {
                for (key, value) in raw_params {
                    let Some(key) = key.as_str() else {
                        return Err(CliError::Message(
                            "execution condition param keys must be strings".to_string(),
                        ));
                    };
                    params.insert(key.to_string(), yaml_to_json(value)?);
                }
            }
            Ok(ExecutionStepCondition {
                type_name: required_string(condition, "type")?,
                app_id: optional_string_value(condition, "app_id"),
                params,
            })
        })
        .collect()
}

fn yaml_to_json(value: &YamlValue) -> Result<JsonValue, CliError> {
    serde_json::to_value(value).map_err(|error| CliError::Message(error.to_string()))
}

fn as_mapping<'a>(
    value: &'a YamlValue,
    message: &str,
) -> Result<&'a serde_yaml::Mapping, CliError> {
    value
        .as_mapping()
        .ok_or_else(|| CliError::Message(message.to_string()))
}

fn mapping_value<'a>(
    mapping: &'a serde_yaml::Mapping,
    key: &str,
) -> Result<&'a serde_yaml::Mapping, CliError> {
    let value = mapping
        .get(yaml_key(key))
        .ok_or_else(|| CliError::Message(format!("Execution plan missing {key}.")))?;
    as_mapping(value, &format!("Execution plan {key} must be a mapping."))
}

fn optional_mapping_value<'a>(
    mapping: &'a serde_yaml::Mapping,
    key: &str,
) -> Result<Option<&'a serde_yaml::Mapping>, CliError> {
    mapping
        .get(yaml_key(key))
        .map(|value| as_mapping(value, &format!("Execution plan {key} must be a mapping.")))
        .transpose()
}

fn sequence_value<'a>(
    mapping: &'a serde_yaml::Mapping,
    key: &str,
) -> Result<&'a Vec<YamlValue>, CliError> {
    match mapping.get(yaml_key(key)) {
        Some(YamlValue::Sequence(sequence)) => Ok(sequence),
        Some(_) => Err(CliError::Message(format!(
            "Execution plan {key} must be a list."
        ))),
        None => Ok(empty_sequence()),
    }
}

fn empty_sequence() -> &'static Vec<YamlValue> {
    static EMPTY: std::sync::OnceLock<Vec<YamlValue>> = std::sync::OnceLock::new();
    EMPTY.get_or_init(Vec::new)
}

fn string_list(mapping: &serde_yaml::Mapping, key: &str) -> Result<Vec<String>, CliError> {
    sequence_value(mapping, key)?
        .iter()
        .map(|item| {
            item.as_str().map(ToString::to_string).ok_or_else(|| {
                CliError::Message(format!("Execution plan {key} entries must be strings."))
            })
        })
        .collect()
}

fn required_string(mapping: &serde_yaml::Mapping, key: &str) -> Result<String, CliError> {
    mapping
        .get(yaml_key(key))
        .and_then(YamlValue::as_str)
        .map(ToString::to_string)
        .ok_or_else(|| CliError::Message(format!("Execution plan missing string {key}.")))
}

fn required_i64(mapping: &serde_yaml::Mapping, key: &str) -> Result<i64, CliError> {
    mapping
        .get(yaml_key(key))
        .and_then(YamlValue::as_i64)
        .ok_or_else(|| CliError::Message(format!("Execution plan missing integer {key}.")))
}

fn optional_i64(mapping: &serde_yaml::Mapping, key: &str) -> Result<Option<i64>, CliError> {
    mapping
        .get(yaml_key(key))
        .map(|value| {
            if value.is_null() {
                Ok(None)
            } else {
                value.as_i64().map(Some).ok_or_else(|| {
                    CliError::Message(format!("Execution plan {key} must be an integer."))
                })
            }
        })
        .unwrap_or(Ok(None))
}

fn required_bool(mapping: &serde_yaml::Mapping, key: &str) -> Result<bool, CliError> {
    mapping
        .get(yaml_key(key))
        .and_then(YamlValue::as_bool)
        .ok_or_else(|| CliError::Message(format!("Execution plan missing boolean {key}.")))
}

fn string_value(mapping: &serde_yaml::Mapping, key: &str) -> String {
    optional_string_value(mapping, key).unwrap_or_default()
}

fn optional_string_value(mapping: &serde_yaml::Mapping, key: &str) -> Option<String> {
    mapping
        .get(yaml_key(key))
        .and_then(YamlValue::as_str)
        .map(ToString::to_string)
}

fn yaml_key(key: &str) -> YamlValue {
    YamlValue::String(key.to_string())
}

fn string_field(value: &JsonValue, key: &str) -> String {
    value
        .get(key)
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
        .to_string()
}

fn non_empty_or(value: String, fallback: &str) -> String {
    if value.is_empty() {
        fallback.to_string()
    } else {
        value
    }
}

fn usage_error(usage: &str, message: &str) -> ProcessOutput {
    ProcessOutput {
        exit_code: 2,
        stdout: String::new(),
        stderr: format!("{usage}\n{message}\n"),
    }
}

fn validate_usage() -> &'static str {
    "usage: emuchef validate [-h] [--verbose] [--debug] [--adb ADB]\n                        [--authored-root AUTHORED_ROOT]\n                        [path]"
}

fn apply_usage() -> &'static str {
    "usage: emuchef apply [-h] [--verbose] [--debug] [--adb ADB]\n                     --plan-file PLAN_FILE [--serial SERIAL] [--dry-run]"
}

fn plan_usage() -> &'static str {
    "usage: emuchef plan [-h] [--verbose] [--adb ADB] [--serial SERIAL]\n                    [--authored-root AUTHORED_ROOT] [--device-plan DEVICE_PLAN]\n                    [--configuration-root PATH] [--user-configuration ID_OR_PATH]\n                    [--recipe ID ... | --clear-recipes] [--bind REF=JSON_OR_STRING]\n                    [--manufacturer VALUE] [--model VALUE] [--android-version INTEGER]\n                    [--device-tag VALUE] [--output PATH]"
}

fn cli_usage() -> &'static str {
    "usage: emuchef {plan,recommendations,validate,apply,engine} ...\n       emuchef engine setup describe --catalog-root PATH --saved REF --serial SERIAL [--adb PATH] [--config-root PATH]\n       emuchef --sidecar"
}

fn recommendation_usage() -> &'static str {
    "usage: emuchef recommendations (read-only projection) --authored-root PATH --profile PROFILE_ID --device-plan PLAN_ID --model MODEL [--manufacturer VALUE] [--brand VALUE] [--android-version INTEGER] [--android-api-level INTEGER] [--override RECIPE/PROPERTY=JSON_OR_STRING] [--restore RECIPE/PROPERTY]"
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use serde_json::{json, Value};

    #[test]
    fn validate_authored_root_checks_the_complete_catalog() {
        let output = run_validate(&["--authored-root".to_string(), repo_authored_root()]);

        assert_eq!(output.exit_code, 0, "{}", output.stderr);
        assert!(
            output.stdout.contains("Errors: 0"),
            "catalog validation must report an explicit zero-error count: {}",
            output.stdout
        );
        let authored_root = PathBuf::from(repo_authored_root());
        for directory in ["apps", "device_profiles", "device_plans", "recipes"] {
            for entry in fs::read_dir(authored_root.join(directory))
                .expect("authored model directory should be readable")
            {
                let path = entry
                    .expect("authored model entry should be readable")
                    .path();
                if !path.is_file()
                    || !matches!(
                        path.extension().and_then(|extension| extension.to_str()),
                        Some("yaml" | "yml")
                    )
                {
                    continue;
                }
                let resolved = yaml::resolved_path_string(&path);
                assert!(
                    output.stdout.contains(&resolved),
                    "validated path summary should include {resolved}"
                );
            }
        }
    }

    #[test]
    fn validate_authored_root_rejects_unknown_device_profile_and_omits_plan() {
        let root = copy_authored_catalog();
        let plan_path = rewrite_copied_device_plan(
            &root,
            "device_profile_ref: ayaneo.pocket_s2",
            "device_profile_ref: missing.profile",
        );

        let output = run_authored_root(&root);

        assert_eq!(output.exit_code, 1, "{}", output.stdout);
        assert!(output.stdout.contains("device_profile_not_found"));
        assert!(
            !output
                .stdout
                .contains(&plan_path.to_string_lossy().to_string()),
            "an invalid Device Plan must not appear in the validated-path summary: {}",
            output.stdout
        );
    }

    #[test]
    fn validate_authored_root_rejects_plans_when_profile_catalog_cannot_be_loaded() {
        for profile_failure in ["malformed", "duplicate"] {
            let root = copy_authored_catalog();
            let plan_path = rewrite_copied_device_plan(
                &root,
                "device_profile_ref: ayaneo.pocket_s2",
                "device_profile_ref: missing.profile",
            );
            let profile_path = root.path().join("device_profiles/ayaneo.pocket_s2.yaml");

            match profile_failure {
                "malformed" => fs::write(&profile_path, "schema_version: [\n")
                    .expect("malformed profile should be written"),
                "duplicate" => {
                    let profile = fs::read_to_string(&profile_path)
                        .expect("profile fixture should be readable");
                    fs::write(
                        root.path().join("device_profiles/zz-duplicate.yaml"),
                        profile,
                    )
                    .expect("duplicate profile should be written");
                }
                _ => unreachable!(),
            }

            let (validated_paths, diagnostics) =
                crate::catalog::validate_authored_root(root.path());
            let plan_file = "device_plans/ayaneo.pocket_s2.base.yaml";
            assert!(
                diagnostics.iter().any(|diagnostic| {
                    diagnostic["code"] == "device_profile_catalog_unavailable"
                        && diagnostic["file"] == plan_file
                }),
                "{profile_failure} profile catalog failure must be attached to the affected Device Plan: {diagnostics:#?}"
            );
            for entry in fs::read_dir(root.path().join("device_plans"))
                .expect("Device Plan directory should be readable")
            {
                let plan = entry.expect("Device Plan entry should be readable").path();
                if !matches!(
                    plan.extension().and_then(|extension| extension.to_str()),
                    Some("yaml" | "yml")
                ) {
                    continue;
                }

                let plan_file = plan
                    .strip_prefix(root.path())
                    .expect("Device Plan should be under the authored root")
                    .to_string_lossy();
                assert!(
                    diagnostics.iter().any(|diagnostic| {
                        diagnostic["code"] == "device_profile_catalog_unavailable"
                            && diagnostic["file"] == plan_file.as_ref()
                    }),
                    "every uncheckable Device Plan needs a diagnostic: {diagnostics:#?}"
                );
                assert!(
                    !validated_paths.contains(&yaml::resolved_path_string(&plan)),
                    "uncheckable Device Plan {plan_file} must not appear in validated paths"
                );
            }
            assert!(
                !validated_paths.contains(&yaml::resolved_path_string(&plan_path)),
                "the affected Device Plan must not appear in validated paths"
            );
        }
    }

    #[test]
    fn validate_authored_root_rejects_unknown_selected_recipe() {
        let root = copy_authored_catalog();
        let plan_path = rewrite_copied_device_plan(
            &root,
            "recipe_ref: app.xaniteog.install",
            "recipe_ref: missing.recipe",
        );

        let output = run_authored_root(&root);

        assert_eq!(output.exit_code, 1, "{}", output.stdout);
        assert!(output.stdout.contains("recipe_not_found"));
        assert!(!output
            .stdout
            .contains(&plan_path.to_string_lossy().to_string()));
    }

    #[test]
    fn validate_authored_root_rejects_unknown_recipe_in_override_binding() {
        let root = copy_authored_catalog();
        let plan_path = rewrite_copied_device_plan(
            &root,
            "metadata:",
            "  missing.recipe/xaniteog_apk: fixture.apk\nmetadata:",
        );

        let output = run_authored_root(&root);

        assert_eq!(output.exit_code, 1, "{}", output.stdout);
        assert!(output
            .stdout
            .contains("device_plan_override_unknown_binding"));
        assert!(!output
            .stdout
            .contains(&plan_path.to_string_lossy().to_string()));
    }

    #[test]
    fn validate_authored_root_rejects_unknown_input_in_override_binding() {
        let root = copy_authored_catalog();
        let plan_path = rewrite_copied_device_plan(
            &root,
            "metadata:",
            "  app.xaniteog.install/missing_input: fixture.apk\nmetadata:",
        );

        let output = run_authored_root(&root);

        assert_eq!(output.exit_code, 1, "{}", output.stdout);
        assert!(output
            .stdout
            .contains("device_plan_override_unknown_binding"));
        assert!(!output
            .stdout
            .contains(&plan_path.to_string_lossy().to_string()));
    }

    #[test]
    fn validate_authored_root_reports_semantic_device_plan_errors_by_file() {
        let root = copy_authored_catalog();
        let sample_plan =
            fs::read_to_string(root.path().join("device_plans/ayaneo.pocket_s2.base.yaml"))
                .expect("copied Device Plan should be readable");
        let first_plan = sample_plan
            .replace("ayaneo.pocket_s2.base", "invalid.first")
            .replace(
                "device_profile_ref: ayaneo.pocket_s2",
                "device_profile_ref: missing.profile",
            );
        let second_plan = sample_plan
            .replace("ayaneo.pocket_s2.base", "invalid.second")
            .replace(
                "recipe_ref: app.xaniteog.install",
                "recipe_ref: missing.recipe",
            );
        let first_path = root.path().join("device_plans/a-invalid.yaml");
        let second_path = root.path().join("device_plans/z-invalid.yaml");
        fs::write(&first_path, first_plan).expect("first invalid plan should be written");
        fs::write(&second_path, second_plan).expect("second invalid plan should be written");

        let output = run_authored_root(&root);

        assert_eq!(output.exit_code, 1, "{}", output.stdout);
        let first_diagnostic = output
            .stdout
            .find("device_plans/a-invalid.yaml")
            .expect("first plan diagnostic should identify its file");
        let second_diagnostic = output
            .stdout
            .find("device_plans/z-invalid.yaml")
            .expect("second plan diagnostic should identify its file");
        assert!(first_diagnostic < second_diagnostic);
        assert!(!output
            .stdout
            .contains(&first_path.to_string_lossy().to_string()));
        assert!(!output
            .stdout
            .contains(&second_path.to_string_lossy().to_string()));
    }

    #[test]
    fn validate_authored_root_rejects_malformed_and_duplicate_device_plans() {
        let malformed_root = TempDir::new().expect("temporary authored root should be created");
        let malformed_plans = malformed_root.path().join("device_plans");
        fs::create_dir(&malformed_plans).expect("Device Plan directory should be created");
        fs::write(malformed_plans.join("broken.yaml"), "schema_version: [\n")
            .expect("malformed Device Plan should be written");

        let malformed_output = run_authored_root(&malformed_root);
        assert_eq!(malformed_output.exit_code, 1, "{}", malformed_output.stdout);
        assert!(malformed_output.stdout.contains("authored_data_invalid"));

        let duplicate_root = TempDir::new().expect("temporary authored root should be created");
        let duplicate_plans = duplicate_root.path().join("device_plans");
        fs::create_dir(&duplicate_plans).expect("Device Plan directory should be created");
        let sample_plan = fs::read_to_string(
            Path::new(&repo_authored_root()).join("device_plans/ayaneo.generic.base.yaml"),
        )
        .expect("checked-in Device Plan should be readable");
        fs::write(duplicate_plans.join("first.yaml"), &sample_plan)
            .expect("first duplicate Device Plan should be written");
        fs::write(duplicate_plans.join("second.yaml"), &sample_plan)
            .expect("second duplicate Device Plan should be written");
        fs::write(duplicate_plans.join("third.yaml"), &sample_plan)
            .expect("third duplicate Device Plan should be written");

        let duplicate_output = run_authored_root(&duplicate_root);
        assert_eq!(duplicate_output.exit_code, 1, "{}", duplicate_output.stdout);
        assert!(duplicate_output.stdout.contains("device_plan_id_conflict"));

        let duplicate_result = validate_authored_root(duplicate_root.path());
        let mut conflict_files = duplicate_result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic["code"] == "device_plan_id_conflict")
            .filter_map(|diagnostic| diagnostic["file"].as_str())
            .map(str::to_string)
            .collect::<Vec<_>>();
        conflict_files.sort();
        assert_eq!(
            conflict_files,
            vec![
                "device_plans/first.yaml",
                "device_plans/second.yaml",
                "device_plans/third.yaml",
            ]
        );
        for file_name in ["first.yaml", "second.yaml", "third.yaml"] {
            let path = crate::yaml::resolved_path_string(&duplicate_plans.join(file_name));
            assert!(
                !duplicate_result.validated_paths.contains(&path),
                "conflicting Device Plan should not be validated: {path}"
            );
        }
    }

    #[test]
    fn validate_authored_root_reports_unreadable_model_directories() {
        for (directory, code) in [
            ("device_profiles", "device_profile_catalog_unreadable"),
            ("device_plans", "device_plan_catalog_unreadable"),
        ] {
            let root = TempDir::new().expect("temporary authored root should be created");
            fs::write(root.path().join(directory), "not a directory")
                .expect("unreadable model directory fixture should be written");

            let output = run_authored_root(&root);
            assert_eq!(output.exit_code, 1, "{}", output.stdout);
            assert!(
                output.stdout.contains(code),
                "expected {code} diagnostic, got: {}",
                output.stdout
            );
        }
    }

    #[test]
    fn validate_authored_root_accepts_missing_optional_model_directories() {
        let root = TempDir::new().expect("temporary authored root should be created");
        let output = run_authored_root(&root);

        assert_eq!(output.exit_code, 0, "{}", output.stdout);
        assert!(output.stdout.contains("Errors: 0"));
    }
    use tempfile::TempDir;

    use super::*;
    use crate::device_probe::{CommandOutput, DeviceProbeError};
    use crate::executor::adb::FakeAdbCommandExecutor;

    #[derive(Debug)]
    struct FakeProbeRunner {
        calls: RefCell<Vec<Vec<String>>>,
    }

    impl CommandRunner for FakeProbeRunner {
        fn run(&self, argv: &[String]) -> Result<CommandOutput, DeviceProbeError> {
            self.calls.borrow_mut().push(argv.to_vec());
            Ok(CommandOutput {
                status_code: Some(0),
                stdout: "[ro.product.manufacturer]: [AYANEO]\n[ro.product.brand]: [AYANEO]\n[ro.product.model]: [AYANEO Pocket S mini]\n[ro.build.version.release]: [13]\n[ro.build.version.sdk]: [33]\n".to_string(),
                stderr: String::new(),
            })
        }
    }

    fn repo_authored_root() -> String {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("authored")
            .canonicalize()
            .expect("repo authored root should resolve")
            .to_string_lossy()
            .into_owned()
    }

    fn copy_authored_catalog() -> TempDir {
        let root = TempDir::new().expect("temporary authored root should be created");
        let source_root = PathBuf::from(repo_authored_root());
        for directory in ["apps", "recipes", "device_profiles", "device_plans"] {
            let source_directory = source_root.join(directory);
            let destination_directory = root.path().join(directory);
            fs::create_dir_all(&destination_directory)
                .expect("authored catalog directory should be created");
            for entry in fs::read_dir(&source_directory)
                .expect("checked-in authored catalog directory should be readable")
            {
                let source = entry
                    .expect("checked-in authored catalog entry should be readable")
                    .path();
                if source.is_file() {
                    let destination = destination_directory.join(
                        source
                            .file_name()
                            .expect("authored catalog file should have a name"),
                    );
                    fs::copy(source, destination).expect("authored catalog file should be copied");
                }
            }
        }
        root
    }

    fn rewrite_copied_device_plan(root: &TempDir, before: &str, after: &str) -> PathBuf {
        let path = root.path().join("device_plans/ayaneo.pocket_s2.base.yaml");
        let plan = fs::read_to_string(&path).expect("copied Device Plan should be readable");
        let rewritten = plan.replace(before, after);
        assert_ne!(rewritten, plan, "the Device Plan fixture should be updated");
        fs::write(&path, rewritten).expect("mutated Device Plan should be written");
        path
    }

    fn add_synthetic_recommendation(root: &TempDir) {
        let template_directory = root.path().join("apps/retroarch");
        fs::create_dir_all(&template_directory).unwrap();
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../authored/apps/retroarch/default.cfg"),
            template_directory.join("default.cfg"),
        )
        .unwrap();
        let path = root.path().join("device_plans/ayaneo.pocket_s2.base.yaml");
        let mut plan = fs::read_to_string(&path).unwrap();
        plan.push_str("\nrecommendations:\n  - recipe_ref: app.retroarch.provision\n    property_id: video_threaded\n    tier: exact_model\n    matcher: Pocket S2\n    value: true\n  - recipe_ref: app.retroarch.provision\n    property_id: video_threaded\n    tier: generic\n    value: false\n");
        fs::write(path, plan).unwrap();
    }

    fn add_brand_only_recommendation(root: &TempDir) {
        let path = root.path().join("device_plans/ayaneo.pocket_s2.base.yaml");
        let mut plan = fs::read_to_string(&path).unwrap();
        plan.push_str("\nrecommendations:\n  - recipe_ref: app.retroarch.provision\n    property_id: video_threaded\n    tier: brand\n    matcher: AYANEO\n    value: true\n  - recipe_ref: app.retroarch.provision\n    property_id: video_threaded\n    tier: generic\n    value: false\n");
        fs::write(path, plan).unwrap();
        let template_directory = root.path().join("apps/retroarch");
        fs::create_dir_all(&template_directory).unwrap();
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../authored/apps/retroarch/default.cfg"),
            template_directory.join("default.cfg"),
        )
        .unwrap();
    }

    fn set_profile_capability(root: &TempDir, capability: &str, enabled: bool) {
        let path = root.path().join("device_profiles/ayaneo.pocket_s2.yaml");
        let profile = fs::read_to_string(&path).unwrap();
        let updated = profile.replace(
            &format!("  {capability}: {}", !enabled),
            &format!("  {capability}: {enabled}"),
        );
        fs::write(path, updated).unwrap();
    }

    fn make_recommendations_profile_compatible(root: &TempDir) {
        for capability in [
            "apk_install",
            "shared_storage_write",
            "shell_command",
            "app_data_write",
        ] {
            set_profile_capability(root, capability, true);
        }
    }

    fn add_synthetic_compatible_recipe(root: &TempDir) {
        fs::write(
            root.path().join("recipes/synthetic.compatible.yaml"),
            "schema_version: 1\nkind: recipe\nid: synthetic.compatible\nname: Synthetic compatible Recipe\nsteps:\n  - id: wait\n    type: wait\n    name: Wait\n    user_toggleable: false\n    dependencies: []\n    constraints:\n      capabilities: []\n      conflicts_with: []\n    skip_if: []\n    params:\n      duration_ms: 1\n    verify: []\n",
        )
        .unwrap();
        let path = root.path().join("device_plans/ayaneo.pocket_s2.base.yaml");
        let plan = fs::read_to_string(&path)
            .unwrap()
            .replace("selected_by_default: true", "selected_by_default: false")
            .replace(
                "defaults:\n",
                "  - recipe_ref: synthetic.compatible\n    selected_by_default: true\ndefaults:\n",
            );
        fs::write(path, plan).unwrap();
    }

    fn recommendations_args(root: &TempDir, extra: &[&str]) -> Vec<String> {
        let mut args = vec![
            "recommendations".to_string(),
            "--authored-root".to_string(),
            root.path().to_string_lossy().into_owned(),
            "--profile".to_string(),
            "ayaneo.pocket_s2".to_string(),
            "--device-plan".to_string(),
            "ayaneo.pocket_s2.base".to_string(),
            "--manufacturer".to_string(),
            "AYANEO".to_string(),
            "--brand".to_string(),
            "AYANEO".to_string(),
            "--model".to_string(),
            "Pocket S2".to_string(),
            "--android-version".to_string(),
            "14".to_string(),
            "--android-api-level".to_string(),
            "34".to_string(),
        ];
        args.extend(extra.iter().map(|value| value.to_string()));
        args
    }

    #[test]
    fn recommendations_normal_dispatch_returns_read_only_projection_and_restore() {
        let root = copy_authored_catalog();
        make_recommendations_profile_compatible(&root);
        add_synthetic_recommendation(&root);
        let before = fs::read(root.path().join("device_plans/ayaneo.pocket_s2.base.yaml")).unwrap();
        let output = crate::run_with_args_and_input(
            &recommendations_args(
                &root,
                &["--override", "app.retroarch.provision/video_threaded=false"],
            ),
            "",
        );
        assert_eq!(output.exit_code, 0, "{}", output.stderr);
        let result: JsonValue = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(result["readOnly"], true);
        assert_eq!(result["operationalAuthority"], false);
        assert_eq!(result["recommendations"][0]["value"], false);
        assert_eq!(
            result["recommendations"][0]["source"]["tier"],
            "exact_model"
        );
        assert!(result["recommendations"][0]["destination"]["path"].is_array());

        let restored = crate::run_with_args_and_input(
            &recommendations_args(
                &root,
                &[
                    "--override",
                    "app.retroarch.provision/video_threaded=false",
                    "--restore",
                    "app.retroarch.provision/video_threaded",
                ],
            ),
            "",
        );
        assert_eq!(restored.exit_code, 0, "{}", restored.stderr);
        let restored: JsonValue = serde_json::from_str(&restored.stdout).unwrap();
        assert_eq!(restored["recommendations"][0]["value"], true);
        assert_eq!(
            fs::read(root.path().join("device_plans/ayaneo.pocket_s2.base.yaml")).unwrap(),
            before
        );
    }

    #[test]
    fn recommendations_explicit_profile_choice_resolves_planless_candidate_without_device_access() {
        let root = copy_authored_catalog();
        make_recommendations_profile_compatible(&root);
        add_synthetic_recommendation(&root);
        let source =
            fs::read_to_string(root.path().join("device_profiles/ayaneo.pocket_s2.yaml")).unwrap();
        let planless = source
            .replace("ayaneo.pocket_s2", "synthetic.planless")
            .replace("AYANEO Pocket S2", "Synthetic planless profile");
        fs::write(
            root.path().join("device_profiles/synthetic.planless.yaml"),
            planless,
        )
        .unwrap();
        let before = root.path().join("device_profiles/synthetic.planless.yaml");
        let bytes_before = fs::read(&before).unwrap();
        let output = crate::run_with_args_and_input(&recommendations_args(&root, &[]), "");
        assert_eq!(output.exit_code, 0, "{}", output.stderr);
        let projection: JsonValue = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(projection["profileId"], "ayaneo.pocket_s2");
        assert_eq!(projection["operationalAuthority"], false);
        assert_eq!(projection["recommendations"][0]["value"], true);
        assert_eq!(fs::read(before).unwrap(), bytes_before);
        assert!(!output.stdout.contains("serial"));
    }

    #[test]
    fn recommendations_explicit_choice_ignores_unrelated_incomplete_profile() {
        let root = copy_authored_catalog();
        make_recommendations_profile_compatible(&root);
        add_synthetic_recommendation(&root);

        let selected_path = root.path().join("device_profiles/ayaneo.pocket_s2.yaml");
        let original = fs::read_to_string(&selected_path).unwrap();
        let selected = original.replace("  brand_contains:\n    - AYANEO\n", "");
        fs::write(selected_path, selected).unwrap();
        let incomplete = original
            .replace("ayaneo.pocket_s2", "synthetic.incomplete")
            .replace("AYANEO Pocket S2", "Synthetic incomplete competitor");
        fs::write(
            root.path()
                .join("device_profiles/synthetic.incomplete.yaml"),
            incomplete,
        )
        .unwrap();

        let mut args = recommendations_args(&root, &[]);
        let brand_option = args.iter().position(|value| value == "--brand").unwrap();
        args.drain(brand_option..=brand_option + 1);
        let snapshot = crate::catalog_source::CatalogSnapshot::legacy_local(root.path()).unwrap();
        let facts = crate::device_probe::DetectedDeviceFacts {
            manufacturer: Some("AYANEO".into()),
            model: Some("Pocket S2".into()),
            android_version: Some(14),
            ..Default::default()
        };
        let matched = crate::device_profile_resolution::match_device(&snapshot, &facts).unwrap();
        assert_eq!(matched["resolutionStatus"], "incomplete");
        assert_eq!(
            matched["profiles"]
                .as_array()
                .unwrap()
                .iter()
                .find(|profile| profile["profileId"] == "ayaneo.pocket_s2")
                .unwrap()["eligibility"],
            "eligible"
        );

        let output = crate::run_with_args_and_input(&args, "");
        assert_eq!(output.exit_code, 0, "{}", output.stderr);
        let projection: JsonValue = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(projection["profileId"], "ayaneo.pocket_s2");
        assert_eq!(projection["recommendations"][0]["value"], true);
    }

    #[test]
    fn recommendations_dispatch_has_help_and_rejects_adb_or_output_options() {
        let help = crate::run_with_args_and_input(&["recommendations".into(), "--help".into()], "");
        assert_eq!(help.exit_code, 0);
        assert!(help.stdout.contains("read-only"));
        for forbidden in ["--adb", "--serial", "--output"] {
            let output =
                crate::run_with_args_and_input(&["recommendations".into(), forbidden.into()], "");
            assert_eq!(output.exit_code, 2);
        }
    }

    #[test]
    fn recommendations_rejects_ineligible_facts_and_profile_plan_mismatch() {
        let root = copy_authored_catalog();
        let mut ineligible = recommendations_args(&root, &[]);
        let version_index = ineligible.iter().position(|value| value == "14").unwrap();
        ineligible[version_index] = "13".into();
        let output = crate::run_with_args_and_input(&ineligible, "");
        assert_eq!(output.exit_code, 1);
        assert!(output.stderr.contains("recommendation_profile_ineligible"));

        let mut mismatch = recommendations_args(&root, &[]);
        let plan_index = mismatch
            .iter()
            .position(|value| value == "ayaneo.pocket_s2.base")
            .unwrap();
        mismatch[plan_index] = "konkr.pocket_advance.base".into();
        let output = crate::run_with_args_and_input(&mismatch, "");
        assert_eq!(output.exit_code, 1);
        assert!(output
            .stderr
            .contains("recommendation_plan_profile_mismatch"));
    }

    #[test]
    fn recommendations_do_not_infer_brand_from_manufacturer() {
        let root = copy_authored_catalog();
        add_brand_only_recommendation(&root);
        make_recommendations_profile_compatible(&root);
        fs::remove_file(root.path().join("device_profiles/ayaneo.pocket_s2.yaml")).unwrap();
        let profile_path = root.path().join("device_profiles/synthetic.brandless.yaml");
        let profile = "schema_version: 1\nkind: device_profile\nid: synthetic.brandless\nname: Synthetic Brandless\nmatch:\n  manufacturer_contains: [AYANEO]\n  model_patterns: ['Pocket S2']\n  android_version:\n    min: 14\ncapability_defaults:\n  adb_available: true\n  apk_install: false\n  shared_storage_write: false\n  app_launch: true\n  shell_command: false\n  package_remove_for_user: false\n  root_shell: false\n  app_data_write: false\n";
        let profile = profile
            .replace("apk_install: false", "apk_install: true")
            .replace("shared_storage_write: false", "shared_storage_write: true")
            .replace("shell_command: false", "shell_command: true")
            .replace("app_data_write: false", "app_data_write: true");
        fs::write(profile_path, profile).unwrap();
        let plan_path = root.path().join("device_plans/ayaneo.pocket_s2.base.yaml");
        let plan = fs::read_to_string(&plan_path)
            .unwrap()
            .replace("ayaneo.pocket_s2.base", "synthetic.brandless.base")
            .replace(
                "device_profile_ref: ayaneo.pocket_s2",
                "device_profile_ref: synthetic.brandless",
            );
        fs::write(plan_path, plan).unwrap();
        let mut args = recommendations_args(&root, &[]);
        let brand_option = args.iter().position(|value| value == "--brand").unwrap();
        args.drain(brand_option..=brand_option + 1);
        let profile_index = args
            .iter()
            .position(|value| value == "ayaneo.pocket_s2")
            .unwrap();
        args[profile_index] = "synthetic.brandless".into();
        let plan_index = args
            .iter()
            .position(|value| value == "ayaneo.pocket_s2.base")
            .unwrap();
        args[plan_index] = "synthetic.brandless.base".into();
        let output = crate::run_with_args_and_input(&args, "");
        assert_eq!(output.exit_code, 0, "{}", output.stderr);
        let result: JsonValue = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(result["recommendations"][0]["value"], false);
        assert_eq!(result["recommendations"][0]["source"]["tier"], "generic");
    }

    #[test]
    fn recommendations_reject_plan_recipe_with_unavailable_required_capability() {
        let root = copy_authored_catalog();
        make_recommendations_profile_compatible(&root);
        add_synthetic_recommendation(&root);
        let recipe_path = root.path().join("recipes/app.retroarch.provision.yaml");
        let recipe = fs::read_to_string(&recipe_path).unwrap();
        let incompatible = recipe.replacen("capabilities: []", "capabilities: [root_shell]", 1);
        assert_ne!(incompatible, recipe);
        fs::write(recipe_path, incompatible).unwrap();
        let output = crate::run_with_args_and_input(&recommendations_args(&root, &[]), "");
        assert_eq!(output.exit_code, 1);
        assert!(output.stderr.contains("recommendation_plan_incompatible"));
    }

    #[test]
    fn recommendations_reject_override_and_restore_for_inactive_recipe_destination() {
        let root = copy_authored_catalog();
        make_recommendations_profile_compatible(&root);
        add_synthetic_recommendation(&root);
        add_synthetic_compatible_recipe(&root);
        for operation in [
            ["--override", "app.retroarch.provision/video_threaded=false"],
            ["--restore", "app.retroarch.provision/video_threaded"],
        ] {
            let output =
                crate::run_with_args_and_input(&recommendations_args(&root, &operation), "");
            assert_eq!(output.exit_code, 1);
            assert!(
                output.stderr.contains("recommendation_override_inactive")
                    || output.stderr.contains("recommendation_restore_inactive"),
                "{}",
                output.stderr
            );
        }
    }

    fn run_authored_root(root: &TempDir) -> ProcessOutput {
        run_validate(&[
            "--authored-root".to_string(),
            root.path().to_string_lossy().into_owned(),
        ])
    }

    fn input_value(id: &str, path: &Path) -> Value {
        json!({
            "id": id,
            "value": {
                "type": "file_path",
                "value": path,
                "location": "host"
            }
        })
    }

    fn write_apply_plan(temp: &TempDir, inputs: Vec<Value>, source: Value) -> PathBuf {
        let plan_path = temp.path().join("plan.yaml");
        let plan = json!({
            "schema_version": 1,
            "kind": "execution_plan",
            "id": "plan.local-input-admission",
            "source": {
                "device_profile_ref": "example.profile",
                "device_plan_ref": "example.plan",
                "selected_recipe_refs": ["example.recipe"],
                "expanded_recipe_refs": ["example.recipe"]
            },
            "device_context": {
                "manufacturer": "Example",
                "model": "Example",
                "android_version": 13,
                "android_api_level": 33,
                "device_tags": []
            },
            "runtime_capabilities": {
                "adb_available": true,
                "apk_install": true,
                "shared_storage_write": true,
                "app_launch": true,
                "shell_command": true,
                "package_remove_for_user": false,
                "root_shell": true,
                "app_data_write": true
            },
            "inputs": inputs,
            "artifacts": [{
                "id": "example.recipe/resource",
                "type": "remote_file",
                "source": source,
                "cache": "default",
                "app_provenance": {
                    "app_id": "example-app",
                    "artifact_id": "configuration",
                    "kind": "file"
                }
            }],
            "steps": []
        });
        fs::write(
            &plan_path,
            serde_yaml::to_string(&plan).expect("apply plan should serialize as YAML"),
        )
        .expect("apply plan should be written");
        plan_path
    }

    fn local_input_apply_plan(temp: &TempDir, input_ids: &[&str], binding_id: &str) -> PathBuf {
        let source_path = temp.path().join("user-config.cfg");
        fs::write(&source_path, b"user-provided configuration")
            .expect("user-provided input should be written");
        let inputs = input_ids
            .iter()
            .map(|input_id| input_value(input_id, &source_path))
            .collect();
        write_apply_plan(
            temp,
            inputs,
            json!({ "kind": "local_input", "input_id": binding_id }),
        )
    }

    /// Write an apply plan whose local-input artifact binds to an explicit host
    /// file, so a test can point admission at a missing, unreadable, or
    /// out-of-sandbox source.
    fn local_input_apply_plan_with_source(
        temp: &TempDir,
        binding_id: &str,
        source_path: &Path,
    ) -> PathBuf {
        write_apply_plan(
            temp,
            vec![input_value(binding_id, source_path)],
            json!({ "kind": "local_input", "input_id": binding_id }),
        )
    }

    #[test]
    fn apply_plan_parser_retains_and_executes_step_local_permission_authority() {
        let plan_value = json!({
            "id": "plan.permission-parser",
            "source": {
                "device_profile_ref": "profile.example",
                "device_plan_ref": "plan.example",
                "selected_recipe_refs": ["recipe.example"],
                "expanded_recipe_refs": ["recipe.example"]
            },
            "apps": [{
                "id": "retroarch",
                "name": "RetroArch",
                "package_id": "com.retroarch.aarch64"
            }],
            "device_context": {
                "manufacturer": "Example",
                "model": "Example",
                "android_version": 15,
                "android_api_level": 35,
                "device_tags": []
            },
            "runtime_capabilities": {
                "adb_available": true,
                "apk_install": false,
                "shared_storage_write": false,
                "app_launch": false,
                "shell_command": true,
                "package_remove_for_user": false,
                "root_shell": false,
                "app_data_write": false
            },
            "inputs": [],
            "artifacts": [],
            "steps": [{
                "id": "recipe.example/grant",
                "recipe_ref": "recipe.example",
                "app_id": "retroarch",
                "type": "grant_permissions",
                "name": "Grant baseline permissions",
                "dependencies": [],
                "constraints": {
                    "capabilities": ["shell_command"],
                    "conflicts_with": []
                },
                "permission_plan": {
                    "permission_set": "baseline",
                    "on_failure": "warn",
                    "actions": [
                        {
                            "kind": "runtime_permission",
                            "package_name": "com.retroarch.aarch64",
                            "permission": "android.permission.CAMERA",
                            "applicability": {"status": "applicable"}
                        },
                        {
                            "kind": "app_op",
                            "package_name": "com.retroarch.aarch64",
                            "op": "MANAGE_EXTERNAL_STORAGE",
                            "mode": "allow",
                            "android_api_max": 34,
                            "applicability": {
                                "status": "not_applicable",
                                "reason": {
                                    "reason": "android_api_above_maximum",
                                    "actual": 35,
                                    "maximum": 34
                                }
                            }
                        }
                    ]
                },
                "params": {},
                "skip_if": [],
                "verify": []
            }],
            "schema_version": 1,
            "kind": "execution_plan"
        });

        let plan = parse_execution_plan_json(&plan_value).expect("plan should parse");
        assert_eq!(
            serde_json::to_value(&plan).unwrap()["steps"][0]["permission_plan"],
            plan_value["steps"][0]["permission_plan"]
        );

        let mut runner = ExecutorRunner::new(ExecutorAdapters::default());
        let result = runner.run(&plan);

        assert!(result.success);
        assert_eq!(
            result.steps[0].outputs["permission_results"].value["actions"][0]["status"],
            "executed"
        );
        assert_eq!(
            result.steps[0].outputs["permission_results"].value["actions"][1]["status"],
            "not_applicable"
        );
        assert_eq!(runner.adapters().device().commands().len(), 1);
        assert_eq!(
            runner.adapters().device().commands()[0][0],
            "permission_operation"
        );
    }

    #[test]
    fn canonical_plan_dispatches_to_rust_planner() {
        let output = run_plan_with_adb_runner(
            &[
                "--authored-root".to_string(),
                repo_authored_root(),
                "--device-plan".to_string(),
                "ayaneo.pocket_s_mini.base".to_string(),
                "--adb".to_string(),
                "fixture-adb".to_string(),
            ],
            &FakeProbeRunner {
                calls: RefCell::new(Vec::new()),
            },
        );

        assert_eq!(output.exit_code, 0, "stderr: {}", output.stderr);
        assert!(output.stdout.starts_with("Planning status: success\n"));
        assert!(output.stdout.contains("Execution plan:"));
    }

    #[test]
    fn canonical_plan_live_probe_forwards_exact_adb_and_serial() {
        let runner = FakeProbeRunner {
            calls: RefCell::new(Vec::new()),
        };
        let output = run_plan_with_adb_runner(
            &[
                "--authored-root".to_string(),
                repo_authored_root(),
                "--device-plan".to_string(),
                "ayaneo.pocket_s_mini.base".to_string(),
                "--adb".to_string(),
                "/opt/android/adb".to_string(),
                "--serial".to_string(),
                "emulator-5554".to_string(),
            ],
            &runner,
        );

        assert_eq!(output.exit_code, 0, "stderr: {}", output.stderr);
        assert_eq!(
            runner.calls.into_inner(),
            vec![vec![
                "/opt/android/adb".to_string(),
                "-s".to_string(),
                "emulator-5554".to_string(),
                "shell".to_string(),
                "getprop".to_string(),
            ]]
        );
    }

    #[test]
    fn runtime_recipe_override_cli_preserves_absent_present_and_explicit_empty_states() {
        let base = vec!["--device-plan".to_string(), "test.plan".to_string()];
        let inherited = parse_plan_args(&base).unwrap();
        assert!(inherited.recipes.is_empty());
        assert!(!inherited.clear_recipes);
        assert_eq!(planning_request(&inherited).unwrap().selected_recipes, None);

        let recipes = parse_plan_args(&[
            base[0].clone(),
            base[1].clone(),
            "--recipe".to_string(),
            "feature.one".to_string(),
            "--recipe".to_string(),
            "feature.two".to_string(),
        ])
        .unwrap();
        assert_eq!(
            planning_request(&recipes).unwrap().selected_recipes,
            Some(vec!["feature.one".to_string(), "feature.two".to_string()])
        );

        let cleared = parse_plan_args(&[
            base[0].clone(),
            base[1].clone(),
            "--clear-recipes".to_string(),
        ])
        .unwrap();
        assert_eq!(
            planning_request(&cleared).unwrap().selected_recipes,
            Some(Vec::new())
        );

        let conflict = parse_plan_args(&[
            base[0].clone(),
            base[1].clone(),
            "--clear-recipes".to_string(),
            "--recipe".to_string(),
            "feature.one".to_string(),
        ])
        .unwrap_err();
        assert_eq!(conflict.exit_code, 2);
        assert!(conflict
            .stderr
            .contains("--clear-recipes cannot be combined with --recipe"));
        assert!(plan_usage().contains("--clear-recipes"));
    }

    #[test]
    fn runtime_bind_cli_rejects_duplicates_and_uses_json_or_string_values() {
        let parsed = parse_plan_bindings(&[
            "feature.example/extensions=[\"zip\",\"7z\"]".to_string(),
            "feature.copy_roms/destination=/sdcard/ROMs".to_string(),
            "feature.example/enabled=true".to_string(),
        ])
        .unwrap();
        assert_eq!(parsed["feature.example/extensions"], json!(["zip", "7z"]));
        assert_eq!(
            parsed["feature.copy_roms/destination"],
            json!("/sdcard/ROMs")
        );
        assert_eq!(parsed["feature.example/enabled"], json!(true));

        let duplicate = parse_plan_bindings(&[
            "feature.copy_roms/policy=merge".to_string(),
            "feature.copy_roms/policy=sync".to_string(),
        ])
        .unwrap_err();
        assert_eq!(duplicate.exit_code, 2);
        assert!(duplicate.stderr.contains("Duplicate --bind key"));
        assert!(!duplicate.stderr.contains("[\"merge\",\"sync\"]"));
    }

    #[test]
    fn canonical_plan_loads_saved_configuration_and_honors_request_overrides() {
        let temp = TempDir::new().expect("configuration root should be created");
        let configuration_root = temp.path().join("configurations");
        fs::create_dir_all(&configuration_root).unwrap();
        let authored_root = repo_authored_root();
        crate::user_configuration_document::UserConfigurationDocument::create(
            configuration_root.join("saved.default.yaml"),
            "saved.default",
            "Saved default",
            "ayaneo.pocket_s_mini.base",
            vec!["feature.copy_roms".to_string()],
            Default::default(),
            Some(&authored_root),
        )
        .expect("current saved setup should be authored through the V3 writer");
        let output = run_plan_with_adb_runner(
            &[
                "--authored-root".to_string(),
                authored_root,
                "--configuration-root".to_string(),
                configuration_root.to_string_lossy().to_string(),
                "--user-configuration".to_string(),
                "saved.default".to_string(),
                "--device-plan".to_string(),
                "ayaneo.pocket_s_mini.base".to_string(),
                "--recipe".to_string(),
                "app.obtainium.install".to_string(),
            ],
            &FakeProbeRunner {
                calls: RefCell::new(Vec::new()),
            },
        );

        assert_eq!(output.exit_code, 0, "{}", output.stderr);
        assert!(output.stdout.contains("Planning status: success"));
    }

    #[test]
    fn real_apply_fails_closed_without_constructing_a_device() {
        let temp = TempDir::new().expect("temp dir should be created");
        let plan_path = temp.path().join("plan.yaml");
        fs::write(
            &plan_path,
            r#"schema_version: 1
kind: execution_plan
id: plan.real.apply
source:
  device_profile_ref: example.profile
  device_plan_ref: example.plan
  selected_recipe_refs: [example.recipe]
  expanded_recipe_refs: [example.recipe]
apps:
- id: example.app
  name: Example App
  package_id: com.example.app
device_context:
  manufacturer: Example
  model: Example
  android_version: 13
  android_api_level: 33
  device_tags: []
runtime_capabilities:
  adb_available: true
  apk_install: true
  shared_storage_write: true
  app_launch: true
  shell_command: true
  package_remove_for_user: false
  root_shell: true
  app_data_write: true
inputs: []
artifacts: []
steps:
- id: example.recipe/stop
  recipe_ref: example.recipe
  app_id: example.app
  type: force_stop_app
  name: Stop
  dependencies: []
  constraints: {capabilities: [], conflicts_with: []}
  params:
    package_name: {value: com.example.app}
  skip_if: []
  verify: []
"#,
        )
        .expect("plan should be written");

        let factory_calls = Cell::new(0);
        let output = run_apply_with_real_device_factory(
            &[
                "--plan-file".to_string(),
                plan_path.to_string_lossy().into_owned(),
                "--adb".to_string(),
                "/opt/android/adb".to_string(),
                "--serial".to_string(),
                "device-123".to_string(),
            ],
            |adb, serial| {
                factory_calls.set(factory_calls.get() + 1);
                RealAdbDevice::with_executor(
                    adb,
                    serial.as_deref(),
                    FakeAdbCommandExecutor::default(),
                )
            },
        );

        assert_eq!(output.exit_code, 1);
        assert!(output.stdout.is_empty());
        assert!(output.stderr.contains("real apply remains disabled"));
        assert_eq!(factory_calls.get(), 0);
    }

    #[test]
    fn dry_run_apply_rejects_cross_recipe_local_input_binding() {
        let temp = TempDir::new().expect("apply temp dir should be created");
        let plan_path = local_input_apply_plan(
            &temp,
            &["other.recipe/user_config"],
            "other.recipe/user_config",
        );
        let output = run_apply_with_real_device_factory(
            &[
                "--plan-file".to_string(),
                plan_path.to_string_lossy().into_owned(),
                "--dry-run".to_string(),
            ],
            |adb, serial| {
                RealAdbDevice::with_executor(
                    adb,
                    serial.as_deref(),
                    FakeAdbCommandExecutor::default(),
                )
            },
        );

        assert_eq!(output.exit_code, 1);
        assert!(output.stderr.contains("app_artifact_input_binding_invalid"));
        assert!(!output.stderr.contains("other.recipe"));
        assert!(!output.stderr.contains("user-config.cfg"));
    }

    #[test]
    fn real_apply_rejects_cross_recipe_local_input_before_constructing_device() {
        let temp = TempDir::new().expect("apply temp dir should be created");
        let plan_path = local_input_apply_plan(
            &temp,
            &["other.recipe/user_config"],
            "other.recipe/user_config",
        );
        let factory_calls = Cell::new(0);
        let output = run_apply_with_real_device_factory(
            &[
                "--plan-file".to_string(),
                plan_path.to_string_lossy().into_owned(),
            ],
            |adb, serial| {
                factory_calls.set(factory_calls.get() + 1);
                RealAdbDevice::with_executor(
                    adb,
                    serial.as_deref(),
                    FakeAdbCommandExecutor::default(),
                )
            },
        );

        assert_eq!(output.exit_code, 1);
        assert!(output.stderr.contains("app_artifact_input_binding_invalid"));
        assert!(!output.stderr.contains("other.recipe"));
        assert!(!output.stderr.contains("user-config.cfg"));
        assert_eq!(factory_calls.get(), 0);
    }

    #[test]
    fn apply_rejects_missing_or_duplicate_local_input_ids() {
        let temp = TempDir::new().expect("apply temp dir should be created");
        for inputs in [
            Vec::new(),
            vec!["example.recipe/user_config", "example.recipe/user_config"],
        ] {
            let plan_path = local_input_apply_plan(&temp, &inputs, "example.recipe/user_config");
            let output = run_apply_with_real_device_factory(
                &[
                    "--plan-file".to_string(),
                    plan_path.to_string_lossy().into_owned(),
                    "--dry-run".to_string(),
                ],
                |adb, serial| {
                    RealAdbDevice::with_executor(
                        adb,
                        serial.as_deref(),
                        FakeAdbCommandExecutor::default(),
                    )
                },
            );

            assert_eq!(output.exit_code, 1);
            assert!(output.stderr.contains("app_artifact_input_binding_invalid"));
            assert!(!output.stderr.contains("user-config.cfg"));
        }
    }

    #[test]
    fn real_apply_rejects_missing_local_input_before_constructing_device() {
        let temp = TempDir::new().expect("apply temp dir should be created");
        let source_path = temp.path().join("absent.cfg");
        let plan_path =
            local_input_apply_plan_with_source(&temp, "example.recipe/user_config", &source_path);
        let factory_calls = Cell::new(0);
        let output = run_apply_with_real_device_factory(
            &[
                "--plan-file".to_string(),
                plan_path.to_string_lossy().into_owned(),
            ],
            |adb, serial| {
                factory_calls.set(factory_calls.get() + 1);
                RealAdbDevice::with_executor(
                    adb,
                    serial.as_deref(),
                    FakeAdbCommandExecutor::default(),
                )
            },
        );

        assert_eq!(output.exit_code, 1);
        assert!(output.stderr.contains("artifact_source_not_found"));
        assert!(!output.stderr.contains("absent.cfg"));
        assert_eq!(factory_calls.get(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn real_apply_rejects_unreadable_local_input_before_constructing_device() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new().expect("apply temp dir should be created");
        let source_path = temp.path().join("unreadable.cfg");
        fs::write(&source_path, b"user-provided configuration")
            .expect("user-provided input should be written");
        fs::set_permissions(&source_path, fs::Permissions::from_mode(0o000))
            .expect("user-provided input permissions should be set");
        let plan_path =
            local_input_apply_plan_with_source(&temp, "example.recipe/user_config", &source_path);
        let factory_calls = Cell::new(0);
        let output = run_apply_with_real_device_factory(
            &[
                "--plan-file".to_string(),
                plan_path.to_string_lossy().into_owned(),
            ],
            |adb, serial| {
                factory_calls.set(factory_calls.get() + 1);
                RealAdbDevice::with_executor(
                    adb,
                    serial.as_deref(),
                    FakeAdbCommandExecutor::default(),
                )
            },
        );

        assert_eq!(output.exit_code, 1);
        assert!(output.stderr.contains("artifact_source_unreadable"));
        assert!(!output.stderr.contains("unreadable.cfg"));
        assert_eq!(factory_calls.get(), 0);
    }

    #[test]
    fn apply_accepts_same_recipe_user_file_and_generic_remote_file_inputs() {
        let temp = TempDir::new().expect("apply temp dir should be created");
        let source_path = temp.path().join("user-config.cfg");
        fs::write(&source_path, b"user-provided configuration")
            .expect("user-provided input should be written");
        let local_plan = write_apply_plan(
            &temp,
            vec![input_value("example.recipe/user_config", &source_path)],
            json!({
                "kind": "local_input",
                "input_id": "example.recipe/user_config"
            }),
        );
        let local_output = run_apply_with_real_device_factory(
            &[
                "--plan-file".to_string(),
                local_plan.to_string_lossy().into_owned(),
                "--dry-run".to_string(),
            ],
            |adb, serial| {
                RealAdbDevice::with_executor(
                    adb,
                    serial.as_deref(),
                    FakeAdbCommandExecutor::default(),
                )
            },
        );
        assert_eq!(local_output.exit_code, 0, "{}", local_output.stderr);

        let generic_remote_plan = write_apply_plan(
            &temp,
            vec![input_value("example.recipe/unrelated_input", &source_path)],
            json!({
                "kind": "remote_file",
                "url": "https://example.com/configuration.cfg"
            }),
        );
        let generic_remote_output = run_apply_with_real_device_factory(
            &[
                "--plan-file".to_string(),
                generic_remote_plan.to_string_lossy().into_owned(),
                "--dry-run".to_string(),
            ],
            |adb, serial| {
                RealAdbDevice::with_executor(
                    adb,
                    serial.as_deref(),
                    FakeAdbCommandExecutor::default(),
                )
            },
        );
        assert_eq!(
            generic_remote_output.exit_code, 0,
            "{}",
            generic_remote_output.stderr
        );
    }
}
