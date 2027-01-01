//! Private storage and no-write reopening for reusable configuration inputs.
//!
//! Catalog templates stay owned by their catalog. User templates and saved
//! render output retain bounded bytes in the Engine state root. Each handoff
//! uses current profile, session, volume, and input bindings; library records
//! contain no saved device or session authority.

use std::fmt;
use std::fs;
#[cfg(unix)]
use std::io::Write;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::app_definition_persistence::{
    capture_opened_app_definition_file_bounded,
    capture_opened_app_definition_file_bounded_under_root,
};
use crate::authored_models::MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT;
use crate::catalog_source::{CapturedCatalog, CatalogSnapshot, CatalogSourceKind};
use crate::configuration_renderer::{
    render_recipe_configuration_with_capture,
    render_recipe_configuration_with_verified_input_capture, ConfigurationRenderRequest,
    RenderedConfiguration,
};
use crate::model::RecipeConfigurationBaseV1;
use crate::planner::{BindingSource, ResolvedInputBinding};
use crate::runtime_configuration::{ConfirmedExternalTemplateCapture, CurrentProfileConfirmation};

#[cfg(unix)]
const LIBRARY_DIRECTORY_NAME: &str = "configuration-library";
const ENTRY_METADATA_NAME: &str = "entry.json";
const ENTRY_SCHEMA_VERSION: u8 = 1;
const MAX_METADATA_BYTES: u64 = 64 * 1024;
const MAX_CATALOG_APP_DEFINITION_FILES: usize = 512;

#[cfg(unix)]
static NEXT_STAGING_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Stable content-derived identifier for one saved library item.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct LibraryEntryId(String);

impl LibraryEntryId {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn parse(value: &str) -> Result<Self, LibraryError> {
        if value.len() == 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            Ok(Self(value.to_owned()))
        } else {
            Err(LibraryError::InvalidEntryId)
        }
    }
}

/// The source class shown by a library listing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LibraryEntryKind {
    CatalogTemplate,
    UserTemplate,
    GeneratedConfiguration,
}

/// Safe metadata for listing a saved item without reading its configuration bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LibraryEntrySummary {
    pub id: LibraryEntryId,
    pub kind: LibraryEntryKind,
    pub app_id: String,
    pub configuration_id: String,
    pub template_id: Option<String>,
    pub content_sha256: String,
    pub byte_length: u64,
}

/// Stable error codes that never include a file path or configuration value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LibraryError {
    #[cfg(not(unix))]
    UnsupportedProtectedStorage,
    StorageUnavailable,
    InvalidEntryId,
    InvalidSourceIdentity,
    CatalogIdentityRequired,
    CatalogUnavailable,
    CatalogChanged,
    SourceMismatch,
    WrongOrigin,
    EntryCorrupt,
    EntryMissing,
    CaptureTooLarge,
    CurrentAuthorityInvalid,
    CurrentBindingInvalid,
    CurrentConfigurationInvalid,
}

impl LibraryError {
    pub(crate) fn code(self) -> &'static str {
        match self {
            #[cfg(not(unix))]
            Self::UnsupportedProtectedStorage => "library_protected_storage_unsupported",
            Self::StorageUnavailable => "library_storage_unavailable",
            Self::InvalidEntryId => "library_entry_id_invalid",
            Self::InvalidSourceIdentity => "library_source_identity_invalid",
            Self::CatalogIdentityRequired => "library_catalog_identity_required",
            Self::CatalogUnavailable => "library_catalog_unavailable",
            Self::CatalogChanged => "library_catalog_changed",
            Self::SourceMismatch => "library_source_mismatch",
            Self::WrongOrigin => "library_origin_mismatch",
            Self::EntryCorrupt => "library_entry_corrupt",
            Self::EntryMissing => "library_entry_missing",
            Self::CaptureTooLarge => "library_capture_too_large",
            Self::CurrentAuthorityInvalid => "library_current_authority_invalid",
            Self::CurrentBindingInvalid => "library_current_binding_invalid",
            Self::CurrentConfigurationInvalid => "library_current_configuration_invalid",
        }
    }
}

impl fmt::Display for LibraryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl std::error::Error for LibraryError {}

/// Library storage below one already resolved per-user Engine state root.
pub(crate) struct ConfigurationLibrary {
    root: PathBuf,
}

impl fmt::Debug for ConfigurationLibrary {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConfigurationLibrary")
            .field("root", &"[redacted]")
            .finish()
    }
}

impl ConfigurationLibrary {
    /// Open the library below the state root selected by the current Engine invocation.
    ///
    /// The module does not choose or create an Engine root. Unix uses a private
    /// `0700` directory and `0600` files. Platforms without that protection fail
    /// closed.
    pub(crate) fn open(engine_state_root: &Path) -> Result<Self, LibraryError> {
        #[cfg(unix)]
        {
            if !engine_state_root.is_absolute() || !is_real_directory(engine_state_root) {
                return Err(LibraryError::StorageUnavailable);
            }
            let root = engine_state_root.join(LIBRARY_DIRECTORY_NAME);
            ensure_private_directory(&root)?;
            Ok(Self { root })
        }
        #[cfg(not(unix))]
        {
            let _ = engine_state_root;
            Err(LibraryError::UnsupportedProtectedStorage)
        }
    }

    /// Inspection must never create a directory or repair its permissions.
    pub(crate) fn open_existing(engine_state_root: &Path) -> Result<Self, LibraryError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let root = engine_state_root.join(LIBRARY_DIRECTORY_NAME);
            let metadata =
                fs::symlink_metadata(&root).map_err(|_| LibraryError::StorageUnavailable)?;
            if !engine_state_root.is_absolute()
                || !is_real_directory(engine_state_root)
                || !metadata.is_dir()
                || metadata.permissions().mode() & 0o777 != 0o700
            {
                return Err(LibraryError::StorageUnavailable);
            }
            Ok(Self { root })
        }
        #[cfg(not(unix))]
        Self::open(engine_state_root)
    }

    /// List source identity and content digests without exposing stored bytes or paths.
    pub(crate) fn list(&self) -> Result<Vec<LibraryEntrySummary>, LibraryError> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(&self.root).map_err(|_| LibraryError::StorageUnavailable)? {
            let entry = entry.map_err(|_| LibraryError::StorageUnavailable)?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                return Err(LibraryError::EntryCorrupt);
            };
            if name.starts_with(".staging-") {
                continue;
            }
            let id = LibraryEntryId::parse(name)?;
            let record = self.read_record(&id)?;
            entries.push(record.summary());
        }
        entries.sort_by(|left, right| left.id.0.cmp(&right.id.0));
        Ok(entries)
    }

    /// Import a catalog-owned template by catalog identity and app-owned template identity.
    ///
    /// Catalog bytes remain in the catalog. Reopening requires the same source,
    /// catalog content, app, configuration, and template, then reads the current
    /// bounded template bytes for the no-write render.
    pub(crate) fn import_catalog_template(
        &self,
        snapshot: &CatalogSnapshot,
        app_id: &str,
        configuration_id: &str,
        template_id: &str,
        admitted: &CapturedCatalog,
    ) -> Result<LibraryEntryId, LibraryError> {
        validate_id(app_id)?;
        validate_id(configuration_id)?;
        validate_id(template_id)?;
        let (catalog, template_path, bytes) = capture_catalog_template(
            snapshot,
            app_id,
            configuration_id,
            template_id,
            Some(admitted),
        )?;
        let content_sha256 = digest(&bytes);
        let origin = StoredOrigin {
            kind: LibraryEntryKind::CatalogTemplate,
            app_id: app_id.to_owned(),
            configuration_id: configuration_id.to_owned(),
            template_id: Some(template_id.to_owned()),
            template_path: Some(template_path),
            catalog: Some(catalog),
            generated: None,
            extension: None,
        };
        self.save_record(origin, &content_sha256, bytes.len() as u64, None)
    }

    /// Import exact bytes from a user-selected template and discard its source path.
    pub(crate) fn import_user_template(
        &self,
        source_path: &Path,
        app_id: &str,
        configuration_id: &str,
    ) -> Result<LibraryEntryId, LibraryError> {
        validate_id(app_id)?;
        validate_id(configuration_id)?;
        let opened = capture_opened_app_definition_file_bounded(
            source_path,
            MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT,
        )
        .map_err(|error| {
            if error.code == "app_definition_file_too_large" {
                LibraryError::CaptureTooLarge
            } else {
                LibraryError::SourceMismatch
            }
        })?;
        let bytes = opened.raw_bytes();
        if bytes.len() > MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT {
            return Err(LibraryError::CaptureTooLarge);
        }
        let origin = StoredOrigin {
            kind: LibraryEntryKind::UserTemplate,
            app_id: app_id.to_owned(),
            configuration_id: configuration_id.to_owned(),
            template_id: None,
            template_path: None,
            catalog: None,
            generated: None,
            extension: safe_extension(source_path),
        };
        self.save_record(origin, &digest(bytes), bytes.len() as u64, Some(bytes))
    }

    /// Save exact rendered bytes with their whole-content identity and safe source provenance.
    pub(crate) fn save_generated_configuration(
        &self,
        handoff: &ConfigurationLibraryHandoff,
    ) -> Result<LibraryEntryId, LibraryError> {
        let rendered = &handoff.rendered;
        let bytes = rendered.bytes();
        if bytes.len() > MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT {
            return Err(LibraryError::CaptureTooLarge);
        }
        let content_sha256 = digest(bytes);
        if rendered.sha256() != content_sha256 {
            return Err(LibraryError::EntryCorrupt);
        }
        let provenance = StoredRenderProvenance::from_rendered(rendered, &handoff.source)?;
        let extension = safe_extension(Path::new(&rendered.provenance().target.path));
        let origin = StoredOrigin {
            kind: LibraryEntryKind::GeneratedConfiguration,
            app_id: provenance.app_id.clone(),
            configuration_id: provenance.configuration_id.clone(),
            template_id: None,
            template_path: None,
            catalog: None,
            generated: Some(provenance),
            extension,
        };
        self.save_record(origin, &content_sha256, bytes.len() as u64, Some(bytes))
    }

    /// Reopen a catalog-owned item only when its original source and content still match.
    fn reopen_catalog_template(
        &self,
        id: &LibraryEntryId,
        current_catalog: &CatalogSnapshot,
    ) -> Result<ReopenedLibraryEntry, LibraryError> {
        let record = self.read_record(id)?;
        if record.origin.kind != LibraryEntryKind::CatalogTemplate {
            return Err(LibraryError::WrongOrigin);
        }
        let (catalog, template_path, bytes) = capture_catalog_template(
            current_catalog,
            &record.origin.app_id,
            &record.origin.configuration_id,
            record
                .origin
                .template_id
                .as_deref()
                .ok_or(LibraryError::EntryCorrupt)?,
            None,
        )?;
        if record.origin.catalog.as_ref() != Some(&catalog)
            || record.origin.template_path.as_deref() != Some(template_path.as_str())
            || record.content_sha256 != digest(&bytes)
            || record.byte_length != bytes.len() as u64
        {
            return Err(LibraryError::CatalogChanged);
        }
        Ok(ReopenedLibraryEntry {
            id: id.clone(),
            kind: record.origin.kind,
            app_id: record.origin.app_id,
            configuration_id: record.origin.configuration_id,
            template_id: record.origin.template_id,
            content_sha256: record.content_sha256,
            bytes,
            payload_path: None,
        })
    }

    fn reopen_catalog_source(
        current_catalog: &CatalogSnapshot,
        expected_catalog: &StoredCatalogIdentity,
        app_id: &str,
        configuration_id: &str,
        template_id: &str,
        expected_template_path: &str,
        expected_content_sha256: &str,
    ) -> Result<Vec<u8>, LibraryError> {
        let (catalog, template_path, bytes) =
            capture_catalog_template(current_catalog, app_id, configuration_id, template_id, None)?;
        if &catalog != expected_catalog
            || template_path != expected_template_path
            || digest(&bytes) != expected_content_sha256
        {
            return Err(LibraryError::CatalogChanged);
        }
        Ok(bytes)
    }

    /// Reopen captured user or generated bytes for one current app configuration.
    fn reopen_external_input(
        &self,
        id: &LibraryEntryId,
        app_id: &str,
        configuration_id: &str,
    ) -> Result<ReopenedLibraryEntry, LibraryError> {
        let record = self.read_record(id)?;
        if !matches!(
            record.origin.kind,
            LibraryEntryKind::UserTemplate | LibraryEntryKind::GeneratedConfiguration
        ) {
            return Err(LibraryError::WrongOrigin);
        }
        if record.origin.app_id != app_id || record.origin.configuration_id != configuration_id {
            return Err(LibraryError::SourceMismatch);
        }
        let bytes = self.read_payload(&record)?;
        let payload_path = self.payload_path(id, record.origin.extension.as_deref());
        Ok(ReopenedLibraryEntry {
            id: id.clone(),
            kind: record.origin.kind,
            app_id: record.origin.app_id,
            configuration_id: record.origin.configuration_id,
            template_id: None,
            content_sha256: record.content_sha256,
            bytes,
            payload_path: Some(payload_path),
        })
    }

    fn source_for_recipe(
        &self,
        id: &LibraryEntryId,
        snapshot: &CatalogSnapshot,
        recipe_config: &crate::model::RecipeConfigurationV1,
    ) -> Result<StoredRenderSource, LibraryError> {
        let app_id = &recipe_config.app_ref;
        let configuration_id = &recipe_config.configuration;
        let record = self.read_record(id)?;
        if record.origin.app_id != *app_id || record.origin.configuration_id != *configuration_id {
            return Err(LibraryError::SourceMismatch);
        }
        let source = match record.origin.kind {
            LibraryEntryKind::GeneratedConfiguration => {
                self.read_payload(&record)?;
                record
                    .origin
                    .generated
                    .as_ref()
                    .ok_or(LibraryError::EntryCorrupt)?
                    .source
                    .clone()
            }
            LibraryEntryKind::CatalogTemplate => {
                let template_id = record
                    .origin
                    .template_id
                    .as_deref()
                    .ok_or(LibraryError::EntryCorrupt)?;
                if !matches!(&recipe_config.base, RecipeConfigurationBaseV1::Template(id) if id == template_id)
                {
                    return Err(LibraryError::SourceMismatch);
                }
                let opened = self.reopen_catalog_template(id, snapshot)?;
                StoredRenderSource::CatalogTemplate {
                    catalog: record.origin.catalog.ok_or(LibraryError::EntryCorrupt)?,
                    template_id: template_id.to_owned(),
                    template_path: record
                        .origin
                        .template_path
                        .ok_or(LibraryError::EntryCorrupt)?,
                    content_sha256: opened.content_sha256,
                }
            }
            LibraryEntryKind::UserTemplate => {
                let RecipeConfigurationBaseV1::Input(input_id) = &recipe_config.base else {
                    return Err(LibraryError::SourceMismatch);
                };
                let opened =
                    self.reopen_external_input(id, app_id, &recipe_config.configuration)?;
                StoredRenderSource::UserTemplate {
                    entry_id: id.0.clone(),
                    input_id: input_id.clone(),
                    content_sha256: opened.content_sha256,
                }
            }
        };

        Ok(source)
    }

    /// Resolve the original template before setup preparation reads any file input.
    /// Generated payloads are verified separately and never become template bytes.
    pub(crate) fn verified_template_input(
        &self,
        id: &LibraryEntryId,
        snapshot: &CatalogSnapshot,
        admitted: &CapturedCatalog,
        config: &crate::model::RecipeConfigurationV1,
    ) -> Result<Option<(PathBuf, String)>, LibraryError> {
        match self.source_for_recipe(id, snapshot, config)? {
            StoredRenderSource::CatalogTemplate {
                catalog,
                template_id,
                template_path,
                content_sha256,
            } => {
                if config.base != RecipeConfigurationBaseV1::Template(template_id.clone()) {
                    return Err(LibraryError::SourceMismatch);
                }
                let bytes = Self::reopen_catalog_source(
                    snapshot,
                    &catalog,
                    &config.app_ref,
                    &config.configuration,
                    &template_id,
                    &template_path,
                    &content_sha256,
                )?;
                if admitted
                    .template_file(&format!("apps/{template_path}"))
                    .map(|file| file.bytes())
                    != Some(bytes.as_slice())
                {
                    return Err(LibraryError::CatalogChanged);
                }
                Ok(None)
            }
            StoredRenderSource::UserTemplate {
                entry_id,
                input_id,
                content_sha256,
            } => {
                if config.base != RecipeConfigurationBaseV1::Input(input_id) {
                    return Err(LibraryError::SourceMismatch);
                }
                let opened = self.reopen_external_input(
                    &LibraryEntryId::parse(&entry_id)?,
                    &config.app_ref,
                    &config.configuration,
                )?;
                if opened.kind != LibraryEntryKind::UserTemplate
                    || opened.content_sha256 != content_sha256
                {
                    return Err(LibraryError::SourceMismatch);
                }
                opened
                    .payload_path
                    .map(|path| Some((path, content_sha256)))
                    .ok_or(LibraryError::EntryCorrupt)
            }
        }
    }

    /// Render one library item with the supplied current confirmation and current bindings.
    ///
    /// This method produces an in-memory renderer result. It does not publish a
    /// file or perform a device operation.
    pub(crate) fn render_handoff(
        &self,
        id: &LibraryEntryId,
        confirmation: &CurrentProfileConfirmation,
        request: ConfigurationRenderRequest<'_>,
    ) -> Result<ConfigurationLibraryHandoff, LibraryError> {
        self.render_handoff_with_verified_template(id, confirmation, request, None)
    }

    /// Renders a library item with an optional verified protected template capture.
    pub(crate) fn render_handoff_with_verified_template(
        &self,
        id: &LibraryEntryId,
        confirmation: &CurrentProfileConfirmation,
        request: ConfigurationRenderRequest<'_>,
        verified_library_template: Option<&ConfirmedExternalTemplateCapture>,
    ) -> Result<ConfigurationLibraryHandoff, LibraryError> {
        validate_current_context(confirmation, &request)?;
        let recipe_config = request
            .recipe
            .config
            .as_ref()
            .ok_or(LibraryError::CurrentConfigurationInvalid)?;
        let app_id = request.app.id.clone();
        let (current_app, _, _) = capture_catalog_app_definition(&confirmation.catalog, &app_id)?;
        if &current_app != request.app {
            return Err(LibraryError::CatalogChanged);
        }
        let source = self.source_for_recipe(id, &confirmation.catalog, recipe_config)?;
        if verified_library_template.is_some()
            && !matches!(&source, StoredRenderSource::UserTemplate { .. })
        {
            return Err(LibraryError::SourceMismatch);
        }

        let (rendered, source_kind) = match &source {
            StoredRenderSource::CatalogTemplate {
                catalog,
                template_id,
                template_path,
                content_sha256,
            } => {
                if !matches!(&recipe_config.base, RecipeConfigurationBaseV1::Template(id) if id == template_id)
                {
                    return Err(LibraryError::SourceMismatch);
                }
                let opened_bytes = Self::reopen_catalog_source(
                    &confirmation.catalog,
                    catalog,
                    &app_id,
                    &recipe_config.configuration,
                    template_id,
                    template_path,
                    content_sha256,
                )?;
                let rendered =
                    render_recipe_configuration_with_capture(request, Some(&opened_bytes))
                        .map_err(|_| LibraryError::CurrentConfigurationInvalid)?;
                let after = Self::reopen_catalog_source(
                    &confirmation.catalog,
                    catalog,
                    &app_id,
                    &recipe_config.configuration,
                    template_id,
                    template_path,
                    content_sha256,
                )?;
                if opened_bytes != after {
                    return Err(LibraryError::CatalogChanged);
                }
                (rendered, LibraryEntryKind::CatalogTemplate)
            }
            StoredRenderSource::UserTemplate {
                entry_id,
                input_id,
                content_sha256,
            } => {
                let RecipeConfigurationBaseV1::Input(current_input_id) = &recipe_config.base else {
                    return Err(LibraryError::SourceMismatch);
                };
                if current_input_id != input_id {
                    return Err(LibraryError::SourceMismatch);
                }
                let source_id = LibraryEntryId::parse(entry_id)?;
                let opened = self.reopen_external_input(
                    &source_id,
                    &request.app.id,
                    &recipe_config.configuration,
                )?;
                if opened.kind != LibraryEntryKind::UserTemplate
                    || &opened.content_sha256 != content_sha256
                {
                    return Err(LibraryError::SourceMismatch);
                }
                let payload_path = opened
                    .payload_path
                    .as_ref()
                    .ok_or(LibraryError::EntryCorrupt)?;
                let verified_input = match verified_library_template {
                    Some(capture)
                        if capture.is_verified_library_payload()
                            && capture.recipe_id == request.recipe.id
                            && capture.input_id == *current_input_id
                            && capture.original_path == *payload_path
                            && capture.opened.raw_bytes() == opened.bytes.as_slice()
                            && digest(capture.opened.raw_bytes()) == *content_sha256 =>
                    {
                        Some(current_input_id.as_str())
                    }
                    Some(_) => return Err(LibraryError::SourceMismatch),
                    None => None,
                };
                let mut inputs = request.inputs.to_vec();
                let matching = inputs
                    .iter_mut()
                    .filter(|binding| {
                        binding.recipe_id == request.recipe.id
                            && binding.input_id == *current_input_id
                    })
                    .collect::<Vec<_>>();
                if matching.len() > 1 {
                    return Err(LibraryError::CurrentBindingInvalid);
                }
                if let Some(binding) = matching.into_iter().next() {
                    binding.value = Some(serde_json::Value::String(
                        payload_path.to_string_lossy().into_owned(),
                    ));
                    binding.source = Some(BindingSource::UserConfiguration);
                } else {
                    let declaration = request
                        .recipe
                        .inputs
                        .get(current_input_id)
                        .ok_or(LibraryError::CurrentBindingInvalid)?;
                    inputs.push(ResolvedInputBinding {
                        key: format!("{}/{}", request.recipe.id, current_input_id),
                        recipe_id: request.recipe.id.clone(),
                        input_id: current_input_id.clone(),
                        type_name: declaration.type_name.clone(),
                        value: Some(serde_json::Value::String(
                            payload_path.to_string_lossy().into_owned(),
                        )),
                        source: Some(BindingSource::UserConfiguration),
                    });
                }
                if recipe_config
                    .variables
                    .values()
                    .any(|variable_input| variable_input == current_input_id)
                {
                    return Err(LibraryError::CurrentBindingInvalid);
                }
                let render_request = ConfigurationRenderRequest {
                    app: request.app,
                    recipe: request.recipe,
                    authored_root: request.authored_root,
                    inputs: &inputs,
                    authority: request.authority,
                    setup_locations: request.setup_locations,
                    resolved_resets: request.resolved_resets,
                };
                let rendered = match verified_input {
                    Some(input_id) => render_recipe_configuration_with_verified_input_capture(
                        render_request,
                        &opened.bytes,
                        input_id,
                    ),
                    None => render_recipe_configuration_with_capture(
                        render_request,
                        Some(&opened.bytes),
                    ),
                }
                .map_err(|_| LibraryError::CurrentConfigurationInvalid)?;
                let (current_app_after_render, _, _) =
                    capture_catalog_app_definition(&confirmation.catalog, &app_id)?;
                if &current_app_after_render != request.app {
                    return Err(LibraryError::CatalogChanged);
                }
                let after = self.reopen_external_input(
                    &source_id,
                    &request.app.id,
                    &recipe_config.configuration,
                )?;
                if opened.content_sha256 != after.content_sha256 || opened.bytes != after.bytes {
                    return Err(LibraryError::EntryCorrupt);
                }
                (rendered, LibraryEntryKind::UserTemplate)
            }
        };

        Ok(ConfigurationLibraryHandoff {
            entry_id: id.clone(),
            source_kind,
            source,
            rendered,
        })
    }

    fn save_record(
        &self,
        origin: StoredOrigin,
        content_sha256: &str,
        byte_length: u64,
        payload: Option<&[u8]>,
    ) -> Result<LibraryEntryId, LibraryError> {
        origin.validate()?;
        if byte_length > MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT as u64 {
            return Err(LibraryError::CaptureTooLarge);
        }
        if payload.is_some_and(|bytes| bytes.len() as u64 != byte_length)
            || payload.is_some_and(|bytes| digest(bytes) != content_sha256)
            || !is_digest(content_sha256)
        {
            return Err(LibraryError::EntryCorrupt);
        }
        let identity = EntryIdentity {
            version: ENTRY_SCHEMA_VERSION,
            origin: origin.clone(),
            content_sha256: content_sha256.to_owned(),
            byte_length,
        };
        let identity_bytes =
            serde_json::to_vec(&identity).map_err(|_| LibraryError::EntryCorrupt)?;
        let id = LibraryEntryId(digest(&identity_bytes));
        let record = StoredRecord {
            version: ENTRY_SCHEMA_VERSION,
            id: id.0.clone(),
            origin,
            content_sha256: content_sha256.to_owned(),
            byte_length,
        };

        #[cfg(unix)]
        {
            self.write_record(&record, payload)?;
            Ok(id)
        }
        #[cfg(not(unix))]
        {
            let _ = (record, payload);
            Err(LibraryError::UnsupportedProtectedStorage)
        }
    }

    fn read_record(&self, id: &LibraryEntryId) -> Result<StoredRecord, LibraryError> {
        let entry_directory = self.root.join(id.as_str());
        if !is_real_directory(&entry_directory) {
            return Err(LibraryError::EntryMissing);
        }
        let metadata_path = entry_directory.join(ENTRY_METADATA_NAME);
        let metadata =
            fs::symlink_metadata(&metadata_path).map_err(|_| LibraryError::EntryMissing)?;
        if !metadata.file_type().is_file() || metadata.len() > MAX_METADATA_BYTES {
            return Err(LibraryError::EntryCorrupt);
        }
        let bytes = read_bounded(&metadata_path, MAX_METADATA_BYTES)
            .map_err(|_| LibraryError::EntryCorrupt)?;
        let record: StoredRecord =
            serde_json::from_slice(&bytes).map_err(|_| LibraryError::EntryCorrupt)?;
        record.validate(id)?;
        Ok(record)
    }

    fn read_payload(&self, record: &StoredRecord) -> Result<Vec<u8>, LibraryError> {
        let path = self.payload_path(
            &LibraryEntryId(record.id.clone()),
            record.origin.extension.as_deref(),
        );
        let bytes = read_bounded(&path, MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT as u64)
            .map_err(|_| LibraryError::EntryCorrupt)?;
        if bytes.len() as u64 != record.byte_length || digest(&bytes) != record.content_sha256 {
            return Err(LibraryError::EntryCorrupt);
        }
        Ok(bytes)
    }

    fn payload_path(&self, id: &LibraryEntryId, extension: Option<&str>) -> PathBuf {
        let name = match extension {
            Some(extension) => format!("payload.{extension}"),
            None => "payload".to_owned(),
        };
        self.root.join(id.as_str()).join(name)
    }

    #[cfg(unix)]
    fn write_record(
        &self,
        record: &StoredRecord,
        payload: Option<&[u8]>,
    ) -> Result<(), LibraryError> {
        let destination = self.root.join(&record.id);
        if fs::symlink_metadata(&destination).is_ok() {
            let existing = self.read_record(&LibraryEntryId(record.id.clone()))?;
            if existing != *record {
                return Err(LibraryError::EntryCorrupt);
            }
            if let Some(payload) = payload {
                if self.read_payload(&existing)? != payload {
                    return Err(LibraryError::EntryCorrupt);
                }
            }
            return Ok(());
        }

        let sequence = NEXT_STAGING_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let staging = self.root.join(format!(
            ".staging-{}-{}-{sequence}",
            record.id,
            std::process::id()
        ));
        create_private_directory(&staging).map_err(|_| LibraryError::StorageUnavailable)?;
        let result = (|| {
            let metadata = serde_json::to_vec(record).map_err(|_| LibraryError::EntryCorrupt)?;
            if metadata.len() as u64 > MAX_METADATA_BYTES {
                return Err(LibraryError::EntryCorrupt);
            }
            write_private_file(&staging.join(ENTRY_METADATA_NAME), &metadata)?;
            if let Some(payload) = payload {
                let payload_path = match record.origin.extension.as_deref() {
                    Some(extension) => staging.join(format!("payload.{extension}")),
                    None => staging.join("payload"),
                };
                write_private_file(&payload_path, payload)?;
            }
            sync_directory(&staging).map_err(|_| LibraryError::StorageUnavailable)?;
            let staged = read_bounded(&staging.join(ENTRY_METADATA_NAME), MAX_METADATA_BYTES)
                .map_err(|_| LibraryError::EntryCorrupt)?;
            let staged_record: StoredRecord =
                serde_json::from_slice(&staged).map_err(|_| LibraryError::EntryCorrupt)?;
            staged_record.validate(&LibraryEntryId(record.id.clone()))?;
            if staged_record != *record {
                return Err(LibraryError::EntryCorrupt);
            }
            if let Some(payload) = payload {
                let path = match record.origin.extension.as_deref() {
                    Some(extension) => staging.join(format!("payload.{extension}")),
                    None => staging.join("payload"),
                };
                let staged_payload =
                    read_bounded(&path, MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT as u64)
                        .map_err(|_| LibraryError::EntryCorrupt)?;
                if staged_payload != payload || digest(&staged_payload) != record.content_sha256 {
                    return Err(LibraryError::EntryCorrupt);
                }
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(&staging);
            return result;
        }
        match fs::rename(&staging, &destination) {
            Ok(()) => sync_directory(&self.root).map_err(|_| LibraryError::StorageUnavailable),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let _ = fs::remove_dir_all(&staging);
                let existing = self.read_record(&LibraryEntryId(record.id.clone()))?;
                if existing != *record {
                    return Err(LibraryError::EntryCorrupt);
                }
                if let Some(payload) = payload {
                    if self.read_payload(&existing)? != payload {
                        return Err(LibraryError::EntryCorrupt);
                    }
                }
                Ok(())
            }
            Err(_) => {
                let _ = fs::remove_dir_all(&staging);
                Err(LibraryError::StorageUnavailable)
            }
        }
    }
}

/// One reopened library payload. Debug output deliberately omits bytes and storage paths.
struct ReopenedLibraryEntry {
    pub id: LibraryEntryId,
    pub kind: LibraryEntryKind,
    pub app_id: String,
    pub configuration_id: String,
    pub template_id: Option<String>,
    pub content_sha256: String,
    pub bytes: Vec<u8>,
    payload_path: Option<PathBuf>,
}

impl fmt::Debug for ReopenedLibraryEntry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ReopenedLibraryEntry")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("app_id", &self.app_id)
            .field("configuration_id", &self.configuration_id)
            .field("template_id", &self.template_id)
            .field("content_sha256", &"[redacted]")
            .field("bytes", &"[redacted]")
            .field("payload_path", &"[redacted]")
            .finish()
    }
}

/// In-memory renderer output ready for the later composition and review adapter.
pub(crate) struct ConfigurationLibraryHandoff {
    entry_id: LibraryEntryId,
    source_kind: LibraryEntryKind,
    source: StoredRenderSource,
    rendered: RenderedConfiguration,
}

impl ConfigurationLibraryHandoff {
    pub(crate) fn entry_id(&self) -> &LibraryEntryId {
        &self.entry_id
    }

    pub(crate) fn source_kind(&self) -> LibraryEntryKind {
        self.source_kind
    }

    pub(crate) fn rendered(&self) -> &RenderedConfiguration {
        &self.rendered
    }
}

impl fmt::Debug for ConfigurationLibraryHandoff {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConfigurationLibraryHandoff")
            .field("entry_id", &self.entry_id)
            .field("source_kind", &self.source_kind)
            .field("source", &"[verified reference]")
            .field("rendered", &self.rendered)
            .finish()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct StoredRecord {
    version: u8,
    id: String,
    origin: StoredOrigin,
    content_sha256: String,
    byte_length: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct EntryIdentity {
    version: u8,
    origin: StoredOrigin,
    content_sha256: String,
    byte_length: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct StoredOrigin {
    kind: LibraryEntryKind,
    app_id: String,
    configuration_id: String,
    template_id: Option<String>,
    /// Catalog-relative authored path only; never an absolute source path.
    template_path: Option<String>,
    catalog: Option<StoredCatalogIdentity>,
    generated: Option<StoredRenderProvenance>,
    extension: Option<String>,
}

impl StoredOrigin {
    fn validate(&self) -> Result<(), LibraryError> {
        validate_id(&self.app_id)?;
        validate_id(&self.configuration_id)?;
        if self
            .extension
            .as_deref()
            .is_some_and(|value| !valid_extension(value))
        {
            return Err(LibraryError::EntryCorrupt);
        }
        match self.kind {
            LibraryEntryKind::CatalogTemplate => {
                let catalog = self.catalog.as_ref().ok_or(LibraryError::EntryCorrupt)?;
                validate_id(
                    self.template_id
                        .as_deref()
                        .ok_or(LibraryError::EntryCorrupt)?,
                )?;
                let path = self
                    .template_path
                    .as_deref()
                    .ok_or(LibraryError::EntryCorrupt)?;
                if !crate::authored_models::is_valid_app_configuration_template_path(
                    &self.app_id,
                    path,
                ) || self.generated.is_some()
                    || self.extension.is_some()
                    || !is_digest(&catalog.source_identity_sha256)
                    || catalog
                        .version_sha256
                        .as_deref()
                        .is_some_and(|version| !is_digest(version))
                    || catalog
                        .declared_content_digest_sha256
                        .as_deref()
                        .is_some_and(|digest| !is_digest(digest))
                    || !is_digest(&catalog.content_sha256)
                {
                    return Err(LibraryError::EntryCorrupt);
                }
            }
            LibraryEntryKind::UserTemplate => {
                if self.template_id.is_some()
                    || self.template_path.is_some()
                    || self.catalog.is_some()
                    || self.generated.is_some()
                {
                    return Err(LibraryError::EntryCorrupt);
                }
            }
            LibraryEntryKind::GeneratedConfiguration => {
                if self.template_id.is_some()
                    || self.template_path.is_some()
                    || self.catalog.is_some()
                {
                    return Err(LibraryError::EntryCorrupt);
                }
                let generated = self.generated.as_ref().ok_or(LibraryError::EntryCorrupt)?;
                generated.validate()?;
                if generated.app_id != self.app_id
                    || generated.configuration_id != self.configuration_id
                {
                    return Err(LibraryError::EntryCorrupt);
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct StoredCatalogIdentity {
    source_kind: CatalogSourceKind,
    /// A digest keeps catalog source labels and local paths out of the record.
    source_identity_sha256: String,
    /// A digest preserves version comparison without persisting source text.
    version_sha256: Option<String>,
    /// A trusted source-wide digest when the catalog resolver supplied one.
    declared_content_digest_sha256: Option<String>,
    /// A digest of the selected App Definition and template bytes.
    content_sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum StoredTemplateSourceKind {
    AppDefinition,
    RecipeInput,
}

/// Portable reference to the validated source used for one generated artifact.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum StoredRenderSource {
    CatalogTemplate {
        catalog: StoredCatalogIdentity,
        template_id: String,
        template_path: String,
        content_sha256: String,
    },
    UserTemplate {
        entry_id: String,
        input_id: String,
        content_sha256: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct StoredVariableProvenance {
    variable_id: String,
    input_id: String,
    variable_type: String,
    input_source: String,
    sensitive: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct StoredRenderProvenance {
    schema_version: u8,
    app_id: String,
    configuration_id: String,
    template_source_kind: StoredTemplateSourceKind,
    template_source_id: String,
    source: StoredRenderSource,
    format: String,
    variables: Vec<StoredVariableProvenance>,
}

impl StoredRenderProvenance {
    fn from_rendered(
        rendered: &RenderedConfiguration,
        source: &StoredRenderSource,
    ) -> Result<Self, LibraryError> {
        let provenance = rendered.provenance();
        let template_source_kind = match provenance.template_source.kind.as_str() {
            "app_definition" => StoredTemplateSourceKind::AppDefinition,
            "recipe_input" => StoredTemplateSourceKind::RecipeInput,
            _ => return Err(LibraryError::InvalidSourceIdentity),
        };
        if !matches!(provenance.format.as_str(), "json/v1" | "key_value/v1") {
            return Err(LibraryError::InvalidSourceIdentity);
        }
        validate_id(&provenance.app_id)?;
        validate_id(&provenance.configuration_id)?;
        validate_id(&provenance.template_source.id)?;
        match source {
            StoredRenderSource::CatalogTemplate {
                template_id,
                template_path,
                content_sha256,
                catalog,
            } => {
                if template_id != &provenance.template_source.id
                    || provenance.template_source.kind != "app_definition"
                    || !crate::authored_models::is_valid_app_configuration_template_path(
                        &provenance.app_id,
                        template_path,
                    )
                    || !is_digest(content_sha256)
                    || !is_digest(&catalog.source_identity_sha256)
                    || catalog
                        .version_sha256
                        .as_deref()
                        .is_some_and(|version| !is_digest(version))
                    || catalog
                        .declared_content_digest_sha256
                        .as_deref()
                        .is_some_and(|digest| !is_digest(digest))
                    || !is_digest(&catalog.content_sha256)
                {
                    return Err(LibraryError::InvalidSourceIdentity);
                }
            }
            StoredRenderSource::UserTemplate {
                entry_id,
                input_id,
                content_sha256,
            } => {
                LibraryEntryId::parse(entry_id)?;
                validate_id(input_id)?;
                if input_id != &provenance.template_source.id
                    || provenance.template_source.kind != "recipe_input"
                    || !is_digest(content_sha256)
                {
                    return Err(LibraryError::InvalidSourceIdentity);
                }
            }
        }
        let variables = provenance
            .variables
            .iter()
            .map(|variable| {
                validate_id(&variable.variable_id)?;
                validate_id(&variable.input_id)?;
                if !matches!(
                    variable.input_source.as_str(),
                    "explicit" | "user_configuration" | "device_plan" | "recipe_default"
                ) || !matches!(
                    variable.variable_type.as_str(),
                    "string" | "integer" | "number" | "boolean" | "device_path"
                ) {
                    return Err(LibraryError::InvalidSourceIdentity);
                }
                Ok(StoredVariableProvenance {
                    variable_id: variable.variable_id.clone(),
                    input_id: variable.input_id.clone(),
                    variable_type: variable.variable_type.clone(),
                    input_source: variable.input_source.clone(),
                    sensitive: variable.sensitive,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            schema_version: provenance.schema_version,
            app_id: provenance.app_id.clone(),
            configuration_id: provenance.configuration_id.clone(),
            template_source_kind,
            template_source_id: provenance.template_source.id.clone(),
            source: source.clone(),
            format: provenance.format.clone(),
            variables,
        })
    }

    fn validate(&self) -> Result<(), LibraryError> {
        validate_id(&self.app_id)?;
        validate_id(&self.configuration_id)?;
        validate_id(&self.template_source_id)?;
        match &self.source {
            StoredRenderSource::CatalogTemplate {
                catalog,
                template_id,
                template_path,
                content_sha256,
            } => {
                validate_id(template_id)?;
                if self.template_source_kind != StoredTemplateSourceKind::AppDefinition
                    || self.template_source_id != *template_id
                    || !crate::authored_models::is_valid_app_configuration_template_path(
                        &self.app_id,
                        template_path,
                    )
                    || !is_digest(content_sha256)
                    || !is_digest(&catalog.source_identity_sha256)
                    || catalog
                        .version_sha256
                        .as_deref()
                        .is_some_and(|version| !is_digest(version))
                    || catalog
                        .declared_content_digest_sha256
                        .as_deref()
                        .is_some_and(|digest| !is_digest(digest))
                    || !is_digest(&catalog.content_sha256)
                {
                    return Err(LibraryError::EntryCorrupt);
                }
            }
            StoredRenderSource::UserTemplate {
                entry_id,
                input_id,
                content_sha256,
            } => {
                LibraryEntryId::parse(entry_id).map_err(|_| LibraryError::EntryCorrupt)?;
                if self.template_source_kind != StoredTemplateSourceKind::RecipeInput
                    || self.template_source_id != *input_id
                    || !valid_id(input_id)
                    || !is_digest(content_sha256)
                {
                    return Err(LibraryError::EntryCorrupt);
                }
            }
        }
        if !matches!(self.format.as_str(), "json/v1" | "key_value/v1")
            || self.variables.iter().any(|variable| {
                !valid_id(&variable.variable_id)
                    || !valid_id(&variable.input_id)
                    || !matches!(
                        variable.input_source.as_str(),
                        "explicit" | "user_configuration" | "device_plan" | "recipe_default"
                    )
                    || !matches!(
                        variable.variable_type.as_str(),
                        "string" | "integer" | "number" | "boolean" | "device_path"
                    )
            })
        {
            return Err(LibraryError::EntryCorrupt);
        }
        Ok(())
    }
}

impl StoredRecord {
    fn validate(&self, expected_id: &LibraryEntryId) -> Result<(), LibraryError> {
        if self.version != ENTRY_SCHEMA_VERSION
            || self.id != expected_id.0
            || self.byte_length > MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT as u64
            || !is_digest(&self.content_sha256)
        {
            return Err(LibraryError::EntryCorrupt);
        }
        self.origin.validate()?;
        let identity = EntryIdentity {
            version: self.version,
            origin: self.origin.clone(),
            content_sha256: self.content_sha256.clone(),
            byte_length: self.byte_length,
        };
        let bytes = serde_json::to_vec(&identity).map_err(|_| LibraryError::EntryCorrupt)?;
        if digest(&bytes) != self.id {
            return Err(LibraryError::EntryCorrupt);
        }
        Ok(())
    }

    fn summary(&self) -> LibraryEntrySummary {
        LibraryEntrySummary {
            id: LibraryEntryId(self.id.clone()),
            kind: self.origin.kind,
            app_id: self.origin.app_id.clone(),
            configuration_id: self.origin.configuration_id.clone(),
            template_id: self.origin.template_id.clone(),
            content_sha256: self.content_sha256.clone(),
            byte_length: self.byte_length,
        }
    }
}

fn capture_catalog_template(
    snapshot: &CatalogSnapshot,
    app_id: &str,
    configuration_id: &str,
    template_id: &str,
    admission: Option<&CapturedCatalog>,
) -> Result<(StoredCatalogIdentity, String, Vec<u8>), LibraryError> {
    let identity = snapshot
        .identity()
        .ok_or(LibraryError::CatalogIdentityRequired)?;
    if identity.source_kind == CatalogSourceKind::CachedRemote {
        return Err(LibraryError::CatalogUnavailable);
    }
    let (app, app_definition_sha256, app_definition_path) =
        capture_catalog_app_definition(snapshot, app_id)?;
    let configuration = app
        .configurations
        .get(configuration_id)
        .ok_or(LibraryError::SourceMismatch)?;
    let template = configuration
        .templates
        .get(template_id)
        .ok_or(LibraryError::SourceMismatch)?;
    if !crate::authored_models::is_valid_app_configuration_template_path(app_id, &template.path) {
        return Err(LibraryError::SourceMismatch);
    }
    let template_path = template.path.clone();
    let bytes = capture_catalog_template_bytes(snapshot.root(), app_id, &template_path)?;
    // Import must bind the exact definition that declared this relative
    // path. Two different templates can have identical payloads.
    if let Some(admitted) = admission {
        let definition = admitted
            .files()
            .iter()
            .find(|file| file.relative_path() == app_definition_path)
            .ok_or(LibraryError::CatalogChanged)?;
        let retained = admitted
            .template_file(&format!("apps/{template_path}"))
            .ok_or(LibraryError::CatalogChanged)?;
        if admitted.root() != snapshot.root()
            || digest(definition.bytes()) != app_definition_sha256
            || retained.bytes() != bytes
        {
            return Err(LibraryError::CatalogChanged);
        }
    }
    let template_sha256 = digest(&bytes);
    let catalog_digest = digest(
        &serde_json::to_vec(&(
            app_definition_path,
            app_definition_sha256,
            &template_path,
            template_sha256,
        ))
        .map_err(|_| LibraryError::InvalidSourceIdentity)?,
    );
    let catalog_identity = StoredCatalogIdentity {
        source_kind: identity.source_kind,
        source_identity_sha256: digest(
            &serde_json::to_vec(&(identity.source_kind, &identity.source_id))
                .map_err(|_| LibraryError::InvalidSourceIdentity)?,
        ),
        version_sha256: identity
            .version
            .as_deref()
            .map(|version| digest(version.as_bytes())),
        declared_content_digest_sha256: match &identity.content_digest {
            Some(content_digest)
                if content_digest.algorithm == "sha256" && is_digest(&content_digest.value) =>
            {
                Some(content_digest.value.to_ascii_lowercase())
            }
            Some(_) => return Err(LibraryError::InvalidSourceIdentity),
            None => None,
        },
        content_sha256: catalog_digest,
    };
    Ok((catalog_identity, template_path, bytes))
}

fn capture_catalog_app_definition(
    snapshot: &CatalogSnapshot,
    app_id: &str,
) -> Result<(crate::authored_models::AppDefinitionV1, String, String), LibraryError> {
    let identity = snapshot
        .identity()
        .ok_or(LibraryError::CatalogIdentityRequired)?;
    if identity.source_kind == CatalogSourceKind::CachedRemote {
        return Err(LibraryError::CatalogUnavailable);
    }
    let apps_directory = snapshot.root().join("apps");
    let directory_metadata =
        fs::symlink_metadata(&apps_directory).map_err(|_| LibraryError::CatalogUnavailable)?;
    if directory_metadata.file_type().is_symlink() || !directory_metadata.is_dir() {
        return Err(LibraryError::CatalogUnavailable);
    }
    let mut app_definition_count = 0;
    let mut selected_app = None;
    for entry in fs::read_dir(&apps_directory).map_err(|_| LibraryError::CatalogUnavailable)? {
        let entry = entry.map_err(|_| LibraryError::CatalogUnavailable)?;
        let path = entry.path();
        let is_yaml = matches!(
            path.extension().and_then(|extension| extension.to_str()),
            Some("yaml" | "yml")
        );
        if !is_yaml {
            continue;
        }
        app_definition_count += 1;
        if app_definition_count > MAX_CATALOG_APP_DEFINITION_FILES {
            return Err(LibraryError::CatalogUnavailable);
        }
        let metadata = fs::symlink_metadata(&path).map_err(|_| LibraryError::CatalogUnavailable)?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(LibraryError::CatalogUnavailable);
        }
        let file_name = entry
            .file_name()
            .into_string()
            .map_err(|_| LibraryError::CatalogUnavailable)?;
        let app_definition_path = format!("apps/{file_name}");
        let opened = capture_opened_app_definition_file_bounded_under_root(
            snapshot.root(),
            &app_definition_path,
            MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT,
        )
        .map_err(map_capture_error)?;
        let source = std::str::from_utf8(opened.raw_bytes())
            .map_err(|_| LibraryError::CatalogUnavailable)?;
        let app = crate::authored_models::parse_app_definition_yaml(source)
            .map_err(|_| LibraryError::CatalogUnavailable)?;
        if app.id == app_id {
            if selected_app.is_some() {
                return Err(LibraryError::CatalogUnavailable);
            }
            selected_app = Some((app, digest(opened.raw_bytes()), app_definition_path));
        }
    }
    let (app, app_definition_sha256, app_definition_path) =
        selected_app.ok_or(LibraryError::SourceMismatch)?;
    Ok((app, app_definition_sha256, app_definition_path))
}

fn capture_catalog_template_bytes(
    catalog_root: &Path,
    app_id: &str,
    template_path: &str,
) -> Result<Vec<u8>, LibraryError> {
    if !crate::authored_models::is_valid_app_configuration_template_path(app_id, template_path) {
        return Err(LibraryError::SourceMismatch);
    }
    let opened = capture_opened_app_definition_file_bounded_under_root(
        catalog_root,
        Path::new("apps").join(template_path),
        MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT,
    )
    .map_err(map_capture_error)?;
    Ok(opened.raw_bytes().to_vec())
}

fn map_capture_error(
    error: crate::app_definition_persistence::AppDefinitionPersistenceError,
) -> LibraryError {
    if error.code == "app_definition_file_too_large" {
        LibraryError::CaptureTooLarge
    } else {
        LibraryError::CatalogUnavailable
    }
}

fn validate_current_context(
    confirmation: &CurrentProfileConfirmation,
    request: &ConfigurationRenderRequest<'_>,
) -> Result<(), LibraryError> {
    if confirmation.profile_id.trim().is_empty()
        || confirmation.device_plan_id.trim().is_empty()
        || confirmation.catalog.root() != request.authored_root
    {
        return Err(LibraryError::CurrentAuthorityInvalid);
    }
    let authority = request
        .authority
        .ok_or(LibraryError::CurrentAuthorityInvalid)?;
    if authority.device_plan != confirmation.device_plan_id || authority.session_epoch == 0 {
        return Err(LibraryError::CurrentAuthorityInvalid);
    }
    for location in request.setup_locations {
        location
            .binding
            .validate()
            .map_err(|_| LibraryError::CurrentBindingInvalid)?;
        if location.device_handle != authority.device_handle
            || location.binding.device_plan != authority.device_plan
            || location.binding.session_epoch != authority.session_epoch
        {
            return Err(LibraryError::CurrentAuthorityInvalid);
        }
    }
    Ok(())
}

fn validate_id(value: &str) -> Result<(), LibraryError> {
    if valid_id(value) {
        Ok(())
    } else {
        Err(LibraryError::InvalidSourceIdentity)
    }
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn valid_extension(value: &str) -> bool {
    !value.is_empty() && value.len() <= 16 && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn safe_extension(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|extension| extension.to_str())
        .filter(|extension| valid_extension(extension))
        .map(|extension| extension.to_ascii_lowercase())
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn is_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn is_real_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir())
}

fn read_bounded(path: &Path, maximum_bytes: u64) -> io::Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() || metadata.len() > maximum_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bounded file rejected",
        ));
    }
    let file = fs::File::open(path)?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    Read::take(file, maximum_bytes + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > maximum_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bounded file grew",
        ));
    }
    Ok(bytes)
}

#[cfg(unix)]
fn ensure_private_directory(path: &Path) -> Result<(), LibraryError> {
    use std::os::unix::fs::PermissionsExt;

    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() => {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))
                .map_err(|_| LibraryError::StorageUnavailable)?;
        }
        Ok(_) => return Err(LibraryError::StorageUnavailable),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            create_private_directory(path)?;
        }
        Err(_) => return Err(LibraryError::StorageUnavailable),
    }
    Ok(())
}

#[cfg(unix)]
fn create_private_directory(path: &Path) -> Result<(), LibraryError> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    builder
        .create(path)
        .map_err(|_| LibraryError::StorageUnavailable)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|_| LibraryError::StorageUnavailable)
}

#[cfg(unix)]
fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), LibraryError> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    let mut file = options
        .open(path)
        .map_err(|_| LibraryError::StorageUnavailable)?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|_| LibraryError::StorageUnavailable)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|_| LibraryError::StorageUnavailable)
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> io::Result<()> {
    fs::File::open(path)?.sync_all()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    use crate::authored_models::{parse_app_definition_yaml, TemplateVariableTypeV1};
    use crate::catalog_source::{CatalogIdentity, CatalogSource, LocalCatalogSource};
    use crate::configuration_renderer::{
        BindingSource, ConfigurationRenderRequest, CurrentSetupLocationBinding, RenderAuthority,
    };
    use crate::model::{InputDeclaration, InputValidation, OrderedMap};
    use crate::planner::ResolvedInputBinding;
    use crate::storage_targets::{StorageTargetBinding, StorageTargetVolumeKind};
    use serde_json::{json, Value};

    const APP_DEFINITION: &str = r#"schema_version: 1
kind: app_definition
id: example
name: Example
package_id: com.example.app
targets:
  settings:
    kind: file
    location: app_data
    path: files/settings.cfg
configurations:
  main:
    format: key_value/v1
    target: settings
    templates:
      default:
        path: example/default.cfg
        variables:
          driver: string
          destination: device_path
    managed_properties:
      driver:
        path: [driver]
        type: string
        validators:
          allowed_values: [fresh-driver, rebound-driver, sensitive-driver-value]
"#;

    struct Workspace {
        _directory: tempfile::TempDir,
        engine_root: PathBuf,
        catalog_root: PathBuf,
        catalog: CatalogSnapshot,
        admitted: CapturedCatalog,
    }

    impl Workspace {
        fn new(template: &[u8]) -> Self {
            let directory = tempfile::tempdir().expect("temporary configuration library");
            let engine_root = directory.path().join("engine-state");
            fs::create_dir_all(&engine_root).expect("Engine state root");
            let catalog_root = directory.path().join("catalog");
            for name in ["apps", "recipes", "device_profiles", "device_plans"] {
                fs::create_dir_all(catalog_root.join(name)).expect("catalog directory");
            }
            fs::create_dir_all(catalog_root.join("apps/example")).expect("app template directory");
            fs::write(catalog_root.join("apps/example.yaml"), APP_DEFINITION)
                .expect("App Definition");
            fs::write(catalog_root.join("apps/example/default.cfg"), template)
                .expect("App Configuration template");
            let catalog = LocalCatalogSource::new(
                &catalog_root,
                CatalogIdentity {
                    source_kind: CatalogSourceKind::LocalDirectory,
                    source_id: "test-catalog".into(),
                    version: Some("v1".into()),
                    cache_key: None,
                    content_digest: None,
                },
            )
            .resolve()
            .expect("catalog snapshot");
            Self {
                admitted: crate::catalog_source::capture_saved_setup_catalog(catalog.root())
                    .unwrap(),
                _directory: directory,
                engine_root,
                catalog_root,
                catalog,
            }
        }

        fn app(&self) -> crate::authored_models::AppDefinitionV1 {
            parse_app_definition_yaml(APP_DEFINITION).expect("valid test App Definition")
        }

        fn library(&self) -> ConfigurationLibrary {
            ConfigurationLibrary::open(&self.engine_root).expect("protected library")
        }
    }

    fn input(type_name: &str, required: bool, sensitive: bool) -> InputDeclaration {
        InputDeclaration {
            type_name: type_name.into(),
            role: "generic".into(),
            label: "Library test input".into(),
            description: None,
            required,
            multiple: false,
            validation: InputValidation {
                must_exist: false,
                allowed_extensions: Vec::new(),
                path_kind: None,
                allowed_prefixes: Vec::new(),
            },
            default: Value::Null,
            options: Vec::new(),
            sensitive,
            advanced: false,
            metadata: OrderedMap::new(),
        }
    }

    fn make_recipe(base: RecipeConfigurationBaseV1) -> crate::model::Recipe {
        let mut recipe = crate::yaml::load_recipe_from_bytes(
            include_bytes!("../fixtures/configuration_contracts/recipe-key-value.yaml"),
            Path::new("recipes/library-test.yaml"),
        )
        .expect("Recipe fixture");
        recipe
            .inputs
            .insert("driver_input".into(), input("string", true, true));
        recipe.inputs.insert(
            "location_input".into(),
            input("setup_location_ref", true, false),
        );
        let config = recipe.config.as_mut().expect("configuration fixture");
        config.app_ref = "example".into();
        config.configuration = "main".into();
        config.target = "settings".into();
        config.base = base;
        config.input_template_variables.clear();
        if matches!(&config.base, RecipeConfigurationBaseV1::Input(_)) {
            config.input_template_variables = [
                ("driver".into(), TemplateVariableTypeV1::String),
                ("destination".into(), TemplateVariableTypeV1::DevicePath),
            ]
            .into_iter()
            .collect();
        }
        config.variables = [
            ("driver".into(), "driver_input".into()),
            ("destination".into(), "location_input".into()),
        ]
        .into_iter()
        .collect();
        config.properties.clear();
        config.unmanaged_literals.clear();
        recipe
    }

    fn binding(
        recipe: &crate::model::Recipe,
        input_id: &str,
        type_name: &str,
        value: Value,
        source: BindingSource,
    ) -> ResolvedInputBinding {
        ResolvedInputBinding {
            key: format!("{}/{}", recipe.id, input_id),
            recipe_id: recipe.id.clone(),
            input_id: input_id.into(),
            type_name: type_name.into(),
            value: Some(value),
            source: Some(source),
        }
    }

    fn profile_confirmation(catalog: &CatalogSnapshot) -> CurrentProfileConfirmation {
        CurrentProfileConfirmation {
            profile_id: "profile.example".into(),
            device_plan_id: "plan.example".into(),
            catalog: catalog.clone(),
            facts: Default::default(),
        }
    }

    fn current_authority_and_location(
        session_epoch: u64,
        volume_root: &str,
        volume_kind: StorageTargetVolumeKind,
    ) -> (RenderAuthority, CurrentSetupLocationBinding) {
        let authority = RenderAuthority {
            device_handle: format!("session-{session_epoch}"),
            device_plan: "plan.example".into(),
            session_epoch,
        };
        let token = format!("{session_epoch:032x}");
        let location = CurrentSetupLocationBinding {
            device_handle: authority.device_handle.clone(),
            binding: StorageTargetBinding {
                id: "roms".into(),
                device_plan: authority.device_plan.clone(),
                session_epoch,
                name: "ROMs".into(),
                relative_path: "EmuChef/ROMs".into(),
                volume_handle: token.clone(),
                volume_kind,
                mount_root: volume_root.into(),
                volume_identity: token.clone(),
                volume_continuity: token.clone(),
                observation_token: token,
            },
        };
        (authority, location)
    }

    #[test]
    fn catalog_template_import_round_trips_only_under_its_original_source() {
        let workspace = Workspace::new(b"driver={{emuchef:driver}}\n");
        let library = workspace.library();
        let id = library
            .import_catalog_template(
                &workspace.catalog,
                "example",
                "main",
                "default",
                &workspace.admitted,
            )
            .expect("catalog template import");
        let reopened = library
            .reopen_catalog_template(&id, &workspace.catalog)
            .expect("catalog template reopen");
        assert_eq!(reopened.bytes, b"driver={{emuchef:driver}}\n");
        assert_eq!(reopened.kind, LibraryEntryKind::CatalogTemplate);
        assert_eq!(
            library
                .reopen_external_input(&id, "example", "main")
                .unwrap_err(),
            LibraryError::WrongOrigin
        );

        let other_source = LocalCatalogSource::new(
            &workspace.catalog_root,
            CatalogIdentity {
                source_kind: CatalogSourceKind::LocalDirectory,
                source_id: "other-catalog".into(),
                version: Some("v1".into()),
                cache_key: None,
                content_digest: None,
            },
        )
        .resolve()
        .expect("other catalog identity");
        assert_eq!(
            library
                .reopen_catalog_template(&id, &other_source)
                .unwrap_err(),
            LibraryError::CatalogChanged
        );

        fs::write(
            workspace.catalog_root.join("apps/example/default.cfg"),
            b"driver={{emuchef:changed}}\n",
        )
        .expect("change catalog bytes");
        assert_eq!(
            library
                .reopen_catalog_template(&id, &workspace.catalog)
                .unwrap_err(),
            LibraryError::CatalogChanged
        );
    }

    #[test]
    fn catalog_import_rejects_same_bytes_under_a_changed_definition_or_path() {
        let workspace = Workspace::new(b"driver={{emuchef:driver}}\n");
        let library = workspace.library();
        let apps = workspace.catalog_root.join("apps");
        fs::copy(
            apps.join("example/default.cfg"),
            apps.join("example/other.cfg"),
        )
        .unwrap();
        let admitted =
            crate::catalog_source::capture_saved_setup_catalog(workspace.catalog.root()).unwrap();
        for changed in [
            APP_DEFINITION.replace("name: Example", "name: Other"),
            APP_DEFINITION.replace("example/default.cfg", "example/other.cfg"),
        ] {
            fs::write(apps.join("example.yaml"), changed).unwrap();
            assert_eq!(
                library.import_catalog_template(
                    &workspace.catalog,
                    "example",
                    "main",
                    "default",
                    &admitted
                ),
                Err(LibraryError::CatalogChanged)
            );
            assert!(library.list().unwrap().is_empty());
        }
    }

    #[test]
    fn catalog_import_rejects_oversized_unrelated_app_definitions() {
        let workspace = Workspace::new(b"driver={{emuchef:driver}}\n");
        fs::write(
            workspace.catalog_root.join("apps/oversized.yaml"),
            vec![b'x'; MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT + 1],
        )
        .expect("oversized App Definition");
        let library = workspace.library();

        assert_eq!(
            library
                .import_catalog_template(
                    &workspace.catalog,
                    "example",
                    "main",
                    "default",
                    &workspace.admitted
                )
                .unwrap_err(),
            LibraryError::CaptureTooLarge
        );
    }

    #[test]
    fn user_template_capture_is_bounded_sanitized_and_detects_payload_changes() {
        let workspace = Workspace::new(b"unused\n");
        let library = workspace.library();
        let source_path = workspace._directory.path().join("selected-template.cfg");
        let source_bytes = b"driver={{emuchef:driver}}\ninstall_path={{emuchef:destination}}\n";
        fs::write(&source_path, source_bytes).expect("user template");
        let id = library
            .import_user_template(&source_path, "example", "main")
            .expect("capture user template");
        let reopened = library
            .reopen_external_input(&id, "example", "main")
            .expect("reopen captured user template");
        assert_eq!(reopened.bytes, source_bytes);
        assert_eq!(reopened.kind, LibraryEntryKind::UserTemplate);
        assert_eq!(
            library
                .reopen_external_input(&id, "different-app", "main")
                .unwrap_err(),
            LibraryError::SourceMismatch
        );
        assert_eq!(
            library
                .reopen_catalog_template(&id, &workspace.catalog)
                .unwrap_err(),
            LibraryError::WrongOrigin
        );

        let metadata_path = library.root.join(id.as_str()).join(ENTRY_METADATA_NAME);
        let metadata = fs::read_to_string(&metadata_path).expect("entry metadata");
        assert!(!metadata.contains(&source_path.to_string_lossy().to_string()));
        assert!(!metadata.contains("session_epoch"));
        assert!(!metadata.contains("mount_root"));

        let too_large = workspace._directory.path().join("too-large.cfg");
        fs::write(
            &too_large,
            vec![b'x'; MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT + 1],
        )
        .expect("large user template");
        assert_eq!(
            library
                .import_user_template(&too_large, "example", "main")
                .unwrap_err(),
            LibraryError::CaptureTooLarge
        );

        let payload_path = reopened.payload_path.as_ref().expect("stored payload path");
        fs::write(payload_path, b"changed after capture\n").expect("tamper payload");
        assert_eq!(
            library
                .reopen_external_input(&id, "example", "main")
                .unwrap_err(),
            LibraryError::EntryCorrupt
        );
    }

    #[test]
    fn reopened_user_template_uses_current_session_volume_and_variable_bindings() {
        let workspace = Workspace::new(b"driver={{emuchef:driver}}\n");
        let library = workspace.library();
        let source_path = workspace._directory.path().join("portable.cfg");
        fs::write(
            &source_path,
            b"driver={{emuchef:driver}}\ninstall_path={{emuchef:destination}}\n",
        )
        .expect("portable template");
        let id = library
            .import_user_template(&source_path, "example", "main")
            .expect("capture portable template");
        let listed = library.list().expect("list captured template");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, id);

        let app = workspace.app();
        let recipe = make_recipe(RecipeConfigurationBaseV1::Input("user_template".into()));
        let inputs = vec![
            binding(
                &recipe,
                "user_template",
                "file",
                json!(source_path.to_string_lossy().to_string()),
                BindingSource::Explicit,
            ),
            binding(
                &recipe,
                "driver_input",
                "string",
                json!("fresh-driver"),
                BindingSource::Explicit,
            ),
            binding(
                &recipe,
                "location_input",
                "setup_location_ref",
                json!("roms"),
                BindingSource::DevicePlan,
            ),
        ];
        let (authority, location) = current_authority_and_location(
            22,
            "/storage/SD-CARD",
            StorageTargetVolumeKind::RemovableSd,
        );
        let confirmation = profile_confirmation(&workspace.catalog);
        let resets = indexmap::IndexMap::new();
        let handoff = library
            .render_handoff(
                &id,
                &confirmation,
                ConfigurationRenderRequest {
                    app: &app,
                    recipe: &recipe,
                    authored_root: workspace.catalog.root(),
                    inputs: &inputs,
                    authority: Some(&authority),
                    setup_locations: std::slice::from_ref(&location),
                    resolved_resets: &resets,
                },
            )
            .expect("current no-write render handoff");

        assert_eq!(handoff.source_kind(), LibraryEntryKind::UserTemplate);
        assert_eq!(handoff.entry_id(), &id);
        assert_eq!(
            handoff.rendered().bytes(),
            b"driver=\"fresh-driver\"\ninstall_path=\"/storage/SD-CARD/EmuChef/ROMs\"\n"
        );
        assert!(!String::from_utf8_lossy(handoff.rendered().bytes())
            .contains(&source_path.display().to_string()));

        let saved_bytes = handoff.rendered().bytes().to_vec();
        let generated_id = library
            .save_generated_configuration(&handoff)
            .expect("save generated user-template result");
        let archived = library
            .reopen_external_input(&generated_id, "example", "main")
            .expect("generated archive remains reopenable");
        assert_eq!(archived.bytes, saved_bytes);

        let (next_authority, next_location) = current_authority_and_location(
            25,
            "/storage/NEW-CARD",
            StorageTargetVolumeKind::RemovableSd,
        );
        let mut rebound_inputs = inputs.clone();
        rebound_inputs
            .iter_mut()
            .find(|binding| binding.input_id == "driver_input")
            .expect("driver binding")
            .value = Some(json!("rebound-driver"));
        let rebound = library
            .render_handoff(
                &generated_id,
                &confirmation,
                ConfigurationRenderRequest {
                    app: &app,
                    recipe: &recipe,
                    authored_root: workspace.catalog.root(),
                    inputs: &rebound_inputs,
                    authority: Some(&next_authority),
                    setup_locations: std::slice::from_ref(&next_location),
                    resolved_resets: &resets,
                },
            )
            .expect("generated artifact re-renders from its captured user source");
        assert_eq!(
            rebound.rendered().bytes(),
            b"driver=\"rebound-driver\"\ninstall_path=\"/storage/NEW-CARD/EmuChef/ROMs\"\n"
        );

        let stale_location = CurrentSetupLocationBinding {
            binding: StorageTargetBinding {
                session_epoch: 24,
                ..next_location.binding.clone()
            },
            ..next_location.clone()
        };
        let stale_context = library.render_handoff(
            &generated_id,
            &confirmation,
            ConfigurationRenderRequest {
                app: &app,
                recipe: &recipe,
                authored_root: workspace.catalog.root(),
                inputs: &rebound_inputs,
                authority: Some(&next_authority),
                setup_locations: &[stale_location],
                resolved_resets: &resets,
            },
        );
        assert_eq!(
            stale_context.unwrap_err(),
            LibraryError::CurrentAuthorityInvalid
        );
        assert_eq!(rebound.source_kind(), LibraryEntryKind::UserTemplate);

        let wrong_source_recipe = make_recipe(RecipeConfigurationBaseV1::Input(
            "alternate_template".into(),
        ));
        let swapped = library.render_handoff(
            &generated_id,
            &confirmation,
            ConfigurationRenderRequest {
                app: &app,
                recipe: &wrong_source_recipe,
                authored_root: workspace.catalog.root(),
                inputs: &inputs,
                authority: Some(&next_authority),
                setup_locations: std::slice::from_ref(&next_location),
                resolved_resets: &resets,
            },
        );
        assert_eq!(swapped.unwrap_err(), LibraryError::SourceMismatch);

        let mut incompatible_inputs = inputs.clone();
        incompatible_inputs
            .iter_mut()
            .find(|binding| binding.input_id == "driver_input")
            .expect("driver binding")
            .value = Some(json!("incompatible-driver"));
        let incompatible_result = library.render_handoff(
            &id,
            &confirmation,
            ConfigurationRenderRequest {
                app: &app,
                recipe: &recipe,
                authored_root: workspace.catalog.root(),
                inputs: &incompatible_inputs,
                authority: Some(&authority),
                setup_locations: std::slice::from_ref(&location),
                resolved_resets: &resets,
            },
        );
        assert_eq!(
            incompatible_result.unwrap_err(),
            LibraryError::CurrentConfigurationInvalid
        );

        let stale = CurrentSetupLocationBinding {
            binding: StorageTargetBinding {
                session_epoch: 21,
                ..location.binding.clone()
            },
            ..location
        };
        let stale_result = library.render_handoff(
            &id,
            &confirmation,
            ConfigurationRenderRequest {
                app: &app,
                recipe: &recipe,
                authored_root: workspace.catalog.root(),
                inputs: &inputs,
                authority: Some(&authority),
                setup_locations: &[stale],
                resolved_resets: &resets,
            },
        );
        assert_eq!(
            stale_result.unwrap_err(),
            LibraryError::CurrentAuthorityInvalid
        );

        fs::remove_dir_all(library.root.join(id.as_str())).expect("remove verified source record");
        let missing_source = library.render_handoff(
            &generated_id,
            &confirmation,
            ConfigurationRenderRequest {
                app: &app,
                recipe: &recipe,
                authored_root: workspace.catalog.root(),
                inputs: &inputs,
                authority: Some(&next_authority),
                setup_locations: std::slice::from_ref(&next_location),
                resolved_resets: &resets,
            },
        );
        assert_eq!(missing_source.unwrap_err(), LibraryError::EntryMissing);
    }

    #[test]
    fn generated_configuration_saves_exact_bytes_without_persisting_current_authority() {
        let workspace =
            Workspace::new(b"driver={{emuchef:driver}}\ninstall_path={{emuchef:destination}}\n");
        let library = workspace.library();
        let app = workspace.app();
        let template_recipe = make_recipe(RecipeConfigurationBaseV1::Template("default".into()));
        let inputs = vec![
            binding(
                &template_recipe,
                "driver_input",
                "string",
                json!("sensitive-driver-value"),
                BindingSource::Explicit,
            ),
            binding(
                &template_recipe,
                "location_input",
                "setup_location_ref",
                json!("roms"),
                BindingSource::DevicePlan,
            ),
        ];
        let (authority, location) = current_authority_and_location(
            23,
            "/storage/SD-CARD",
            StorageTargetVolumeKind::RemovableSd,
        );
        let resets = indexmap::IndexMap::new();
        let confirmation = profile_confirmation(&workspace.catalog);
        let source_id = library
            .import_catalog_template(
                &workspace.catalog,
                "example",
                "main",
                "default",
                &workspace.admitted,
            )
            .expect("catalog source");
        let handoff = library
            .render_handoff(
                &source_id,
                &confirmation,
                ConfigurationRenderRequest {
                    app: &app,
                    recipe: &template_recipe,
                    authored_root: workspace.catalog.root(),
                    inputs: &inputs,
                    authority: Some(&authority),
                    setup_locations: std::slice::from_ref(&location),
                    resolved_resets: &resets,
                },
            )
            .expect("current generated configuration");
        let exact_bytes = handoff.rendered().bytes().to_vec();
        let id = library
            .save_generated_configuration(&handoff)
            .expect("save generated bytes");
        let reopened = library
            .reopen_external_input(&id, "example", "main")
            .expect("reopen generated bytes");
        assert_eq!(reopened.kind, LibraryEntryKind::GeneratedConfiguration);
        assert_eq!(reopened.bytes, exact_bytes);
        assert_eq!(reopened.content_sha256, digest(&exact_bytes));

        let (current_authority, current_location) = current_authority_and_location(
            24,
            "/storage/NEW-CARD",
            StorageTargetVolumeKind::RemovableSd,
        );
        let mut rebound_inputs = inputs.clone();
        rebound_inputs
            .iter_mut()
            .find(|binding| binding.input_id == "driver_input")
            .expect("driver binding")
            .value = Some(json!("rebound-driver"));
        let rebound = library
            .render_handoff(
                &id,
                &confirmation,
                ConfigurationRenderRequest {
                    app: &app,
                    recipe: &template_recipe,
                    authored_root: workspace.catalog.root(),
                    inputs: &rebound_inputs,
                    authority: Some(&current_authority),
                    setup_locations: std::slice::from_ref(&current_location),
                    resolved_resets: &resets,
                },
            )
            .expect("generated artifact re-renders from current catalog source");
        assert_eq!(
            rebound.rendered().bytes(),
            b"driver=\"rebound-driver\"\ninstall_path=\"/storage/NEW-CARD/EmuChef/ROMs\"\n"
        );

        let stale_location = CurrentSetupLocationBinding {
            binding: StorageTargetBinding {
                session_epoch: 23,
                ..current_location.binding.clone()
            },
            ..current_location.clone()
        };
        let stale_context = library.render_handoff(
            &id,
            &confirmation,
            ConfigurationRenderRequest {
                app: &app,
                recipe: &template_recipe,
                authored_root: workspace.catalog.root(),
                inputs: &rebound_inputs,
                authority: Some(&current_authority),
                setup_locations: &[stale_location],
                resolved_resets: &resets,
            },
        );
        assert_eq!(
            stale_context.unwrap_err(),
            LibraryError::CurrentAuthorityInvalid
        );

        let alternate_recipe = make_recipe(RecipeConfigurationBaseV1::Template("alternate".into()));
        let source_swap = library.render_handoff(
            &id,
            &confirmation,
            ConfigurationRenderRequest {
                app: &app,
                recipe: &alternate_recipe,
                authored_root: workspace.catalog.root(),
                inputs: &inputs,
                authority: Some(&current_authority),
                setup_locations: std::slice::from_ref(&current_location),
                resolved_resets: &resets,
            },
        );
        assert_eq!(source_swap.unwrap_err(), LibraryError::SourceMismatch);

        let metadata_path = library.root.join(id.as_str()).join(ENTRY_METADATA_NAME);
        let metadata = fs::read_to_string(metadata_path).expect("generated metadata");
        for private_value in [
            "/storage/SD-CARD",
            "/storage/NEW-CARD",
            "sensitive-driver-value",
            "session_epoch",
            "volume_handle",
            "device_authority",
        ] {
            assert!(!metadata.contains(private_value));
        }
        let debug = format!("{reopened:?}");
        assert!(!debug.contains("sensitive-driver-value"));
        assert!(!debug.contains("/storage/SD-CARD"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let entry_dir = library.root.join(id.as_str());
            assert_eq!(
                fs::metadata(entry_dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(reopened.payload_path.as_ref().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }

        let changed_app_definition = APP_DEFINITION.replace("name: Example", "name: Example Two");
        fs::write(
            workspace.catalog_root.join("apps/example.yaml"),
            changed_app_definition,
        )
        .expect("replace current App Definition");
        let stale_app_definition = library.render_handoff(
            &id,
            &confirmation,
            ConfigurationRenderRequest {
                app: &app,
                recipe: &template_recipe,
                authored_root: workspace.catalog.root(),
                inputs: &inputs,
                authority: Some(&current_authority),
                setup_locations: std::slice::from_ref(&current_location),
                resolved_resets: &resets,
            },
        );
        assert_eq!(
            stale_app_definition.unwrap_err(),
            LibraryError::CatalogChanged
        );
        assert_eq!(
            library
                .reopen_external_input(&id, "example", "main")
                .unwrap()
                .bytes,
            exact_bytes
        );

        fs::write(
            workspace.catalog_root.join("apps/example/default.cfg"),
            b"driver={{emuchef:changed}}\ninstall_path={{emuchef:destination}}\n",
        )
        .expect("replace catalog source bytes");
        let changed_source = library.render_handoff(
            &id,
            &confirmation,
            ConfigurationRenderRequest {
                app: &app,
                recipe: &template_recipe,
                authored_root: workspace.catalog.root(),
                inputs: &rebound_inputs,
                authority: Some(&current_authority),
                setup_locations: std::slice::from_ref(&current_location),
                resolved_resets: &resets,
            },
        );
        assert_eq!(changed_source.unwrap_err(), LibraryError::CatalogChanged);
        assert_eq!(
            library
                .reopen_external_input(&id, "example", "main")
                .unwrap()
                .bytes,
            exact_bytes
        );

        fs::write(
            reopened.payload_path.as_ref().unwrap(),
            b"altered generated bytes\n",
        )
        .expect("alter payload");
        assert_eq!(
            library
                .reopen_external_input(&id, "example", "main")
                .unwrap_err(),
            LibraryError::EntryCorrupt
        );
    }
}

#[cfg(all(test, not(unix)))]
#[test]
fn protected_storage_is_explicitly_unsupported_off_unix() {
    let directory = tempfile::tempdir().expect("temporary state root");
    assert_eq!(
        ConfigurationLibrary::open(directory.path()).unwrap_err(),
        LibraryError::UnsupportedProtectedStorage
    );
}
