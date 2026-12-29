//! Declarative execution-plan emission for authored recipes.
//!
//! This module builds `PlanningResult` and `ExecutionPlan` values without
//! exposing protocol requests, running executor operations, probing devices, or
//! mutating authored files.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Map;
use serde_json::{json, Value};

use crate::authored_models::{AppDefinitionV1, AppOpMode};
use crate::catalog_source::CatalogIdentity;
use crate::executor::copy_commit::ExecutionCopyCommitSnapshot;
use crate::model::{OrderedMap, ParamValue, Recipe, RecipeArtifact, Step, StepConstraints};
#[cfg(test)]
use crate::planner_device_plan;
use crate::runtime_refs::{
    artifact_field_value_type, input_value_type, parse_reference, RuntimeRef,
};
use crate::step_specs;
use crate::yaml;

mod app_authority;
mod app_permissions;
mod app_targets;

pub(crate) use app_authority::validate_recipe_app_authority;

/// Validate device-independent authored step contracts for one loaded Recipe.
///
/// Every authored step is checked, including steps that device capability
/// selection might exclude during planning. Catalog callers combine these
/// diagnostics with loaded-Recipe and App authority validation; this adapter
/// neither resolves device applicability nor emits an execution plan.
pub(crate) fn validate_recipe_static_contracts(recipe: &Recipe) -> Vec<PlannerMessage> {
    let recipes = HashMap::from([(recipe.id.clone(), recipe.clone())]);
    let steps = recipe
        .steps
        .iter()
        .map(|step| {
            (
                make_execution_step_id(&recipe.id, &step.id),
                recipe.id.clone(),
                step.clone(),
            )
        })
        .collect::<Vec<_>>();
    let mut errors = validate_artifact_selections(&recipes, &steps);
    errors.extend(validate_step_param_contracts(&recipes, &steps));
    // App-aware permission contracts overlap the emitted-step parameter pass.
    // Retain their additional checks without reporting identical errors twice.
    for error in app_permissions::validate_app_permission_step_contracts(
        &recipes,
        std::slice::from_ref(&recipe.id),
    ) {
        if !errors.contains(&error) {
            errors.push(error);
        }
    }
    errors
}

#[cfg(test)]
mod static_contract_tests {
    use super::*;

    fn recipe(body: &str) -> Recipe {
        let mut raw: serde_yaml::Mapping = serde_yaml::from_str(&format!(
            "schema_version: 1\nkind: recipe\nid: static.test\nname: Static test\n{body}"
        ))
        .unwrap();
        for step in raw["steps"].as_sequence_mut().unwrap() {
            step.as_mapping_mut().unwrap().insert(
                serde_yaml::Value::String("name".to_string()),
                serde_yaml::Value::String("Static test step".to_string()),
            );
            step.as_mapping_mut().unwrap().insert(
                serde_yaml::Value::String("user_toggleable".to_string()),
                serde_yaml::Value::Bool(false),
            );
        }
        yaml::parse_recipe_mapping(&raw, Path::new("static.test.yaml")).unwrap()
    }

    #[test]
    fn static_adapter_checks_artifact_selection_without_device_selection() {
        let recipe = recipe(
            "artifact_groups:\n  broken: [missing]\nsteps:\n  - id: resolve\n    type: resolve_artifacts\n    constraints:\n      capabilities: [unavailable]\n    params:\n      artifacts: [missing]\n      artifact_groups: [broken, absent]\n",
        );
        let errors = validate_recipe_static_contracts(&recipe);
        for code in [
            "unknown_artifact_ref",
            "unknown_artifact_group_ref",
            "duplicate_artifact_selection",
        ] {
            assert!(errors.iter().any(|error| error.code == code), "{errors:?}");
        }
        assert!(errors
            .iter()
            .all(|error| error.details["recipe_ref"] == recipe.id));
    }

    #[test]
    fn static_adapter_checks_copy_policy_source_type_and_literal_contracts() {
        let recipe = recipe(
            "inputs:\n  text:\n    type: string\nsteps:\n  - id: copy\n    type: copy_files\n    params:\n      source: {ref: inputs.text}\n      dest: {ref: artifacts.missing.path}\n      copy_policy: unsafe\n  - id: wait\n    type: wait\n    params:\n      duration_ms: -1\n",
        );
        let errors = validate_recipe_static_contracts(&recipe);
        for (step, param) in [
            ("copy", "source"),
            ("copy", "dest"),
            ("copy", "copy_policy"),
            ("wait", "duration_ms"),
        ] {
            assert!(
                errors.iter().any(|error| {
                    error.details["step_id"] == step && error.details["param"] == param
                }),
                "missing {step}.{param}: {errors:?}"
            );
        }
    }

    #[test]
    fn static_adapter_checks_permission_contracts_without_a_device_or_app_catalog() {
        let recipe = recipe(
            "steps:\n  - id: permissions\n    type: grant_permissions\n    params:\n      permission_set: baseline\n",
        );
        let errors = validate_recipe_static_contracts(&recipe);
        assert!(errors
            .iter()
            .any(|error| error.code == "permission_app_ref_required"));
        assert!(errors
            .iter()
            .enumerate()
            .all(|(index, error)| !errors[..index].contains(error)));
    }

    #[test]
    fn static_adapter_accepts_valid_contracts_without_resolving_recipe_dependencies() {
        let recipe = recipe(
            "recipe_dependencies: [another.recipe]\ninputs:\n  source:\n    type: file\nsteps:\n  - id: copy\n    type: copy_files\n    params:\n      source: {ref: inputs.source}\n      dest: /sdcard/output\n      copy_policy: merge\n  - id: wait\n    type: wait\n    params:\n      duration_ms: 1\n  - id: permissions\n    type: grant_permissions\n    app_ref: sample.app\n    params:\n      permission_set: baseline\n      policy: {on_failure: warn}\n",
        );
        assert_eq!(validate_recipe_static_contracts(&recipe), vec![]);
    }

    #[test]
    fn unclassified_non_toggleable_step_is_required_when_capabilities_are_missing() {
        let recipe = recipe(
            "steps:\n  - id: future_operation\n    type: future_operation\n    constraints:\n      capabilities: [root_shell]\n    params: {}\n",
        );

        assert!(operation_requires_capability(&recipe.steps[0]));
    }
}

/// Build an App Definition lookup and reject ambiguous identities before planning.
fn index_app_definitions(
    app_definitions: &[AppDefinitionV1],
) -> Result<HashMap<String, AppDefinitionV1>, Vec<PlannerMessage>> {
    let mut apps = HashMap::new();
    for app in app_definitions {
        if apps.insert(app.id.clone(), app.clone()).is_some() {
            return Err(vec![app_authority::app_authority_error(
                "app_definition_ambiguous",
                "More than one App Definition has the same identity.",
                json!({ "app_id": app.id }),
            )]);
        }
    }
    Ok(apps)
}

const SCHEMA_VERSION: i64 = 1;

const RETROARCH_CONFIG_WRITE_RECIPES: [&str; 2] =
    ["app.retroarch.configure", "app.retroarch.provision"];

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PlanningResult {
    pub status: PlanningStatus,
    pub warnings: Vec<PlannerMessage>,
    pub errors: Vec<PlannerMessage>,
    pub execution_plan: Option<ExecutionPlan>,
    pub schema_version: i64,
    pub kind: &'static str,
    #[serde(skip)]
    pub(crate) required_operation_step_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanningStatus {
    Success,
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PlannerMessage {
    pub code: String,
    pub message: String,
    pub details: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ExecutionPlan {
    pub id: String,
    pub source: ExecutionPlanSource,
    /// Device Plan identity and presentation captured during planning.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_plan: Option<ExecutionDevicePlanSnapshot>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub recipes: Vec<ExecutionRecipeSnapshot>,
    /// App identity and presentation needed after catalog planning completes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub apps: Vec<ExecutionAppSnapshot>,
    /// Resolved input values and their presentation captured in recipe order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resolved_inputs: Vec<ExecutionResolvedInputSnapshot>,
    /// Prepared selected-tree copy state captured before execution review.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub copy_commit_snapshots: Vec<ExecutionCopyCommitSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_device: Option<TargetDeviceBinding>,
    pub device_context: DeviceContext,
    pub runtime_capabilities: RuntimeCapabilities,
    pub inputs: Vec<ExecutionInputValue>,
    pub artifacts: Vec<ExecutionArtifact>,
    pub steps: Vec<ExecutionStep>,
    pub schema_version: i64,
    pub kind: &'static str,
}

/// Device Plan identity and presentation copied into a reviewed plan.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionDevicePlanSnapshot {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// App identity and presentation copied into a reviewed execution plan.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ExecutionAppSnapshot {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    pub package_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ExecutionPlanSource {
    pub device_profile_ref: String,
    pub device_plan_ref: String,
    pub selected_recipe_refs: Vec<String>,
    pub expanded_recipe_refs: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog: Option<CatalogIdentity>,
}

/// Immutable recipe presentation captured in normalized plan order.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ExecutionRecipeSnapshot {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Resolved Recipe input value and presentation copied into a reviewed plan.
/// `value` preserves both an absent binding and an explicitly supplied null.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionResolvedInputSnapshot {
    pub key: String,
    pub recipe_id: String,
    pub input_id: String,
    #[serde(rename = "type")]
    pub type_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    pub source: Option<BindingSource>,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub required: bool,
    pub sensitive: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_enum_label: Option<String>,
}

/// Reviewed target facts that bind a plan to one ADB device.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TargetDeviceBinding {
    pub serial: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub android_api_level: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DeviceContext {
    pub manufacturer: String,
    pub model: String,
    pub android_version: i64,
    pub android_api_level: Option<i64>,
    pub device_tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_shell_mode: Option<RootShellRoute>,
}

impl DeviceContext {
    /// Binds the reviewed device context to the route selected by verified root preflight.
    /// Passing `None` removes any stale mode so an unqualified route cannot survive review.
    pub(crate) fn bind_verified_root_shell_mode(&mut self, mode: Option<RootShellRoute>) {
        self.root_shell_mode = mode;
    }
}

#[cfg(test)]
mod device_context_root_shell_mode_tests {
    use super::{DeviceContext, RootShellRoute};

    #[test]
    fn stale_or_missing_snapshot_cannot_retain_a_root_shell_mode() {
        let mut context = DeviceContext {
            manufacturer: "Example".to_string(),
            model: "Test Device".to_string(),
            android_version: 16,
            android_api_level: Some(36),
            device_tags: Vec::new(),
            root_shell_mode: Some(RootShellRoute::SuCommand),
        };
        let old_identity = serde_json::to_value(&context).expect("device context serializes");

        context.bind_verified_root_shell_mode(Some(RootShellRoute::SuZero));
        let verified_identity = serde_json::to_value(&context).expect("device context serializes");
        assert_ne!(old_identity, verified_identity);
        assert_eq!(verified_identity["root_shell_mode"], "suZero");

        context.bind_verified_root_shell_mode(None);
        let unverified_identity =
            serde_json::to_value(&context).expect("device context serializes");
        assert_eq!(context.root_shell_mode, None);
        assert!(unverified_identity.get("root_shell_mode").is_none());
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RuntimeCapabilities {
    pub adb_available: bool,
    pub apk_install: bool,
    pub shared_storage_write: bool,
    pub app_launch: bool,
    pub shell_command: bool,
    pub package_remove_for_user: bool,
    pub root_shell: bool,
    pub app_data_write: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_shell_route: Option<RootShellRoute>,
}

/// The root invocation form verified during live device preflight.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RootShellRoute {
    SuCommand,
    SuZero,
}

/// A runtime capability name recognized by planner selection.
#[derive(Clone, Copy)]
enum RuntimeCapability {
    AdbAvailable,
    ApkInstall,
    SharedStorageWrite,
    AppLaunch,
    ShellCommand,
    PackageRemoveForUser,
    RootShell,
    AppDataWrite,
}

impl RuntimeCapability {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "adb_available" => Some(Self::AdbAvailable),
            "apk_install" => Some(Self::ApkInstall),
            "shared_storage_write" => Some(Self::SharedStorageWrite),
            "app_launch" => Some(Self::AppLaunch),
            "shell_command" => Some(Self::ShellCommand),
            "package_remove_for_user" => Some(Self::PackageRemoveForUser),
            "root_shell" => Some(Self::RootShell),
            "app_data_write" => Some(Self::AppDataWrite),
            _ => None,
        }
    }

    fn is_available(self, capabilities: &RuntimeCapabilities) -> bool {
        match self {
            Self::AdbAvailable => capabilities.adb_available,
            Self::ApkInstall => capabilities.apk_install,
            Self::SharedStorageWrite => capabilities.shared_storage_write,
            Self::AppLaunch => capabilities.app_launch,
            Self::ShellCommand => capabilities.shell_command,
            Self::PackageRemoveForUser => capabilities.package_remove_for_user,
            Self::RootShell => capabilities.root_shell,
            Self::AppDataWrite => capabilities.app_data_write,
        }
    }

    fn is_available_for_step(
        self,
        capabilities: &RuntimeCapabilities,
        config_write_authorized_for_step: bool,
    ) -> bool {
        self.is_available(capabilities)
            || (matches!(self, Self::AppDataWrite) && config_write_authorized_for_step)
    }

    fn set_available(self, capabilities: &mut RuntimeCapabilities, available: bool) {
        match self {
            Self::AdbAvailable => capabilities.adb_available = available,
            Self::ApkInstall => capabilities.apk_install = available,
            Self::SharedStorageWrite => capabilities.shared_storage_write = available,
            Self::AppLaunch => capabilities.app_launch = available,
            Self::ShellCommand => capabilities.shell_command = available,
            Self::PackageRemoveForUser => capabilities.package_remove_for_user = available,
            Self::RootShell => capabilities.root_shell = available,
            Self::AppDataWrite => capabilities.app_data_write = available,
        }
    }
}

#[derive(Clone, Copy)]
struct StepAvailabilityContext<'a> {
    runtime_capabilities: &'a RuntimeCapabilities,
    config_write_destination: Option<&'a str>,
}

fn is_retroarch_config_write_operation(
    recipe: &Recipe,
    step: &Step,
    usage: &app_targets::ResolvedStepUsage,
    config_write_destination: Option<&str>,
) -> bool {
    if !RETROARCH_CONFIG_WRITE_RECIPES.contains(&recipe.id.as_str())
        || step.type_name != "copy_files"
        || step.app_ref.as_deref() != Some("retroarch")
        || !recipe.config.as_ref().is_some_and(|configuration| {
            configuration.app_ref == "retroarch" && configuration.target == "config"
        })
        || !matches!(
            step.params.get("source"),
            Some(ParamValue::Ref(source)) if source == "inputs.retroarch_cfg"
        )
        || !matches!(
            step.params.get("dest"),
            Some(ParamValue::AppTarget(target)) if target == "config"
        )
        || !matches!(
            step.params.get("copy_policy"),
            Some(ParamValue::Literal(value))
                if matches!(value.as_str(), Some("create_only" | "replace"))
        )
    {
        return false;
    }

    usage.dest_kind == Some(crate::authored_models::AppTargetKind::File)
        && usage
            .dest
            .as_deref()
            .is_some_and(|destination| config_write_destination == Some(destination))
}

pub(crate) fn runtime_capability_available(
    capabilities: &RuntimeCapabilities,
    capability: &str,
) -> bool {
    RuntimeCapability::from_name(capability)
        .is_some_and(|capability| capability.is_available(capabilities))
}

pub(crate) fn set_runtime_capability(
    capabilities: &mut RuntimeCapabilities,
    name: &str,
    available: bool,
) -> bool {
    let Some(capability) = RuntimeCapability::from_name(name) else {
        return false;
    };
    capability.set_available(capabilities, available);
    true
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ExecutionInputValue {
    pub id: String,
    pub value: RuntimeValue,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RuntimeValue {
    #[serde(rename = "type")]
    pub type_name: String,
    pub value: Value,
    pub location: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ExecutionArtifact {
    pub id: String,
    pub type_name: String,
    pub source: ExecutionArtifactSource,
    pub cache: String,
    pub app_provenance: Option<ExecutionArtifactAppProvenance>,
}

impl ExecutionArtifact {
    /// Return the concrete URL for legacy direct-file artifacts.
    pub fn remote_file_url(&self) -> Option<&str> {
        match &self.source {
            ExecutionArtifactSource::RemoteFile { url }
            | ExecutionArtifactSource::DirectUrl { url, .. } => Some(url),
            ExecutionArtifactSource::LocalInput { .. }
            | ExecutionArtifactSource::RemoteRelease { .. } => None,
        }
    }
}

impl Serialize for ExecutionArtifact {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;

        let fields = 4 + usize::from(self.app_provenance.is_some());
        let mut artifact = serializer.serialize_struct("ExecutionArtifact", fields)?;
        artifact.serialize_field("id", &self.id)?;
        artifact.serialize_field("type", &self.type_name)?;
        match &self.source {
            ExecutionArtifactSource::RemoteFile { url } => artifact.serialize_field("url", url)?,
            ExecutionArtifactSource::DirectUrl { .. }
            | ExecutionArtifactSource::LocalInput { .. }
            | ExecutionArtifactSource::RemoteRelease { .. } => {
                artifact.serialize_field("source", &self.source)?
            }
        }
        artifact.serialize_field("cache", &self.cache)?;
        if let Some(provenance) = &self.app_provenance {
            artifact.serialize_field("app_provenance", provenance)?;
        }
        artifact.end()
    }
}

/// A concrete remote file or a policy that resolves to one during execution.
///
/// Late-bound policies deliberately contain no placeholder URL. Their resolved
/// URL must pass through the ordinary artifact admission and download path.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExecutionArtifactSource {
    RemoteFile {
        url: String,
    },
    LocalInput {
        input_id: String,
    },
    DirectUrl {
        url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
    },
    RemoteRelease {
        provider: String,
        service_origin: String,
        repository: String,
        include_prereleases: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        asset_pattern: Option<String>,
        #[serde(skip_serializing_if = "is_false")]
        invert_asset_pattern: bool,
    },
}

/// Return the unique host file path bound to a local-input artifact.
pub(crate) fn validated_local_input_path<'a>(
    plan: &'a ExecutionPlan,
    input_id: &str,
) -> Result<&'a str, &'static str> {
    let mut inputs = plan.inputs.iter().filter(|input| input.id == input_id);
    let input = inputs.next().ok_or(
        "app_artifact_input_binding_invalid: Local input binding is missing or duplicated.",
    )?;
    if inputs.next().is_some() {
        return Err(
            "app_artifact_input_binding_invalid: Local input binding is missing or duplicated.",
        );
    }
    if input.value.type_name != "file_path" || input.value.location.as_deref() != Some("host") {
        return Err(
            "app_artifact_input_binding_invalid: Local input binding must reference one host file input.",
        );
    }
    input
        .value
        .value
        .as_str()
        .filter(|path| !path.is_empty())
        .ok_or("app_artifact_input_binding_invalid: Local input path is missing.")
}

/// Validate the structural bindings of every user-provided artifact in a plan.
/// Filesystem and sandbox checks remain the responsibility of artifact admission.
pub(crate) fn validate_execution_plan_local_input_bindings(
    plan: &ExecutionPlan,
) -> Result<(), &'static str> {
    for artifact in &plan.artifacts {
        if let ExecutionArtifactSource::LocalInput { input_id } = &artifact.source {
            if !local_input_binding_matches_recipe(&artifact.id, input_id) {
                return Err("app_artifact_input_binding_invalid");
            }
            validated_local_input_path(plan, input_id)
                .map_err(|_| "app_artifact_input_binding_invalid")?;
        }
    }
    Ok(())
}

fn local_input_binding_matches_recipe(artifact_id: &str, input_id: &str) -> bool {
    fn recipe_id(qualified_id: &str) -> Option<&str> {
        let (recipe_id, local_id) = qualified_id.split_once('/')?;
        (!recipe_id.is_empty() && !local_id.is_empty()).then_some(recipe_id)
    }

    matches!(
        (recipe_id(artifact_id), recipe_id(input_id)),
        (Some(artifact_recipe), Some(input_recipe)) if artifact_recipe == input_recipe
    )
}

fn is_false(value: &bool) -> bool {
    !value
}

/// App Definition artifact identity retained beside its runtime source.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ExecutionArtifactAppProvenance {
    pub app_id: String,
    pub artifact_id: String,
    pub kind: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ExecutionStep {
    pub id: String,
    pub recipe_ref: String,
    /// App snapshot identity used by this step and its app-context conditions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    #[serde(rename = "type")]
    pub type_name: String,
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
    pub dependencies: Vec<String>,
    pub constraints: ExecutionStepConstraints,
    /// App Definition actions resolved from the canonical App Definition permission path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_plan: Option<PermissionPlan>,
    pub params: OrderedMap<ExecutionParamValue>,
    pub skip_if: Vec<ExecutionStepCondition>,
    pub verify: Vec<ExecutionStepCondition>,
}

/// The App Definition permission set selected by one Recipe step.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionSetKind {
    Baseline,
    Elevated,
}

/// Recipe-owned outcome policy for ordinary permission command failures.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionFailurePolicy {
    Warn,
    Fail,
}

/// Applicability resolved once from the reviewed target API level.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum PermissionActionApplicability {
    Applicable,
    NotApplicable {
        reason: PermissionNotApplicableReason,
    },
}

/// A confirmed inclusive Android API bound that excludes an action.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "reason", rename_all = "snake_case", deny_unknown_fields)]
pub enum PermissionNotApplicableReason {
    AndroidApiBelowMinimum { actual: i64, minimum: i64 },
    AndroidApiAboveMaximum { actual: i64, maximum: i64 },
}

impl PermissionNotApplicableReason {
    pub(crate) fn description(&self) -> String {
        match self {
            Self::AndroidApiBelowMinimum { actual, minimum } => {
                format!("Android API level {actual} is below the action minimum of {minimum}.")
            }
            Self::AndroidApiAboveMaximum { actual, maximum } => {
                format!("Android API level {actual} is above the action maximum of {maximum}.")
            }
        }
    }
}

/// One immutable App Definition permission action and its planned applicability.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PermissionPlanAction {
    RuntimePermission {
        package_name: String,
        permission: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        android_api_min: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        android_api_max: Option<i64>,
        applicability: PermissionActionApplicability,
    },
    AppOp {
        package_name: String,
        op: String,
        mode: AppOpMode,
        #[serde(skip_serializing_if = "Option::is_none")]
        android_api_min: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        android_api_max: Option<i64>,
        applicability: PermissionActionApplicability,
    },
}

impl PermissionPlanAction {
    pub(crate) fn package_name(&self) -> &str {
        match self {
            Self::RuntimePermission { package_name, .. } | Self::AppOp { package_name, .. } => {
                package_name
            }
        }
    }

    pub(crate) fn applicability(&self) -> &PermissionActionApplicability {
        match self {
            Self::RuntimePermission { applicability, .. } | Self::AppOp { applicability, .. } => {
                applicability
            }
        }
    }

    pub(crate) fn source_section(&self) -> &'static str {
        match self {
            Self::RuntimePermission { .. } => "runtime",
            Self::AppOp { .. } => "app_ops",
        }
    }
}

/// One step-local permission authority snapshot consumed by review and execution.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionPlan {
    pub permission_set: PermissionSetKind,
    pub on_failure: PermissionFailurePolicy,
    pub actions: Vec<PermissionPlanAction>,
}

impl PermissionPlan {
    pub(crate) fn has_applicable_actions(&self) -> bool {
        self.actions.iter().any(|action| {
            matches!(
                action.applicability(),
                PermissionActionApplicability::Applicable
            )
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ExecutionStepConstraints {
    pub capabilities: Vec<String>,
    pub conflicts_with: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ExecutionStepCondition {
    #[serde(rename = "type")]
    pub type_name: String,
    /// App snapshot whose package identity this condition should check.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    pub params: OrderedMap<Value>,
}

#[derive(Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum ExecutionParamValue {
    Ref {
        #[serde(rename = "ref")]
        ref_value: String,
    },
    Literal {
        value: Value,
    },
}

impl std::fmt::Debug for ExecutionParamValue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ref { ref_value } => formatter
                .debug_struct("Ref")
                .field("ref_value", ref_value)
                .finish(),
            Self::Literal { value }
                if value.get("type").and_then(Value::as_str) == Some("configuration_artifact") =>
            {
                formatter
                    .debug_struct("Literal")
                    .field("value", &"[configuration artifact redacted]")
                    .finish()
            }
            Self::Literal { value } => formatter
                .debug_struct("Literal")
                .field("value", value)
                .finish(),
        }
    }
}

/// Validate an app-context lifecycle step against only the reviewed plan.
/// The returned strings are concrete ADB operands; dynamic refs and missing
/// launcher activities are never eligible for app-context execution.
pub(crate) fn validated_plan_lifecycle_target(
    plan: &ExecutionPlan,
    step: &ExecutionStep,
) -> Result<(String, Option<String>), &'static str> {
    let app_id = step.app_id.as_deref().ok_or("app identity is missing")?;
    let mut matching = plan.apps.iter().filter(|app| app.id == app_id);
    let app = matching.next().ok_or("app snapshot is missing")?;
    if matching.next().is_some() {
        return Err("app snapshot is ambiguous");
    }
    if !crate::authored_models::is_valid_package_id(&app.package_id) {
        return Err("app snapshot package is invalid");
    }
    let Some(ExecutionParamValue::Literal {
        value: Value::String(package_name),
    }) = step.params.get("package_name")
    else {
        return Err("concrete package is missing");
    };
    if package_name != &app.package_id {
        return Err("concrete package differs from the app snapshot");
    }
    match step.type_name.as_str() {
        "launch_app" => {
            if step.params.len() != 2 {
                return Err("app launch has unexpected parameters");
            }
            let Some(ExecutionParamValue::Literal {
                value: Value::String(activity),
            }) = step.params.get("activity")
            else {
                return Err("concrete launcher activity is missing");
            };
            if !crate::authored_models::is_valid_concrete_launcher_activity(activity) {
                return Err("concrete launcher activity is invalid");
            }
            Ok((package_name.clone(), Some(activity.clone())))
        }
        "force_stop_app" => {
            if step.params.len() != 1 {
                return Err("app force-stop has unexpected parameters");
            }
            Ok((package_name.clone(), None))
        }
        _ => Err("step is not an app lifecycle operation"),
    }
}

/// Validate the canonical App Definition permission path against the retained App snapshot.
/// Executors and review projections use this helper without reopening catalog
/// files or reconstructing actions from Recipe parameters.
pub(crate) fn validated_plan_permission_plan<'a>(
    plan: &'a ExecutionPlan,
    step: &'a ExecutionStep,
) -> Result<(&'a ExecutionAppSnapshot, &'a PermissionPlan), &'static str> {
    if step.type_name != "grant_permissions" {
        return Err("step is not a permission operation");
    }
    let permission_plan = step
        .permission_plan
        .as_ref()
        .ok_or("permission plan is missing")?;
    if !step.params.is_empty() {
        return Err("permission step contains parameters outside its plan");
    }
    if permission_plan.actions.is_empty() {
        return Err("permission plan contains no App Definition actions");
    }
    let app_id = step.app_id.as_deref().ok_or("app identity is missing")?;
    let mut matching = plan.apps.iter().filter(|app| app.id == app_id);
    let app = matching.next().ok_or("app snapshot is missing")?;
    if matching.next().is_some() {
        return Err("app snapshot is ambiguous");
    }
    if !crate::authored_models::is_valid_identifier(&app.id)
        || !crate::authored_models::is_valid_package_id(&app.package_id)
    {
        return Err("app snapshot identity is invalid");
    }
    for action in &permission_plan.actions {
        if action.package_name() != app.package_id
            || !crate::authored_models::is_valid_package_id(action.package_name())
        {
            return Err("permission action package differs from the app snapshot");
        }
        match action {
            PermissionPlanAction::RuntimePermission { permission, .. }
                if permission.trim().is_empty() =>
            {
                return Err("runtime permission identity is empty");
            }
            PermissionPlanAction::AppOp { op, .. } if op.trim().is_empty() => {
                return Err("app-op identity is empty");
            }
            PermissionPlanAction::RuntimePermission { .. } | PermissionPlanAction::AppOp { .. } => {
            }
        }
    }
    Ok((app, permission_plan))
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlannerInput {
    pub recipes: Vec<Recipe>,
    pub selected_recipe_refs: Vec<String>,
    pub explicit_input_bindings: OrderedMap<Value>,
    pub user_configuration_bindings: OrderedMap<Value>,
    pub device_plan_input_bindings: OrderedMap<Value>,
    pub plan_id: String,
    pub device_plan_ref: String,
    pub device_profile_ref: String,
    pub device_context: DeviceContext,
    pub runtime_capabilities: RuntimeCapabilities,
    /// Destination authorized by the trusted RetroArch configuration-create planning path.
    pub(crate) config_write_destination: Option<String>,
    pub catalog_identity: Option<CatalogIdentity>,
    pub target_device: Option<TargetDeviceBinding>,
    /// Optional Device Plan presentation supplied by product planning.
    pub device_plan_presentation: Option<ExecutionDevicePlanSnapshot>,
}

/// Identifies the layer that supplied an effective runtime input value.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingSource {
    Explicit,
    UserConfiguration,
    DevicePlan,
    RecipeDefault,
}

/// One effective input value, including its declaration identity and provenance.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedInputBinding {
    pub key: String,
    pub recipe_id: String,
    pub input_id: String,
    #[serde(rename = "type")]
    pub type_name: String,
    pub value: Option<Value>,
    pub source: Option<BindingSource>,
}

/// A catalog-aware runtime binding diagnostic with no supplied value material.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BindingDiagnostic {
    pub code: String,
    pub message: String,
    pub key: String,
    pub provenance: Option<BindingSource>,
    pub details: Value,
    #[serde(skip)]
    planner_message: PlannerMessage,
}

/// Deterministic output from the planner-owned binding precedence resolver.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BindingResolution {
    pub resolved_inputs: Vec<ResolvedInputBinding>,
    pub diagnostics: Vec<BindingDiagnostic>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlannerLoadError {
    code: String,
    message: String,
}

impl PlannerInput {
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn from_authored_root(
        authored_root: impl AsRef<Path>,
        selected_recipe_refs: Vec<String>,
        plan_id: String,
        device_plan_ref: String,
        device_profile_ref: String,
        device_context: DeviceContext,
        runtime_capabilities: RuntimeCapabilities,
    ) -> Result<Self, PlannerLoadError> {
        let recipes = load_top_level_recipes(authored_root.as_ref())?;
        Ok(Self {
            recipes,
            selected_recipe_refs,
            explicit_input_bindings: OrderedMap::new(),
            user_configuration_bindings: OrderedMap::new(),
            device_plan_input_bindings: OrderedMap::new(),
            plan_id,
            device_plan_ref,
            device_profile_ref,
            device_context,
            runtime_capabilities,
            config_write_destination: None,
            catalog_identity: None,
            target_device: None,
            device_plan_presentation: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn from_authored_device_plan(
        authored_root: impl AsRef<Path>,
        device_plan_ref: &str,
        plan_id: String,
        explicit_input_bindings: OrderedMap<Value>,
    ) -> Result<Self, PlannerLoadError> {
        let authored_root = authored_root.as_ref();
        let recipes = load_top_level_recipes(authored_root)?;
        let parts = planner_device_plan::load_planner_input_parts(
            authored_root,
            device_plan_ref,
            &recipes,
        )?;
        let recipe_ids = recipes
            .iter()
            .map(|recipe| recipe.id.as_str())
            .collect::<HashSet<_>>();
        for recipe_ref in &parts.recipe_refs {
            if !recipe_ids.contains(recipe_ref.as_str()) {
                return Err(PlannerLoadError::new(
                    "recipe_not_found",
                    format!(
                        "Recipe '{recipe_ref}' referenced by device plan '{}' was not found.",
                        parts.device_plan_ref
                    ),
                ));
            }
        }
        Ok(Self {
            recipes,
            device_plan_presentation: Some(ExecutionDevicePlanSnapshot {
                id: parts.device_plan_ref.clone(),
                name: parts.device_plan_name.clone(),
                description: parts.device_plan_description.clone(),
            }),
            selected_recipe_refs: parts.selected_recipe_refs,
            explicit_input_bindings,
            user_configuration_bindings: OrderedMap::new(),
            device_plan_input_bindings: parts.device_plan_input_bindings,
            plan_id,
            device_plan_ref: parts.device_plan_ref,
            device_profile_ref: parts.device_profile_ref,
            device_context: parts.device_context,
            runtime_capabilities: parts.runtime_capabilities,
            config_write_destination: None,
            catalog_identity: None,
            target_device: None,
        })
    }
}

impl PlannerLoadError {
    pub(crate) fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    pub(crate) fn code(&self) -> &str {
        &self.code
    }
}

impl std::fmt::Display for PlannerLoadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for PlannerLoadError {}

#[cfg(test)]
pub fn plan_execution(input: PlannerInput) -> PlanningResult {
    plan_execution_with_app_definitions(input, &[])
}

/// Build a plan with the App Definitions that own referenced app artifacts.
///
/// App Definitions are copied into the resulting plan as immutable snapshots;
/// review and execution use those snapshots without reopening the catalog.
pub fn plan_execution_with_app_definitions(
    input: PlannerInput,
    app_definitions: &[AppDefinitionV1],
) -> PlanningResult {
    plan_execution_with_app_definitions_inner(input, app_definitions, false, false, false)
}

/// Select a Recipe graph for capability availability while leaving unresolved
/// user bindings to their separate validation gate. Device context, raw
/// bindings, target resolution, permission authority, capability pruning, and
/// dependency pruning all use the same planner path as execution planning.
pub(crate) fn plan_execution_for_recipe_availability(
    input: PlannerInput,
    app_definitions: &[AppDefinitionV1],
) -> PlanningResult {
    plan_execution_with_app_definitions_inner(input, app_definitions, true, false, true)
}

/// Select the planner's upper-bound graph, treating unrecognized capability
/// names as satisfiable only for this diagnostic probe. Execution planning
/// continues to treat those names as unavailable.
pub(crate) fn plan_execution_for_recipe_availability_upper_bound(
    input: PlannerInput,
    app_definitions: &[AppDefinitionV1],
) -> PlanningResult {
    plan_execution_with_app_definitions_inner(input, app_definitions, true, true, false)
}

fn plan_execution_with_app_definitions_inner(
    mut input: PlannerInput,
    app_definitions: &[AppDefinitionV1],
    ignore_binding_diagnostics: bool,
    assume_unrecognized_capabilities_available: bool,
    report_unrecognized_capability_warnings: bool,
) -> PlanningResult {
    // A selected target carries the device's observed API level. Retain that
    // fact in the plan context so permission applicability and review agree.
    if let Some(android_api_level) = input
        .target_device
        .as_ref()
        .and_then(|target| target.android_api_level)
    {
        input.device_context.android_api_level = Some(android_api_level);
    }
    input
        .device_context
        .bind_verified_root_shell_mode(input.runtime_capabilities.root_shell_route);
    let permission_android_api_level = input.device_context.android_api_level;
    let app_definitions = match index_app_definitions(app_definitions) {
        Ok(apps) => apps,
        Err(errors) => return error_result(errors),
    };
    let recipes = input
        .recipes
        .iter()
        .map(|recipe| (recipe.id.clone(), recipe.clone()))
        .collect::<HashMap<_, _>>();

    let (expanded_recipe_refs, dependency_errors) =
        expand_recipe_dependencies(&recipes, &input.selected_recipe_refs);
    if !dependency_errors.is_empty() {
        return error_result(dependency_errors);
    }

    let setup_location_consumer_errors =
        validate_setup_location_input_consumers(&recipes, &expanded_recipe_refs);
    if !setup_location_consumer_errors.is_empty() {
        return error_result(setup_location_consumer_errors);
    }

    let binding_resolution = resolve_runtime_bindings(
        &recipes,
        &expanded_recipe_refs,
        &input.explicit_input_bindings,
        &input.user_configuration_bindings,
        &input.device_plan_input_bindings,
    );
    if !binding_resolution.diagnostics.is_empty() && !ignore_binding_diagnostics {
        return error_result(
            binding_resolution
                .diagnostics
                .into_iter()
                .map(|diagnostic| diagnostic.planner_message)
                .collect(),
        );
    }
    let effective_input_bindings = binding_resolution
        .resolved_inputs
        .iter()
        .filter_map(|resolved| {
            resolved
                .value
                .clone()
                .map(|value| (resolved.key.clone(), value))
        })
        .collect::<OrderedMap<_>>();

    // Validate all expanded authored target uses before capability pruning can
    // hide a malformed or cross-app reference.
    let mut target_usage = match app_targets::resolve_usage(
        &recipes,
        &expanded_recipe_refs,
        &app_definitions,
        Some(&effective_input_bindings),
    ) {
        Ok(usage) => usage,
        Err(errors) => return error_result(errors),
    };

    // Resolve every canonical App Definition permission reference before capability selection
    // so an unavailable elevated set cannot hide malformed authored authority.
    let permission_form_errors =
        app_permissions::validate_app_permission_step_contracts(&recipes, &expanded_recipe_refs);
    if !permission_form_errors.is_empty() {
        return error_result(permission_form_errors);
    }
    let permission_plans = match app_permissions::resolve_app_permission_plans(
        &recipes,
        &expanded_recipe_refs,
        &app_definitions,
        permission_android_api_level,
    ) {
        Ok(plans) => plans,
        Err(errors) => return error_result(errors),
    };
    for (step_id, permission_plan) in &permission_plans {
        let Some(usage) = target_usage.get_mut(step_id) else {
            continue;
        };
        // API-inapplicable permission actions remain planned no-op steps and
        // do not need the shell or root authority used by applicable actions.
        if permission_plan.actions.iter().any(|action| {
            matches!(
                action.applicability(),
                PermissionActionApplicability::Applicable
            )
        }) {
            app_permissions::add_derived_step_capability(&mut usage.capabilities, "shell_command");
            if permission_plan.permission_set == PermissionSetKind::Elevated {
                app_permissions::add_derived_step_capability(&mut usage.capabilities, "root_shell");
            }
        }
    }

    let (selected_step_ids, selection_errors, selection_warnings) = selected_step_ids(
        &recipes,
        &expanded_recipe_refs,
        &effective_input_bindings,
        StepAvailabilityContext {
            runtime_capabilities: &input.runtime_capabilities,
            config_write_destination: input.config_write_destination.as_deref(),
        },
        &target_usage,
        &permission_plans,
        assume_unrecognized_capabilities_available,
        report_unrecognized_capability_warnings,
    );
    if !selection_errors.is_empty() {
        let mut result = error_result(selection_errors);
        result.warnings = selection_warnings;
        return result;
    }
    let selected_artifact_ids =
        selected_artifact_ids(&recipes, &expanded_recipe_refs, &selected_step_ids);
    let selected_input_ids = selected_input_ids(
        &recipes,
        &expanded_recipe_refs,
        &selected_step_ids,
        &selected_artifact_ids,
    );
    let authored_steps = authored_steps(&recipes, &expanded_recipe_refs, &selected_step_ids);
    let app_authority_errors = app_authority::validate_app_authority(
        &recipes,
        &expanded_recipe_refs,
        &authored_steps,
        &app_definitions,
    );
    if !app_authority_errors.is_empty() {
        return error_result(app_authority_errors);
    }
    let app_artifact_input_errors = app_authority::validate_selected_user_provided_inputs(
        &recipes,
        &selected_artifact_ids,
        &app_definitions,
        &effective_input_bindings,
        ignore_binding_diagnostics,
    );
    if !app_artifact_input_errors.is_empty() {
        return error_result(app_artifact_input_errors);
    }
    let step_param_errors = validate_step_param_contracts(&recipes, &authored_steps);
    if !step_param_errors.is_empty() {
        return error_result(step_param_errors);
    }
    let step_dependency_errors = validate_emitted_step_dependencies(&authored_steps);
    if !step_dependency_errors.is_empty() {
        return error_result(step_dependency_errors);
    }
    let artifact_selection_errors = validate_artifact_selections(&recipes, &authored_steps);
    if !artifact_selection_errors.is_empty() {
        return error_result(artifact_selection_errors);
    }
    let step_ref_errors = validate_step_refs(&authored_steps);
    if !step_ref_errors.is_empty() {
        return error_result(step_ref_errors);
    }
    let (ordered_steps, step_errors) = topologically_sort_steps(authored_steps);
    if !step_errors.is_empty() {
        return error_result(step_errors);
    }
    if ordered_steps.is_empty() {
        let mut result = error_result(vec![PlannerMessage {
            code: "empty_execution_plan".to_string(),
            message: "Execution plan emission produced no runnable steps.".to_string(),
            details: json!({ "plan_id": input.plan_id }),
        }]);
        result.warnings = selection_warnings;
        return result;
    }

    let emit_product_contract = input.catalog_identity.is_some() || input.target_device.is_some();
    let emit_review_snapshots = emit_product_contract || input.device_plan_presentation.is_some();
    let (device_plan_snapshot, recipe_snapshots, resolved_input_snapshots) =
        match execution_review_snapshots(
            emit_review_snapshots,
            input.device_plan_presentation.as_ref(),
            &expanded_recipe_refs,
            &recipes,
            &binding_resolution.resolved_inputs,
        ) {
            Ok(snapshots) => snapshots,
            Err(error) => {
                let mut result = error_result(vec![error]);
                result.warnings = selection_warnings;
                return result;
            }
        };
    let required_operation_step_ids = required_operation_step_ids(&ordered_steps);
    let execution_plan = ExecutionPlan {
        id: input.plan_id,
        source: ExecutionPlanSource {
            device_profile_ref: input.device_profile_ref,
            device_plan_ref: input.device_plan_ref,
            selected_recipe_refs: input.selected_recipe_refs,
            expanded_recipe_refs: expanded_recipe_refs.clone(),
            catalog: input.catalog_identity,
        },
        device_plan: device_plan_snapshot,
        recipes: recipe_snapshots,
        apps: app_authority::execution_app_snapshots(
            &recipes,
            &expanded_recipe_refs,
            &ordered_steps,
            &app_definitions,
        ),
        resolved_inputs: resolved_input_snapshots,
        copy_commit_snapshots: Vec::new(),
        target_device: input.target_device,
        device_context: input.device_context,
        runtime_capabilities: input.runtime_capabilities,
        inputs: emit_execution_inputs(&recipes, &selected_input_ids, &effective_input_bindings),
        artifacts: emit_execution_artifacts(
            &recipes,
            &expanded_recipe_refs,
            &app_definitions,
            &selected_artifact_ids,
        ),
        steps: ordered_steps
            .into_iter()
            .filter_map(|(step_id, recipe_id, step)| {
                let recipe = recipes.get(&recipe_id)?;
                let permission_plan = permission_plans.get(&step_id).cloned();
                Some(ExecutionStep {
                    id: step_id,
                    recipe_ref: recipe_id,
                    app_id: step
                        .app_ref
                        .as_ref()
                        .and_then(|app_ref| app_definitions.get(app_ref).map(|app| app.id.clone())),
                    type_name: step.type_name.clone(),
                    name: step.name.clone(),
                    note: if emit_product_contract {
                        normalized_progress_note(&step)
                    } else {
                        String::new()
                    },
                    dependencies: step
                        .dependencies
                        .iter()
                        .map(|dependency| make_execution_step_id(&recipe.id, dependency))
                        .collect(),
                    constraints: execution_constraints(
                        &target_usage[&make_execution_step_id(&recipe.id, &step.id)].capabilities,
                        &step.constraints,
                        &recipe.id,
                    ),
                    permission_plan,
                    params: normalize_step_params_for_execution(
                        recipe,
                        &step,
                        &app_definitions,
                        target_usage[&make_execution_step_id(&recipe.id, &step.id)]
                            .dest
                            .as_deref(),
                        target_usage[&make_execution_step_id(&recipe.id, &step.id)].dest_kind,
                    ),
                    skip_if: step
                        .skip_if
                        .iter()
                        .enumerate()
                        .map(|(index, condition)| {
                            let mut resolved = app_authority::execution_condition(
                                condition,
                                step.app_ref.as_deref(),
                                &app_definitions,
                            );
                            if let Some(path) = target_usage
                                [&make_execution_step_id(&recipe.id, &step.id)]
                                .skip_if_paths[index]
                                .as_ref()
                            {
                                resolved
                                    .params
                                    .insert("path".to_string(), Value::String(path.clone()));
                            }
                            resolved
                        })
                        .collect(),
                    verify: step
                        .verify
                        .iter()
                        .enumerate()
                        .map(|(index, condition)| {
                            let mut resolved = app_authority::execution_condition(
                                condition,
                                step.app_ref.as_deref(),
                                &app_definitions,
                            );
                            if let Some(path) = target_usage
                                [&make_execution_step_id(&recipe.id, &step.id)]
                                .verify_paths[index]
                                .as_ref()
                            {
                                resolved
                                    .params
                                    .insert("path".to_string(), Value::String(path.clone()));
                            }
                            resolved
                        })
                        .collect(),
                })
            })
            .collect(),
        schema_version: SCHEMA_VERSION,
        kind: "execution_plan",
    };

    PlanningResult {
        status: PlanningStatus::Success,
        warnings: selection_warnings,
        errors: Vec::new(),
        execution_plan: Some(execution_plan),
        schema_version: SCHEMA_VERSION,
        kind: "planning_result",
        required_operation_step_ids,
    }
}

/// Holds the device plan and recipe/input evidence returned for execution review.
type ExecutionReviewArtifacts = (
    Option<ExecutionDevicePlanSnapshot>,
    Vec<ExecutionRecipeSnapshot>,
    Vec<ExecutionResolvedInputSnapshot>,
);

fn execution_review_snapshots(
    emit_review_snapshots: bool,
    device_plan: Option<&ExecutionDevicePlanSnapshot>,
    expanded_recipe_refs: &[String],
    recipes: &HashMap<String, Recipe>,
    resolved_inputs: &[ResolvedInputBinding],
) -> Result<ExecutionReviewArtifacts, PlannerMessage> {
    if !emit_review_snapshots {
        return Ok((None, Vec::new(), Vec::new()));
    }

    let expected_input_count = expanded_recipe_refs
        .iter()
        .filter_map(|recipe_id| recipes.get(recipe_id))
        .map(|recipe| recipe.inputs.len())
        .sum::<usize>();
    if expected_input_count != resolved_inputs.len() {
        return Err(PlannerMessage {
            code: "review_input_snapshot_incomplete".to_string(),
            message: "Resolved inputs could not be captured completely for plan review."
                .to_string(),
            details: json!({
                "expected_count": expected_input_count,
                "resolved_count": resolved_inputs.len(),
            }),
        });
    }

    let mut resolved_input_snapshots = Vec::new();
    for resolved in resolved_inputs {
        let Some(declaration) = recipes
            .get(&resolved.recipe_id)
            .and_then(|recipe| recipe.inputs.get(&resolved.input_id))
        else {
            return Err(PlannerMessage {
                code: "review_input_snapshot_missing".to_string(),
                message: "A resolved input could not be captured for plan review.".to_string(),
                details: json!({ "input_id": resolved.key }),
            });
        };
        let selected_enum_label = (declaration.type_name == "enum")
            .then(|| {
                resolved.value.as_ref().and_then(|value| {
                    declaration
                        .options
                        .iter()
                        .find(|option| option.value == *value)
                        .map(|option| option.label.clone())
                })
            })
            .flatten();
        resolved_input_snapshots.push(ExecutionResolvedInputSnapshot {
            key: resolved.key.clone(),
            recipe_id: resolved.recipe_id.clone(),
            input_id: resolved.input_id.clone(),
            type_name: resolved.type_name.clone(),
            value: resolved.value.clone(),
            source: resolved.source,
            label: declaration.label.clone(),
            description: declaration.description.clone(),
            required: declaration.required,
            sensitive: declaration.sensitive,
            selected_enum_label,
        });
    }

    let recipe_snapshots = expanded_recipe_refs
        .iter()
        .filter_map(|recipe_id| recipes.get(recipe_id))
        .map(|recipe| ExecutionRecipeSnapshot {
            id: recipe.id.clone(),
            name: recipe.name.clone(),
            description: recipe.description.clone(),
        })
        .collect();

    Ok((
        device_plan.cloned(),
        recipe_snapshots,
        resolved_input_snapshots,
    ))
}

/// Resolve user-facing progress text without exposing blank presentation data.
pub(crate) fn normalized_progress_note(step: &Step) -> String {
    normalized_plan_step_note(
        step.progress_note.as_deref(),
        &step.name,
        &step.type_name,
        &step.id,
    )
}

pub(crate) fn normalized_plan_step_note(
    progress_note: Option<&str>,
    name: &str,
    type_name: &str,
    step_id: &str,
) -> String {
    non_blank(progress_note)
        .or_else(|| non_blank(Some(name)))
        .map(ToString::to_string)
        .or_else(|| humanized_step_type(type_name))
        .unwrap_or_else(|| step_id.to_string())
}

fn non_blank(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn humanized_step_type(type_name: &str) -> Option<String> {
    let words = type_name
        .split(['_', '-'])
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    if words.is_empty() {
        return None;
    }
    let mut result = words.join(" ").to_lowercase();
    if let Some(first) = result.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    Some(result)
}

/// Normalize device text for comparison while preserving reviewed display text.
pub(crate) fn normalize_target_text(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Compare every reviewed target fact. Missing actual facts are hard failures.
pub(crate) fn target_mismatch_field(
    reviewed: &TargetDeviceBinding,
    actual: &TargetDeviceBinding,
) -> Option<&'static str> {
    if reviewed.serial.trim() != actual.serial.trim() {
        return Some("serial");
    }
    if reviewed.manufacturer.as_deref().is_some_and(|expected| {
        actual
            .manufacturer
            .as_deref()
            .is_none_or(|actual| normalize_target_text(expected) != normalize_target_text(actual))
    }) {
        return Some("manufacturer");
    }
    if reviewed.model.as_deref().is_some_and(|expected| {
        actual
            .model
            .as_deref()
            .is_none_or(|actual| normalize_target_text(expected) != normalize_target_text(actual))
    }) {
        return Some("model");
    }
    if reviewed
        .android_api_level
        .is_some_and(|expected| actual.android_api_level != Some(expected))
    {
        return Some("android_api_level");
    }
    None
}

pub(crate) fn load_top_level_recipes(
    authored_root: &Path,
) -> Result<Vec<Recipe>, PlannerLoadError> {
    let recipe_root = authored_root.join("recipes");
    let entries = fs::read_dir(&recipe_root).map_err(|error| {
        PlannerLoadError::new(
            "io",
            format!(
                "Failed to read recipe directory {}: {error}",
                recipe_root.display()
            ),
        )
    })?;
    let mut paths = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && is_yaml_extension(path))
        .collect::<Vec<_>>();
    paths.sort();

    paths
        .into_iter()
        .map(|path| {
            yaml::load_recipe_from_path(&path).map_err(|error| {
                PlannerLoadError::new(
                    "authored_data_invalid",
                    format!("Failed to load planner recipe {}: {error}", path.display()),
                )
            })
        })
        .collect()
}

pub(crate) fn load_top_level_recipes_from_captured_catalog(
    captured: &crate::catalog_source::CapturedCatalog,
) -> Result<Vec<Recipe>, PlannerLoadError> {
    captured
        .files()
        .iter()
        .filter(|file| {
            let Some(name) = file.relative_path().strip_prefix("recipes/") else {
                return false;
            };
            !name.is_empty() && !name.contains('/') && is_yaml_extension(Path::new(name))
        })
        .map(|file| {
            let path = file.source_path();
            yaml::load_recipe_from_bytes(file.bytes(), path).map_err(|error| {
                PlannerLoadError::new(
                    "authored_data_invalid",
                    format!("Failed to load planner recipe {}: {error}", path.display()),
                )
            })
        })
        .collect()
}

fn is_yaml_extension(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("yaml" | "yml")
    )
}

fn error_result(errors: Vec<PlannerMessage>) -> PlanningResult {
    PlanningResult {
        status: PlanningStatus::Error,
        warnings: Vec::new(),
        errors,
        execution_plan: None,
        schema_version: SCHEMA_VERSION,
        kind: "planning_result",
        required_operation_step_ids: Vec::new(),
    }
}

pub(crate) fn expand_recipe_dependencies(
    recipes: &HashMap<String, Recipe>,
    selected_recipe_refs: &[String],
) -> (Vec<String>, Vec<PlannerMessage>) {
    let mut ordered = Vec::new();
    let mut permanent = HashSet::new();
    let mut temporary = HashSet::new();
    let mut errors = Vec::new();

    for recipe_ref in selected_recipe_refs {
        visit_recipe_dependency(
            recipes,
            recipe_ref,
            &mut Vec::new(),
            &mut ordered,
            &mut permanent,
            &mut temporary,
            &mut errors,
        );
    }

    (ordered, errors)
}

fn visit_recipe_dependency(
    recipes: &HashMap<String, Recipe>,
    recipe_ref: &str,
    stack: &mut Vec<String>,
    ordered: &mut Vec<String>,
    permanent: &mut HashSet<String>,
    temporary: &mut HashSet<String>,
    errors: &mut Vec<PlannerMessage>,
) {
    if permanent.contains(recipe_ref) {
        return;
    }
    if temporary.contains(recipe_ref) {
        let mut cycle = stack.clone();
        cycle.push(recipe_ref.to_string());
        errors.push(PlannerMessage {
            code: "dependency_cycle".to_string(),
            message: format!("Recipe dependency cycle detected at '{}'.", recipe_ref),
            details: json!({ "cycle": cycle }),
        });
        return;
    }
    let Some(recipe) = recipes.get(recipe_ref) else {
        let details = if let Some(dependent_recipe_ref) = stack.last() {
            json!({
                "recipe_ref": recipe_ref,
                "dependency_ref": recipe_ref,
                "dependent_recipe_ref": dependent_recipe_ref,
                "source": "recipe_dependencies"
            })
        } else {
            json!({
                "recipe_ref": recipe_ref,
                "selected_recipe_ref": recipe_ref,
                "source": "selected_recipe_refs"
            })
        };
        errors.push(PlannerMessage {
            code: "recipe_not_found".to_string(),
            message: format!("Recipe '{recipe_ref}' was not found."),
            details,
        });
        return;
    };

    temporary.insert(recipe_ref.to_string());
    stack.push(recipe_ref.to_string());
    for dependency_ref in &recipe.recipe_dependencies {
        visit_recipe_dependency(
            recipes,
            dependency_ref,
            stack,
            ordered,
            permanent,
            temporary,
            errors,
        );
    }
    stack.pop();
    temporary.remove(recipe_ref);
    permanent.insert(recipe_ref.to_string());
    if !ordered.iter().any(|item| item == recipe_ref) {
        ordered.push(recipe_ref.to_string());
    }
}

fn authored_steps(
    recipes: &HashMap<String, Recipe>,
    expanded_recipe_refs: &[String],
    selected_step_ids: &HashSet<String>,
) -> Vec<(String, String, Step)> {
    let mut result = Vec::new();
    for recipe_id in expanded_recipe_refs {
        let Some(recipe) = recipes.get(recipe_id) else {
            continue;
        };
        for step in &recipe.steps {
            let step_id = make_execution_step_id(recipe_id, &step.id);
            if !selected_step_ids.contains(&step_id) {
                continue;
            }
            result.push((step_id, recipe_id.clone(), step.clone()));
        }
    }
    result
}

// Planner terminology follows the current Rust pipeline:
// - available steps satisfy static runtime capability constraints;
// - selected steps are available steps retained after dependency expansion and
//   optional-input pruning;
// - emitted steps are selected authored steps materialized by `authored_steps`
//   and serialized into the execution plan.
fn topologically_sort_steps(
    steps: Vec<(String, String, Step)>,
) -> (Vec<(String, String, Step)>, Vec<PlannerMessage>) {
    let index_by_id = steps
        .iter()
        .enumerate()
        .map(|(index, (step_id, _, _))| (step_id.clone(), index))
        .collect::<HashMap<_, _>>();
    let step_by_id = steps
        .iter()
        .map(|(step_id, recipe_id, step)| (step_id.clone(), (recipe_id.clone(), step.clone())))
        .collect::<HashMap<_, _>>();
    let mut reverse_graph: HashMap<String, Vec<String>> = HashMap::new();
    let mut indegree: HashMap<String, usize> = HashMap::new();

    for (step_id, recipe_id, step) in &steps {
        let dependency_ids = unique_dependency_ids(&step.dependencies);
        indegree.insert(step_id.clone(), dependency_ids.len());
        reverse_graph.entry(step_id.clone()).or_default();
        for dependency in dependency_ids {
            let dependency_id = make_execution_step_id(recipe_id, dependency);
            reverse_graph
                .entry(dependency_id)
                .or_default()
                .push(step_id.clone());
        }
    }

    let mut ready = indegree
        .iter()
        .filter_map(|(step_id, degree)| (*degree == 0).then_some(step_id.clone()))
        .collect::<Vec<_>>();
    ready.sort_by_key(|step_id| index_by_id[step_id]);
    let mut queue = VecDeque::from(ready);
    let mut result = Vec::new();

    while let Some(step_id) = queue.pop_front() {
        if let Some((recipe_id, step)) = step_by_id.get(&step_id) {
            result.push((step_id.clone(), recipe_id.clone(), step.clone()));
        }

        let mut dependents = reverse_graph.remove(&step_id).unwrap_or_default();
        dependents.sort_by_key(|dependent| index_by_id[dependent]);
        for dependent in dependents {
            let Some(degree) = indegree.get_mut(&dependent) else {
                continue;
            };
            *degree -= 1;
            if *degree == 0 {
                queue.push_back(dependent);
            }
        }
    }

    if result.len() != steps.len() {
        let step_ids = steps
            .iter()
            .map(|(step_id, _, _)| Value::String(step_id.clone()))
            .collect::<Vec<_>>();
        return (
            Vec::new(),
            vec![PlannerMessage {
                code: "dependency_cycle".to_string(),
                message: "Execution step dependency cycle detected.".to_string(),
                details: json!({ "step_ids": step_ids }),
            }],
        );
    }

    (result, Vec::new())
}

#[allow(clippy::too_many_arguments)]
fn selected_step_ids(
    recipes: &HashMap<String, Recipe>,
    expanded_recipe_refs: &[String],
    input_bindings: &OrderedMap<Value>,
    availability_context: StepAvailabilityContext<'_>,
    target_usage: &HashMap<String, app_targets::ResolvedStepUsage>,
    permission_plans: &HashMap<String, PermissionPlan>,
    assume_unrecognized_capabilities_available: bool,
    report_unrecognized_capability_warnings: bool,
) -> (HashSet<String>, Vec<PlannerMessage>, Vec<PlannerMessage>) {
    let mut selected = HashSet::new();
    let mut availability_by_step_id = HashMap::new();
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    for recipe_id in expanded_recipe_refs {
        let Some(recipe) = recipes.get(recipe_id) else {
            continue;
        };
        let mut available_by_local_step_id = HashMap::new();
        let mut requested_local_step_ids = Vec::new();

        for step in &recipe.steps {
            let step_id = make_execution_step_id(recipe_id, &step.id);
            let usage = &target_usage[&step_id];
            let step_capabilities = &usage.capabilities;
            // An elevated permission set supplies the root-only gate. When
            // that authority is absent, the permission operation is
            // inapplicable on this path and may be omitted. Its on_failure
            // policy applies only after applicable permission actions run.
            let elevated_permission_without_root =
                permission_plans
                    .get(&step_id)
                    .is_some_and(|permission_plan| {
                        permission_plan.permission_set == PermissionSetKind::Elevated
                            && permission_plan.has_applicable_actions()
                            && !availability_context.runtime_capabilities.root_shell
                    });
            let config_write_authorized_for_step = is_retroarch_config_write_operation(
                recipe,
                step,
                usage,
                availability_context.config_write_destination,
            );
            if report_unrecognized_capability_warnings
                && !assume_unrecognized_capabilities_available
            {
                let unsupported = step_capabilities
                    .iter()
                    .filter(|name| RuntimeCapability::from_name(name).is_none())
                    .collect::<BTreeSet<_>>();
                for capability in unsupported {
                    warnings.push(PlannerMessage {
                        code: "unsupported_runtime_capability".to_string(),
                        message: format!(
                            "The planner pruned this step because it requires unsupported runtime capability '{capability}'; update the Recipe to use a capability supported by the planner."
                        ),
                        details: json!({
                            "recipe_ref": recipe_id,
                            "step_id": step.id,
                            "capability": capability,
                        }),
                    });
                }
            }
            let available = step_capabilities.iter().all(|name| {
                RuntimeCapability::from_name(name).map_or(
                    assume_unrecognized_capabilities_available,
                    |capability| {
                        capability.is_available_for_step(
                            availability_context.runtime_capabilities,
                            config_write_authorized_for_step,
                        )
                    },
                )
            });
            if !available && operation_requires_capability(step) {
                for name in step_capabilities {
                    let capability_available = RuntimeCapability::from_name(name).map_or(
                        assume_unrecognized_capabilities_available,
                        |capability| {
                            capability.is_available_for_step(
                                availability_context.runtime_capabilities,
                                config_write_authorized_for_step,
                            )
                        },
                    );
                    if capability_available
                        || (elevated_permission_without_root && name == "root_shell")
                    {
                        continue;
                    }
                    errors.push(PlannerMessage {
                        code: "required_step_capability_unavailable".to_string(),
                        message: format!(
                            "Required step '{}' in recipe '{}' needs unavailable runtime capability '{}'.",
                            step.id, recipe_id, name
                        ),
                        details: json!({
                            "recipe_ref": recipe_id,
                            "step_id": step.id,
                            "capability": name,
                        }),
                    });
                }
            }
            availability_by_step_id.insert(step_id, available);
            available_by_local_step_id.insert(step.id.clone(), available);
            if available {
                requested_local_step_ids.push(step.id.clone());
            }
        }

        let (local_step_ids, selection_errors) = select_local_step_ids(
            recipe,
            &requested_local_step_ids,
            &available_by_local_step_id,
        );
        errors.extend(selection_errors);
        for local_step_id in local_step_ids {
            selected.insert(make_execution_step_id(recipe_id, &local_step_id));
        }
    }

    if !errors.is_empty() {
        return (HashSet::new(), errors, warnings);
    }

    (
        prune_optional_input_steps(
            recipes,
            expanded_recipe_refs,
            selected,
            &availability_by_step_id,
            input_bindings,
        ),
        Vec::new(),
        warnings,
    )
}

/// Keep capability pruning explicit for known preparation and observation steps.
/// New non-toggleable operation types default to required until classified.
fn operation_requires_capability(step: &Step) -> bool {
    !step.user_toggleable
        && !matches!(
            step.type_name.as_str(),
            "download_remote_file" | "extract_artifacts" | "resolve_artifacts" | "wait"
        )
}

/// Return the planned step IDs that the planner classifies as required operations.
pub(crate) fn required_operation_step_ids(planned_steps: &[(String, String, Step)]) -> Vec<String> {
    planned_steps
        .iter()
        .filter(|(_, _, step)| operation_requires_capability(step))
        .map(|(step_id, _, _)| step_id.clone())
        .collect()
}

fn select_local_step_ids(
    recipe: &Recipe,
    requested_local_step_ids: &[String],
    available_by_local_step_id: &HashMap<String, bool>,
) -> (HashSet<String>, Vec<PlannerMessage>) {
    let by_id = recipe
        .steps
        .iter()
        .map(|step| (step.id.clone(), step))
        .collect::<HashMap<_, _>>();
    let dependency_errors =
        validate_available_step_dependencies(recipe, requested_local_step_ids, &by_id);
    if !dependency_errors.is_empty() {
        return (HashSet::new(), dependency_errors);
    }
    let mut selected = HashSet::new();
    let mut can_select_cache = HashMap::new();
    let mut errors = Vec::new();

    for requested_id in requested_local_step_ids {
        let error_count_before_selection = errors.len();
        let can_select = can_select_local_step(
            recipe,
            requested_id,
            &by_id,
            available_by_local_step_id,
            &mut can_select_cache,
            &mut HashSet::new(),
            &mut errors,
        );
        if can_select {
            add_local_step_with_dependencies(requested_id, &by_id, &mut selected);
        } else if errors.len() == error_count_before_selection
            && by_id
                .get(requested_id)
                .is_some_and(|step| !step.user_toggleable)
        {
            if let Some(step) = by_id.get(requested_id) {
                let unavailable_dependency = step.dependencies.iter().find(|dependency| {
                    !can_select_local_step(
                        recipe,
                        dependency,
                        &by_id,
                        available_by_local_step_id,
                        &mut can_select_cache,
                        &mut HashSet::new(),
                        &mut errors,
                    )
                });
                if let Some(dependency) = unavailable_dependency {
                    errors.push(PlannerMessage {
                        code: "required_step_dependency_unavailable".to_string(),
                        message: format!(
                            "Required step '{}' in recipe '{}' depends on unavailable step '{}'.",
                            requested_id, recipe.id, dependency
                        ),
                        details: json!({
                            "recipe_ref": recipe.id,
                            "step_id": requested_id,
                            "dependency": dependency,
                        }),
                    });
                }
            }
        }
    }

    if errors.is_empty() {
        (selected, Vec::new())
    } else {
        (HashSet::new(), errors)
    }
}

fn can_select_local_step(
    recipe: &Recipe,
    step_id: &str,
    by_id: &HashMap<String, &Step>,
    available_by_local_step_id: &HashMap<String, bool>,
    cache: &mut HashMap<String, bool>,
    temporary: &mut HashSet<String>,
    errors: &mut Vec<PlannerMessage>,
) -> bool {
    if let Some(cached) = cache.get(step_id) {
        return *cached;
    }
    if !temporary.insert(step_id.to_string()) {
        if errors.is_empty() {
            errors.push(PlannerMessage {
                code: "dependency_cycle".to_string(),
                message: format!("Step dependency cycle detected in recipe '{}'.", recipe.id),
                details: json!({ "recipe_ref": recipe.id, "step_id": step_id }),
            });
        }
        return false;
    }
    let Some(step) = by_id.get(step_id) else {
        temporary.remove(step_id);
        cache.insert(step_id.to_string(), false);
        return false;
    };
    let allowed = *available_by_local_step_id.get(step_id).unwrap_or(&false)
        && step.dependencies.iter().all(|dependency| {
            can_select_local_step(
                recipe,
                dependency,
                by_id,
                available_by_local_step_id,
                cache,
                temporary,
                errors,
            )
        });
    temporary.remove(step_id);
    cache.insert(step_id.to_string(), allowed);
    allowed
}

fn add_local_step_with_dependencies(
    step_id: &str,
    by_id: &HashMap<String, &Step>,
    selected: &mut HashSet<String>,
) {
    if selected.contains(step_id) {
        return;
    }
    let Some(step) = by_id.get(step_id) else {
        return;
    };
    for dependency in &step.dependencies {
        add_local_step_with_dependencies(dependency, by_id, selected);
    }
    selected.insert(step_id.to_string());
}

fn prune_optional_input_steps(
    recipes: &HashMap<String, Recipe>,
    expanded_recipe_refs: &[String],
    selected_step_ids: HashSet<String>,
    availability_by_step_id: &HashMap<String, bool>,
    input_bindings: &OrderedMap<Value>,
) -> HashSet<String> {
    let mut selected = selected_step_ids;

    loop {
        let mut removed_step_ids = HashSet::new();
        for recipe_id in expanded_recipe_refs {
            let Some(recipe) = recipes.get(recipe_id) else {
                continue;
            };
            for step in &recipe.steps {
                let step_id = make_execution_step_id(recipe_id, &step.id);
                if !selected.contains(&step_id)
                    || !availability_by_step_id
                        .get(&step_id)
                        .copied()
                        .unwrap_or(false)
                {
                    continue;
                }
                let unbound_optional_inputs = referenced_input_ids(recipe_id, step)
                    .into_iter()
                    .filter(|input_id| optional_input_is_unbound(recipes, input_id, input_bindings))
                    .collect::<Vec<_>>();
                if unbound_optional_inputs.is_empty() {
                    continue;
                }
                removed_step_ids.insert(step_id);
                for dependent_id in dependent_step_ids(recipe, &step.id) {
                    removed_step_ids.insert(make_execution_step_id(recipe_id, &dependent_id));
                }
            }
        }

        if removed_step_ids.is_empty() {
            return selected;
        }
        for step_id in removed_step_ids {
            selected.remove(&step_id);
        }
    }
}

fn optional_input_is_unbound(
    recipes: &HashMap<String, Recipe>,
    input_id: &str,
    input_bindings: &OrderedMap<Value>,
) -> bool {
    let Some((recipe_id, local_input_id)) = input_id.split_once('/') else {
        return false;
    };
    let Some(declaration) = recipes
        .get(recipe_id)
        .and_then(|recipe| recipe.inputs.get(local_input_id))
    else {
        return false;
    };
    !declaration.required && !input_bindings.contains_key(input_id) && declaration.default.is_null()
}

fn referenced_input_ids(recipe_id: &str, step: &Step) -> Vec<String> {
    let mut input_ids = Vec::new();
    for value in step.params.values() {
        let ParamValue::Ref(ref_value) = value else {
            continue;
        };
        if let Ok(RuntimeRef::Input { target_id }) = parse_reference(ref_value) {
            let input_id = make_execution_input_id(recipe_id, &target_id);
            if !input_ids.iter().any(|existing| existing == &input_id) {
                input_ids.push(input_id);
            }
        }
    }
    input_ids
}

fn dependent_step_ids(recipe: &Recipe, dependency_id: &str) -> HashSet<String> {
    let mut dependents = HashSet::new();
    let mut changed = true;
    while changed {
        changed = false;
        for step in &recipe.steps {
            if step.id == dependency_id || dependents.contains(&step.id) {
                continue;
            }
            if step.dependencies.iter().any(|item| item == dependency_id)
                || step
                    .dependencies
                    .iter()
                    .any(|item| dependents.contains(item))
            {
                dependents.insert(step.id.clone());
                changed = true;
            }
        }
    }
    dependents
}

fn selected_artifact_ids(
    recipes: &HashMap<String, Recipe>,
    expanded_recipe_refs: &[String],
    selected_step_ids: &HashSet<String>,
) -> HashSet<String> {
    let mut artifact_ids = HashSet::new();
    for recipe_id in expanded_recipe_refs {
        let Some(recipe) = recipes.get(recipe_id) else {
            continue;
        };
        for step in &recipe.steps {
            let step_id = make_execution_step_id(recipe_id, &step.id);
            if !selected_step_ids.contains(&step_id) {
                continue;
            }
            for artifact_id in expand_artifact_selection(
                recipe,
                step.params.get("artifacts"),
                step.params.get("artifact_groups"),
            ) {
                artifact_ids.insert(make_execution_artifact_id(recipe_id, &artifact_id));
            }
            for value in step.params.values() {
                let ParamValue::Ref(reference) = value else {
                    continue;
                };
                if let Ok(RuntimeRef::ArtifactField { target_id, .. }) = parse_reference(reference)
                {
                    artifact_ids.insert(make_execution_artifact_id(recipe_id, &target_id));
                }
            }
        }
    }
    artifact_ids
}

fn selected_input_ids(
    recipes: &HashMap<String, Recipe>,
    expanded_recipe_refs: &[String],
    selected_step_ids: &HashSet<String>,
    selected_artifact_ids: &HashSet<String>,
) -> Vec<String> {
    let mut input_ids = Vec::new();
    for recipe_id in expanded_recipe_refs {
        let Some(recipe) = recipes.get(recipe_id) else {
            continue;
        };
        for step in &recipe.steps {
            let step_id = make_execution_step_id(recipe_id, &step.id);
            if !selected_step_ids.contains(&step_id) {
                continue;
            }
            for input_id in referenced_input_ids(recipe_id, step) {
                if !input_ids.iter().any(|existing| existing == &input_id) {
                    input_ids.push(input_id);
                }
            }
        }
        for (artifact_id, artifact) in &recipe.artifacts {
            if !selected_artifact_ids.contains(&make_execution_artifact_id(recipe_id, artifact_id))
            {
                continue;
            }
            let RecipeArtifact::AppArtifact(reference) = artifact else {
                continue;
            };
            if let Some(binding) = &reference.input {
                let input_id = make_execution_input_id(recipe_id, &binding.input_id);
                if !input_ids.contains(&input_id) {
                    input_ids.push(input_id);
                }
            }
        }
    }
    input_ids
}

pub(crate) fn resolve_runtime_bindings(
    recipes: &HashMap<String, Recipe>,
    expanded_recipe_refs: &[String],
    explicit_bindings: &OrderedMap<Value>,
    user_configuration_bindings: &OrderedMap<Value>,
    device_plan_bindings: &OrderedMap<Value>,
) -> BindingResolution {
    let selected = expanded_recipe_refs
        .iter()
        .map(String::as_str)
        .collect::<HashSet<_>>();
    let layers = [
        (BindingSource::Explicit, explicit_bindings),
        (
            BindingSource::UserConfiguration,
            user_configuration_bindings,
        ),
        (BindingSource::DevicePlan, device_plan_bindings),
    ];
    let mut diagnostics = Vec::new();

    for (source, bindings) in layers {
        let mut keys = bindings.keys().collect::<Vec<_>>();
        keys.sort();
        for key in keys {
            let Some((recipe_id, input_id)) = split_binding_key(key) else {
                diagnostics.push(binding_diagnostic(
                    PlannerMessage {
                        code: "unknown_binding".to_string(),
                        message: format!("Binding '{key}' is not a qualified recipe input key."),
                        details: json!({ "input_id": key }),
                    },
                    key,
                    Some(source),
                ));
                continue;
            };
            let Some(recipe) = recipes.get(recipe_id) else {
                diagnostics.push(binding_diagnostic(
                    PlannerMessage {
                        code: "unknown_binding".to_string(),
                        message: format!("Binding '{key}' references an unknown recipe."),
                        details: json!({ "input_id": key }),
                    },
                    key,
                    Some(source),
                ));
                continue;
            };
            if !recipe.inputs.contains_key(input_id) {
                diagnostics.push(binding_diagnostic(
                    PlannerMessage {
                        code: "unknown_binding".to_string(),
                        message: format!("Binding '{key}' references an unknown input."),
                        details: json!({ "input_id": key }),
                    },
                    key,
                    Some(source),
                ));
                continue;
            }
            if !selected.contains(recipe_id) {
                diagnostics.push(binding_diagnostic(
                    PlannerMessage {
                        code: "binding_recipe_not_selected".to_string(),
                        message: format!(
                            "Binding '{key}' is outside the selected recipe dependency set."
                        ),
                        details: json!({ "input_id": key }),
                    },
                    key,
                    Some(source),
                ));
            }
        }
    }

    let mut resolved_inputs = Vec::new();
    for recipe_id in expanded_recipe_refs {
        let Some(recipe) = recipes.get(recipe_id) else {
            continue;
        };
        for (input_id, declaration) in &recipe.inputs {
            let key = make_execution_input_id(recipe_id, input_id);
            let (raw_value, source) = explicit_bindings
                .get(&key)
                .map(|value| (Some(value.clone()), Some(BindingSource::Explicit)))
                .or_else(|| {
                    user_configuration_bindings
                        .get(&key)
                        .map(|value| (Some(value.clone()), Some(BindingSource::UserConfiguration)))
                })
                .or_else(|| {
                    device_plan_bindings
                        .get(&key)
                        .map(|value| (Some(value.clone()), Some(BindingSource::DevicePlan)))
                })
                .unwrap_or_else(|| {
                    if declaration.default.is_null() {
                        (None, None)
                    } else {
                        (
                            Some(declaration.default.clone()),
                            Some(BindingSource::RecipeDefault),
                        )
                    }
                });
            let value = raw_value.map(|value| normalize_binding_value(declaration, value));

            if let Some(value) = &value {
                diagnostics.extend(
                    validate_binding_value(&key, declaration, value)
                        .into_iter()
                        .map(|message| binding_diagnostic(message, &key, source)),
                );
            } else if declaration.required {
                diagnostics.push(binding_diagnostic(
                    PlannerMessage {
                        code: "binding_missing".to_string(),
                        message: format!("Required binding '{key}' is missing."),
                        details: json!({ "input_id": key }),
                    },
                    &key,
                    None,
                ));
            }

            resolved_inputs.push(ResolvedInputBinding {
                key,
                recipe_id: recipe_id.clone(),
                input_id: input_id.clone(),
                type_name: declaration.type_name.clone(),
                value,
                source,
            });
        }
    }

    BindingResolution {
        resolved_inputs,
        diagnostics,
    }
}

fn split_binding_key(key: &str) -> Option<(&str, &str)> {
    let (recipe_id, input_id) = key.split_once('/')?;
    (!recipe_id.is_empty() && !input_id.is_empty() && !input_id.contains('/'))
        .then_some((recipe_id, input_id))
}

fn binding_diagnostic(
    planner_message: PlannerMessage,
    key: &str,
    provenance: Option<BindingSource>,
) -> BindingDiagnostic {
    let mut details = planner_message.details.clone();
    if let Value::Object(object) = &mut details {
        object.insert("key".to_string(), Value::String(key.to_string()));
        object.insert(
            "provenance".to_string(),
            provenance.map_or(Value::Null, |source| {
                serde_json::to_value(source).expect("binding source should serialize")
            }),
        );
    }
    BindingDiagnostic {
        code: planner_message.code.clone(),
        message: planner_message.message.clone(),
        key: key.to_string(),
        provenance,
        details,
        planner_message,
    }
}

pub(crate) fn validate_binding_value(
    input_id: &str,
    declaration: &crate::model::InputDeclaration,
    value: &Value,
) -> Vec<PlannerMessage> {
    let mut errors = Vec::new();
    if !declaration.value_matches_type(value) {
        return vec![PlannerMessage {
            code: "binding_validation_failed".to_string(),
            message: format!(
                "Input '{input_id}' requires a value compatible with type '{}'.",
                declaration.type_name
            ),
            details: json!({ "input_id": input_id, "expected_type": declaration.type_name }),
        }];
    }
    let values = declaration
        .binding_items(value)
        .expect("type-compatible list inputs should expose binding items");

    if declaration.required && values.is_empty() {
        errors.push(PlannerMessage {
            code: "binding_validation_failed".to_string(),
            message: format!("Input '{input_id}' requires at least one value."),
            details: json!({ "input_id": input_id }),
        });
        return errors;
    }

    let mut canonical_paths = HashMap::<std::path::PathBuf, usize>::new();
    for (entry_index, raw_value) in values.into_iter().enumerate() {
        if declaration.type_name == "enum"
            && !declaration
                .options
                .iter()
                .any(|option| option.value == *raw_value)
        {
            errors.push(PlannerMessage {
                code: "binding_validation_failed".to_string(),
                message: format!("Input '{input_id}' must use a declared enum option."),
                details: json!({
                    "input_id": input_id,
                    "expected": declaration.options.iter().map(|option| option.value.clone()).collect::<Vec<_>>(),
                }),
            });
            continue;
        }
        let Some(raw_path) = raw_value.as_str() else {
            continue;
        };
        if declaration.validation.must_exist && input_uses_host_path(&declaration.type_name) {
            let path = Path::new(raw_path);
            let expected_kind = declaration.validation.path_kind.as_deref().or(
                match declaration.type_name.as_str() {
                    "file" => Some("file"),
                    "directory" => Some("directory"),
                    _ => None,
                },
            );
            match fs::metadata(path) {
                Ok(metadata) => {
                    let kind_matches = match expected_kind {
                        Some("file") => metadata.is_file(),
                        Some("directory") => metadata.is_dir(),
                        _ => true,
                    };
                    if !kind_matches {
                        errors.push(PlannerMessage {
                            code: "binding_path_kind_mismatch".to_string(),
                            message: format!(
                                "Input '{input_id}' must reference an existing {}.",
                                expected_kind.unwrap_or("host path")
                            ),
                            details: json!({
                                "input_id": input_id,
                                "expected_path_kind": expected_kind,
                                "entry_index": entry_index,
                            }),
                        });
                    }
                }
                Err(_) => errors.push(PlannerMessage {
                    code: "binding_path_missing".to_string(),
                    message: format!(
                        "Input '{input_id}' must reference an existing {}.",
                        expected_kind.unwrap_or("host path")
                    ),
                    details: json!({
                        "input_id": input_id,
                        "expected_path_kind": expected_kind,
                        "entry_index": entry_index,
                    }),
                }),
            }
        }
        if !declaration.validation.allowed_prefixes.is_empty()
            && !declaration
                .validation
                .allowed_prefixes
                .iter()
                .any(|prefix| path_has_prefix(raw_path, prefix))
        {
            errors.push(PlannerMessage {
                code: "binding_validation_failed".to_string(),
                message: format!("Input '{input_id}' is outside its allowed path prefixes."),
                details: json!({
                    "input_id": input_id,
                    "allowed_prefixes": declaration.validation.allowed_prefixes,
                    "entry_index": entry_index,
                }),
            });
        }
        if !declaration.validation.allowed_extensions.is_empty()
            && extension_is_disallowed(raw_path, &declaration.validation.allowed_extensions)
        {
            errors.push(PlannerMessage {
                code: "binding_extension_unsupported".to_string(),
                message: format!("Input '{input_id}' has an unsupported path extension."),
                details: json!({
                    "input_id": input_id,
                    "allowed_extensions": declaration.validation.allowed_extensions,
                    "entry_index": entry_index,
                }),
            });
        }
        if input_uses_host_path(&declaration.type_name) {
            let identity = fs::canonicalize(raw_path)
                .unwrap_or_else(|_| std::path::PathBuf::from(normalize_path_string(raw_path)));
            if let Some(first_entry_index) = canonical_paths.insert(identity, entry_index) {
                errors.push(PlannerMessage {
                    code: "binding_duplicate_path".to_string(),
                    message: format!("Input '{input_id}' contains the same path more than once."),
                    details: json!({
                        "input_id": input_id,
                        "entry_index": entry_index,
                        "first_entry_index": first_entry_index,
                    }),
                });
            }
        }
    }
    errors
}

fn input_uses_host_path(type_name: &str) -> bool {
    matches!(type_name, "file" | "directory" | "path" | "path_list")
}

fn path_has_prefix(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

fn emit_execution_inputs(
    recipes: &HashMap<String, Recipe>,
    input_ids: &[String],
    input_bindings: &OrderedMap<Value>,
) -> Vec<ExecutionInputValue> {
    input_ids
        .iter()
        .filter_map(|input_id| {
            let (recipe_id, local_input_id) = input_id.split_once('/')?;
            let declaration = recipes.get(recipe_id)?.inputs.get(local_input_id)?;
            let value = binding_value(declaration, input_id, input_bindings)?;
            Some(ExecutionInputValue {
                id: input_id.clone(),
                value: binding_to_runtime_value(declaration, value),
            })
        })
        .collect()
}

fn binding_value(
    declaration: &crate::model::InputDeclaration,
    input_id: &str,
    input_bindings: &OrderedMap<Value>,
) -> Option<Value> {
    let value = input_bindings
        .get(input_id)
        .cloned()
        .or_else(|| (!declaration.default.is_null()).then(|| declaration.default.clone()))?;
    Some(normalize_binding_value(declaration, value))
}

fn normalize_binding_value(declaration: &crate::model::InputDeclaration, value: Value) -> Value {
    if !matches!(
        declaration.type_name.as_str(),
        "file" | "directory" | "path"
    ) {
        return value;
    }
    if declaration.multiple {
        let Value::Array(items) = value else {
            return value;
        };
        return Value::Array(
            items
                .into_iter()
                .map(|item| match item {
                    Value::String(path) => Value::String(normalize_path_string(&path)),
                    other => other,
                })
                .collect(),
        );
    }
    match value {
        Value::String(path) => Value::String(normalize_path_string(&path)),
        other => other,
    }
}

fn normalize_path_string(raw_value: &str) -> String {
    let expanded = expand_user_path(raw_value);
    let path = Path::new(&expanded);
    if path.is_absolute() {
        return expanded;
    }
    std::env::current_dir()
        .map(|current_dir| current_dir.join(path).to_string_lossy().to_string())
        .unwrap_or(expanded)
}

fn expand_user_path(raw_value: &str) -> String {
    if raw_value == "~" {
        return std::env::var("HOME").unwrap_or_else(|_| raw_value.to_string());
    }
    let Some(rest) = raw_value.strip_prefix("~/") else {
        return raw_value.to_string();
    };
    std::env::var("HOME")
        .map(|home| Path::new(&home).join(rest).to_string_lossy().to_string())
        .unwrap_or_else(|_| raw_value.to_string())
}

fn extension_is_disallowed(raw_path: &str, allowed_extensions: &[String]) -> bool {
    let Some(extension) = Path::new(raw_path)
        .extension()
        .and_then(|extension| extension.to_str())
    else {
        return false;
    };
    let normalized = format!(".{}", extension.to_lowercase());
    !allowed_extensions
        .iter()
        .filter_map(|allowed| normalize_allowed_extension(allowed))
        .any(|allowed| allowed == normalized)
}

fn normalize_allowed_extension(extension: &str) -> Option<String> {
    let normalized = extension.trim().to_lowercase();
    if normalized.is_empty() {
        return None;
    }
    if normalized.starts_with('.') {
        Some(normalized)
    } else {
        Some(format!(".{normalized}"))
    }
}

fn binding_to_runtime_value(
    declaration: &crate::model::InputDeclaration,
    value: Value,
) -> RuntimeValue {
    if declaration.multiple {
        let (type_name, location) = match declaration.type_name.as_str() {
            "string" | "enum" => ("string_list", None),
            "device_path" => ("path_list", Some("device".to_string())),
            _ => ("path_list", Some("host".to_string())),
        };
        return RuntimeValue {
            type_name: type_name.to_string(),
            value,
            location,
        };
    }
    let (runtime_type, location) = match declaration.type_name.as_str() {
        "file" => ("file_path", Some("host".to_string())),
        "directory" => ("directory_path", Some("host".to_string())),
        "path" => ("path", Some("host".to_string())),
        "device_path" => ("device_path", Some("device".to_string())),
        "setup_location_ref" => (
            crate::runtime_refs::input_value_type(&declaration.type_name, declaration.multiple),
            None,
        ),
        "enum" | "string" => ("string", None),
        "integer" => ("integer", None),
        "number" => ("number", None),
        "boolean" => ("boolean", None),
        "string_list" => ("string_list", None),
        "path_list" => ("path_list", Some("host".to_string())),
        "object" => ("object", None),
        _ => ("null", None),
    };
    RuntimeValue {
        type_name: runtime_type.to_string(),
        value,
        location,
    }
}

fn has_dependency_ancestor(
    step: &Step,
    ancestor_id: &str,
    steps_by_id: &HashMap<&str, &Step>,
    visited: &mut HashSet<String>,
) -> bool {
    step.dependencies.iter().any(|dependency| {
        if dependency == ancestor_id {
            return true;
        }
        if !visited.insert(dependency.clone()) {
            return false;
        }
        steps_by_id.get(dependency.as_str()).is_some_and(|parent| {
            has_dependency_ancestor(parent, ancestor_id, steps_by_id, visited)
        })
    })
}

fn emit_execution_artifacts(
    recipes: &HashMap<String, Recipe>,
    expanded_recipe_refs: &[String],
    app_definitions: &HashMap<String, AppDefinitionV1>,
    selected_artifact_ids: &HashSet<String>,
) -> Vec<ExecutionArtifact> {
    let mut artifacts = Vec::new();
    for recipe_id in expanded_recipe_refs {
        let Some(recipe) = recipes.get(recipe_id) else {
            continue;
        };
        for (artifact_id, artifact) in &recipe.artifacts {
            let (source, app_provenance, cache) = match artifact {
                RecipeArtifact::RemoteFile(artifact) => (
                    ExecutionArtifactSource::RemoteFile {
                        url: artifact.url.clone(),
                    },
                    None,
                    artifact.cache.clone(),
                ),
                RecipeArtifact::AppArtifact(reference) => {
                    let Some((source, app_provenance)) =
                        app_authority::execution_app_artifact_projection(
                            reference,
                            recipe_id,
                            app_definitions,
                        )
                    else {
                        continue;
                    };
                    let execution_id = make_execution_artifact_id(recipe_id, artifact_id);
                    if matches!(source, ExecutionArtifactSource::LocalInput { .. })
                        && !selected_artifact_ids.contains(&execution_id)
                    {
                        continue;
                    }
                    (source, Some(app_provenance), reference.cache.clone())
                }
            };
            artifacts.push(ExecutionArtifact {
                id: make_execution_artifact_id(recipe_id, artifact_id),
                type_name: "remote_file".to_string(),
                source,
                cache,
                app_provenance,
            });
        }
    }
    artifacts
}

fn execution_constraints(
    capabilities: &[String],
    constraints: &StepConstraints,
    recipe_id: &str,
) -> ExecutionStepConstraints {
    ExecutionStepConstraints {
        capabilities: capabilities.to_vec(),
        conflicts_with: constraints
            .conflicts_with
            .iter()
            .map(|conflict_id| make_execution_step_id(recipe_id, conflict_id))
            .collect(),
    }
}

fn validate_artifact_selections(
    recipes: &HashMap<String, Recipe>,
    steps: &[(String, String, Step)],
) -> Vec<PlannerMessage> {
    let mut errors = Vec::new();
    for (_, recipe_id, step) in steps {
        if !matches!(
            step.type_name.as_str(),
            "resolve_artifacts" | "extract_artifacts"
        ) {
            continue;
        }
        let Some(recipe) = recipes.get(recipe_id) else {
            continue;
        };
        errors.extend(validate_artifact_selection(recipe, step));
    }
    errors
}

fn validate_artifact_selection(recipe: &Recipe, step: &Step) -> Vec<PlannerMessage> {
    let mut errors = Vec::new();
    let mut expanded = Vec::<(String, &'static str)>::new();

    for artifact_id in string_list(step.params.get("artifacts")) {
        if !recipe.artifacts.contains_key(&artifact_id) {
            errors.push(PlannerMessage {
                code: "unknown_artifact_ref".to_string(),
                message: format!(
                    "Step '{}' references unknown artifact '{}'.",
                    step.id, artifact_id
                ),
                details: json!({
                    "recipe_ref": recipe.id,
                    "step_id": step.id,
                    "param": "artifacts",
                    "artifact_id": artifact_id,
                }),
            });
        }
        expanded.push((artifact_id, "artifacts"));
    }

    for group_id in string_list(step.params.get("artifact_groups")) {
        let Some(group_artifacts) = recipe.artifact_groups.get(&group_id) else {
            errors.push(PlannerMessage {
                code: "unknown_artifact_group_ref".to_string(),
                message: format!(
                    "Step '{}' references unknown artifact group '{}'.",
                    step.id, group_id
                ),
                details: json!({
                    "recipe_ref": recipe.id,
                    "step_id": step.id,
                    "param": "artifact_groups",
                    "group_id": group_id,
                }),
            });
            continue;
        };
        for artifact_id in group_artifacts {
            if !recipe.artifacts.contains_key(artifact_id) {
                errors.push(PlannerMessage {
                    code: "unknown_artifact_ref".to_string(),
                    message: format!(
                        "Step '{}' references unknown artifact '{}' in artifact group '{}'.",
                        step.id, artifact_id, group_id
                    ),
                    details: json!({
                        "recipe_ref": recipe.id,
                        "step_id": step.id,
                        "param": "artifact_groups",
                        "group_id": group_id,
                        "artifact_id": artifact_id,
                    }),
                });
            }
            expanded.push((artifact_id.clone(), "artifact_groups"));
        }
    }

    let mut seen = HashMap::<String, &'static str>::new();
    let mut duplicate_ids = HashSet::<String>::new();
    for (artifact_id, param) in expanded {
        if seen.insert(artifact_id.clone(), param).is_some()
            && duplicate_ids.insert(artifact_id.clone())
        {
            errors.push(PlannerMessage {
                code: "duplicate_artifact_selection".to_string(),
                message: format!(
                    "Step '{}' resolves duplicate artifact id '{}' after artifact group expansion.",
                    step.id, artifact_id
                ),
                details: json!({
                    "recipe_ref": recipe.id,
                    "step_id": step.id,
                    "param": param,
                    "duplicate_artifact_id": artifact_id,
                }),
            });
        }
    }

    errors
}

fn validate_step_param_contracts(
    recipes: &HashMap<String, Recipe>,
    steps: &[(String, String, Step)],
) -> Vec<PlannerMessage> {
    // This pass validates only the emitted-step contract matrix. Ref-valued params are
    // checked for authored `{ref: ...}` shape here; target parsing, shorthand
    // refs, and explicit output rewrites remain owned by the reference-rewrite pass.
    let mut errors = Vec::new();
    for (_, recipe_id, step) in steps {
        if !is_emitted_step_type(&step.type_name) {
            continue;
        }
        let Some(spec) = step_specs::authored_step_spec_for(step) else {
            continue;
        };
        let normalized = params_with_defaults(step);
        errors.extend(validate_unknown_params(recipe_id, step, &spec));
        errors.extend(validate_spec_param_contracts(
            recipes,
            recipe_id,
            step,
            &spec,
            &normalized,
        ));
        errors.extend(validate_focused_param_values(
            recipes,
            recipe_id,
            step,
            &normalized,
        ));
    }
    errors
}

fn is_emitted_step_type(step_type: &str) -> bool {
    matches!(
        step_type,
        "copy_files"
            | "extract_artifacts"
            | "extract_archive"
            | "install_apk"
            | "wait"
            | "grant_permissions"
            | "launch_app"
            | "force_stop_app"
    )
}

fn validate_unknown_params(
    recipe_id: &str,
    step: &Step,
    spec: &step_specs::StepSpecDto,
) -> Vec<PlannerMessage> {
    let expected = spec.params.keys().cloned().collect::<HashSet<_>>();
    let mut unexpected = step
        .params
        .keys()
        .filter(|param_name| !expected.contains(*param_name))
        .cloned()
        .collect::<Vec<_>>();
    unexpected.sort();

    unexpected
        .into_iter()
        .map(|param_name| {
            param_contract_message(
                "unknown_param",
                format!(
                    "Param '{}' is not supported for step type '{}'.",
                    param_name, step.type_name
                ),
                recipe_id,
                step,
                &param_name,
                expected_param_names(spec),
                step.params
                    .get(&param_name)
                    .map(param_value_to_json)
                    .unwrap_or(Value::Null),
            )
        })
        .collect()
}

fn validate_spec_param_contracts(
    recipes: &HashMap<String, Recipe>,
    recipe_id: &str,
    step: &Step,
    spec: &step_specs::StepSpecDto,
    normalized: &OrderedMap<ParamValue>,
) -> Vec<PlannerMessage> {
    let mut errors = Vec::new();
    for (param_name, param_spec) in &spec.params {
        let Some(value) = normalized.get(param_name) else {
            continue;
        };
        match value {
            ParamValue::AppTarget(_) if !accepts_param_source(param_spec, "app_target") => {
                errors.push(param_contract_message(
                    "invalid_param_source",
                    format!(
                        "Param '{param_name}' does not accept App Targets for step type '{}'.",
                        step.type_name
                    ),
                    recipe_id,
                    step,
                    param_name,
                    json!(param_spec.accepted_sources),
                    param_value_to_json(value),
                ));
            }
            ParamValue::Literal(_) if !accepts_param_source(param_spec, "literal") => {
                errors.push(param_contract_message(
                    "invalid_param_source",
                    format!(
                        "Param '{}' does not accept literal values for step type '{}'.",
                        param_name, step.type_name
                    ),
                    recipe_id,
                    step,
                    param_name,
                    json!(param_spec.accepted_sources),
                    param_value_to_json(value),
                ));
            }
            ParamValue::Ref(ref_value) => errors.extend(validate_ref_param_contract(
                recipes, recipe_id, step, param_name, ref_value, param_spec,
            )),
            _ => {}
        }
    }
    errors
}

fn accepts_param_source(spec: &step_specs::StepParamDto, source: &str) -> bool {
    spec.accepted_sources
        .iter()
        .any(|accepted| accepted == source)
}

fn validate_ref_param_contract(
    recipes: &HashMap<String, Recipe>,
    recipe_id: &str,
    step: &Step,
    param_name: &str,
    ref_value: &str,
    spec: &step_specs::StepParamDto,
) -> Vec<PlannerMessage> {
    let Ok(reference) = parse_reference(ref_value) else {
        return Vec::new();
    };
    let source = reference.source_kind();
    if !accepts_param_source(spec, source) {
        return vec![param_contract_message(
            "invalid_param_source",
            format!(
                "Param '{}' does not accept {} values for step type '{}'.",
                param_name, source, step.type_name
            ),
            recipe_id,
            step,
            param_name,
            json!(spec.accepted_sources),
            param_value_to_json(&ParamValue::Ref(ref_value.to_string())),
        )];
    }

    let Some(recipe) = recipes.get(recipe_id) else {
        return Vec::new();
    };
    let value_type = reference_value_type(recipe, reference);
    let Some(value_type) = value_type else {
        return Vec::new();
    };
    if spec
        .accepted_value_types
        .iter()
        .any(|accepted| accepted == &value_type)
    {
        return Vec::new();
    }
    vec![param_contract_message(
        "invalid_param_value_type",
        format!(
            "Param '{}' does not accept value type '{}' for step type '{}'.",
            param_name, value_type, step.type_name
        ),
        recipe_id,
        step,
        param_name,
        json!(spec.accepted_value_types),
        json!({ "ref": ref_value, "valueType": value_type }),
    )]
}

fn validate_setup_location_input_consumers(
    recipes: &HashMap<String, Recipe>,
    expanded_recipe_refs: &[String],
) -> Vec<PlannerMessage> {
    fn is_setup_input(recipe: &Recipe, input_id: &str) -> bool {
        recipe
            .inputs
            .get(input_id)
            .is_some_and(|input| input.type_name == "setup_location_ref")
    }

    fn references_setup_input(recipe: &Recipe, value: &str) -> bool {
        matches!(parse_reference(value), Ok(RuntimeRef::Input { target_id }) if is_setup_input(recipe, &target_id))
    }

    fn json_references_setup_input(recipe: &Recipe, value: &Value) -> bool {
        match value {
            Value::Object(object) => {
                object
                    .get("ref")
                    .and_then(Value::as_str)
                    .is_some_and(|reference| references_setup_input(recipe, reference))
                    || object
                        .values()
                        .any(|value| json_references_setup_input(recipe, value))
            }
            Value::Array(values) => values
                .iter()
                .any(|value| json_references_setup_input(recipe, value)),
            _ => false,
        }
    }

    let mut errors = Vec::new();
    for recipe_id in expanded_recipe_refs {
        let Some(recipe) = recipes.get(recipe_id) else {
            continue;
        };
        if matches!(
            recipe.config.as_ref().map(|config| &config.base),
            Some(crate::model::RecipeConfigurationBaseV1::Input(input_id))
                if is_setup_input(recipe, input_id)
        ) {
            errors.push(setup_location_consumer_error(
                recipe_id,
                "recipe configuration base",
            ));
        }
        for artifact in recipe.artifacts.values() {
            if let RecipeArtifact::AppArtifact(reference) = artifact {
                if reference
                    .input
                    .as_ref()
                    .is_some_and(|input| is_setup_input(recipe, &input.input_id))
                {
                    errors.push(setup_location_consumer_error(
                        recipe_id,
                        "App Artifact input",
                    ));
                }
            }
        }
        for step in &recipe.steps {
            for condition in step.skip_if.iter().chain(&step.verify) {
                if condition
                    .params
                    .values()
                    .any(|value| json_references_setup_input(recipe, value))
                {
                    errors.push(setup_location_consumer_error(
                        recipe_id,
                        &format!("step '{}' condition", step.id),
                    ));
                }
            }
        }
    }
    errors
}

fn setup_location_consumer_error(recipe_id: &str, consumer: &str) -> PlannerMessage {
    PlannerMessage {
        code: "unsupported_setup_location_consumer".to_string(),
        message: format!(
            "Setup Location references are supported only as copy_files destinations; {consumer} is unsupported."
        ),
        details: json!({ "recipe_ref": recipe_id, "consumer": consumer }),
    }
}

/// Return the declared runtime type of a reference in its Recipe. The same
/// type contract governs ordinary parameters and App Target copy-kind checks.
fn reference_value_type(recipe: &Recipe, reference: RuntimeRef) -> Option<String> {
    match reference {
        RuntimeRef::Input { target_id } => recipe
            .inputs
            .get(&target_id)
            .map(|input| input_value_type(&input.type_name, input.multiple).to_string()),
        RuntimeRef::ArtifactField { target_id, field } => recipe
            .artifacts
            .contains_key(&target_id)
            .then(|| artifact_field_value_type(&field).map(ToString::to_string))
            .flatten(),
        RuntimeRef::StepShorthand { target_id } => recipe
            .steps
            .iter()
            .find(|candidate| candidate.id == target_id)
            .and_then(primary_output_value_type),
        RuntimeRef::StepOutput { target_id, field } => recipe
            .steps
            .iter()
            .find(|candidate| candidate.id == target_id)
            .and_then(|candidate| step_output_value_type(candidate, &field)),
    }
}

fn primary_output_value_type(step: &Step) -> Option<String> {
    let spec = step_specs::step_spec_for(&step.type_name)?;
    let primary = spec.primary_output_name?;
    spec.outputs
        .into_iter()
        .find(|output| output.name == primary)
        .map(|output| output.value_type)
}

fn step_output_value_type(step: &Step, field: &str) -> Option<String> {
    step_specs::step_spec_for(&step.type_name)?
        .outputs
        .into_iter()
        .find(|output| output.name == field)
        .map(|output| output.value_type)
}

fn validate_focused_param_values(
    recipes: &HashMap<String, Recipe>,
    recipe_id: &str,
    step: &Step,
    normalized: &OrderedMap<ParamValue>,
) -> Vec<PlannerMessage> {
    match step.type_name.as_str() {
        "copy_files" => validate_copy_files_param_values(recipe_id, step, normalized),
        "extract_artifacts" => {
            validate_extract_artifacts_param_values(recipes, recipe_id, step, normalized)
        }
        "extract_archive" => validate_extract_archive_param_values(recipe_id, step, normalized),
        "install_apk" => validate_install_apk_param_values(recipe_id, step, normalized),
        "grant_permissions" => {
            app_permissions::validate_app_permission_param_values(recipe_id, step, normalized)
        }
        "wait" => validate_wait_param_values(recipe_id, step, normalized),
        _ => Vec::new(),
    }
}

fn validate_copy_files_param_values(
    recipe_id: &str,
    step: &Step,
    normalized: &OrderedMap<ParamValue>,
) -> Vec<PlannerMessage> {
    let mut errors = Vec::new();
    errors.extend(require_param(
        recipe_id,
        step,
        normalized,
        "source",
        json!(["input_ref", "artifact_ref", "step_output_ref"]),
    ));
    errors.extend(require_param(
        recipe_id,
        step,
        normalized,
        "dest",
        json!(["literal", "input_ref"]),
    ));
    errors.extend(validate_enum_param(
        recipe_id,
        step,
        normalized,
        "copy_policy",
        &["merge", "replace", "sync", "create_only"],
    ));
    if matches!(
        normalized.get("copy_policy"),
        Some(ParamValue::Literal(Value::String(policy))) if policy == "create_only"
    ) {
        let supported_target = matches!(
            recipe_id,
            "app.retroarch.provision" | "app.retroarch.configure"
        ) && step.id == "seed_retroarch_cfg"
            && step.app_ref.as_deref() == Some("retroarch")
            && matches!(
                step.params.get("source"),
                Some(ParamValue::Ref(reference)) if reference == "inputs.retroarch_cfg"
            )
            && matches!(
                step.params.get("dest"),
                Some(ParamValue::AppTarget(target)) if target == "config"
            );
        if !supported_target {
            errors.push(PlannerMessage {
                code: "copy_policy_create_only_scope_invalid".to_string(),
                message: "The create_only copy policy is supported only for the RetroArch config file action."
                    .to_string(),
                details: json!({
                    "recipe_ref": recipe_id,
                    "step_id": step.id,
                    "param": "copy_policy",
                }),
            });
        }
    }
    errors
}

fn validate_extract_artifacts_param_values(
    recipes: &HashMap<String, Recipe>,
    recipe_id: &str,
    step: &Step,
    normalized: &OrderedMap<ParamValue>,
) -> Vec<PlannerMessage> {
    let mut errors = Vec::new();
    errors.extend(validate_literal_list_param(
        recipe_id,
        step,
        normalized,
        "artifacts",
    ));
    errors.extend(validate_literal_list_param(
        recipe_id,
        step,
        normalized,
        "artifact_groups",
    ));
    errors.extend(validate_enum_param(
        recipe_id,
        step,
        normalized,
        "extract_on",
        &["host", "device"],
    ));
    if errors.is_empty() && normalized_artifact_selection_is_empty(recipes, recipe_id, normalized) {
        errors.push(param_contract_message(
            "missing_required_param",
            "Param 'artifacts' must select at least one artifact directly or through artifact_groups."
                .to_string(),
            recipe_id,
            step,
            "artifacts",
            json!("literal list via artifacts or artifact_groups"),
            Value::Null,
        ));
    }
    errors
}

fn validate_extract_archive_param_values(
    recipe_id: &str,
    step: &Step,
    normalized: &OrderedMap<ParamValue>,
) -> Vec<PlannerMessage> {
    let mut errors = Vec::new();
    errors.extend(require_param(
        recipe_id,
        step,
        normalized,
        "archive",
        json!("ref"),
    ));
    errors.extend(validate_enum_param(
        recipe_id,
        step,
        normalized,
        "extract_on",
        &["host", "device"],
    ));
    errors.extend(validate_bool_param(recipe_id, step, normalized, "cleanup"));

    match literal_string(normalized.get("extract_on")).as_deref() {
        Some("device") => {
            errors.extend(require_param(
                recipe_id,
                step,
                normalized,
                "dest",
                json!("literal when extract_on is device"),
            ));
            errors.extend(validate_literal_mode_if_present(
                recipe_id,
                step,
                normalized,
                "dest",
                json!("literal when extract_on is device"),
            ));
            errors.extend(validate_literal_mode_if_present(
                recipe_id,
                step,
                normalized,
                "device_temp_path",
                json!("literal"),
            ));
        }
        Some("host") => {
            for param_name in ["dest", "device_temp_path"] {
                if let Some(value) = step.params.get(param_name) {
                    errors.push(param_contract_message(
                        "invalid_param_value",
                        format!(
                            "Param '{}' is only valid when extract_archive.extract_on is 'device'.",
                            param_name
                        ),
                        recipe_id,
                        step,
                        param_name,
                        json!("only valid when extract_on is device"),
                        param_value_to_json(value),
                    ));
                }
            }
        }
        _ => {}
    }

    errors
}

fn validate_install_apk_param_values(
    recipe_id: &str,
    step: &Step,
    normalized: &OrderedMap<ParamValue>,
) -> Vec<PlannerMessage> {
    let mut errors = Vec::new();
    errors.extend(require_param(
        recipe_id,
        step,
        normalized,
        "app",
        json!("ref"),
    ));
    errors.extend(validate_bool_param(
        recipe_id,
        step,
        normalized,
        "replace_existing",
    ));
    errors
}

fn validate_wait_param_values(
    recipe_id: &str,
    step: &Step,
    normalized: &OrderedMap<ParamValue>,
) -> Vec<PlannerMessage> {
    let mut errors = Vec::new();
    errors.extend(require_param(
        recipe_id,
        step,
        normalized,
        "duration_ms",
        json!("literal positive integer"),
    ));
    if let Some(value) = normalized.get("duration_ms") {
        if matches!(value, ParamValue::Ref(_)) {
            return errors;
        }
        if !matches!(value, ParamValue::Literal(value) if is_positive_integer(value)) {
            errors.push(param_contract_message(
                "invalid_param_value",
                "Param 'duration_ms' must be a positive integer for step type 'wait'.".to_string(),
                recipe_id,
                step,
                "duration_ms",
                json!("literal positive integer"),
                param_value_to_json(value),
            ));
        }
    }
    errors
}

fn sorted_unsupported_fields(item: &Map<String, Value>, allowed_fields: &[&str]) -> Vec<String> {
    let allowed = allowed_fields.iter().copied().collect::<HashSet<_>>();
    let mut unsupported = item
        .keys()
        .filter(|field_name| !allowed.contains(field_name.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    unsupported.sort();
    unsupported
}

fn require_param(
    recipe_id: &str,
    step: &Step,
    normalized: &OrderedMap<ParamValue>,
    param_name: &str,
    expected: Value,
) -> Vec<PlannerMessage> {
    if normalized.contains_key(param_name) {
        return Vec::new();
    }
    vec![param_contract_message(
        "missing_required_param",
        format!(
            "Param '{}' is required for step type '{}'.",
            param_name, step.type_name
        ),
        recipe_id,
        step,
        param_name,
        expected,
        Value::Null,
    )]
}

fn validate_literal_mode_if_present(
    recipe_id: &str,
    step: &Step,
    normalized: &OrderedMap<ParamValue>,
    param_name: &str,
    expected: Value,
) -> Vec<PlannerMessage> {
    let Some(value) = normalized.get(param_name) else {
        return Vec::new();
    };
    if matches!(value, ParamValue::Literal(_)) {
        return Vec::new();
    }
    vec![param_contract_message(
        "invalid_param_mode",
        format!(
            "Param '{}' must be a literal for step type '{}'.",
            param_name, step.type_name
        ),
        recipe_id,
        step,
        param_name,
        expected,
        param_value_to_json(value),
    )]
}

fn validate_literal_list_param(
    recipe_id: &str,
    step: &Step,
    normalized: &OrderedMap<ParamValue>,
    param_name: &str,
) -> Vec<PlannerMessage> {
    let Some(value) = normalized.get(param_name) else {
        return Vec::new();
    };
    if matches!(value, ParamValue::Ref(_)) {
        return Vec::new();
    }
    if matches!(value, ParamValue::Literal(Value::Array(_))) {
        return Vec::new();
    }
    vec![param_contract_message(
        "invalid_param_value",
        format!(
            "Param '{}' must be a literal list for step type '{}'.",
            param_name, step.type_name
        ),
        recipe_id,
        step,
        param_name,
        json!("literal list"),
        param_value_to_json(value),
    )]
}

fn validate_bool_param(
    recipe_id: &str,
    step: &Step,
    normalized: &OrderedMap<ParamValue>,
    param_name: &str,
) -> Vec<PlannerMessage> {
    let Some(value) = normalized.get(param_name) else {
        return Vec::new();
    };
    if matches!(value, ParamValue::Ref(_)) {
        return Vec::new();
    }
    if matches!(value, ParamValue::Literal(Value::Bool(_))) {
        return Vec::new();
    }
    vec![param_contract_message(
        "invalid_param_value",
        format!(
            "Param '{}' must be a literal bool for step type '{}'.",
            param_name, step.type_name
        ),
        recipe_id,
        step,
        param_name,
        json!("literal bool"),
        param_value_to_json(value),
    )]
}

fn validate_enum_param(
    recipe_id: &str,
    step: &Step,
    normalized: &OrderedMap<ParamValue>,
    param_name: &str,
    allowed: &[&str],
) -> Vec<PlannerMessage> {
    let Some(value) = normalized.get(param_name) else {
        return Vec::new();
    };
    if matches!(value, ParamValue::Ref(_)) {
        return Vec::new();
    }
    if let Some(raw_value) = literal_string(Some(value)) {
        if allowed
            .iter()
            .any(|allowed_value| *allowed_value == raw_value)
        {
            return Vec::new();
        }
    }
    vec![param_contract_message(
        "invalid_enum_value",
        format!(
            "Param '{}' must be one of {} for step type '{}'.",
            param_name,
            allowed.join(", "),
            step.type_name
        ),
        recipe_id,
        step,
        param_name,
        json!(allowed),
        param_value_to_json(value),
    )]
}

fn normalized_artifact_selection_is_empty(
    recipes: &HashMap<String, Recipe>,
    recipe_id: &str,
    normalized: &OrderedMap<ParamValue>,
) -> bool {
    let mut selected = string_list(normalized.get("artifacts"));
    if let Some(recipe) = recipes.get(recipe_id) {
        for group_id in string_list(normalized.get("artifact_groups")) {
            if let Some(group_artifacts) = recipe.artifact_groups.get(&group_id) {
                selected.extend(group_artifacts.clone());
            } else {
                selected.push(group_id);
            }
        }
    } else {
        selected.extend(string_list(normalized.get("artifact_groups")));
    }
    selected.is_empty()
}

fn literal_string(value: Option<&ParamValue>) -> Option<String> {
    let Some(ParamValue::Literal(Value::String(value))) = value else {
        return None;
    };
    Some(value.clone())
}

fn is_positive_integer(value: &Value) -> bool {
    value.as_i64().is_some_and(|value| value > 0) || value.as_u64().is_some_and(|value| value > 0)
}

fn expected_param_names(spec: &step_specs::StepSpecDto) -> Value {
    let mut params = spec.params.keys().cloned().collect::<Vec<_>>();
    params.sort();
    json!(params)
}

fn param_value_to_json(value: &ParamValue) -> Value {
    match value {
        ParamValue::Ref(ref_value) => json!({ "ref": ref_value }),
        ParamValue::AppTarget(target_id) => json!({ "app_target": target_id }),
        ParamValue::Literal(value) => value.clone(),
    }
}

fn param_contract_message(
    code: &str,
    message: String,
    recipe_id: &str,
    step: &Step,
    param_name: &str,
    expected: Value,
    actual: Value,
) -> PlannerMessage {
    PlannerMessage {
        code: code.to_string(),
        message,
        details: json!({
            "recipe_ref": recipe_id,
            "step_id": step.id,
            "step_type": step.type_name,
            "param": param_name,
            "expected": expected,
            "actual": actual,
        }),
    }
}

fn validate_available_step_dependencies(
    recipe: &Recipe,
    available_step_ids: &[String],
    by_id: &HashMap<String, &Step>,
) -> Vec<PlannerMessage> {
    // Selection-time validation rejects authored typos, but known unavailable
    // dependencies are handled by recursive selection pruning.
    let mut errors = Vec::new();

    for step_id in available_step_ids {
        let Some(step) = by_id.get(step_id) else {
            continue;
        };
        let mut reported = HashSet::<(&str, &str)>::new();
        for dependency in &step.dependencies {
            if dependency == step_id {
                if reported.insert(("self_step_dependency", dependency.as_str())) {
                    errors.push(PlannerMessage {
                        code: "self_step_dependency".to_string(),
                        message: format!(
                            "Step '{}' may not depend on itself via dependency '{}'.",
                            step.id, dependency
                        ),
                        details: json!({
                            "recipe_ref": recipe.id,
                            "step_id": step.id,
                            "dependency": dependency,
                        }),
                    });
                }
                continue;
            }
            if !by_id.contains_key(dependency)
                && reported.insert(("unknown_step_dependency", dependency.as_str()))
            {
                errors.push(PlannerMessage {
                    code: "unknown_step_dependency".to_string(),
                    message: format!(
                        "Step '{}' depends on unknown authored step '{}'.",
                        step.id, dependency
                    ),
                    details: json!({
                        "recipe_ref": recipe.id,
                        "step_id": step.id,
                        "dependency": dependency,
                    }),
                });
            }
        }
    }

    if errors.is_empty() {
        let requested_steps = available_step_ids
            .iter()
            .filter_map(|step_id| {
                by_id
                    .get(step_id)
                    .map(|step| (step_id.clone(), (*step).clone()))
            })
            .collect::<Vec<_>>();
        errors.extend(validate_step_dependency_cycles(
            &recipe.id,
            &requested_steps,
        ));
    }

    errors
}

fn validate_emitted_step_dependencies(steps: &[(String, String, Step)]) -> Vec<PlannerMessage> {
    let mut grouped_steps = Vec::<(String, Vec<(String, Step)>)>::new();
    for (_, recipe_id, step) in steps {
        let local_step = (step.id.clone(), step.clone());
        if let Some((_, recipe_steps)) = grouped_steps
            .iter_mut()
            .find(|(existing_recipe_id, _)| existing_recipe_id == recipe_id)
        {
            recipe_steps.push(local_step);
        } else {
            grouped_steps.push((recipe_id.clone(), vec![local_step]));
        }
    }

    let mut errors = Vec::new();
    for (recipe_id, recipe_steps) in grouped_steps {
        errors.extend(validate_local_step_dependencies(&recipe_id, &recipe_steps));
    }
    errors
}

fn validate_local_step_dependencies(
    recipe_id: &str,
    steps: &[(String, Step)],
) -> Vec<PlannerMessage> {
    let step_ids = steps
        .iter()
        .map(|(step_id, _)| step_id.clone())
        .collect::<HashSet<_>>();
    let mut errors = Vec::new();

    for (step_id, step) in steps {
        let mut reported = HashSet::<(&str, &str)>::new();
        for dependency in &step.dependencies {
            if dependency == step_id {
                if reported.insert(("self_step_dependency", dependency.as_str())) {
                    errors.push(PlannerMessage {
                        code: "self_step_dependency".to_string(),
                        message: format!(
                            "Step '{}' may not depend on itself via dependency '{}'.",
                            step.id, dependency
                        ),
                        details: json!({
                            "recipe_ref": recipe_id,
                            "step_id": step.id,
                            "dependency": dependency,
                        }),
                    });
                }
                continue;
            }
            if !step_ids.contains(dependency)
                && reported.insert(("unknown_step_dependency", dependency.as_str()))
            {
                errors.push(PlannerMessage {
                    code: "unknown_step_dependency".to_string(),
                    message: format!(
                        "Step '{}' depends on unknown or non-emitted step '{}'.",
                        step.id, dependency
                    ),
                    details: json!({
                        "recipe_ref": recipe_id,
                        "step_id": step.id,
                        "dependency": dependency,
                    }),
                });
            }
        }
    }

    if errors.is_empty() {
        errors.extend(validate_step_dependency_cycles(recipe_id, steps));
    }
    errors
}

fn validate_step_dependency_cycles(
    recipe_id: &str,
    steps: &[(String, Step)],
) -> Vec<PlannerMessage> {
    let step_by_id = steps
        .iter()
        .map(|(step_id, step)| (step_id.as_str(), step))
        .collect::<HashMap<_, _>>();
    let mut permanent = HashSet::<String>::new();
    let mut temporary = HashSet::<String>::new();
    let mut stack = Vec::<String>::new();

    for (step_id, _) in steps {
        if let Some(cycle) = visit_step_dependency_cycle(
            step_id,
            &step_by_id,
            &mut permanent,
            &mut temporary,
            &mut stack,
        ) {
            return vec![PlannerMessage {
                code: "dependency_cycle".to_string(),
                message: format!("Step dependency cycle detected in recipe '{}'.", recipe_id),
                details: json!({
                    "recipe_ref": recipe_id,
                    "cycle": cycle,
                }),
            }];
        }
    }

    Vec::new()
}

fn visit_step_dependency_cycle(
    step_id: &str,
    step_by_id: &HashMap<&str, &Step>,
    permanent: &mut HashSet<String>,
    temporary: &mut HashSet<String>,
    stack: &mut Vec<String>,
) -> Option<Vec<String>> {
    if permanent.contains(step_id) {
        return None;
    }
    if temporary.contains(step_id) {
        let start = stack.iter().position(|item| item == step_id).unwrap_or(0);
        let mut cycle = stack[start..].to_vec();
        cycle.push(step_id.to_string());
        return Some(cycle);
    }
    let step = step_by_id.get(step_id)?;

    temporary.insert(step_id.to_string());
    stack.push(step_id.to_string());
    for dependency in unique_dependency_ids(&step.dependencies) {
        if let Some(cycle) =
            visit_step_dependency_cycle(dependency, step_by_id, permanent, temporary, stack)
        {
            return Some(cycle);
        }
    }
    stack.pop();
    temporary.remove(step_id);
    permanent.insert(step_id.to_string());
    None
}

fn unique_dependency_ids(dependencies: &[String]) -> Vec<&str> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for dependency in dependencies {
        if seen.insert(dependency.as_str()) {
            result.push(dependency.as_str());
        }
    }
    result
}

fn validate_step_refs(steps: &[(String, String, Step)]) -> Vec<PlannerMessage> {
    let selected_steps_by_recipe = steps.iter().fold(
        HashMap::<String, HashMap<String, Step>>::new(),
        |mut acc, (_, recipe_id, step)| {
            acc.entry(recipe_id.clone())
                .or_default()
                .insert(step.id.clone(), step.clone());
            acc
        },
    );

    let mut errors = Vec::new();
    for (_, recipe_id, step) in steps {
        let Some(selected_steps) = selected_steps_by_recipe.get(recipe_id) else {
            continue;
        };
        for (param_name, value) in &step.params {
            let ParamValue::Ref(ref_value) = value else {
                continue;
            };
            if !ref_value.starts_with("steps.") {
                continue;
            }
            errors.extend(validate_step_ref(
                recipe_id,
                step,
                param_name,
                ref_value,
                selected_steps,
            ));
        }
    }
    errors
}

fn validate_step_ref(
    recipe_id: &str,
    step: &Step,
    param_name: &str,
    ref_value: &str,
    selected_steps: &HashMap<String, Step>,
) -> Vec<PlannerMessage> {
    match parse_reference(ref_value) {
        Ok(RuntimeRef::StepShorthand { target_id }) => {
            let Some(target_step) = selected_steps.get(&target_id) else {
                return vec![unknown_step_ref_message(
                    recipe_id, step, param_name, ref_value, &target_id,
                )];
            };
            if step_specs::step_spec_for(&target_step.type_name)
                .and_then(|spec| spec.primary_output_name)
                .is_none()
            {
                return vec![PlannerMessage {
                    code: "step_ref_has_no_primary_output".to_string(),
                    message: format!(
                        "Step '{}' uses shorthand ref '{}', but target step '{}' has no primary output.",
                        step.id, ref_value, target_id
                    ),
                    details: json!({
                        "recipe_ref": recipe_id,
                        "step_id": step.id,
                        "param": param_name,
                        "ref": ref_value,
                        "target_step_id": target_id,
                    }),
                }];
            };
            Vec::new()
        }
        Ok(RuntimeRef::StepOutput { target_id, field }) => {
            let Some(target_step) = selected_steps.get(&target_id) else {
                return vec![unknown_step_ref_message(
                    recipe_id, step, param_name, ref_value, &target_id,
                )];
            };
            let output_exists = step_specs::step_spec_for(&target_step.type_name)
                .is_some_and(|spec| spec.outputs.iter().any(|output| output.name == field));
            if output_exists {
                Vec::new()
            } else {
                vec![PlannerMessage {
                    code: "unknown_step_output".to_string(),
                    message: format!(
                        "Step '{}' references unknown step output '{}'.",
                        step.id, ref_value
                    ),
                    details: json!({
                        "recipe_ref": recipe_id,
                        "step_id": step.id,
                        "param": param_name,
                        "ref": ref_value,
                        "target_step_id": target_id,
                        "output_name": field,
                    }),
                }]
            }
        }
        Err(()) => vec![PlannerMessage {
            code: "invalid_ref_format".to_string(),
            message: format!(
                "Step '{}' param '{}' has invalid ref '{}'.",
                step.id, param_name, ref_value
            ),
            details: json!({
                "recipe_ref": recipe_id,
                "step_id": step.id,
                "param": param_name,
                "ref": ref_value,
            }),
        }],
        Ok(RuntimeRef::Input { .. }) | Ok(RuntimeRef::ArtifactField { .. }) => Vec::new(),
    }
}

fn unknown_step_ref_message(
    recipe_id: &str,
    step: &Step,
    param_name: &str,
    ref_value: &str,
    target_id: &str,
) -> PlannerMessage {
    PlannerMessage {
        code: "unknown_step_ref".to_string(),
        message: format!(
            "Step '{}' references unknown step '{}'.",
            step.id, ref_value
        ),
        details: json!({
            "recipe_ref": recipe_id,
            "step_id": step.id,
            "param": param_name,
            "ref": ref_value,
            "target_step_id": target_id,
        }),
    }
}

fn normalize_step_params_for_execution(
    recipe: &Recipe,
    step: &Step,
    app_definitions: &HashMap<String, AppDefinitionV1>,
    resolved_dest: Option<&str>,
    resolved_dest_kind: Option<crate::authored_models::AppTargetKind>,
) -> OrderedMap<ExecutionParamValue> {
    if app_permissions::is_app_permission_step(step) {
        return OrderedMap::new();
    }
    if matches!(step.type_name.as_str(), "launch_app" | "force_stop_app") {
        if let Some(app_ref) = step.app_ref.as_deref() {
            let app = app_definitions
                .get(app_ref)
                .expect("app authority validated the lifecycle App Definition");
            let mut result = OrderedMap::new();
            result.insert(
                "package_name".to_string(),
                ExecutionParamValue::Literal {
                    value: Value::String(app.package_id.clone()),
                },
            );
            if step.type_name == "launch_app" {
                result.insert(
                    "activity".to_string(),
                    ExecutionParamValue::Literal {
                        value: Value::String(
                            app.launcher_activity
                                .clone()
                                .expect("app authority validated the launcher activity"),
                        ),
                    },
                );
            }
            return result;
        }
    }
    let normalized = params_with_defaults(step);
    if matches!(
        step.type_name.as_str(),
        "resolve_artifacts" | "extract_artifacts"
    ) {
        return normalize_artifact_selection(recipe, &normalized);
    }

    let mut result = OrderedMap::new();
    let Some(spec) = step_specs::authored_step_spec_for(step) else {
        return result;
    };
    for param_name in spec.params.keys() {
        let Some(value) = normalized.get(param_name) else {
            continue;
        };
        match value {
            ParamValue::Ref(ref_value) => {
                result.insert(
                    param_name.clone(),
                    ExecutionParamValue::Ref {
                        ref_value: normalize_ref_for_execution(recipe, ref_value),
                    },
                );
            }
            ParamValue::AppTarget(_) => {
                result.insert(
                    param_name.clone(),
                    ExecutionParamValue::Literal {
                        value: Value::String(
                            resolved_dest.expect("target prevalidated").to_string(),
                        ),
                    },
                );
            }
            ParamValue::Literal(value) => {
                let value = value.clone();
                result.insert(param_name.clone(), ExecutionParamValue::Literal { value });
            }
        }
    }
    if let Some(kind) = resolved_dest_kind {
        result.insert(
            "dest_kind".to_string(),
            ExecutionParamValue::Literal {
                value: Value::String(
                    match kind {
                        crate::authored_models::AppTargetKind::File => "file",
                        crate::authored_models::AppTargetKind::Directory => "directory",
                    }
                    .to_string(),
                ),
            },
        );
    }
    result
}

fn params_with_defaults(step: &Step) -> OrderedMap<ParamValue> {
    let mut normalized = step.params.clone();
    if let Some(spec) = step_specs::step_spec_for(&step.type_name) {
        for (param_name, default_value) in spec.defaults {
            normalized
                .entry(param_name)
                .or_insert_with(|| ParamValue::Literal(default_value));
        }
    }
    normalized
}

fn normalize_artifact_selection(
    recipe: &Recipe,
    normalized: &OrderedMap<ParamValue>,
) -> OrderedMap<ExecutionParamValue> {
    let mut result = OrderedMap::new();
    let selected = expand_artifact_selection(
        recipe,
        normalized.get("artifacts"),
        normalized.get("artifact_groups"),
    );
    result.insert(
        "artifacts".to_string(),
        ExecutionParamValue::Literal {
            value: Value::Array(
                selected
                    .into_iter()
                    .map(|artifact_id| {
                        Value::String(make_execution_artifact_id(&recipe.id, &artifact_id))
                    })
                    .collect(),
            ),
        },
    );
    if let Some(ParamValue::Literal(value)) = normalized.get("extract_on") {
        result.insert(
            "extract_on".to_string(),
            ExecutionParamValue::Literal {
                value: value.clone(),
            },
        );
    }
    result
}

fn expand_artifact_selection(
    recipe: &Recipe,
    artifacts: Option<&ParamValue>,
    artifact_groups: Option<&ParamValue>,
) -> Vec<String> {
    let mut selected = Vec::new();
    for artifact_id in string_list(artifacts) {
        selected.push(artifact_id);
    }
    for group_id in string_list(artifact_groups) {
        if let Some(group_artifacts) = recipe.artifact_groups.get(&group_id) {
            selected.extend(group_artifacts.clone());
        }
    }
    selected
}

fn string_list(value: Option<&ParamValue>) -> Vec<String> {
    let Some(ParamValue::Literal(Value::Array(items))) = value else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| item.as_str().map(ToString::to_string))
        .collect()
}

fn normalize_ref_for_execution(recipe: &Recipe, ref_value: &str) -> String {
    match parse_reference(ref_value) {
        Ok(RuntimeRef::Input { target_id }) => {
            format!("inputs.{}", make_execution_input_id(&recipe.id, &target_id))
        }
        Ok(RuntimeRef::ArtifactField { target_id, field }) => {
            format!(
                "artifacts.{}.{}",
                make_execution_artifact_id(&recipe.id, &target_id),
                field
            )
        }
        Ok(RuntimeRef::StepShorthand { target_id }) => {
            let primary_output = recipe
                .steps
                .iter()
                .find(|step| step.id == target_id)
                .and_then(|step| step_specs::step_spec_for(&step.type_name))
                .and_then(|spec| spec.primary_output_name)
                .unwrap_or_default();
            format!(
                "steps.{}.outputs.{}",
                make_execution_step_id(&recipe.id, &target_id),
                primary_output
            )
        }
        Ok(RuntimeRef::StepOutput { target_id, field }) => {
            format!(
                "steps.{}.outputs.{}",
                make_execution_step_id(&recipe.id, &target_id),
                field
            )
        }
        Err(()) => ref_value.to_string(),
    }
}

fn make_execution_step_id(recipe_ref: &str, step_id: &str) -> String {
    format!("{recipe_ref}/{step_id}")
}

fn make_execution_input_id(recipe_ref: &str, input_id: &str) -> String {
    format!("{recipe_ref}/{input_id}")
}

fn make_execution_artifact_id(recipe_ref: &str, artifact_id: &str) -> String {
    format!("{recipe_ref}/{artifact_id}")
}
