use std::fs;
use std::path::{Path, PathBuf};

use emuchef_rust_backend::{
    jsonl,
    user_configuration::{
        build_compatibility_baseline, classify_user_configuration_reference,
        compatibility_baseline_state, emit_user_configuration_yaml, load_user_configuration,
        parse_inline_user_configuration, parse_user_configuration, resolve_user_configuration_path,
        validate_user_configuration_with_catalog, CompatibilityBaselineState,
        UserConfigurationReferenceKind,
    },
    user_configuration_document::UserConfigurationDocument,
};
use serde_json::{json, Value};
use tempfile::TempDir;

fn valid_yaml() -> &'static str {
    "schema_version: 3\nkind: user_configuration\nid: test.default\nname: Test Default\ndevice_plan: test.plan\nselected_recipes:\n  - feature.test\nbindings:\n  feature.test/value:\n    value: saved\ncompatibility:\n  device_plan:\n    id: test.plan\n    label: Test plan\n    fingerprint: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n  recipes: []\n"
}

fn write_configuration(temp: &TempDir, text: &str) -> PathBuf {
    let path = temp.path().join("configuration.yaml");
    fs::write(&path, text).expect("configuration should be written");
    path
}

fn write_authored_root(temp: &TempDir, sensitive: bool) -> PathBuf {
    let root = temp.path().join("authored");
    for directory in ["recipes", "device_plans", "device_profiles", "apps"] {
        fs::create_dir_all(root.join(directory)).expect("authored directory should be created");
    }
    fs::write(
        root.join("recipes/feature.test.yaml"),
        format!(
            "schema_version: 1\nkind: recipe\nid: feature.test\nname: Feature test\nrecipe_dependencies: []\nprovides:\n  features: []\ninputs:\n  value:\n    type: enum\n    required: true\n    sensitive: {sensitive}\n    options:\n      - value: saved\n      - value: explicit\n  destination:\n    type: device_path\n    required: true\n    validation:\n      allowed_prefixes: [/sdcard]\nartifacts: {{}}\nartifact_groups: {{}}\nsteps: []\n"
        ),
    )
    .expect("recipe should be written");
    fs::write(
        root.join("device_profiles/test.profile.yaml"),
        "schema_version: 1\nkind: device_profile\nid: test.profile\nname: Test profile\nmatch: {}\ncapability_defaults:\n  adb_available: true\n  apk_install: true\n  shared_storage_write: true\n  app_launch: true\n  shell_command: true\n  package_remove_for_user: false\n  root_shell: false\n  app_data_write: false\ndevice_tags: []\n",
    )
    .expect("device profile should be written");
    fs::write(
        root.join("device_plans/test.plan.yaml"),
        "schema_version: 1\nkind: device_plan\nid: test.plan\nname: Test plan\ndevice_profile_ref: test.profile\nrecipes:\n  - recipe_ref: feature.test\n    selected_by_default: true\ndefaults: {}\noverrides: {}\n",
    )
    .expect("device plan should be written");
    root
}

fn write_selected_app_authority_case(
    authored_root: &Path,
    error_code: &str,
    through_dependency: bool,
    invalid_step: bool,
    copy_policy: &str,
) {
    let inputs = if error_code != "app_context_required" {
        "\n  source:\n    type: file\n    role: generic\n    label: Source file\n    required: false"
    } else {
        ""
    };
    let dependency_inputs = if inputs.is_empty() { " {}" } else { inputs };
    let step = if matches!(
        error_code,
        "app_lifecycle_identity_override_forbidden" | "app_condition_package_parameter_forbidden"
    ) {
        fs::write(
            authored_root.join("apps/test.app.yaml"),
            "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\npackage_id: com.example.test\nlauncher_activity: com.example.test.MainActivity\n",
        )
        .unwrap();
        let operation = if through_dependency {
            "force_stop_app"
        } else {
            "launch_app"
        };
        let condition = if through_dependency {
            "verify"
        } else {
            "skip_if"
        };
        let (params, condition_params) = match (invalid_step, error_code) {
            (true, "app_lifecycle_identity_override_forbidden") => {
                ("{package: com.other.app}", "{}")
            }
            (true, _) => ("{}", "{package: com.other.app}"),
            _ => ("{}", "{}"),
        };
        format!(
            "\n  - id: lifecycle\n    type: {operation}\n    name: Lifecycle\n    user_toggleable: false\n    app_ref: test.app\n    params: {params}\n    {condition}: [{{type: package_installed, params: {condition_params}}}]"
        )
    } else if !invalid_step {
        "[]".to_string()
    } else if error_code == "app_context_required" {
        "\n  - id: launch\n    type: launch_app\n    name: Launch app\n    user_toggleable: false\n    params: {}".to_string()
    } else if error_code == "app_condition_context_required" {
        "\n  - id: copy_config\n    type: copy_files\n    name: Copy config\n    user_toggleable: false\n    skip_if: [{type: package_installed, params: {}}]\n    params:\n      source: {ref: inputs.source}\n      dest: /sdcard/test.cfg\n      copy_policy: merge".to_string()
    } else {
        format!(
            "\n  - id: copy_config\n    type: copy_files\n    name: Copy config\n    user_toggleable: false\n    app_ref: test.app\n    params:\n      source: {{ref: inputs.source}}\n      dest: {{app_target: config}}\n      copy_policy: {copy_policy}"
        )
    };
    let main_dependencies = if through_dependency {
        "[feature.dependency]"
    } else {
        "[]"
    };
    let main_step = if through_dependency { "[]" } else { &step };
    fs::write(
        authored_root.join("recipes/feature.test.yaml"),
        format!(
            "schema_version: 1\nkind: recipe\nid: feature.test\nname: Feature test\nrecipe_dependencies: {main_dependencies}\nprovides: {{features: []}}\ninputs:\n  value:\n    type: string\n    role: mode\n    label: Value\n    required: false\n    default: saved{inputs}\nartifacts: {{}}\nsteps: {main_step}"
        ),
    )
    .expect("selected Recipe should be written");

    if through_dependency {
        fs::write(
            authored_root.join("recipes/feature.dependency.yaml"),
            format!(
                "schema_version: 1\nkind: recipe\nid: feature.dependency\nname: Feature dependency\nrecipe_dependencies: []\nprovides: {{features: []}}\ninputs:{dependency_inputs}\nartifacts: {{}}\nsteps: {step}"
            ),
        )
        .expect("dependency Recipe should be written");
    }

    if error_code == "app_target_sync_requires_directory" {
        fs::write(
            authored_root.join("apps/test.app.yaml"),
            "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\ncategory: emulator\npackage_id: com.example.test\ntargets:\n  config:\n    kind: file\n    location: external_app_data\n    path: files/test.cfg\n",
        )
        .expect("file-target App Definition should be written");
    }
}

fn write_test_app_definition(
    authored_root: &Path,
    id: &str,
    package_id: &str,
    display_name: &str,
    source_policy: &str,
) {
    let source = match source_policy {
        "user_provided" => "strategy: user_provided".to_string(),
        "latest_release" => {
            "strategy: latest_release\n      provider: github\n      base_url: https://github.com\n      repository: example/test\n      prerelease: false".to_string()
        }
        other => panic!("unsupported test source policy {other}"),
    };
    fs::write(
        authored_root.join(format!("apps/{id}.yaml")),
        format!(
            "schema_version: 1\nkind: app_definition\nid: {id}\nname: {display_name}\ncategory: emulator\npackage_id: {package_id}\nartifacts:\n  apk:\n    kind: apk\n    source:\n      {source}\n"
        ),
    )
    .expect("App Definition should be written");
}

fn write_app_authority_recipe(authored_root: &Path, step_app: &str, cache: &str) {
    fs::write(
        authored_root.join("recipes/feature.test.yaml"),
        format!(
            "schema_version: 1\nkind: recipe\nid: feature.test\nname: Feature test\nrecipe_dependencies: []\nprovides:\n  features: []\ninputs:\n  apk_file: {{type: file, label: APK, role: source, required: true}}\nartifacts:\n  installer:\n    type: app_artifact\n    app_ref: test.app\n    artifact: apk\n    input: {{ref: inputs.apk_file}}\n    cache: {cache}\nsteps:\n  - id: resolve\n    type: resolve_artifacts\n    name: Resolve\n    user_toggleable: false\n    params: {{artifacts: [installer]}}\n  - id: install\n    dependencies: [resolve]\n    type: install_apk\n    name: Install\n    user_toggleable: false\n    app_ref: {step_app}\n    params:\n      app:\n        ref: artifacts.installer.local_path\n"
        ),
    )
    .expect("App authority Recipe should be written");
}

fn write_target_condition_fixture(authored_root: &Path, kind: &str, location: &str, path: &str) {
    fs::write(
        authored_root.join("apps/test.app.yaml"),
        format!(
            "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\ncategory: emulator\npackage_id: com.example.test\ntargets:\n  selected:\n    kind: {kind}\n    location: {location}\n    path: {path}\n  unrelated:\n    kind: file\n    location: external_app_data\n    path: files/unrelated.cfg\n"
        ),
    )
    .expect("target App Definition should be written");
    fs::write(
        authored_root.join("recipes/feature.test.yaml"),
        "schema_version: 1\nkind: recipe\nid: feature.test\nname: Feature test\nrecipe_dependencies: []\nprovides: {features: []}\ninputs: {}\nartifacts: {}\nsteps:\n  - id: stop\n    type: force_stop_app\n    name: Stop test app\n    user_toggleable: false\n    app_ref: test.app\n    skip_if:\n      - type: path_exists\n        params:\n          path: {app_target: selected}\n    params: {}\n",
    )
    .expect("condition-only target Recipe should be written");
}

fn write_app_configuration_fixture(
    authored_root: &Path,
    selected_template: &str,
    selected_contents: &str,
    unused_contents: &str,
) {
    fs::create_dir_all(authored_root.join("apps/test.app"))
        .expect("App Definition template directory should be created");
    fs::write(
        authored_root.join("apps/test.app.yaml"),
        "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\ncategory: emulator\npackage_id: com.example.test\ntargets:\n  config:\n    kind: file\n    location: external_app_data\n    path: files/test.cfg\nconfigurations:\n  main:\n    format: key_value/v1\n    target: config\n    templates:\n      default:\n        path: test.app/default.cfg\n        variables: {threaded: boolean, alternate: boolean}\n      unused:\n        path: test.app/unused.cfg\n        variables: {unused_value: boolean}\n    managed_properties: {}\n",
    )
    .expect("App Configuration definition should be written");
    fs::write(
        authored_root.join("apps/test.app/default.cfg"),
        selected_contents,
    )
    .expect("selected template should be written");
    fs::write(
        authored_root.join("apps/test.app/unused.cfg"),
        unused_contents,
    )
    .expect("unused template should be written");
    fs::write(
        authored_root.join("recipes/feature.test.yaml"),
        format!(
            "schema_version: 1\nkind: recipe\nid: feature.test\nname: Feature test\nrecipe_dependencies: []\nprovides: {{features: []}}\ninputs:\n  threaded:\n    type: boolean\n    required: false\n  alternate:\n    type: boolean\n    required: false\nartifacts: {{}}\nsteps: []\nconfig:\n  app_ref: test.app\n  configuration: main\n  target: config\n  base:\n    template: {selected_template}\n  variables:\n    threaded: threaded\n    alternate: alternate\n"
        ),
    )
    .expect("App Configuration Recipe should be written");
}

#[test]
fn structural_loading_requires_device_plan_and_strict_binding_entries() {
    let cases = [
        (
            valid_yaml().replace("device_plan: test.plan\n", ""),
            "device_plan",
        ),
        (
            valid_yaml().replace("device_plan: test.plan", "device_plan: null"),
            "device_plan",
        ),
        (
            valid_yaml().replace("device_plan: test.plan", "device_plan: ''"),
            "device_plan",
        ),
        (
            valid_yaml().replace("device_plan: test.plan", "device_plan: []"),
            "device_plan",
        ),
        (
            valid_yaml().replace("feature.test/value", "feature.test.value"),
            "Malformed qualified binding key",
        ),
        (
            valid_yaml().replace("    value: saved", "    local: saved"),
            "unsupported value source",
        ),
        (
            valid_yaml().replace("    value: saved", "    value: saved\n    secret: saved"),
            "exactly one value-source field",
        ),
        (
            valid_yaml().replace("    value: saved", "    metadata: saved"),
            "unknown field",
        ),
        (
            valid_yaml().replace("name: Test Default", "name: First\nname: Second"),
            "duplicate",
        ),
    ];

    for (text, expected) in cases {
        let error = parse_user_configuration(&text)
            .expect_err("structurally invalid configuration should fail");
        assert!(
            error
                .message
                .to_ascii_lowercase()
                .contains(&expected.to_ascii_lowercase()),
            "expected {expected:?} in {:?}",
            error.message
        );
    }
}

#[test]
fn canonical_emission_preserves_extensions_without_overriding_known_fields() {
    let text = format!(
        "{}alpha_extension:\n  z: 2\n  a: 1\nzeta_extension: true\n",
        valid_yaml()
    );
    let mut configuration = parse_user_configuration(&text).expect("configuration should load");
    configuration
        .extensions
        .insert("name".to_string(), json!("extension replacement"));
    let emitted = emit_user_configuration_yaml(&configuration).expect("configuration should emit");

    assert!(emitted.contains("name: Test Default"));
    assert!(!emitted.contains("extension replacement"));
    assert!(
        emitted.find("alpha_extension:").unwrap() < emitted.find("zeta_extension:").unwrap(),
        "extension fields should be sorted"
    );
    assert!(
        emitted.find("feature.test/value:").unwrap() < emitted.find("alpha_extension:").unwrap(),
        "known fields should precede extensions"
    );
    let reparsed = parse_user_configuration(&emitted).expect("canonical YAML should reload");
    assert_eq!(reparsed.name, "Test Default");
    assert_eq!(
        reparsed.extensions["alpha_extension"],
        json!({"a": 1, "z": 2})
    );
}

#[test]
fn id_or_path_classification_is_syntax_only_and_rooted_ids_do_not_fallback() {
    assert_eq!(
        classify_user_configuration_reference("my.odin2.default").unwrap(),
        UserConfigurationReferenceKind::Identifier
    );
    for path in [
        "/tmp/missing",
        "nested/missing",
        r"nested\missing",
        "missing.YAML",
        "missing.yml",
    ] {
        assert_eq!(
            classify_user_configuration_reference(path).unwrap(),
            UserConfigurationReferenceKind::Path,
            "{path}"
        );
    }
    assert!(classify_user_configuration_reference("bad id").is_err());

    let root = Path::new("/tmp/configurations");
    assert_eq!(
        resolve_user_configuration_path(Some(root), "my.odin2.default").unwrap(),
        root.join("my.odin2.default.yaml")
    );
    assert_eq!(
        resolve_user_configuration_path(Some(root), "missing.yaml").unwrap(),
        PathBuf::from("missing.yaml")
    );
}

#[test]
fn catalog_semantics_are_diagnostics_and_sensitive_values_are_redacted() {
    let temp = TempDir::new().expect("temp root should be created");
    let authored_root = write_authored_root(&temp, true);
    let path = write_configuration(
        &temp,
        "schema_version: 3\nkind: user_configuration\nid: test.default\nname: Test Default\ndevice_plan: test.plan\nselected_recipes:\n  - feature.test\nbindings:\n  feature.test/value:\n    value: DO_NOT_LEAK\n  feature.test/destination:\n    value: /data/private\n  feature.test/missing:\n    value: ignored\n  other.recipe/value:\n    value: ignored\ncompatibility:\n  device_plan:\n    id: test.plan\n    label: Test plan\n    fingerprint: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n  recipes: []\n",
    );
    let configuration = load_user_configuration(&path)
        .expect("semantic errors must not prevent structural loading");
    let emitted = emit_user_configuration_yaml(&configuration)
        .expect("semantic errors must not prevent canonical emission");
    assert!(emitted.contains("DO_NOT_LEAK"));

    let diagnostics =
        validate_user_configuration_with_catalog(&configuration, &path, &authored_root);
    let serialized = serde_json::to_string(&diagnostics).unwrap();
    assert!(!serialized.contains("DO_NOT_LEAK"));
    for code in [
        "invalid_enum_value",
        "invalid_path_prefix",
        "unknown_input",
        "unknown_recipe",
    ] {
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic["code"] == code),
            "expected {code} in {diagnostics:#?}"
        );
    }

    let missing = parse_user_configuration(
        "schema_version: 3\nkind: user_configuration\nid: missing.default\nname: Missing\ndevice_plan: test.plan\nselected_recipes: [feature.test]\nbindings: {}\ncompatibility:\n  device_plan:\n    id: test.plan\n    label: Test plan\n    fingerprint: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n  recipes: []\n",
    )
    .unwrap();
    let missing_diagnostics =
        validate_user_configuration_with_catalog(&missing, &path, &authored_root);
    assert!(missing_diagnostics
        .iter()
        .any(|diagnostic| diagnostic["code"] == "missing_required_input"));
}

#[test]
fn saved_configuration_may_omit_session_bound_setup_location() {
    let temp = TempDir::new().expect("temp root should be created");
    let authored_root = write_authored_root(&temp, false);
    let recipe_path = authored_root.join("recipes/feature.test.yaml");
    let recipe = fs::read_to_string(&recipe_path).expect("test recipe should be readable");
    let recipe = recipe.replace(
        "  destination:\n    type: device_path\n    required: true\n    validation:\n      allowed_prefixes: [/sdcard]\n",
        "  destination:\n    type: setup_location_ref\n    role: destination\n    label: Destination\n    required: true\n",
    );
    assert!(recipe.contains("type: setup_location_ref"));
    fs::write(&recipe_path, recipe)
        .expect("test recipe should declare a session-bound Setup Location input");
    let path = write_configuration(&temp, valid_yaml());
    let configuration = load_user_configuration(&path)
        .expect("saved configuration should load without a session location");

    let diagnostics =
        validate_user_configuration_with_catalog(&configuration, &path, &authored_root);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let emitted = emit_user_configuration_yaml(&configuration)
        .expect("saved configuration should emit canonically");
    assert!(emitted.contains("feature.test/value"));
    assert!(emitted.contains("value: saved"));
    assert!(!emitted.contains("feature.test/destination"));
    assert_eq!(
        parse_user_configuration(&emitted).expect("emitted configuration should parse"),
        configuration
    );
}

#[test]
fn sidecar_user_configuration_document_remains_editable_with_semantic_errors() {
    let temp = TempDir::new().expect("temp root should be created");
    let authored_root = write_authored_root(&temp, false);
    let path = write_configuration(
        &temp,
        "schema_version: 3\nkind: user_configuration\nid: test.default\nname: Test Default\ndevice_plan: test.plan\nselected_recipes: [feature.test]\nbindings:\n  feature.test/value:\n    value: invalid\ncompatibility:\n  device_plan:\n    id: test.plan\n    label: Test plan\n    fingerprint: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n  recipes: []\n",
    );
    let requests = [
        json!({
            "id": "open",
            "type": "openUserConfiguration",
            "payload": {
                "path": path,
                "authoredRoot": authored_root,
            }
        }),
        json!({
            "id": "set",
            "type": "setUserConfigurationBinding",
            "payload": {
                "documentId": "doc-1",
                "key": "feature.test/value",
                "value": "saved",
            }
        }),
        json!({
            "id": "clear-recipes",
            "type": "setUserConfigurationSelectedRecipes",
            "payload": {
                "documentId": "doc-1",
                "selectedRecipes": [],
            }
        }),
        json!({
            "id": "emit",
            "type": "emitUserConfigurationYaml",
            "payload": { "documentId": "doc-1" }
        }),
    ];
    let input = format!(
        "{}\n",
        requests
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    );
    let responses = jsonl::process_jsonl(&input)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();

    assert_eq!(responses.len(), 4);
    assert_eq!(responses[0]["ok"], true);
    assert!(responses[0]["result"]["document"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .any(|diagnostic| diagnostic["code"] == "invalid_enum_value"));
    assert_eq!(responses[1]["ok"], true);
    assert_eq!(
        responses[1]["result"]["document"]["configuration"]["bindings"]["feature.test/value"],
        "saved"
    );
    assert_eq!(responses[2]["ok"], true);
    assert_eq!(
        responses[2]["result"]["document"]["configuration"]["selectedRecipes"],
        json!([])
    );
    assert_eq!(responses[3]["ok"], true);
    assert!(responses[3]["result"]["yaml"]
        .as_str()
        .unwrap()
        .contains("selected_recipes: []"));
}

#[test]
fn create_with_bindings_and_save_as_identity_preserve_portable_intent() {
    let temp = TempDir::new().expect("temp root should be created");
    let authored_root = write_authored_root(&temp, false);
    let original = temp.path().join("original.yaml");
    let copy = temp.path().join("copy.yaml");
    let requests = [
        json!({
            "id": "create",
            "type": "createUserConfiguration",
            "payload": {
                "path": original,
                "configurationId": "saved.original",
                "name": "Original",
                "devicePlan": "test.plan",
                "selectedRecipes": ["feature.test"],
                "bindings": { "feature.test/value": "saved" },
                "authoredRoot": authored_root,
            }
        }),
        json!({
            "id": "save-as",
            "type": "saveUserConfigurationAs",
            "payload": {
                "documentId": "doc-1",
                "path": copy,
                "configurationId": "saved.copy",
                "name": "Copy",
            }
        }),
    ];
    let input = format!(
        "{}\n",
        requests
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    );
    let responses = jsonl::process_jsonl(&input)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();

    assert_eq!(responses[0]["ok"], true, "{:#}", responses[0]);
    assert_eq!(
        responses[0]["result"]["document"]["configuration"]["bindings"]["feature.test/value"],
        "saved"
    );
    assert_eq!(responses[1]["ok"], true, "{:#}", responses[1]);
    assert_eq!(
        responses[1]["result"]["document"]["configuration"]["id"],
        "saved.copy"
    );
    assert_eq!(
        responses[1]["result"]["document"]["configuration"]["name"],
        "Copy"
    );
    assert_eq!(
        responses[1]["result"]["document"]["configuration"]["compatibility"],
        responses[0]["result"]["document"]["configuration"]["compatibility"],
        "persistence identity changes must not alter semantic fingerprints"
    );
    assert!(fs::read_to_string(&original)
        .unwrap()
        .contains("id: saved.original"));
    let copy_text = fs::read_to_string(&copy).unwrap();
    assert!(copy_text.contains("id: saved.copy"));
    assert!(copy_text.contains("feature.test/value"));
}

#[test]
fn failed_save_as_keeps_the_current_document_identity_and_path() {
    let temp = TempDir::new().expect("temp root should be created");
    let path = write_configuration(&temp, valid_yaml());
    let root = write_authored_root(&temp, false);
    let missing = temp.path().join("missing").join("copy.yaml");
    let requests = [
        json!({
            "id": "open",
            "type": "openUserConfiguration",
            "payload": { "path": path, "authoredRoot": root }
        }),
        json!({
            "id": "save-as",
            "type": "saveUserConfigurationAs",
            "payload": {
                "documentId": "doc-1",
                "path": missing,
                "configurationId": "saved.failed-copy",
                "name": "Failed Copy",
            }
        }),
        json!({
            "id": "get",
            "type": "getUserConfigurationDocument",
            "payload": { "documentId": "doc-1" }
        }),
    ];
    let input = format!(
        "{}\n",
        requests
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    );
    let responses = jsonl::process_jsonl(&input)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();

    assert_eq!(responses[1]["ok"], false);
    assert_eq!(
        responses[1]["error"]["details"]["reason"],
        "user_configuration_io"
    );
    assert!(!missing.exists());
    assert_eq!(
        responses[2]["result"]["document"]["configuration"]["id"],
        "test.default"
    );
    assert_eq!(
        responses[2]["result"]["document"]["configuration"]["name"],
        "Test Default"
    );
    assert_eq!(
        responses[2]["result"]["document"]["path"],
        responses[0]["result"]["document"]["path"]
    );
}

#[test]
fn save_as_collision_preserves_source_destination_and_live_identity() {
    let temp = TempDir::new().expect("temp root should be created");
    let source = write_configuration(&temp, valid_yaml());
    let source_before = fs::read(&source).unwrap();
    let destination = temp.path().join("existing.yaml");
    fs::write(&destination, b"existing destination\n").unwrap();
    let root = write_authored_root(&temp, false);
    let mut document = UserConfigurationDocument::open(&source, root.to_str()).unwrap();

    let error = document
        .save_as_with_identity(&destination, Some("saved.copy"), Some("Copy"))
        .expect_err("an existing destination must not be overwritten");

    assert_eq!(error.code, "user_configuration_io");
    assert_eq!(fs::read(&source).unwrap(), source_before);
    assert_eq!(fs::read(&destination).unwrap(), b"existing destination\n");
    assert_eq!(document.path(), source.canonicalize().unwrap());
    assert_eq!(document.configuration().id, "test.default");
    assert_eq!(document.configuration().name, "Test Default");
}

#[test]
fn legacy_v1_and_v2_are_rejected_without_rewriting_source_bytes() {
    let temp = TempDir::new().expect("temp root should be created");
    let _authored_root = write_authored_root(&temp, false);
    for version in [1, 2] {
        let legacy = valid_yaml().replacen(
            "schema_version: 3",
            &format!("schema_version: {version}"),
            1,
        );
        let path = write_configuration(&temp, &legacy);
        let original = fs::read(&path).unwrap();
        let error = UserConfigurationDocument::open(&path, None).unwrap_err();
        assert_eq!(error.code, "user_configuration_legacy_format");
        assert_eq!(fs::read(&path).unwrap(), original);
    }
}

#[test]
fn inline_legacy_versions_are_rejected_with_a_typed_error() {
    for version in [1, 2] {
        let document = json!({
            "schema_version": version,
            "kind": "user_configuration",
            "id": "legacy.default",
            "name": "Legacy default",
            "device_plan": "test.plan",
            "selected_recipes": [],
            "bindings": {},
        });
        let error = parse_inline_user_configuration(&document)
            .expect_err("inline legacy versions must be rejected");
        assert_eq!(error.code, "user_configuration_legacy_format");
    }
}

#[test]
fn save_rejects_legacy_bytes_replacing_an_open_v3_document() {
    for version in [1, 2] {
        let temp = TempDir::new().expect("temp root should be created");
        let authored_root = write_authored_root(&temp, false);
        let path = temp.path().join("configuration.yaml");
        let mut document = UserConfigurationDocument::create(
            &path,
            "test.default",
            "Test Default",
            "test.plan",
            vec!["feature.test".to_string()],
            Default::default(),
            Some(authored_root.to_str().unwrap()),
        )
        .expect("current document should be created with a baseline");
        document
            .set_binding("feature.test/value", Some(json!("saved")))
            .unwrap();
        let identity = document.configuration().id.clone();
        let path_before = document.path().to_path_buf();
        let legacy = valid_yaml().replacen(
            "schema_version: 3",
            &format!("schema_version: {version}"),
            1,
        );
        fs::write(&path, &legacy).expect("legacy replacement should be written");

        let error = document
            .save()
            .expect_err("save must refuse legacy bytes observed at the destination");

        assert_eq!(error.code, "user_configuration_legacy_format");
        assert_eq!(fs::read(&path).unwrap(), legacy.as_bytes());
        assert_eq!(document.path(), path_before);
        assert_eq!(document.configuration().id, identity);
        assert!(document.is_dirty());
    }
}

#[cfg(unix)]
#[test]
fn save_rejects_fifo_replacing_an_open_v3_document_without_blocking() {
    const CHILD_MODE: &str = "EMUCHEF_FIFO_SAVE_CHILD_DIR";
    if let Some(directory) = std::env::var_os(CHILD_MODE) {
        save_fifo_child(Path::new(&directory));
        return;
    }

    let temp = TempDir::new().unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("save_rejects_fifo_replacing_an_open_v3_document_without_blocking")
        .arg("--nocapture")
        .env(CHILD_MODE, temp.path())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "FIFO child failed with {status}");
            return;
        }
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            let status = child.wait().unwrap();
            panic!("FIFO child exceeded its five-second test deadline and was reaped ({status})");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[cfg(unix)]
fn save_fifo_child(directory: &Path) {
    use std::ffi::CString;
    use std::os::unix::{ffi::OsStrExt, fs::FileTypeExt};

    fs::create_dir_all(directory).unwrap();
    let temp = TempDir::new_in(directory).unwrap();
    let authored_root = write_authored_root(&temp, false);
    let path = temp.path().join("configuration.yaml");
    let mut document = UserConfigurationDocument::create(
        &path,
        "test.default",
        "Test Default",
        "test.plan",
        vec!["feature.test".to_string()],
        Default::default(),
        Some(authored_root.to_str().unwrap()),
    )
    .unwrap();
    document
        .set_binding("feature.test/value", Some(json!("saved")))
        .unwrap();
    let identity = document.configuration().id.clone();
    let path_before = document.path().to_path_buf();
    fs::remove_file(&path).unwrap();
    let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);

    let error = document
        .save()
        .expect_err("FIFO destination must refuse promptly");
    assert_eq!(error.code, "user_configuration_destination_unclassifiable");
    assert!(fs::symlink_metadata(&path).unwrap().file_type().is_fifo());
    assert_eq!(document.path(), path_before);
    assert_eq!(document.configuration().id, identity);
    assert!(document.is_dirty());
}

#[test]
fn save_rejects_an_unclassifiable_destination_without_changing_bytes_or_state() {
    let temp = TempDir::new().expect("temp root should be created");
    let authored_root = write_authored_root(&temp, false);
    let path = temp.path().join("configuration.yaml");
    let mut document = UserConfigurationDocument::create(
        &path,
        "test.default",
        "Test Default",
        "test.plan",
        vec!["feature.test".to_string()],
        Default::default(),
        Some(authored_root.to_str().unwrap()),
    )
    .expect("current document should be created with a baseline");
    document
        .set_binding("feature.test/value", Some(json!("saved")))
        .unwrap();
    let identity = document.configuration().id.clone();
    let path_before = document.path().to_path_buf();
    let malformed = b"schema_version: 3\nkind: user_configuration\nbroken: [\n";
    fs::write(&path, malformed).expect("malformed replacement should be written");

    let error = document
        .save()
        .expect_err("an unclassifiable destination must be preserved");

    assert_eq!(error.code, "user_configuration_destination_unclassifiable");
    assert_eq!(fs::read(&path).unwrap(), malformed);
    assert_eq!(document.path(), path_before);
    assert_eq!(document.configuration().id, identity);
    assert!(document.is_dirty());
}

#[test]
fn save_repairs_a_parseable_v3_header_with_invalid_document_fields() {
    let temp = TempDir::new().expect("temp root should be created");
    let authored_root = write_authored_root(&temp, false);
    let path = temp.path().join("configuration.yaml");
    let mut document = UserConfigurationDocument::create(
        &path,
        "test.default",
        "Test Default",
        "test.plan",
        vec!["feature.test".to_string()],
        Default::default(),
        Some(authored_root.to_str().unwrap()),
    )
    .expect("current document should be created with a baseline");
    document
        .set_binding("feature.test/value", Some(json!("saved")))
        .unwrap();
    fs::write(
        &path,
        "schema_version: 3\nkind: user_configuration\ninvalid-substantive-field: [legacy editor damage]\n",
    )
    .expect("parseable V3 header replacement should be written");

    document
        .save()
        .expect("a parseable V3 header remains repairable by Save");

    let saved = load_user_configuration(&path).expect("Save should restore a valid V3 document");
    assert_eq!(saved.id, "test.default");
    assert_eq!(saved.bindings["feature.test/value"], json!("saved"));
    assert!(!document.is_dirty());
}

#[test]
fn create_requires_catalog_root_for_a_current_baseline() {
    let temp = TempDir::new().expect("temp root should be created");
    let path = temp.path().join("configuration.yaml");
    let error = UserConfigurationDocument::create(
        &path,
        "test.default",
        "Test Default",
        "test.plan",
        vec!["feature.test".to_string()],
        Default::default(),
        None,
    )
    .expect_err("new current documents require a catalog-backed baseline");
    assert_eq!(error.code, "user_configuration_catalog_root_required");
    assert!(!path.exists());
}

#[test]
fn selected_app_authority_errors_block_create_for_direct_and_dependency_recipes() {
    for error_code in [
        "app_context_required",
        "app_condition_context_required",
        "app_lifecycle_identity_override_forbidden",
        "app_condition_package_parameter_forbidden",
        "app_target_sync_requires_directory",
    ] {
        for through_dependency in [false, true] {
            let temp = TempDir::new().expect("temp root should be created");
            let authored_root = write_authored_root(&temp, false);
            write_selected_app_authority_case(
                &authored_root,
                error_code,
                through_dependency,
                true,
                "sync",
            );
            let path = temp.path().join("configuration.yaml");
            let configuration =
                parse_user_configuration(valid_yaml()).expect("configuration fixture should load");

            let projection_error =
                build_compatibility_baseline(&configuration, &path, &authored_root)
                    .expect_err("invalid selected app authority must fail baseline creation");
            assert_eq!(projection_error.code, error_code);

            let create_error = UserConfigurationDocument::create(
                &path,
                "test.default",
                "Test Default",
                "test.plan",
                vec!["feature.test".to_string()],
                Default::default(),
                Some(authored_root.to_str().unwrap()),
            )
            .expect_err("invalid selected app authority must fail Create");
            assert_eq!(create_error.code, error_code);
            assert!(!path.exists());
        }
    }
}

#[test]
fn selected_app_authority_errors_block_save_without_changing_bytes_or_dirty_state() {
    for error_code in [
        "app_context_required",
        "app_condition_context_required",
        "app_lifecycle_identity_override_forbidden",
        "app_condition_package_parameter_forbidden",
        "app_target_sync_requires_directory",
    ] {
        for through_dependency in [false, true] {
            let temp = TempDir::new().expect("temp root should be created");
            let authored_root = write_authored_root(&temp, false);
            write_selected_app_authority_case(
                &authored_root,
                error_code,
                through_dependency,
                false,
                "merge",
            );
            let path = temp.path().join("configuration.yaml");
            let mut document = UserConfigurationDocument::create(
                &path,
                "test.default",
                "Test Default",
                "test.plan",
                vec!["feature.test".to_string()],
                Default::default(),
                Some(authored_root.to_str().unwrap()),
            )
            .expect("valid selected app authority should create a V3 document");
            let original_bytes = fs::read(&path).expect("created bytes should be readable");
            document
                .set_binding("feature.test/value", Some(json!("saved")))
                .expect("binding should become dirty");
            let current_yaml = document.yaml().to_string();

            write_selected_app_authority_case(
                &authored_root,
                error_code,
                through_dependency,
                true,
                "sync",
            );
            let error = document
                .save()
                .expect_err("invalid selected app authority must block Save");

            assert_eq!(error.code, error_code);
            assert_eq!(fs::read(&path).unwrap(), original_bytes);
            assert_eq!(document.yaml(), current_yaml);
            assert!(document.is_dirty());
        }
    }
}

#[test]
fn file_target_merge_remains_valid_for_v3_baseline_creation() {
    let temp = TempDir::new().expect("temp root should be created");
    let authored_root = write_authored_root(&temp, false);
    write_selected_app_authority_case(
        &authored_root,
        "app_target_sync_requires_directory",
        false,
        true,
        "merge",
    );
    let path = temp.path().join("configuration.yaml");

    let document = UserConfigurationDocument::create(
        &path,
        "test.default",
        "Test Default",
        "test.plan",
        vec!["feature.test".to_string()],
        Default::default(),
        Some(authored_root.to_str().unwrap()),
    )
    .expect("a file target supports merge policy");

    assert!(document.configuration().compatibility.is_some());
    assert!(path.exists());
}

#[test]
fn missing_selected_permission_set_fails_before_baseline_creation() {
    let temp = TempDir::new().expect("temp root should be created");
    let authored_root = write_authored_root(&temp, false);
    fs::write(
        authored_root.join("apps/test.app.yaml"),
        "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\npackage_id: com.example.test\npermission_sets:\n  baseline:\n    runtime:\n      - permission: android.permission.POST_NOTIFICATIONS\n",
    )
    .expect("app permission set should be written");
    fs::write(
        authored_root.join("recipes/feature.test.yaml"),
        "schema_version: 1\nkind: recipe\nid: feature.test\nname: Feature test\nrecipe_dependencies: []\nprovides: {features: []}\ninputs: {}\nartifacts: {}\nsteps:\n  - id: permissions\n    type: grant_permissions\n    name: Grant permissions\n    user_toggleable: false\n    app_ref: test.app\n    params:\n      permission_set: elevated\n",
    )
    .expect("permission Recipe should be written");
    let path = write_configuration(&temp, valid_yaml());
    let configuration = load_user_configuration(&path).unwrap();

    let error = build_compatibility_baseline(&configuration, &path, &authored_root)
        .expect_err("missing selected permission set must fail baseline creation");
    assert_eq!(error.code, "permission_set_missing");

    let app_path = authored_root.join("apps/test.app.yaml");
    fs::write(
        &app_path,
        "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\npackage_id: com.example.test\npermission_sets:\n  baseline:\n    runtime:\n      - permission: android.permission.POST_NOTIFICATIONS\n  elevated:\n    runtime:\n      - permission: android.permission.WRITE_SECURE_SETTINGS\n",
    )
    .expect("selected permission set should be added");
    assert!(build_compatibility_baseline(&configuration, &path, &authored_root).is_ok());
}

#[test]
fn permission_set_without_app_reference_fails_before_baseline_creation() {
    let temp = TempDir::new().expect("temp root should be created");
    let authored_root = write_authored_root(&temp, false);
    fs::write(
        authored_root.join("recipes/feature.test.yaml"),
        "schema_version: 1\nkind: recipe\nid: feature.test\nname: Feature test\nrecipe_dependencies: []\nprovides: {features: []}\ninputs: {}\nartifacts: {}\nsteps:\n  - id: permissions\n    type: grant_permissions\n    name: Grant permissions\n    user_toggleable: false\n    params:\n      permission_set: baseline\n",
    )
    .expect("permission Recipe should be written");
    let path = write_configuration(&temp, valid_yaml());
    let configuration = load_user_configuration(&path).unwrap();

    let error = build_compatibility_baseline(&configuration, &path, &authored_root)
        .expect_err("a selected App Definition permission set requires app_ref");

    assert_eq!(error.code, "permission_app_ref_required");
}

#[test]
fn app_aware_permission_step_without_selected_set_fails_before_baseline_creation() {
    let temp = TempDir::new().expect("temp root should be created");
    let authored_root = write_authored_root(&temp, false);
    fs::write(
        authored_root.join("apps/test.app.yaml"),
        "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\npackage_id: com.example.test\npermission_sets:\n  baseline:\n    runtime: []\n",
    )
    .expect("valid App Definition should be written");
    fs::write(
        authored_root.join("recipes/feature.test.yaml"),
        "schema_version: 1\nkind: recipe\nid: feature.test\nname: Feature test\nrecipe_dependencies: []\nprovides: {features: []}\ninputs: {}\nartifacts: {}\nsteps:\n  - id: permissions\n    type: grant_permissions\n    name: Grant permissions\n    user_toggleable: false\n    app_ref: test.app\n    params:\n      policy:\n        on_failure: fail\n",
    )
    .expect("permission Recipe should be written");
    let path = write_configuration(&temp, valid_yaml());
    let configuration = load_user_configuration(&path).unwrap();

    let error = build_compatibility_baseline(&configuration, &path, &authored_root)
        .expect_err("an app-aware permission step must select a permission set");

    assert_eq!(error.code, "missing_required_param");
}

#[test]
fn authored_contract_fingerprints_ignore_labels_and_resolved_values() {
    let temp = TempDir::new().expect("temp root should be created");
    let authored_root = write_authored_root(&temp, false);
    let path = write_configuration(&temp, valid_yaml());
    let mut first_configuration = load_user_configuration(&path).unwrap();
    let first = build_compatibility_baseline(&first_configuration, &path, &authored_root).unwrap();

    first_configuration
        .bindings
        .insert("feature.test/value".to_string(), json!("explicit"));
    fs::write(
        authored_root.join("recipes/feature.test.yaml"),
        fs::read_to_string(authored_root.join("recipes/feature.test.yaml"))
            .unwrap()
            .replace("name: Feature test", "name: Renamed presentation only"),
    )
    .unwrap();
    fs::write(
        authored_root.join("device_plans/test.plan.yaml"),
        fs::read_to_string(authored_root.join("device_plans/test.plan.yaml"))
            .unwrap()
            .replace("name: Test plan", "name: New display label"),
    )
    .unwrap();
    write_test_app_definition(
        &authored_root,
        "unused.app",
        "com.example.unused",
        "Unused app",
        "user_provided",
    );
    let second = build_compatibility_baseline(&first_configuration, &path, &authored_root).unwrap();

    assert_eq!(
        first.device_plan.fingerprint,
        second.device_plan.fingerprint
    );
    assert_eq!(first.recipes[0].fingerprint, second.recipes[0].fingerprint);
    assert_eq!(
        first.recipes[0].inputs[0].fingerprint,
        second.recipes[0].inputs[0].fingerprint
    );
    first_configuration.compatibility = Some(first);
    assert_eq!(
        compatibility_baseline_state(&first_configuration, &second),
        CompatibilityBaselineState::Unchanged
    );
}

#[test]
fn condition_only_target_location_path_and_kind_are_fingerprinted() {
    let temp = TempDir::new().expect("temp root should be created");
    let authored_root = write_authored_root(&temp, false);
    let path = write_configuration(&temp, valid_yaml());
    let configuration = load_user_configuration(&path).unwrap();
    write_target_condition_fixture(&authored_root, "directory", "shared_storage", "Demo/system");
    let original = build_compatibility_baseline(&configuration, &path, &authored_root).unwrap();

    for (kind, location, target_path) in [
        ("file", "shared_storage", "Demo/system"),
        ("directory", "app_data", "Demo/system"),
        ("directory", "shared_storage", "Demo/other"),
    ] {
        write_target_condition_fixture(&authored_root, kind, location, target_path);
        let changed = build_compatibility_baseline(&configuration, &path, &authored_root).unwrap();
        assert_ne!(
            original.recipes[0].fingerprint,
            changed.recipes[0].fingerprint,
            "condition-only target change {kind}/{location}/{target_path} must change the Recipe fingerprint"
        );
    }

    write_target_condition_fixture(&authored_root, "directory", "shared_storage", "Demo/system");
    let without_unrelated =
        build_compatibility_baseline(&configuration, &path, &authored_root).unwrap();
    fs::write(
        authored_root.join("apps/test.app.yaml"),
        fs::read_to_string(authored_root.join("apps/test.app.yaml"))
            .unwrap()
            .replace(
                "path: files/unrelated.cfg",
                "path: files/renamed-unrelated.cfg",
            ),
    )
    .unwrap();
    let unrelated_changed =
        build_compatibility_baseline(&configuration, &path, &authored_root).unwrap();
    assert_eq!(
        without_unrelated.recipes[0].fingerprint, unrelated_changed.recipes[0].fingerprint,
        "an unrelated App Target must not affect the selected Recipe fingerprint"
    );

    let recipe_path = authored_root.join("recipes/feature.test.yaml");
    fs::write(
        &recipe_path,
        fs::read_to_string(&recipe_path)
            .unwrap()
            .replace("app_target: selected", "app_target: missing"),
    )
    .unwrap();
    let error = build_compatibility_baseline(&configuration, &path, &authored_root)
        .expect_err("a missing selected condition-only target must fail before hashing");
    assert!(error.message.contains("App Target"), "{error}");
}

#[test]
fn missing_transitive_app_definition_fails_before_baseline_creation() {
    let temp = TempDir::new().expect("temp root should be created");
    let authored_root = write_authored_root(&temp, false);
    let path = write_configuration(&temp, valid_yaml());
    let configuration = load_user_configuration(&path).unwrap();
    write_test_app_definition(
        &authored_root,
        "test.app",
        "com.example.test",
        "Test app",
        "latest_release",
    );
    let root_recipe_path = authored_root.join("recipes/feature.test.yaml");
    fs::write(
        &root_recipe_path,
        fs::read_to_string(&root_recipe_path).unwrap().replace(
            "recipe_dependencies: []",
            "recipe_dependencies: [feature.dep]",
        ),
    )
    .unwrap();
    let dependency_path = authored_root.join("recipes/feature.dep.yaml");
    fs::write(
        &dependency_path,
        "schema_version: 1\nkind: recipe\nid: feature.dep\nname: Dependency\nrecipe_dependencies: []\nprovides: {features: []}\ninputs: {}\nartifacts:\n  installer:\n    type: app_artifact\n    app_ref: test.app\n    artifact: apk\nsteps: []\n",
    )
    .unwrap();
    assert!(build_compatibility_baseline(&configuration, &path, &authored_root).is_ok());

    fs::write(
        dependency_path,
        "schema_version: 1\nkind: recipe\nid: feature.dep\nname: Dependency\nrecipe_dependencies: []\nprovides: {features: []}\ninputs: {}\nartifacts:\n  installer:\n    type: app_artifact\n    app_ref: missing.app\n    artifact: apk\nsteps: []\n",
    )
    .unwrap();
    let error = build_compatibility_baseline(&configuration, &path, &authored_root)
        .expect_err("a missing dependency App Definition must fail before hashing");
    assert!(error.message.contains("App Definition"), "{error}");
}

#[test]
fn missing_transitive_app_artifact_fails_before_baseline_creation() {
    let temp = TempDir::new().expect("temp root should be created");
    let authored_root = write_authored_root(&temp, false);
    let path = write_configuration(&temp, valid_yaml());
    let configuration = load_user_configuration(&path).unwrap();
    write_test_app_definition(
        &authored_root,
        "test.app",
        "com.example.test",
        "Test app",
        "user_provided",
    );
    fs::write(
        authored_root.join("recipes/feature.test.yaml"),
        fs::read_to_string(authored_root.join("recipes/feature.test.yaml"))
            .unwrap()
            .replace(
                "recipe_dependencies: []",
                "recipe_dependencies: [feature.dep]",
            ),
    )
    .unwrap();
    fs::write(
        authored_root.join("recipes/feature.dep.yaml"),
        "schema_version: 1\nkind: recipe\nid: feature.dep\nname: Dependency\nrecipe_dependencies: []\nprovides: {features: []}\ninputs: {}\nartifacts:\n  installer:\n    type: app_artifact\n    app_ref: test.app\n    artifact: missing-apk\nsteps: []\n",
    )
    .unwrap();

    let error = build_compatibility_baseline(&configuration, &path, &authored_root)
        .expect_err("a missing selected App Artifact must fail before hashing");
    assert_eq!(error.code, "app_artifact_unknown");
    assert!(error.message.contains("test.app/missing-apk"), "{error}");
}

#[test]
fn selected_launch_requires_launcher_activity_before_write_and_ignores_unused_apps() {
    let temp = TempDir::new().expect("temp root should be created");
    let authored_root = temp.path().join("authored");
    for directory in ["recipes", "device_plans", "device_profiles", "apps"] {
        fs::create_dir_all(authored_root.join(directory)).unwrap();
    }
    fs::write(
        authored_root.join("recipes/launch.recipe.yaml"),
        "schema_version: 1\nkind: recipe\nid: launch.recipe\nname: Launch recipe\nrecipe_dependencies: []\nprovides: {features: []}\ninputs: {}\nartifacts: {}\nartifact_groups: {}\nsteps:\n  - id: launch\n    type: launch_app\n    name: Launch selected app\n    user_toggleable: false\n    app_ref: selected.app\n    dependencies: []\n    constraints: {capabilities: [app_launch], conflicts_with: []}\n    skip_if: []\n    params: {}\n    verify: []\n",
    )
    .unwrap();
    fs::write(
        authored_root.join("device_profiles/test.profile.yaml"),
        "schema_version: 1\nkind: device_profile\nid: test.profile\nname: Test profile\nmatch: {}\ncapability_defaults: {adb_available: true, apk_install: true, shared_storage_write: true, app_launch: true, shell_command: true, package_remove_for_user: false, root_shell: false, app_data_write: false}\ndevice_tags: []\n",
    )
    .unwrap();
    fs::write(
        authored_root.join("device_plans/test.plan.yaml"),
        "schema_version: 1\nkind: device_plan\nid: test.plan\nname: Test plan\ndevice_profile_ref: test.profile\nrecipes:\n  - recipe_ref: launch.recipe\n    selected_by_default: true\ndefaults: {}\noverrides: {}\n",
    )
    .unwrap();
    let selected_app_path = authored_root.join("apps/selected.app.yaml");
    fs::write(
        &selected_app_path,
        "schema_version: 1\nkind: app_definition\nid: selected.app\nname: Selected app\npackage_id: com.example.selected\nlauncher_activity: com.example.selected.MainActivity\n",
    )
    .unwrap();
    fs::write(
        authored_root.join("apps/unused.app.yaml"),
        "schema_version: 1\nkind: app_definition\nid: unused.app\nname: Unused app\npackage_id: com.example.unused\n",
    )
    .unwrap();

    let valid_path = temp.path().join("valid.yaml");
    UserConfigurationDocument::create(
        &valid_path,
        "saved.valid",
        "Saved valid",
        "test.plan",
        vec!["launch.recipe".to_string()],
        Default::default(),
        Some(authored_root.to_str().unwrap()),
    )
    .expect("an unused App Definition without launch metadata must not block the write");

    let selected_app = fs::read_to_string(&selected_app_path).unwrap();
    fs::write(
        &selected_app_path,
        selected_app.replace("launcher_activity: com.example.selected.MainActivity\n", ""),
    )
    .unwrap();
    let invalid_path = temp.path().join("missing-launcher.yaml");
    let error = UserConfigurationDocument::create(
        &invalid_path,
        "saved.invalid",
        "Saved invalid",
        "test.plan",
        vec!["launch.recipe".to_string()],
        Default::default(),
        Some(authored_root.to_str().unwrap()),
    )
    .expect_err("selected launch without a launcher activity must fail before writing");

    assert_eq!(error.code, "app_launcher_activity_required");
    assert!(!invalid_path.exists());
}

#[test]
fn selected_file_exists_condition_rejects_directory_target_before_write() {
    let temp = TempDir::new().expect("temp root should be created");
    let authored_root = write_authored_root(&temp, false);
    write_target_condition_fixture(&authored_root, "directory", "shared_storage", "Demo/system");
    let recipe_path = authored_root.join("recipes/feature.test.yaml");
    fs::write(
        &recipe_path,
        fs::read_to_string(&recipe_path)
            .unwrap()
            .replace("type: path_exists", "type: file_exists"),
    )
    .unwrap();
    let path = temp.path().join("invalid-target-kind.yaml");

    let error = UserConfigurationDocument::create(
        &path,
        "saved.invalid-target-kind",
        "Saved invalid target kind",
        "test.plan",
        vec!["feature.test".to_string()],
        Default::default(),
        Some(authored_root.to_str().unwrap()),
    )
    .expect_err("a file_exists condition cannot select a directory App Target");

    assert_eq!(error.code, "app_target_kind_invalid");
    assert!(!path.exists());
}

#[test]
fn transitive_dependency_order_is_preserved_in_the_compatibility_snapshot() {
    let temp = TempDir::new().expect("temp root should be created");
    let authored_root = write_authored_root(&temp, false);
    let path = write_configuration(&temp, valid_yaml());
    let configuration = load_user_configuration(&path).unwrap();
    for id in ["feature.first", "feature.second"] {
        fs::write(
            authored_root.join(format!("recipes/{id}.yaml")),
            format!(
                "schema_version: 1\nkind: recipe\nid: {id}\nname: {id}\nrecipe_dependencies: []\nprovides: {{features: []}}\ninputs: {{}}\nartifacts: {{}}\nsteps:\n  - id: wait\n    type: wait\n    name: Wait\n    user_toggleable: false\n    dependencies: []\n    constraints: {{capabilities: [], conflicts_with: []}}\n    skip_if: []\n    params: {{duration_ms: 1}}\n    verify: []\n"
            ),
        )
        .unwrap();
    }
    let root_recipe_path = authored_root.join("recipes/feature.test.yaml");
    let root_recipe = fs::read_to_string(&root_recipe_path).unwrap();
    fs::write(
        &root_recipe_path,
        root_recipe.replace(
            "recipe_dependencies: []",
            "recipe_dependencies: [feature.first, feature.second]",
        ),
    )
    .unwrap();
    let first = build_compatibility_baseline(&configuration, &path, &authored_root).unwrap();
    let first_order = first
        .recipes
        .iter()
        .map(|recipe| recipe.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        first_order,
        vec!["feature.first", "feature.second", "feature.test"]
    );

    let root_recipe = fs::read_to_string(&root_recipe_path).unwrap();
    fs::write(
        root_recipe_path,
        root_recipe.replace(
            "recipe_dependencies: [feature.first, feature.second]",
            "recipe_dependencies: [feature.second, feature.first]",
        ),
    )
    .unwrap();
    let reordered = build_compatibility_baseline(&configuration, &path, &authored_root).unwrap();
    let reordered_ids = reordered
        .recipes
        .iter()
        .map(|recipe| recipe.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        reordered_ids,
        vec!["feature.second", "feature.first", "feature.test"]
    );
    assert_ne!(
        first.recipes.last().unwrap().fingerprint,
        reordered.recipes.last().unwrap().fingerprint,
        "dependency declaration order changes the parent Recipe fingerprint"
    );
}

fn selected_template_fixture() -> (
    TempDir,
    PathBuf,
    emuchef_rust_backend::user_configuration::UserConfiguration,
) {
    let temp = TempDir::new().unwrap();
    let root = write_authored_root(&temp, false);
    let path = write_configuration(&temp, valid_yaml());
    let configuration = load_user_configuration(&path).unwrap();
    write_app_configuration_fixture(
        &root,
        "default",
        "video_threaded={{emuchef:threaded}}\n",
        "unused_value={{emuchef:undeclared}}\n",
    );
    (temp, root, configuration)
}

#[test]
fn selected_template_projection_preserves_independent_compatibility_controls() {
    let (temp, root, configuration) = selected_template_fixture();
    let path = temp.path().join("configuration.yaml");
    let original = build_compatibility_baseline(&configuration, &path, &root).unwrap();
    let app_path = root.join("apps/test.app.yaml");
    let app = fs::read_to_string(&app_path).unwrap();
    fs::write(
        &app_path,
        app.replace(
            "{threaded: boolean, alternate: boolean}",
            "{alternate: boolean, threaded: boolean}",
        ),
    )
    .unwrap();
    let recipe_path = root.join("recipes/feature.test.yaml");
    let recipe = fs::read_to_string(&recipe_path).unwrap();
    fs::write(
        &recipe_path,
        recipe.replace(
            "threaded: threaded\n    alternate: alternate",
            "alternate: alternate\n    threaded: threaded",
        ),
    )
    .unwrap();
    let reordered = build_compatibility_baseline(&configuration, &path, &root).unwrap();
    assert_eq!(
        original.recipes[0].fingerprint,
        reordered.recipes[0].fingerprint
    );

    fs::write(
        root.join("apps/test.app/unused.cfg"),
        "changed unused bytes\n",
    )
    .unwrap();
    let unused_changed = build_compatibility_baseline(&configuration, &path, &root).unwrap();
    assert_eq!(
        original.recipes[0].fingerprint,
        unused_changed.recipes[0].fingerprint
    );

    fs::write(
        root.join("apps/test.app/default.cfg"),
        "video_threaded=false\n",
    )
    .unwrap();
    let selected_changed = build_compatibility_baseline(&configuration, &path, &root).unwrap();
    assert_ne!(
        original.recipes[0].fingerprint,
        selected_changed.recipes[0].fingerprint
    );

    fs::write(
        root.join("apps/test.app/default.cfg"),
        "video_threaded={{emuchef:threaded}}\n",
    )
    .unwrap();
    fs::write(
        &recipe_path,
        fs::read_to_string(&recipe_path)
            .unwrap()
            .replace("threaded: threaded", "threaded: alternate"),
    )
    .unwrap();
    let binding_changed = build_compatibility_baseline(&configuration, &path, &root).unwrap();
    assert_ne!(
        original.recipes[0].fingerprint,
        binding_changed.recipes[0].fingerprint
    );
}

#[test]
fn selected_managed_template_literals_are_validated_without_resolving_placeholders() {
    let (temp, root, configuration) = selected_template_fixture();
    let path = temp.path().join("configuration.yaml");
    let app_path = root.join("apps/test.app.yaml");
    let app = fs::read_to_string(&app_path).unwrap().replace(
        "managed_properties: {}",
        "managed_properties:\n      threaded:\n        path: [video_threaded]\n        type: boolean",
    );
    fs::write(&app_path, app).unwrap();

    fs::write(
        root.join("apps/test.app/default.cfg"),
        "video_threaded=not-a-boolean\n",
    )
    .unwrap();
    let key_value_error = build_compatibility_baseline(&configuration, &path, &root).unwrap_err();
    assert!(
        key_value_error
            .message
            .contains("render_managed_value_invalid"),
        "{key_value_error}"
    );

    fs::write(
        root.join("apps/test.app/default.cfg"),
        "video_threaded={{emuchef:threaded}}\n",
    )
    .unwrap();
    assert!(build_compatibility_baseline(&configuration, &path, &root).is_ok());

    let app = fs::read_to_string(&app_path)
        .unwrap()
        .replace("key_value/v1", "json/v1");
    fs::write(&app_path, app).unwrap();
    fs::write(
        root.join("apps/test.app/default.cfg"),
        r#"{"video_threaded":"not-a-boolean"}"#,
    )
    .unwrap();
    let json_error = build_compatibility_baseline(&configuration, &path, &root).unwrap_err();
    assert!(
        json_error.message.contains("render_managed_value_invalid"),
        "{json_error}"
    );

    fs::write(
        root.join("apps/test.app/default.cfg"),
        r#"{"video_threaded":"{{emuchef:threaded}}"}"#,
    )
    .unwrap();
    assert!(build_compatibility_baseline(&configuration, &path, &root).is_ok());
    fs::write(
        root.join("apps/test.app/default.cfg"),
        r#"{"video_threaded":"{{emuchef:undeclared}}"}"#,
    )
    .unwrap();
    let placeholder_error = build_compatibility_baseline(&configuration, &path, &root).unwrap_err();
    assert!(
        placeholder_error
            .message
            .contains("render_variable_undeclared"),
        "{placeholder_error}"
    );
}

#[test]
fn missing_selected_template_is_rejected_before_baseline_creation() {
    let (temp, root, configuration) = selected_template_fixture();
    let path = temp.path().join("configuration.yaml");
    let original = build_compatibility_baseline(&configuration, &path, &root).unwrap();
    let unused_definition = fs::read_to_string(root.join("apps/test.app.yaml")).unwrap();
    assert!(
        unused_definition.contains("unused:"),
        "fixture must declare unused template"
    );

    fs::remove_file(root.join("apps/test.app/unused.cfg")).unwrap();
    let without_unused = build_compatibility_baseline(&configuration, &path, &root)
        .expect("missing unused template must not block the selected baseline");
    assert_eq!(original, without_unused);

    fs::remove_file(root.join("apps/test.app/default.cfg")).unwrap();
    let error = build_compatibility_baseline(&configuration, &path, &root).unwrap_err();
    assert!(
        error.message.contains("render_template_unavailable"),
        "{error}"
    );
}

#[test]
fn changing_only_one_step_owner_changes_the_recipe_fingerprint() {
    let temp = TempDir::new().unwrap();
    let root = write_authored_root(&temp, false);
    let path = write_configuration(&temp, valid_yaml());
    let configuration = load_user_configuration(&path).unwrap();
    for (app, package) in [
        ("test.app", "com.example.test"),
        ("other.app", "com.example.other"),
    ] {
        write_test_app_definition(&root, app, package, app, "user_provided");
    }

    // Keep both app contracts in the projection regardless of the final step's owner.
    let recipe = root.join("recipes/feature.test.yaml");
    let original = fs::read_to_string(&recipe).unwrap();
    let fingerprint = |owner: &str| {
        let mut steps = String::new();
        for (id, app) in [
            ("first", "test.app"),
            ("second", "other.app"),
            ("last", owner),
        ] {
            steps.push_str(&format!(
                "\n  - id: {id}\n    type: force_stop_app\n    name: Stop app\n    user_toggleable: false\n    app_ref: {app}\n    params: {{}}"
            ));
        }
        fs::write(
            &recipe,
            original.replace("steps: []", &format!("steps:{steps}")),
        )
        .unwrap();
        build_compatibility_baseline(&configuration, &path, &root)
            .unwrap()
            .recipes[0]
            .fingerprint
            .clone()
    };
    assert_ne!(fingerprint("test.app"), fingerprint("other.app"));
}

#[test]
fn authored_app_authority_and_recipe_cache_policy_change_compatibility_fingerprint() {
    let temp = TempDir::new().expect("temp root should be created");
    let authored_root = write_authored_root(&temp, false);
    let path = write_configuration(&temp, valid_yaml());
    let configuration = load_user_configuration(&path).unwrap();

    write_test_app_definition(
        &authored_root,
        "test.app",
        "com.example.test",
        "Test app",
        "user_provided",
    );
    write_test_app_definition(
        &authored_root,
        "other.app",
        "com.example.other",
        "Other app",
        "user_provided",
    );
    write_app_authority_recipe(&authored_root, "test.app", "default");
    let original = build_compatibility_baseline(&configuration, &path, &authored_root).unwrap();

    let recipe = authored_root.join("recipes/feature.test.yaml");
    let valid_install = fs::read_to_string(&recipe).unwrap();
    for (field, reason) in [
        (
            "    input: {ref: inputs.apk_file}\n",
            "app_artifact_input_binding_required",
        ),
        (
            "    dependencies: [resolve]\n",
            "app_install_resolution_dependency_missing",
        ),
    ] {
        fs::write(&recipe, valid_install.replace(field, "")).unwrap();
        let error = build_compatibility_baseline(&configuration, &path, &authored_root)
            .expect_err("the selected APK must have a declared source and resolver");
        assert_eq!(error.code, reason);
    }

    write_app_authority_recipe(&authored_root, "test.app", "none");
    let cache_changed =
        build_compatibility_baseline(&configuration, &path, &authored_root).unwrap();
    assert_ne!(
        original.recipes[0].fingerprint,
        cache_changed.recipes[0].fingerprint
    );

    write_app_authority_recipe(&authored_root, "other.app", "default");
    let mismatch = build_compatibility_baseline(&configuration, &path, &authored_root)
        .expect_err("an install cannot use another app's APK");
    assert_eq!(mismatch.code, "app_install_artifact_provenance_invalid");
    fs::write(
        &recipe,
        valid_install.replace("app_ref: test.app", "app_ref: other.app"),
    )
    .unwrap();
    let install_and_artifact_owner_changed =
        build_compatibility_baseline(&configuration, &path, &authored_root).unwrap();
    assert_ne!(
        original.recipes[0].fingerprint,
        install_and_artifact_owner_changed.recipes[0].fingerprint
    );

    write_app_authority_recipe(&authored_root, "test.app", "default");
    write_test_app_definition(
        &authored_root,
        "test.app",
        "com.example.changed",
        "Test app",
        "user_provided",
    );
    let package_changed =
        build_compatibility_baseline(&configuration, &path, &authored_root).unwrap();
    assert_ne!(
        original.recipes[0].fingerprint,
        package_changed.recipes[0].fingerprint
    );

    write_test_app_definition(
        &authored_root,
        "test.app",
        "com.example.test",
        "Renamed presentation",
        "user_provided",
    );
    let presentation_changed =
        build_compatibility_baseline(&configuration, &path, &authored_root).unwrap();
    assert_eq!(
        original.recipes[0].fingerprint,
        presentation_changed.recipes[0].fingerprint
    );

    write_test_app_definition(
        &authored_root,
        "test.app",
        "com.example.test",
        "Renamed presentation",
        "latest_release",
    );
    let binding = build_compatibility_baseline(&configuration, &path, &authored_root)
        .expect_err("a release artifact cannot bind a local file input");
    assert_eq!(binding.code, "app_artifact_input_binding_unsupported");
    fs::write(
        &recipe,
        fs::read_to_string(&recipe)
            .unwrap()
            .replace("    input: {ref: inputs.apk_file}\n", ""),
    )
    .unwrap();
    let source_changed =
        build_compatibility_baseline(&configuration, &path, &authored_root).unwrap();
    assert_ne!(
        original.recipes[0].fingerprint,
        source_changed.recipes[0].fingerprint
    );
}

#[test]
fn v3_additive_extension_policy_preserves_namespaced_fields_and_reports_unsupported_fields() {
    let fingerprint = "a".repeat(64);
    let text = format!(
        "schema_version: 3\nkind: user_configuration\nid: test.default\nname: Test\ndevice_plan: test.plan\nselected_recipes: []\nbindings: {{}}\ncompatibility:\n  device_plan:\n    id: test.plan\n    label: Test plan\n    fingerprint: {fingerprint}\n  recipes: []\nx-vendor-note: safe additive metadata\nlegacy_extra: pending sanitation\n"
    );
    let parsed = parse_user_configuration(&text).unwrap();
    assert_eq!(parsed.extensions["x-vendor-note"], "safe additive metadata");
    assert_eq!(parsed.extensions["legacy_extra"], "pending sanitation");
    assert_eq!(parsed.unsupported_extensions, vec!["legacy_extra"]);

    let prohibited = text.replace(
        "legacy_extra: pending sanitation",
        "execution_handle: forbidden",
    );
    assert!(parse_user_configuration(&prohibited)
        .unwrap_err()
        .message
        .contains("prohibited authority field"));
}
