//! Side-effect-free preparation and discovery for runtime recipe configuration.
//!
//! This module resolves request overrides, saved configuration, device-plan
//! selection, recipe dependencies, and binding precedence. It performs no ADB,
//! download, extraction, copy, device-write, or persistence operations.

use std::collections::{BTreeSet, HashMap};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::catalog_source::{
    capture_saved_setup_catalog, CapturedCatalog, CatalogIdentity, CatalogSnapshot,
};
use crate::dto;
use crate::model::{OrderedMap, Recipe};
use crate::planner::{
    expand_recipe_dependencies, resolve_runtime_bindings, BindingDiagnostic, BindingResolution,
    BindingSource, ExecutionPlan, PlannerInput, PlannerLoadError, PlannerMessage,
    ResolvedInputBinding, TargetDeviceBinding,
};
use crate::planner_device_plan::{self, DevicePlanInventory, PlannerInputParts};
use crate::review_projection::{project_review, ReviewProjection};
use crate::user_configuration::{self, UserConfiguration, UserConfigurationLoadError};

/// A persisted configuration reference or an already parsed inline document.
#[derive(Clone, Debug)]
pub(crate) enum UserConfigurationSource {
    Reference(String),
    Inline(Box<UserConfiguration>),
}

#[derive(Clone, Debug)]
pub(crate) struct ConfigurationContextRequest {
    pub catalog: CatalogSnapshot,
    pub configuration_root: Option<PathBuf>,
    pub user_configuration: Option<UserConfigurationSource>,
    pub device_plan: Option<String>,
    pub selected_recipes: Option<Vec<String>>,
    pub explicit_bindings: OrderedMap<Value>,
    pub device_context: Option<DeviceContextOverride>,
    pub target_device: Option<TargetDeviceBinding>,
    pub runtime_capability_availability: Option<RuntimeCapabilityAvailability>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RuntimeCapabilityAvailability {
    pub root_shell: bool,
    pub app_data_write: bool,
    pub root_shell_route: Option<crate::planner::RootShellRoute>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RuntimeCapabilityAvailabilityRequest {
    pub root_shell: bool,
    pub app_data_write: bool,
    #[serde(default)]
    pub root_shell_route: Option<crate::planner::RootShellRoute>,
}

impl From<RuntimeCapabilityAvailabilityRequest> for RuntimeCapabilityAvailability {
    fn from(request: RuntimeCapabilityAvailabilityRequest) -> Self {
        Self {
            root_shell: request.root_shell,
            app_data_write: request.app_data_write,
            root_shell_route: request.root_shell_route,
        }
    }
}
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DeviceContextOverride {
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub android_version: Option<i64>,
    pub android_api_level: Option<i64>,
    #[serde(default)]
    pub device_tags: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeConfigurationDiagnostic {
    pub severity: &'static str,
    pub code: String,
    pub message: String,
    pub key: Option<String>,
    pub provenance: Option<BindingSource>,
    pub details: Value,
}

#[derive(Clone, Debug)]
pub(crate) struct PreparedConfiguration {
    pub catalog: CatalogSnapshot,
    /// Template bytes retained from admission, keyed by catalog-relative path for create planning.
    pub admitted_configuration_template_bytes: std::collections::BTreeMap<String, Vec<u8>>,
    pub admitted_app_definitions: Option<Vec<crate::authored_models::AppDefinitionV1>>,
    /// Selected sensitive bindings can exist without a saved value or recommendation.
    sensitive_configuration_paths:
        BTreeSet<crate::recommendation_resolver::ManagedPropertyIdentity>,
    pub managed_property_recommendations: Vec<ManagedPropertyRecommendationDescription>,
    pub effective_device_plan: String,
    pub recipes: Vec<Recipe>,
    pub selected_recipe_refs: Vec<String>,
    pub expanded_recipe_refs: Vec<String>,
    pub explicit_bindings: OrderedMap<Value>,
    pub user_configuration_bindings: OrderedMap<Value>,
    pub device_plan_input_bindings: OrderedMap<Value>,
    pub device_plan_parts: Option<PlannerInputParts>,
    pub runtime_capabilities: crate::planner::RuntimeCapabilities,
    pub runtime_capability_availability: Option<RuntimeCapabilityAvailability>,
    pub device_context: Option<DeviceContextOverride>,
    pub target_device: Option<TargetDeviceBinding>,
    pub binding_resolution: BindingResolution,
    pub external_template_captures: Vec<ConfirmedExternalTemplateCapture>,
    pub diagnostics: Vec<RuntimeConfigurationDiagnostic>,
}

/// Retains one admitted user-supplied template and its original binding path.
#[derive(Clone, Debug)]
pub(crate) struct ConfirmedExternalTemplateCapture {
    pub(crate) recipe_id: String,
    pub(crate) input_id: String,
    pub(crate) original_path: PathBuf,
    pub(crate) opened: crate::app_definition_persistence::OpenedAppDefinitionFile,
    verified_library_payload: bool,
}

impl ConfirmedExternalTemplateCapture {
    pub(crate) fn capture(
        recipe_id: &str,
        input_id: &str,
        original_path: PathBuf,
    ) -> Result<Self, &'static str> {
        let opened = crate::app_definition_persistence::capture_opened_app_definition_file_bounded(
            &original_path,
            crate::authored_models::MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT,
        )
        .map_err(|_| "saved_configuration_repair_required")?;
        Ok(Self {
            recipe_id: recipe_id.to_string(),
            input_id: input_id.to_string(),
            original_path,
            opened,
            verified_library_payload: false,
        })
    }

    /// Captures a library payload only when its bytes match the verified digest.
    pub(crate) fn capture_verified_library_payload(
        recipe_id: &str,
        input_id: &str,
        payload_path: PathBuf,
        expected_content_sha256: &str,
    ) -> Result<Self, &'static str> {
        let mut capture = Self::capture(recipe_id, input_id, payload_path)?;
        if sha256_hex(capture.opened.raw_bytes()) != expected_content_sha256 {
            return Err("saved_configuration_repair_required");
        }
        capture.verified_library_payload = true;
        Ok(capture)
    }

    /// Returns whether this capture matched the expected payload digest.
    pub(crate) fn is_verified_library_payload(&self) -> bool {
        self.verified_library_payload
    }
}

/// Current managed-property value resolved from admitted plan and device facts.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedPropertyRecommendationDescription {
    pub profile_id: String,
    pub plan_id: String,
    pub recipe_id: String,
    pub app_id: String,
    pub configuration_id: String,
    pub property_id: String,
    pub value: Value,
    pub tier: &'static str,
    pub explicit: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub override_recipe_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub override_value: Option<Value>,
    pub sensitive: bool,
}

pub(crate) struct ConfirmedSavedCatalog {
    captured: CapturedCatalog,
    recipes: Vec<Recipe>,
    inventory: DevicePlanInventory,
    app_definitions: Vec<crate::authored_models::AppDefinitionV1>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConfirmedSavedCatalogError {
    Catalog(&'static str),
    AppDefinitionDiagnostics(usize),
}

impl ConfirmedSavedCatalogError {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Catalog(code) => code,
            Self::AppDefinitionDiagnostics(_) => "app_definition_catalog_invalid",
        }
    }

    pub(crate) fn diagnostic_count(self) -> Option<usize> {
        match self {
            Self::AppDefinitionDiagnostics(count) => Some(count),
            Self::Catalog(_) => None,
        }
    }
}

impl ConfirmedSavedCatalog {
    pub(crate) fn capture(snapshot: &CatalogSnapshot) -> Result<Self, ConfirmedSavedCatalogError> {
        let captured = capture_saved_setup_catalog(snapshot.root())
            .map_err(|error| ConfirmedSavedCatalogError::Catalog(error.code()))?;
        Self::from_captured(captured)
    }

    pub(crate) fn from_captured(
        captured: CapturedCatalog,
    ) -> Result<Self, ConfirmedSavedCatalogError> {
        let recipes = crate::planner::load_top_level_recipes_from_captured_catalog(&captured)
            .map_err(|_| ConfirmedSavedCatalogError::Catalog("catalog_unavailable"))?;
        let mut recipe_ids = std::collections::BTreeSet::new();
        if recipes
            .iter()
            .any(|recipe| !recipe_ids.insert(recipe.id.as_str()))
        {
            return Err(ConfirmedSavedCatalogError::Catalog(
                "recipe_catalog_ambiguous",
            ));
        }
        let inventory = DevicePlanInventory::from_captured_catalog(&captured)
            .map_err(|_| ConfirmedSavedCatalogError::Catalog("catalog_unavailable"))?;
        let app_catalog = crate::catalog::load_app_definition_catalog_from_captured(&captured);
        if !app_catalog.diagnostics.is_empty() {
            return Err(ConfirmedSavedCatalogError::AppDefinitionDiagnostics(
                app_catalog.diagnostics.len(),
            ));
        }
        Ok(Self {
            captured,
            recipes,
            inventory,
            app_definitions: app_catalog
                .entries
                .into_iter()
                .map(|(_, app)| app)
                .collect(),
        })
    }

    pub(crate) fn captured(&self) -> &CapturedCatalog {
        &self.captured
    }

    pub(crate) fn recipe(&self, id: &str) -> Option<&Recipe> {
        self.recipes.iter().find(|recipe| recipe.id == id)
    }

    pub(crate) fn app(&self, id: &str) -> Option<&crate::authored_models::AppDefinitionV1> {
        let mut matching = self.app_definitions.iter().filter(|app| app.id == id);
        let app = matching.next()?;
        matching.next().is_none().then_some(app)
    }

    pub(crate) fn inventory(&self) -> &DevicePlanInventory {
        &self.inventory
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigurationDescription {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog: Option<CatalogIdentity>,
    /// Exact target binding retained only in the trusted sidecar/Tauri response.
    /// React projections must omit this field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_device: Option<ConfigurationTargetDevice>,
    pub device_plan: String,
    pub selected_recipes: Vec<String>,
    pub expanded_recipes: Vec<String>,
    pub recipe_options: Vec<Value>,
    pub inputs: Vec<Value>,
    pub diagnostics: Vec<RuntimeConfigurationDiagnostic>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub managed_property_recommendations: Vec<ManagedPropertyRecommendationDescription>,
}

/// Trusted sidecar DTO for the target retained with a configuration description.
///
/// This type keeps the sidecar's camelCase protocol independent from the
/// snake_case execution-plan serialization of [`TargetDeviceBinding`].
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigurationTargetDevice {
    pub serial: String,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub android_api_level: Option<i64>,
}

impl From<TargetDeviceBinding> for ConfigurationTargetDevice {
    fn from(target: TargetDeviceBinding) -> Self {
        Self {
            serial: target.serial,
            manufacturer: target.manufacturer,
            model: target.model,
            android_api_level: target.android_api_level,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanConfigurationResult {
    pub plan: Option<ExecutionPlan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) review: Option<ReviewProjection>,
    pub copy_commit_preparation_required: bool,
    pub resolved_inputs: Vec<crate::planner::ResolvedInputBinding>,
    pub diagnostics: Vec<RuntimeConfigurationDiagnostic>,
    #[serde(skip)]
    pub(crate) restricted_qualification_required_step_ids: Vec<String>,
}

/// One source selected for the optional RetroArch configuration write.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum RetroArchConfigurationSource {
    Generated {
        recipe_id: String,
        video_threaded: bool,
        binding_source: BindingSource,
        operation: String,
    },
    Uploaded {
        recipe_id: String,
        path: String,
        binding_source: BindingSource,
        operation: String,
    },
    RecoveryOriginal {
        recipe_id: String,
        operation_id: String,
    },
}

const RETROARCH_CONFIGURATION_RECIPE_IDS: [&str; 2] =
    ["app.retroarch.provision", "app.retroarch.configure"];

impl RetroArchConfigurationSource {
    fn recipe_id(&self) -> &str {
        match self {
            Self::Generated { recipe_id, .. }
            | Self::Uploaded { recipe_id, .. }
            | Self::RecoveryOriginal { recipe_id, .. } => recipe_id,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EffectiveRetroArchConfigurationMode {
    None,
    Managed,
    Uploaded,
}

impl EffectiveRetroArchConfigurationMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Managed => "managed",
            Self::Uploaded => "uploaded",
        }
    }
}

struct EffectiveRetroArchConfigurationSelection {
    recipe_id: String,
    mode: EffectiveRetroArchConfigurationMode,
    operation: String,
    video_threaded: Option<(bool, BindingSource)>,
    uploaded: Option<(String, BindingSource)>,
}

pub(crate) const MAX_RETROARCH_CONFIGURATION_BYTES: usize =
    crate::authored_models::MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT;

/// Exact bytes and source identity retained for planning and execution.
/// Review preparation adds the resolved target identity and confirmed-absence
/// precondition before the canonical plan digest is finalized.
struct FrozenRetroArchConfiguration {
    bytes: Vec<u8>,
    sha256: String,
    source_identity: Value,
    operation: String,
}

impl std::fmt::Debug for FrozenRetroArchConfiguration {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FrozenRetroArchConfiguration")
            .field("bytes", &"[redacted]")
            .field("sha256", &self.sha256)
            .field("source_identity", &"[redacted]")
            .field("operation", &self.operation)
            .finish()
    }
}

impl std::fmt::Debug for RetroArchConfigurationSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Generated {
                video_threaded,
                binding_source,
                operation,
                ..
            } => formatter
                .debug_struct("GeneratedRetroArchConfiguration")
                .field("video_threaded", video_threaded)
                .field("binding_source", binding_source)
                .field("operation", operation)
                .finish(),
            Self::Uploaded {
                binding_source,
                operation,
                ..
            } => formatter
                .debug_struct("UploadedRetroArchConfiguration")
                .field("path", &"[redacted]")
                .field("binding_source", binding_source)
                .field("operation", operation)
                .finish(),
            Self::RecoveryOriginal { .. } => formatter
                .debug_struct("RecoveryOriginalRetroArchConfiguration")
                .finish(),
        }
    }
}

/// Resolves one source choice for planning and presentation. A file-only saved
/// setup remains an upload selection for compatibility.
fn resolve_retroarch_configuration_selection(
    inputs: &[ResolvedInputBinding],
) -> Result<Option<EffectiveRetroArchConfigurationSelection>, &'static str> {
    fn selected<'a>(
        inputs: &'a [ResolvedInputBinding],
        recipe_id: &str,
        input_id: &str,
    ) -> Result<Option<&'a ResolvedInputBinding>, &'static str> {
        let mut matches = inputs
            .iter()
            .filter(|input| input.recipe_id == recipe_id && input.input_id == input_id);
        let Some(input) = matches.next() else {
            return Ok(None);
        };
        if matches.next().is_some() || input.key != format!("{recipe_id}/{input_id}") {
            return Err("configuration_input_ambiguous");
        }
        Ok(Some(input))
    }

    fn is_user_binding(source: Option<BindingSource>) -> bool {
        matches!(
            source,
            Some(
                BindingSource::Explicit
                    | BindingSource::UserConfiguration
                    | BindingSource::DevicePlan
            )
        )
    }

    let recipe_ids = RETROARCH_CONFIGURATION_RECIPE_IDS
        .iter()
        .copied()
        .filter(|recipe_id| {
            inputs.iter().any(|input| {
                input.recipe_id == *recipe_id
                    && matches!(
                        input.input_id.as_str(),
                        "retroarch_cfg_source"
                            | "retroarch_cfg_write_operation"
                            | "retroarch_video_threaded"
                            | "retroarch_cfg"
                    )
            })
        })
        .collect::<Vec<_>>();
    let [recipe_id] = recipe_ids.as_slice() else {
        return if recipe_ids.is_empty() {
            Ok(None)
        } else {
            Err("configuration_input_ambiguous")
        };
    };

    let mode = selected(inputs, recipe_id, "retroarch_cfg_source")?;
    let operation_input = selected(inputs, recipe_id, "retroarch_cfg_write_operation")?;
    let setting = selected(inputs, recipe_id, "retroarch_video_threaded")?;
    let uploaded = selected(inputs, recipe_id, "retroarch_cfg")?;

    let operation = operation_input
        .and_then(|input| input.value.as_ref())
        .filter(|value| !value.is_null())
        .map(|value| value.as_str().ok_or("configuration_operation_invalid"))
        .transpose()?
        .unwrap_or("create");
    if !matches!(operation, "create" | "replace") {
        return Err("configuration_operation_invalid");
    }

    let selected_mode = mode
        .and_then(|input| input.value.as_ref())
        .filter(|value| !value.is_null())
        .map(|value| value.as_str().ok_or("configuration_source_invalid"))
        .transpose()?;
    if selected_mode.is_some_and(|value| !matches!(value, "none" | "managed" | "uploaded")) {
        return Err("configuration_source_invalid");
    }

    let video_threaded = setting
        .and_then(|input| input.value.as_ref())
        .filter(|value| !value.is_null())
        .map(|value| value.as_bool().ok_or("configuration_managed_value_invalid"))
        .transpose()?;
    let setting_source = setting.and_then(|input| input.source);
    let active_setting = video_threaded.is_some()
        && setting_source.is_some_and(|source| source != BindingSource::RecipeDefault);

    let upload_path = uploaded
        .and_then(|input| input.value.as_ref())
        .filter(|value| !value.is_null())
        .map(|value| {
            value
                .as_str()
                .filter(|path| !path.trim().is_empty())
                .map(str::to_string)
                .ok_or("configuration_upload_invalid")
        })
        .transpose()?;
    let upload_source = uploaded.and_then(|input| input.source);
    let active_upload = upload_path.is_some() && upload_source.is_some();

    let mode_source = mode.and_then(|input| input.source);
    let managed_selected = match selected_mode {
        Some("managed") => true,
        Some("uploaded") => false,
        Some("none") if is_user_binding(mode_source) => false,
        Some("none") => active_setting,
        None => active_setting,
        _ => unreachable!("mode values are validated above"),
    };
    let uploaded_selected = match selected_mode {
        Some("uploaded") => true,
        Some("managed") => false,
        Some("none") if is_user_binding(mode_source) => false,
        Some("none") => active_upload,
        None => active_upload,
        _ => unreachable!("mode values are validated above"),
    };

    if selected_mode == Some("none")
        && is_user_binding(mode_source)
        && (active_setting || active_upload)
    {
        return Err("configuration_source_conflict");
    }
    if (managed_selected && active_upload) || (uploaded_selected && active_setting) {
        return Err("configuration_source_conflict");
    }

    let selected_mode = match (managed_selected, uploaded_selected) {
        (true, false) => EffectiveRetroArchConfigurationMode::Managed,
        (false, true) => EffectiveRetroArchConfigurationMode::Uploaded,
        (false, false) => EffectiveRetroArchConfigurationMode::None,
        (true, true) => return Err("configuration_source_conflict"),
    };
    let video_threaded = video_threaded.zip(setting_source);
    let uploaded = upload_path.zip(upload_source);

    Ok(Some(EffectiveRetroArchConfigurationSelection {
        recipe_id: (*recipe_id).to_string(),
        mode: selected_mode,
        operation: operation.to_string(),
        video_threaded,
        uploaded,
    }))
}

/// The user-facing mode is derived from the same Rust source decision that
/// planning consumes. Conflicts stay visible so the UI cannot hide stale data.
fn effective_retroarch_configuration_source(
    inputs: &[ResolvedInputBinding],
    recipe_id: &str,
) -> &'static str {
    match resolve_retroarch_configuration_selection(inputs) {
        Ok(Some(selection)) if selection.recipe_id == recipe_id => selection.mode.as_str(),
        Ok(Some(_)) => "conflict",
        Ok(None) => "none",
        Err(_) => "conflict",
    }
}

/// Selects one executable source and rejects stale bindings from the other.
fn select_retroarch_configuration_source(
    inputs: &[ResolvedInputBinding],
) -> Result<Option<RetroArchConfigurationSource>, &'static str> {
    let Some(selection) = resolve_retroarch_configuration_selection(inputs)? else {
        return Ok(None);
    };
    match selection.mode {
        EffectiveRetroArchConfigurationMode::None => Ok(None),
        EffectiveRetroArchConfigurationMode::Managed => {
            let (video_threaded, binding_source) = selection
                .video_threaded
                .ok_or("configuration_managed_value_missing")?;
            Ok(Some(RetroArchConfigurationSource::Generated {
                recipe_id: selection.recipe_id,
                video_threaded,
                binding_source,
                operation: selection.operation,
            }))
        }
        EffectiveRetroArchConfigurationMode::Uploaded => {
            let (path, binding_source) =
                selection.uploaded.ok_or("configuration_upload_missing")?;
            Ok(Some(RetroArchConfigurationSource::Uploaded {
                recipe_id: selection.recipe_id,
                path,
                binding_source,
                operation: selection.operation,
            }))
        }
    }
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

#[cfg(unix)]
fn host_file_object_identity(metadata: &std::fs::Metadata) -> Value {
    use std::os::unix::fs::MetadataExt;

    json!({
        "platform": "unix",
        "device": metadata.dev(),
        "inode": metadata.ino(),
        "length": metadata.len(),
        "modifiedSeconds": metadata.mtime(),
        "modifiedNanoseconds": metadata.mtime_nsec(),
        "changedSeconds": metadata.ctime(),
        "changedNanoseconds": metadata.ctime_nsec(),
    })
}

#[cfg(not(unix))]
fn host_file_object_identity(metadata: &std::fs::Metadata) -> Value {
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos().to_string());
    json!({
        "platform": std::env::consts::OS,
        "length": metadata.len(),
        "modifiedNanosecondsSinceEpoch": modified,
    })
}

fn freeze_uploaded_retroarch_configuration(
    recipe_id: &str,
    path: &str,
    binding_source: BindingSource,
    operation: String,
) -> Result<FrozenRetroArchConfiguration, &'static str> {
    let source_path = Path::new(path);
    let mut file =
        std::fs::File::open(source_path).map_err(|_| "configuration_upload_unavailable")?;
    let before = file
        .metadata()
        .map_err(|_| "configuration_upload_unavailable")?;
    if !before.is_file() {
        return Err("configuration_upload_not_file");
    }
    if before.len() > MAX_RETROARCH_CONFIGURATION_BYTES as u64 {
        return Err("configuration_upload_too_large");
    }

    let source_identity_before = host_file_object_identity(&before);
    let mut bytes = Vec::with_capacity(before.len() as usize);
    Read::by_ref(&mut file)
        .take(MAX_RETROARCH_CONFIGURATION_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "configuration_upload_unavailable")?;
    if bytes.len() > MAX_RETROARCH_CONFIGURATION_BYTES {
        return Err("configuration_upload_too_large");
    }

    let after = file
        .metadata()
        .map_err(|_| "configuration_upload_unavailable")?;
    if source_identity_before != host_file_object_identity(&after)
        || after.len() != bytes.len() as u64
    {
        return Err("configuration_upload_changed_during_capture");
    }

    let sha256 = sha256_hex(&bytes);
    let canonical_path = std::fs::canonicalize(source_path).unwrap_or_else(|_| source_path.into());
    let path_identity_sha256 = sha256_hex(canonical_path.to_string_lossy().as_bytes());
    Ok(FrozenRetroArchConfiguration {
        source_identity: json!({
            "kind": "uploaded",
            "recipeId": recipe_id,
            "inputId": "retroarch_cfg",
            "bindingSource": binding_source,
            "pathIdentitySha256": path_identity_sha256,
            "fileObject": source_identity_before,
            "byteLength": bytes.len(),
            "sha256": sha256,
        }),
        bytes,
        sha256,
        operation,
    })
}

fn retroarch_app_definition(
    prepared: &PreparedConfiguration,
) -> Result<crate::authored_models::AppDefinitionV1, &'static str> {
    app_definitions_for_prepared(prepared)
        .into_iter()
        .find(|app| app.id == "retroarch")
        .ok_or("configuration_app_definition_missing")
}

fn app_definitions_for_prepared(
    prepared: &PreparedConfiguration,
) -> Vec<crate::authored_models::AppDefinitionV1> {
    prepared
        .admitted_app_definitions
        .clone()
        .unwrap_or_else(|| {
            crate::catalog::load_app_definition_catalog(prepared.catalog.root())
                .entries
                .into_iter()
                .map(|(_, app)| app)
                .collect()
        })
}

fn retroarch_target_identity(
    app: &crate::authored_models::AppDefinitionV1,
) -> Result<Value, &'static str> {
    let target = app
        .targets
        .get("config")
        .ok_or("configuration_target_missing")?;
    Ok(json!({
        "appId": app.id,
        "packageId": app.package_id,
        "androidUserId": 0,
        "targetId": "config",
        "target": target,
    }))
}

// This helper returns the structured diagnostic unchanged to its planning caller.
#[allow(clippy::result_large_err)]
fn freeze_generated_retroarch_configuration(
    prepared: &PreparedConfiguration,
    recipe_id: &str,
    video_threaded: bool,
    binding_source: BindingSource,
    operation: String,
    confirmation: Option<&CurrentProfileConfirmation>,
) -> Result<FrozenRetroArchConfiguration, RuntimeConfigurationDiagnostic> {
    let app = retroarch_app_definition(prepared).map_err(|code| {
        configuration_diagnostic(
            code,
            "The RetroArch app configuration target is unavailable.",
        )
    })?;
    let recipe = prepared
        .recipes
        .iter()
        .find(|recipe| recipe.id == recipe_id)
        .ok_or_else(|| {
            configuration_diagnostic(
                "configuration_recipe_missing",
                "The selected RetroArch configuration recipe is unavailable.",
            )
        })?;
    let admitted_template = if operation == "create" && prepared.admitted_app_definitions.is_some()
    {
        Some(
            admitted_configuration_template(prepared, &app, recipe).ok_or_else(|| {
                configuration_diagnostic(
                    "saved_configuration_repair_required",
                    "The admitted RetroArch configuration template is unavailable.",
                )
            })?,
        )
    } else {
        None
    };
    let resolved_resets = match confirmation {
        Some(confirmation) => resolve_configuration_reset_values(prepared, confirmation, recipe_id)
            .map_err(|code| {
                configuration_diagnostic(
                    code,
                    "A configuration reset has no validated current recommendation or app default.",
                )
            })?,
        None => indexmap::IndexMap::new(),
    };
    let rendered = crate::configuration_renderer::render_recipe_configuration_with_capture(
        crate::configuration_renderer::ConfigurationRenderRequest {
            app: &app,
            recipe,
            authored_root: prepared.catalog.root(),
            inputs: &prepared.binding_resolution.resolved_inputs,
            authority: None,
            setup_locations: &[],
            resolved_resets: &resolved_resets,
        },
        admitted_template,
    )
    .map_err(|error| configuration_diagnostic(error.code(), &error.to_string()))?;
    if rendered.sha256() != sha256_hex(rendered.bytes()) {
        return Err(configuration_diagnostic(
            "configuration_render_hash_mismatch",
            "The generated configuration hash did not match its bytes.",
        ));
    }
    let provenance = serde_json::to_value(rendered.provenance()).map_err(|_| {
        configuration_diagnostic(
            "configuration_provenance_invalid",
            "The generated configuration provenance could not be captured.",
        )
    })?;
    let bytes = rendered.bytes().to_vec();
    let sha256 = rendered.sha256().to_string();
    Ok(FrozenRetroArchConfiguration {
        source_identity: json!({
            "kind": "generated",
            "recipeId": recipe_id,
            "appId": app.id,
            "configurationId": "main",
            "bindingSource": binding_source,
            "videoThreaded": video_threaded,
            "renderProvenance": provenance,
            "sha256": sha256,
            "byteLength": bytes.len(),
        }),
        bytes,
        sha256,
        operation,
    })
}

/// A saved file input must still select the path captured for this Recipe and input.
fn admitted_configuration_template<'a>(
    prepared: &'a PreparedConfiguration,
    app: &crate::authored_models::AppDefinitionV1,
    recipe: &Recipe,
) -> Option<&'a [u8]> {
    let config = recipe.config.as_ref()?;
    match &config.base {
        crate::model::RecipeConfigurationBaseV1::Template(id) => {
            let template = app
                .configurations
                .get(&config.configuration)?
                .templates
                .get(id)?;
            prepared
                .admitted_configuration_template_bytes
                .get(&format!("apps/{}", template.path))
                .map(Vec::as_slice)
        }
        crate::model::RecipeConfigurationBaseV1::Input(id) => {
            let binding = prepared
                .binding_resolution
                .resolved_inputs
                .iter()
                .find(|binding| {
                    binding.recipe_id == recipe.id
                        && binding.input_id == *id
                        && binding.source == Some(BindingSource::UserConfiguration)
                })?;
            let path = Path::new(binding.value.as_ref()?.as_str()?);
            let mut captures = prepared
                .external_template_captures
                .iter()
                .filter(|capture| capture.recipe_id == recipe.id && capture.input_id == *id);
            let capture = captures.next()?;
            (captures.next().is_none() && capture.original_path == path)
                .then(|| capture.opened.raw_bytes())
        }
    }
}

pub(crate) fn resolve_configuration_reset_values(
    prepared: &PreparedConfiguration,
    confirmation: &CurrentProfileConfirmation,
    recipe_id: &str,
) -> Result<
    indexmap::IndexMap<String, crate::configuration_renderer::ResolvedResetValue>,
    &'static str,
> {
    let recipe = prepared
        .recipes
        .iter()
        .find(|recipe| recipe.id == recipe_id)
        .filter(|_| {
            prepared
                .expanded_recipe_refs
                .iter()
                .any(|id| id == recipe_id)
        })
        .ok_or("configuration_reset_unresolved")?;
    let recipe_configuration = recipe
        .config
        .as_ref()
        .ok_or("configuration_reset_unresolved")?;
    let mut resets = indexmap::IndexMap::new();
    for (property_id, exposure) in &recipe_configuration.properties {
        if !matches!(
            exposure.override_operation.as_ref(),
            Some(crate::model::RecipeConfigOverrideV1::Reset)
        ) {
            continue;
        }
        let resolved = resolve_confirmed_managed_property_reset(
            prepared,
            confirmation,
            recipe_id,
            property_id,
        )?;
        resets.insert(property_id.clone(), resolved);
    }
    Ok(resets)
}

/// Resolves a reset from the current Device Plan recommendation or the App Definition default.
pub(crate) fn resolve_confirmed_managed_property_reset(
    prepared: &PreparedConfiguration,
    confirmation: &CurrentProfileConfirmation,
    recipe_id: &str,
    property_id: &str,
) -> Result<crate::configuration_renderer::ResolvedResetValue, &'static str> {
    let recipe = prepared
        .recipes
        .iter()
        .find(|recipe| recipe.id == recipe_id)
        .filter(|_| {
            prepared
                .expanded_recipe_refs
                .iter()
                .any(|id| id == recipe_id)
        })
        .ok_or("configuration_reset_unresolved")?;
    let recipe_configuration = recipe
        .config
        .as_ref()
        .ok_or("configuration_reset_unresolved")?;
    if !recipe_configuration.properties.contains_key(property_id) {
        return Err("configuration_reset_unresolved");
    }
    let app_definitions = prepared
        .admitted_app_definitions
        .as_deref()
        .ok_or("configuration_recommendation_unavailable")?;
    let app = app_definitions
        .iter()
        .find(|app| app.id == recipe_configuration.app_ref)
        .ok_or("configuration_reset_unresolved")?;
    let configuration = app
        .configurations
        .get(&recipe_configuration.configuration)
        .ok_or("configuration_reset_unresolved")?;
    let property = configuration
        .managed_properties
        .get(property_id)
        .ok_or("configuration_reset_unresolved")?;
    let identity = crate::recommendation_resolver::managed_property_identity_for_recipe(
        recipe,
        app,
        property_id,
    )
    .map_err(|_| "configuration_reset_unresolved")?;
    let recommendations = resolve_confirmed_base_recommendations(prepared, confirmation)?;
    let (value, source) = match recommendations.get(&identity) {
        Some(recommendation) => (
            recommendation.value.clone(),
            match recommendation.provenance.tier {
                crate::planner_device_plan::RecommendationTier::ExactModel => {
                    crate::configuration_renderer::ResetValueSource::ExactModelRecommendation
                }
                crate::planner_device_plan::RecommendationTier::Brand => {
                    crate::configuration_renderer::ResetValueSource::BrandRecommendation
                }
                crate::planner_device_plan::RecommendationTier::Generic => {
                    crate::configuration_renderer::ResetValueSource::GenericRecommendation
                }
            },
        ),
        None => (
            property
                .default
                .clone()
                .ok_or("configuration_reset_unresolved")?,
            crate::configuration_renderer::ResetValueSource::DeviceIndependentDefault,
        ),
    };
    if !crate::authored_models::managed_property_value_is_valid(property, &value) {
        return Err("configuration_reset_unresolved");
    }
    Ok(crate::configuration_renderer::ResolvedResetValue { value, source })
}

fn resolve_confirmed_base_recommendations(
    prepared: &PreparedConfiguration,
    confirmation: &CurrentProfileConfirmation,
) -> Result<
    std::collections::BTreeMap<
        crate::recommendation_resolver::ManagedPropertyIdentity,
        crate::recommendation_resolver::ResolvedRecommendation,
    >,
    &'static str,
> {
    let Some(parts) = prepared.device_plan_parts.as_ref() else {
        return Ok(std::collections::BTreeMap::new());
    };
    if parts.device_profile_ref != confirmation.profile_id
        || parts.device_plan_ref != confirmation.device_plan_id
    {
        return Err("configuration_recommendation_unavailable");
    }
    let app_definitions = prepared
        .admitted_app_definitions
        .as_deref()
        .ok_or("configuration_recommendation_unavailable")?;
    let context = crate::recommendation_resolver::RecommendationContext {
        profile_id: &confirmation.profile_id,
        plan_id: &confirmation.device_plan_id,
        model: confirmation.facts.model.as_deref().unwrap_or_default(),
        brand: confirmation.facts.brand.as_deref().unwrap_or_default(),
    };
    crate::recommendation_resolver::resolve_recommendations(
        context,
        &parts.recommendations,
        &prepared.recipes,
        &prepared.expanded_recipe_refs,
        app_definitions,
        &std::collections::BTreeMap::new(),
    )
    .map_err(|_| "configuration_recommendation_unavailable")
}

/// A visible span needs an exact non-sensitive binding. A sensitive ancestor
/// or descendant on the same target also protects the span.
pub(crate) fn managed_property_value_is_sensitive(
    prepared: &PreparedConfiguration,
    app_id: &str,
    target_id: &str,
    path: &[String],
) -> bool {
    let Some(app_definitions) = prepared.admitted_app_definitions.as_deref() else {
        return true;
    };
    let overlaps = |other: &[String]| other.starts_with(path) || path.starts_with(other);
    if prepared
        .sensitive_configuration_paths
        .iter()
        .any(|binding| {
            binding.app_id == app_id && binding.target_id == target_id && overlaps(&binding.path)
        })
    {
        return true;
    }
    let mut exact_match = false;
    for recommendation in &prepared.managed_property_recommendations {
        if recommendation.app_id != app_id {
            continue;
        }
        let Some(app) = app_definitions
            .iter()
            .find(|app| app.id == recommendation.app_id)
        else {
            return true;
        };
        let Some(configuration) = app.configurations.get(&recommendation.configuration_id) else {
            return true;
        };
        let Some(property) = configuration
            .managed_properties
            .get(&recommendation.property_id)
        else {
            return true;
        };
        if configuration.target != target_id {
            continue;
        }
        if recommendation.sensitive && overlaps(&property.path) {
            return true;
        }
        exact_match |= property.path == path;
    }
    !exact_match
}

fn configuration_diagnostic(
    code: impl Into<String>,
    message: &str,
) -> RuntimeConfigurationDiagnostic {
    RuntimeConfigurationDiagnostic {
        severity: "error",
        code: code.into(),
        message: message.to_string(),
        key: None,
        provenance: None,
        details: json!({}),
    }
}

fn create_configuration_planner_input_file(
    bytes: &[u8],
) -> Result<tempfile::NamedTempFile, &'static str> {
    let mut file = tempfile::Builder::new()
        .suffix(".cfg")
        .tempfile()
        .map_err(|_| "configuration_staging_unavailable")?;
    file.write_all(bytes)
        .and_then(|()| file.as_file().sync_all())
        .map_err(|_| "configuration_staging_unavailable")?;
    Ok(file)
}

fn frozen_configuration_value(
    frozen: &FrozenRetroArchConfiguration,
    target_identity: Value,
    configuration_backup_enabled: bool,
    backup_waiver_digest: Option<&str>,
) -> Value {
    let byte_length = frozen.bytes.len();
    let backup_mode = if frozen.operation == "replace" {
        if backup_waiver_digest.is_some() {
            "waived"
        } else if configuration_backup_enabled {
            "verified"
        } else {
            "disabled"
        }
    } else {
        "disabled"
    };
    let recovery_original_operation_id = if frozen
        .source_identity
        .get("kind")
        .and_then(Value::as_str)
        == Some("recovery_original")
    {
        frozen
            .source_identity
            .get("operationId")
            .and_then(Value::as_str)
    } else {
        None
    };
    let mut artifact = json!({
        "type": "configuration_artifact",
        "schemaVersion": 1,
        "bytes": frozen.bytes,
        "byteLength": byte_length,
        "sha256": frozen.sha256,
        "operation": frozen.operation,
        "sourceIdentity": frozen.source_identity,
        "targetIdentity": target_identity,
        "absencePrecondition": Value::Null,
        "originalFilePrecondition": Value::Null,
        "backupMode": backup_mode,
        "backupWaiverDigest": if backup_mode == "waived" {
            backup_waiver_digest
        } else {
            None
        },
    });
    if let Some(operation_id) = recovery_original_operation_id {
        artifact["recoveryOriginalOperationId"] = json!(operation_id);
    }
    artifact
}

fn bind_frozen_configuration_to_plan(
    plan: &mut ExecutionPlan,
    recipe_id: &str,
    artifact: Value,
) -> Result<(), &'static str> {
    let seed_step_ids = plan
        .steps
        .iter()
        .filter(|step| step.recipe_ref == recipe_id && step.id.ends_with("seed_retroarch_cfg"))
        .map(|step| step.id.clone())
        .collect::<Vec<_>>();
    let [seed_step_id] = seed_step_ids.as_slice() else {
        return Err("configuration_create_step_missing");
    };
    let seed_step = plan
        .steps
        .iter_mut()
        .find(|step| step.id == *seed_step_id)
        .ok_or("configuration_create_step_missing")?;
    if seed_step.type_name != "copy_files" {
        return Err("configuration_create_step_invalid");
    }
    let copy_policy = match artifact.get("operation").and_then(Value::as_str) {
        Some("create") => "create_only",
        Some("replace") => "replace",
        _ => return Err("configuration_operation_invalid"),
    };
    let recovery_original =
        artifact["sourceIdentity"]["kind"].as_str() == Some("recovery_original");
    seed_step.params.insert(
        "source".to_string(),
        crate::planner::ExecutionParamValue::Literal { value: artifact },
    );
    seed_step.params.insert(
        "copy_policy".to_string(),
        crate::planner::ExecutionParamValue::Literal {
            value: Value::String(copy_policy.to_string()),
        },
    );

    let configuration_input_id = format!("{recipe_id}/retroarch_cfg");
    let source_mode_input_id = format!("{recipe_id}/retroarch_cfg_source");
    for input in &mut plan.inputs {
        if input.id == configuration_input_id
            || (recovery_original && input.id == source_mode_input_id)
        {
            input.value.value = Value::Null;
            input.value.location = None;
        }
    }
    for input in &mut plan.resolved_inputs {
        if input.key == configuration_input_id
            || (recovery_original && input.key == source_mode_input_id)
        {
            input.value = None;
        }
    }

    if recipe_id == "app.retroarch.provision" {
        if let Some(launch_step) = plan
            .steps
            .iter_mut()
            .find(|step| step.recipe_ref == recipe_id && step.id.ends_with("launch_retroarch"))
        {
            if !launch_step.dependencies.contains(seed_step_id) {
                launch_step.dependencies.push(seed_step_id.clone());
            }
        }
    }

    Ok(())
}

#[derive(Debug)]
pub(crate) enum ConfigurationContextError {
    MissingDevicePlan,
    UserConfiguration(UserConfigurationLoadError),
    Catalog(PlannerLoadError),
}

impl ConfigurationContextError {
    pub(crate) fn code(&self) -> &str {
        match self {
            Self::MissingDevicePlan => "configuration_context_missing_device_plan",
            Self::UserConfiguration(error) => error.code,
            Self::Catalog(error) => error.code(),
        }
    }
}

impl std::fmt::Display for ConfigurationContextError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingDevicePlan => formatter.write_str(
                "Configuration context requires devicePlan or a saved user configuration.",
            ),
            Self::UserConfiguration(error) => error.fmt(formatter),
            Self::Catalog(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for ConfigurationContextError {}

pub(crate) fn prepare_configuration(
    request: ConfigurationContextRequest,
) -> Result<PreparedConfiguration, ConfigurationContextError> {
    prepare_configuration_with_restriction(request, false)
}

/// The caller supplies fresh device facts from the session that confirmed the profile.
/// This value is request-scoped and carries no persisted or reusable authority.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub(crate) struct CurrentProfileConfirmation {
    pub profile_id: String,
    pub device_plan_id: String,
    pub catalog: CatalogSnapshot,
    pub facts: crate::device_probe::DetectedDeviceFacts,
}

/// Prepare saved intent after confirming the current profile and catalog.
/// The current App Definition catalog must have no diagnostics before saved
/// configuration inputs are admitted.
/// Callers must also apply current planning facts, including Android API level,
/// to the request context before planning. Confirmation facts establish profile
/// eligibility and are not copied into the planner context.
#[allow(dead_code)]
pub(crate) fn prepare_confirmed_saved_configuration(
    request: ConfigurationContextRequest,
    saved: UserConfiguration,
    confirmation: Option<&CurrentProfileConfirmation>,
) -> Result<PreparedConfiguration, &'static str> {
    let confirmation = confirmation.ok_or("profile_confirmation_required")?;
    let admitted =
        ConfirmedSavedCatalog::capture(&request.catalog).map_err(|error| error.code())?;
    prepare_confirmed_saved_configuration_from_catalog(request, saved, confirmation, &admitted)
}

pub(crate) fn prepare_confirmed_saved_configuration_from_catalog(
    request: ConfigurationContextRequest,
    saved: UserConfiguration,
    confirmation: &CurrentProfileConfirmation,
    admitted: &ConfirmedSavedCatalog,
) -> Result<PreparedConfiguration, &'static str> {
    prepare_confirmed_saved_configuration_from_catalog_with_templates(
        request,
        saved,
        confirmation,
        admitted,
        None,
        None,
        None,
    )
}

pub(crate) fn prepare_confirmed_saved_configuration_from_catalog_with_templates(
    mut request: ConfigurationContextRequest,
    mut saved: UserConfiguration,
    confirmation: &CurrentProfileConfirmation,
    admitted: &ConfirmedSavedCatalog,
    retained_templates: Option<&[ConfirmedExternalTemplateCapture]>,
    verified_library_template: Option<&ConfirmedExternalTemplateCapture>,
    restore_original_operation_id: Option<&str>,
) -> Result<PreparedConfiguration, &'static str> {
    if restore_original_operation_id.is_some() {
        for recipe_id in RETROARCH_CONFIGURATION_RECIPE_IDS {
            request
                .explicit_bindings
                .shift_remove(&format!("{recipe_id}/retroarch_cfg"));
            request
                .explicit_bindings
                .shift_remove(&format!("{recipe_id}/retroarch_cfg_source"));
            saved
                .bindings
                .shift_remove(&format!("{recipe_id}/retroarch_cfg"));
            saved
                .bindings
                .shift_remove(&format!("{recipe_id}/retroarch_cfg_source"));
        }
    }
    let clear_unknown_confirmed_api_level = confirmation.facts.android_api_level.is_none();
    if clear_unknown_confirmed_api_level {
        let context = request
            .device_context
            .get_or_insert_with(DeviceContextOverride::default);
        context.android_api_level = None;
    }
    let parts = confirmed_saved_inputs(&request, &saved, confirmation, admitted)?;
    let mut prepared = prepare_loaded_configuration(
        request,
        false,
        parts.device_plan_ref.clone(),
        Some(saved),
        admitted.recipes.clone(),
        Ok(parts),
        (clear_unknown_confirmed_api_level, verified_library_template),
    );
    if prepared
        .binding_resolution
        .diagnostics
        .iter()
        .any(|diagnostic| diagnostic.provenance == Some(BindingSource::UserConfiguration))
    {
        return Err("saved_configuration_repair_required");
    }
    prepared.admitted_app_definitions = Some(admitted.app_definitions.clone());
    prepared.admitted_configuration_template_bytes =
        capture_admitted_retroarch_template_bytes(&prepared, admitted)?;
    prepared.external_template_captures = match retained_templates {
        Some(captures) => captures.to_vec(),
        None => capture_confirmed_external_templates(&prepared)?,
    };
    prepared.managed_property_recommendations =
        resolve_confirmed_managed_property_recommendations(&mut prepared, confirmation, admitted)?;
    Ok(prepared)
}

/// Captures selected RetroArch template bytes from the admitted catalog snapshot.
fn capture_admitted_retroarch_template_bytes(
    prepared: &PreparedConfiguration,
    admitted: &ConfirmedSavedCatalog,
) -> Result<std::collections::BTreeMap<String, Vec<u8>>, &'static str> {
    let mut templates = std::collections::BTreeMap::new();
    for recipe_id in RETROARCH_CONFIGURATION_RECIPE_IDS {
        if !prepared
            .expanded_recipe_refs
            .iter()
            .any(|id| id == recipe_id)
        {
            continue;
        }
        let Some(recipe) = prepared
            .recipes
            .iter()
            .find(|recipe| recipe.id == *recipe_id)
        else {
            continue;
        };
        let Some(recipe_configuration) = recipe.config.as_ref() else {
            continue;
        };
        let crate::model::RecipeConfigurationBaseV1::Template(template_id) =
            &recipe_configuration.base
        else {
            continue;
        };
        let app = admitted
            .app_definitions
            .iter()
            .find(|app| app.id == recipe_configuration.app_ref)
            .ok_or("saved_configuration_repair_required")?;
        let configuration = app
            .configurations
            .get(&recipe_configuration.configuration)
            .ok_or("saved_configuration_repair_required")?;
        let template = configuration
            .templates
            .get(template_id)
            .ok_or("saved_configuration_repair_required")?;
        if !crate::authored_models::is_valid_app_configuration_template_path(
            &app.id,
            &template.path,
        ) {
            return Err("saved_configuration_repair_required");
        }
        let relative_path = format!("apps/{}", template.path);
        if let Some(captured_template) = admitted.captured.template_file(&relative_path) {
            templates.insert(relative_path, captured_template.bytes().to_vec());
        }
    }
    Ok(templates)
}

fn capture_confirmed_external_templates(
    prepared: &PreparedConfiguration,
) -> Result<Vec<ConfirmedExternalTemplateCapture>, &'static str> {
    let mut captures = Vec::new();
    for recipe_id in &prepared.expanded_recipe_refs {
        let recipe = prepared
            .recipes
            .iter()
            .find(|recipe| &recipe.id == recipe_id)
            .ok_or("saved_configuration_repair_required")?;
        let Some(config) = recipe.config.as_ref() else {
            continue;
        };
        let crate::model::RecipeConfigurationBaseV1::Input(input_id) = &config.base else {
            continue;
        };
        let declaration = recipe
            .inputs
            .get(input_id)
            .ok_or("saved_configuration_repair_required")?;
        if declaration.multiple || !matches!(declaration.type_name.as_str(), "file" | "path") {
            continue;
        }
        let Some(binding) = prepared
            .binding_resolution
            .resolved_inputs
            .iter()
            .find(|binding| {
                binding.recipe_id == recipe.id
                    && binding.input_id == *input_id
                    && binding.source == Some(BindingSource::UserConfiguration)
            })
        else {
            continue;
        };
        let Some(path) = binding.value.as_ref().and_then(Value::as_str) else {
            continue;
        };
        captures.push(ConfirmedExternalTemplateCapture::capture(
            &recipe.id,
            input_id,
            PathBuf::from(path),
        )?);
        let capture = captures.last().expect("capture was just appended");
        let app = prepared
            .admitted_app_definitions
            .as_ref()
            .and_then(|apps| apps.iter().find(|app| app.id == config.app_ref))
            .ok_or("saved_configuration_repair_required")?;
        let format = app
            .configurations
            .get(&config.configuration)
            .ok_or("saved_configuration_repair_required")?
            .format;
        crate::configuration_renderer::validate_captured_template_bytes(
            format,
            capture.opened.raw_bytes(),
            &config.input_template_variables,
            &config.variables,
        )
        .map_err(|_| "saved_configuration_repair_required")?;
    }
    Ok(captures)
}

fn resolve_confirmed_managed_property_recommendations(
    prepared: &mut PreparedConfiguration,
    confirmation: &CurrentProfileConfirmation,
    admitted: &ConfirmedSavedCatalog,
) -> Result<Vec<ManagedPropertyRecommendationDescription>, &'static str> {
    let Some(parts) = prepared.device_plan_parts.as_ref() else {
        return Ok(Vec::new());
    };
    let app_definitions = app_definitions_for_prepared(prepared);
    let mut explicit_sources = std::collections::BTreeMap::<
        crate::recommendation_resolver::ManagedPropertyIdentity,
        std::collections::BTreeMap<String, Value>,
    >::new();
    let mut explicit_details = std::collections::BTreeMap::new();
    let mut sensitive_paths = BTreeSet::new();
    for recipe_id in &prepared.expanded_recipe_refs {
        let Some(recipe) = prepared
            .recipes
            .iter()
            .find(|recipe| &recipe.id == recipe_id)
        else {
            return Err("saved_configuration_repair_required");
        };
        let Some(config) = recipe.config.as_ref() else {
            continue;
        };
        let Some(app) = app_definitions.iter().find(|app| app.id == config.app_ref) else {
            continue;
        };
        let configuration = app
            .configurations
            .get(&config.configuration)
            .ok_or("saved_configuration_repair_required")?;
        for property_id in configuration.managed_properties.keys() {
            let property = configuration
                .managed_properties
                .get(property_id)
                .ok_or("saved_configuration_repair_required")?;
            let identity = crate::recommendation_resolver::managed_property_identity_for_recipe(
                recipe,
                app,
                property_id,
            )
            .map_err(|_| "saved_configuration_repair_required")?;
            let selected_input = match &config.base {
                crate::model::RecipeConfigurationBaseV1::Template(_) => {
                    crate::configuration_renderer::
                        selected_template_binding_for_managed_property_from_captured_catalog(
                            app,
                            recipe,
                            property_id,
                            admitted.captured(),
                        )
                        .map_err(|_| "saved_configuration_repair_required")?
                }
                crate::model::RecipeConfigurationBaseV1::Input(template_input_id) => {
                    let capture = prepared.external_template_captures.iter().find(|capture| {
                        capture.recipe_id == recipe.id && capture.input_id == *template_input_id
                    });
                    let Some(capture) = capture else { continue };
                    let configuration = app.configurations.get(&config.configuration)
                        .ok_or("saved_configuration_repair_required")?;
                    let property = configuration.managed_properties.get(property_id)
                        .ok_or("saved_configuration_repair_required")?;
                    crate::configuration_renderer::selected_input_for_managed_property_from_template_bytes(
                        configuration.format,
                        &property.path,
                        capture.opened.raw_bytes(),
                        &config.input_template_variables,
                        &config.variables,
                    )
                    .map_err(|_| "saved_configuration_repair_required")?
                }
            };
            let Some(input_id) = selected_input else {
                continue;
            };
            if recipe
                .inputs
                .get(&input_id)
                .is_some_and(|input| input.sensitive)
            {
                sensitive_paths.insert(identity.clone());
            }
            // An override replaces the selected input's value, but the old
            // target can still contain bytes supplied by that input.
            if config
                .properties
                .get(property_id)
                .is_some_and(|exposure| exposure.override_operation.is_some())
            {
                continue;
            }
            let Some(binding) =
                prepared
                    .binding_resolution
                    .resolved_inputs
                    .iter()
                    .find(|binding| {
                        binding.recipe_id == recipe.id
                            && binding.input_id == input_id.as_str()
                            && binding.source == Some(BindingSource::UserConfiguration)
                    })
            else {
                continue;
            };
            let Some(value) = binding.value.as_ref() else {
                continue;
            };
            if recipe
                .inputs
                .get(&input_id)
                .is_some_and(|declaration| declaration.type_name == "setup_location_ref")
            {
                continue;
            }
            if !crate::authored_models::managed_property_value_is_valid(property, value) {
                return Err("saved_configuration_repair_required");
            }
            explicit_sources
                .entry(identity.clone())
                .or_default()
                .insert(recipe.id.clone(), value.clone());
            explicit_details.insert(
                identity,
                (
                    recipe.id.clone(),
                    config.configuration.clone(),
                    property_id.clone(),
                    value.clone(),
                ),
            );
        }
    }
    let explicit_values = explicit_sources
        .iter()
        .filter_map(|(identity, sources)| {
            prepared
                .expanded_recipe_refs
                .iter()
                .rev()
                .find_map(|recipe_id| sources.get(recipe_id).cloned())
                .map(|value| (identity.clone(), value))
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let context = crate::recommendation_resolver::RecommendationContext {
        profile_id: &confirmation.profile_id,
        plan_id: &confirmation.device_plan_id,
        model: confirmation.facts.model.as_deref().unwrap_or_default(),
        brand: confirmation.facts.brand.as_deref().unwrap_or_default(),
    };
    let resolved = crate::recommendation_resolver::resolve_recommendations(
        context,
        &parts.recommendations,
        &prepared.recipes,
        &prepared.expanded_recipe_refs,
        &app_definitions,
        &explicit_values,
    )
    .map_err(|_| "configuration_recommendation_unavailable")?;
    let resolved_ids = resolved
        .keys()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    let mut descriptions = resolved
        .into_iter()
        .map(|(identity, recommendation)| {
            let explicit_recipe_id = explicit_sources.get(&identity).and_then(|sources| {
                prepared
                    .expanded_recipe_refs
                    .iter()
                    .rev()
                    .find(|recipe_id| sources.contains_key(*recipe_id))
                    .cloned()
            });
            let sensitive = sensitive_paths.contains(&identity);
            ManagedPropertyRecommendationDescription {
                profile_id: recommendation.provenance.profile_id,
                plan_id: recommendation.provenance.plan_id,
                recipe_id: recommendation.provenance.recipe_id,
                app_id: recommendation.provenance.app_id,
                configuration_id: recommendation.provenance.configuration_id,
                property_id: recommendation.provenance.property_id,
                value: if sensitive && recommendation.provenance.explicit {
                    Value::Null
                } else {
                    recommendation.value
                },
                tier: match recommendation.provenance.tier {
                    crate::planner_device_plan::RecommendationTier::ExactModel => "exact_model",
                    crate::planner_device_plan::RecommendationTier::Brand => "brand",
                    crate::planner_device_plan::RecommendationTier::Generic => "generic",
                },
                explicit: recommendation.provenance.explicit,
                override_recipe_id: explicit_recipe_id,
                override_value: explicit_sources
                    .get(&identity)
                    .and_then(|sources| {
                        prepared
                            .expanded_recipe_refs
                            .iter()
                            .rev()
                            .find_map(|recipe_id| sources.get(recipe_id).cloned())
                    })
                    .map(|value| if sensitive { Value::Null } else { value }),
                sensitive,
            }
        })
        .collect::<Vec<_>>();
    for (identity, (recipe_id, configuration_id, property_id, value)) in explicit_details {
        if resolved_ids.contains(&identity) {
            continue;
        }
        let sensitive = sensitive_paths.contains(&identity);
        descriptions.push(ManagedPropertyRecommendationDescription {
            profile_id: confirmation.profile_id.clone(),
            plan_id: confirmation.device_plan_id.clone(),
            recipe_id: recipe_id.clone(),
            app_id: identity.app_id,
            configuration_id,
            property_id,
            value: if sensitive {
                Value::Null
            } else {
                value.clone()
            },
            tier: "explicit_saved",
            explicit: true,
            override_recipe_id: Some(recipe_id),
            override_value: Some(if sensitive { Value::Null } else { value }),
            sensitive,
        });
    }
    prepared.sensitive_configuration_paths = sensitive_paths;
    Ok(descriptions)
}

fn confirmed_saved_inputs(
    request: &ConfigurationContextRequest,
    saved: &UserConfiguration,
    confirmation: &CurrentProfileConfirmation,
    admitted: &ConfirmedSavedCatalog,
) -> Result<PlannerInputParts, &'static str> {
    let same_catalog = match (confirmation.catalog.identity(), request.catalog.identity()) {
        (Some(confirmed), Some(requested)) => confirmed == requested,
        (None, None) => confirmation.catalog.root() == request.catalog.root(),
        _ => false,
    };
    if !same_catalog || admitted.captured.root() != request.catalog.root() {
        return Err("profile_confirmation_stale");
    }
    let requested_plan = request
        .device_plan
        .as_deref()
        .ok_or("requested_device_plan_required")?;
    if confirmation.device_plan_id != requested_plan {
        return Err("saved_device_plan_mismatch");
    }

    let parts = planner_device_plan::planner_input_parts_from_inventory(
        &admitted.inventory,
        requested_plan,
        &admitted.recipes,
    )
    .map_err(|_| "saved_device_plan_unresolved")?;
    if parts.device_profile_ref != confirmation.profile_id {
        return Err("confirmed_profile_mismatch");
    }

    let match_result = admitted
        .inventory
        .match_device(&confirmation.facts)
        .map_err(|_| "profile_eligibility_unavailable")?;
    let selected_profile = match_result["profiles"]
        .as_array()
        .and_then(|profiles| {
            profiles
                .iter()
                .find(|profile| profile["profileId"] == confirmation.profile_id)
        })
        .ok_or("confirmed_profile_unresolved")?;
    // Missing evidence for a competing model blocks model selection. A confirmed
    // generic fallback still has to satisfy its own eligibility and plan checks.
    if match_result["resolutionStatus"] == "incomplete" && selected_profile["generic"] != true {
        return Err("profile_identification_incomplete");
    }
    if selected_profile["eligibility"] != "eligible"
        || !selected_profile["plans"]
            .as_array()
            .is_some_and(|plans| plans.iter().any(|plan| plan["planId"] == requested_plan))
    {
        return Err("confirmed_profile_ineligible");
    }

    let saved_baseline = saved
        .compatibility
        .as_ref()
        .ok_or("saved_configuration_repair_required")?;
    if saved_baseline.device_plan.id != saved.device_plan {
        return Err("saved_configuration_repair_required");
    }
    let origin_parts = planner_device_plan::planner_input_parts_from_inventory(
        &admitted.inventory,
        &saved.device_plan,
        &admitted.recipes,
    )
    .map_err(|_| "saved_configuration_repair_required")?;
    let origin = user_configuration::device_plan_compatibility_snapshot(saved, &origin_parts);
    if saved_baseline.device_plan.fingerprint != origin.fingerprint {
        return Err("saved_configuration_repair_required");
    }
    if origin_parts.device_profile_ref != confirmation.profile_id {
        return Err("saved_setup_blank");
    }
    if saved.device_plan != requested_plan {
        return Err("saved_device_plan_mismatch");
    }
    let current = user_configuration::compatibility_baseline_from_captured_parts(
        saved,
        &admitted.recipes,
        &parts,
        &admitted.app_definitions,
        &admitted.captured,
    )
    .map_err(|_| "saved_configuration_repair_required")?;
    if user_configuration::compatibility_baseline_state(saved, &current)
        != user_configuration::CompatibilityBaselineState::Unchanged
    {
        return Err("saved_configuration_repair_required");
    }

    // The planner expands recipes in request order. Restore the same ordered
    // selection that was checked against the saved baseline.
    if request
        .selected_recipes
        .as_ref()
        .is_some_and(|selection| selection != &saved.selected_recipes)
    {
        return Err("saved_recipe_selection_mismatch");
    }

    Ok(parts)
}

fn prepare_configuration_with_restriction(
    mut request: ConfigurationContextRequest,
    restrict_privileged_execution: bool,
) -> Result<PreparedConfiguration, ConfigurationContextError> {
    let recipes = crate::planner::load_top_level_recipes(request.catalog.root())
        .map_err(ConfigurationContextError::Catalog)?;
    let saved = match request.user_configuration.take() {
        Some(UserConfigurationSource::Reference(reference)) => Some(
            user_configuration::load_user_configuration_reference(
                request.configuration_root.as_deref(),
                &reference,
            )
            .map(|(_, configuration)| configuration)
            .map_err(ConfigurationContextError::UserConfiguration)?,
        ),
        Some(UserConfigurationSource::Inline(configuration)) => Some(*configuration),
        None => None,
    };
    let effective_device_plan = request
        .device_plan
        .clone()
        .or_else(|| {
            saved
                .as_ref()
                .map(|configuration| configuration.device_plan.clone())
        })
        .ok_or(ConfigurationContextError::MissingDevicePlan)?;

    let parts = planner_device_plan::load_planner_input_parts(
        request.catalog.root(),
        &effective_device_plan,
        &recipes,
    );
    Ok(prepare_loaded_configuration(
        request,
        restrict_privileged_execution,
        effective_device_plan,
        saved,
        recipes,
        parts,
        (false, None),
    ))
}

// Resolve the exact inputs supplied by the caller. Reloading a confirmed plan
// here could apply saved choices to a profile assigned after validation.
fn prepare_loaded_configuration(
    request: ConfigurationContextRequest,
    restrict_privileged_execution: bool,
    effective_device_plan: String,
    saved: Option<UserConfiguration>,
    recipes: Vec<Recipe>,
    parts: Result<PlannerInputParts, PlannerLoadError>,
    confirmed_template_context: (bool, Option<&ConfirmedExternalTemplateCapture>),
) -> PreparedConfiguration {
    let (clear_unknown_confirmed_api_level, verified_library_template) = confirmed_template_context;
    let parts = parts.map(|mut parts| {
        if clear_unknown_confirmed_api_level {
            parts.device_context.android_api_level = None;
        }
        parts
    });
    let recipe_map = recipes
        .iter()
        .cloned()
        .map(|recipe| (recipe.id.clone(), recipe))
        .collect::<HashMap<_, _>>();
    let mut diagnostics = Vec::new();
    let device_plan_parts = match parts {
        Ok(parts) => Some(parts),
        Err(error) => {
            diagnostics.push(planner_load_diagnostic(&error, &effective_device_plan));
            None
        }
    };
    let mut runtime_capability_availability = request.runtime_capability_availability;
    if restrict_privileged_execution {
        if let Some(availability) = runtime_capability_availability.as_mut() {
            availability.root_shell = false;
            availability.app_data_write = false;
            availability.root_shell_route = None;
        }
    }
    let runtime_capabilities = device_plan_parts.as_ref().map(|parts| {
        apply_runtime_capability_availability(
            parts.runtime_capabilities.clone(),
            runtime_capability_availability.as_ref(),
            restrict_privileged_execution,
        )
    });
    let selected_recipe_refs = request
        .selected_recipes
        .clone()
        .or_else(|| {
            saved
                .as_ref()
                .map(|configuration| configuration.selected_recipes.clone())
        })
        .or_else(|| {
            device_plan_parts
                .as_ref()
                .map(|parts| parts.selected_recipe_refs.clone())
        })
        .unwrap_or_default();
    let (expanded_recipe_refs, dependency_errors) =
        expand_recipe_dependencies(&recipe_map, &selected_recipe_refs);
    diagnostics.extend(
        dependency_errors
            .into_iter()
            .map(planner_message_diagnostic),
    );

    let user_configuration_bindings = saved
        .map(|configuration| configuration.bindings)
        .unwrap_or_default();
    let device_plan_input_bindings = device_plan_parts
        .as_ref()
        .map(|parts| parts.device_plan_input_bindings.clone())
        .unwrap_or_default();
    let mut binding_resolution = resolve_runtime_bindings(
        &recipe_map,
        &expanded_recipe_refs,
        &request.explicit_bindings,
        &user_configuration_bindings,
        &device_plan_input_bindings,
    );
    if let Some(capture) = verified_library_template.filter(|capture| {
        capture.verified_library_payload
            && matches!(
                recipe_map
                    .get(&capture.recipe_id)
                    .and_then(|recipe| recipe.inputs.get(&capture.input_id))
                    .map(|input| input.type_name.as_str()),
                Some("file" | "path")
            )
    }) {
        let key = format!("{}/{}", capture.recipe_id, capture.input_id);
        let payload_path = capture.original_path.to_str();
        let is_current_binding = binding_resolution.resolved_inputs.iter().any(|binding| {
            binding.recipe_id == capture.recipe_id
                && binding.input_id == capture.input_id
                && binding.source == Some(BindingSource::UserConfiguration)
                && binding.value.as_ref().and_then(Value::as_str) == payload_path
        });
        if is_current_binding {
            let prefix_error = format!("Input '{key}' is outside its allowed path prefixes.");
            binding_resolution.diagnostics.retain(|diagnostic| {
                !(diagnostic.key == key
                    && diagnostic.code == "binding_validation_failed"
                    && diagnostic.message == prefix_error)
            });
        }
    }
    diagnostics.extend(
        binding_resolution
            .diagnostics
            .iter()
            .map(binding_diagnostic),
    );
    diagnostics.extend(input_reuse_diagnostics(
        &recipe_map,
        &binding_resolution.resolved_inputs,
    ));

    PreparedConfiguration {
        catalog: request.catalog,
        admitted_configuration_template_bytes: std::collections::BTreeMap::new(),
        admitted_app_definitions: None,
        sensitive_configuration_paths: BTreeSet::new(),
        managed_property_recommendations: Vec::new(),
        effective_device_plan,
        recipes,
        selected_recipe_refs,
        expanded_recipe_refs,
        explicit_bindings: request.explicit_bindings,
        user_configuration_bindings,
        device_plan_input_bindings,
        device_plan_parts,
        runtime_capabilities: runtime_capabilities.unwrap_or(crate::planner::RuntimeCapabilities {
            adb_available: false,
            apk_install: false,
            shared_storage_write: false,
            app_launch: false,
            shell_command: false,
            package_remove_for_user: false,
            root_shell: false,
            app_data_write: false,
            root_shell_route: None,
        }),
        runtime_capability_availability,
        device_context: request.device_context,
        target_device: request.target_device,
        binding_resolution,
        external_template_captures: Vec::new(),
        diagnostics,
    }
}

impl PreparedConfiguration {
    pub(crate) fn planner_input(&self, plan_id: String) -> Option<PlannerInput> {
        let parts = self.device_plan_parts.as_ref()?;
        let mut device_context = parts.device_context.clone();
        if let Some(overrides) = &self.device_context {
            if let Some(manufacturer) = &overrides.manufacturer {
                device_context.manufacturer = manufacturer.clone();
            }
            if let Some(model) = &overrides.model {
                device_context.model = model.clone();
            }
            if let Some(android_version) = overrides.android_version {
                device_context.android_version = android_version;
            }
            if let Some(android_api_level) = overrides.android_api_level {
                device_context.android_api_level = Some(android_api_level);
            }
            if let Some(device_tags) = &overrides.device_tags {
                device_context.device_tags = device_tags.clone();
            }
        }
        let input = PlannerInput {
            recipes: self.recipes.clone(),
            selected_recipe_refs: self.selected_recipe_refs.clone(),
            explicit_input_bindings: self.explicit_bindings.clone(),
            user_configuration_bindings: self.user_configuration_bindings.clone(),
            device_plan_input_bindings: self.device_plan_input_bindings.clone(),
            plan_id,
            device_plan_ref: parts.device_plan_ref.clone(),
            device_profile_ref: parts.device_profile_ref.clone(),
            device_context,
            runtime_capabilities: self.runtime_capabilities.clone(),
            config_write_destination: None,
            catalog_identity: self.catalog.identity().cloned(),
            target_device: self.target_device.clone(),
            device_plan_presentation: Some(crate::planner::ExecutionDevicePlanSnapshot {
                id: parts.device_plan_ref.clone(),
                name: parts.device_plan_name.clone(),
                description: parts.device_plan_description.clone(),
            }),
        };
        Some(input)
    }
}

#[cfg(test)]
pub(crate) fn plan_configuration(
    request: ConfigurationContextRequest,
) -> Result<PlanConfigurationResult, ConfigurationContextError> {
    plan_configuration_with_restriction(request, false, true, None)
}

pub(crate) fn plan_configuration_with_restriction(
    request: ConfigurationContextRequest,
    restrict_privileged_execution: bool,
    configuration_backup_enabled: bool,
    backup_waiver_digest: Option<&str>,
) -> Result<PlanConfigurationResult, ConfigurationContextError> {
    let prepared = prepare_configuration_with_restriction(request, restrict_privileged_execution)?;
    plan_prepared_configuration_with_restriction(
        &prepared,
        restrict_privileged_execution,
        configuration_backup_enabled,
        backup_waiver_digest,
        None,
        None,
    )
}

/// Plans the confirmed setup, using verified Recovery Original bytes for a restore.
pub(crate) fn plan_confirmed_saved_configuration_for_apply(
    prepared: &PreparedConfiguration,
    confirmation: &CurrentProfileConfirmation,
    runtime_availability: RuntimeCapabilityAvailability,
    configuration_backup_enabled: bool,
    restore_original_operation_id: Option<&str>,
) -> Result<PlanConfigurationResult, ConfigurationContextError> {
    let mut prepared = prepared.clone();
    prepared.runtime_capability_availability = Some(runtime_availability.clone());
    prepared.runtime_capabilities = apply_runtime_capability_availability(
        prepared.runtime_capabilities,
        Some(&runtime_availability),
        false,
    );
    plan_prepared_configuration_with_restriction(
        &prepared,
        false,
        configuration_backup_enabled,
        None,
        Some(confirmation),
        restore_original_operation_id,
    )
}

fn select_recovery_original_configuration_source(
    prepared: &PreparedConfiguration,
    operation_id: &str,
) -> Result<RetroArchConfigurationSource, &'static str> {
    if operation_id.trim().is_empty() {
        return Err("configuration_recovery_original_unavailable");
    }
    let selected_recipe_ids = prepared
        .selected_recipe_refs
        .iter()
        .filter(|recipe_id| RETROARCH_CONFIGURATION_RECIPE_IDS.contains(&recipe_id.as_str()))
        .filter(|recipe_id| {
            prepared
                .expanded_recipe_refs
                .iter()
                .any(|expanded| expanded == *recipe_id)
        })
        .collect::<Vec<_>>();
    let [recipe_id] = selected_recipe_ids.as_slice() else {
        return Err("configuration_apply_plan_unavailable");
    };
    if !prepared
        .recipes
        .iter()
        .any(|recipe| recipe.id == **recipe_id)
    {
        return Err("configuration_recipe_missing");
    }
    Ok(RetroArchConfigurationSource::RecoveryOriginal {
        recipe_id: (*recipe_id).clone(),
        operation_id: operation_id.to_owned(),
    })
}

fn plan_prepared_configuration_with_restriction(
    prepared: &PreparedConfiguration,
    restrict_privileged_execution: bool,
    configuration_backup_enabled: bool,
    backup_waiver_digest: Option<&str>,
    confirmation: Option<&CurrentProfileConfirmation>,
    restore_original_operation_id: Option<&str>,
) -> Result<PlanConfigurationResult, ConfigurationContextError> {
    let resolved_inputs = prepared.binding_resolution.resolved_inputs.clone();
    if prepared
        .diagnostics
        .iter()
        .any(|diagnostic| diagnostic.severity == "error")
    {
        return Ok(PlanConfigurationResult {
            plan: None,
            plan_digest: None,
            review: None,
            copy_commit_preparation_required: false,
            resolved_inputs,
            diagnostics: prepared.diagnostics.clone(),

            ..Default::default()
        });
    }
    let selected_configuration = match restore_original_operation_id {
        Some(operation_id) => {
            select_recovery_original_configuration_source(prepared, operation_id).map(Some)
        }
        None => select_retroarch_configuration_source(&resolved_inputs),
    };
    let selected_configuration = match selected_configuration {
        Ok(source) => source,
        Err(code) => {
            let mut diagnostics = prepared.diagnostics.clone();
            diagnostics.push(configuration_diagnostic(
                code,
                "The selected RetroArch configuration inputs conflict or are invalid.",
            ));
            return Ok(PlanConfigurationResult {
                plan: None,
                plan_digest: None,
                review: None,
                copy_commit_preparation_required: false,
                resolved_inputs,
                diagnostics,

                ..Default::default()
            });
        }
    };
    let frozen_configuration = match selected_configuration.as_ref() {
        Some(RetroArchConfigurationSource::Generated {
            recipe_id,
            video_threaded,
            binding_source,
            operation,
        }) => match freeze_generated_retroarch_configuration(
            prepared,
            recipe_id,
            *video_threaded,
            *binding_source,
            operation.clone(),
            confirmation,
        ) {
            Ok(frozen) => Some(frozen),
            Err(diagnostic) => {
                let mut diagnostics = prepared.diagnostics.clone();
                diagnostics.push(diagnostic);
                return Ok(PlanConfigurationResult {
                    plan: None,
                    plan_digest: None,
                    review: None,
                    copy_commit_preparation_required: false,
                    resolved_inputs,
                    diagnostics,

                    ..Default::default()
                });
            }
        },
        Some(RetroArchConfigurationSource::Uploaded {
            recipe_id,
            path,
            binding_source,
            operation,
        }) => match freeze_uploaded_retroarch_configuration(
            recipe_id,
            path,
            *binding_source,
            operation.clone(),
        ) {
            Ok(frozen) => Some(frozen),
            Err(code) => {
                let mut diagnostics = prepared.diagnostics.clone();
                diagnostics.push(configuration_diagnostic(
                    code,
                    "The supplied RetroArch configuration could not be frozen safely.",
                ));
                return Ok(PlanConfigurationResult {
                    plan: None,
                    plan_digest: None,
                    review: None,
                    copy_commit_preparation_required: false,
                    resolved_inputs,
                    diagnostics,

                    ..Default::default()
                });
            }
        },
        Some(RetroArchConfigurationSource::RecoveryOriginal {
            recipe_id,
            operation_id,
        }) => {
            let bytes = Vec::new();
            let sha256 = sha256_hex(&bytes);
            Some(FrozenRetroArchConfiguration {
                source_identity: json!({
                    "kind": "recovery_original",
                    "recipeId": recipe_id,
                    "operationId": operation_id,
                    "sha256": sha256,
                    "byteLength": 0,
                }),
                bytes,
                sha256,
                operation: "replace".to_owned(),
            })
        }
        None => None,
    };

    let retroarch_config_write_target = match retroarch_config_write_target_identity(
        prepared,
        selected_configuration.as_ref(),
        frozen_configuration.as_ref(),
    ) {
        Ok(target) => target,
        Err(code) => {
            let mut diagnostics = prepared.diagnostics.clone();
            diagnostics.push(configuration_diagnostic(
                code,
                "The selected configuration artifact does not resolve to the authorized RetroArch App Target.",
            ));
            return Ok(PlanConfigurationResult {
                plan: None,
                plan_digest: None,
                review: None,
                copy_commit_preparation_required: false,
                resolved_inputs,
                diagnostics,

                ..Default::default()
            });
        }
    };
    let retroarch_config_write_selected = retroarch_config_write_target.is_some();
    if retroarch_config_write_selected
        && !config_write_route_available(prepared.runtime_capability_availability.as_ref())
    {
        let mut diagnostics = prepared.diagnostics.clone();
        diagnostics.push(configuration_diagnostic(
            "configuration_write_route_unavailable",
            "The selected RetroArch configuration target requires a qualified root-shell route and app-data write capability.",
        ));
        return Ok(PlanConfigurationResult {
            plan: None,
            plan_digest: None,
            review: None,
            copy_commit_preparation_required: false,
            resolved_inputs,
            diagnostics,

            ..Default::default()
        });
    }

    let plan_id = format!("plan.{}.001", prepared.effective_device_plan);
    let Some(mut input) = prepared.planner_input(plan_id) else {
        return Ok(PlanConfigurationResult {
            plan: None,
            plan_digest: None,
            review: None,
            copy_commit_preparation_required: false,
            resolved_inputs,
            diagnostics: prepared.diagnostics.clone(),

            ..Default::default()
        });
    };
    if let Some(target_identity) = retroarch_config_write_target.as_ref() {
        let Some(package_id) = target_identity
            .get("packageId")
            .and_then(Value::as_str)
            .filter(|package_id| !package_id.trim().is_empty())
        else {
            let mut diagnostics = prepared.diagnostics.clone();
            diagnostics.push(configuration_diagnostic(
                "retroarch_config_create_target_invalid",
                "The selected configuration target has no resolved package identity.",
            ));
            return Ok(PlanConfigurationResult {
                plan: None,
                plan_digest: None,
                review: None,
                copy_commit_preparation_required: false,
                resolved_inputs,
                diagnostics,

                ..Default::default()
            });
        };
        let Some(target_path) = target_identity
            .pointer("/target/path")
            .and_then(Value::as_str)
            .filter(|target_path| !target_path.trim().is_empty())
        else {
            let mut diagnostics = prepared.diagnostics.clone();
            diagnostics.push(configuration_diagnostic(
                "retroarch_config_create_target_invalid",
                "The selected configuration target has no resolved path.",
            ));
            return Ok(PlanConfigurationResult {
                plan: None,
                plan_digest: None,
                review: None,
                copy_commit_preparation_required: false,
                resolved_inputs,
                diagnostics,

                ..Default::default()
            });
        };
        input.config_write_destination = Some(format!(
            "/storage/emulated/0/Android/data/{package_id}/{target_path}"
        ));
    }
    let mut generated_input_file = None;
    let planner_recipe = match selected_configuration.as_ref() {
        Some(RetroArchConfigurationSource::Generated { recipe_id, .. })
        | Some(RetroArchConfigurationSource::RecoveryOriginal { recipe_id, .. }) => Some(recipe_id),
        _ => None,
    };
    if let (Some(recipe_id), Some(frozen)) = (planner_recipe, frozen_configuration.as_ref()) {
        let recovery_original = matches!(
            selected_configuration.as_ref(),
            Some(RetroArchConfigurationSource::RecoveryOriginal { .. })
        );
        if recovery_original {
            input.explicit_input_bindings.insert(
                format!("{recipe_id}/retroarch_cfg_source"),
                json!("managed"),
            );
        }
        let planner_bytes: &[u8] = if recovery_original {
            &[]
        } else {
            frozen.bytes.as_slice()
        };
        let temporary = create_configuration_planner_input_file(planner_bytes).map_err(|code| {
            ConfigurationContextError::Catalog(PlannerLoadError::new(
                code,
                "RetroArch configuration artifact could not be staged for planning.".to_string(),
            ))
        })?;
        input.explicit_input_bindings.insert(
            format!("{recipe_id}/retroarch_cfg"),
            json!(temporary.path().to_string_lossy()),
        );
        generated_input_file = Some(temporary);
    }

    let result = plan_prepared_configuration(prepared, input);
    let required_operation_step_ids = result.required_operation_step_ids;
    let mut diagnostics = prepared.diagnostics.clone();
    diagnostics.extend(
        result
            .warnings
            .into_iter()
            .map(|message| planner_result_diagnostic("warning", message))
            .collect::<Vec<_>>(),
    );
    diagnostics.extend(
        result
            .errors
            .into_iter()
            .map(|message| planner_result_diagnostic("error", message)),
    );
    let mut execution_plan = result.execution_plan;
    if let (Some(selected), Some(frozen)) = (&selected_configuration, &frozen_configuration) {
        let Some(target_identity) = retroarch_config_write_target else {
            diagnostics.push(configuration_diagnostic(
                "retroarch_config_create_target_invalid",
                "The selected configuration is missing its validated RetroArch App Target.",
            ));
            return Ok(PlanConfigurationResult {
                plan: None,
                plan_digest: None,
                review: None,
                copy_commit_preparation_required: false,
                resolved_inputs,
                diagnostics,

                ..Default::default()
            });
        };
        let Some(plan) = execution_plan.as_mut() else {
            return Ok(PlanConfigurationResult {
                plan: None,
                plan_digest: None,
                review: None,
                copy_commit_preparation_required: false,
                resolved_inputs,
                diagnostics,

                ..Default::default()
            });
        };
        if let Err(code) = bind_frozen_configuration_to_plan(
            plan,
            selected.recipe_id(),
            frozen_configuration_value(
                frozen,
                target_identity,
                configuration_backup_enabled,
                backup_waiver_digest,
            ),
        ) {
            diagnostics.push(configuration_diagnostic(
                code,
                "The selected RetroArch configuration action is not present in the plan.",
            ));
            return Ok(PlanConfigurationResult {
                plan: None,
                plan_digest: None,
                review: None,
                copy_commit_preparation_required: false,
                resolved_inputs,
                diagnostics,

                ..Default::default()
            });
        }
    }
    drop(generated_input_file);

    let copy_commit_preparation_required = execution_plan
        .as_ref()
        .is_some_and(crate::executor::plan_requires_copy_commit_preparation);
    let plan_digest = if copy_commit_preparation_required {
        None
    } else {
        execution_plan
            .as_ref()
            .map(crate::plan_digest::execution_plan_digest)
            .transpose()
            .map_err(|error| {
                ConfigurationContextError::Catalog(PlannerLoadError::new(
                    "plan_digest_failed",
                    error.to_string(),
                ))
            })?
    };
    let review = if copy_commit_preparation_required {
        None
    } else {
        execution_plan
            .as_ref()
            .map(|plan| project_review(plan, &diagnostics))
    };
    let restricted_qualification_required_step_ids =
        if restrict_privileged_execution && execution_plan.is_some() {
            required_operation_step_ids
        } else {
            Vec::new()
        };
    Ok(PlanConfigurationResult {
        plan: execution_plan,
        plan_digest,
        review,
        copy_commit_preparation_required,
        resolved_inputs,
        diagnostics,
        restricted_qualification_required_step_ids,
    })
}

const RETROARCH_CONFIG_WRITE_RECIPES: [&str; 2] =
    ["app.retroarch.configure", "app.retroarch.provision"];

fn config_write_route_available(availability: Option<&RuntimeCapabilityAvailability>) -> bool {
    availability.is_some_and(|availability| {
        availability.root_shell
            && availability.app_data_write
            && availability.root_shell_route.is_some()
    })
}

fn retroarch_config_write_target_identity(
    prepared: &PreparedConfiguration,
    selected: Option<&RetroArchConfigurationSource>,
    frozen: Option<&FrozenRetroArchConfiguration>,
) -> Result<Option<Value>, &'static str> {
    let Some(selected) = selected else {
        return if frozen.is_none() {
            Ok(None)
        } else {
            Err("retroarch_config_create_artifact_invalid")
        };
    };
    let recipe_id = selected.recipe_id();
    if !RETROARCH_CONFIG_WRITE_RECIPES.contains(&recipe_id) {
        return Ok(None);
    }
    let expected_source_kind = match selected {
        RetroArchConfigurationSource::Generated { .. } => "generated",
        RetroArchConfigurationSource::Uploaded { .. } => "uploaded",
        RetroArchConfigurationSource::RecoveryOriginal { .. } => "recovery_original",
    };
    let frozen = frozen.ok_or("retroarch_config_create_artifact_invalid")?;
    if frozen
        .source_identity
        .get("recipeId")
        .and_then(Value::as_str)
        != Some(recipe_id)
        || frozen.source_identity.get("kind").and_then(Value::as_str) != Some(expected_source_kind)
    {
        return Err("retroarch_config_create_artifact_invalid");
    }
    if let RetroArchConfigurationSource::RecoveryOriginal { operation_id, .. } = selected {
        if frozen.operation != "replace"
            || operation_id.trim().is_empty()
            || frozen
                .source_identity
                .get("operationId")
                .and_then(Value::as_str)
                != Some(operation_id)
        {
            return Err("retroarch_config_create_artifact_invalid");
        }
    }

    let target_identity = retroarch_target_identity(&retroarch_app_definition(prepared)?)?;
    let target = target_identity.get("target");
    let package_id = target_identity
        .get("packageId")
        .and_then(Value::as_str)
        .filter(|package_id| !package_id.trim().is_empty());
    if target_identity.get("appId").and_then(Value::as_str) != Some("retroarch")
        || target_identity.get("targetId").and_then(Value::as_str) != Some("config")
        || package_id.is_none()
        || target
            .and_then(|target| target.get("kind"))
            .and_then(Value::as_str)
            != Some("file")
        || target
            .and_then(|target| target.get("location"))
            .and_then(Value::as_str)
            != Some("external_app_data")
        || target
            .and_then(|target| target.get("path"))
            .and_then(Value::as_str)
            != Some("files/retroarch.cfg")
    {
        return Err("retroarch_config_create_target_invalid");
    }
    Ok(Some(target_identity))
}

pub(crate) fn plan_prepared_input(
    catalog: &CatalogSnapshot,
    input: crate::planner::PlannerInput,
) -> crate::planner::PlanningResult {
    let app_definitions = crate::catalog::load_app_definition_catalog(catalog.root())
        .entries
        .into_iter()
        .map(|(_, app)| app)
        .collect::<Vec<_>>();
    crate::planner::plan_execution_with_app_definitions(input, &app_definitions)
}

fn plan_prepared_configuration(
    prepared: &PreparedConfiguration,
    input: crate::planner::PlannerInput,
) -> crate::planner::PlanningResult {
    match prepared.admitted_app_definitions.as_deref() {
        Some(app_definitions) => {
            crate::planner::plan_execution_with_app_definitions(input, app_definitions)
        }
        None => plan_prepared_input(&prepared.catalog, input),
    }
}

#[derive(Debug)]
struct RecipeAvailability {
    available: bool,
    unavailable_capabilities: Vec<String>,
}

/// Classify one Recipe by probing the planner with the same selected device,
/// bindings, App Definitions, and dependency rules used by configuration
/// planning. Counterfactual capability sets are used only to identify which
/// missing capabilities can make a valid retained graph runnable.
fn recipe_availability(
    prepared: &PreparedConfiguration,
    recipe: &Recipe,
    app_definitions: &[crate::authored_models::AppDefinitionV1],
) -> (RecipeAvailability, Vec<RuntimeConfigurationDiagnostic>) {
    let severity = if prepared.expanded_recipe_refs.contains(&recipe.id) {
        "error"
    } else {
        "warning"
    };
    let mut candidate = prepared.clone();
    candidate.selected_recipe_refs = vec![recipe.id.clone()];
    let plan_id = format!("plan.{}.001", candidate.effective_device_plan);
    let Some(input) = candidate.planner_input(plan_id) else {
        return (
            RecipeAvailability {
                available: false,
                unavailable_capabilities: Vec::new(),
            },
            Vec::new(),
        );
    };

    let actual =
        crate::planner::plan_execution_for_recipe_availability(input.clone(), app_definitions);
    let mut diagnostics = recipe_planner_diagnostics(&actual, &recipe.id, severity, false);
    if planning_result_has_steps(&actual) {
        return (
            RecipeAvailability {
                available: true,
                unavailable_capabilities: Vec::new(),
            },
            diagnostics,
        );
    }
    if !planning_result_is_empty_only(&actual) && !planning_result_is_capability_blocked(&actual) {
        if diagnostics.is_empty() {
            diagnostics.push(recipe_availability_diagnostic(
                &recipe.id,
                severity,
                "recipe_availability_unresolved",
                "The planner could not determine whether this Recipe has a runnable graph.",
            ));
        }
        return (
            RecipeAvailability {
                available: false,
                unavailable_capabilities: Vec::new(),
            },
            diagnostics,
        );
    }

    // An upper-bound planner run distinguishes a genuinely empty or
    // optional-input-only graph from executable work pruned by capabilities.
    let mut upper_bound_input = input.clone();
    upper_bound_input.runtime_capabilities = all_runtime_capabilities();
    let upper_bound = crate::planner::plan_execution_for_recipe_availability_upper_bound(
        upper_bound_input,
        app_definitions,
    );
    if !planning_result_has_steps(&upper_bound) {
        if planning_result_is_empty_only(&upper_bound) {
            diagnostics.extend(recipe_planner_diagnostics(
                &upper_bound,
                &recipe.id,
                severity,
                false,
            ));
            return (
                RecipeAvailability {
                    available: true,
                    unavailable_capabilities: Vec::new(),
                },
                diagnostics,
            );
        }
        diagnostics.extend(recipe_planner_diagnostics(
            &upper_bound,
            &recipe.id,
            severity,
            false,
        ));
        if diagnostics.is_empty() {
            diagnostics.push(recipe_availability_diagnostic(
                &recipe.id,
                severity,
                "recipe_availability_unresolved",
                "The planner could not validate this Recipe graph even with all device capabilities enabled.",
            ));
        }
        return (
            RecipeAvailability {
                available: false,
                unavailable_capabilities: Vec::new(),
            },
            diagnostics,
        );
    }

    let candidate_capabilities = upper_bound
        .execution_plan
        .iter()
        .flat_map(|plan| plan.steps.iter())
        .flat_map(|step| step.constraints.capabilities.iter())
        .filter(|capability| {
            !crate::planner::runtime_capability_available(&input.runtime_capabilities, capability)
        })
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let mut missing_candidates = Vec::new();
    let mut unsupported_capabilities = Vec::new();
    for capability in candidate_capabilities {
        let mut probe_capabilities = input.runtime_capabilities.clone();
        if crate::planner::set_runtime_capability(&mut probe_capabilities, &capability, true) {
            missing_candidates.push(capability);
        } else {
            unsupported_capabilities.push(capability);
        }
    }
    if missing_candidates.is_empty() {
        diagnostics.extend(recipe_planner_diagnostics(
            &upper_bound,
            &recipe.id,
            severity,
            false,
        ));
        if unsupported_capabilities.is_empty() {
            diagnostics.push(recipe_availability_diagnostic(
                &recipe.id,
                severity,
                "recipe_availability_unresolved",
                "The planner pruned all work without identifying a missing runtime capability.",
            ));
        } else {
            diagnostics.retain(|diagnostic| diagnostic.code != "unsupported_runtime_capability");
            diagnostics.push(unsupported_capability_diagnostic(
                &recipe.id,
                severity,
                &unsupported_capabilities,
            ));
        }
        return (
            RecipeAvailability {
                available: false,
                unavailable_capabilities: Vec::new(),
            },
            diagnostics,
        );
    }

    let mut minimal_solutions = Vec::<Vec<String>>::new();
    for subset in capability_subsets(&missing_candidates) {
        if minimal_solutions.iter().any(|solution| {
            solution
                .iter()
                .all(|capability| subset.contains(capability))
        }) {
            continue;
        }
        let mut probe_input = input.clone();
        let mut unknown_capability = None;
        for capability in &subset {
            if !crate::planner::set_runtime_capability(
                &mut probe_input.runtime_capabilities,
                capability,
                true,
            ) {
                unknown_capability = Some(capability.clone());
                break;
            }
        }
        if let Some(capability) = unknown_capability {
            diagnostics.push(recipe_availability_diagnostic(
                &recipe.id,
                severity,
                "recipe_availability_unknown_capability",
                &format!("The planner selected an unsupported runtime capability: {capability}."),
            ));
            return (
                RecipeAvailability {
                    available: false,
                    unavailable_capabilities: Vec::new(),
                },
                diagnostics,
            );
        }

        let probe =
            crate::planner::plan_execution_for_recipe_availability(probe_input, app_definitions);
        if planning_result_has_steps(&probe) {
            minimal_solutions.push(subset);
        } else if !planning_result_is_empty_only(&probe)
            && !planning_result_is_capability_blocked(&probe)
        {
            diagnostics.extend(recipe_planner_diagnostics(
                &probe, &recipe.id, severity, false,
            ));
            if diagnostics.is_empty() {
                diagnostics.push(recipe_availability_diagnostic(
                    &recipe.id,
                    severity,
                    "recipe_availability_unresolved",
                    "The planner could not validate a capability candidate graph.",
                ));
            }
            return (
                RecipeAvailability {
                    available: false,
                    unavailable_capabilities: Vec::new(),
                },
                diagnostics,
            );
        }
    }

    let blockers = minimal_solutions
        .into_iter()
        .flatten()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    if blockers.is_empty() {
        if unsupported_capabilities.is_empty() {
            diagnostics.push(recipe_availability_diagnostic(
                &recipe.id,
                severity,
                "recipe_availability_unresolved",
                "The planner found executable work but no missing capability set that restores a runnable graph.",
            ));
        } else {
            diagnostics.retain(|diagnostic| diagnostic.code != "unsupported_runtime_capability");
            diagnostics.push(unsupported_capability_diagnostic(
                &recipe.id,
                severity,
                &unsupported_capabilities,
            ));
        }
    }
    (
        RecipeAvailability {
            available: false,
            unavailable_capabilities: blockers,
        },
        diagnostics,
    )
}

fn planning_result_has_steps(result: &crate::planner::PlanningResult) -> bool {
    result
        .execution_plan
        .as_ref()
        .is_some_and(|plan| !plan.steps.is_empty())
}

fn planning_result_is_empty_only(result: &crate::planner::PlanningResult) -> bool {
    result.execution_plan.is_none()
        && !result.errors.is_empty()
        && result
            .errors
            .iter()
            .all(|error| error.code == "empty_execution_plan")
}

fn planning_result_is_capability_blocked(result: &crate::planner::PlanningResult) -> bool {
    let has_capability_blocker = result.errors.iter().any(|error| {
        matches!(
            error.code.as_str(),
            "required_step_capability_unavailable" | "required_step_dependency_unavailable"
        )
    });
    result.execution_plan.is_none()
        && has_capability_blocker
        && result.errors.iter().all(|error| {
            matches!(
                error.code.as_str(),
                "empty_execution_plan"
                    | "required_step_capability_unavailable"
                    | "required_step_dependency_unavailable"
            )
        })
}

fn recipe_planner_diagnostics(
    result: &crate::planner::PlanningResult,
    recipe_id: &str,
    error_severity: &'static str,
    include_empty_plan: bool,
) -> Vec<RuntimeConfigurationDiagnostic> {
    let mut diagnostics = result
        .warnings
        .iter()
        .cloned()
        .map(|message| {
            let mut diagnostic = planner_result_diagnostic("warning", message);
            diagnostic.key = Some(recipe_id.to_string());
            diagnostic
        })
        .collect::<Vec<_>>();
    diagnostics.extend(
        result
            .errors
            .iter()
            .filter(|error| include_empty_plan || error.code != "empty_execution_plan")
            .cloned()
            .map(|message| {
                let mut diagnostic = planner_result_diagnostic(error_severity, message);
                diagnostic.key = Some(recipe_id.to_string());
                diagnostic
            }),
    );
    diagnostics
}

fn recipe_availability_diagnostic(
    recipe_id: &str,
    severity: &'static str,
    code: &str,
    message: &str,
) -> RuntimeConfigurationDiagnostic {
    RuntimeConfigurationDiagnostic {
        severity,
        code: code.to_string(),
        message: message.to_string(),
        key: Some(recipe_id.to_string()),
        provenance: None,
        details: json!({}),
    }
}

fn unsupported_capability_diagnostic(
    recipe_id: &str,
    severity: &'static str,
    capabilities: &[String],
) -> RuntimeConfigurationDiagnostic {
    recipe_availability_diagnostic(
        recipe_id,
        severity,
        "recipe_availability_unknown_capability",
        &format!(
            "The Recipe requires unsupported runtime capability name(s): {}. Update the Recipe to use capabilities supported by the planner.",
            capabilities.join(", ")
        ),
    )
}

fn capability_subsets(candidates: &[String]) -> Vec<Vec<String>> {
    fn append_combinations(
        candidates: &[String],
        start: usize,
        remaining: usize,
        current: &mut Vec<String>,
        combinations: &mut Vec<Vec<String>>,
    ) {
        if remaining == 0 {
            combinations.push(current.clone());
            return;
        }
        let last_start = candidates.len() - remaining;
        for index in start..=last_start {
            current.push(candidates[index].clone());
            append_combinations(candidates, index + 1, remaining - 1, current, combinations);
            current.pop();
        }
    }

    let mut combinations = Vec::new();
    for size in 1..=candidates.len() {
        append_combinations(candidates, 0, size, &mut Vec::new(), &mut combinations);
    }
    combinations
}

fn all_runtime_capabilities() -> crate::planner::RuntimeCapabilities {
    crate::planner::RuntimeCapabilities {
        adb_available: true,
        apk_install: true,
        shared_storage_write: true,
        app_launch: true,
        shell_command: true,
        package_remove_for_user: true,
        root_shell: true,
        app_data_write: true,
        root_shell_route: None,
    }
}

/// Warn when two active, user-supplied file inputs resolve to one filesystem
/// object. Canonical identity is used only for comparison and is never copied
/// into the diagnostic, serialized response, or logs.
pub(crate) fn input_reuse_diagnostics(
    recipes: &HashMap<String, Recipe>,
    resolved_inputs: &[crate::planner::ResolvedInputBinding],
) -> Vec<RuntimeConfigurationDiagnostic> {
    let mut identities = HashMap::<PathBuf, (String, String)>::new();
    let mut diagnostics = Vec::new();
    for input in resolved_inputs {
        if input.type_name != "file"
            || !matches!(
                input.source,
                Some(BindingSource::Explicit | BindingSource::UserConfiguration)
            )
        {
            continue;
        }
        let Some(recipe) = recipes.get(&input.recipe_id) else {
            continue;
        };
        let Some(declaration) = recipe.inputs.get(&input.input_id) else {
            continue;
        };
        let values = input
            .value
            .as_ref()
            .and_then(|value| declaration.binding_items(value))
            .unwrap_or_default();
        for value in values {
            let Some(path) = value.as_str() else {
                continue;
            };
            let Ok(identity) = std::fs::canonicalize(Path::new(path)) else {
                continue;
            };
            if let Some((related_key, related_label)) = identities.get(&identity) {
                if related_key != &input.key {
                    diagnostics.push(RuntimeConfigurationDiagnostic {
                        severity: "warning",
                        code: "binding_path_reused".to_string(),
                        message: format!(
                            "{} uses the same file as {}. Confirm that this reuse is intentional.",
                            declaration.label, related_label
                        ),
                        key: Some(input.key.clone()),
                        provenance: input.source,
                        details: json!({ "related_key": related_key }),
                    });
                }
            } else {
                identities.insert(identity, (input.key.clone(), declaration.label.clone()));
            }
        }
    }
    diagnostics
}

#[cfg(test)]
pub(crate) fn describe_configuration(
    request: ConfigurationContextRequest,
) -> Result<ConfigurationDescription, ConfigurationContextError> {
    describe_configuration_with_restriction(request, false)
}

pub(crate) fn describe_configuration_with_restriction(
    request: ConfigurationContextRequest,
    restrict_privileged_execution: bool,
) -> Result<ConfigurationDescription, ConfigurationContextError> {
    let prepared = prepare_configuration_with_restriction(request, restrict_privileged_execution)?;
    Ok(project_configuration_description(prepared))
}

#[cfg(test)]
pub(crate) fn describe_confirmed_saved_configuration(
    request: ConfigurationContextRequest,
    saved: UserConfiguration,
    confirmation: &CurrentProfileConfirmation,
    admitted: &ConfirmedSavedCatalog,
) -> Result<ConfigurationDescription, &'static str> {
    let prepared =
        prepare_confirmed_saved_configuration_from_catalog(request, saved, confirmation, admitted)?;
    describe_prepared_confirmed_configuration(prepared)
}

#[cfg(test)]
fn describe_prepared_confirmed_configuration(
    prepared: PreparedConfiguration,
) -> Result<ConfigurationDescription, &'static str> {
    let external_template_captures = prepared.external_template_captures.clone();
    let description = project_configuration_description(prepared);
    revalidate_confirmed_external_templates(&external_template_captures)?;
    Ok(description)
}

pub(crate) fn revalidate_confirmed_external_templates(
    retained_captures: &[ConfirmedExternalTemplateCapture],
) -> Result<(), &'static str> {
    for retained in retained_captures {
        let current =
            crate::app_definition_persistence::capture_opened_app_definition_file_bounded(
                &retained.original_path,
                crate::authored_models::MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT,
            )
            .map_err(|_| "saved_configuration_repair_required")?;
        if current.path() != retained.opened.path()
            || current.identity() != retained.opened.identity()
            || current.raw_bytes() != retained.opened.raw_bytes()
        {
            return Err("saved_configuration_repair_required");
        }
    }
    Ok(())
}

pub(crate) fn project_configuration_description(
    prepared: PreparedConfiguration,
) -> ConfigurationDescription {
    let recipes = prepared
        .recipes
        .iter()
        .map(|recipe| (recipe.id.as_str(), recipe))
        .collect::<HashMap<_, _>>();
    let app_definitions = app_definitions_for_prepared(&prepared);
    let mut target_diagnostics = Vec::new();
    let recipe_options = prepared
        .recipes
        .iter()
        .map(|recipe| {
            let (availability, diagnostics) =
                recipe_availability(&prepared, recipe, &app_definitions);
            target_diagnostics.extend(diagnostics);
            let mut content_requirements = std::collections::BTreeSet::new();
            if !recipe.artifacts.is_empty() {
                content_requirements.insert("network_download");
            }
            for input in recipe.inputs.values() {
                match input.role.as_str() {
                    "apk" => {
                        content_requirements.insert("apk_file");
                    }
                    "bios" => {
                        content_requirements.insert("bios_files");
                    }
                    "rom" | "rom_library" | "content" => {
                        content_requirements.insert("rom_content");
                    }
                    _ => {}
                }
            }
            let explicitly_selected = prepared.selected_recipe_refs.contains(&recipe.id);
            let recommended = prepared
                .device_plan_parts
                .as_ref()
                .is_some_and(|parts| parts.selected_recipe_refs.contains(&recipe.id));
            let dependency_required =
                prepared.expanded_recipe_refs.contains(&recipe.id) && !explicitly_selected;
            let option = json!({
                "id": recipe.id,
                "name": recipe.name,
                "description": recipe.description,
                "selected": explicitly_selected,
                "recommended": recommended,
                "dependencyRequired": dependency_required,
                "available": availability.available,
                "recipeDependencies": recipe.recipe_dependencies,
                "contentRequirements": content_requirements,
                "unavailableCapabilities": availability.unavailable_capabilities,
            });
            option
        })
        .collect();
    let inputs = prepared
        .binding_resolution
        .resolved_inputs
        .iter()
        .filter_map(|resolved| {
            let declaration = recipes
                .get(resolved.recipe_id.as_str())?
                .inputs
                .get(&resolved.input_id)?;
            let mut dto = dto::input_to_dto(&resolved.recipe_id, &resolved.input_id, declaration);
            let object = dto.as_object_mut()?;
            object.insert(
                "value".to_string(),
                resolved.value.clone().unwrap_or(Value::Null),
            );
            object.insert(
                "valueSource".to_string(),
                resolved.source.map_or(Value::Null, |source| {
                    serde_json::to_value(source).expect("binding source should serialize")
                }),
            );
            if resolved.input_id == "retroarch_cfg_source"
                && RETROARCH_CONFIGURATION_RECIPE_IDS.contains(&resolved.recipe_id.as_str())
            {
                object.insert(
                    "effectiveConfigurationSource".to_string(),
                    json!(effective_retroarch_configuration_source(
                        &prepared.binding_resolution.resolved_inputs,
                        &resolved.recipe_id,
                    )),
                );
            }
            object.insert(
                "diagnostics".to_string(),
                json!(prepared
                    .diagnostics
                    .iter()
                    .filter(|diagnostic| diagnostic.key.as_deref() == Some(&resolved.key))
                    .collect::<Vec<_>>()),
            );
            Some(dto)
        })
        .collect();

    let mut diagnostics = prepared.diagnostics;
    diagnostics.extend(target_diagnostics);
    ConfigurationDescription {
        catalog: prepared.catalog.identity().cloned(),
        target_device: prepared.target_device.map(ConfigurationTargetDevice::from),
        device_plan: prepared.effective_device_plan,
        selected_recipes: prepared.selected_recipe_refs,
        expanded_recipes: prepared.expanded_recipe_refs,
        recipe_options,
        inputs,
        diagnostics,
        managed_property_recommendations: prepared.managed_property_recommendations,
    }
}

fn apply_runtime_capability_availability(
    mut capabilities: crate::planner::RuntimeCapabilities,
    availability: Option<&RuntimeCapabilityAvailability>,
    restrict_privileged_execution: bool,
) -> crate::planner::RuntimeCapabilities {
    if let Some(availability) = availability {
        let route_is_verified = availability.root_shell_route.is_some();
        capabilities.root_shell &= availability.root_shell && route_is_verified;
        capabilities.app_data_write &= availability.app_data_write && route_is_verified;
        capabilities.root_shell_route = (availability.root_shell && route_is_verified)
            .then_some(availability.root_shell_route)
            .flatten();
    }
    if restrict_privileged_execution {
        capabilities.root_shell = false;
        capabilities.app_data_write = false;
        capabilities.root_shell_route = None;
    }
    capabilities
}

fn binding_diagnostic(diagnostic: &BindingDiagnostic) -> RuntimeConfigurationDiagnostic {
    RuntimeConfigurationDiagnostic {
        severity: "error",
        code: diagnostic.code.clone(),
        message: diagnostic.message.clone(),
        key: Some(diagnostic.key.clone()),
        provenance: diagnostic.provenance,
        details: diagnostic.details.clone(),
    }
}

fn planner_message_diagnostic(message: PlannerMessage) -> RuntimeConfigurationDiagnostic {
    planner_result_diagnostic("error", message)
}

fn planner_result_diagnostic(
    severity: &'static str,
    message: PlannerMessage,
) -> RuntimeConfigurationDiagnostic {
    RuntimeConfigurationDiagnostic {
        severity,
        code: message.code,
        message: message.message,
        key: None,
        provenance: None,
        details: message.details,
    }
}

fn planner_load_diagnostic(
    error: &PlannerLoadError,
    device_plan: &str,
) -> RuntimeConfigurationDiagnostic {
    RuntimeConfigurationDiagnostic {
        severity: "error",
        code: error.code().to_string(),
        message: error.to_string(),
        key: None,
        provenance: Some(BindingSource::DevicePlan),
        details: json!({ "devicePlan": device_plan }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmed_external_template_capture_retains_bounded_file_identity_and_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("synthetic-template.cfg");
        let contents = b"mode={{emuchef:mode}}\n";
        fs::write(&path, contents).unwrap();

        let capture = ConfirmedExternalTemplateCapture::capture(
            "shared.recipe",
            "template_file",
            path.clone(),
        )
        .unwrap();

        assert_eq!(capture.recipe_id, "shared.recipe");
        assert_eq!(capture.input_id, "template_file");
        assert_eq!(capture.original_path, path);
        assert_eq!(capture.opened.raw_bytes(), contents);
        assert_eq!(
            capture.opened.path().canonicalize().unwrap(),
            capture.opened.path()
        );
    }

    #[test]
    fn confirmed_external_template_revalidation_rejects_changed_original_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("synthetic-template.cfg");
        fs::write(&path, b"mode={{emuchef:mode}}\n").unwrap();
        let capture = ConfirmedExternalTemplateCapture::capture(
            "shared.recipe",
            "template_file",
            path.clone(),
        )
        .unwrap();

        fs::write(&path, b"mode={{emuchef:other}}\n").unwrap();

        assert_eq!(
            revalidate_confirmed_external_templates(&[capture]),
            Err("saved_configuration_repair_required")
        );
    }

    use crate::user_configuration::parse_user_configuration;
    use std::fs;
    use tempfile::TempDir;

    fn saved_intent_fixture() -> (TempDir, CatalogSnapshot, UserConfiguration) {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("authored");
        for directory in ["apps", "recipes", "device_profiles", "device_plans"] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        fs::write(
            root.join("recipes/shared.yaml"),
            "schema_version: 1\nkind: recipe\nid: shared.recipe\nname: Shared recipe\nrecipe_dependencies: []\nprovides:\n features: []\ninputs:\n value:\n  type: string\n  role: mode\n  label: Shared value\n  required: false\n  default: default-value\n absent:\n  type: string\n  role: mode\n  label: Absent value\n  required: false\n  default: absent-default\nartifacts: {}\nartifact_groups: {}\nsteps: []\n",
        )
        .unwrap();
        for (profile, model) in [
            ("profile.alpha", "AlphaDevice"),
            ("profile.beta", "BetaDevice"),
        ] {
            fs::write(
                root.join(format!("device_profiles/{profile}.yaml")),
                format!(
                    "schema_version: 1\nkind: device_profile\nid: {profile}\nname: {profile}\nmatch:\n model_patterns: ['^{model}$']\ncapability_defaults:\n adb_available: true\n apk_install: true\n shared_storage_write: true\n app_launch: true\n shell_command: true\n package_remove_for_user: false\n root_shell: false\n app_data_write: false\ndevice_tags: []\n"
                ),
            )
            .unwrap();
        }
        for (plan, name, profile) in [
            ("plan.alpha", "Alpha", "profile.alpha"),
            ("plan.beta", "Beta", "profile.beta"),
        ] {
            fs::write(
                root.join(format!("device_plans/{plan}.yaml")),
                format!(
                    "schema_version: 1\nkind: device_plan\nid: {plan}\nname: {name}\ndevice_profile_ref: {profile}\nrecipes:\n - recipe_ref: shared.recipe\n   selected_by_default: true\ndefaults: {{}}\noverrides: {{}}\n"
                ),
            )
            .unwrap();
        }
        let mut saved = parse_user_configuration(
            "schema_version: 3\nkind: user_configuration\nid: saved.alpha\nname: Saved Alpha\ndevice_plan: plan.alpha\nselected_recipes: [shared.recipe]\nbindings:\n shared.recipe/value:\n  value: saved-non-default\ncompatibility:\n device_plan:\n  id: plan.alpha\n  label: Alpha\n  fingerprint: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n recipes: []\n",
        )
        .unwrap();
        // This fixture exercises an in-memory V3 document with no baseline.
        saved.compatibility = None;
        let catalog = CatalogSnapshot::legacy_local(&root).unwrap();
        (temp, catalog, saved)
    }

    fn saved_v3_intent_fixture() -> (TempDir, CatalogSnapshot, UserConfiguration) {
        let (temp, catalog, mut saved) = saved_intent_fixture();
        user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &temp.path().join("saved.yaml"),
            catalog.root(),
        )
        .unwrap();
        (temp, catalog, saved)
    }

    fn add_invalid_selected_app_authority(root: &Path, error_code: &str, through_dependency: bool) {
        let source_input = if error_code != "app_context_required" {
            " source:\n  type: file\n  role: generic\n  label: Source file\n  required: false\n"
        } else {
            ""
        };
        let step = if error_code == "app_context_required" {
            "\n - id: launch\n   type: launch_app\n   name: Launch app\n   user_toggleable: false\n   params: {}\n"
        } else if error_code == "app_condition_context_required" {
            "\n - id: copy_config\n   type: copy_files\n   name: Copy config\n   user_toggleable: false\n   verify: [{type: package_installed, params: {}}]\n   params:\n    source: {ref: inputs.source}\n    dest: /sdcard/test.cfg\n    copy_policy: merge\n"
        } else if error_code == "app_lifecycle_identity_override_forbidden" {
            "\n - id: stop\n   type: force_stop_app\n   name: Stop app\n   user_toggleable: false\n   app_ref: test.app\n   params: {package: com.other.app}\n"
        } else if error_code == "app_condition_package_parameter_forbidden" {
            "\n - id: stop\n   type: force_stop_app\n   name: Stop app\n   user_toggleable: false\n   app_ref: test.app\n   params: {}\n   verify: [{type: package_installed, params: {package: com.other.app}}]\n"
        } else {
            "\n - id: copy_config\n   type: copy_files\n   name: Copy config\n   user_toggleable: false\n   app_ref: test.app\n   params:\n    source: {ref: inputs.source}\n    dest: {app_target: config}\n    copy_policy: sync\n"
        };
        if matches!(
            error_code,
            "app_target_sync_requires_directory"
                | "app_lifecycle_identity_override_forbidden"
                | "app_condition_package_parameter_forbidden"
        ) {
            fs::create_dir_all(root.join("apps")).unwrap();
            fs::write(
                root.join("apps/test.app.yaml"),
                "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\ncategory: emulator\npackage_id: com.example.test\ntargets:\n config:\n  kind: file\n  location: external_app_data\n  path: files/test.cfg\n",
            )
            .unwrap();
        }

        let recipe_path = root.join("recipes/shared.yaml");
        let mut main = fs::read_to_string(&recipe_path).unwrap();
        if through_dependency {
            main = main.replace(
                "recipe_dependencies: []",
                "recipe_dependencies: [authority.dependency]",
            );
        } else {
            if !source_input.is_empty() {
                main = main.replace(
                    "inputs:\n value:",
                    &format!("inputs:\n{source_input} value:"),
                );
            }
            main = main.replace("steps: []", &format!("steps:{step}"));
        }
        fs::write(&recipe_path, main).unwrap();

        if through_dependency {
            let dependency_inputs = if source_input.is_empty() {
                " {}".to_string()
            } else {
                format!("\n{source_input}")
            };
            fs::write(
                root.join("recipes/authority.dependency.yaml"),
                format!(
                    "schema_version: 1\nkind: recipe\nid: authority.dependency\nname: Authority dependency\nrecipe_dependencies: []\nprovides: {{features: []}}\ninputs:{dependency_inputs}\nartifacts: {{}}\nsteps:{step}"
                ),
            )
            .unwrap();
        }
    }

    fn add_launch_app_recipe(root: &Path, package_id: &str) {
        fs::create_dir_all(root.join("apps")).unwrap();
        fs::write(
            root.join("apps/test.app.yaml"),
            format!(
                "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\npackage_id: {package_id}\nlauncher_activity: com.example.test.MainActivity\n"
            ),
        )
        .unwrap();
        let recipe_path = root.join("recipes/shared.yaml");
        let recipe = fs::read_to_string(&recipe_path).unwrap();
        fs::write(
            recipe_path,
            recipe.replace(
                "steps: []",
                "steps:\n - id: launch_test_app\n   type: launch_app\n   app_ref: test.app\n   name: Launch test app\n   user_toggleable: false\n   dependencies: []\n   constraints:\n    capabilities: [app_launch]\n    conflicts_with: []\n   skip_if: []\n   params: {}\n   verify: []",
            ),
        )
        .unwrap();
    }

    fn saved_v3_launch_app_fixture() -> (TempDir, CatalogSnapshot, UserConfiguration) {
        let (temp, catalog, mut saved) = saved_intent_fixture();
        add_launch_app_recipe(catalog.root(), "com.example.test");
        user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &temp.path().join("saved.yaml"),
            catalog.root(),
        )
        .unwrap();
        (temp, catalog, saved)
    }

    fn saved_v3_app_artifact_fixture() -> (TempDir, CatalogSnapshot, UserConfiguration) {
        let (temp, catalog, mut saved) = saved_intent_fixture();
        add_launch_app_recipe(catalog.root(), "com.example.test");
        fs::write(
            catalog.root().join("apps/test.app.yaml"),
            "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\npackage_id: com.example.test\nlauncher_activity: com.example.test.MainActivity\nartifacts:\n apk:\n  kind: apk\n  source:\n   strategy: user_provided\n",
        )
        .unwrap();
        let recipe_path = catalog.root().join("recipes/shared.yaml");
        let recipe = fs::read_to_string(&recipe_path).unwrap();
        fs::write(
            recipe_path,
            recipe.replace("inputs:\n value:", "inputs:\n apk_file: {type: file, role: source, label: APK, required: true}\n value:").replace(
                "artifacts: {}",
                "artifacts:\n installer:\n  type: app_artifact\n  app_ref: test.app\n  artifact: apk\n  input: {ref: inputs.apk_file}",
            ),
        )
        .unwrap();
        user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &temp.path().join("saved.yaml"),
            catalog.root(),
        )
        .unwrap();
        (temp, catalog, saved)
    }

    fn assert_saved_baseline_unchanged_with_apps(
        catalog: &CatalogSnapshot,
        saved: &UserConfiguration,
        app_definitions: &[crate::authored_models::AppDefinitionV1],
    ) {
        let recipes = crate::planner::load_top_level_recipes(catalog.root()).unwrap();
        let inventory = planner_device_plan::DevicePlanInventory::load(catalog.root()).unwrap();
        let parts = planner_device_plan::planner_input_parts_from_inventory(
            &inventory,
            &saved.device_plan,
            &recipes,
        )
        .unwrap();
        let current =
            user_configuration::compatibility_baseline_from_parts_with_root_and_app_definitions(
                saved,
                &recipes,
                &parts,
                app_definitions,
                catalog.root(),
            )
            .unwrap();
        assert_eq!(
            user_configuration::compatibility_baseline_state(saved, &current),
            user_configuration::CompatibilityBaselineState::Unchanged
        );
    }

    fn assert_saved_projection_rejects_ambiguous_apps(
        catalog: &CatalogSnapshot,
        saved: &UserConfiguration,
        app_definitions: &[crate::authored_models::AppDefinitionV1],
        expected_message: &str,
    ) {
        let recipes = crate::planner::load_top_level_recipes(catalog.root()).unwrap();
        let inventory = planner_device_plan::DevicePlanInventory::load(catalog.root()).unwrap();
        let parts = planner_device_plan::planner_input_parts_from_inventory(
            &inventory,
            &saved.device_plan,
            &recipes,
        )
        .unwrap();
        let error =
            user_configuration::compatibility_baseline_from_parts_with_root_and_app_definitions(
                saved,
                &recipes,
                &parts,
                app_definitions,
                catalog.root(),
            )
            .unwrap_err();
        assert_eq!(error.code, "user_configuration_structural_invalid");
        assert!(
            error.message.contains(expected_message),
            "{}",
            error.message
        );
    }

    fn saved_intent_request(catalog: CatalogSnapshot, plan: &str) -> ConfigurationContextRequest {
        ConfigurationContextRequest {
            catalog,
            configuration_root: None,
            user_configuration: None,
            device_plan: Some(plan.to_string()),
            selected_recipes: None,
            explicit_bindings: OrderedMap::new(),
            device_context: None,
            target_device: None,
            runtime_capability_availability: None,
        }
    }

    fn profile_confirmation(
        catalog: &CatalogSnapshot,
        profile_id: &str,
        plan_id: &str,
        model: &str,
    ) -> CurrentProfileConfirmation {
        CurrentProfileConfirmation {
            profile_id: profile_id.to_string(),
            device_plan_id: plan_id.to_string(),
            catalog: catalog.clone(),
            facts: crate::device_probe::DetectedDeviceFacts {
                model: Some(model.to_string()),
                ..Default::default()
            },
        }
    }

    fn capabilities() -> crate::planner::RuntimeCapabilities {
        crate::planner::RuntimeCapabilities {
            adb_available: true,
            apk_install: true,
            shared_storage_write: true,
            app_launch: true,
            shell_command: true,
            package_remove_for_user: true,
            root_shell: true,
            app_data_write: true,
            root_shell_route: None,
        }
    }

    #[test]
    fn saved_intent_preflight_admits_only_fresh_matching_plan_and_profile() {
        let (_temp, catalog, saved) = saved_v3_intent_fixture();
        let mut confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");
        confirmation.facts.android_api_level = Some(35);
        let prepared = prepare_confirmed_saved_configuration(
            saved_intent_request(catalog.clone(), "plan.alpha"),
            saved,
            Some(&confirmation),
        )
        .unwrap();

        assert_eq!(prepared.effective_device_plan, "plan.alpha");
        assert_eq!(
            prepared
                .user_configuration_bindings
                .get("shared.recipe/value"),
            Some(&json!("saved-non-default"))
        );
        assert!(!prepared
            .user_configuration_bindings
            .contains_key("shared.recipe/absent"));
        assert!(prepared
            .binding_resolution
            .resolved_inputs
            .iter()
            .any(|binding| binding.key == "shared.recipe/value"
                && binding.value == Some(json!("saved-non-default"))
                && binding.source == Some(BindingSource::UserConfiguration)));
    }

    fn reassign_alpha_plan(root: &Path) {
        let plan = root.join("device_plans/plan.alpha.yaml");
        let original = fs::read_to_string(&plan).unwrap();
        fs::write(&plan, original.replace("profile.alpha", "profile.beta")).unwrap();
    }

    fn assert_reassigned_plan_requires_repair(root: &Path, saved: UserConfiguration) {
        reassign_alpha_plan(root);
        let current = CatalogSnapshot::legacy_local(root).unwrap();
        let confirmation =
            profile_confirmation(&current, "profile.beta", "plan.alpha", "BetaDevice");

        assert_eq!(
            prepare_confirmed_saved_configuration(
                saved_intent_request(current, "plan.alpha"),
                saved,
                Some(&confirmation),
            )
            .err(),
            Some("saved_configuration_repair_required")
        );
    }

    #[test]
    fn saved_intent_preflight_keeps_the_validated_plan_if_the_file_changes() {
        let (_temp, catalog, saved) = saved_v3_intent_fixture();
        let request = saved_intent_request(catalog, "plan.alpha");
        let confirmation = profile_confirmation(
            &request.catalog,
            "profile.alpha",
            "plan.alpha",
            "AlphaDevice",
        );
        let admitted = ConfirmedSavedCatalog::capture(&request.catalog).unwrap();
        let original_plan =
            fs::read(request.catalog.root().join("device_plans/plan.alpha.yaml")).unwrap();

        reassign_alpha_plan(request.catalog.root());
        let reloaded = prepare_configuration(request.clone()).unwrap();
        assert_eq!(
            reloaded.device_plan_parts.unwrap().device_profile_ref,
            "profile.beta"
        );
        fs::write(
            request.catalog.root().join("device_plans/plan.alpha.yaml"),
            &original_plan,
        )
        .unwrap();

        let prepared = prepare_confirmed_saved_configuration_from_catalog(
            request,
            saved,
            &confirmation,
            &admitted,
        )
        .unwrap();
        let input = prepared.planner_input("review".into()).unwrap();
        assert_eq!(input.device_profile_ref, "profile.alpha");
        assert_eq!(
            input.user_configuration_bindings.get("shared.recipe/value"),
            Some(&json!("saved-non-default"))
        );
    }

    #[test]
    fn saved_intent_preflight_rejects_a_plan_reassigned_to_another_profile() {
        let (_temp, catalog, saved) = saved_v3_intent_fixture();
        assert_reassigned_plan_requires_repair(catalog.root(), saved);
    }

    #[test]
    fn saved_intent_blanks_for_a_proven_different_profile_before_recipe_comparison() {
        let (temp, catalog, mut saved) = saved_v3_intent_fixture();
        saved.selected_recipes = vec!["missing.recipe".to_string()];
        let saved_path = temp.path().join("saved.yaml");
        let saved_bytes = user_configuration::emit_user_configuration_yaml(&saved).unwrap();
        fs::write(&saved_path, &saved_bytes).unwrap();
        let confirmation =
            profile_confirmation(&catalog, "profile.beta", "plan.beta", "BetaDevice");
        let request = saved_intent_request(catalog.clone(), "plan.beta");
        let admitted = ConfirmedSavedCatalog::capture(&catalog).unwrap();

        assert_eq!(
            prepare_confirmed_saved_configuration_from_catalog(
                request,
                saved,
                &confirmation,
                &admitted,
            )
            .err(),
            Some("saved_setup_blank")
        );
        assert_eq!(fs::read(&saved_path).unwrap(), saved_bytes.as_bytes());
    }

    #[test]
    fn captured_template_bytes_drive_v3_compatibility_and_description_preparation() {
        let (temp, catalog, mut saved) = saved_intent_fixture();
        fs::create_dir_all(catalog.root().join("apps/test.app")).unwrap();
        fs::write(
            catalog.root().join("apps/test.app.yaml"),
            "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\ncategory: emulator\npackage_id: com.example.test\ntargets:\n  config:\n    kind: file\n    location: app_data\n    path: files/test.cfg\nconfigurations:\n  main:\n    format: key_value/v1\n    target: config\n    templates:\n      default:\n        path: test.app/default.cfg\n        variables: {}\n    managed_properties: {}\n",
        )
        .unwrap();
        fs::write(
            catalog.root().join("apps/test.app/default.cfg"),
            "frame_limit=30\n",
        )
        .unwrap();
        let recipe_path = catalog.root().join("recipes/shared.yaml");
        let recipe = fs::read_to_string(&recipe_path).unwrap();
        fs::write(
            &recipe_path,
            format!(
                "{recipe}config:\n  app_ref: test.app\n  configuration: main\n  target: config\n  base:\n    template: default\n  variables: {{}}\n"
            ),
        )
        .unwrap();
        user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &temp.path().join("saved.yaml"),
            catalog.root(),
        )
        .unwrap();
        let saved_before = saved.clone();
        let saved_path = temp.path().join("saved.yaml");
        let saved_bytes = user_configuration::emit_user_configuration_yaml(&saved).unwrap();
        fs::write(&saved_path, &saved_bytes).unwrap();
        let admitted = ConfirmedSavedCatalog::capture(&catalog).unwrap();
        let retained_profile_resolution = admitted
            .inventory()
            .match_device(
                &profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice").facts,
            )
            .unwrap();
        let mut confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");
        confirmation.facts.android_api_level = Some(35);
        let observed_request = || {
            let mut request = saved_intent_request(catalog.clone(), "plan.alpha");
            request.device_context = Some(DeviceContextOverride {
                manufacturer: confirmation.facts.manufacturer.clone(),
                model: confirmation.facts.model.clone(),
                android_version: confirmation.facts.android_version,
                android_api_level: confirmation.facts.android_api_level,
                device_tags: None,
            });
            request
        };

        fs::write(
            catalog.root().join("apps/test.app/default.cfg"),
            "frame_limit=60\n",
        )
        .unwrap();
        let prepared_from_retained_bytes = prepare_confirmed_saved_configuration_from_catalog(
            observed_request(),
            saved.clone(),
            &confirmation,
            &admitted,
        )
        .unwrap();
        assert_eq!(saved, saved_before);
        assert!(prepared_from_retained_bytes
            .recipes
            .iter()
            .any(|recipe| recipe.id == "shared.recipe" && recipe.config.is_some()));
        assert!(prepared_from_retained_bytes
            .admitted_app_definitions
            .as_ref()
            .is_some_and(|apps| apps.iter().any(|app| app.id == "test.app")));
        assert_eq!(
            prepared_from_retained_bytes
                .planner_input("current-device-facts".to_string())
                .unwrap()
                .device_context
                .android_api_level,
            Some(35)
        );
        let description = describe_confirmed_saved_configuration(
            observed_request(),
            saved.clone(),
            &confirmation,
            &admitted,
        )
        .unwrap();
        assert_eq!(description.device_plan, "plan.alpha");
        assert_eq!(description.selected_recipes, vec!["shared.recipe"]);

        let changed = ConfirmedSavedCatalog::capture(&catalog).unwrap();
        assert_eq!(
            prepare_confirmed_saved_configuration_from_catalog(
                observed_request(),
                saved.clone(),
                &confirmation,
                &changed,
            )
            .err(),
            Some("saved_configuration_repair_required")
        );
        assert_eq!(
            fs::read(catalog.root().join("apps/test.app/default.cfg")).unwrap(),
            b"frame_limit=60\n"
        );
        assert_eq!(saved, saved_before);
        assert_eq!(fs::read(&saved_path).unwrap(), saved_bytes.as_bytes());

        fs::write(
            catalog.root().join("apps/test.app/default.cfg"),
            "frame_limit=30\n",
        )
        .unwrap();
        let reverted = capture_saved_setup_catalog(catalog.root()).unwrap();
        assert_eq!(
            reverted.content_sha256(),
            admitted.captured().content_sha256()
        );
        assert_eq!(
            admitted
                .inventory()
                .match_device(&confirmation.facts)
                .unwrap(),
            retained_profile_resolution
        );
        let description = describe_confirmed_saved_configuration(
            observed_request(),
            saved.clone(),
            &confirmation,
            &admitted,
        )
        .unwrap();
        assert_eq!(description.device_plan, "plan.alpha");
        assert_eq!(description.selected_recipes, vec!["shared.recipe"]);
        assert_eq!(saved, saved_before);
        assert_eq!(fs::read(&saved_path).unwrap(), saved_bytes.as_bytes());
    }

    fn external_user_template_fixture() -> (TempDir, CatalogSnapshot, UserConfiguration, PathBuf) {
        let (temp, catalog, mut saved) = saved_intent_fixture();
        let template_path = temp.path().join("synthetic-base.cfg");
        fs::write(&template_path, "mode={{emuchef:mode}}\n").unwrap();

        let recipe_path = catalog.root().join("recipes/shared.yaml");
        let mut recipe: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&recipe_path).unwrap()).unwrap();
        recipe["inputs"]["mode"] = serde_yaml::from_str(
            "type: boolean\nrole: generic\nlabel: Mode\nrequired: false\ndefault: true\n",
        )
        .unwrap();
        recipe["inputs"]["template_file"] = serde_yaml::from_str(
            "type: file\nrole: generic\nlabel: Template file\nrequired: true\nmultiple: false\ndefault: null\n",
        )
        .unwrap();
        recipe["config"] = serde_yaml::from_str(
            "app_ref: test.app\nconfiguration: main\ntarget: config\nbase: {input: template_file, variables: {mode: boolean}}\nvariables: {mode: mode}\nproperties: {}\nunmanaged_literals: []\n",
        )
        .unwrap();
        fs::write(&recipe_path, serde_yaml::to_string(&recipe).unwrap()).unwrap();
        fs::write(
            catalog.root().join("apps/test.app.yaml"),
            "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\ncategory: emulator\npackage_id: com.example.test\ntargets: {config: {kind: file, location: app_data, path: files/test.cfg}}\nconfigurations:\n  main:\n    format: key_value/v1\n    target: config\n    templates: {}\n    managed_properties:\n      mode: {path: [mode], type: boolean, default: true}\n",
        )
        .unwrap();
        let plan_path = catalog.root().join("device_plans/plan.alpha.yaml");
        let mut plan: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&plan_path).unwrap()).unwrap();
        plan["recommendations"] = serde_yaml::from_str(
            "- recipe_ref: shared.recipe\n  property_id: mode\n  tier: exact_model\n  matcher: AlphaDevice\n  value: true\n",
        )
        .unwrap();
        fs::write(&plan_path, serde_yaml::to_string(&plan).unwrap()).unwrap();
        saved
            .bindings
            .insert("shared.recipe/mode".to_string(), json!(false));
        saved.bindings.insert(
            "shared.recipe/template_file".to_string(),
            json!(template_path.to_string_lossy()),
        );
        user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &temp.path().join("saved.yaml"),
            catalog.root(),
        )
        .unwrap();

        (temp, catalog, saved, template_path)
    }

    #[test]
    fn external_user_template_binding_overrides_plan_recommendation_from_retained_bytes() {
        let (_temp, catalog, saved, _template_path) = external_user_template_fixture();
        let confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");
        let admitted = ConfirmedSavedCatalog::capture(&catalog).unwrap();
        let description = describe_confirmed_saved_configuration(
            saved_intent_request(catalog.clone(), "plan.alpha"),
            saved,
            &confirmation,
            &admitted,
        )
        .unwrap();
        let recommendation = description
            .managed_property_recommendations
            .iter()
            .find(|recommendation| recommendation.property_id == "mode")
            .unwrap();
        assert_eq!(recommendation.value, json!(false));
        assert!(recommendation.explicit);
        assert_eq!(
            recommendation.override_recipe_id.as_deref(),
            Some("shared.recipe")
        );
    }

    #[test]
    fn sensitive_template_default_protects_a_recommended_child_without_a_parent_recommendation() {
        let (temp, catalog, mut saved, template) = external_user_template_fixture();
        let root = catalog.root();
        fs::write(&template, r#"{"auth":"{{emuchef:mode}}"}"#).unwrap();
        let child_template = temp.path().join("child.json");
        fs::write(&child_template, r#"{"auth":{"token":"{{emuchef:mode}}"}}"#).unwrap();
        let recipe_path = root.join("recipes/shared.yaml");
        let mut parent: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&recipe_path).unwrap()).unwrap();
        let mut child = parent.clone();
        parent["inputs"]["mode"]["sensitive"] = true.into();
        child["id"] = "child.recipe".into();
        child["config"]["configuration"] = "child".into();
        fs::write(recipe_path, serde_yaml::to_string(&parent).unwrap()).unwrap();
        fs::write(
            root.join("recipes/child.yaml"),
            serde_yaml::to_string(&child).unwrap(),
        )
        .unwrap();
        let app_path = root.join("apps/test.app.yaml");
        let mut app: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&app_path).unwrap()).unwrap();
        let main = &mut app["configurations"]["main"];
        main["format"] = "json/v1".into();
        main["managed_properties"]["mode"]["path"] = serde_yaml::to_value(["auth"]).unwrap();
        let mut nested = main.clone();
        nested["managed_properties"]["mode"]["path"] =
            serde_yaml::to_value(["auth", "token"]).unwrap();
        app["configurations"]["child"] = nested;
        fs::write(app_path, serde_yaml::to_string(&app).unwrap()).unwrap();
        let plan_path = root.join("device_plans/plan.alpha.yaml");
        let mut plan: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&plan_path).unwrap()).unwrap();
        plan["recipes"].as_sequence_mut().unwrap().push(
            serde_yaml::from_str("{recipe_ref: child.recipe, selected_by_default: true}").unwrap(),
        );
        plan["recommendations"][0]["recipe_ref"] = "child.recipe".into();
        fs::write(plan_path, serde_yaml::to_string(&plan).unwrap()).unwrap();
        saved.selected_recipes.push("child.recipe".into());
        saved.bindings.shift_remove("shared.recipe/mode");
        saved
            .bindings
            .insert("child.recipe/template_file".into(), json!(child_template));
        user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &temp.path().join("saved.yaml"),
            root,
        )
        .unwrap();
        let confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");
        let admitted = ConfirmedSavedCatalog::capture(&catalog).unwrap();
        let prepared = prepare_confirmed_saved_configuration_from_catalog(
            saved_intent_request(catalog.clone(), "plan.alpha"),
            saved,
            &confirmation,
            &admitted,
        )
        .unwrap();
        let [row] = prepared.managed_property_recommendations.as_slice() else {
            panic!("only the child has a recommendation")
        };
        assert_eq!(row.configuration_id, "child");
        assert!(!row.sensitive);
        assert!(managed_property_value_is_sensitive(
            &prepared,
            "test.app",
            "config",
            &["auth".into(), "token".into()]
        ));
    }

    #[test]
    fn external_template_capture_waits_for_profile_and_plan_eligibility() {
        let (_temp, catalog, saved, template_path) = external_user_template_fixture();
        fs::remove_file(&template_path).unwrap();
        let admitted = ConfirmedSavedCatalog::capture(&catalog).unwrap();

        let different_profile =
            profile_confirmation(&catalog, "profile.beta", "plan.beta", "BetaDevice");
        assert_eq!(
            prepare_confirmed_saved_configuration_from_catalog(
                saved_intent_request(catalog.clone(), "plan.beta"),
                saved.clone(),
                &different_profile,
                &admitted,
            )
            .err(),
            Some("saved_setup_blank")
        );

        let ineligible_profile =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "BetaDevice");
        assert_eq!(
            prepare_confirmed_saved_configuration_from_catalog(
                saved_intent_request(catalog, "plan.alpha"),
                saved,
                &ineligible_profile,
                &admitted,
            )
            .err(),
            Some("confirmed_profile_ineligible")
        );
    }

    #[test]
    fn external_template_capture_ignores_non_user_configuration_binding() {
        let (temp, catalog, mut saved, template_path) = external_user_template_fixture();
        fs::remove_file(&template_path).unwrap();
        saved.bindings.shift_remove("shared.recipe/template_file");

        let recipe_path = catalog.root().join("recipes/shared.yaml");
        let mut recipe: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&recipe_path).unwrap()).unwrap();
        recipe["inputs"]["template_file"]["required"] = serde_yaml::Value::Bool(false);
        recipe["inputs"]["template_file"]["default"] =
            serde_yaml::Value::String(template_path.to_string_lossy().into_owned());
        fs::write(&recipe_path, serde_yaml::to_string(&recipe).unwrap()).unwrap();
        user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &temp.path().join("saved.yaml"),
            catalog.root(),
        )
        .unwrap();

        let confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");
        let admitted = ConfirmedSavedCatalog::capture(&catalog).unwrap();
        let prepared = prepare_confirmed_saved_configuration_from_catalog(
            saved_intent_request(catalog, "plan.alpha"),
            saved,
            &confirmation,
            &admitted,
        )
        .unwrap();

        assert!(!template_path.exists());
        assert!(prepared.external_template_captures.is_empty());
        assert!(prepared
            .binding_resolution
            .resolved_inputs
            .iter()
            .any(|binding| {
                binding.key == "shared.recipe/template_file"
                    && binding.source == Some(BindingSource::RecipeDefault)
            }));
    }

    #[test]
    fn malformed_external_template_is_rejected_without_managed_property_lookup() {
        let (temp, catalog, mut saved, template_path) = external_user_template_fixture();
        fs::write(&template_path, "not a key-value document\n").unwrap();
        let app_path = catalog.root().join("apps/test.app.yaml");
        let app = fs::read_to_string(&app_path).unwrap();
        fs::write(
            &app_path,
            app.replace(
                "managed_properties:\n      mode: {path: [mode], type: boolean, default: true}",
                "managed_properties: {}",
            ),
        )
        .unwrap();
        user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &temp.path().join("saved.yaml"),
            catalog.root(),
        )
        .unwrap();
        let confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");
        let admitted = ConfirmedSavedCatalog::capture(&catalog).unwrap();
        assert_eq!(
            prepare_confirmed_saved_configuration_from_catalog(
                saved_intent_request(catalog, "plan.alpha"),
                saved,
                &confirmation,
                &admitted,
            )
            .err(),
            Some("saved_configuration_repair_required")
        );
    }

    #[test]
    fn undeclared_external_template_placeholder_is_rejected_without_managed_property_lookup() {
        let (temp, catalog, mut saved, template_path) = external_user_template_fixture();
        fs::write(&template_path, "mode={{emuchef:undeclared}}\n").unwrap();
        let app_path = catalog.root().join("apps/test.app.yaml");
        let app = fs::read_to_string(&app_path).unwrap();
        fs::write(
            &app_path,
            app.replace(
                "managed_properties:\n      mode: {path: [mode], type: boolean, default: true}",
                "managed_properties: {}",
            ),
        )
        .unwrap();
        user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &temp.path().join("saved.yaml"),
            catalog.root(),
        )
        .unwrap();
        let confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");
        let admitted = ConfirmedSavedCatalog::capture(&catalog).unwrap();

        assert_eq!(
            prepare_confirmed_saved_configuration_from_catalog(
                saved_intent_request(catalog, "plan.alpha"),
                saved,
                &confirmation,
                &admitted,
            )
            .err(),
            Some("saved_configuration_repair_required")
        );
    }

    #[test]
    fn saved_intent_preflight_ignores_a_matching_nested_catalog() {
        let (temp, _nested, saved) = saved_v3_intent_fixture();
        let (_outer_temp, outer, _) = saved_intent_fixture();
        // The snapshot root has its own plans alongside the old authored/ catalog.
        for directory in ["apps", "recipes", "device_profiles", "device_plans"] {
            fs::rename(outer.root().join(directory), temp.path().join(directory)).unwrap();
        }
        assert_reassigned_plan_requires_repair(temp.path(), saved);
    }

    #[test]
    fn saved_intent_preflight_requires_repair_without_an_originating_contract() {
        let (_temp, catalog, saved) = saved_intent_fixture();
        let confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");
        assert_eq!(
            prepare_confirmed_saved_configuration(
                saved_intent_request(catalog, "plan.alpha"),
                saved,
                Some(&confirmation),
            )
            .err(),
            Some("saved_configuration_repair_required")
        );
    }

    #[test]
    fn saved_intent_preflight_waits_for_complete_model_identification() {
        let (_temp, catalog, saved) = saved_v3_intent_fixture();
        require_brand_for_competing_profile(catalog.root());
        let mut confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");
        let matches =
            crate::device_profile_resolution::match_device(&catalog, &confirmation.facts).unwrap();
        assert_eq!(matches["resolutionStatus"], "incomplete");
        assert_eq!(matches["candidates"][0]["profileId"], "profile.alpha");
        assert_eq!(
            prepare_confirmed_saved_configuration(
                saved_intent_request(catalog.clone(), "plan.alpha"),
                saved.clone(),
                Some(&confirmation),
            )
            .err(),
            Some("profile_identification_incomplete")
        );

        for (brand, status) in [("Beta", "choice_required"), ("Alpha", "resolved")] {
            confirmation.facts.brand = Some(brand.into());
            let matches =
                crate::device_profile_resolution::match_device(&catalog, &confirmation.facts)
                    .unwrap();
            assert_eq!(matches["resolutionStatus"], status);
            let prepared = prepare_confirmed_saved_configuration(
                saved_intent_request(catalog.clone(), "plan.alpha"),
                saved.clone(),
                Some(&confirmation),
            )
            .unwrap();
            assert_eq!(
                prepared
                    .user_configuration_bindings
                    .get("shared.recipe/value"),
                Some(&json!("saved-non-default"))
            );
        }
    }

    fn require_brand_for_competing_profile(root: &Path) {
        let path = root.join("device_profiles/profile.beta.yaml");
        let profile = fs::read_to_string(&path).unwrap();
        fs::write(
            path,
            profile.replace(
                "model_patterns: ['^BetaDevice$']",
                "model_patterns: ['^AlphaDevice$']\n brand_contains: [Beta]",
            ),
        )
        .unwrap();
    }

    #[test]
    fn one_inventory_supplies_both_profile_eligibility_and_planner_inputs() {
        let (temp, catalog, saved) = saved_intent_fixture();
        require_brand_for_competing_profile(catalog.root());
        let confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");
        let recipes = crate::planner::load_top_level_recipes(catalog.root()).unwrap();
        let expected_parts = planner_device_plan::load_planner_input_parts(
            catalog.root(),
            &saved.device_plan,
            &recipes,
        )
        .unwrap();
        let expected_match =
            crate::device_profile_resolution::match_device(&catalog, &confirmation.facts).unwrap();
        assert_eq!(expected_match["resolutionStatus"], "incomplete");

        let inventory = planner_device_plan::DevicePlanInventory::load(catalog.root()).unwrap();
        temp.close().unwrap();
        assert_eq!(
            planner_device_plan::planner_input_parts_from_inventory(
                &inventory,
                &saved.device_plan,
                &recipes,
            )
            .unwrap(),
            expected_parts,
        );
        assert_eq!(
            inventory.match_device(&confirmation.facts).unwrap(),
            expected_match
        );
    }

    #[test]
    fn confirmed_preparation_plans_with_its_admitted_app_definitions() {
        let (temp, catalog, mut saved) = saved_intent_fixture();
        add_launch_app_recipe(catalog.root(), "com.example.alpha");
        user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &temp.path().join("saved.yaml"),
            catalog.root(),
        )
        .unwrap();
        let confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");
        let request = saved_intent_request(catalog.clone(), "plan.alpha");
        let prepared = prepare_confirmed_saved_configuration(
            request.clone(),
            saved.clone(),
            Some(&confirmation),
        )
        .unwrap();
        assert_eq!(
            prepared.admitted_app_definitions.as_ref().unwrap()[0].package_id,
            "com.example.alpha"
        );

        fs::write(
            catalog.root().join("apps/test.app.yaml"),
            "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\npackage_id: com.example.beta\nlauncher_activity: com.example.test.MainActivity\n",
        )
        .unwrap();
        let input = prepared.planner_input("review.alpha".into()).unwrap();
        let result = plan_prepared_configuration(&prepared, input);
        assert_eq!(
            result.status,
            crate::planner::PlanningStatus::Success,
            "{:?}",
            result.errors
        );
        assert_eq!(
            result.execution_plan.unwrap().apps[0].package_id,
            "com.example.alpha"
        );
        assert_eq!(
            prepare_confirmed_saved_configuration(request, saved, Some(&confirmation),)
                .unwrap_err(),
            "saved_configuration_repair_required"
        );

        let mut ordinary_request = saved_intent_request(catalog.clone(), "plan.alpha");
        ordinary_request.user_configuration = None;
        let ordinary = prepare_configuration(ordinary_request).unwrap();
        assert!(ordinary.admitted_app_definitions.is_none());
        fs::write(
            catalog.root().join("apps/test.app.yaml"),
            "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\npackage_id: com.example.current\nlauncher_activity: com.example.test.MainActivity\n",
        )
        .unwrap();
        let input = ordinary.planner_input("ordinary.alpha".into()).unwrap();
        let result = plan_prepared_configuration(&ordinary, input);
        assert_eq!(result.status, crate::planner::PlanningStatus::Success);
        assert_eq!(
            result.execution_plan.unwrap().apps[0].package_id,
            "com.example.current"
        );
    }

    #[test]
    fn confirmed_saved_app_catalog_rejects_malformed_unrelated_definition() {
        let (_temp, catalog, saved) = saved_v3_launch_app_fixture();
        fs::write(
            catalog.root().join("apps/unrelated.yaml"),
            "schema_version: [\n",
        )
        .unwrap();
        let app_catalog = crate::catalog::load_app_definition_catalog(catalog.root());
        assert!(!app_catalog.diagnostics.is_empty());
        assert!(app_catalog
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic["severity"] == "error"));
        assert!(app_catalog
            .entries
            .iter()
            .any(|(_, app)| app.id == "test.app"));
        let app_definitions = app_catalog
            .entries
            .into_iter()
            .map(|(_, app)| app)
            .collect::<Vec<_>>();
        assert_saved_baseline_unchanged_with_apps(&catalog, &saved, &app_definitions);

        let confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");
        assert_eq!(
            prepare_confirmed_saved_configuration(
                saved_intent_request(catalog, "plan.alpha"),
                saved,
                Some(&confirmation),
            )
            .err(),
            Some("app_definition_catalog_invalid")
        );
    }

    #[test]
    fn confirmed_saved_app_catalog_rejects_duplicate_package_for_selected_app() {
        let (_temp, catalog, saved) = saved_v3_launch_app_fixture();
        fs::write(
            catalog.root().join("apps/duplicate-package.yaml"),
            "schema_version: 1\nkind: app_definition\nid: duplicate.package.app\nname: Duplicate package app\npackage_id: com.example.test\nlauncher_activity: com.example.test.MainActivity\n",
        )
        .unwrap();
        let app_catalog = crate::catalog::load_app_definition_catalog(catalog.root());
        assert!(app_catalog
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic["code"] == "app_package_id_conflict"));
        let app_definitions = app_catalog
            .entries
            .into_iter()
            .map(|(_, app)| app)
            .collect::<Vec<_>>();
        assert_saved_projection_rejects_ambiguous_apps(
            &catalog,
            &saved,
            &app_definitions,
            "ambiguous package identity",
        );

        let confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");
        assert_eq!(
            prepare_confirmed_saved_configuration(
                saved_intent_request(catalog, "plan.alpha"),
                saved,
                Some(&confirmation),
            )
            .err(),
            Some("app_definition_catalog_invalid")
        );
    }

    #[test]
    fn confirmed_saved_app_catalog_admits_valid_non_default_binding() {
        let (_temp, catalog, saved) = saved_v3_launch_app_fixture();
        let confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");
        let prepared = prepare_confirmed_saved_configuration(
            saved_intent_request(catalog, "plan.alpha"),
            saved,
            Some(&confirmation),
        )
        .unwrap();

        assert_eq!(
            prepared
                .user_configuration_bindings
                .get("shared.recipe/value"),
            Some(&json!("saved-non-default"))
        );
        assert!(prepared
            .binding_resolution
            .resolved_inputs
            .iter()
            .any(|binding| binding.key == "shared.recipe/value"
                && binding.value == Some(json!("saved-non-default"))
                && binding.source == Some(BindingSource::UserConfiguration)));
    }

    #[test]
    fn confirmed_saved_preparation_rejects_duplicate_app_definition_identity() {
        let (_temp, catalog, saved) = saved_v3_launch_app_fixture();
        fs::write(
            catalog.root().join("apps/test.app.copy.yaml"),
            "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\npackage_id: com.example.test\nlauncher_activity: com.example.test.MainActivity\n",
        )
        .unwrap();
        let app_catalog = crate::catalog::load_app_definition_catalog(catalog.root());
        assert!(app_catalog
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic["code"] == "app_definition_id_conflict"));
        let app_definitions = app_catalog
            .entries
            .into_iter()
            .map(|(_, app)| app)
            .collect::<Vec<_>>();
        assert_saved_projection_rejects_ambiguous_apps(
            &catalog,
            &saved,
            &app_definitions,
            "App Definition 'test.app' is missing or ambiguous",
        );
        let confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");
        assert_eq!(
            prepare_confirmed_saved_configuration(
                saved_intent_request(catalog, "plan.alpha"),
                saved,
                Some(&confirmation),
            )
            .err(),
            Some("app_definition_catalog_invalid")
        );
    }

    #[test]
    fn confirmed_saved_preparation_rejects_missing_selected_app_artifact() {
        let (_temp, catalog, saved) = saved_v3_app_artifact_fixture();
        let recipe_path = catalog.root().join("recipes/shared.yaml");
        fs::write(
            &recipe_path,
            fs::read_to_string(&recipe_path)
                .unwrap()
                .replace("artifact: apk", "artifact: missing-apk"),
        )
        .unwrap();
        let confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");

        assert_eq!(
            prepare_confirmed_saved_configuration(
                saved_intent_request(catalog, "plan.alpha"),
                saved,
                Some(&confirmation),
            )
            .err(),
            Some("saved_configuration_repair_required")
        );
    }

    #[test]
    fn confirmed_saved_preparation_rejects_missing_selected_launcher_activity() {
        let (_temp, catalog, saved) = saved_v3_launch_app_fixture();
        let app_path = catalog.root().join("apps/test.app.yaml");
        fs::write(
            &app_path,
            fs::read_to_string(&app_path)
                .unwrap()
                .replace("launcher_activity: com.example.test.MainActivity\n", ""),
        )
        .unwrap();
        let recipes = crate::planner::load_top_level_recipes(catalog.root()).unwrap();
        let inventory = planner_device_plan::DevicePlanInventory::load(catalog.root()).unwrap();
        let parts = planner_device_plan::planner_input_parts_from_inventory(
            &inventory,
            &saved.device_plan,
            &recipes,
        )
        .unwrap();
        let app_catalog = crate::catalog::load_app_definition_catalog(catalog.root());
        assert!(app_catalog.diagnostics.is_empty());
        let app_definitions = app_catalog
            .entries
            .into_iter()
            .map(|(_, app)| app)
            .collect::<Vec<_>>();
        let projection_error =
            user_configuration::compatibility_baseline_from_parts_with_root_and_app_definitions(
                &saved,
                &recipes,
                &parts,
                &app_definitions,
                catalog.root(),
            )
            .expect_err("the selected launch reference must fail static projection");
        assert_eq!(projection_error.code, "app_launcher_activity_required");

        let confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");

        assert_eq!(
            prepare_confirmed_saved_configuration(
                saved_intent_request(catalog, "plan.alpha"),
                saved,
                Some(&confirmation),
            )
            .err(),
            Some("saved_configuration_repair_required")
        );
    }

    #[test]
    fn confirmed_saved_preparation_rejects_invalid_selected_app_authority_for_direct_and_dependency_recipes(
    ) {
        for error_code in [
            "app_context_required",
            "app_condition_context_required",
            "app_lifecycle_identity_override_forbidden",
            "app_condition_package_parameter_forbidden",
            "app_target_sync_requires_directory",
        ] {
            for through_dependency in [false, true] {
                let (temp, catalog, saved) = saved_v3_intent_fixture();
                add_invalid_selected_app_authority(catalog.root(), error_code, through_dependency);
                let error = user_configuration::build_compatibility_baseline(
                    &saved,
                    &temp.path().join("saved.yaml"),
                    catalog.root(),
                )
                .expect_err("selected authority must fail projection before drift comparison");
                assert_eq!(
                    error.code, error_code,
                    "through_dependency={through_dependency}"
                );
                let confirmation =
                    profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");

                assert_eq!(
                    prepare_confirmed_saved_configuration(
                        saved_intent_request(catalog, "plan.alpha"),
                        saved,
                        Some(&confirmation),
                    )
                    .err(),
                    Some("saved_configuration_repair_required"),
                    "{error_code} through_dependency={through_dependency}"
                );
            }
        }
    }

    #[test]
    fn confirmed_facts_do_not_replace_the_callers_planning_context() {
        let (_temp, catalog, saved) = saved_v3_intent_fixture();
        let mut confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");
        confirmation.facts.android_api_level = Some(35);

        let prepared = prepare_confirmed_saved_configuration(
            saved_intent_request(catalog.clone(), "plan.alpha"),
            saved.clone(),
            Some(&confirmation),
        )
        .unwrap();
        assert_eq!(
            prepared
                .planner_input("review.missing-api".into())
                .unwrap()
                .device_context
                .android_api_level,
            None
        );

        let mut request = saved_intent_request(catalog.clone(), "plan.alpha");
        request.device_context = Some(DeviceContextOverride {
            android_api_level: Some(35),
            ..Default::default()
        });
        let prepared =
            prepare_confirmed_saved_configuration(request, saved.clone(), Some(&confirmation))
                .unwrap();
        assert_eq!(
            prepared
                .planner_input("review.current-api".into())
                .unwrap()
                .device_context
                .android_api_level,
            Some(35)
        );

        let mut unknown_confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");
        unknown_confirmation.facts.android_api_level = None;
        let mut request = saved_intent_request(catalog, "plan.alpha");
        request.device_context = Some(DeviceContextOverride {
            android_api_level: Some(35),
            ..Default::default()
        });
        let prepared =
            prepare_confirmed_saved_configuration(request, saved, Some(&unknown_confirmation))
                .unwrap();
        assert_eq!(
            prepared
                .planner_input("review.unknown-api".into())
                .unwrap()
                .device_context
                .android_api_level,
            None
        );
    }

    #[test]
    fn matching_accepts_plans_without_optional_names() {
        let (_temp, catalog, saved) = saved_v3_intent_fixture();
        let path = catalog.root().join("device_plans/plan.beta.yaml");
        let plan = fs::read_to_string(&path).unwrap();
        fs::write(&path, plan.replace("name: Beta\n", "")).unwrap();
        let recipes = crate::planner::load_top_level_recipes(catalog.root()).unwrap();
        let parts =
            planner_device_plan::load_planner_input_parts(catalog.root(), "plan.beta", &recipes)
                .unwrap();
        assert_eq!(parts.device_plan_name, None);

        let confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");
        let matched =
            crate::device_profile_resolution::match_device(&catalog, &confirmation.facts).unwrap();
        assert_eq!(
            matched["profiles"]
                .as_array()
                .unwrap()
                .iter()
                .find(|profile| profile["profileId"] == "profile.beta")
                .unwrap()["plans"]
                .as_array()
                .unwrap()
                .iter()
                .find(|plan| plan["planId"] == "plan.beta")
                .unwrap()
                .get("name"),
            Some(&json!("plan.beta"))
        );
        let prepared = prepare_confirmed_saved_configuration(
            saved_intent_request(catalog, "plan.alpha"),
            saved.clone(),
            Some(&confirmation),
        )
        .unwrap();
        assert_eq!(
            prepared
                .device_plan_parts
                .unwrap()
                .device_plan_name
                .as_deref(),
            Some("Alpha")
        );

        let invalid_plan = fs::read_to_string(&path)
            .unwrap()
            .replace("device_profile_ref: profile.beta\n", "");
        fs::write(&path, invalid_plan).unwrap();
        assert!(crate::device_profile_resolution::match_device(
            &confirmation.catalog,
            &confirmation.facts
        )
        .is_err());
        assert_eq!(
            prepare_confirmed_saved_configuration(
                saved_intent_request(confirmation.catalog.clone(), "plan.alpha"),
                saved,
                Some(&confirmation),
            )
            .unwrap_err(),
            "catalog_unavailable"
        );
    }

    #[test]
    fn incomplete_model_identification_allows_a_confirmed_eligible_generic_profile() {
        let (temp, catalog, mut saved) = saved_intent_fixture();
        require_brand_for_competing_profile(catalog.root());
        let path = catalog.root().join("device_profiles/profile.alpha.yaml");
        let profile = fs::read_to_string(&path).unwrap();
        fs::write(path, format!("{profile}metadata:\n safe_generic: true\n")).unwrap();
        user_configuration::prepare_configuration_for_v3_write(
            &mut saved,
            &temp.path().join("saved.yaml"),
            catalog.root(),
        )
        .unwrap();
        let confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");
        let matches =
            crate::device_profile_resolution::match_device(&catalog, &confirmation.facts).unwrap();
        assert_eq!(matches["resolutionStatus"], "incomplete");
        assert_eq!(matches["safeGenericPlans"][0]["profileId"], "profile.alpha");
        prepare_confirmed_saved_configuration(
            saved_intent_request(catalog, "plan.alpha"),
            saved,
            Some(&confirmation),
        )
        .unwrap();
    }

    #[test]
    fn legacy_confirmation_matches_only_the_same_canonical_catalog_root() {
        let (_temp, catalog, saved) = saved_v3_intent_fixture();
        let (_other_temp, other, _) = saved_v3_intent_fixture();
        let alias = CatalogSnapshot::legacy_local(catalog.root().join("recipes/..")).unwrap();
        let confirmation =
            profile_confirmation(&alias, "profile.alpha", "plan.alpha", "AlphaDevice");
        let request = saved_intent_request(catalog, "plan.alpha");
        let prepared = prepare_confirmed_saved_configuration(
            request.clone(),
            saved.clone(),
            Some(&confirmation),
        )
        .unwrap();
        assert_eq!(
            prepared
                .user_configuration_bindings
                .get("shared.recipe/value"),
            Some(&json!("saved-non-default"))
        );

        let different = profile_confirmation(&other, "profile.alpha", "plan.alpha", "AlphaDevice");
        assert_eq!(
            prepare_confirmed_saved_configuration(request, saved, Some(&different)).err(),
            Some("profile_confirmation_stale")
        );
    }

    #[test]
    fn identified_confirmation_compares_catalog_identity_independently_of_root() {
        use crate::catalog_source::{CatalogSource, CatalogSourceKind, LocalCatalogSource};

        let (_temp, catalog, saved) = saved_v3_intent_fixture();
        let (_other_temp, other, _) = saved_v3_intent_fixture();
        let identified = |root: &Path, version: &str| {
            LocalCatalogSource::new(
                root,
                CatalogIdentity {
                    source_kind: CatalogSourceKind::Bundled,
                    source_id: "example.catalog".into(),
                    version: Some(version.into()),
                    cache_key: None,
                    content_digest: None,
                },
            )
            .resolve()
            .unwrap()
        };
        let current = identified(catalog.root(), "current");
        let equivalent = identified(other.root(), "current");
        let previous = identified(catalog.root(), "previous");
        let confirmation =
            profile_confirmation(&current, "profile.alpha", "plan.alpha", "AlphaDevice");
        prepare_confirmed_saved_configuration(
            saved_intent_request(equivalent, "plan.alpha"),
            saved.clone(),
            Some(&confirmation),
        )
        .unwrap();

        for (confirmed, requested) in [
            (&previous, &current),
            (&current, &catalog),
            (&catalog, &current),
        ] {
            let confirmation =
                profile_confirmation(confirmed, "profile.alpha", "plan.alpha", "AlphaDevice");
            assert_eq!(
                prepare_confirmed_saved_configuration(
                    saved_intent_request(requested.clone(), "plan.alpha"),
                    saved.clone(),
                    Some(&confirmation),
                )
                .err(),
                Some("profile_confirmation_stale")
            );
        }
    }

    #[test]
    fn saved_intent_preflight_rejects_absent_cross_profile_and_wrong_plan() {
        let (_temp, catalog, saved) = saved_intent_fixture();

        assert_eq!(
            prepare_confirmed_saved_configuration(
                saved_intent_request(catalog.clone(), "plan.alpha"),
                saved.clone(),
                None,
            )
            .err()
            .unwrap(),
            "profile_confirmation_required"
        );

        let ineligible =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "BetaDevice");
        assert_eq!(
            prepare_confirmed_saved_configuration(
                saved_intent_request(catalog.clone(), "plan.alpha"),
                saved.clone(),
                Some(&ineligible),
            )
            .err()
            .unwrap(),
            "confirmed_profile_ineligible"
        );

        let other_profile =
            profile_confirmation(&catalog, "profile.beta", "plan.alpha", "BetaDevice");
        assert_eq!(
            prepare_confirmed_saved_configuration(
                saved_intent_request(catalog.clone(), "plan.alpha"),
                saved.clone(),
                Some(&other_profile),
            )
            .err()
            .unwrap(),
            "confirmed_profile_mismatch"
        );

        let wrong_plan = profile_confirmation(&catalog, "profile.beta", "plan.beta", "BetaDevice");
        assert_eq!(
            prepare_confirmed_saved_configuration(
                saved_intent_request(catalog, "plan.beta"),
                saved,
                Some(&wrong_plan),
            )
            .err()
            .unwrap(),
            "saved_configuration_repair_required"
        );
    }

    #[test]
    fn ordinary_preparation_keeps_existing_saved_configuration_behavior() {
        let (_temp, catalog, saved) = saved_intent_fixture();
        let mut request = saved_intent_request(catalog, "plan.alpha");
        request.user_configuration = Some(UserConfigurationSource::Inline(Box::new(saved)));
        let prepared = prepare_configuration(request).unwrap();
        assert_eq!(
            prepared
                .user_configuration_bindings
                .get("shared.recipe/value"),
            Some(&json!("saved-non-default"))
        );
    }

    #[test]
    fn saved_intent_preflight_requires_the_saved_recipe_selection_and_order() {
        let (temp, catalog, saved) = saved_v3_intent_fixture();
        let confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");
        fs::write(
            catalog.root().join("recipes/extra.yaml"),
            "schema_version: 1\nkind: recipe\nid: extra.recipe\nname: Extra recipe\nrecipe_dependencies: []\nprovides:\n features: []\ninputs: {}\nartifacts: {}\nartifact_groups: {}\nsteps: []\n",
        )
        .unwrap();

        let mut both = saved.clone();
        both.selected_recipes.push("extra.recipe".into());
        user_configuration::prepare_configuration_for_v3_write(
            &mut both,
            &temp.path().join("both.yaml"),
            catalog.root(),
        )
        .unwrap();
        for (saved, selection) in [
            (&saved, both.selected_recipes.clone()),
            (&saved, vec![]),
            (&both, vec!["extra.recipe".into(), "shared.recipe".into()]),
        ] {
            let mut request = saved_intent_request(catalog.clone(), "plan.alpha");
            request.selected_recipes = Some(selection.clone());
            let mut ordinary_request = request.clone();
            ordinary_request.user_configuration =
                Some(UserConfigurationSource::Inline(Box::new(saved.clone())));
            let ordinary = prepare_configuration(ordinary_request).unwrap();
            assert_eq!(ordinary.expanded_recipe_refs, selection);
            assert_eq!(
                prepare_confirmed_saved_configuration(request, saved.clone(), Some(&confirmation))
                    .err(),
                Some("saved_recipe_selection_mismatch")
            );
        }
    }

    #[test]
    fn matching_confirmation_preserves_only_saved_explicit_entries() {
        let (_temp, catalog, saved) = saved_v3_intent_fixture();
        let confirmation =
            profile_confirmation(&catalog, "profile.alpha", "plan.alpha", "AlphaDevice");
        let mut request = saved_intent_request(catalog, "plan.alpha");
        request.selected_recipes = Some(saved.selected_recipes.clone());
        let prepared =
            prepare_confirmed_saved_configuration(request, saved, Some(&confirmation)).unwrap();
        assert_eq!(prepared.effective_device_plan, "plan.alpha");
        assert_eq!(
            prepared
                .user_configuration_bindings
                .get("shared.recipe/value"),
            Some(&json!("saved-non-default"))
        );
        assert!(!prepared
            .user_configuration_bindings
            .contains_key("shared.recipe/absent"));
        assert!(prepared
            .binding_resolution
            .resolved_inputs
            .iter()
            .any(|binding| binding.key == "shared.recipe/value"
                && binding.value == Some(json!("saved-non-default"))
                && binding.source == Some(BindingSource::UserConfiguration)));
    }

    #[test]
    fn unresolved_saved_plan_is_rejected_before_binding_resolution() {
        let (_temp, catalog, mut saved) = saved_intent_fixture();
        saved.device_plan = "missing.plan".into();
        let confirmation =
            profile_confirmation(&catalog, "profile.alpha", "missing.plan", "AlphaDevice");
        let mut request = saved_intent_request(catalog, "missing.plan");
        request.device_plan = Some("missing.plan".into());
        assert_eq!(
            prepare_confirmed_saved_configuration(request, saved, Some(&confirmation),)
                .err()
                .unwrap(),
            "saved_device_plan_unresolved"
        );
    }

    #[test]
    fn root_capability_mask_is_fail_closed_and_does_not_change_unrelated_capabilities() {
        let masked = apply_runtime_capability_availability(
            capabilities(),
            Some(&RuntimeCapabilityAvailability {
                root_shell: false,
                app_data_write: false,
                root_shell_route: None,
            }),
            false,
        );
        assert!(!masked.root_shell);
        assert!(!masked.app_data_write);
        assert!(masked.adb_available);
        assert!(masked.shared_storage_write);

        let granted = apply_runtime_capability_availability(capabilities(), None, false);
        assert!(granted.root_shell);
        assert!(granted.app_data_write);
    }

    #[test]
    fn prepared_planner_input_uses_current_root_capability_evidence() {
        let authored_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../authored");
        let catalog = CatalogSnapshot::legacy_local(&authored_root).unwrap();
        let prepared = prepare_configuration(ConfigurationContextRequest {
            catalog,
            configuration_root: None,
            user_configuration: None,
            device_plan: Some("ayaneo.generic.base".to_string()),
            selected_recipes: None,
            explicit_bindings: OrderedMap::new(),
            device_context: None,
            target_device: None,
            runtime_capability_availability: Some(RuntimeCapabilityAvailability {
                root_shell: false,
                app_data_write: false,
                root_shell_route: None,
            }),
        })
        .unwrap();
        let input = prepared.planner_input("plan.test".to_string()).unwrap();
        assert!(!input.runtime_capabilities.root_shell);
        assert!(!input.runtime_capabilities.app_data_write);
        assert!(input.runtime_capabilities.shared_storage_write);
    }

    #[test]
    fn runtime_root_route_requires_and_preserves_verified_route() {
        let masked = apply_runtime_capability_availability(
            capabilities(),
            Some(&RuntimeCapabilityAvailability {
                root_shell: true,
                app_data_write: true,
                root_shell_route: None,
            }),
            false,
        );
        assert!(!masked.root_shell);
        assert!(!masked.app_data_write);
        assert_eq!(masked.root_shell_route, None);

        let selected = apply_runtime_capability_availability(
            capabilities(),
            Some(&RuntimeCapabilityAvailability {
                root_shell: true,
                app_data_write: true,
                root_shell_route: Some(crate::planner::RootShellRoute::SuZero),
            }),
            false,
        );
        assert!(selected.root_shell);
        assert!(selected.app_data_write);
        assert_eq!(
            selected.root_shell_route,
            Some(crate::planner::RootShellRoute::SuZero)
        );
        assert_eq!(
            serde_json::to_value(selected).unwrap()["root_shell_route"],
            "suZero"
        );
    }

    #[test]
    fn restricted_execution_suppresses_root_capabilities_and_preserves_ordinary_ones() {
        let availability = RuntimeCapabilityAvailability {
            root_shell: true,
            app_data_write: true,
            root_shell_route: Some(crate::planner::RootShellRoute::SuZero),
        };

        let restricted =
            apply_runtime_capability_availability(capabilities(), Some(&availability), true);

        assert!(!restricted.root_shell);
        assert!(!restricted.app_data_write);
        assert_eq!(restricted.root_shell_route, None);
        assert!(restricted.adb_available);
        assert!(restricted.shared_storage_write);
        assert!(restricted.shell_command);
    }

    #[test]
    fn restricted_rooted_plan_matches_unrooted_and_preserves_root_observation() {
        let mut planner_input = crate::planner_tests::repo_device_plan_planner_input_with_bindings(
            "ayaneo.konkr_pocket_fit.base",
            &[(
                "app.xaniteog.install/xaniteog_apk",
                serde_json::json!("/tmp/emuchef-p7h-xaniteog.apk"),
            )],
        );
        planner_input.selected_recipe_refs = vec!["app.xaniteog.install".to_string()];
        planner_input.device_context.android_api_level = Some(35);
        planner_input.runtime_capabilities = capabilities();

        let rooted_observation = RuntimeCapabilityAvailability {
            root_shell: true,
            app_data_write: true,
            root_shell_route: Some(crate::planner::RootShellRoute::SuZero),
        };
        let unrooted_observation = RuntimeCapabilityAvailability {
            root_shell: false,
            app_data_write: false,
            root_shell_route: None,
        };

        let mut restricted_rooted_input = planner_input.clone();
        restricted_rooted_input.runtime_capabilities = apply_runtime_capability_availability(
            planner_input.runtime_capabilities.clone(),
            Some(&rooted_observation),
            true,
        );

        let mut ordinary_unrooted_input = planner_input.clone();
        ordinary_unrooted_input.runtime_capabilities = apply_runtime_capability_availability(
            planner_input.runtime_capabilities.clone(),
            Some(&unrooted_observation),
            false,
        );

        let mut unrestricted_rooted_input = planner_input.clone();
        unrestricted_rooted_input.runtime_capabilities = apply_runtime_capability_availability(
            planner_input.runtime_capabilities.clone(),
            Some(&rooted_observation),
            false,
        );

        assert!(rooted_observation.root_shell);
        assert_eq!(
            rooted_observation.root_shell_route,
            Some(crate::planner::RootShellRoute::SuZero)
        );
        assert!(!restricted_rooted_input.runtime_capabilities.root_shell);
        assert!(!restricted_rooted_input.runtime_capabilities.app_data_write);
        assert!(unrestricted_rooted_input.runtime_capabilities.root_shell);
        assert!(
            unrestricted_rooted_input
                .runtime_capabilities
                .app_data_write
        );
        assert_eq!(
            restricted_rooted_input.runtime_capabilities,
            ordinary_unrooted_input.runtime_capabilities
        );

        let restricted_result =
            crate::planner_tests::planning_result_value(restricted_rooted_input);
        let unrooted_result = crate::planner_tests::planning_result_value(ordinary_unrooted_input);
        let unrestricted_rooted_result =
            crate::planner_tests::planning_result_value(unrestricted_rooted_input);
        assert_eq!(
            restricted_result["status"], "success",
            "{restricted_result:#}"
        );
        assert_eq!(unrooted_result["status"], "success", "{unrooted_result:#}");
        assert_eq!(
            unrestricted_rooted_result["status"], "success",
            "{unrestricted_rooted_result:#}"
        );

        let step_ids = |result: &serde_json::Value| {
            result["execution_plan"]["steps"]
                .as_array()
                .expect("successful plan should contain steps")
                .iter()
                .map(|step| {
                    step["id"]
                        .as_str()
                        .expect("step id should be a string")
                        .to_string()
                })
                .collect::<Vec<_>>()
        };
        let restricted_ids = step_ids(&restricted_result);
        let unrooted_ids = step_ids(&unrooted_result);
        let unrestricted_rooted_ids = step_ids(&unrestricted_rooted_result);

        assert_eq!(restricted_ids, unrooted_ids);
        assert_eq!(restricted_ids, unrestricted_rooted_ids);
    }

    #[test]
    fn restricted_planning_preserves_unavailable_konkr_capability_defaults() {
        let mut planner_input = crate::planner_tests::repo_device_plan_planner_input_with_bindings(
            "konkr.pocket_advance.base",
            &[],
        );
        planner_input.selected_recipe_refs = vec!["app.retroarch.provision".to_string()];
        planner_input.device_context.android_api_level = Some(31);

        let rooted_observation = RuntimeCapabilityAvailability {
            root_shell: true,
            app_data_write: true,
            root_shell_route: Some(crate::planner::RootShellRoute::SuZero),
        };
        let unrestricted_capabilities = apply_runtime_capability_availability(
            planner_input.runtime_capabilities.clone(),
            Some(&rooted_observation),
            false,
        );
        let restricted_capabilities = apply_runtime_capability_availability(
            planner_input.runtime_capabilities.clone(),
            Some(&rooted_observation),
            true,
        );
        assert!(!unrestricted_capabilities.apk_install);
        assert!(!restricted_capabilities.apk_install);
        assert_eq!(
            unrestricted_capabilities.apk_install,
            restricted_capabilities.apk_install
        );

        let mut unrestricted_input = planner_input.clone();
        unrestricted_input.runtime_capabilities = unrestricted_capabilities;
        let mut restricted_input = planner_input;
        restricted_input.runtime_capabilities = restricted_capabilities;
        let unrestricted_result = crate::planner_tests::planning_result_value(unrestricted_input);
        let restricted_result = crate::planner_tests::planning_result_value(restricted_input);

        assert_eq!(
            unrestricted_result["status"], "error",
            "{unrestricted_result:#}"
        );
        assert_eq!(
            restricted_result["status"], "error",
            "{restricted_result:#}"
        );
        assert!(unrestricted_result["execution_plan"].is_null());
        assert!(restricted_result["execution_plan"].is_null());
        assert_eq!(restricted_result["errors"], unrestricted_result["errors"]);
    }
}

#[cfg(test)]
#[path = "runtime_configuration_retroarch_config_write_tests.rs"]
mod config_write_tests;

/// Returns the existing generated RetroArch configuration plan for Engine tests.
#[cfg(test)]
pub(crate) fn test_generated_retroarch_config_plan() -> ExecutionPlan {
    config_write_tests::generated_create_plan()
}

/// Returns one prepared current-catalog RetroArch setup and its matching plan.
#[cfg(test)]
pub(crate) fn test_prepared_retroarch_apply_context() -> (
    PreparedConfiguration,
    CurrentProfileConfirmation,
    ExecutionPlan,
) {
    test_prepared_retroarch_apply_context_for("app.retroarch.provision", None)
}

/// Returns one prepared configuration-only RetroArch setup and its matching plan.
#[cfg(all(test, unix))]
pub(crate) fn test_prepared_retroarch_configure_apply_context() -> (
    PreparedConfiguration,
    CurrentProfileConfirmation,
    ExecutionPlan,
) {
    test_prepared_retroarch_apply_context_for("app.retroarch.configure", None)
}

#[cfg(test)]
fn test_prepared_retroarch_apply_context_for(
    recipe_id: &str,
    catalog_root: Option<&std::path::Path>,
) -> (
    PreparedConfiguration,
    CurrentProfileConfirmation,
    ExecutionPlan,
) {
    let mut bindings = OrderedMap::new();
    bindings.insert(
        format!("{recipe_id}/retroarch_cfg_source"),
        serde_json::json!("managed"),
    );
    let mut request = config_write_tests::plan_request(bindings);
    if let Some(catalog_root) = catalog_root {
        request.catalog = CatalogSnapshot::legacy_local(catalog_root)
            .expect("the test catalog root should resolve");
    }
    request.selected_recipes = Some(vec![recipe_id.to_owned()]);
    request.device_context = Some(DeviceContextOverride {
        android_api_level: Some(34),
        ..Default::default()
    });
    request.target_device = Some(crate::planner::TargetDeviceBinding {
        serial: "configuration-apply-test-device".to_owned(),
        manufacturer: Some("AYANEO".to_owned()),
        model: Some("KONKR Pocket FIT".to_owned()),
        android_api_level: Some(34),
    });
    let initial = prepare_configuration_with_restriction(request.clone(), false)
        .expect("the current RetroArch catalog should prepare");
    let parts = initial
        .device_plan_parts
        .as_ref()
        .expect("the selected Device Plan should be admitted");
    let confirmation = CurrentProfileConfirmation {
        profile_id: parts.device_profile_ref.clone(),
        device_plan_id: parts.device_plan_ref.clone(),
        catalog: request.catalog.clone(),
        facts: crate::device_probe::DetectedDeviceFacts {
            serial: Some("configuration-apply-test-device".to_owned()),
            manufacturer: Some("AYANEO".to_owned()),
            brand: Some("AYANEO".to_owned()),
            model: Some("KONKR Pocket FIT".to_owned()),
            android_version: Some(14),
            android_api_level: Some(34),
            ..Default::default()
        },
    };
    let admitted = ConfirmedSavedCatalog::from_captured(
        crate::catalog_source::capture_saved_setup_catalog(request.catalog.root())
            .expect("the current RetroArch catalog should capture"),
    )
    .expect("the captured RetroArch catalog should be admitted");
    let saved = match config_write_tests::saved_configuration_source(
        recipe_id,
        "retroarch_cfg_source",
        serde_json::json!("managed"),
    ) {
        UserConfigurationSource::Inline(configuration) => *configuration,
        UserConfigurationSource::Reference(_) => {
            panic!("the host fixture must retain an inline saved setup")
        }
    };
    let prepared = prepare_confirmed_saved_configuration_from_catalog_with_templates(
        request,
        saved,
        &confirmation,
        &admitted,
        None,
        None,
        None,
    )
    .expect("the current saved setup should retain admitted App Definitions");
    let planned = plan_prepared_configuration_with_restriction(
        &prepared,
        false,
        false,
        None,
        Some(&confirmation),
        None,
    )
    .expect("the current prepared setup should plan");
    let mut plan = planned
        .plan
        .expect("the current RetroArch setup should produce a plan");
    plan.steps
        .retain(|step| step.id.ends_with("seed_retroarch_cfg"));
    assert_eq!(plan.steps.len(), 1);
    plan.steps[0].dependencies.clear();
    (prepared, confirmation, plan)
}
