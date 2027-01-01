//! Internal library commands. Only the isolated host fixture can supply a
//! current session. The review path has no deployment or consent operation.

use super::*;
use crate::authored_models::{AppConfigurationFormatV1, AppConfigurationV1};
use crate::catalog_source::{CatalogSource, CatalogSourceKind, LocalCatalogSource};
use crate::configuration_library::{
    ConfigurationLibrary, ConfigurationLibraryHandoff, LibraryEntryId, LibraryError,
};
use crate::configuration_renderer::{
    ConfigurationRenderRequest, CurrentSetupLocationBinding, RenderAuthority,
};
use crate::engine::{configuration_document as document, Engine, LockedState};
use crate::model::{RecipeConfigOverrideV1, RecipeConfigurationBaseV1, RecipeConfigurationV1};
use crate::runtime_configuration::{self as runtime, ConfirmedSavedCatalog};
use crate::storage_targets::StorageTargetBinding;
use crate::user_configuration::load_user_configuration_reference;
use std::path::Path;
use LibraryError::{
    CurrentAuthorityInvalid as Stale, CurrentBindingInvalid as BindingInvalid,
    CurrentConfigurationInvalid as Invalid, StorageUnavailable,
};

const USAGE: &str =
    "usage: emuchef engine config library {list,import-catalog,import-user,review,save-generated}";

pub(super) fn run(
    args: &[String],
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> crate::ProcessOutput {
    let Some((action, args)) = args.split_first() else {
        return setup_apply_failure(2, USAGE);
    };
    let mut options = std::collections::BTreeMap::new();
    for pair in args.chunks(2) {
        let [key, value] = pair else {
            return setup_apply_failure(2, USAGE);
        };
        if value.is_empty()
            || value.starts_with("--")
            || options.insert(key.as_str(), value.as_str()).is_some()
        {
            return setup_apply_failure(2, USAGE);
        }
    }
    let required: &[&str] = match action.as_str() {
        "list" => &[],
        "import-catalog" => &["--catalog-root", "--app", "--configuration", "--template"],
        "import-user" => &["--catalog-root", "--app", "--configuration", "--file"],
        "review" | "save-generated" => &[
            "--catalog-root",
            "--recipe",
            "--entry",
            "--saved",
            "--serial",
        ],
        _ => return setup_apply_failure(2, USAGE),
    };
    let session = matches!(action.as_str(), "review" | "save-generated");
    if !required.iter().all(|k| options.contains_key(k))
        || options
            .keys()
            .any(|k| !(required.contains(k) || session && matches!(*k, "--config-root" | "--adb")))
    {
        return setup_apply_failure(2, USAGE);
    }
    if cfg!(not(unix)) {
        return setup_apply_failure(1, "library_protected_storage_unsupported");
    }
    match dispatch(action, &options, input, output) {
        Ok(result) => crate::ProcessOutput {
            exit_code: 0,
            stdout: format!("{result}\n"),
            stderr: String::new(),
        },
        Err(error) => setup_apply_failure(1, error.code()),
    }
}

fn existing_state() -> Result<LockedState, LibraryError> {
    let root = crate::engine::root::resolve_existing_engine_root()
        .map_err(|_| StorageUnavailable)?
        .ok_or(StorageUnavailable)?;
    let state = LockedState::open_existing(root, Vec::new()).map_err(|_| StorageUnavailable)?;
    state.ensure_admission_clear().map_err(|_| Stale)?;
    Ok(state)
}

fn dispatch(
    action: &str,
    options: &std::collections::BTreeMap<&str, &str>,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<Value, LibraryError> {
    if action == "list" {
        let state = existing_state()?;
        let library = ConfigurationLibrary::open_existing(state._root.state_root())?;
        let entries = library
            .list()?
            .into_iter()
            .map(|entry| json!({"id": entry.id.as_str(), "kind": entry.kind}))
            .collect::<Vec<_>>();
        return Ok(json!({"entries":entries}));
    }
    let root = Path::new(options["--catalog-root"])
        .canonicalize()
        .map_err(|_| LibraryError::CatalogUnavailable)?;
    let identity = CatalogIdentity {
        source_kind: CatalogSourceKind::LocalDirectory,
        source_id: runtime::sha256_hex(root.as_os_str().as_encoded_bytes()),
        version: None,
        cache_key: None,
        content_digest: None,
    };
    let catalog = LocalCatalogSource::new(root, identity)
        .resolve()
        .map_err(|_| LibraryError::CatalogUnavailable)?;
    let admitted =
        ConfirmedSavedCatalog::capture(&catalog).map_err(|_| LibraryError::CatalogUnavailable)?;
    if matches!(action, "import-catalog" | "import-user") {
        let app = options["--app"];
        let config = options["--configuration"];
        admitted
            .app(app)
            .and_then(|app| app.configurations.get(config))
            .ok_or(LibraryError::SourceMismatch)?;
        let state = Engine::open_read_only()
            .lock_state()
            .map_err(|_| StorageUnavailable)?;
        state.ensure_admission_clear().map_err(|_| Stale)?;
        let library = ConfigurationLibrary::open(state._root.state_root())?;
        let entry = if action == "import-catalog" {
            let id = options["--template"];
            library.import_catalog_template(&catalog, app, config, id, admitted.captured())?
        } else {
            library.import_user_template(Path::new(options["--file"]), app, config)?
        };
        return Ok(json!({"id": entry.as_str()}));
    }
    review_entry(action, options, input, output, &catalog, &admitted)
}

fn validate_original_template_binding(
    binding: Option<&Value>,
    allowed_prefixes: &[String],
) -> Result<(), LibraryError> {
    let Some(value) = binding else {
        return Ok(());
    };
    let path = value.as_str().ok_or(LibraryError::CurrentBindingInvalid)?;
    if !allowed_prefixes.is_empty()
        && !allowed_prefixes
            .iter()
            .any(|prefix| crate::user_configuration::path_has_prefix(path, prefix))
    {
        return Err(LibraryError::CurrentBindingInvalid);
    }
    Ok(())
}

fn classify_setup_error(code: &str) -> LibraryError {
    match code {
        "setup_storage_reselection_required"
        | "setup_session_changed"
        | "engine_admission_blocked"
        | "catalog_integrity_mismatch" => Stale,
        "setup_selection_required"
        | "setup_choice_invalid"
        | "setup_choice_unavailable"
        | "setup_storage_choice_invalid"
        | "setup_storage_choice_unavailable" => BindingInvalid,
        _ => Invalid,
    }
}

fn review_entry(
    action: &str,
    options: &std::collections::BTreeMap<&str, &str>,
    input: &mut impl BufRead,
    output: &mut impl Write,
    catalog: &CatalogSnapshot,
    admitted: &ConfirmedSavedCatalog,
) -> Result<Value, LibraryError> {
    let id = LibraryEntryId::parse(options["--entry"])?;
    let recipe = admitted.recipe(options["--recipe"]).ok_or(Invalid)?;
    let config = recipe.config.as_ref().ok_or(Invalid)?;
    let serial = options["--serial"];
    let observation = CatalogObservation::new(
        catalog.identity().cloned(),
        admitted.captured().content_sha256(),
    )
    .map_err(|_| Stale)?;
    let state = existing_state()?;
    let server = fixture_server(options.get("--adb").map(Path::new))?;
    let library = ConfigurationLibrary::open_existing(state._root.state_root())?;
    let original_source =
        library.verified_template_input(&id, catalog, admitted.captured(), config)?;
    drop(state);
    let configuration_root = options.get("--config-root").map(PathBuf::from);
    let load = || {
        load_user_configuration_reference(configuration_root.as_deref(), options["--saved"])
            .map_err(|_| Invalid)
    };
    // Keep the original for the final comparison. Only the private copy
    // used for this preparation points at the protected template.
    let original = load()?;
    let verified_library_template = if let Some((payload_path, content_sha256)) = &original_source {
        let RecipeConfigurationBaseV1::Input(input_id) = &config.base else {
            return Err(LibraryError::SourceMismatch);
        };
        let declaration = recipe
            .inputs
            .get(input_id)
            .filter(|input| !input.multiple && matches!(input.type_name.as_str(), "file" | "path"))
            .ok_or(LibraryError::CurrentBindingInvalid)?;
        let binding_key = format!("{}/{}", recipe.id, input_id);
        validate_original_template_binding(
            original.1.bindings.get(&binding_key),
            &declaration.validation.allowed_prefixes,
        )?;
        Some(
            crate::runtime_configuration::ConfirmedExternalTemplateCapture::capture_verified_library_payload(
                &recipe.id,
                input_id,
                payload_path.clone(),
                content_sha256,
            )
            .map_err(|_| LibraryError::EntryCorrupt)?,
        )
    } else {
        None
    };
    let mut saved = original.1.clone();
    if let Some((path, _)) = &original_source {
        let RecipeConfigurationBaseV1::Input(key) = &config.base else {
            return Err(Invalid);
        };
        saved.bindings.insert(
            format!("{}/{key}", recipe.id),
            json!(path.to_str().ok_or(Invalid)?),
        );
    }

    let session = SetupSession::begin(&server, serial, admitted.inventory().clone(), observation)
        .map_err(|_| Stale)?;
    let transport = session.observation.device.transport_id;
    let mut observe = || {
        SessionObservation::capture_with_catalog(&server, serial, || {
            current_catalog_observation(catalog).map_err(|_| SessionError::ObservationUnavailable)
        })
    };
    let mut storage = || observe_setup_storage(&server, serial, transport);
    let mut callbacks = SetupObservationCallbacks {
        session: &mut observe,
        storage: &mut storage,
    };
    let PreparedSetupResult::Ready(mut context) = prepare_confirmed_setup_from_admitted_session(
        configuration_root.clone(),
        UserConfigurationSource::Inline(Box::new(saved)),
        catalog,
        admitted,
        session,
        (input, output, verified_library_template.as_ref()),
        &mut callbacks,
    )
    .map_err(|(code, _, _)| classify_setup_error(code))?
    else {
        return Err(Stale);
    };
    let prepared = &context.prepared;
    if !prepared.expanded_recipe_refs.contains(&recipe.id)
        || !prepared.diagnostics.is_empty()
        || !prepared.binding_resolution.diagnostics.is_empty()
        || prepared.effective_device_plan != context.selection.plan_id
        || config.variables.values().any(|key| {
            recipe
                .inputs
                .get(key)
                .is_none_or(|input| input.type_name == "device_path")
        })
    {
        return Err(Invalid);
    }
    if let Some((path, digest)) = &original_source {
        if !prepared.external_template_captures.iter().any(|capture| {
            capture.recipe_id == recipe.id
                && capture.original_path == *path
                && runtime::sha256_hex(capture.opened.raw_bytes()) == *digest
        }) {
            return Err(LibraryError::SourceMismatch);
        }
    }
    let app = admitted.app(&config.app_ref).ok_or(Invalid)?;
    let definition = app
        .configurations
        .get(&config.configuration)
        .ok_or(Invalid)?;
    let resets =
        runtime::resolve_configuration_reset_values(prepared, &context.confirmation, &recipe.id)
            .map_err(|_| Invalid)?;
    let authority = RenderAuthority {
        device_handle: format!(
            "{}-{transport}",
            context.session.observation.device.server_identity
        ),
        session_epoch: context.session.offer().offer_id().0,
        device_plan: context.selection.plan_id.clone(),
    };
    let volumes = if context.setup_locations.is_empty() {
        vec![]
    } else {
        (callbacks.storage)().map_err(|_| Stale)?
    };
    let locations = current_locations(&context.setup_locations, &authority, &volumes)?;
    // Release exclusion during interactive selection, then hold it through
    // the last observation and any explicit library publication.
    let state = existing_state()?;
    let library = ConfigurationLibrary::open_existing(state._root.state_root())?;
    let render = |recipe: &crate::model::Recipe| {
        let request = ConfigurationRenderRequest {
            app,
            recipe,
            authored_root: catalog.root(),
            inputs: &prepared.binding_resolution.resolved_inputs,
            authority: Some(&authority),
            setup_locations: &locations,
            resolved_resets: &resets,
        };
        match verified_library_template.as_ref() {
            Some(capture) => library.render_handoff_with_verified_template(
                &id,
                &context.confirmation,
                request,
                Some(capture),
            ),
            None => library.render_handoff(&id, &context.confirmation, request),
        }
    };
    let handoff = render(recipe)?;
    // The renderer has already applied the Recipe edits. Compose against
    // the same freshly bound template before those edits so the review
    // describes their actual effect. Only the full render can be saved.
    let before = if handoff
        .rendered()
        .provenance()
        .managed_property_operations
        .is_empty()
    {
        None
    } else {
        let mut base = recipe.clone();
        for property in base.config.as_mut().ok_or(Invalid)?.properties.values_mut() {
            if property.override_operation.take().is_some() {
                property.required = false;
            }
        }
        Some(render(&base)?)
    };
    // A saved binding may change while the operator chooses storage.
    // Recheck the original again after review before publishing an archive.
    let mut revalidate = || -> Result<(), LibraryError> {
        revalidate_prepared_setup(&mut context, &mut callbacks).map_err(|_| Stale)?;
        state.ensure_admission_clear().map_err(|_| Stale)?;
        if library.verified_template_input(&id, catalog, admitted.captured(), config)?
            != original_source
            || load()? != original
        {
            return Err(Stale);
        }
        Ok(())
    };
    revalidate()?;
    let count = review(
        &handoff,
        before.as_ref().unwrap_or(&handoff),
        config,
        definition,
        &resets,
    )?;
    if action == "save-generated" {
        revalidate()?;
        let saved = library.save_generated_configuration(&handoff)?;
        return Ok(json!({"id": saved.as_str(), "changes": count}));
    }
    Ok(json!({"id": handoff.entry_id().as_str(), "kind": handoff.source_kind(), "changes": count}))
}

/// The test build accepts only its installed loopback endpoint. A normal
/// process cannot connect to a device through this command.
#[cfg(test)]
fn fixture_server(path: Option<&Path>) -> Result<DirectAdbServer, LibraryError> {
    DirectAdbServer::connect(path).map_err(|_| Stale)
}
#[cfg(not(test))]
fn fixture_server(_: Option<&Path>) -> Result<DirectAdbServer, LibraryError> {
    Err(Stale)
}

fn current_locations(
    selected: &[SelectedSetupLocation],
    authority: &RenderAuthority,
    volumes: &[DeviceVolume],
) -> Result<Vec<CurrentSetupLocationBinding>, LibraryError> {
    if !selected_locations_match_volumes(selected, volumes) {
        return Err(Stale);
    }
    let observation = crate::device_storage::observation_token(volumes);
    selected
        .iter()
        .map(|location| {
            let volume = &location.observed_volume;
            let binding = StorageTargetBinding {
                id: location.id.clone(),
                device_plan: authority.device_plan.clone(),
                session_epoch: authority.session_epoch,
                name: location.name.clone(),
                relative_path: location.relative_path.clone(),
                volume_handle: volume.identity_token.clone(),
                volume_kind: location.volume_kind,
                mount_root: volume.mount_root.clone().ok_or(Stale)?,
                volume_identity: volume.identity_token.clone(),
                volume_continuity: volume.continuity_token.clone(),
                observation_token: observation.clone(),
            };
            binding.validate().map_err(|_| Stale)?;
            Ok(CurrentSetupLocationBinding {
                device_handle: authority.device_handle.clone(),
                binding,
            })
        })
        .collect()
}

/// Project only the number of reviewed operations. Even a non-sensitive
/// property can replace a source span that contains private data.
fn review(
    handoff: &ConfigurationLibraryHandoff,
    before: &ConfigurationLibraryHandoff,
    config: &RecipeConfigurationV1,
    definition: &AppConfigurationV1,
    resets: &indexmap::IndexMap<String, crate::configuration_renderer::ResolvedResetValue>,
) -> Result<usize, LibraryError> {
    let rendered = handoff.rendered();
    let provenance = rendered.provenance();
    if provenance.app_id != config.app_ref
        || provenance.configuration_id != config.configuration
        || provenance.target.id != config.target
        || provenance.format != definition.format.as_str()
        || runtime::sha256_hex(rendered.bytes()) != rendered.sha256()
    {
        return Err(Invalid);
    }
    let mut writes = Vec::new();
    let mut required = Vec::new();
    for (id, exposure) in &config.properties {
        let property = definition.managed_properties.get(id).ok_or(Invalid)?;
        if exposure.required {
            required.push(property.path.clone());
        }
        let operation = match &exposure.override_operation {
            None => continue,
            Some(RecipeConfigOverrideV1::Value(value)) => {
                document::WriteOperation::Set(value.clone())
            }
            Some(RecipeConfigOverrideV1::Clear) => document::WriteOperation::Clear,
            Some(RecipeConfigOverrideV1::Reset) => {
                document::WriteOperation::Reset(resets.get(id).ok_or(Invalid)?.value.clone())
            }
        };
        writes.push(document::ManagedWrite {
            property_id: id.clone(),
            path: property.path.clone(),
            priority: document::WritePriority::User,
            order: writes.len() as u64,
            operation,
        });
    }
    let format = match definition.format {
        AppConfigurationFormatV1::KeyValueV1 => document::ConfigurationFormat::KeyValueV1,
        AppConfigurationFormatV1::JsonV1 => document::ConfigurationFormat::JsonV1,
    };
    let bytes = before.rendered().bytes();
    let composed = document::compose_document(format, bytes, &writes).map_err(|_| Invalid)?;
    document::validate_required_properties(format, &composed, &required).map_err(|_| Invalid)?;
    let private = writes
        .iter()
        .map(|write| write.path.clone())
        .collect::<Vec<_>>();
    let changes = document::review_changes(format, bytes, &composed, &writes, &private)
        .map_err(|_| Invalid)?;
    Ok(changes
        .iter()
        .filter(|change| {
            change.source.as_ref().map(|span| &span.text)
                != change.output.as_ref().map(|span| &span.text)
        })
        .count())
}

#[cfg(test)]
mod tests {
    use super::validate_original_template_binding;
    use crate::configuration_library::LibraryError;
    use serde_json::Value;

    #[test]
    fn absent_optional_template_binding_is_allowed() {
        assert!(
            validate_original_template_binding(None, &["/selected/source".to_string()]).is_ok()
        );
    }

    #[test]
    fn present_template_binding_must_be_a_path_without_prefix_rules() {
        assert_eq!(
            validate_original_template_binding(Some(&Value::Bool(true)), &[]),
            Err(LibraryError::CurrentBindingInvalid)
        );
        assert!(validate_original_template_binding(
            Some(&Value::String("/outside/source.cfg".to_string())),
            &[]
        )
        .is_ok());
    }

    #[test]
    fn present_template_binding_still_obeys_authored_prefixes() {
        assert_eq!(
            validate_original_template_binding(
                Some(&Value::String("/outside/source.cfg".to_string())),
                &["/selected/source".to_string()]
            ),
            Err(LibraryError::CurrentBindingInvalid)
        );
        assert!(validate_original_template_binding(
            Some(&Value::String("/selected/source/file.cfg".to_string())),
            &["/selected/source".to_string()]
        )
        .is_ok());
    }

    #[test]
    fn unavailable_setup_choice_is_a_current_binding_error() {
        assert!(matches!(
            super::classify_setup_error("setup_choice_unavailable"),
            crate::configuration_library::LibraryError::CurrentBindingInvalid
        ));
    }

    #[test]
    fn library_cli_refuses_authority_and_duplicate_selectors() {
        for flag in [
            "--profile",
            "--plan",
            "--serial",
            "--volume",
            "--epoch",
            "--target",
            "--approve",
            "--entry",
            "--rendered",
        ] {
            let args = [
                "engine",
                "config",
                "library",
                "review",
                "--catalog-root",
                "catalog",
                "--recipe",
                "recipe",
                "--entry",
                "invalid",
                "--saved",
                "saved",
                "--serial",
                "serial",
                flag,
                "private-sentinel",
            ]
            .map(String::from);
            let result = crate::run_with_args_and_input(&args, "");
            assert_eq!(result.exit_code, 2);
            assert!(result.stdout.is_empty());
            assert!(!result.stderr.contains("private-sentinel"));
        }
    }

    #[cfg(not(unix))]
    #[test]
    fn library_cli_refuses_unprotected_storage_before_admission() {
        let args = ["engine", "config", "library", "list"].map(String::from);
        let result = crate::run_with_args_and_input(&args, "");
        assert_eq!(result.exit_code, 1);
        assert_eq!(
            result.stderr.trim(),
            "library_protected_storage_unsupported"
        );
        assert!(result.stdout.is_empty());
    }
}
