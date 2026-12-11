use std::cell::Cell;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::artifact_resolver::artifact_local_filename;
use crate::executor::identity::IdentityCheckPhase;
use crate::executor::{
    adb::{AdbCommandError, FakeAdbCommandExecutor, RealAdbDevice},
    map_adb_error, validate_restricted_execution_plan, DeviceOperationKind, DryRunExecutorAdapters,
    ExecutorAdapters, ExecutorRunner, OperationLifecycle, PermissionOperation, StepFailureKind,
};
use crate::model::OrderedMap;
use crate::owned_process::{ProcessCleanup, ProcessFailureKind, ProcessOperation};
use crate::planner::{
    plan_execution, DeviceContext, ExecutionAppSnapshot, ExecutionArtifact,
    ExecutionDevicePlanSnapshot, ExecutionInputValue, ExecutionParamValue, ExecutionPlan,
    ExecutionPlanSource, ExecutionResolvedInputSnapshot, ExecutionStep, ExecutionStepCondition,
    ExecutionStepConstraints, PermissionActionApplicability, PermissionFailurePolicy,
    PermissionNotApplicableReason, PermissionPlan, PermissionPlanAction, PermissionSetKind,
    PlannerInput, RuntimeCapabilities, RuntimeValue, TargetDeviceBinding,
};
use crate::storage_targets::{StorageTargetBinding, StorageTargetVolumeKind};

fn local_input_app_install_plan(
    apk_path: &Path,
    package_id: &str,
    provenance: Option<crate::planner::ExecutionArtifactAppProvenance>,
) -> ExecutionPlan {
    let input_id = "example.recipe/user_apk";
    let mut execution_plan = app_context_install_plan(String::new(), package_id, provenance);
    execution_plan.artifacts[0].source = crate::planner::ExecutionArtifactSource::LocalInput {
        input_id: input_id.to_string(),
    };
    execution_plan.inputs = vec![ExecutionInputValue {
        id: input_id.to_string(),
        value: RuntimeValue {
            type_name: "file_path".to_string(),
            value: json!(apk_path),
            location: Some("host".to_string()),
        },
    }];
    execution_plan
}

fn golden_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("compatibility_goldens_v1")
        .join(name)
}

fn read_golden(name: &str) -> Value {
    let text =
        fs::read_to_string(golden_path(name)).expect("Compatibility fixture should be readable");
    serde_json::from_str(&text).expect("Compatibility fixture should be valid JSON")
}

fn fixture_device_context() -> DeviceContext {
    DeviceContext {
        manufacturer: "Example".to_string(),
        model: "Example".to_string(),
        android_version: 13,
        android_api_level: Some(33),
        device_tags: Vec::new(),
        root_shell_mode: None,
    }
}

fn fixture_runtime_capabilities() -> RuntimeCapabilities {
    RuntimeCapabilities {
        adb_available: true,
        apk_install: true,
        shared_storage_write: true,
        app_launch: true,
        shell_command: true,
        package_remove_for_user: false,
        root_shell: true,
        app_data_write: true,
        root_shell_route: None,
    }
}

fn plan(steps: Vec<ExecutionStep>) -> ExecutionPlan {
    plan_with_artifacts(Vec::new(), steps)
}

fn plan_with_artifacts(
    artifacts: Vec<ExecutionArtifact>,
    steps: Vec<ExecutionStep>,
) -> ExecutionPlan {
    ExecutionPlan {
        device_plan: None,
        resolved_inputs: Vec::new(),
        copy_commit_snapshots: Vec::new(),
        id: "plan.test".to_string(),
        source: ExecutionPlanSource {
            device_profile_ref: "example.device_profile".to_string(),
            device_plan_ref: "example.device_plan".to_string(),
            selected_recipe_refs: vec!["example.recipe".to_string()],
            expanded_recipe_refs: vec!["example.recipe".to_string()],
            catalog: None,
        },
        recipes: Vec::new(),
        apps: Vec::new(),
        target_device: None,
        device_context: fixture_device_context(),
        runtime_capabilities: fixture_runtime_capabilities(),
        inputs: Vec::new(),
        artifacts,
        steps,
        schema_version: 1,
        kind: "execution_plan",
    }
}

fn app_permission_action(
    permission: &str,
    applicability: PermissionActionApplicability,
) -> PermissionPlanAction {
    app_permission_action_for_package("com.example.permission", permission, applicability)
}

fn app_permission_action_for_package(
    package_name: &str,
    permission: &str,
    applicability: PermissionActionApplicability,
) -> PermissionPlanAction {
    PermissionPlanAction::RuntimePermission {
        package_name: package_name.to_string(),
        permission: permission.to_string(),
        android_api_min: None,
        android_api_max: None,
        applicability,
    }
}

fn app_permission_step(
    id: &str,
    app_id: &str,
    permission_set: PermissionSetKind,
    on_failure: PermissionFailurePolicy,
    actions: Vec<PermissionPlanAction>,
) -> ExecutionStep {
    ExecutionStep {
        id: id.to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: Some(app_id.to_string()),
        type_name: "grant_permissions".to_string(),
        name: "Permission plan".to_string(),
        note: "Permission plan".to_string(),
        dependencies: Vec::new(),
        constraints: constraints(),
        permission_plan: Some(PermissionPlan {
            permission_set,
            on_failure,
            actions,
        }),
        params: OrderedMap::new(),
        skip_if: Vec::new(),
        verify: Vec::new(),
    }
}

fn app_permission_app_snapshot(app_id: &str, package_id: &str) -> ExecutionAppSnapshot {
    ExecutionAppSnapshot {
        id: app_id.to_string(),
        name: "Permission App".to_string(),
        description: None,
        category: None,
        package_id: package_id.to_string(),
    }
}

fn app_permission_plan_for_app(
    app_id: &str,
    package_id: &str,
    permission_set: PermissionSetKind,
    on_failure: PermissionFailurePolicy,
    actions: Vec<PermissionPlanAction>,
) -> ExecutionPlan {
    let mut execution_plan = plan(vec![app_permission_step(
        "example.recipe/permission-plan",
        app_id,
        permission_set,
        on_failure,
        actions,
    )]);
    execution_plan
        .apps
        .push(app_permission_app_snapshot(app_id, package_id));
    execution_plan
}

fn app_permission_plan(
    permission_set: PermissionSetKind,
    on_failure: PermissionFailurePolicy,
    actions: Vec<PermissionPlanAction>,
) -> ExecutionPlan {
    app_permission_plan_for_app(
        "permission-app",
        "com.example.permission",
        permission_set,
        on_failure,
        actions,
    )
}

fn app_context_install_plan(
    url: String,
    package_id: &str,
    app_provenance: Option<crate::planner::ExecutionArtifactAppProvenance>,
) -> ExecutionPlan {
    let artifact_id = "example.recipe/app";
    let artifact = ExecutionArtifact {
        id: artifact_id.to_string(),
        type_name: "remote_file".to_string(),
        source: crate::planner::ExecutionArtifactSource::RemoteFile { url },
        cache: "default".to_string(),
        app_provenance,
    };
    let mut resolve_params = OrderedMap::new();
    resolve_params.insert("artifacts".to_string(), literal(json!([artifact_id])));
    let resolve = ExecutionStep {
        id: "example.recipe/resolve".to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: None,
        type_name: "resolve_artifacts".to_string(),
        name: "Resolve app APK".to_string(),
        note: "Resolve app APK".to_string(),
        dependencies: Vec::new(),
        constraints: constraints(),
        permission_plan: None,
        params: resolve_params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    };
    let mut install_params = OrderedMap::new();
    install_params.insert(
        "app".to_string(),
        ExecutionParamValue::Ref {
            ref_value: "artifacts.example.recipe/app.local_path".to_string(),
        },
    );
    let install = ExecutionStep {
        id: "example.recipe/install".to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: Some("example-app".to_string()),
        type_name: "install_apk".to_string(),
        name: "Install app".to_string(),
        note: "Install app".to_string(),
        dependencies: vec!["example.recipe/resolve".to_string()],
        constraints: constraints(),
        permission_plan: None,
        params: install_params,
        skip_if: Vec::new(),
        verify: vec![ExecutionStepCondition {
            type_name: "package_installed".to_string(),
            app_id: Some("example-app".to_string()),
            params: OrderedMap::new(),
        }],
    };
    let mut plan = plan_with_artifacts(vec![artifact], vec![resolve, install]);
    plan.apps = vec![crate::planner::ExecutionAppSnapshot {
        id: "example-app".to_string(),
        name: "Example App".to_string(),
        description: None,
        category: None,
        package_id: package_id.to_string(),
    }];
    plan
}

fn app_file_resolve_plan(source: crate::planner::ExecutionArtifactSource) -> ExecutionPlan {
    let artifact_id = "example.recipe/resource";
    let artifact = ExecutionArtifact {
        id: artifact_id.to_string(),
        type_name: "remote_file".to_string(),
        source,
        cache: "default".to_string(),
        app_provenance: Some(crate::planner::ExecutionArtifactAppProvenance {
            app_id: "example-app".to_string(),
            artifact_id: "configuration".to_string(),
            kind: "file".to_string(),
        }),
    };
    let mut params = OrderedMap::new();
    params.insert("artifacts".to_string(), literal(json!([artifact_id])));
    let step = ExecutionStep {
        id: "example.recipe/resolve".to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: None,
        type_name: "resolve_artifacts".to_string(),
        name: "Resolve App File".to_string(),
        note: "Resolve App File".to_string(),
        dependencies: Vec::new(),
        constraints: constraints(),
        permission_plan: None,
        params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    };
    let mut plan = plan_with_artifacts(vec![artifact], vec![step]);
    plan.apps.push(crate::planner::ExecutionAppSnapshot {
        id: "example-app".to_string(),
        name: "Example App".to_string(),
        description: None,
        category: None,
        package_id: "com.example.app".to_string(),
    });
    plan
}

#[test]
fn direct_url_file_artifact_resolves_and_reports_hash_cache_and_provenance() {
    let workspace = tempfile::tempdir().expect("executor temp root should be created");
    let url = "https://downloads.example.com/configuration.cfg".to_string();
    let bytes = b"file resource, not an APK";
    let execution_plan =
        app_file_resolve_plan(crate::planner::ExecutionArtifactSource::DirectUrl {
            url: url.clone(),
            sha256: Some(sha256(bytes).to_ascii_lowercase()),
        });
    let cache_root = workspace.path().join("cache");
    fs::create_dir_all(&cache_root).expect("cache root should be created");
    fs::write(
        cache_root.join(artifact_local_filename(
            "example.recipe/resource",
            &url,
            "default",
        )),
        bytes,
    )
    .expect("file artifact cache fixture should be written");

    let (actual, _) = run_value(
        &execution_plan,
        sandbox_adapters(
            &workspace.path().join("runtime"),
            &cache_root,
            &workspace.path().join("device"),
            vec![workspace.path().to_path_buf()],
        ),
    );

    assert_eq!(actual["success"], true);
    let reported = &actual["resolved_artifacts"][0];
    assert_eq!(reported["appId"], "example-app");
    assert_eq!(reported["appArtifactId"], "configuration");
    assert_eq!(
        reported["calculatedSha256"],
        sha256(bytes).to_ascii_lowercase()
    );
    assert_eq!(reported["cacheHit"], true);
    assert!(reported["redactedFinalUrl"].is_null());
    assert_eq!(
        execution_plan.artifacts[0]
            .app_provenance
            .as_ref()
            .unwrap()
            .kind,
        "file"
    );
}

#[test]
fn direct_executor_rejects_cross_recipe_binding_before_device_or_artifact_work() {
    let workspace = tempfile::tempdir().expect("executor temp root should be created");
    let source = workspace.path().join("configuration.zip");
    write_zip(&source, &[("settings.cfg", "user-provided configuration")]);
    let input_id = "other.recipe/user_file";
    let mut execution_plan =
        app_file_resolve_plan(crate::planner::ExecutionArtifactSource::LocalInput {
            input_id: input_id.to_string(),
        });
    execution_plan.inputs.push(ExecutionInputValue {
        id: input_id.to_string(),
        value: RuntimeValue {
            type_name: "file_path".to_string(),
            value: json!(source),
            location: Some("host".to_string()),
        },
    });
    let mut extraction_params = OrderedMap::new();
    extraction_params.insert(
        "artifacts".to_string(),
        literal(json!(["example.recipe/resource"])),
    );
    extraction_params.insert("extract_on".to_string(), literal(json!("host")));
    execution_plan.steps.push(ExecutionStep {
        id: "example.recipe/extract".to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: None,
        type_name: "extract_artifacts".to_string(),
        name: "Extract user archive".to_string(),
        note: "Extract user archive".to_string(),
        dependencies: vec!["example.recipe/resolve".to_string()],
        constraints: constraints(),
        permission_plan: None,
        params: extraction_params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    });
    let mut copy_params = OrderedMap::new();
    copy_params.insert(
        "source".to_string(),
        ExecutionParamValue::Ref {
            ref_value: "steps.example.recipe/extract.outputs.extracted_paths".to_string(),
        },
    );
    copy_params.insert(
        "dest".to_string(),
        literal(json!("/sdcard/EmuChef/local-input")),
    );
    copy_params.insert("copy_policy".to_string(), literal(json!("sync")));
    execution_plan.steps.push(ExecutionStep {
        id: "example.recipe/copy".to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: None,
        type_name: "copy_files".to_string(),
        name: "Copy extracted user file".to_string(),
        note: "Copy extracted user file".to_string(),
        dependencies: vec!["example.recipe/extract".to_string()],
        constraints: constraints(),
        permission_plan: None,
        params: copy_params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    });

    let runtime_root = workspace.path().join("runtime");
    let mut runner = ExecutorRunner::new(ExecutorAdapters::with_sandbox_roots(
        runtime_root.clone(),
        workspace.path().join("cache"),
        workspace.path().join("device"),
        vec![workspace.path().to_path_buf()],
    ));
    let result = serde_json::to_value(runner.run(&execution_plan))
        .expect("execution result should serialize");

    assert_eq!(result["success"], false);
    let message = result["steps"][0]["message"]
        .as_str()
        .expect("admission failure should be reported");
    assert!(message.contains("app_artifact_input_binding_invalid"));
    assert!(!message.contains("other.recipe"));
    assert!(!message.contains(workspace.path().to_string_lossy().as_ref()));
    assert!(runner.adapters().device().commands().is_empty());
    assert!(!runtime_root.join("verified-artifacts").exists());
}

#[test]
fn install_apk_rejects_noncanonical_app_artifact_provenance_before_device_calls() {
    let workspace = tempfile::tempdir().expect("executor temp root should be created");
    let apk = crate::apk_manifest::tests::write_valid_test_apk_with_package(
        &workspace,
        "com.example.expected",
    );
    let valid_provenance = crate::planner::ExecutionArtifactAppProvenance {
        app_id: "example-app".to_string(),
        artifact_id: "apk".to_string(),
        kind: "apk".to_string(),
    };
    let mut invalid_plans = vec![
        local_input_app_install_plan(&apk, "com.example.expected", None),
        local_input_app_install_plan(
            &apk,
            "com.example.expected",
            Some(crate::planner::ExecutionArtifactAppProvenance {
                app_id: "another-app".to_string(),
                ..valid_provenance.clone()
            }),
        ),
        local_input_app_install_plan(
            &apk,
            "com.example.expected",
            Some(crate::planner::ExecutionArtifactAppProvenance {
                kind: "archive".to_string(),
                ..valid_provenance.clone()
            }),
        ),
    ];
    let mut missing_app_context =
        local_input_app_install_plan(&apk, "com.example.expected", Some(valid_provenance));
    missing_app_context.steps[1].app_id = None;
    invalid_plans.push(missing_app_context);

    for execution_plan in invalid_plans {
        let (actual, runner) = run_value(
            &execution_plan,
            sandbox_adapters(
                &workspace.path().join("runtime"),
                &workspace.path().join("cache"),
                &workspace.path().join("device"),
                vec![workspace.path().to_path_buf()],
            ),
        );

        assert_eq!(actual["success"], false, "{actual:#}");
        assert!(
            runner
                .adapters()
                .device()
                .commands()
                .iter()
                .all(|command| command.first().is_none_or(|value| value != "install_apk")),
            "invalid App Artifact provenance must fail before APK installation"
        );
    }
}

#[test]
fn install_apk_local_input_app_artifact_is_admitted_and_package_verified() {
    let workspace = tempfile::tempdir().expect("executor temp root should be created");
    let apk = crate::apk_manifest::tests::write_valid_test_apk_with_package(
        &workspace,
        "com.example.expected",
    );
    let input_id = "example.recipe/user_apk";
    let mut execution_plan = app_context_install_plan(
        String::new(),
        "com.example.expected",
        Some(crate::planner::ExecutionArtifactAppProvenance {
            app_id: "example-app".to_string(),
            artifact_id: "apk".to_string(),
            kind: "apk".to_string(),
        }),
    );
    execution_plan.artifacts[0].source = crate::planner::ExecutionArtifactSource::LocalInput {
        input_id: input_id.to_string(),
    };
    execution_plan.inputs = vec![ExecutionInputValue {
        id: input_id.to_string(),
        value: RuntimeValue {
            type_name: "file_path".to_string(),
            value: json!(apk),
            location: Some("host".to_string()),
        },
    }];

    let (actual, runner) = run_value(
        &execution_plan,
        sandbox_adapters(
            &workspace.path().join("runtime"),
            &workspace.path().join("cache"),
            &workspace.path().join("device"),
            vec![workspace.path().to_path_buf()],
        ),
    );

    assert_eq!(actual["success"], true, "{actual:#}");
    assert_eq!(actual["steps"][1]["status"], "executed");
    let install_command = runner
        .adapters()
        .device()
        .commands()
        .iter()
        .find(|command| command.first().is_some_and(|value| value == "install_apk"))
        .expect("install_apk should receive the user-provided APK");
    let installed_path = PathBuf::from(&install_command[1]);
    assert_eq!(
        installed_path.extension().and_then(|value| value.to_str()),
        Some("apk")
    );
}

#[test]
fn install_apk_local_input_package_mismatch_blocks_install_after_resolution() {
    let workspace = tempfile::tempdir().expect("executor temp root should be created");
    let apk = crate::apk_manifest::tests::write_valid_test_apk_with_package(
        &workspace,
        "com.example.actual",
    );
    let input_id = "example.recipe/user_apk";
    let mut execution_plan = app_context_install_plan(
        String::new(),
        "com.example.expected",
        Some(crate::planner::ExecutionArtifactAppProvenance {
            app_id: "example-app".to_string(),
            artifact_id: "apk".to_string(),
            kind: "apk".to_string(),
        }),
    );
    execution_plan.artifacts[0].source = crate::planner::ExecutionArtifactSource::LocalInput {
        input_id: input_id.to_string(),
    };
    execution_plan.inputs = vec![ExecutionInputValue {
        id: input_id.to_string(),
        value: RuntimeValue {
            type_name: "file_path".to_string(),
            value: json!(apk),
            location: Some("host".to_string()),
        },
    }];

    let (actual, runner) = run_value(
        &execution_plan,
        sandbox_adapters(
            &workspace.path().join("runtime"),
            &workspace.path().join("cache"),
            &workspace.path().join("device"),
            vec![workspace.path().to_path_buf()],
        ),
    );

    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"][0]["status"], "executed");
    assert_eq!(actual["steps"][1]["status"], "failed");
    assert!(actual["steps"][1]["message"]
        .as_str()
        .unwrap()
        .starts_with("apk_package_mismatch:"));
    assert!(runner.adapters().device().commands().is_empty());
}

/// Build the app-install plan used to prove local-input admission runs before
/// any device-mutating step. The app APK artifact is bound to a user-provided
/// host file at `source`; resolving it precedes the device-mutating install
/// step, so a late admission failure would be observable as install commands.
fn local_input_install_plan(source: &Path) -> ExecutionPlan {
    let input_id = "example.recipe/user_apk";
    let mut execution_plan = app_context_install_plan(
        String::new(),
        "com.example.expected",
        Some(crate::planner::ExecutionArtifactAppProvenance {
            app_id: "example-app".to_string(),
            artifact_id: "apk".to_string(),
            kind: "apk".to_string(),
        }),
    );
    execution_plan.artifacts[0].source = crate::planner::ExecutionArtifactSource::LocalInput {
        input_id: input_id.to_string(),
    };
    execution_plan.inputs = vec![ExecutionInputValue {
        id: input_id.to_string(),
        value: RuntimeValue {
            type_name: "file_path".to_string(),
            value: json!(source),
            location: Some("host".to_string()),
        },
    }];
    execution_plan
}

#[test]
fn direct_executor_rejects_missing_local_input_before_device_or_artifact_work() {
    let workspace = tempfile::tempdir().expect("executor temp root should be created");
    let source = workspace.path().join("missing.apk");
    let execution_plan = local_input_install_plan(&source);
    let runtime_root = workspace.path().join("runtime");

    let (actual, runner) = run_value(
        &execution_plan,
        sandbox_adapters(
            &runtime_root,
            &workspace.path().join("cache"),
            &workspace.path().join("device"),
            vec![workspace.path().to_path_buf()],
        ),
    );

    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"][0]["status"], "failed");
    assert!(actual["steps"][0]["message"]
        .as_str()
        .unwrap()
        .starts_with("artifact_source_not_found:"));
    assert_eq!(actual["steps"][1]["status"], "blocked");
    assert!(runner.adapters().device().commands().is_empty());
    assert!(!runtime_root.join("verified-artifacts").exists());
}

#[cfg(unix)]
#[test]
fn direct_executor_rejects_unreadable_local_input_before_device_or_artifact_work() {
    use std::os::unix::fs::PermissionsExt;

    let workspace = tempfile::tempdir().expect("executor temp root should be created");
    let source = workspace.path().join("unreadable.apk");
    fs::write(&source, b"user-provided apk").expect("user input should be written");
    fs::set_permissions(&source, fs::Permissions::from_mode(0o000))
        .expect("user input permissions should be set");
    let execution_plan = local_input_install_plan(&source);
    let runtime_root = workspace.path().join("runtime");

    let (actual, runner) = run_value(
        &execution_plan,
        sandbox_adapters(
            &runtime_root,
            &workspace.path().join("cache"),
            &workspace.path().join("device"),
            vec![workspace.path().to_path_buf()],
        ),
    );

    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"][0]["status"], "failed");
    assert!(actual["steps"][0]["message"]
        .as_str()
        .unwrap()
        .starts_with("artifact_source_unreadable:"));
    assert_eq!(actual["steps"][1]["status"], "blocked");
    assert!(runner.adapters().device().commands().is_empty());
    assert!(!runtime_root.join("verified-artifacts").exists());
}

#[test]
fn direct_executor_rejects_out_of_sandbox_local_input_before_device_or_artifact_work() {
    let workspace = tempfile::tempdir().expect("executor temp root should be created");
    let source = workspace.path().join("outside-sandbox.apk");
    fs::write(&source, b"user-provided apk").expect("user input should be written");
    let execution_plan = local_input_install_plan(&source);
    let runtime_root = workspace.path().join("runtime");

    let (actual, runner) = run_value(
        &execution_plan,
        sandbox_adapters(
            &runtime_root,
            &workspace.path().join("cache"),
            &workspace.path().join("device"),
            Vec::new(),
        ),
    );

    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"][0]["status"], "failed");
    assert!(actual["steps"][0]["message"]
        .as_str()
        .unwrap()
        .starts_with("artifact_sandbox_rejected:"));
    assert_eq!(actual["steps"][1]["status"], "blocked");
    assert!(runner.adapters().device().commands().is_empty());
    assert!(!runtime_root.join("verified-artifacts").exists());
}

#[test]
fn direct_executor_rejects_local_input_without_sandbox_before_device_or_artifact_work() {
    // The user-provided APK exists and is bound to a same-Recipe local-input
    // artifact, so the only reason admission can fail is the absent sandbox.
    let workspace = tempfile::tempdir().expect("executor temp root should be created");
    let source = workspace.path().join("user.apk");
    fs::write(&source, b"user-provided apk").expect("user input should be written");
    let execution_plan = local_input_install_plan(&source);

    let (actual, runner) = run_value(&execution_plan, DryRunExecutorAdapters::default());

    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"][0]["status"], "failed");
    assert!(actual["steps"][0]["message"]
        .as_str()
        .unwrap()
        .starts_with("artifact_sandbox_rejected:"));
    assert_eq!(actual["steps"][1]["status"], "blocked");
    assert!(runner.adapters().device().commands().is_empty());
}

#[test]
fn direct_executor_admits_plan_without_local_input_when_sandbox_roots_absent() {
    // A plan that declares no local-input artifact keeps its current behavior
    // when the executor has no sandbox roots.
    let execution_plan = plan(vec![wait_step("example.recipe/wait", "Wait", 1)]);

    let (actual, _) = run_value(&execution_plan, DryRunExecutorAdapters::default());

    assert_eq!(actual["success"], true, "{actual:#}");
    assert_eq!(actual["steps"][0]["status"], "executed");
}

#[test]
fn direct_executor_reports_binding_error_without_sandbox_roots() {
    // Structural binding validation still runs before the sandbox check, so a
    // cross-Recipe binding reports the binding code rather than the sandbox
    // rejection code even when sandbox roots are absent.
    let input_id = "other.recipe/user_file";
    let mut execution_plan =
        app_file_resolve_plan(crate::planner::ExecutionArtifactSource::LocalInput {
            input_id: input_id.to_string(),
        });
    execution_plan.inputs.push(ExecutionInputValue {
        id: input_id.to_string(),
        value: RuntimeValue {
            type_name: "file_path".to_string(),
            value: json!("/host/unused.zip"),
            location: Some("host".to_string()),
        },
    });

    let (actual, _) = run_value(&execution_plan, DryRunExecutorAdapters::default());

    assert_eq!(actual["success"], false);
    assert!(actual["steps"][0]["message"]
        .as_str()
        .unwrap()
        .starts_with("app_artifact_input_binding_invalid"));
}

#[test]
fn local_input_app_artifact_extracts_then_rejects_legacy_sync_path_list_without_cache() {
    let workspace = tempfile::tempdir().expect("executor temp root should be created");
    let source = workspace.path().join("configuration.cfg");
    write_zip(&source, &[("settings.cfg", "user-provided configuration")]);
    let bytes = fs::read(&source).expect("user archive should be readable");
    let input_id = "example.recipe/user_file";
    let mut execution_plan =
        app_file_resolve_plan(crate::planner::ExecutionArtifactSource::LocalInput {
            input_id: input_id.to_string(),
        });
    execution_plan.inputs = vec![ExecutionInputValue {
        id: input_id.to_string(),
        value: RuntimeValue {
            type_name: "file_path".to_string(),
            value: json!(source),
            location: Some("host".to_string()),
        },
    }];

    let mut extraction_params = OrderedMap::new();
    extraction_params.insert(
        "artifacts".to_string(),
        literal(json!(["example.recipe/resource"])),
    );
    extraction_params.insert("extract_on".to_string(), literal(json!("host")));
    execution_plan.steps.push(ExecutionStep {
        id: "example.recipe/extract".to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: None,
        type_name: "extract_artifacts".to_string(),
        name: "Extract User Archive".to_string(),
        note: "Extract User Archive".to_string(),
        dependencies: vec!["example.recipe/resolve".to_string()],
        constraints: constraints(),
        permission_plan: None,
        params: extraction_params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    });

    let mut copy_params = OrderedMap::new();
    copy_params.insert(
        "source".to_string(),
        ExecutionParamValue::Ref {
            ref_value: "steps.example.recipe/extract.outputs.extracted_paths".to_string(),
        },
    );
    copy_params.insert(
        "dest".to_string(),
        literal(json!("/sdcard/EmuChef/local-input")),
    );
    copy_params.insert("copy_policy".to_string(), literal(json!("sync")));
    execution_plan.steps.push(ExecutionStep {
        id: "example.recipe/copy".to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: None,
        type_name: "copy_files".to_string(),
        name: "Copy Extracted User File".to_string(),
        note: "Copy Extracted User File".to_string(),
        dependencies: vec!["example.recipe/extract".to_string()],
        constraints: constraints(),
        permission_plan: None,
        params: copy_params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    });

    let runtime_root = workspace.path().join("runtime");
    let cache_root = workspace.path().join("cache");
    let fake_device_root = workspace.path().join("device");
    let (actual, _) = run_value(
        &execution_plan,
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![workspace.path().to_path_buf()],
        ),
    );

    assert_eq!(actual["success"], false, "{actual:#}");
    assert_eq!(actual["steps"][0]["status"], "executed", "{actual:#}");
    assert_eq!(actual["steps"][1]["status"], "executed", "{actual:#}");
    assert_eq!(actual["steps"][2]["status"], "failed", "{actual:#}");
    assert_eq!(
        actual["steps"][2]["message"],
        "copy_files unsupported: sync path_list has no single reviewed source boundary",
        "legacy sync path-list copy must fail before mutation"
    );
    let reported = &actual["resolved_artifacts"][0];
    assert_eq!(
        reported["calculatedSha256"],
        sha256(&bytes).to_ascii_lowercase()
    );
    assert_eq!(reported["cacheHit"], false);
    assert!(reported["redactedFinalUrl"].is_null());
    assert!(
        !cache_root.exists(),
        "user-provided bytes must not be persisted"
    );
    assert!(
        !fake_device_root
            .join("sdcard/EmuChef/local-input/settings.cfg")
            .exists(),
        "an unsupported sync path-list must not create a destination file"
    );
    let snapshots = fs::read_dir(runtime_root.join("verified-artifacts"))
        .expect("execution snapshot directory should be created")
        .count();
    assert_eq!(snapshots, 0, "execution-scoped bytes should be cleaned up");
}

fn plan_for_reviewed_target(mut execution_plan: ExecutionPlan) -> ExecutionPlan {
    execution_plan.target_device = Some(TargetDeviceBinding {
        serial: "serial-a".to_string(),
        manufacturer: Some("Example".to_string()),
        model: Some("Example".to_string()),
        android_api_level: Some(33),
    });
    execution_plan
}

fn constraints() -> ExecutionStepConstraints {
    ExecutionStepConstraints {
        capabilities: Vec::new(),
        conflicts_with: Vec::new(),
    }
}

fn literal(value: Value) -> ExecutionParamValue {
    ExecutionParamValue::Literal { value }
}

fn download_remote_file_step(
    id: &str,
    url: ExecutionParamValue,
    dependencies: Vec<String>,
) -> ExecutionStep {
    let mut params = OrderedMap::new();
    params.insert("url".to_string(), url);
    ExecutionStep {
        id: id.to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: None,
        type_name: "download_remote_file".to_string(),
        name: "Download Remote File".to_string(),
        note: "Download Remote File".to_string(),
        dependencies,
        constraints: constraints(),
        permission_plan: None,
        params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    }
}

fn spawn_executor_http_server(
    bodies: Vec<&'static [u8]>,
) -> (String, Arc<AtomicUsize>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("local HTTP server should bind");
    let address = listener
        .local_addr()
        .expect("local HTTP server address should be available");
    let requests = Arc::new(AtomicUsize::new(0));
    let thread_requests = Arc::clone(&requests);
    let server = thread::spawn(move || {
        for body in bodies {
            let (mut stream, _) = listener
                .accept()
                .expect("executor should connect to local HTTP server");
            let mut request = [0u8; 4096];
            let _ = stream
                .read(&mut request)
                .expect("HTTP request should be readable");
            thread_requests.fetch_add(1, Ordering::Relaxed);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream
                .write_all(header.as_bytes())
                .expect("HTTP response header should be writable");
            stream
                .write_all(body)
                .expect("HTTP response body should be writable");
        }
    });
    (format!("http://{address}"), requests, server)
}

fn spawn_executor_http_server_with_body(
    body: Vec<u8>,
) -> (String, Arc<AtomicUsize>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("local HTTP server should bind");
    let address = listener
        .local_addr()
        .expect("local HTTP server address should be available");
    let requests = Arc::new(AtomicUsize::new(0));
    let thread_requests = Arc::clone(&requests);
    let server = thread::spawn(move || {
        let (mut stream, _) = listener
            .accept()
            .expect("executor should connect to local HTTP server");
        let mut request = [0u8; 4096];
        let _ = stream
            .read(&mut request)
            .expect("HTTP request should be readable");
        thread_requests.fetch_add(1, Ordering::Relaxed);
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream
            .write_all(header.as_bytes())
            .expect("HTTP response header should be writable");
        stream
            .write_all(&body)
            .expect("HTTP response body should be writable");
    });
    (format!("http://{address}"), requests, server)
}

fn wait_step(id: &str, name: &str, duration_ms: i64) -> ExecutionStep {
    let mut params = OrderedMap::new();
    params.insert("duration_ms".to_string(), literal(json!(duration_ms)));
    ExecutionStep {
        id: id.to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: None,
        type_name: "wait".to_string(),
        name: name.to_string(),
        note: name.to_string(),
        dependencies: Vec::new(),
        constraints: constraints(),
        permission_plan: None,
        params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    }
}

fn condition(type_name: &str, params: Value) -> ExecutionStepCondition {
    let mut condition_params = OrderedMap::new();
    for (key, value) in params
        .as_object()
        .expect("condition params should be object")
    {
        condition_params.insert(key.clone(), value.clone());
    }
    ExecutionStepCondition {
        type_name: type_name.to_string(),
        app_id: None,
        params: condition_params,
    }
}

fn run_value(plan: &ExecutionPlan, adapters: DryRunExecutorAdapters) -> (Value, ExecutorRunner) {
    let mut runner = ExecutorRunner::new(adapters);
    let result = runner.run(plan);
    (
        serde_json::to_value(result).expect("execution result should serialize"),
        runner,
    )
}

fn run_real_adb_value(
    plan: &ExecutionPlan,
    device: RealAdbDevice<FakeAdbCommandExecutor>,
) -> (Value, ExecutorRunner<RealAdbDevice<FakeAdbCommandExecutor>>) {
    let mut runner = ExecutorRunner::new(ExecutorAdapters::with_device(device));
    let result = runner.run(plan);
    (
        serde_json::to_value(result).expect("execution result should serialize"),
        runner,
    )
}

fn sandbox_adapters(
    runtime_root: &Path,
    cache_root: &Path,
    fake_device_root: &Path,
    read_only_roots: Vec<PathBuf>,
) -> DryRunExecutorAdapters {
    DryRunExecutorAdapters::with_sandbox_roots(
        runtime_root.to_path_buf(),
        cache_root.to_path_buf(),
        fake_device_root.to_path_buf(),
        read_only_roots,
    )
}

#[test]
fn restricted_execution_plan_allows_ordinary_adb_only_capabilities() {
    let mut reviewed = plan(Vec::new());
    reviewed.runtime_capabilities.root_shell = false;
    reviewed.runtime_capabilities.app_data_write = false;
    reviewed.runtime_capabilities.root_shell_route = None;
    reviewed.device_context.root_shell_mode = None;

    assert!(validate_restricted_execution_plan(&reviewed).is_ok());
}

#[test]
fn restricted_execution_plan_rejects_root_capabilities_and_routes() {
    let mut reviewed = plan(Vec::new());
    reviewed.runtime_capabilities.root_shell = false;
    reviewed.runtime_capabilities.app_data_write = false;
    reviewed.runtime_capabilities.root_shell_route = None;
    reviewed.device_context.root_shell_mode = None;

    let mut root_capability = reviewed.clone();
    root_capability.runtime_capabilities.root_shell = true;
    assert!(validate_restricted_execution_plan(&root_capability).is_err());

    let mut app_data_write = reviewed.clone();
    app_data_write.runtime_capabilities.app_data_write = true;
    assert!(validate_restricted_execution_plan(&app_data_write).is_err());

    let mut capability_route = reviewed.clone();
    capability_route.runtime_capabilities.root_shell_route =
        Some(crate::planner::RootShellRoute::SuCommand);
    assert!(validate_restricted_execution_plan(&capability_route).is_err());

    let mut observed_route = reviewed;
    observed_route.device_context.root_shell_mode = Some(crate::planner::RootShellRoute::SuZero);
    assert!(validate_restricted_execution_plan(&observed_route).is_err());
}

#[test]
fn restricted_execution_plan_rejects_root_dependent_steps_without_capability_claims() {
    let action = app_permission_action(
        "android.permission.EXAMPLE",
        PermissionActionApplicability::Applicable,
    );
    let mut reviewed = app_permission_plan(
        PermissionSetKind::Elevated,
        PermissionFailurePolicy::Fail,
        vec![action],
    );
    reviewed.runtime_capabilities.root_shell = false;
    reviewed.runtime_capabilities.app_data_write = false;
    reviewed.runtime_capabilities.root_shell_route = None;
    reviewed.device_context.root_shell_mode = None;

    assert!(validate_restricted_execution_plan(&reviewed).is_err());
}

#[test]
fn root_preflight_runs_once_before_root_steps_and_allows_followup_steps() {
    let mut first = wait_step("root-one", "Root one", 1);
    first.constraints.capabilities = vec!["root_shell".to_string()];
    let mut second = wait_step("root-two", "Root two", 1);
    second.constraints.capabilities = vec!["app_data_write".to_string()];
    let mut runner = ExecutorRunner::new(DryRunExecutorAdapters::default());
    let result = runner.run(&plan(vec![first, second]));
    assert!(result.success);
    assert_eq!(runner.adapters().device().root_preflight_calls(), 1);
}

#[test]
fn reviewed_root_authorization_requires_actual_root_work_and_matching_capabilities() {
    let ordinary = plan(vec![wait_step("ordinary", "Ordinary", 1)]);
    assert!(!crate::executor::reviewed_plan_requires_root(&ordinary));
    assert!(!crate::executor::reviewed_root_authorized(&ordinary));
    let capability_only = ordinary.clone();
    assert!(capability_only.runtime_capabilities.root_shell);
    assert!(!crate::executor::reviewed_plan_requires_root(
        &capability_only
    ));
    assert!(!crate::executor::reviewed_root_authorized(&capability_only));

    let mut rooted = wait_step("rooted", "Rooted", 1);
    rooted.constraints.capabilities = vec!["root_shell".to_string()];
    rooted.skip_if = vec![condition(
        "path_exists",
        json!({"path": "/data/data/com.example/rooted"}),
    )];
    let mut unavailable = plan(vec![rooted.clone()]);
    unavailable.runtime_capabilities.root_shell = false;
    assert!(crate::executor::reviewed_plan_requires_root(&unavailable));
    assert!(!crate::executor::reviewed_root_authorized(&unavailable));

    let authorized = plan(vec![rooted]);
    assert!(crate::executor::reviewed_plan_requires_root(&authorized));
    assert!(crate::executor::reviewed_root_authorized(&authorized));

    let elevated = app_permission_plan(
        PermissionSetKind::Elevated,
        PermissionFailurePolicy::Warn,
        vec![app_permission_action(
            "android.permission.MANAGE_EXTERNAL_STORAGE",
            PermissionActionApplicability::Applicable,
        )],
    );
    assert!(crate::executor::reviewed_plan_requires_root(&elevated));
    assert!(crate::executor::reviewed_root_authorized(&elevated));

    let elevated_inapplicable = app_permission_plan(
        PermissionSetKind::Elevated,
        PermissionFailurePolicy::Warn,
        vec![app_permission_action(
            "android.permission.MANAGE_EXTERNAL_STORAGE",
            PermissionActionApplicability::NotApplicable {
                reason: crate::planner::PermissionNotApplicableReason::AndroidApiBelowMinimum {
                    actual: 29,
                    minimum: 30,
                },
            },
        )],
    );
    assert!(!crate::executor::reviewed_plan_requires_root(
        &elevated_inapplicable
    ));
    assert!(!crate::executor::reviewed_root_authorized(
        &elevated_inapplicable
    ));

    let baseline = app_permission_plan(
        PermissionSetKind::Baseline,
        PermissionFailurePolicy::Warn,
        vec![app_permission_action(
            "android.permission.CAMERA",
            PermissionActionApplicability::Applicable,
        )],
    );
    assert!(!crate::executor::reviewed_plan_requires_root(&baseline));
    assert!(!crate::executor::reviewed_root_authorized(&baseline));
}

#[test]
fn app_permission_warn_policy_records_failures_and_runs_independent_actions() {
    let permissions = [
        "android.permission.CAMERA",
        "android.permission.RECORD_AUDIO",
        "android.permission.POST_NOTIFICATIONS",
    ];
    let mut execution_plan = app_permission_plan(
        PermissionSetKind::Baseline,
        PermissionFailurePolicy::Warn,
        permissions
            .iter()
            .map(|permission| {
                app_permission_action(permission, PermissionActionApplicability::Applicable)
            })
            .collect(),
    );
    execution_plan.runtime_capabilities.root_shell = false;
    let mut adapters = DryRunExecutorAdapters::default();
    for permission in [permissions[0], permissions[2]] {
        adapters.device_mut().fail_permission_operation(
            PermissionOperation::GrantRuntimePermission {
                package_name: "com.example.permission".to_string(),
                permission: permission.to_string(),
                permission_set: PermissionSetKind::Baseline,
            },
            "permission denied",
        );
    }

    let (actual, runner) = run_value(&execution_plan, adapters);

    assert_eq!(actual["success"], true);
    assert_eq!(actual["steps"][0]["status"], "executed");
    let actions = actual["steps"][0]["outputs"]["permission_results"]["value"]["actions"]
        .as_array()
        .unwrap();
    assert_eq!(
        actions
            .iter()
            .map(|action| action["status"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["failed", "executed", "failed"]
    );
    assert!(actions
        .iter()
        .all(|action| action["permission_set"] == "baseline"));
    let calls = runner.adapters().device().commands();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call
                .first()
                .is_some_and(|kind| kind == "permission_operation"))
            .count(),
        3
    );
    assert!(!calls
        .iter()
        .any(|call| call.first().is_some_and(|kind| kind == "root_preflight")));
}

#[test]
fn app_permission_fail_policy_runs_remaining_actions_and_preserves_all_results() {
    let mut adapters = DryRunExecutorAdapters::default();
    adapters.device_mut().fail_permission_operation(
        PermissionOperation::GrantRuntimePermission {
            package_name: "com.example.permission".to_string(),
            permission: "android.permission.CAMERA".to_string(),
            permission_set: PermissionSetKind::Baseline,
        },
        "permission denied",
    );
    let execution_plan = app_permission_plan(
        PermissionSetKind::Baseline,
        PermissionFailurePolicy::Fail,
        [
            "android.permission.CAMERA",
            "android.permission.RECORD_AUDIO",
        ]
        .iter()
        .map(|permission| {
            app_permission_action(permission, PermissionActionApplicability::Applicable)
        })
        .collect(),
    );

    let (actual, runner) = run_value(&execution_plan, adapters);

    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"][0]["status"], "failed");
    assert_eq!(actual["steps"][0]["message"], "permission denied");
    let actions = actual["steps"][0]["outputs"]["permission_results"]["value"]["actions"]
        .as_array()
        .unwrap();
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0]["status"], "failed");
    assert_eq!(actions[1]["status"], "executed");
    assert!(!runner
        .adapters()
        .device()
        .commands()
        .iter()
        .any(|call| call.first().is_some_and(|kind| kind == "root_preflight")));
}

#[test]
fn unsupported_elevated_permission_operation_is_not_downgraded_by_warn() {
    let mut adapters = DryRunExecutorAdapters::default();
    adapters.device_mut().fail_permission_operation_with_error(
        PermissionOperation::GrantRuntimePermission {
            package_name: "com.example.permission".to_string(),
            permission: "android.permission.CAMERA".to_string(),
            permission_set: PermissionSetKind::Elevated,
        },
        crate::executor::DeviceOperationError {
            kind: DeviceOperationKind::RootAuthorityUnverified,
            message: "This adapter cannot perform elevated permission operations.".to_string(),
            cleanup: None,
        },
    );
    let execution_plan = app_permission_plan(
        PermissionSetKind::Elevated,
        PermissionFailurePolicy::Warn,
        [
            "android.permission.CAMERA",
            "android.permission.RECORD_AUDIO",
        ]
        .iter()
        .map(|permission| {
            app_permission_action(permission, PermissionActionApplicability::Applicable)
        })
        .collect(),
    );
    let mut runner = ExecutorRunner::new(adapters);

    let result = runner.run(&execution_plan);

    assert!(!result.success);
    assert_eq!(
        result.steps[0].status,
        crate::executor::StepRunStatus::Failed
    );
    assert_eq!(
        result.steps[0].failure_kind,
        Some(StepFailureKind::RootAuthorityUnverified)
    );
    let actions = result.steps[0].outputs["permission_results"].value["actions"]
        .as_array()
        .unwrap();
    assert_eq!(actions.len(), 1, "safety failures stop remaining actions");
    assert_eq!(actions[0]["status"], "failed");
    assert_eq!(runner.adapters().device().root_preflight_calls(), 1);
}

#[test]
fn selected_elevated_permission_step_with_no_applicable_actions_skips_before_root_preflight() {
    let execution_plan = app_permission_plan(
        PermissionSetKind::Elevated,
        PermissionFailurePolicy::Fail,
        vec![app_permission_action(
            "android.permission.MANAGE_EXTERNAL_STORAGE",
            PermissionActionApplicability::NotApplicable {
                reason: PermissionNotApplicableReason::AndroidApiBelowMinimum {
                    actual: 28,
                    minimum: 30,
                },
            },
        )],
    );
    let mut runner = ExecutorRunner::new(DryRunExecutorAdapters::default());

    let result = runner.run(&execution_plan);

    assert!(result.success);
    assert_eq!(
        result.steps[0].status,
        crate::executor::StepRunStatus::Skipped
    );
    let actions = result.steps[0].outputs["permission_results"].value["actions"]
        .as_array()
        .unwrap();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0]["status"], "not_applicable");
    assert_eq!(
        actions[0]["reason"],
        "Android API level 28 is below the action minimum of 30."
    );
    assert_eq!(runner.adapters().device().root_preflight_calls(), 0);
    assert!(runner.adapters().device().commands().is_empty());
}

#[test]
fn invalid_app_permission_identity_fails_before_device_calls_without_legacy_fallback() {
    let mut execution_plan = app_permission_plan(
        PermissionSetKind::Baseline,
        PermissionFailurePolicy::Warn,
        vec![app_permission_action(
            "android.permission.CAMERA",
            PermissionActionApplicability::Applicable,
        )],
    );
    let Some(PermissionPlanAction::RuntimePermission { package_name, .. }) = execution_plan.steps
        [0]
    .permission_plan
    .as_mut()
    .unwrap()
    .actions
    .first_mut() else {
        unreachable!();
    };
    *package_name = "com.example.other".to_string();
    let mut runner = ExecutorRunner::new(DryRunExecutorAdapters::default());

    let result = runner.run(&execution_plan);

    assert!(!result.success);
    assert_eq!(
        result.steps[0].status,
        crate::executor::StepRunStatus::Failed
    );
    assert!(result.steps[0]
        .message
        .as_deref()
        .is_some_and(|message| message.contains("package differs from the app snapshot")));
    assert!(runner.adapters().device().commands().is_empty());
}

#[test]
fn canonical_execution_plan_digest_covers_step_local_permission_authority() {
    let mut original = app_permission_plan(
        PermissionSetKind::Baseline,
        PermissionFailurePolicy::Warn,
        vec![app_permission_action(
            "android.permission.CAMERA",
            PermissionActionApplicability::Applicable,
        )],
    );
    let original_digest = crate::plan_digest::execution_plan_digest(&original).unwrap();
    let Some(PermissionPlanAction::RuntimePermission { permission, .. }) = original.steps[0]
        .permission_plan
        .as_mut()
        .unwrap()
        .actions
        .first_mut()
    else {
        unreachable!();
    };
    *permission = "android.permission.RECORD_AUDIO".to_string();

    let changed_digest = crate::plan_digest::execution_plan_digest(&original).unwrap();

    assert_ne!(original_digest, changed_digest);
}

#[test]
fn reviewed_root_authorization_classifies_input_bound_copy_destinations() {
    let copy_step = |dest| ExecutionStep {
        id: "example.recipe/copy".to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: None,
        type_name: "copy_files".to_string(),
        name: "Copy".to_string(),
        note: "Copy".to_string(),
        dependencies: Vec::new(),
        constraints: constraints(),
        permission_plan: None,
        params: [
            (
                "source".to_string(),
                literal(json!({
                    "type": "file_path",
                    "value": "fixture.txt",
                    "location": "host"
                })),
            ),
            ("dest".to_string(), dest),
            ("copy_policy".to_string(), literal(json!("merge"))),
        ]
        .into_iter()
        .collect(),
        skip_if: Vec::new(),
        verify: Vec::new(),
    };
    let device_input = |value: &str, location: Option<&str>| ExecutionInputValue {
        id: "destination".to_string(),
        value: RuntimeValue {
            type_name: "device_path".to_string(),
            value: json!(value),
            location: location.map(str::to_string),
        },
    };

    let literal = plan(vec![copy_step(literal(json!(
        "/data/data/com.example.app/files"
    )))]);
    assert!(crate::executor::reviewed_plan_requires_root(&literal));
    assert!(crate::executor::reviewed_root_authorized(&literal));

    let mut input_bound = plan(vec![copy_step(ExecutionParamValue::Ref {
        ref_value: "inputs.destination".to_string(),
    })]);
    input_bound.inputs = vec![device_input(
        "/data/data/com.example.app/files",
        Some("device"),
    )];
    assert!(crate::executor::reviewed_plan_requires_root(&input_bound));
    assert!(crate::executor::reviewed_root_authorized(&input_bound));

    let mut missing_root_shell = input_bound.clone();
    missing_root_shell.runtime_capabilities.root_shell = false;
    assert!(crate::executor::reviewed_plan_requires_root(
        &missing_root_shell
    ));
    assert!(!crate::executor::reviewed_root_authorized(
        &missing_root_shell
    ));

    let mut missing_app_data_write = input_bound.clone();
    missing_app_data_write.runtime_capabilities.app_data_write = false;
    assert!(crate::executor::reviewed_plan_requires_root(
        &missing_app_data_write
    ));
    assert!(!crate::executor::reviewed_root_authorized(
        &missing_app_data_write
    ));

    let mut shared_storage = input_bound.clone();
    shared_storage.inputs = vec![device_input("/sdcard/EmuChef", Some("device"))];
    assert!(!crate::executor::reviewed_plan_requires_root(
        &shared_storage
    ));
    assert!(!crate::executor::reviewed_root_authorized(&shared_storage));

    let mut missing_input = input_bound.clone();
    missing_input.inputs.clear();
    assert!(!crate::executor::reviewed_plan_requires_root(
        &missing_input
    ));
    assert!(!crate::executor::reviewed_root_authorized(&missing_input));

    let mut malformed_input = input_bound.clone();
    malformed_input.inputs = vec![ExecutionInputValue {
        id: "destination".to_string(),
        value: RuntimeValue {
            type_name: "device_path".to_string(),
            value: json!(["/data/data/com.example.app/files"]),
            location: Some("device".to_string()),
        },
    }];
    assert!(!crate::executor::reviewed_plan_requires_root(
        &malformed_input
    ));
    assert!(!crate::executor::reviewed_root_authorized(&malformed_input));

    let mut host_input = input_bound;
    host_input.inputs = vec![device_input(
        "/data/data/com.example.app/files",
        Some("host"),
    )];
    assert!(!crate::executor::reviewed_plan_requires_root(&host_input));
    assert!(!crate::executor::reviewed_root_authorized(&host_input));
}

#[test]
fn reviewed_root_authorization_classifies_device_archive_destinations_and_private_predicates() {
    let extract_step = |extract_on: &str, dest: &str| {
        let mut step = extract_archive_step(
            "example.recipe/extract",
            std::path::Path::new("/tmp/fixture.zip"),
        );
        step.params
            .insert("extract_on".to_string(), literal(json!(extract_on)));
        step.params.insert("dest".to_string(), literal(json!(dest)));
        step
    };

    let app_private_extract = plan(vec![extract_step(
        "device",
        "/data/data/com.example.app/extracted",
    )]);
    assert!(crate::executor::reviewed_plan_requires_root(
        &app_private_extract
    ));
    assert!(crate::executor::reviewed_root_authorized(
        &app_private_extract
    ));

    let shared_storage_extract = plan(vec![extract_step("device", "/sdcard/EmuChef/extracted")]);
    assert!(!crate::executor::reviewed_plan_requires_root(
        &shared_storage_extract
    ));
    assert!(!crate::executor::reviewed_root_authorized(
        &shared_storage_extract
    ));

    let host_extract_with_unused_private_dest = plan(vec![extract_step(
        "host",
        "/data/data/com.example.app/extracted",
    )]);
    assert!(!crate::executor::reviewed_plan_requires_root(
        &host_extract_with_unused_private_dest
    ));

    let mut private_predicate = wait_step("private-predicate", "Private predicate", 1);
    private_predicate.skip_if = vec![condition(
        "path_exists",
        json!({ "path": "/data/user/0/com.example.app/files" }),
    )];
    assert!(crate::executor::reviewed_plan_requires_root(&plan(vec![
        private_predicate,
    ])));

    let mut shared_storage_predicate = wait_step("shared-predicate", "Shared predicate", 1);
    shared_storage_predicate.skip_if = vec![condition(
        "path_exists",
        json!({ "path": "/sdcard/EmuChef/files" }),
    )];
    assert!(!crate::executor::reviewed_plan_requires_root(&plan(vec![
        shared_storage_predicate,
    ])));
}

#[test]
fn reviewed_root_requirements_keep_current_permission_commands_nonprivileged() {
    let mut permissions = wait_step("permissions", "Permissions", 1);
    permissions.type_name = "grant_permissions".to_string();
    permissions.constraints.capabilities =
        vec!["root_shell".to_string(), "app_data_write".to_string()];
    assert!(!crate::executor::reviewed_plan_requires_root(&plan(vec![
        permissions.clone(),
    ])));

    permissions.skip_if = vec![condition(
        "path_exists",
        json!({ "path": "/data/data/com.example.app/permission-state" }),
    )];
    assert!(crate::executor::reviewed_plan_requires_root(&plan(vec![
        permissions
    ])));
}

#[test]
fn runner_executes_input_bound_app_private_destination_with_fresh_root_probes() {
    let temp = tempfile::tempdir().expect("temporary source root should be available");
    let source_path = temp.path().join("payload.txt");
    fs::write(&source_path, "payload").expect("source fixture should be written");
    let mut params = OrderedMap::new();
    params.insert(
        "source".to_string(),
        literal(json!({
            "type": "file_path",
            "value": source_path,
            "location": "host"
        })),
    );
    params.insert(
        "dest".to_string(),
        ExecutionParamValue::Ref {
            ref_value: "inputs.destination".to_string(),
        },
    );
    params.insert("copy_policy".to_string(), literal(json!("replace")));
    let step = ExecutionStep {
        id: "example.recipe/copy".to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: None,
        type_name: "copy_files".to_string(),
        name: "Copy".to_string(),
        note: "Copy".to_string(),
        dependencies: Vec::new(),
        constraints: constraints(),
        permission_plan: None,
        params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    };
    let mut execution_plan = plan(vec![step]);
    execution_plan.inputs = vec![ExecutionInputValue {
        id: "destination".to_string(),
        value: RuntimeValue {
            type_name: "device_path".to_string(),
            value: json!("/data/data/com.example.app/payload.txt"),
            location: Some("device".to_string()),
        },
    }];
    assert!(crate::executor::reviewed_root_authorized(&execution_plan));
    execution_plan.steps[0]
        .params
        .insert("copy_policy".to_string(), literal(json!("sync")));
    let mut command_executor = FakeAdbCommandExecutor::default();
    for _ in 0..3 {
        command_executor.push_completed(0, "", "");
    }
    // The durable file push performs its explicit post-push dd/flush before
    // the first root preflight, so keep that command's successful result
    // separate from the root-probe responses below.
    command_executor.push_completed(0, "", "");
    command_executor.push_completed(0, "uid=0(root) gid=0(root) context=u:r:su:s0\n", "");
    command_executor.push_completed(0, "uid=0(root) gid=0(root) context=u:r:su:s0\n", "");
    command_executor.push_completed(0, "uid=0(root) gid=0(root) context=u:r:su:s0\n", "");
    command_executor.push_completed(0, "uid=0(root) gid=0(root) context=u:r:su:s0\n", "");
    command_executor.push_completed(0, "uid=0(root) gid=0(root) context=u:r:su:s0\n", "");
    let device = RealAdbDevice::with_executor("adb", Some("reviewed-serial"), command_executor);
    let adapters = ExecutorAdapters::with_device_and_sandbox_roots(
        device,
        temp.path().join("runtime"),
        temp.path().join("cache"),
        temp.path().join("fake-device"),
        vec![temp.path().to_path_buf()],
        false,
    );
    let mut runner = ExecutorRunner::new(adapters);
    let result = runner.run(&execution_plan);
    assert!(
        result.success,
        "safe single-file copies must remain supported"
    );
    assert!(
        !runner
            .adapters()
            .device()
            .command_executor()
            .calls()
            .is_empty(),
        "safe single-file copies must execute through the device adapter"
    );
}

#[test]
fn app_target_directory_copy_without_dest_kind_keeps_private_copy_commit_route() {
    let temp = tempfile::tempdir().expect("test workspace should be created");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("source directory should be created");
    fs::write(source_dir.join("payload.rom"), b"app-private payload\n")
        .expect("source payload should be written");

    let destination = "/data/data/com.example.app/files/roms";
    let fake_device_root = temp.path().join("fake-device");
    let fake_destination = fake_device_root.join("data/data/com.example.app/files/roms");
    fs::create_dir_all(&fake_destination).expect("selected App Target should exist");
    fs::write(fake_destination.join("destination-only.bin"), b"stale\n")
        .expect("stale App Target entry should be written");

    let mut params = OrderedMap::new();
    params.insert(
        "source".to_string(),
        literal(runtime_value(
            "directory_path",
            json!(source_dir.to_string_lossy().to_string()),
            Some("host"),
        )),
    );
    params.insert("dest".to_string(), literal(json!(destination)));
    params.insert("copy_policy".to_string(), literal(json!("sync")));
    let mut step = wait_step("app-target-copy", "Copy App Target", 1);
    step.type_name = "copy_files".to_string();
    step.app_id = Some("example-app".to_string());
    step.params = params;

    let mut execution_plan = plan(vec![step]);
    execution_plan.apps.push(ExecutionAppSnapshot {
        id: "example-app".to_string(),
        name: "Example App".to_string(),
        description: None,
        category: None,
        package_id: "com.example.app".to_string(),
    });
    let adapters = ExecutorAdapters::with_device_and_sandbox_roots(
        crate::executor::FakeDryRunDevice::default(),
        temp.path().join("runtime"),
        temp.path().join("cache"),
        fake_device_root,
        vec![temp.path().to_path_buf()],
        false,
    );
    let mut runner = ExecutorRunner::new(adapters);
    runner
        .prepare_copy_commit_snapshots(&mut execution_plan)
        .expect("app-private directory copy should prepare its reviewed snapshot");

    let snapshot = execution_plan
        .copy_commit_snapshots
        .first()
        .expect("App Target copy should have one reviewed snapshot");
    assert_eq!(
        snapshot.destination_kind,
        crate::executor::copy_commit::CopyCommitDestinationKind::AppTarget
    );
    assert_eq!(
        snapshot.operation,
        crate::executor::copy_commit::CopyCommitOperation::Mirror
    );
    assert_eq!(runner.adapters().device().root_preflight_calls(), 1);

    let result = runner.run(&execution_plan);

    assert!(
        result.success,
        "App Target Mirror should execute: {result:#?}"
    );
    assert_eq!(
        runner.adapters().device().root_preflight_calls(),
        2,
        "App Target review and execution each require fresh root verification"
    );
    assert_eq!(
        fs::read(fake_destination.join("payload.rom"))
            .expect("App Target payload should be copied"),
        b"app-private payload\n"
    );
    assert!(
        !fake_destination.join("destination-only.bin").exists(),
        "App Target Mirror should apply its reviewed deletion set"
    );
    assert!(result.steps[0].outputs.contains_key("copy_commit_report"));
}

#[test]
fn app_target_simulation_uses_the_reviewed_destination_baseline() {
    let temp = tempfile::tempdir().expect("test workspace should be created");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("source directory should be created");
    fs::write(source_dir.join("A.rom"), b"new A\n").expect("source ROM should be written");

    let destination = "/data/data/com.example.app/files/roms";
    let reviewed_device_root = temp.path().join("reviewed-device");
    let reviewed_destination = reviewed_device_root.join("data/data/com.example.app/files/roms");
    fs::create_dir_all(&reviewed_destination).expect("reviewed destination should be created");
    fs::write(reviewed_destination.join("B.rom"), b"old B\n")
        .expect("reviewed B ROM should be written");
    fs::write(reviewed_destination.join("C.rom"), b"old C\n")
        .expect("reviewed C ROM should be written");

    let fake_review_request = crate::executor::copy_commit::CopyCommitRequest::reviewed_directory(
        &source_dir,
        &reviewed_device_root,
        destination,
        crate::executor::copy_commit::CopyCommitOperation::Mirror,
    )
    .expect("real review snapshot should be captured");
    let reviewed_request =
        crate::executor::copy_commit::CopyCommitRequest::reviewed_android_directory(
            &source_dir,
            &reviewed_device_root,
            destination,
            crate::executor::copy_commit::CopyCommitOperation::Mirror,
            fake_review_request.destination_manifest,
            serde_json::json!({
                "canonicalPath": destination,
                "parentIdentity": "reviewed-parent",
                "selectedIdentity": "reviewed-destination",
            })
            .to_string(),
        )
        .expect("real destination manifest should be bound to review");
    assert_eq!(reviewed_request.reviewed_deletion_set, ["B.rom", "C.rom"]);

    let mut params = OrderedMap::new();
    params.insert(
        "source".to_string(),
        literal(runtime_value(
            "directory_path",
            json!(source_dir.to_string_lossy().to_string()),
            Some("host"),
        )),
    );
    params.insert("dest".to_string(), literal(json!(destination)));
    params.insert("copy_policy".to_string(), literal(json!("sync")));
    let mut step = wait_step("app-target-copy", "Copy App Target", 1);
    step.type_name = "copy_files".to_string();
    step.app_id = Some("example-app".to_string());
    step.params = params;

    let mut execution_plan = plan(vec![step]);
    execution_plan.apps.push(ExecutionAppSnapshot {
        id: "example-app".to_string(),
        name: "Example App".to_string(),
        description: None,
        category: None,
        package_id: "com.example.app".to_string(),
    });
    let mut snapshot = crate::executor::copy_commit::ExecutionCopyCommitSnapshot::from_request(
        "app-target-copy",
        &source_dir,
        &reviewed_request,
    );
    snapshot
        .set_ordered_projection(snapshot.destination_initial_manifest.clone(), Vec::new())
        .expect("single-copy review should bind its resulting state");
    execution_plan.copy_commit_snapshots.push(snapshot);

    let simulation_root = temp.path().join("simulation-device");
    fs::create_dir_all(&simulation_root).expect("simulation root should be created empty");
    let adapters = ExecutorAdapters::with_device_and_sandbox_roots(
        crate::executor::FakeDryRunDevice::default(),
        temp.path().join("runtime"),
        temp.path().join("cache"),
        simulation_root.clone(),
        vec![temp.path().to_path_buf()],
        false,
    );
    let mut runner = ExecutorRunner::new(adapters);

    let result = runner.run(&execution_plan);

    assert!(
        result.success,
        "simulation should honor the reviewed B/C deletion set: {result:#?}"
    );
    let report = &result.steps[0].outputs["copy_commit_report"].value;
    assert_eq!(report["reviewedDeletionSet"], json!(["B.rom", "C.rom"]));
    assert_eq!(report["deletedPaths"], json!(["B.rom", "C.rom"]));
    assert_eq!(report["afterPaths"], json!(["A.rom"]));
    let simulated_destination = simulation_root.join("data/data/com.example.app/files/roms");
    assert_eq!(
        fs::read_dir(&simulated_destination)
            .expect("simulated destination should exist")
            .count(),
        1,
        "Mirror simulation should leave exactly the reviewed source tree"
    );
    assert_eq!(
        fs::read(simulated_destination.join("A.rom")).expect("A ROM should be published"),
        b"new A\n"
    );
}

#[cfg(unix)]
#[test]
fn app_target_simulation_fails_the_run_after_a_partial_copy_commit() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("test workspace should be created");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(source_dir.join("nested")).expect("source tree should be created");
    fs::write(source_dir.join("first.rom"), b"first payload")
        .expect("first source ROM should be written");
    fs::write(source_dir.join("nested/second.rom"), b"second payload")
        .expect("nested source ROM should be written");

    let destination = "/data/data/com.example.app/files/roms";
    let fake_device_root = temp.path().join("fake-device");
    let fake_destination = fake_device_root.join("data/data/com.example.app/files/roms");
    fs::create_dir_all(fake_destination.join("nested")).expect("selected App Target should exist");
    fs::write(fake_destination.join("stale.rom"), b"stale")
        .expect("stale destination ROM should be written");

    let mut params = OrderedMap::new();
    params.insert(
        "source".to_string(),
        literal(runtime_value(
            "directory_path",
            json!(source_dir.to_string_lossy().to_string()),
            Some("host"),
        )),
    );
    params.insert("dest".to_string(), literal(json!(destination)));
    params.insert("copy_policy".to_string(), literal(json!("sync")));
    let mut step = wait_step("app-target-copy", "Copy App Target", 1);
    step.type_name = "copy_files".to_string();
    step.app_id = Some("example-app".to_string());
    step.params = params;

    let mut execution_plan = plan(vec![step]);
    execution_plan.apps.push(ExecutionAppSnapshot {
        id: "example-app".to_string(),
        name: "Example App".to_string(),
        description: None,
        category: None,
        package_id: "com.example.app".to_string(),
    });
    let adapters = ExecutorAdapters::with_device_and_sandbox_roots(
        crate::executor::FakeDryRunDevice::default(),
        temp.path().join("runtime"),
        temp.path().join("cache"),
        fake_device_root,
        vec![temp.path().to_path_buf()],
        false,
    );
    let mut runner = ExecutorRunner::new(adapters);
    runner
        .prepare_copy_commit_snapshots(&mut execution_plan)
        .expect("App Target copy should prepare a reviewed snapshot");

    let nested = fake_destination.join("nested");
    let mut permissions = fs::metadata(&nested)
        .expect("nested destination should exist")
        .permissions();
    permissions.set_mode(0o555);
    fs::set_permissions(&nested, permissions).expect("nested destination should become read-only");

    let result = runner.run(&execution_plan);

    let mut permissions = fs::metadata(&nested)
        .expect("nested destination should remain present")
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&nested, permissions).expect("nested destination should be restored");

    assert!(
        !result.success,
        "a partial fake copy commit must fail its step and run: {result:#?}"
    );
    let report = &result.steps[0].outputs["copy_commit_report"].value;
    assert_eq!(
        report["outcome"],
        serde_json::to_value(crate::executor::copy_commit::CopyCommitOutcome::Partial).unwrap()
    );
    assert_eq!(report["succeeded"], false);
    assert_eq!(report["deletedPaths"], json!(["stale.rom"]));
    assert_eq!(report["copiedPaths"], json!(["first.rom"]));
}

#[test]
fn root_authority_failure_after_completed_mutation_uses_exact_private_marker() {
    let mut command_executor = FakeAdbCommandExecutor::default();
    command_executor.push_completed(1, "", "ordinary command failure");
    command_executor.push_completed(1, "", "Permission denied");
    let mut device = RealAdbDevice::with_executor("adb", Some("reviewed-serial"), command_executor);
    device.configure_root_authority(true);
    let _ = crate::executor::ExecutorDevice::mkdir_p(&mut device, "/sdcard/previous");
    let failure = crate::executor::ExecutorDevice::copy_on_device(
        &mut device,
        "/sdcard/source",
        "/data/data/com.example.app/dest",
        false,
        true,
    )
    .expect_err("denied fresh root evidence should fail the privileged command");
    assert_eq!(failure.kind, DeviceOperationKind::RootAuthorityRevoked);
    assert_eq!(
        failure.message,
        crate::executor::root_authority::ROOT_AUTHORITY_FAILURE_AFTER_MUTATION_MARKER
    );

    let mut fresh_executor = FakeAdbCommandExecutor::default();
    fresh_executor.push_completed(1, "", "su: permission denied");
    let mut fresh_device =
        RealAdbDevice::with_executor("adb", Some("reviewed-serial"), fresh_executor);
    fresh_device.configure_root_authority(true);
    let fresh_failure = crate::executor::ExecutorDevice::copy_on_device(
        &mut fresh_device,
        "/sdcard/source",
        "/data/data/com.example.app/dest",
        false,
        true,
    )
    .expect_err("root denial before any mutation should remain unmarked");
    assert_eq!(
        fresh_failure.kind,
        DeviceOperationKind::RootAuthorityRevoked
    );
    assert_eq!(
        fresh_failure.message,
        "Root authority was revoked during execution."
    );
    assert_ne!(
        fresh_failure.message,
        crate::executor::root_authority::ROOT_AUTHORITY_FAILURE_AFTER_MUTATION_MARKER
    );
}

#[test]
fn permission_commands_are_nonprivileged_but_record_mutation_evidence() {
    let mut command_executor = FakeAdbCommandExecutor::default();
    command_executor.push_completed(1, "", "permission denied");
    command_executor.push_completed(1, "", "su: permission denied");
    let mut device = RealAdbDevice::with_executor("adb", Some("reviewed-serial"), command_executor);
    device.configure_root_authority(true);

    let permission_failure = crate::executor::ExecutorDevice::apply_permission_operation(
        &mut device,
        PermissionOperation::GrantRuntimePermission {
            package_name: "com.example.app".to_string(),
            permission: "android.permission.CAMERA".to_string(),
            permission_set: PermissionSetKind::Baseline,
        },
    )
    .expect_err("permission failure should remain an ordinary command failure");
    assert_eq!(permission_failure.kind, DeviceOperationKind::CommandFailed);

    let root_failure = crate::executor::ExecutorDevice::copy_on_device(
        &mut device,
        "/sdcard/source",
        "/data/data/com.example.app/dest",
        false,
        true,
    )
    .expect_err("fresh root denial should fail before privileged work");
    assert_eq!(root_failure.kind, DeviceOperationKind::RootAuthorityRevoked);
    assert_eq!(
        root_failure.message,
        crate::executor::root_authority::ROOT_AUTHORITY_FAILURE_AFTER_MUTATION_MARKER
    );
    let calls = device.command_executor().calls();
    assert_eq!(calls.len(), 2);
    assert!(calls[0].windows(2).any(|pair| {
        pair[0] == "shell" && pair[1].contains("pm grant com.example.app android.permission.CAMERA")
    }));
    assert!(calls[0].iter().all(|argument| argument != "su"));
    assert!(calls[1].ends_with(&[
        "shell".to_string(),
        "su".to_string(),
        "-c".to_string(),
        "id".to_string(),
    ]));
}

#[test]
fn mutation_evidence_precedes_post_identity_override() {
    let mut command_executor = FakeAdbCommandExecutor::default();
    push_identity_sample(&mut command_executor, "a1b2");
    push_identity_sample(&mut command_executor, "a1b2");
    command_executor.push_completed(1, "", "ordinary command failure");
    push_identity_sample(&mut command_executor, "c3d4");
    push_identity_sample(&mut command_executor, "c3d4");
    command_executor.push_completed(1, "", "su: permission denied");
    let mut device = RealAdbDevice::with_executor("adb", Some("reviewed-serial"), command_executor);
    device.configure_identity_guard(Some(&crate::planner::TargetDeviceBinding {
        serial: "reviewed-serial".to_string(),
        manufacturer: Some("Example".to_string()),
        model: Some("Example".to_string()),
        android_api_level: Some(33),
    }));
    device.configure_root_authority(true);
    let identity_failure = crate::executor::ExecutorDevice::apply_permission_operation(
        &mut device,
        PermissionOperation::GrantRuntimePermission {
            package_name: "com.example.app".to_string(),
            permission: "android.permission.CAMERA".to_string(),
            permission_set: PermissionSetKind::Baseline,
        },
    )
    .expect_err("post-operation identity change should override ordinary failure");
    assert_eq!(
        identity_failure.kind,
        DeviceOperationKind::DeviceIdentityChanged(IdentityCheckPhase::PostOperation)
    );
    device.configure_identity_guard(None);
    let root_failure = crate::executor::ExecutorDevice::copy_on_device(
        &mut device,
        "/sdcard/source",
        "/data/data/com.example.app/dest",
        false,
        true,
    )
    .expect_err("later root loss should use prior mutation evidence");
    assert_eq!(root_failure.kind, DeviceOperationKind::RootAuthorityRevoked);
    assert_eq!(
        root_failure.message,
        crate::executor::root_authority::ROOT_AUTHORITY_FAILURE_AFTER_MUTATION_MARKER
    );
}

#[test]
fn unauthorized_privileged_adapter_call_fails_closed_without_probe_or_command() {
    let device = RealAdbDevice::with_executor(
        "adb",
        Some("reviewed-serial"),
        FakeAdbCommandExecutor::default(),
    );
    let mut adapters = ExecutorAdapters::with_device(device);
    let failure = crate::executor::ExecutorDevice::copy_on_device(
        adapters.device_mut(),
        "/sdcard/source",
        "/data/data/com.example.app/dest",
        false,
        true,
    )
    .expect_err("unreviewed privileged work must fail closed");
    assert_eq!(failure.kind, DeviceOperationKind::RootAuthorityUnverified);
    assert!(adapters.device().command_executor().calls().is_empty());
}

#[test]
fn successful_check_root_does_not_authorize_a_fresh_private_path_call() {
    let mut command_executor = FakeAdbCommandExecutor::default();
    command_executor.push_completed(0, "uid=0(root) gid=0(root) context=u:r:su:s0\n", "");
    let mut device = RealAdbDevice::with_executor("adb", Some("reviewed-serial"), command_executor);
    device
        .check_root()
        .expect("the live root probe should succeed");

    let failure = crate::executor::ExecutorDevice::path_exists(
        &mut device,
        "/data/data/com.example.app/private.txt",
    )
    .expect_err("check_root alone must not grant reviewed authority");
    assert_eq!(failure.kind, DeviceOperationKind::RootAuthorityUnverified);

    let calls = device.command_executor().calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].ends_with(&[
        "shell".to_string(),
        "su".to_string(),
        "-c".to_string(),
        "id".to_string(),
    ]));
}

#[test]
fn completed_root_denial_rechecks_identity_once_and_identity_failure_wins() {
    let mut command_executor = FakeAdbCommandExecutor::default();
    push_identity_sample(&mut command_executor, "a1b2");
    push_identity_sample(&mut command_executor, "a1b2");
    command_executor.push_completed(1, "", "su: permission denied");
    push_identity_sample(&mut command_executor, "c3d4");
    push_identity_sample(&mut command_executor, "c3d4");
    let mut device = RealAdbDevice::with_executor("adb", Some("reviewed-serial"), command_executor);
    device.configure_identity_guard(Some(&crate::planner::TargetDeviceBinding {
        serial: "reviewed-serial".to_string(),
        manufacturer: Some("Example".to_string()),
        model: Some("Example".to_string()),
        android_api_level: Some(33),
    }));
    device.configure_root_authority(true);

    let failure = crate::executor::ExecutorDevice::path_exists(
        &mut device,
        "/data/data/com.example.app/private.txt",
    )
    .expect_err("root denial should fail closed");
    assert_eq!(
        failure.kind,
        DeviceOperationKind::DeviceIdentityChanged(IdentityCheckPhase::PreOperation)
    );
    assert!(!failure
        .message
        .contains(crate::executor::identity::POST_OPERATION_IDENTITY_FAILURE_MARKER));
    let calls = device.command_executor().calls();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.ends_with(&[
                "shell".to_string(),
                "su".to_string(),
                "-c".to_string(),
                "id".to_string(),
            ]))
            .count(),
        1
    );
    assert_eq!(calls.len(), 9, "one root denial plus one identity recheck");
    assert!(calls.iter().all(|call| {
        call.last()
            .is_none_or(|payload| payload != "test -e '/data/data/com.example.app/private.txt'")
    }));
}

#[test]
fn runner_rejects_a_plan_target_identity_mismatch_before_install() {
    let workspace = tempfile::tempdir().expect("executor temp root should be created");
    let apk = crate::apk_manifest::tests::write_valid_test_apk_with_package(
        &workspace,
        "com.example.expected",
    );
    let mut execution_plan = local_input_app_install_plan(
        &apk,
        "com.example.expected",
        Some(crate::planner::ExecutionArtifactAppProvenance {
            app_id: "example-app".to_string(),
            artifact_id: "apk".to_string(),
            kind: "apk".to_string(),
        }),
    );
    execution_plan.target_device = Some(TargetDeviceBinding {
        serial: "reviewed-serial".to_string(),
        manufacturer: Some("Google".to_string()),
        model: Some("sdk_gphone64_arm64".to_string()),
        android_api_level: Some(36),
    });

    let mut command_executor = FakeAdbCommandExecutor::default();
    push_identity_sample(&mut command_executor, "a1b2");
    push_identity_sample(&mut command_executor, "a1b2");
    let device = RealAdbDevice::with_executor("adb", Some("reviewed-serial"), command_executor);
    let adapters = ExecutorAdapters::with_device_and_sandbox_roots(
        device,
        workspace.path().join("runtime"),
        workspace.path().join("cache"),
        workspace.path().join("device"),
        vec![workspace.path().to_path_buf()],
        false,
    );
    let mut runner = ExecutorRunner::new(adapters);

    let result = runner.run(&execution_plan);

    assert_eq!(
        result.steps[1].failure_kind,
        Some(StepFailureKind::DeviceIdentityChanged(
            IdentityCheckPhase::PreOperation
        ))
    );
    let operations = runner.adapters().device().command_executor().operations();
    assert_eq!(
        operations.len(),
        4,
        "the guard should sample identity twice"
    );
    assert!(operations
        .iter()
        .all(|operation| *operation != ProcessOperation::Install));
}

#[test]
fn failed_root_preflight_aborts_root_steps_without_privileged_conditions_or_later_mutation() {
    let mut device = crate::executor::FakeDryRunDevice::default();
    device.set_root_preflight_result(Err("root access denied".to_string()));
    let mut guarded = wait_step("guarded", "Guarded", 1);
    guarded.constraints.capabilities = vec!["root_shell".to_string()];
    guarded.skip_if = vec![condition(
        "path_exists",
        json!({ "path": "/data/data/com.example/app" }),
    )];
    let later = wait_step("later", "Later", 1);
    let mut runner = ExecutorRunner::new(ExecutorAdapters::with_device(device));
    let result = runner.run(&plan(vec![guarded, later]));
    assert!(!result.success);
    assert_eq!(result.steps.len(), 2);
    assert_eq!(
        result.steps[0].status,
        crate::executor::StepRunStatus::Failed
    );
    assert_eq!(
        result.steps[1].status,
        crate::executor::StepRunStatus::Blocked
    );
    assert_eq!(runner.adapters().device().root_preflight_calls(), 1);
    assert_eq!(
        runner.adapters().device().commands(),
        &[vec!["root_preflight".to_string()]]
    );
}

#[test]
fn app_private_skip_and_verification_preflight_before_any_device_read() {
    let mut device = crate::executor::FakeDryRunDevice::default();
    device.set_root_preflight_result(Err("root access denied".to_string()));
    let mut guarded = wait_step("guarded", "Guarded", 1);
    guarded.skip_if = vec![condition(
        "path_exists",
        json!({ "path": "/data/data/com.example/app" }),
    )];
    guarded.verify = vec![condition(
        "path_exists",
        json!({ "path": "/data/data/com.example/app" }),
    )];
    let mut runner = ExecutorRunner::new(ExecutorAdapters::with_device(device));
    let result = runner.run(&plan(vec![guarded]));
    assert!(!result.success);
    assert_eq!(runner.adapters().device().root_preflight_calls(), 1);
    assert_eq!(
        runner.adapters().device().commands(),
        &[vec!["root_preflight".to_string()]]
    );
}

#[test]
fn planned_rom_copy_input_refs_resolve_to_typed_executor_values() {
    let tmp = tempfile::tempdir().expect("runtime configuration temp root should be created");
    let source = tmp.path().join("roms");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("game.rom"), b"rom").unwrap();
    let mut input = PlannerInput::from_authored_root(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("authored"),
        vec!["feature.copy_roms".to_string()],
        "plan.feature.copy_roms.001".to_string(),
        "test.plan".to_string(),
        "test.profile".to_string(),
        fixture_device_context(),
        fixture_runtime_capabilities(),
    )
    .unwrap();
    input.explicit_input_bindings.insert(
        "feature.copy_roms/source".to_string(),
        json!(source.to_string_lossy()),
    );
    input.explicit_input_bindings.insert(
        "feature.copy_roms/destination".to_string(),
        json!("internal-games"),
    );
    input
        .explicit_input_bindings
        .insert("feature.copy_roms/policy".to_string(), json!("sync"));
    let result = plan_execution(input);
    let mut execution_plan = result.execution_plan.expect("ROM copy should plan");
    execution_plan.device_plan = Some(crate::planner::ExecutionDevicePlanSnapshot {
        id: "test.plan".to_string(),
        name: None,
        description: None,
    });
    let step = execution_plan
        .steps
        .iter()
        .find(|step| step.id == "feature.copy_roms/copy_rom_library")
        .unwrap();
    for (param, expected_ref) in [
        ("source", "inputs.feature.copy_roms/source"),
        ("dest", "inputs.feature.copy_roms/destination"),
        ("copy_policy", "inputs.feature.copy_roms/policy"),
    ] {
        assert_eq!(
            step.params.get(param),
            Some(&ExecutionParamValue::Ref {
                ref_value: expected_ref.to_string(),
            })
        );
    }

    let runtime_root = tmp.path().join("runtime");
    let cache_root = tmp.path().join("cache");
    let fake_device_root = tmp.path().join("device");
    fs::create_dir_all(fake_device_root.join("storage/emulated/0")).unwrap();
    let setup_location = StorageTargetBinding {
        id: "internal-games".to_string(),
        device_plan: "test.plan".to_string(),
        session_epoch: 1,
        name: "Internal games".to_string(),
        relative_path: "Games".to_string(),
        volume_handle: "a".repeat(32),
        volume_kind: StorageTargetVolumeKind::InternalShared,
        mount_root: "/storage/emulated/0".to_string(),
        volume_identity: "b".repeat(32),
        volume_continuity: "c".repeat(32),
        observation_token: "d".repeat(32),
    };
    let mut runner = ExecutorRunner::new(sandbox_adapters(
        &runtime_root,
        &cache_root,
        &fake_device_root,
        vec![source.clone()],
    ));
    runner
        .prepare_copy_commit_snapshots_with_storage_targets(&mut execution_plan, &[setup_location])
        .expect("reviewed ROM destination snapshot should be prepared");
    let actual = serde_json::to_value(runner.run(&execution_plan))
        .expect("ROM copy result should serialize");
    assert_eq!(actual["success"], true, "{actual:#}");
    assert_eq!(
        fs::read(fake_device_root.join("storage/emulated/0/Games/game.rom")).unwrap(),
        b"rom"
    );
}

fn normalize_tmp_paths(value: Value, tmp_root: &Path) -> Value {
    fn normalize_string(mut value: String, tmp_root: &Path) -> String {
        let mut roots = vec![tmp_root.to_path_buf()];
        if let Ok(canonical) = tmp_root.canonicalize() {
            roots.push(canonical);
        }
        roots.sort_by_key(|path| std::cmp::Reverse(path.as_os_str().len()));
        for root in roots {
            value = value.replace(&root.to_string_lossy().to_string(), "$TMP");
        }
        value
    }

    match value {
        Value::String(value) => Value::String(normalize_string(value, tmp_root)),
        Value::Array(values) => Value::Array(
            values
                .into_iter()
                .map(|value| normalize_tmp_paths(value, tmp_root))
                .collect(),
        ),
        Value::Object(values) => Value::Object(
            values
                .into_iter()
                .map(|(key, value)| (key, normalize_tmp_paths(value, tmp_root)))
                .collect(),
        ),
        other => other,
    }
}

fn runtime_value(type_name: &str, value: Value, location: Option<&str>) -> Value {
    json!({
        "type": type_name,
        "value": value,
        "location": location,
    })
}

fn write_zip(path: &Path, members: &[(&str, &str)]) {
    let file = fs::File::create(path).expect("zip fixture should be writable");
    let mut zip = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default();
    for (name, contents) in members {
        zip.start_file(*name, options)
            .expect("zip member should start");
        zip.write_all(contents.as_bytes())
            .expect("zip member should be writable");
    }
    zip.finish().expect("zip fixture should finish");
}

#[cfg(unix)]
fn write_zip_symlink(path: &Path, name: &str, target: &str) {
    let file = fs::File::create(path).expect("zip fixture should be writable");
    let mut zip = zip::ZipWriter::new(file);
    zip.add_symlink(
        name,
        target,
        zip::write::SimpleFileOptions::default().unix_permissions(0o777),
    )
    .expect("zip symlink member should be writable");
    zip.finish().expect("zip fixture should finish");
}

fn extract_archive_step(id: &str, archive_path: &Path) -> ExecutionStep {
    let mut params = OrderedMap::new();
    params.insert(
        "archive".to_string(),
        literal(runtime_value(
            "file_path",
            json!(archive_path.to_string_lossy().to_string()),
            Some("host"),
        )),
    );
    params.insert("extract_on".to_string(), literal(json!("host")));
    ExecutionStep {
        id: id.to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: None,
        type_name: "extract_archive".to_string(),
        name: "Extract Archive".to_string(),
        note: "Extract Archive".to_string(),
        dependencies: Vec::new(),
        constraints: constraints(),
        permission_plan: None,
        params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    }
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect()
}

fn push_identity_sample(executor: &mut FakeAdbCommandExecutor, android_id: &str) {
    executor.push_completed(
        0,
        "[ro.product.manufacturer]: [Example]\n\
[ro.product.brand]: [Example]\n\
[ro.product.model]: [Example]\n\
[ro.product.name]: [example]\n\
[ro.product.device]: [example]\n\
[ro.product.board]: [board]\n\
[ro.hardware]: [hardware]\n\
[ro.build.version.sdk]: [33]\n\
[ro.product.cpu.abilist]: [arm64-v8a]\n\
[ro.build.fingerprint]: [example/device/example:13/TQ1A:user/release-keys]\n",
        "",
    );
    executor.push_completed(0, &format!("{android_id}\n"), "");
}

fn launch_app_step(id: &str, package_name: &str, activity: Option<&str>) -> ExecutionStep {
    let mut params = OrderedMap::new();
    params.insert("package_name".to_string(), literal(json!(package_name)));
    if let Some(activity) = activity {
        params.insert("activity".to_string(), literal(json!(activity)));
    }
    ExecutionStep {
        id: id.to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: None,
        type_name: "launch_app".to_string(),
        name: "Launch App".to_string(),
        note: "Launch App".to_string(),
        dependencies: Vec::new(),
        constraints: constraints(),
        permission_plan: None,
        params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    }
}

fn force_stop_app_step(id: &str, package_name: &str) -> ExecutionStep {
    let mut params = OrderedMap::new();
    params.insert("package_name".to_string(), literal(json!(package_name)));
    ExecutionStep {
        id: id.to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: None,
        type_name: "force_stop_app".to_string(),
        name: "Force Stop App".to_string(),
        note: "Force Stop App".to_string(),
        dependencies: Vec::new(),
        constraints: constraints(),
        permission_plan: None,
        params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    }
}

#[test]
fn wait_success_matches_compatibility_executor_dry_run_result() {
    let execution_plan = plan(vec![wait_step("example.recipe/wait", "Wait", 10)]);
    let original_plan = execution_plan.clone();

    let (actual, runner) = run_value(&execution_plan, DryRunExecutorAdapters::default());

    assert_eq!(actual, read_golden("phase6o_executor_wait_success.json"));
    assert_eq!(runner.adapters().sleep_calls(), &[0.01]);
    assert_eq!(execution_plan, original_plan);
}

#[test]
fn observed_runner_cancellation_is_requested_in_flight_and_leaves_later_work_unstarted() {
    let execution_plan = plan(vec![
        wait_step("example.recipe/first", "First", 40),
        wait_step("example.recipe/second", "Second", 1),
    ]);
    let cancel = Arc::new(AtomicBool::new(false));
    let in_flight = Arc::new(AtomicBool::new(false));
    let cancellation_before_finish = Arc::new(AtomicBool::new(false));
    let mut runner = ExecutorRunner::new(DryRunExecutorAdapters::default());
    let cancel_for_run = Arc::clone(&cancel);
    let in_flight_for_observer = Arc::clone(&in_flight);
    let cancellation_for_observer = Arc::clone(&cancellation_before_finish);
    let result = runner.run_with_progress_and_cancel_observed(
        &execution_plan,
        |_| {},
        move || cancel_for_run.load(Ordering::Acquire),
        move |lifecycle| match lifecycle {
            OperationLifecycle::Started { step_id } if step_id == "example.recipe/first" => {
                in_flight_for_observer.store(true, Ordering::Release);
                cancel.store(true, Ordering::Release);
                cancellation_for_observer.store(true, Ordering::Release);
            }
            OperationLifecycle::Finished { step_id } if step_id == "example.recipe/first" => {
                assert!(in_flight.load(Ordering::Acquire));
                in_flight.store(false, Ordering::Release);
            }
            _ => {}
        },
    );
    assert!(cancellation_before_finish.load(Ordering::Acquire));
    assert_eq!(
        result.steps[0].status,
        crate::executor::StepRunStatus::Executed
    );
    assert_eq!(
        result.steps[1].status,
        crate::executor::StepRunStatus::Cancelled
    );
    assert_eq!(result.steps.len(), 2);
}

#[test]
fn failures_block_dependents_but_not_unrelated_steps_like_compatibility() {
    let mut downstream = wait_step("example.recipe/downstream", "Downstream", 1);
    downstream.dependencies = vec!["example.recipe/fail".to_string()];
    let execution_plan = plan(vec![
        wait_step("example.recipe/fail", "Fail", 0),
        downstream,
        wait_step("example.recipe/unrelated", "Unrelated", 1),
    ]);
    let original_plan = execution_plan.clone();

    let (actual, _) = run_value(&execution_plan, DryRunExecutorAdapters::default());

    assert_eq!(
        actual,
        read_golden("phase6o_executor_failure_blocking.json")
    );
    assert_eq!(execution_plan, original_plan);
}

#[test]
fn app_context_package_installed_skip_does_not_block_dependents() {
    let mut skipped = wait_step("example.recipe/skipped", "Skipped", 1);
    let mut package_condition = condition("package_installed", json!({}));
    package_condition.app_id = Some("example-app".to_string());
    skipped.skip_if = vec![package_condition];
    let mut downstream = wait_step("example.recipe/downstream", "Downstream", 1);
    downstream.dependencies = vec!["example.recipe/skipped".to_string()];
    let mut execution_plan = plan(vec![skipped, downstream]);
    execution_plan.apps.push(ExecutionAppSnapshot {
        id: "example-app".to_string(),
        name: "Example App".to_string(),
        description: None,
        category: None,
        package_id: "com.example.skip".to_string(),
    });
    let mut adapters = DryRunExecutorAdapters::default();
    adapters
        .device_mut()
        .installed_packages_mut()
        .insert("com.example.skip".to_string());

    let (actual, _) = run_value(&execution_plan, adapters);

    assert_eq!(actual, read_golden("phase6o_executor_skip_if.json"));
}

#[test]
fn package_installed_condition_rejects_arbitrary_parameters_before_device_read() {
    let mut step = wait_step("example.recipe/condition", "Condition", 1);
    step.app_id = Some("example-app".to_string());
    let mut package_condition = condition(
        "package_installed",
        json!({"unexpected_parameter": "ignored-value"}),
    );
    package_condition.app_id = Some("example-app".to_string());
    step.skip_if = vec![package_condition];
    let mut execution_plan = plan(vec![step]);
    execution_plan.apps.push(ExecutionAppSnapshot {
        id: "example-app".to_string(),
        name: "Example App".to_string(),
        description: None,
        category: None,
        package_id: "com.example.qualified".to_string(),
    });

    let (actual, runner) = run_value(&execution_plan, DryRunExecutorAdapters::default());

    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"][0]["status"], "failed");
    assert!(
        actual["steps"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("parameterless")),
        "{actual:#}"
    );
    assert!(runner.adapters().device().commands().is_empty());
}

#[test]
fn app_less_package_installed_condition_fails_without_reading_device_state() {
    let mut step = wait_step("example.recipe/legacy-condition", "Legacy condition", 1);
    step.skip_if = vec![condition(
        "package_installed",
        json!({"package_name": "com.example.legacy"}),
    )];
    let execution_plan = plan(vec![step]);
    let mut adapters = DryRunExecutorAdapters::default();
    adapters
        .device_mut()
        .installed_packages_mut()
        .insert("com.example.legacy".to_string());

    let (actual, runner) = run_value(&execution_plan, adapters);

    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"][0]["status"], "failed");
    assert!(actual["steps"][0]["message"]
        .as_str()
        .is_some_and(|message| message.contains("App Definition context")));
    assert!(runner.adapters().device().commands().is_empty());
}

#[test]
fn verify_uses_only_compatibility_backed_condition_types_and_fails_after_execution() {
    let mut step = wait_step("example.recipe/verify", "Verify", 1);
    step.verify = vec![condition("path_exists", json!({"path": "/sdcard/missing"}))];
    let execution_plan = plan(vec![step]);

    let (actual, runner) = run_value(&execution_plan, DryRunExecutorAdapters::default());

    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"][0]["status"], "failed");
    assert_eq!(actual["steps"][0]["message"], "verify failed: path_exists");
    assert_eq!(
        runner.adapters().device().commands(),
        &[vec![
            "path_exists".to_string(),
            "/sdcard/missing".to_string(),
            "False".to_string(),
        ]]
    );
}

#[test]
fn grant_permissions_legacy_inline_actions_fail_before_device_calls() {
    let mut params = OrderedMap::new();
    params.insert(
        "runtime".to_string(),
        literal(json!([{
            "package_name": "com.example.app",
            "name": "android.permission.POST_NOTIFICATIONS",
            "required": false
        }])),
    );
    params.insert(
        "appops".to_string(),
        literal(json!([{
            "package_name": "com.example.app",
            "op": "MANAGE_EXTERNAL_STORAGE",
            "mode": "allow",
            "required": false,
            "when": {"rooted": false}
        }])),
    );
    let mut grant_step = ExecutionStep {
        id: "example.recipe/grant".to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: None,
        type_name: "grant_permissions".to_string(),
        name: "Grant".to_string(),
        note: "Grant".to_string(),
        dependencies: Vec::new(),
        constraints: constraints(),
        permission_plan: None,
        params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    };
    grant_step.constraints.capabilities =
        vec!["root_shell".to_string(), "app_data_write".to_string()];
    let execution_plan = plan(vec![grant_step]);

    let (actual, runner) = run_value(&execution_plan, DryRunExecutorAdapters::default());

    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"][0]["status"], "failed");
    assert!(actual["steps"][0]["message"]
        .as_str()
        .is_some_and(|message| message.contains("reviewed permission plan is invalid")));
    assert!(runner.adapters().device().commands().is_empty());
    assert_eq!(runner.adapters().device().root_preflight_calls(), 0);
}

#[test]
fn grant_permissions_legacy_actions_fail_closed_and_block_dependents() {
    let mut params = OrderedMap::new();
    params.insert(
        "runtime".to_string(),
        literal(json!([{
            "package_name": "com.example.fail",
            "name": "android.permission.CAMERA",
            "required": true
        }])),
    );
    params.insert(
        "policy".to_string(),
        literal(json!({"on_failure": "warn", "require_all": false})),
    );
    let mut dependent = wait_step("example.recipe/dependent", "Dependent", 1);
    dependent.dependencies = vec!["example.recipe/grant_fail".to_string()];
    let execution_plan = plan(vec![
        ExecutionStep {
            id: "example.recipe/grant_fail".to_string(),
            recipe_ref: "example.recipe".to_string(),
            app_id: None,
            type_name: "grant_permissions".to_string(),
            name: "Grant Fail".to_string(),
            note: "Grant Fail".to_string(),
            dependencies: Vec::new(),
            constraints: constraints(),
            permission_plan: None,
            params,
            skip_if: Vec::new(),
            verify: Vec::new(),
        },
        dependent,
        wait_step("example.recipe/unrelated", "Unrelated", 1),
    ]);
    let (actual, runner) = run_value(&execution_plan, DryRunExecutorAdapters::default());

    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"][0]["status"], "failed");
    assert_eq!(actual["steps"][1]["status"], "blocked");
    assert_eq!(actual["steps"][2]["status"], "executed");
    assert!(runner.adapters().device().commands().is_empty());
}

#[test]
fn real_device_timeout_fails_current_step_and_leaves_later_steps_unscheduled() {
    let mut execution_plan = plan(vec![
        app_permission_step(
            "example.recipe/timeout",
            "timeout-app",
            PermissionSetKind::Baseline,
            PermissionFailurePolicy::Fail,
            vec![app_permission_action_for_package(
                "com.example.timeout",
                "android.permission.CAMERA",
                PermissionActionApplicability::Applicable,
            )],
        ),
        wait_step("example.recipe/dependent", "Dependent", 1),
        wait_step("example.recipe/unrelated", "Unrelated", 1),
    ]);
    execution_plan.apps.push(app_permission_app_snapshot(
        "timeout-app",
        "com.example.timeout",
    ));
    let mut command_executor = FakeAdbCommandExecutor::default();
    command_executor.push_timed_out();
    let device = RealAdbDevice::with_executor("adb", Some("serial"), command_executor);

    let (actual, _) = run_real_adb_value(&execution_plan, device);

    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"].as_array().unwrap().len(), 1);
    assert_eq!(actual["steps"][0]["status"], "failed");
    assert_eq!(
        actual["steps"][0]["message"],
        "The device operation timed out."
    );
    assert!(!actual.to_string().contains("serial"));
}

#[test]
fn real_device_transport_failure_stops_after_prior_evidence_and_keeps_later_steps_unstarted() {
    let mut execution_plan = plan(vec![
        app_permission_step(
            "example.recipe/first",
            "first-app",
            PermissionSetKind::Baseline,
            PermissionFailurePolicy::Fail,
            vec![app_permission_action_for_package(
                "com.example.first",
                "android.permission.CAMERA",
                PermissionActionApplicability::Applicable,
            )],
        ),
        app_permission_step(
            "example.recipe/transport",
            "second-app",
            PermissionSetKind::Baseline,
            PermissionFailurePolicy::Fail,
            vec![app_permission_action_for_package(
                "com.example.second",
                "android.permission.CAMERA",
                PermissionActionApplicability::Applicable,
            )],
        ),
        wait_step("example.recipe/unrelated", "Unrelated", 1),
    ]);
    execution_plan.apps = vec![
        app_permission_app_snapshot("first-app", "com.example.first"),
        app_permission_app_snapshot("second-app", "com.example.second"),
    ];
    let mut command_executor = FakeAdbCommandExecutor::default();
    command_executor.push_completed(0, "", "");
    command_executor.push_completed(1, "", "error: device offline");
    let device = RealAdbDevice::with_executor("adb", Some("reviewed-serial"), command_executor);
    let mut runner = ExecutorRunner::new(ExecutorAdapters::with_device(device));

    let result = runner.run(&execution_plan);

    assert!(!result.success);
    assert_eq!(result.steps.len(), 2);
    assert_eq!(
        result.steps[0].status,
        crate::executor::StepRunStatus::Executed
    );
    assert_eq!(
        result.steps[1].status,
        crate::executor::StepRunStatus::Failed
    );
    assert_eq!(
        result.steps[1].failure_kind,
        Some(StepFailureKind::DeviceOffline)
    );
    assert_eq!(
        result.steps[1].message.as_deref(),
        Some("The reviewed device is offline.")
    );
    assert_eq!(
        runner.adapters().device().command_executor().calls().len(),
        2
    );
    assert!(!serde_json::to_value(&result)
        .unwrap()
        .to_string()
        .contains("reviewed-serial"));
}

#[test]
fn real_device_storage_failure_stops_after_prior_evidence_and_keeps_later_steps_unstarted() {
    let mut execution_plan = plan(vec![
        app_permission_step(
            "example.recipe/first-storage",
            "first-app",
            PermissionSetKind::Baseline,
            PermissionFailurePolicy::Fail,
            vec![app_permission_action_for_package(
                "com.example.first",
                "android.permission.CAMERA",
                PermissionActionApplicability::Applicable,
            )],
        ),
        app_permission_step(
            "example.recipe/storage",
            "second-app",
            PermissionSetKind::Baseline,
            PermissionFailurePolicy::Fail,
            vec![app_permission_action_for_package(
                "com.example.second",
                "android.permission.CAMERA",
                PermissionActionApplicability::Applicable,
            )],
        ),
        wait_step("example.recipe/storage-unrelated", "Unrelated", 1),
    ]);
    execution_plan.apps = vec![
        app_permission_app_snapshot("first-app", "com.example.first"),
        app_permission_app_snapshot("second-app", "com.example.second"),
    ];
    let mut command_executor = FakeAdbCommandExecutor::default();
    command_executor.push_completed(0, "", "");
    command_executor.push_completed(1, "", "mkdir: '/owned/fixture': No space left on device");
    let device = RealAdbDevice::with_executor("adb", Some("reviewed-serial"), command_executor);
    let mut runner = ExecutorRunner::new(ExecutorAdapters::with_device(device));

    let result = runner.run(&execution_plan);

    assert!(!result.success);
    assert_eq!(result.steps.len(), 2);
    assert_eq!(
        result.steps[1].failure_kind,
        Some(StepFailureKind::DeviceStorageExhausted)
    );
    assert_eq!(
        result.steps[1].message.as_deref(),
        Some("The device ran out of storage during execution.")
    );
    assert_eq!(
        runner.adapters().device().command_executor().calls().len(),
        2
    );
}

#[test]
fn transport_failure_in_skip_predicate_fails_current_step_without_false_result_or_followup() {
    let mut guarded = wait_step("example.recipe/guarded", "Guarded", 1);
    guarded.skip_if = vec![condition("path_exists", json!({"path": "/sdcard/guarded"}))];
    let execution_plan = plan(vec![guarded, wait_step("example.recipe/later", "Later", 1)]);
    let mut command_executor = FakeAdbCommandExecutor::default();
    command_executor.push_completed(1, "", "error: no devices/emulators found");
    let device = RealAdbDevice::with_executor("adb", Some("reviewed-serial"), command_executor);
    let mut runner = ExecutorRunner::new(ExecutorAdapters::with_device(device));

    let result = runner.run(&execution_plan);

    assert_eq!(result.steps.len(), 1);
    assert_eq!(
        result.steps[0].failure_kind,
        Some(StepFailureKind::DeviceDisconnected)
    );
    assert_eq!(
        runner.adapters().device().command_executor().calls().len(),
        1
    );
}

#[test]
fn transport_failure_in_root_preflight_fails_current_step_and_stops_later_work() {
    let mut rooted = wait_step("example.recipe/rooted", "Rooted", 1);
    rooted.constraints.capabilities = vec!["root_shell".to_string()];
    rooted.skip_if = vec![condition(
        "path_exists",
        json!({"path": "/data/data/com.example/rooted"}),
    )];
    let execution_plan = plan(vec![rooted, wait_step("example.recipe/later", "Later", 1)]);
    let mut command_executor = FakeAdbCommandExecutor::default();
    command_executor.push_completed(1, "", "error: device unauthorized");
    let device = RealAdbDevice::with_executor("adb", Some("reviewed-serial"), command_executor);
    let mut runner = ExecutorRunner::new(ExecutorAdapters::with_device(device));

    let result = runner.run(&execution_plan);

    assert_eq!(result.steps.len(), 1);
    assert_eq!(
        result.steps[0].failure_kind,
        Some(StepFailureKind::DeviceUnauthorized)
    );
    assert_eq!(
        runner.adapters().device().command_executor().calls().len(),
        1
    );
}

#[test]
fn transport_failure_during_verification_preserves_completed_operation_outputs() {
    let mut step = app_permission_step(
        "example.recipe/verify_transport",
        "verify-app",
        PermissionSetKind::Baseline,
        PermissionFailurePolicy::Fail,
        vec![app_permission_action_for_package(
            "com.example.verify",
            "android.permission.CAMERA",
            PermissionActionApplicability::Applicable,
        )],
    );
    step.verify = vec![condition("path_exists", json!({"path": "/sdcard/verify"}))];
    let mut command_executor = FakeAdbCommandExecutor::default();
    command_executor.push_completed(0, "", "");
    command_executor.push_completed(1, "", "error: connection reset by peer");
    let device = RealAdbDevice::with_executor("adb", Some("reviewed-serial"), command_executor);
    let mut runner = ExecutorRunner::new(ExecutorAdapters::with_device(device));

    let mut execution_plan = plan(vec![step, wait_step("example.recipe/later", "Later", 1)]);
    execution_plan.apps.push(app_permission_app_snapshot(
        "verify-app",
        "com.example.verify",
    ));
    let result = runner.run(&execution_plan);

    assert_eq!(result.steps.len(), 1);
    assert_eq!(
        result.steps[0].failure_kind,
        Some(StepFailureKind::TransportReset)
    );
    assert!(result.steps[0].outputs.contains_key("permission_results"));
    assert_eq!(
        runner.adapters().device().command_executor().calls().len(),
        2
    );
}

#[test]
fn warn_policy_does_not_downgrade_permission_transport_failure_or_followup() {
    let execution_plan = app_permission_plan_for_app(
        "optional-app",
        "com.example.optional",
        PermissionSetKind::Baseline,
        PermissionFailurePolicy::Warn,
        vec![
            app_permission_action_for_package(
                "com.example.optional",
                "android.permission.CAMERA",
                PermissionActionApplicability::Applicable,
            ),
            app_permission_action_for_package(
                "com.example.optional",
                "android.permission.RECORD_AUDIO",
                PermissionActionApplicability::Applicable,
            ),
        ],
    );
    let mut command_executor = FakeAdbCommandExecutor::default();
    command_executor.push_completed(1, "", "error: device unauthorized");
    command_executor.push_completed(0, "", "");
    let device = RealAdbDevice::with_executor("adb", Some("reviewed-serial"), command_executor);
    let mut runner = ExecutorRunner::new(ExecutorAdapters::with_device(device));

    let result = runner.run(&execution_plan);

    assert_eq!(
        result.steps[0].failure_kind,
        Some(StepFailureKind::DeviceUnauthorized)
    );
    assert_eq!(
        runner.adapters().device().command_executor().calls().len(),
        1
    );
    assert!(result.steps[0]
        .outputs
        .get("permission_results")
        .and_then(|value| value.value.get("actions"))
        .and_then(Value::as_array)
        .is_some_and(|actions| actions.len() == 1));
}

#[test]
fn device_fail_stop_predicate_excludes_ordinary_and_root_failures() {
    assert!(StepFailureKind::OperationTimedOut.requires_device_fail_stop());
    assert!(StepFailureKind::DeviceOffline.requires_device_fail_stop());
    assert!(StepFailureKind::TransportFailure.requires_device_fail_stop());
    assert!(
        StepFailureKind::DeviceIdentityChanged(IdentityCheckPhase::PostOperation)
            .requires_device_fail_stop()
    );
    assert!(
        StepFailureKind::DeviceIdentityUnverified(IdentityCheckPhase::PreOperation)
            .requires_device_fail_stop()
    );
    assert!(!StepFailureKind::OperationCommandFailed.requires_device_fail_stop());
    assert!(!StepFailureKind::RootDenied.requires_device_fail_stop());
    assert!(!StepFailureKind::RootUnavailable.requires_device_fail_stop());
    assert!(StepFailureKind::RootAuthorityRevoked.requires_device_fail_stop());
    assert!(StepFailureKind::RootAuthorityUnverified.requires_device_fail_stop());
    assert!(StepFailureKind::DeviceStorageExhausted.requires_device_fail_stop());
    assert!(!StepFailureKind::OperationFailed.requires_device_fail_stop());
    assert!(DeviceOperationKind::AdbServerUnavailable.requires_device_fail_stop());
    assert!(!DeviceOperationKind::CommandFailed.requires_device_fail_stop());
}

#[test]
fn every_private_adb_transport_kind_maps_through_device_operation_kind() {
    let cases = [
        (
            AdbCommandError::DeviceOffline,
            DeviceOperationKind::DeviceOffline,
        ),
        (
            AdbCommandError::DeviceUnauthorized,
            DeviceOperationKind::DeviceUnauthorized,
        ),
        (
            AdbCommandError::DeviceDisconnected,
            DeviceOperationKind::DeviceDisconnected,
        ),
        (
            AdbCommandError::DeviceStorageExhausted,
            DeviceOperationKind::DeviceStorageExhausted,
        ),
        (
            AdbCommandError::AdbServerUnavailable,
            DeviceOperationKind::AdbServerUnavailable,
        ),
        (
            AdbCommandError::TransportReset,
            DeviceOperationKind::TransportReset,
        ),
        (
            AdbCommandError::TransportFailure,
            DeviceOperationKind::TransportFailure,
        ),
        (
            AdbCommandError::DeviceIdentityChanged {
                phase: IdentityCheckPhase::PostOperation,
            },
            DeviceOperationKind::DeviceIdentityChanged(IdentityCheckPhase::PostOperation),
        ),
        (
            AdbCommandError::DeviceIdentityUnverified {
                phase: IdentityCheckPhase::PreOperation,
            },
            DeviceOperationKind::DeviceIdentityUnverified(IdentityCheckPhase::PreOperation),
        ),
        (
            AdbCommandError::RootAuthorityRevoked,
            DeviceOperationKind::RootAuthorityRevoked,
        ),
        (
            AdbCommandError::RootAuthorityUnverified,
            DeviceOperationKind::RootAuthorityUnverified,
        ),
    ];
    for (error, expected) in cases {
        assert_eq!(map_adb_error(error).kind, expected);
    }

    assert_eq!(
        map_adb_error(AdbCommandError::TimedOut {
            cleanup: ProcessCleanup::Confirmed,
        })
        .kind,
        DeviceOperationKind::TimedOut
    );
    assert_eq!(
        map_adb_error(AdbCommandError::ProcessFailed {
            kind: ProcessFailureKind::StdoutOverflow,
            cleanup: ProcessCleanup::Confirmed,
        })
        .kind,
        DeviceOperationKind::ProcessFailed
    );
    assert_eq!(
        map_adb_error(AdbCommandError::CommandFailed {
            args: Vec::new(),
            returncode: 1,
            stderr: String::new(),
        })
        .kind,
        DeviceOperationKind::CommandFailed
    );
    let restricted_denial =
        map_adb_error(AdbCommandError::RestrictedExecutionPrivilegedEffectDenied);
    assert_eq!(
        restricted_denial.kind,
        DeviceOperationKind::RestrictedExecutionDenied
    );
    assert!(restricted_denial.kind.requires_device_fail_stop());
    assert!(!restricted_denial
        .kind
        .may_have_unconfirmed_remote_completion());
}

#[test]
fn post_operation_identity_failure_fail_stops_and_preserves_partial_permission_evidence() {
    let first = app_permission_step(
        "example.recipe/first",
        "first-app",
        PermissionSetKind::Baseline,
        PermissionFailurePolicy::Warn,
        vec![app_permission_action_for_package(
            "com.example.first",
            "android.permission.CAMERA",
            PermissionActionApplicability::Applicable,
        )],
    );
    let second = app_permission_step(
        "example.recipe/second",
        "second-app",
        PermissionSetKind::Baseline,
        PermissionFailurePolicy::Warn,
        vec![app_permission_action_for_package(
            "com.example.second",
            "android.permission.CAMERA",
            PermissionActionApplicability::Applicable,
        )],
    );
    let mut execution_plan = plan_for_reviewed_target(plan(vec![first, second]));
    execution_plan.apps = vec![
        app_permission_app_snapshot("first-app", "com.example.first"),
        app_permission_app_snapshot("second-app", "com.example.second"),
    ];

    let mut executor = FakeAdbCommandExecutor::default();
    push_identity_sample(&mut executor, "a1b2");
    push_identity_sample(&mut executor, "a1b2");
    executor.push_completed(0, "", "");
    push_identity_sample(&mut executor, "c3d4");
    push_identity_sample(&mut executor, "c3d4");
    let device = RealAdbDevice::with_executor("adb", Some("serial-a"), executor);

    let (actual, runner) = run_real_adb_value(&execution_plan, device);

    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"].as_array().unwrap().len(), 1);
    assert_eq!(actual["steps"][0]["status"], "failed");
    assert_eq!(
        actual["steps"][0]["message"],
        "The device identity could not be verified after the operation may have run."
    );
    assert_eq!(
        actual["steps"][0]["outputs"]["permission_results"]["value"]["actions"][0]["status"],
        "failed"
    );
    assert_eq!(
        runner.adapters().device().command_executor().operations(),
        &[
            ProcessOperation::Probe,
            ProcessOperation::Probe,
            ProcessOperation::Probe,
            ProcessOperation::Probe,
            ProcessOperation::ShellMutation,
            ProcessOperation::Probe,
            ProcessOperation::Probe,
            ProcessOperation::Probe,
            ProcessOperation::Probe,
        ]
    );
}

#[test]
fn file_exists_condition_uses_compatibility_dry_run_path_and_directory_state() {
    let mut step = wait_step("example.recipe/verify_file", "Verify File", 1);
    step.verify = vec![condition("file_exists", json!({"path": "/sdcard/config"}))];
    let execution_plan = plan(vec![step]);
    let mut adapters = DryRunExecutorAdapters::default();
    adapters
        .device_mut()
        .remote_paths_mut()
        .insert("/sdcard/config".to_string());
    adapters
        .device_mut()
        .remote_dirs_mut()
        .insert("/sdcard/config".to_string());

    let (actual, runner) = run_value(&execution_plan, adapters);

    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"][0]["message"], "verify failed: file_exists");
    assert_eq!(
        runner.adapters().device().commands(),
        &[
            vec![
                "path_exists".to_string(),
                "/sdcard/config".to_string(),
                "False".to_string(),
            ],
            vec![
                "path_is_dir".to_string(),
                "/sdcard/config".to_string(),
                "False".to_string(),
            ],
        ]
    );
}

#[test]
fn app_permission_warn_policy_reports_command_failure_without_failing_the_step() {
    let permission = "android.permission.CAMERA";
    let execution_plan = app_permission_plan(
        PermissionSetKind::Baseline,
        PermissionFailurePolicy::Warn,
        vec![app_permission_action(
            permission,
            PermissionActionApplicability::Applicable,
        )],
    );
    let mut adapters = DryRunExecutorAdapters::default();
    adapters.device_mut().fail_permission_operation(
        PermissionOperation::GrantRuntimePermission {
            package_name: "com.example.permission".to_string(),
            permission: permission.to_string(),
            permission_set: PermissionSetKind::Baseline,
        },
        "permission denied",
    );
    let (actual, _) = run_value(&execution_plan, adapters);
    assert_eq!(actual["success"], true);
    assert_eq!(actual["steps"][0]["status"], "executed");
    assert_eq!(
        actual["steps"][0]["outputs"]["permission_results"]["value"]["actions"][0]["status"],
        "failed"
    );
    assert_eq!(
        actual["steps"][0]["outputs"]["permission_results"]["value"]["actions"][0]["message"],
        "permission denied"
    );
}

#[test]
fn app_permission_fail_policy_promotes_command_failure_to_step_failure() {
    let permission = "android.permission.CAMERA";
    let execution_plan = app_permission_plan(
        PermissionSetKind::Baseline,
        PermissionFailurePolicy::Fail,
        vec![app_permission_action(
            permission,
            PermissionActionApplicability::Applicable,
        )],
    );
    let mut adapters = DryRunExecutorAdapters::default();
    adapters.device_mut().fail_permission_operation(
        PermissionOperation::GrantRuntimePermission {
            package_name: "com.example.permission".to_string(),
            permission: permission.to_string(),
            permission_set: PermissionSetKind::Baseline,
        },
        "permission denied",
    );
    let (actual, _) = run_value(&execution_plan, adapters);
    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"][0]["status"], "failed");
    assert_eq!(actual["steps"][0]["message"], "permission denied");
}

#[test]
fn install_apk_rejects_invalid_local_inputs_before_device_calls() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let non_apk = tmp.path().join("example.txt");
    fs::write(&non_apk, "not an apk").expect("non-apk fixture should be writable");
    let missing_apk = tmp.path().join("missing.apk");
    let provenance = crate::planner::ExecutionArtifactAppProvenance {
        app_id: "example-app".to_string(),
        artifact_id: "apk".to_string(),
        kind: "apk".to_string(),
    };

    let (non_apk_result, non_apk_runner) = run_value(
        &local_input_app_install_plan(&non_apk, "com.example.app", Some(provenance.clone())),
        sandbox_adapters(
            &tmp.path().join("runtime-non-apk"),
            &tmp.path().join("cache-non-apk"),
            &tmp.path().join("device-non-apk"),
            vec![tmp.path().to_path_buf()],
        ),
    );
    assert_eq!(non_apk_result["success"], false);
    let non_apk_message = non_apk_result["steps"][1]["message"]
        .as_str()
        .expect("invalid APK extension should report a message");
    assert!(non_apk_message.starts_with("install_apk requires an .apk file, got:"));
    assert!(non_apk_message.ends_with(".txt"));
    assert!(non_apk_runner.adapters().device().commands().is_empty());

    let (missing_result, missing_runner) = run_value(
        &local_input_app_install_plan(&missing_apk, "com.example.app", Some(provenance)),
        sandbox_adapters(
            &tmp.path().join("runtime-missing"),
            &tmp.path().join("cache-missing"),
            &tmp.path().join("device-missing"),
            vec![tmp.path().to_path_buf()],
        ),
    );
    assert_eq!(missing_result["success"], false);
    let missing_message = missing_result["steps"][0]["message"]
        .as_str()
        .expect("missing APK should report a message");
    assert_eq!(
        missing_message,
        "artifact_source_not_found: Local input admission failed."
    );
    assert_eq!(missing_result["steps"][1]["status"], "blocked");
    assert!(missing_runner.adapters().device().commands().is_empty());
}

#[test]
fn launch_and_force_stop_dry_run_match_compatibility_empty_outputs_and_internal_logs() {
    let mut launch = launch_app_step(
        "example.recipe/launch",
        "com.example.missing",
        Some("com.example.missing.MainActivity"),
    );
    launch.app_id = Some("example-app".to_string());
    let mut force_stop = force_stop_app_step("example.recipe/force_stop", "com.example.missing");
    force_stop.app_id = Some("example-app".to_string());
    let mut execution_plan = plan(vec![launch, force_stop]);
    execution_plan.apps.push(ExecutionAppSnapshot {
        id: "example-app".to_string(),
        name: "Example App".to_string(),
        description: None,
        category: None,
        package_id: "com.example.missing".to_string(),
    });

    let (actual, runner) = run_value(&execution_plan, DryRunExecutorAdapters::default());

    assert_eq!(
        actual,
        read_golden("phase6q_executor_launch_force_stop.json")
    );
    assert_eq!(actual["success"], true, "{actual:#}");
    assert_eq!(
        actual["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| step["outputs"].clone())
            .collect::<Vec<_>>(),
        vec![json!({}), json!({})]
    );
    assert_eq!(
        runner.adapters().device().commands(),
        &[
            vec![
                "launch_app".to_string(),
                "com.example.missing".to_string(),
                "com.example.missing.MainActivity".to_string(),
            ],
            vec![
                "force_stop_app".to_string(),
                "com.example.missing".to_string(),
            ],
        ]
    );
    assert!(!actual.to_string().contains("launch_app"));
    assert!(!actual.to_string().contains("force_stop_app"));
}

#[test]
fn app_aware_lifecycle_requires_the_reviewed_snapshot_and_concrete_target_before_device_calls() {
    let app = crate::planner::ExecutionAppSnapshot {
        id: "example-app".to_string(),
        name: "Example App".to_string(),
        description: None,
        category: None,
        package_id: "com.example.app".to_string(),
    };
    let mut launch = launch_app_step(
        "example.recipe/launch",
        "com.example.app",
        Some("com.example.app.MainActivity"),
    );
    launch.app_id = Some(app.id.clone());
    let mut stop = force_stop_app_step("example.recipe/stop", "com.example.app");
    stop.app_id = Some(app.id.clone());
    let mut valid = plan(vec![launch, stop]);
    valid.apps.push(app.clone());
    let (result, runner) = run_value(&valid, DryRunExecutorAdapters::default());
    assert_eq!(result["success"], true);
    assert_eq!(runner.adapters().device().commands().len(), 2);

    let mut invalid_plans = Vec::new();
    let mut app_less_launch = valid.clone();
    app_less_launch.steps[0].app_id = None;
    invalid_plans.push(app_less_launch);
    let mut app_less_stop = valid.clone();
    app_less_stop.steps[1].app_id = None;
    invalid_plans.push(app_less_stop);
    let mut missing = valid.clone();
    missing.apps.clear();
    invalid_plans.push(missing);
    let mut duplicate = valid.clone();
    duplicate.apps.push(app);
    invalid_plans.push(duplicate);
    let mut package = valid.clone();
    package.steps[0].params.insert(
        "package_name".to_string(),
        literal(json!("com.example.other")),
    );
    invalid_plans.push(package);
    let mut no_activity = valid.clone();
    no_activity.steps[0].params.shift_remove("activity");
    invalid_plans.push(no_activity);
    let mut malformed_activity = valid.clone();
    malformed_activity.steps[0]
        .params
        .insert("activity".to_string(), literal(json!(".MainActivity")));
    invalid_plans.push(malformed_activity);
    let mut dynamic = valid.clone();
    dynamic.steps[0].params.insert(
        "activity".to_string(),
        ExecutionParamValue::Ref {
            ref_value: "steps.other.outputs.activity".to_string(),
        },
    );
    invalid_plans.push(dynamic);
    let mut stop_package = valid.clone();
    stop_package.steps[1].params.insert(
        "package_name".to_string(),
        literal(json!("com.example.other")),
    );
    invalid_plans.push(stop_package);

    for invalid in invalid_plans {
        let (result, runner) = run_value(&invalid, DryRunExecutorAdapters::default());
        assert_eq!(result["success"], false, "{invalid:?}");
        assert!(result["steps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|step| step["status"] == "failed"));
        let commands = runner.adapters().device().commands();
        if result["steps"][0]["status"] == "failed" {
            assert!(
                !commands.iter().any(|command| command[0] == "launch_app"),
                "{invalid:?}"
            );
        }
        if result["steps"][1]["status"] == "failed" {
            assert!(
                !commands
                    .iter()
                    .any(|command| command[0] == "force_stop_app"),
                "{invalid:?}"
            );
        }
    }
}

#[test]
fn device_app_failures_block_dependents_but_unrelated_steps_continue() {
    let mut dependent = wait_step("example.recipe/dependent", "Dependent", 1);
    dependent.dependencies = vec!["example.recipe/launch".to_string()];
    let mut launch = launch_app_step(
        "example.recipe/launch",
        "com.example.fail",
        Some("com.example.fail.MainActivity"),
    );
    launch.app_id = Some("example-app".to_string());
    let mut execution_plan = plan(vec![
        launch,
        dependent,
        wait_step("example.recipe/unrelated", "Unrelated", 1),
    ]);
    execution_plan.apps.push(ExecutionAppSnapshot {
        id: "example-app".to_string(),
        name: "Example App".to_string(),
        description: None,
        category: None,
        package_id: "com.example.fail".to_string(),
    });
    let mut adapters = DryRunExecutorAdapters::default();
    adapters.device_mut().fail_launch_app(
        "com.example.fail",
        Some("com.example.fail.MainActivity"),
        "launch denied",
    );

    let (actual, runner) = run_value(&execution_plan, adapters);

    assert_eq!(
        actual,
        read_golden("phase6q_executor_device_app_failure_blocking.json")
    );
    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"][0]["status"], "failed");
    assert_eq!(actual["steps"][0]["message"], "launch denied");
    assert_eq!(actual["steps"][1]["status"], "blocked");
    assert_eq!(actual["steps"][2]["status"], "executed");
    assert_eq!(
        runner.adapters().device().commands(),
        &[vec![
            "launch_app".to_string(),
            "com.example.fail".to_string(),
            "com.example.fail.MainActivity".to_string(),
        ]]
    );
}

#[test]
fn force_stop_rejects_blank_package_name_with_compatibility_executor_message() {
    let execution_plan = plan(vec![force_stop_app_step(
        "example.recipe/force_stop",
        "   ",
    )]);

    let (actual, runner) = run_value(&execution_plan, DryRunExecutorAdapters::default());

    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"][0]["status"], "failed");
    assert!(actual["steps"][0]["message"]
        .as_str()
        .is_some_and(|message| message.contains("App force-stop identity is invalid")));
    assert!(runner.adapters().device().commands().is_empty());
}

#[test]
fn permission_fail_policy_preserves_partial_app_permission_results() {
    let permissions = [
        "android.permission.POST_NOTIFICATIONS",
        "android.permission.CAMERA",
        "android.permission.RECORD_AUDIO",
    ];
    let execution_plan = app_permission_plan(
        PermissionSetKind::Baseline,
        PermissionFailurePolicy::Fail,
        permissions
            .iter()
            .map(|permission| {
                app_permission_action(permission, PermissionActionApplicability::Applicable)
            })
            .collect(),
    );
    let mut adapters = DryRunExecutorAdapters::default();
    adapters.device_mut().fail_permission_operation(
        PermissionOperation::GrantRuntimePermission {
            package_name: "com.example.permission".to_string(),
            permission: "android.permission.CAMERA".to_string(),
            permission_set: PermissionSetKind::Baseline,
        },
        "permission denied",
    );
    let (actual, _) = run_value(&execution_plan, adapters);
    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"][0]["status"], "failed");
    assert_eq!(actual["steps"][0]["message"], "permission denied");
    let actions = actual["steps"][0]["outputs"]["permission_results"]["value"]["actions"]
        .as_array()
        .unwrap();
    assert_eq!(actions.len(), 3);
    assert_eq!(actions[0]["status"], "executed");
    assert_eq!(actions[1]["status"], "failed");
    assert_eq!(actions[1]["message"], "permission denied");
    assert_eq!(actions[2]["status"], "executed");
}

#[test]
fn permission_plan_matrix_covers_api_gating_and_failure_policy() {
    let actions = vec![
        app_permission_action(
            "android.permission.CAMERA",
            PermissionActionApplicability::Applicable,
        ),
        PermissionPlanAction::RuntimePermission {
            package_name: "com.example.permission".to_string(),
            permission: "android.permission.POST_NOTIFICATIONS".to_string(),
            android_api_min: Some(34),
            android_api_max: None,
            applicability: PermissionActionApplicability::NotApplicable {
                reason: crate::planner::PermissionNotApplicableReason::AndroidApiBelowMinimum {
                    actual: 33,
                    minimum: 34,
                },
            },
        },
    ];
    let mut execution_plan = app_permission_plan(
        PermissionSetKind::Baseline,
        PermissionFailurePolicy::Warn,
        actions,
    );
    execution_plan.device_context.android_api_level = Some(33);
    let mut adapters = DryRunExecutorAdapters::default();
    adapters.device_mut().fail_permission_operation(
        PermissionOperation::GrantRuntimePermission {
            package_name: "com.example.permission".to_string(),
            permission: "android.permission.CAMERA".to_string(),
            permission_set: PermissionSetKind::Baseline,
        },
        "permission denied",
    );
    let (actual, _) = run_value(&execution_plan, adapters);
    assert_eq!(actual["success"], true);
    let actions = actual["steps"][0]["outputs"]["permission_results"]["value"]["actions"]
        .as_array()
        .unwrap();
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0]["status"], "failed");
    assert_eq!(actions[0]["message"], "permission denied");
    assert_eq!(actions[1]["status"], "not_applicable");
    assert_eq!(
        actions[1]["reason"],
        "Android API level 33 is below the action minimum of 34."
    );
}

#[test]
fn path_exists_and_file_exists_match_dry_run_remote_file_dir_and_missing_state() {
    let mut file_step = wait_step("example.recipe/file", "File", 1);
    file_step.verify = vec![condition(
        "file_exists",
        json!({"path": "/sdcard/file.bin"}),
    )];
    let mut directory_step = wait_step("example.recipe/directory", "Directory", 1);
    directory_step.verify = vec![condition("file_exists", json!({"path": "/sdcard/dir"}))];
    let mut path_step = wait_step("example.recipe/path", "Path", 1);
    path_step.verify = vec![condition("path_exists", json!({"path": "/sdcard/dir"}))];
    let mut missing_step = wait_step("example.recipe/missing", "Missing", 1);
    missing_step.verify = vec![condition("path_exists", json!({"path": "/sdcard/missing"}))];
    let execution_plan = plan(vec![file_step, directory_step, path_step, missing_step]);
    let mut adapters = DryRunExecutorAdapters::default();
    adapters
        .device_mut()
        .remote_paths_mut()
        .insert("/sdcard/file.bin".to_string());
    adapters
        .device_mut()
        .remote_paths_mut()
        .insert("/sdcard/dir".to_string());
    adapters
        .device_mut()
        .remote_dirs_mut()
        .insert("/sdcard/dir".to_string());

    let (actual, runner) = run_value(&execution_plan, adapters);

    assert_eq!(
        actual,
        read_golden("phase6q_executor_file_dir_conditions.json")
    );
    assert_eq!(actual["success"], false);
    assert_eq!(
        actual["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| step["status"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["executed", "failed", "executed", "failed"]
    );
    assert_eq!(actual["steps"][1]["message"], "verify failed: file_exists");
    assert_eq!(actual["steps"][3]["message"], "verify failed: path_exists");
    assert_eq!(
        runner.adapters().device().commands(),
        &[
            vec![
                "path_exists".to_string(),
                "/sdcard/file.bin".to_string(),
                "False".to_string(),
            ],
            vec![
                "path_is_dir".to_string(),
                "/sdcard/file.bin".to_string(),
                "False".to_string(),
            ],
            vec![
                "path_exists".to_string(),
                "/sdcard/dir".to_string(),
                "False".to_string(),
            ],
            vec![
                "path_is_dir".to_string(),
                "/sdcard/dir".to_string(),
                "False".to_string(),
            ],
            vec![
                "path_exists".to_string(),
                "/sdcard/dir".to_string(),
                "False".to_string(),
            ],
            vec![
                "path_exists".to_string(),
                "/sdcard/missing".to_string(),
                "False".to_string(),
            ],
        ]
    );
}

#[test]
fn real_adb_device_construction_does_not_run_commands() {
    let executor = FakeAdbCommandExecutor::default();
    let device = RealAdbDevice::with_executor("adb", Some("emulator-5554"), executor);

    assert!(device.command_executor().calls().is_empty());
}

#[test]
fn adb_shell_payload_quoting_matches_compatibility_shlex_join() {
    let mut executor = FakeAdbCommandExecutor::default();
    for _ in 0..4 {
        executor.push_completed(0, "", "");
    }
    executor.push_completed(0, "uid=0(root) gid=0(root) context=u:r:su:s0\n", "");
    let mut device = RealAdbDevice::with_executor("adb", Some("emulator-5554"), executor);
    device.configure_root_authority(true);

    assert!(device.path_exists("/sdcard/My File.txt").unwrap());
    assert!(device.path_exists("/sdcard/has'quote.txt").unwrap());
    assert!(device
        .path_exists("/sdcard/double\"quote $dollar *glob [x] semi; slash\\")
        .unwrap());
    assert!(device.path_exists("-leading-dash").unwrap());
    assert!(device
        .path_exists("/data/data/com.example/weird path")
        .unwrap());

    assert_eq!(
        device.command_executor().calls(),
        &[
            vec![
                "adb".to_string(),
                "-s".to_string(),
                "emulator-5554".to_string(),
                "shell".to_string(),
                "test -e '/sdcard/My File.txt'".to_string(),
            ],
            vec![
                "adb".to_string(),
                "-s".to_string(),
                "emulator-5554".to_string(),
                "shell".to_string(),
                r#"test -e '/sdcard/has'"'"'quote.txt'"#.to_string(),
            ],
            vec![
                "adb".to_string(),
                "-s".to_string(),
                "emulator-5554".to_string(),
                "shell".to_string(),
                r#"test -e '/sdcard/double"quote $dollar *glob [x] semi; slash\'"#.to_string(),
            ],
            vec![
                "adb".to_string(),
                "-s".to_string(),
                "emulator-5554".to_string(),
                "shell".to_string(),
                "test -e -leading-dash".to_string(),
            ],
            vec![
                "adb".to_string(),
                "-s".to_string(),
                "emulator-5554".to_string(),
                "shell".to_string(),
                "su".to_string(),
                "-c".to_string(),
                "id".to_string(),
            ],
            vec![
                "adb".to_string(),
                "-s".to_string(),
                "emulator-5554".to_string(),
                "shell".to_string(),
                r#"su -c 'test -e '"'"'/data/data/com.example/weird path'"'"''"#.to_string(),
            ],
        ]
    );
}

#[test]
fn app_private_operations_route_through_safely_quoted_su_without_privileging_shared_storage() {
    let mut executor = FakeAdbCommandExecutor::default();
    for _ in 0..12 {
        executor.push_completed(0, "uid=0(root) gid=0(root) context=u:r:su:s0\n", "");
    }
    let mut device = RealAdbDevice::with_executor("adb", Some("root-device"), executor);
    device.configure_root_authority(true);
    let data_data = "/data/data/com.emuchef.fixture/space '$dollar;*[]\\";
    let data_user = "/data/user/0/com.emuchef.fixture/space '$dollar;*[]\\";

    assert!(device.path_exists(data_data).unwrap());
    assert!(device.path_is_dir(data_user).unwrap());
    device.mkdir_p(data_data).unwrap();
    device.remove_file(data_user).unwrap();
    device.remove_tree(data_data).unwrap();
    device
        .copy_on_device(data_data, data_user, true, false)
        .unwrap();
    device.mkdir_p("/sdcard/EmuChef Qualification").unwrap();

    let calls = device.command_executor().calls();
    assert_eq!(calls.len(), 13);
    let root_probes = calls
        .iter()
        .filter(|call| {
            call.ends_with(&[
                "shell".to_string(),
                "su".to_string(),
                "-c".to_string(),
                "id".to_string(),
            ])
        })
        .collect::<Vec<_>>();
    assert_eq!(root_probes.len(), 6);
    let privileged_calls = calls
        .iter()
        .filter(|call| {
            call.last()
                .is_some_and(|payload| payload.starts_with("su -c '"))
        })
        .collect::<Vec<_>>();
    assert_eq!(privileged_calls.len(), 6);
    for call in privileged_calls {
        let payload = call.last().expect("app-private shell call needs a payload");
        assert!(
            payload.starts_with("su -c '"),
            "privileged payload: {payload}"
        );
        assert!(
            payload.contains("'\"'\"'"),
            "nested single quotes must use the standard shell-safe escape: {payload}"
        );
        assert!(payload.contains("$dollar;*[]\\"));
    }
    assert_eq!(
        calls[12].last().map(String::as_str),
        Some("mkdir -p '/sdcard/EmuChef Qualification'")
    );
}

#[test]
fn authority_loss_after_successful_preflight_fails_first_privileged_mutation_and_blocks_dependency()
{
    let temp = tempfile::tempdir().expect("host source root should be created");
    let source = temp.path().join("nested");
    fs::create_dir(&source).expect("directory source should be created");
    fs::write(source.join("payload.txt"), "payload").expect("source should be writable");
    let destination = "/data/user/0/com.emuchef.fixture/emuchef-qualification-user/revoked";

    let mut copy = wait_step("root-copy", "Root copy", 1);
    copy.type_name = "copy_files".to_string();
    copy.params.clear();
    copy.params.insert(
        "source".to_string(),
        literal(runtime_value("directory_path", json!(source), Some("host"))),
    );
    copy.params
        .insert("dest".to_string(), literal(json!(destination)));
    copy.params
        .insert("copy_policy".to_string(), literal(json!("replace")));
    let mut dependent = wait_step("dependent", "Dependent", 1);
    dependent.dependencies = vec![copy.id.clone()];

    let mut executor = FakeAdbCommandExecutor::default();
    executor.push_completed(0, "", "");
    executor.push_completed(0, "", "");
    executor.push_completed(0, "uid=0(root) gid=0(root) context=u:r:su:s0\n", "");
    executor.push_completed(0, "", "");
    executor.push_completed(1, "", "su: permission denied");
    executor.push_completed(0, "", "");
    let device = RealAdbDevice::with_executor("adb", Some("root-device"), executor);
    let sandbox = tempfile::tempdir().expect("executor sandbox should be created");
    let mut runner = ExecutorRunner::new(ExecutorAdapters::with_device_and_sandbox_roots(
        device,
        sandbox.path().join("runtime"),
        sandbox.path().join("cache"),
        sandbox.path().join("fake-device"),
        vec![temp.path().to_path_buf()],
        false,
    ));

    let result = runner.run(&plan(vec![copy, dependent]));

    assert!(!result.success);
    assert_eq!(
        result.steps.len(),
        2,
        "pre-review validation records the rejected copy and blocks dependent work"
    );
    assert_eq!(
        result.steps[0].status,
        crate::executor::StepRunStatus::Failed
    );
    assert_eq!(
        result.steps[1].status,
        crate::executor::StepRunStatus::Blocked
    );
    assert!(
        runner
            .adapters()
            .device()
            .command_executor()
            .calls()
            .is_empty(),
        "unsupported device sources must not reach adb"
    );
}

#[test]
fn adb_result_mapping_uses_fake_executor_without_launching_processes() {
    let mut executor = FakeAdbCommandExecutor::default();
    executor.push_completed(1, "", "ordinary ADB failure\n");
    let mut device = RealAdbDevice::with_executor("adb", None, executor);

    let err = device
        .install_apk(Path::new("/tmp/example app.apk"), true)
        .unwrap_err();

    assert_eq!(err, "The ADB command failed.");
    assert!(!err.contains("/tmp/example app.apk"));
    assert!(!err.contains("ordinary ADB failure"));
    assert_eq!(
        device.command_executor().calls(),
        &[vec![
            "adb".to_string(),
            "install".to_string(),
            "-r".to_string(),
            "/tmp/example app.apk".to_string(),
        ]]
    );

    let mut executor = FakeAdbCommandExecutor::default();
    executor.push_missing_binary();
    let mut device = RealAdbDevice::with_executor("adb", None, executor);
    let err = device.force_stop_app("com.example.app").unwrap_err();

    assert_eq!(
        err,
        "The configured ADB executable could not be started. Ensure adb is available on PATH or pass an explicit executable when constructing RealAdbDevice."
    );
    assert_eq!(
        device.command_executor().calls(),
        &[vec![
            "adb".to_string(),
            "shell".to_string(),
            "am".to_string(),
            "force-stop".to_string(),
            "com.example.app".to_string(),
        ]]
    );
}

#[test]
fn adb_install_failures_keep_a_non_generic_executor_classification() {
    for (diagnostic, expected_kind) in [
        (
            "android_signing_failed: Android rejected APK signing identity.",
            StepFailureKind::InstallSigningRejected,
        ),
        (
            "android_version_failed: Android rejected a version downgrade.",
            StepFailureKind::InstallVersionRejected,
        ),
        (
            "android_install_failed: Android rejected APK installation.",
            StepFailureKind::InstallRejected,
        ),
    ] {
        let failure = crate::executor::StepFailure::from(map_adb_error(
            AdbCommandError::Resolution(diagnostic.to_string()),
        ));

        assert_eq!(
            failure.failure_kind,
            Some(expected_kind),
            "{diagnostic} must retain its install-specific executor classification",
        );
        assert_eq!(
            failure.message,
            "The device operation could not be started or completed safely."
        );
        assert!(!failure.message.contains("android_"));
    }

    let fallback = crate::executor::StepFailure::from(map_adb_error(AdbCommandError::Resolution(
        "unrecognized sanitized resolution".to_string(),
    )));
    assert_eq!(
        fallback.failure_kind,
        Some(StepFailureKind::OperationFailed)
    );
}

#[test]
fn real_adb_runner_preserves_install_failure_kind_in_armsx1_evidence() {
    let workspace = tempfile::tempdir().expect("temp root should be created");
    let apk = crate::apk_manifest::tests::write_valid_test_apk_with_package(
        &workspace,
        "com.example.expected",
    );

    for (stderr, expected_kind, expected_category) in [
        (
            "Failure [INSTALL_FAILED_UPDATE_INCOMPATIBLE: package=com.private.app cert=private-fingerprint]",
            StepFailureKind::InstallSigningRejected,
            crate::recipe_qualification_armsx1_emulator_tests::OutcomeCategory::InstallSigning,
        ),
        (
            "Failure [INSTALL_FAILED_VERSION_DOWNGRADE: package=com.private.app]",
            StepFailureKind::InstallVersionRejected,
            crate::recipe_qualification_armsx1_emulator_tests::OutcomeCategory::Version,
        ),
        (
            "Failure [INSTALL_FAILED_INVALID_APK: package=com.private.app]",
            StepFailureKind::InstallRejected,
            crate::recipe_qualification_armsx1_emulator_tests::OutcomeCategory::Install,
        ),
    ] {
        let mut execution_plan = app_context_install_plan(
            String::new(),
            "com.example.expected",
            Some(crate::planner::ExecutionArtifactAppProvenance {
                app_id: "example-app".to_string(),
                artifact_id: "apk".to_string(),
                kind: "apk".to_string(),
            }),
        );
        execution_plan.artifacts[0].source = crate::planner::ExecutionArtifactSource::LocalInput {
            input_id: "example.recipe/user_apk".to_string(),
        };
        execution_plan.inputs = vec![ExecutionInputValue {
            id: "example.recipe/user_apk".to_string(),
            value: RuntimeValue {
                type_name: "file_path".to_string(),
                value: json!(apk),
                location: Some("host".to_string()),
            },
        }];
        execution_plan.steps[1].verify.clear();

        let mut adb = FakeAdbCommandExecutor::default();
        adb.push_completed(1, "", stderr);
        let device = RealAdbDevice::with_executor("adb", Some("emulator-5554"), adb);
        let mut runner = ExecutorRunner::new(ExecutorAdapters::with_device_and_sandbox_roots(
            device,
            workspace.path().join("runtime"),
            workspace.path().join("cache"),
            workspace.path().join("device"),
            vec![workspace.path().to_path_buf()],
            false,
        ));

        let result = runner.run(&execution_plan);
        let install_record = result
            .steps
            .iter()
            .find(|record| record.step_id == "example.recipe/install")
            .expect("executor should construct an install failure record");
        assert_eq!(install_record.failure_kind, Some(expected_kind));
        assert_eq!(
            install_record.message.as_deref(),
            Some("The device operation could not be started or completed safely.")
        );
        assert!(!install_record
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("private-fingerprint"));

        let failure = crate::recipe_qualification_armsx1_emulator_tests::classify_execution_failure(
            &result,
        );
        assert_eq!(failure.primary, Some(expected_category));
    }
}

#[test]
fn package_installed_maps_compatibility_stdout_and_exit_code() {
    let mut executor = FakeAdbCommandExecutor::default();
    executor.push_completed(0, "package:/data/app/com.example/base.apk\n", "");
    executor.push_completed(1, "", "package not found");
    let mut device = RealAdbDevice::with_executor("adb", Some("emulator-5554"), executor);

    assert!(device.package_installed("com.example.present").unwrap());
    assert!(!device.package_installed("com.example.missing").unwrap());
    assert_eq!(
        device.command_executor().calls(),
        &[
            vec![
                "adb".to_string(),
                "-s".to_string(),
                "emulator-5554".to_string(),
                "shell".to_string(),
                "pm".to_string(),
                "path".to_string(),
                "com.example.present".to_string(),
            ],
            vec![
                "adb".to_string(),
                "-s".to_string(),
                "emulator-5554".to_string(),
                "shell".to_string(),
                "pm".to_string(),
                "path".to_string(),
                "com.example.missing".to_string(),
            ],
        ]
    );
}

#[test]
fn launch_app_command_shapes_match_compatibility_explicit_resolved_and_fallback_paths() {
    let mut explicit_executor = FakeAdbCommandExecutor::default();
    explicit_executor.push_completed(0, "", "");
    let mut explicit_device = RealAdbDevice::with_executor("adb", None, explicit_executor);

    explicit_device
        .launch_app("com.example.app", Some(".MainActivity"))
        .unwrap();
    assert_eq!(
        explicit_device.command_executor().calls(),
        &[vec![
            "adb".to_string(),
            "shell".to_string(),
            "am".to_string(),
            "start".to_string(),
            "-n".to_string(),
            "com.example.app/.MainActivity".to_string(),
        ]]
    );

    let mut resolved_executor = FakeAdbCommandExecutor::default();
    resolved_executor.push_completed(0, "priority=0\ncom.example.app/.ResolvedActivity\n", "");
    resolved_executor.push_completed(0, "", "");
    let mut resolved_device =
        RealAdbDevice::with_executor("adb", Some("emulator-5554"), resolved_executor);

    resolved_device.launch_app("com.example.app", None).unwrap();
    assert_eq!(
        resolved_device.command_executor().calls(),
        &[
            vec![
                "adb".to_string(),
                "-s".to_string(),
                "emulator-5554".to_string(),
                "shell".to_string(),
                "cmd".to_string(),
                "package".to_string(),
                "resolve-activity".to_string(),
                "--brief".to_string(),
                "com.example.app".to_string(),
            ],
            vec![
                "adb".to_string(),
                "-s".to_string(),
                "emulator-5554".to_string(),
                "shell".to_string(),
                "am".to_string(),
                "start".to_string(),
                "-n".to_string(),
                "com.example.app/.ResolvedActivity".to_string(),
            ],
        ]
    );

    let mut fallback_executor = FakeAdbCommandExecutor::default();
    fallback_executor.push_completed(1, "", "cmd failed");
    fallback_executor.push_completed(0, "no component here\n", "");
    fallback_executor.push_completed(0, "", "");
    let mut fallback_device = RealAdbDevice::with_executor("adb", None, fallback_executor);

    fallback_device.launch_app("com.example.app", None).unwrap();
    assert_eq!(
        fallback_device.command_executor().calls(),
        &[
            vec![
                "adb".to_string(),
                "shell".to_string(),
                "cmd".to_string(),
                "package".to_string(),
                "resolve-activity".to_string(),
                "--brief".to_string(),
                "com.example.app".to_string(),
            ],
            vec![
                "adb".to_string(),
                "shell".to_string(),
                "pm".to_string(),
                "resolve-activity".to_string(),
                "--brief".to_string(),
                "com.example.app".to_string(),
            ],
            vec![
                "adb".to_string(),
                "shell".to_string(),
                "monkey".to_string(),
                "-p".to_string(),
                "com.example.app".to_string(),
                "-c".to_string(),
                "android.intent.category.LAUNCHER".to_string(),
                "1".to_string(),
            ],
        ]
    );
}

#[test]
fn install_apk_and_permission_plan_forward_exact_real_adb_commands() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let apk =
        crate::apk_manifest::tests::write_valid_test_apk_with_package(&tmp, "com.example.app");
    let provenance = crate::planner::ExecutionArtifactAppProvenance {
        app_id: "example-app".to_string(),
        artifact_id: "apk".to_string(),
        kind: "apk".to_string(),
    };
    let mut execution_plan =
        local_input_app_install_plan(&apk, "com.example.app", Some(provenance));
    execution_plan.steps[1].verify.clear();
    execution_plan.steps[1]
        .params
        .insert("replace_existing".to_string(), literal(json!(true)));

    let mut permission_execution = app_permission_plan(
        PermissionSetKind::Baseline,
        PermissionFailurePolicy::Fail,
        vec![app_permission_action(
            "android.permission.POST_NOTIFICATIONS",
            PermissionActionApplicability::Applicable,
        )],
    );
    let mut grant_step = permission_execution.steps.remove(0);
    grant_step.app_id = Some("example-app".to_string());
    grant_step.dependencies = vec!["example.recipe/install".to_string()];
    let permission_plan = grant_step
        .permission_plan
        .as_mut()
        .expect("grant step should carry a permission plan");
    let Some(PermissionPlanAction::RuntimePermission { package_name, .. }) =
        permission_plan.actions.first_mut()
    else {
        panic!("permission plan should include a runtime permission action");
    };
    *package_name = "com.example.app".to_string();
    execution_plan.steps.push(grant_step);

    let mut executor = FakeAdbCommandExecutor::default();
    executor.push_completed(0, "", "");
    executor.push_completed(0, "", "");
    let device = RealAdbDevice::with_executor("adb", Some("emulator-5554"), executor);

    let mut runner = ExecutorRunner::new(ExecutorAdapters::with_device_and_sandbox_roots(
        device,
        tmp.path().join("runtime"),
        tmp.path().join("cache"),
        tmp.path().join("device"),
        vec![tmp.path().to_path_buf()],
        false,
    ));
    let actual = serde_json::to_value(runner.run(&execution_plan))
        .expect("execution result should serialize");

    assert_eq!(actual["success"], true, "{actual:#}");
    assert_eq!(actual["steps"][0]["status"], "executed");
    assert_eq!(actual["steps"][1]["status"], "executed");
    assert_eq!(actual["steps"][2]["status"], "executed");
    let calls = runner.adapters().device().command_executor().calls();
    let installed_path = calls[0]
        .last()
        .expect("APK install command should include its materialized path")
        .clone();
    assert_eq!(
        Path::new(&installed_path)
            .extension()
            .and_then(|extension| extension.to_str()),
        Some("apk")
    );
    assert_eq!(
        calls,
        &[
            vec![
                "adb".to_string(),
                "-s".to_string(),
                "emulator-5554".to_string(),
                "install".to_string(),
                "-r".to_string(),
                installed_path,
            ],
            vec![
                "adb".to_string(),
                "-s".to_string(),
                "emulator-5554".to_string(),
                "shell".to_string(),
                "pm grant com.example.app android.permission.POST_NOTIFICATIONS".to_string(),
            ],
        ]
    );
}

#[test]
fn rust_real_adb_file_operations_forward_exact_executable_and_serial() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let source = tmp.path().join("payload.bin");
    fs::write(&source, "payload").expect("source should be writable");
    let mut executor = FakeAdbCommandExecutor::default();
    // Each durable file push consumes one push result followed immediately by
    // its explicit dd/flush result.
    for _ in 0..2 {
        executor.push_completed(0, "", "");
        executor.push_completed(0, "", "");
    }
    for _ in 0..3 {
        executor.push_completed(0, "", "");
    }
    executor.push_completed(0, "uid=0(root) gid=0(root) context=u:r:su:s0\n", "");
    let mut device = RealAdbDevice::with_executor("/opt/android/adb", Some("device-123"), executor);
    device.configure_root_authority(true);

    device.push(&source, "/sdcard/payload.bin", false).unwrap();
    device.push(&source, "/sdcard/payload.bin", true).unwrap();
    device.mkdir_p("/sdcard/EmuChef").unwrap();
    device.remove_file("/sdcard/payload.bin").unwrap();
    device.remove_tree("/sdcard/EmuChef").unwrap();
    device
        .copy_on_device(
            "/data/local/tmp/emuchef/payload.bin",
            "/data/data/com.example/payload.bin",
            false,
            true,
        )
        .unwrap();

    let calls = device.command_executor().calls();
    assert_eq!(calls.len(), 9);
    assert!(calls.iter().all(|call| {
        call.starts_with(&[
            "/opt/android/adb".to_string(),
            "-s".to_string(),
            "device-123".to_string(),
        ])
    }));
    assert_eq!(calls[0][3..5], ["push", source.to_string_lossy().as_ref()]);
    assert_eq!(
        calls[1],
        vec![
            "/opt/android/adb".to_string(),
            "-s".to_string(),
            "device-123".to_string(),
            "shell".to_string(),
            "dd if=/dev/null of=/sdcard/payload.bin count=0 conv=notrunc,fsync".to_string(),
        ]
    );
    assert_eq!(
        calls[2][3..6],
        ["push", "--sync", source.to_string_lossy().as_ref()]
    );
    assert_eq!(
        calls[3],
        vec![
            "/opt/android/adb".to_string(),
            "-s".to_string(),
            "device-123".to_string(),
            "shell".to_string(),
            "dd if=/dev/null of=/sdcard/payload.bin count=0 conv=notrunc,fsync".to_string(),
        ]
    );
    assert_eq!(
        calls[7],
        vec![
            "/opt/android/adb".to_string(),
            "-s".to_string(),
            "device-123".to_string(),
            "shell".to_string(),
            "su".to_string(),
            "-c".to_string(),
            "id".to_string(),
        ]
    );
    assert!(calls[8]
        .last()
        .expect("privileged copy should have a shell payload")
        .starts_with("su -c "));
}

#[test]
fn device_archive_extraction_happens_on_host_then_pushes_without_unzip_command() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let runtime_root = tmp.path().join("runtime");
    let cache_root = tmp.path().join("cache");
    let fake_device_root = tmp.path().join("fake-device");
    let archive = tmp.path().join("archive.zip");
    write_zip(&archive, &[("nested/file.txt", "hello")]);
    let mut step = extract_archive_step("example.recipe/extract-device", &archive);
    step.params
        .insert("extract_on".to_string(), literal(json!("device")));
    step.params.insert(
        "dest".to_string(),
        literal(json!("/sdcard/EmuChef/extracted")),
    );
    step.params
        .insert("cleanup".to_string(), literal(json!(false)));

    let (actual, runner) = run_value(
        &plan(vec![step]),
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![tmp.path().to_path_buf()],
        ),
    );

    assert_eq!(actual["success"], true);
    assert_eq!(
        actual["steps"][0]["outputs"]["extracted_path"]["location"],
        "device"
    );
    let commands = runner.adapters().device().commands();
    assert!(commands.iter().any(|command| command[0] == "mkdir_p"));
    assert!(commands.iter().any(|command| command[0] == "push"));
    assert!(!commands.iter().flatten().any(|token| token == "unzip"));
    assert!(!runtime_root
        .join("extract/example.recipe_extract-device")
        .exists());
}

#[test]
fn archive_extraction_removes_partial_staging_after_member_read_failure() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let runtime_root = tmp.path().join("runtime");
    let cache_root = tmp.path().join("cache");
    let fake_device_root = tmp.path().join("fake-device");
    let archive = tmp.path().join("archive.zip");
    let corrupt_contents = "SECOND_MEMBER_CONTENT_TO_CORRUPT";
    let file = fs::File::create(&archive).expect("zip fixture should be writable");
    let mut zip = zip::ZipWriter::new(file);
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, contents) in [
        ("first.txt", "first member"),
        ("second.txt", corrupt_contents),
    ] {
        zip.start_file(name, options)
            .expect("zip member should start");
        zip.write_all(contents.as_bytes())
            .expect("zip member should be writable");
    }
    zip.finish().expect("zip fixture should finish");
    let mut archive_bytes = fs::read(&archive).expect("archive should be readable");
    let corrupt_offset = archive_bytes
        .windows(corrupt_contents.len())
        .position(|window| window == corrupt_contents.as_bytes())
        .expect("stored member bytes should be present");
    archive_bytes[corrupt_offset] ^= 0xff;
    fs::write(&archive, archive_bytes).expect("corrupt archive should be writable");

    let (actual, _) = run_value(
        &plan(vec![extract_archive_step(
            "example.recipe/extract-partial",
            &archive,
        )]),
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![tmp.path().to_path_buf()],
        ),
    );

    assert_eq!(actual["steps"][0]["status"], "failed");
    assert!(!runtime_root
        .join("extract/example.recipe_extract-partial")
        .exists());
}

#[test]
fn device_archive_extraction_cleans_host_staging_after_push_failure() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let runtime_root = tmp.path().join("runtime");
    let cache_root = tmp.path().join("cache");
    let fake_device_root = tmp.path().join("fake-device");
    let archive = tmp.path().join("archive.zip");
    write_zip(&archive, &[("nested/file.txt", "hello")]);
    let mut step = extract_archive_step("example.recipe/extract-device", &archive);
    step.params
        .insert("extract_on".to_string(), literal(json!("device")));
    step.params.insert(
        "dest".to_string(),
        literal(json!("/sdcard/EmuChef/extracted")),
    );
    let mut executor = FakeAdbCommandExecutor::default();
    executor.push_completed(0, "", "");
    executor.push_completed(1, "", "controlled push failure");
    let device = RealAdbDevice::with_executor("adb", Some("device-123"), executor);
    let adapters = ExecutorAdapters::with_device_and_sandbox_roots(
        device,
        runtime_root.clone(),
        cache_root,
        fake_device_root,
        vec![tmp.path().to_path_buf()],
        false,
    );
    let mut runner = ExecutorRunner::new(adapters);
    let actual = serde_json::to_value(runner.run(&plan(vec![step])))
        .expect("execution result should serialize");

    assert_eq!(actual["steps"][0]["status"], "failed");
    assert!(!runtime_root
        .join("extract/example.recipe_extract-device")
        .exists());
}

#[test]
fn device_archive_extraction_cleans_host_staging_before_verification_failure() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let runtime_root = tmp.path().join("runtime");
    let cache_root = tmp.path().join("cache");
    let fake_device_root = tmp.path().join("fake-device");
    let archive = tmp.path().join("archive.zip");
    write_zip(&archive, &[("nested/file.txt", "hello")]);
    let mut step = extract_archive_step("example.recipe/extract-device", &archive);
    step.params
        .insert("extract_on".to_string(), literal(json!("device")));
    step.params.insert(
        "dest".to_string(),
        literal(json!("/sdcard/EmuChef/extracted")),
    );
    step.verify = vec![condition(
        "path_exists",
        json!({ "path": "/sdcard/EmuChef/missing" }),
    )];

    let (actual, _) = run_value(
        &plan(vec![step]),
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![tmp.path().to_path_buf()],
        ),
    );

    assert_eq!(actual["steps"][0]["status"], "failed");
    assert!(!runtime_root
        .join("extract/example.recipe_extract-device")
        .exists());
}

#[test]
fn artifact_filename_algorithm_matches_compatibility_reference() {
    assert_eq!(
        artifact_local_filename("example.recipe/archive", "file:///tmp/archive.zip", "none"),
        "b8fa707d78f0719a711d8ecb5c37a8cc5f2f4e56f69f9f8acd40c7eccd063c79-archive.zip"
    );
    assert_eq!(
        artifact_local_filename(
            "example.recipe/archive",
            "file:///tmp/archive.zip",
            "default"
        ),
        "b92b76f1245b8ee58e3187c04b57d954864c55557c4bf885ebad66c9c5aba8a0-archive.zip"
    );
    assert_eq!(
        artifact_local_filename("example.recipe/archive", "file:///tmp/", "none"),
        "e3d2cb6c819416e48eaaed5ddf2bdee5e099beb502106d7b6ecdfadb4712594a-tmp"
    );
    assert_eq!(
        artifact_local_filename(
            "example.recipe/archive",
            "https://example.com/downloads/archive.zip?token=1",
            "none"
        ),
        "6a3cbf4fa3962ac24d057186af9cad0a34b95466596e5393a1f4d53a8b72dfaf-archive.zip"
    );
}

#[test]
fn resolve_extract_and_sync_path_list_fails_closed_without_copying() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    fs::create_dir_all(&fixture_root).expect("fixture root should be created");
    let zip_a = fixture_root.join("a.zip");
    let zip_b = fixture_root.join("b.zip");
    write_zip(&zip_a, &[("core_a.so", "alpha")]);
    write_zip(&zip_b, &[("core_b.so", "beta")]);
    let original_zip_a = fs::read(&zip_a).expect("fixture should be readable");
    let original_zip_b = fs::read(&zip_b).expect("fixture should be readable");

    let mut resolve_params = OrderedMap::new();
    resolve_params.insert(
        "artifacts".to_string(),
        literal(json!(["example.recipe/a_zip", "example.recipe/b_zip"])),
    );
    let mut extract_params = OrderedMap::new();
    extract_params.insert(
        "artifacts".to_string(),
        literal(json!(["example.recipe/a_zip", "example.recipe/b_zip"])),
    );
    extract_params.insert("extract_on".to_string(), literal(json!("host")));
    let mut copy_params = OrderedMap::new();
    copy_params.insert(
        "source".to_string(),
        ExecutionParamValue::Ref {
            ref_value: "steps.example.recipe/extract.outputs.extracted_paths".to_string(),
        },
    );
    copy_params.insert(
        "dest".to_string(),
        literal(json!("/sdcard/RetroArch/cores")),
    );
    copy_params.insert("copy_policy".to_string(), literal(json!("sync")));

    let mut extract = ExecutionStep {
        id: "example.recipe/extract".to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: None,
        type_name: "extract_artifacts".to_string(),
        name: "Extract".to_string(),
        note: "Extract".to_string(),
        dependencies: vec!["example.recipe/resolve".to_string()],
        constraints: constraints(),
        permission_plan: None,
        params: extract_params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    };
    let mut copy = ExecutionStep {
        id: "example.recipe/copy".to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: None,
        type_name: "copy_files".to_string(),
        name: "Copy".to_string(),
        note: "Copy".to_string(),
        dependencies: vec!["example.recipe/extract".to_string()],
        constraints: constraints(),
        permission_plan: None,
        params: copy_params,
        skip_if: Vec::new(),
        verify: vec![
            condition(
                "file_exists",
                json!({ "path": "/sdcard/RetroArch/cores/core_a.so" }),
            ),
            condition(
                "file_exists",
                json!({ "path": "/sdcard/RetroArch/cores/core_b.so" }),
            ),
        ],
    };
    extract.dependencies = vec!["example.recipe/resolve".to_string()];
    copy.dependencies = vec!["example.recipe/extract".to_string()];
    let execution_plan = plan_with_artifacts(
        vec![
            ExecutionArtifact {
                id: "example.recipe/a_zip".to_string(),
                type_name: "remote_file".to_string(),
                source: crate::planner::ExecutionArtifactSource::RemoteFile {
                    url: format!("file://{}", zip_a.canonicalize().unwrap().to_string_lossy()),
                },
                cache: "none".to_string(),
                app_provenance: None,
            },
            ExecutionArtifact {
                id: "example.recipe/b_zip".to_string(),
                type_name: "remote_file".to_string(),
                source: crate::planner::ExecutionArtifactSource::RemoteFile {
                    url: format!("file://{}", zip_b.canonicalize().unwrap().to_string_lossy()),
                },
                cache: "none".to_string(),
                app_provenance: None,
            },
        ],
        vec![
            ExecutionStep {
                id: "example.recipe/resolve".to_string(),
                recipe_ref: "example.recipe".to_string(),
                app_id: None,
                type_name: "resolve_artifacts".to_string(),
                name: "Resolve".to_string(),
                note: "Resolve".to_string(),
                dependencies: Vec::new(),
                constraints: constraints(),
                permission_plan: None,
                params: resolve_params,
                skip_if: Vec::new(),
                verify: Vec::new(),
            },
            extract,
            copy,
        ],
    );
    let original_plan = execution_plan.clone();

    let (actual, _) = run_value(
        &execution_plan,
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root.clone()],
        ),
    );

    let actual = normalize_tmp_paths(actual, tmp.path());
    assert_eq!(actual["success"], false, "{actual:#}");
    assert_eq!(actual["steps"][0]["status"], "executed", "{actual:#}");
    assert_eq!(actual["steps"][1]["status"], "executed", "{actual:#}");
    assert_eq!(actual["steps"][2]["status"], "failed", "{actual:#}");
    assert_eq!(
        actual["steps"][2]["message"],
        "copy_files unsupported: sync path_list has no single reviewed source boundary",
        "ambiguous legacy sync path-list copy must fail before mutation"
    );
    assert_eq!(execution_plan, original_plan);
    assert_eq!(fs::read(&zip_a).unwrap(), original_zip_a);
    assert_eq!(fs::read(&zip_b).unwrap(), original_zip_b);
    assert!(!fake_device_root
        .join("sdcard/RetroArch/cores/core_a.so")
        .exists());
    assert!(!fake_device_root
        .join("sdcard/RetroArch/cores/core_b.so")
        .exists());
    assert!(runtime_root.join("downloads").exists());
    assert!(!tmp.path().join("sdcard").exists());
}

#[test]
fn extract_archive_success_matches_compatibility_golden() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    fs::create_dir_all(&fixture_root).expect("fixture root should be created");
    let archive = fixture_root.join("archive.zip");
    write_zip(&archive, &[("single.txt", "hello")]);

    let execution_plan = plan(vec![extract_archive_step(
        "example.recipe/extract_archive",
        &archive,
    )]);

    let (actual, _) = run_value(
        &execution_plan,
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root],
        ),
    );

    assert_eq!(
        normalize_tmp_paths(actual, tmp.path()),
        read_golden("phase6p_executor_extract_archive_success.json")
    );
    assert_eq!(
        fs::read_to_string(runtime_root.join("extract/example.recipe_extract_archive/single.txt"))
            .unwrap(),
        "hello"
    );
}

#[test]
fn unsupported_artifact_scheme_fails_without_network_download_attempt() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    let mut resolve_params = OrderedMap::new();
    resolve_params.insert(
        "artifacts".to_string(),
        literal(json!(["example.recipe/archive"])),
    );
    let mut dependent = wait_step("example.recipe/downstream", "Downstream", 1);
    dependent.dependencies = vec!["example.recipe/resolve".to_string()];
    let execution_plan = plan_with_artifacts(
        vec![ExecutionArtifact {
            id: "example.recipe/archive".to_string(),
            type_name: "remote_file".to_string(),
            source: crate::planner::ExecutionArtifactSource::RemoteFile {
                url: "ftp://example.invalid/archive.zip".to_string(),
            },
            cache: "none".to_string(),
            app_provenance: None,
        }],
        vec![
            ExecutionStep {
                id: "example.recipe/resolve".to_string(),
                recipe_ref: "example.recipe".to_string(),
                app_id: None,
                type_name: "resolve_artifacts".to_string(),
                name: "Resolve".to_string(),
                note: "Resolve".to_string(),
                dependencies: Vec::new(),
                constraints: constraints(),
                permission_plan: None,
                params: resolve_params,
                skip_if: Vec::new(),
                verify: Vec::new(),
            },
            dependent,
        ],
    );

    let (actual, _) = run_value(
        &execution_plan,
        sandbox_adapters(&runtime_root, &cache_root, &fake_device_root, Vec::new()),
    );

    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"][0]["status"], "failed");
    assert!(actual["steps"][0]["message"]
        .as_str()
        .unwrap()
        .contains("artifact_scheme_unsupported"));
    assert_eq!(actual["steps"][1]["status"], "blocked");
    assert!(!runtime_root.join("downloads").exists());
}

#[test]
fn http_status_failure_blocks_dependents_allows_unrelated_steps_and_cleans_partial() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0u8; 2048];
        let _ = std::io::Read::read(&mut stream, &mut request).unwrap();
        stream
            .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 11\r\nConnection: close\r\n\r\nsecret body")
            .unwrap();
    });
    let tmp = tempfile::tempdir().unwrap();
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    let url = format!("http://{address}/archive.zip?token=secret");
    let mut resolve_params = OrderedMap::new();
    resolve_params.insert(
        "artifacts".to_string(),
        literal(json!(["example.recipe/archive"])),
    );
    let mut dependent = wait_step("example.recipe/downstream", "Downstream", 1);
    dependent.dependencies = vec!["example.recipe/resolve".to_string()];
    let execution_plan = plan_with_artifacts(
        vec![ExecutionArtifact {
            id: "example.recipe/archive".to_string(),
            type_name: "remote_file".to_string(),
            source: crate::planner::ExecutionArtifactSource::RemoteFile { url },
            cache: "default".to_string(),
            app_provenance: None,
        }],
        vec![
            ExecutionStep {
                id: "example.recipe/resolve".to_string(),
                recipe_ref: "example.recipe".to_string(),
                app_id: None,
                type_name: "resolve_artifacts".to_string(),
                name: "Resolve".to_string(),
                note: "Resolve".to_string(),
                dependencies: Vec::new(),
                constraints: constraints(),
                permission_plan: None,
                params: resolve_params,
                skip_if: Vec::new(),
                verify: Vec::new(),
            },
            dependent,
            wait_step("example.recipe/unrelated", "Unrelated", 1),
        ],
    );
    let (actual, _) = run_value(
        &execution_plan,
        sandbox_adapters(&runtime_root, &cache_root, &fake_device_root, Vec::new()),
    );
    server.join().unwrap();

    assert_eq!(actual["steps"][0]["status"], "failed");
    let message = actual["steps"][0]["message"].as_str().unwrap();
    assert!(message.starts_with("artifact_http_status"));
    assert!(message.contains("HTTP 500"));
    assert!(!message.contains("secret"));
    assert_eq!(actual["steps"][1]["status"], "blocked");
    assert_eq!(actual["steps"][2]["status"], "executed");
    if cache_root.exists() {
        assert!(fs::read_dir(cache_root).unwrap().next().is_none());
    }
}

#[test]
fn extract_archive_invalid_failure_blocks_dependent_like_compatibility() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    fs::create_dir_all(&fixture_root).expect("fixture root should be created");
    let archive = fixture_root.join("invalid.zip");
    fs::write(&archive, "not a zip").expect("invalid archive fixture should be writable");
    let mut dependent = wait_step("example.recipe/downstream", "Downstream", 1);
    dependent.dependencies = vec!["example.recipe/extract_archive".to_string()];

    let execution_plan = plan(vec![
        extract_archive_step("example.recipe/extract_archive", &archive),
        dependent,
        wait_step("example.recipe/unrelated", "Unrelated", 1),
    ]);

    let (actual, _) = run_value(
        &execution_plan,
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root],
        ),
    );

    assert_eq!(
        normalize_tmp_paths(actual, tmp.path()),
        read_golden("phase6p_executor_extract_archive_invalid_failure.json")
    );
}

#[test]
fn extract_archive_rejects_traversal_entries_without_writing_outside_temp_root() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    fs::create_dir_all(&fixture_root).expect("fixture root should be created");
    let archive = fixture_root.join("malicious.zip");
    write_zip(&archive, &[("../escape.txt", "owned")]);

    let execution_plan = plan(vec![extract_archive_step(
        "example.recipe/extract_archive",
        &archive,
    )]);

    let (actual, _) = run_value(
        &execution_plan,
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root],
        ),
    );

    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"][0]["status"], "failed");
    assert!(actual["steps"][0]["message"]
        .as_str()
        .unwrap()
        .contains("unsafe archive entry"));
    assert!(!tmp.path().join("escape.txt").exists());
}

#[test]
fn extract_archive_rejects_absolute_entries_before_writing() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    fs::create_dir_all(&fixture_root).expect("fixture root should be created");
    let archive = fixture_root.join("absolute.zip");
    write_zip(&archive, &[("/absolute.txt", "owned")]);

    let execution_plan = plan(vec![extract_archive_step(
        "example.recipe/extract_archive",
        &archive,
    )]);

    let (actual, _) = run_value(
        &execution_plan,
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root],
        ),
    );

    assert_eq!(actual["success"], false);
    assert!(actual["steps"][0]["message"]
        .as_str()
        .unwrap()
        .contains("unsafe archive entry"));
    assert!(!runtime_root
        .join("extract/example.recipe_extract_archive/absolute.txt")
        .exists());
}

#[test]
fn extract_archive_rejects_windows_rooted_and_backslash_traversal_entries() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    fs::create_dir_all(&fixture_root).expect("fixture root should be created");

    for (archive_name, entry) in [
        ("drive.zip", r"C:\escape.txt"),
        ("backslash-traversal.zip", r"..\escape.txt"),
    ] {
        let archive = fixture_root.join(archive_name);
        write_zip(&archive, &[(entry, "owned")]);
        let (actual, _) = run_value(
            &plan(vec![extract_archive_step(
                "example.recipe/extract_archive",
                &archive,
            )]),
            sandbox_adapters(
                &runtime_root,
                &cache_root,
                &fake_device_root,
                vec![fixture_root.clone()],
            ),
        );

        assert_eq!(actual["steps"][0]["status"], "failed");
        assert!(actual["steps"][0]["message"]
            .as_str()
            .unwrap()
            .contains("unsafe archive entry"));
    }
    assert!(!tmp.path().join("escape.txt").exists());
}

#[test]
fn extract_archive_prescans_entries_before_writing_any_member() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    fs::create_dir_all(&fixture_root).expect("fixture root should be created");
    let archive = fixture_root.join("partially_malicious.zip");
    write_zip(
        &archive,
        &[("safe.txt", "safe"), ("../escape.txt", "owned")],
    );

    let execution_plan = plan(vec![extract_archive_step(
        "example.recipe/extract_archive",
        &archive,
    )]);

    let (actual, _) = run_value(
        &execution_plan,
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root],
        ),
    );

    assert_eq!(actual["success"], false);
    assert!(!runtime_root
        .join("extract/example.recipe_extract_archive/safe.txt")
        .exists());
    assert!(!tmp.path().join("escape.txt").exists());
}

#[test]
fn extract_archive_rejects_duplicate_normalized_entries_before_writing() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    fs::create_dir_all(&fixture_root).expect("fixture root should be created");
    let archive = fixture_root.join("duplicate.zip");
    write_zip(
        &archive,
        &[
            ("nested/./file.txt", "first"),
            ("nested/file.txt", "second"),
        ],
    );

    let (actual, _) = run_value(
        &plan(vec![extract_archive_step(
            "example.recipe/extract_archive",
            &archive,
        )]),
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root],
        ),
    );

    assert_eq!(actual["steps"][0]["status"], "failed");
    assert!(actual["steps"][0]["message"]
        .as_str()
        .unwrap()
        .contains("duplicate archive entry"));
    assert!(!runtime_root
        .join("extract/example.recipe_extract_archive")
        .exists());
}

#[test]
fn extract_archive_rejects_file_directory_conflicts_without_partial_output() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    fs::create_dir_all(&fixture_root).expect("fixture root should be created");
    let archive = fixture_root.join("conflict.zip");
    write_zip(&archive, &[("node", "file"), ("node/child.txt", "child")]);

    let (actual, _) = run_value(
        &plan(vec![extract_archive_step(
            "example.recipe/extract_archive",
            &archive,
        )]),
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root],
        ),
    );

    assert_eq!(actual["steps"][0]["status"], "failed");
    assert!(actual["steps"][0]["message"]
        .as_str()
        .unwrap()
        .contains("archive path conflict"));
    assert!(!runtime_root
        .join("extract/example.recipe_extract_archive")
        .exists());
}

#[cfg(unix)]
#[test]
fn extract_archive_rejects_unix_symlink_entries_before_writing() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    fs::create_dir_all(&fixture_root).expect("fixture root should be created");
    let archive = fixture_root.join("symlink.zip");
    write_zip_symlink(&archive, "link", "../outside");

    let (actual, _) = run_value(
        &plan(vec![extract_archive_step(
            "example.recipe/extract_archive",
            &archive,
        )]),
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root],
        ),
    );

    assert_eq!(actual["steps"][0]["status"], "failed");
    assert!(actual["steps"][0]["message"]
        .as_str()
        .unwrap()
        .contains("symlink archive entry"));
    assert!(!runtime_root
        .join("extract/example.recipe_extract_archive")
        .exists());
}

#[cfg(unix)]
#[test]
fn extract_archive_rejects_symlinked_extract_parent_before_writing() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    fs::create_dir_all(&fixture_root).expect("fixture root should be created");
    let archive = fixture_root.join("archive.zip");
    write_zip(&archive, &[("safe.txt", "safe")]);
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(&runtime_root).unwrap();
    std::os::unix::fs::symlink(&outside, runtime_root.join("extract")).unwrap();

    let execution_plan = plan(vec![extract_archive_step(
        "example.recipe/extract_archive",
        &archive,
    )]);

    let (actual, _) = run_value(
        &execution_plan,
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root],
        ),
    );

    assert_eq!(actual["success"], false);
    assert!(actual["steps"][0]["message"]
        .as_str()
        .unwrap()
        .contains("symlink"));
    assert!(!outside
        .join("example.recipe_extract_archive/safe.txt")
        .exists());
}

#[cfg(unix)]
#[test]
fn extract_archive_rejects_symlinked_runtime_root_before_writing() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    fs::create_dir_all(&fixture_root).expect("fixture root should be created");
    let archive = fixture_root.join("archive.zip");
    write_zip(&archive, &[("safe.txt", "safe")]);
    let outside = tmp.path().join("outside_runtime");
    fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, &runtime_root).unwrap();

    let execution_plan = plan(vec![extract_archive_step(
        "example.recipe/extract_archive",
        &archive,
    )]);

    let (actual, _) = run_value(
        &execution_plan,
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root],
        ),
    );

    assert_eq!(actual["success"], false);
    assert!(actual["steps"][0]["message"]
        .as_str()
        .unwrap()
        .contains("symlink"));
    assert!(!outside
        .join("extract/example.recipe_extract_archive/safe.txt")
        .exists());
}

#[test]
fn copy_replace_requires_pre_review_snapshot_without_mutating_destinations() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    fs::create_dir_all(&fixture_root).expect("fixture root should be created");
    fs::create_dir_all(fake_device_root.join("sdcard/cores")).unwrap();
    fs::write(fake_device_root.join("sdcard/cores/old.so"), "old").unwrap();
    let outside = tmp.path().join("outside/keep.txt");
    fs::create_dir_all(outside.parent().unwrap()).unwrap();
    fs::write(&outside, "keep").unwrap();
    let source_dir = fixture_root.join("cores");
    fs::create_dir_all(&source_dir).unwrap();
    fs::write(source_dir.join("new.so"), "new").unwrap();

    let mut params = OrderedMap::new();
    params.insert(
        "source".to_string(),
        literal(runtime_value(
            "directory_path",
            json!(source_dir.to_string_lossy().to_string()),
            Some("host"),
        )),
    );
    params.insert("dest".to_string(), literal(json!("/sdcard/cores")));
    params.insert("copy_policy".to_string(), literal(json!("replace")));
    let execution_plan = plan(vec![ExecutionStep {
        id: "example.recipe/copy".to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: None,
        type_name: "copy_files".to_string(),
        name: "Copy".to_string(),
        note: "Copy".to_string(),
        dependencies: Vec::new(),
        constraints: constraints(),
        permission_plan: None,
        params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    }]);

    let (actual, _) = run_value(
        &execution_plan,
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root],
        ),
    );

    assert_eq!(actual["success"], false);
    assert!(
        actual["steps"][0]["message"]
            .as_str()
            .unwrap()
            .contains("pre-review copy snapshot"),
        "{actual:#?}"
    );
    assert_eq!(
        fs::read_to_string(fake_device_root.join("sdcard/cores/old.so")).unwrap(),
        "old"
    );
    assert!(!fake_device_root.join("sdcard/cores/new.so").exists());
    assert_eq!(fs::read_to_string(outside).unwrap(), "keep");
}

#[test]
fn copy_respects_resolved_file_and_directory_target_kinds() {
    let tmp = tempfile::tempdir().unwrap();
    let fixture_root = tmp.path().join("fixtures");
    let runtime_root = tmp.path().join("runtime");
    let cache_root = tmp.path().join("cache");
    let fake_device_root = tmp.path().join("device");
    fs::create_dir_all(&fixture_root).unwrap();
    fs::create_dir_all(fake_device_root.join("storage/emulated/0/existing")).unwrap();
    let source = fixture_root.join("config.cfg");
    fs::write(&source, "configuration").unwrap();

    let copy_plan = |dest: &str, kind: &str| {
        let mut params = OrderedMap::new();
        params.insert(
            "source".to_string(),
            literal(runtime_value(
                "file_path",
                json!(source.to_string_lossy().to_string()),
                Some("host"),
            )),
        );
        params.insert("dest".to_string(), literal(json!(dest)));
        params.insert("dest_kind".to_string(), literal(json!(kind)));
        plan(vec![ExecutionStep {
            id: "example.recipe/copy".to_string(),
            recipe_ref: "example.recipe".to_string(),
            app_id: None,
            type_name: "copy_files".to_string(),
            name: "Copy".to_string(),
            note: "Copy".to_string(),
            dependencies: Vec::new(),
            constraints: constraints(),
            permission_plan: None,
            params,
            skip_if: Vec::new(),
            verify: Vec::new(),
        }])
    };
    let adapters = || {
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root.clone()],
        )
    };
    let (invalid, _) = run_value(
        &copy_plan("/storage/emulated/0/existing", "file"),
        adapters(),
    );
    assert_eq!(invalid["success"], false);
    assert!(invalid["steps"][0]["message"]
        .as_str()
        .unwrap()
        .contains("existing directory"));

    let (valid, _) = run_value(
        &copy_plan("/storage/emulated/0/new-directory", "directory"),
        adapters(),
    );
    assert_eq!(valid["success"], true, "{valid:#}");
    assert_eq!(
        fs::read_to_string(fake_device_root.join("storage/emulated/0/new-directory/config.cfg"))
            .unwrap(),
        "configuration"
    );
}

#[test]
fn legacy_sync_path_list_requires_a_single_reviewed_boundary() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    fs::create_dir_all(&fixture_root).expect("fixture root should be created");
    let first_source = fixture_root.join("first.rom");
    let second_source = fixture_root.join("second.rom");
    fs::write(&first_source, "first").unwrap();
    fs::write(&second_source, "second").unwrap();
    let mut params = OrderedMap::new();
    params.insert(
        "source".to_string(),
        literal(runtime_value(
            "path_list",
            json!([
                first_source.to_string_lossy().to_string(),
                second_source.to_string_lossy().to_string()
            ]),
            Some("host"),
        )),
    );
    params.insert("dest".to_string(), literal(json!("/sdcard/cores")));
    params.insert("dest_kind".to_string(), literal(json!("directory")));
    params.insert("copy_policy".to_string(), literal(json!("sync")));
    let execution_plan = plan(vec![ExecutionStep {
        id: "example.recipe/copy".to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: None,
        type_name: "copy_files".to_string(),
        name: "Copy".to_string(),
        note: "Copy".to_string(),
        dependencies: Vec::new(),
        constraints: constraints(),
        permission_plan: None,
        params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    }]);

    let error = crate::executor::validate_supported_copy_plan(&execution_plan)
        .expect_err("path-list sync must not acquire an implicit destination boundary");

    assert!(error.contains("path_list"), "{error}");
    let (actual, _) = run_value(
        &execution_plan,
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root],
        ),
    );
    assert_eq!(actual["success"], false, "{actual:#}");
    assert!(!fake_device_root.join("sdcard/cores/first.rom").exists());
    assert!(!fake_device_root.join("sdcard/cores/second.rom").exists());
}

#[test]
fn copy_sync_removes_destination_only_files_from_directory_source() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    fs::create_dir_all(&fixture_root).expect("fixture root should be created");
    fs::create_dir_all(fake_device_root.join("sdcard/cores")).unwrap();
    fs::write(fake_device_root.join("sdcard/cores/stale.so"), "stale").unwrap();
    let source_dir = fixture_root.join("cores");
    fs::create_dir_all(&source_dir).unwrap();
    fs::write(source_dir.join("new.so"), "new").unwrap();
    let mut params = OrderedMap::new();
    params.insert(
        "source".to_string(),
        literal(runtime_value(
            "directory_path",
            json!(source_dir.to_string_lossy().to_string()),
            Some("host"),
        )),
    );
    params.insert("dest".to_string(), literal(json!("/sdcard/cores")));
    params.insert("dest_kind".to_string(), literal(json!("directory")));
    params.insert("copy_policy".to_string(), literal(json!("sync")));
    let mut execution_plan = plan(vec![ExecutionStep {
        id: "example.recipe/copy".to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: None,
        type_name: "copy_files".to_string(),
        name: "Copy".to_string(),
        note: "Copy".to_string(),
        dependencies: Vec::new(),
        constraints: constraints(),
        permission_plan: None,
        params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    }]);

    let mut runner = ExecutorRunner::new(sandbox_adapters(
        &runtime_root,
        &cache_root,
        &fake_device_root,
        vec![fixture_root],
    ));
    runner
        .prepare_copy_commit_snapshots(&mut execution_plan)
        .expect("reviewed shared destination snapshot should be prepared");
    let actual =
        serde_json::to_value(runner.run(&execution_plan)).expect("copy result should serialize");
    assert_eq!(actual["success"], true, "{actual:#}");
    assert!(
        !fake_device_root.join("sdcard/cores/stale.so").exists(),
        "copy result: {actual:#}"
    );
    assert_eq!(
        fs::read(fake_device_root.join("sdcard/cores/new.so")).unwrap(),
        b"new"
    );
}

#[test]
fn copy_rejects_destination_traversal_before_writing() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    fs::create_dir_all(&fixture_root).expect("fixture root should be created");
    let source = fixture_root.join("core.so");
    fs::write(&source, "core").unwrap();
    let mut params = OrderedMap::new();
    params.insert(
        "source".to_string(),
        literal(runtime_value(
            "file_path",
            json!(source.to_string_lossy().to_string()),
            Some("host"),
        )),
    );
    params.insert("dest".to_string(), literal(json!("/sdcard/../escape.so")));

    let execution_plan = plan(vec![ExecutionStep {
        id: "example.recipe/copy".to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: None,
        type_name: "copy_files".to_string(),
        name: "Copy".to_string(),
        note: "Copy".to_string(),
        dependencies: Vec::new(),
        constraints: constraints(),
        permission_plan: None,
        params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    }]);

    let (actual, _) = run_value(
        &execution_plan,
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root],
        ),
    );

    assert_eq!(actual["success"], false);
    assert!(!fake_device_root.join("escape.so").exists());
}

#[test]
fn root_escaping_copy_is_rejected_before_fake_device_mutation() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    fs::create_dir_all(&fixture_root).expect("fixture root should be created");
    let source = fixture_root.join("config.cfg");
    fs::write(&source, "configuration").unwrap();
    let mut params = OrderedMap::new();
    params.insert(
        "source".to_string(),
        literal(runtime_value(
            "file_path",
            json!(source.to_string_lossy().to_string()),
            Some("host"),
        )),
    );
    params.insert(
        "dest".to_string(),
        literal(json!(
            "/../storage/emulated/0/Android/data/com.retroarch.aarch64/files/retroarch.cfg"
        )),
    );
    let execution_plan = plan(vec![ExecutionStep {
        id: "app.retroarch.provision/copy_cores".to_string(),
        recipe_ref: "app.retroarch.provision".to_string(),
        app_id: None,
        type_name: "copy_files".to_string(),
        name: "Copy configuration".to_string(),
        note: "Copy configuration".to_string(),
        dependencies: Vec::new(),
        constraints: constraints(),
        permission_plan: None,
        params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    }]);
    let (actual, runner) = run_value(
        &execution_plan,
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root],
        ),
    );

    assert_eq!(actual["success"], false);
    assert!(
        actual
            .to_string()
            .contains("destination escapes the device filesystem root"),
        "actual run result: {actual:#}"
    );
    assert!(!fake_device_root
        .join("storage/emulated/0/Android/data/com.retroarch.aarch64/files/retroarch.cfg")
        .exists());
    assert!(runner.adapters().device().commands().is_empty());
}

fn retroarch_provision_with_generic_copy(
    profile: &str,
    source: RuntimeValue,
    destination: &str,
    copy_policy: &str,
    destination_kind: Option<&str>,
) -> ExecutionPlan {
    let mut params = OrderedMap::new();
    params.insert(
        "source".to_string(),
        literal(serde_json::to_value(source).unwrap()),
    );
    params.insert("dest".to_string(), literal(json!(destination)));
    params.insert("copy_policy".to_string(), literal(json!(copy_policy)));
    if let Some(kind) = destination_kind {
        params.insert("dest_kind".to_string(), literal(json!(kind)));
    }
    let step = ExecutionStep {
        id: "feature.copy_roms/import_content".to_string(),
        recipe_ref: "feature.copy_roms".to_string(),
        app_id: None,
        type_name: "copy_files".to_string(),
        name: "Import content".to_string(),
        note: "Import content".to_string(),
        dependencies: Vec::new(),
        constraints: constraints(),
        permission_plan: None,
        params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    };
    let mut execution_plan = plan(vec![step]);
    execution_plan.source.device_profile_ref = profile.to_string();
    execution_plan.source.selected_recipe_refs = vec![
        "app.retroarch.provision".to_string(),
        "feature.copy_roms".to_string(),
    ];
    execution_plan.source.expanded_recipe_refs = execution_plan.source.selected_recipe_refs.clone();
    execution_plan.apps.push(ExecutionAppSnapshot {
        id: "retroarch".to_string(),
        name: "RetroArch".to_string(),
        description: None,
        category: None,
        package_id: "com.retroarch.aarch64".to_string(),
    });
    execution_plan.resolved_inputs = vec![ExecutionResolvedInputSnapshot {
        key: "app.retroarch.provision/retroarch_cfg_source".to_string(),
        recipe_id: "app.retroarch.provision".to_string(),
        input_id: "retroarch_cfg_source".to_string(),
        type_name: "string".to_string(),
        value: Some(json!("none")),
        source: None,
        label: "Configuration source".to_string(),
        description: None,
        required: false,
        sensitive: false,
        selected_enum_label: Some("None".to_string()),
    }];
    execution_plan.runtime_capabilities.shared_storage_write = true;
    execution_plan.runtime_capabilities.app_data_write = true;
    execution_plan
}

fn retroarch_source(type_name: &str, path: &Path, location: &str) -> RuntimeValue {
    RuntimeValue {
        type_name: type_name.to_string(),
        value: json!(path.to_string_lossy().to_string()),
        location: Some(location.to_string()),
    }
}

#[test]
fn generic_directory_copy_cannot_replace_retroarch_config_for_either_profile() {
    const CONFIG_DESTINATION: &str = "/storage/emulated/0/Android/data/com.retroarch.aarch64/files";
    const SENTINEL: &[u8] = b"existing configuration sentinel";

    for profile in ["konkr.pocket_advance", "konkr.pocket_fit"] {
        let tmp = tempfile::tempdir().expect("temp root should be created");
        let fixture_root = tmp.path().join("fixtures");
        let source_root = fixture_root.join("rom-import");
        let runtime_root = tmp.path().join(".emuchef_runtime");
        let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
        let fake_device_root = tmp.path().join("fake_device");
        let config_path = fake_device_root
            .join("storage/emulated/0/Android/data/com.retroarch.aarch64/files/retroarch.cfg");
        fs::create_dir_all(&source_root).expect("source directory should be created");
        fs::write(source_root.join("retroarch.cfg"), b"generic copy payload")
            .expect("source configuration should be written");
        fs::create_dir_all(config_path.parent().unwrap())
            .expect("fake device destination should be created");
        fs::write(&config_path, SENTINEL).expect("existing sentinel should be written");

        let mut execution_plan = retroarch_provision_with_generic_copy(
            profile,
            retroarch_source("directory_path", &source_root, "host"),
            CONFIG_DESTINATION,
            "merge",
            None,
        );
        let adapters = sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root],
        );
        let mut runner = ExecutorRunner::new(adapters);
        let review = runner.prepare_copy_commit_snapshots(&mut execution_plan);
        assert!(
            review.is_err(),
            "review must reject a directory writer whose output contains the protected target for {profile}"
        );
        let actual = serde_json::to_value(runner.run(&execution_plan))
            .expect("execution result should serialize");
        let after = fs::read(&config_path).expect("existing target should remain readable");
        let commands = runner.adapters().device().commands();

        assert!(
            actual["success"] == false && after == SENTINEL && commands.is_empty(),
            "generic configuration writes must be rejected before mutation for {profile}; execution={actual:#}, target={after:?}, device_commands={commands:?}"
        );
    }
}

#[test]
fn setup_location_directory_copy_cannot_write_retroarch_config() {
    const LOCATION_ID: &str = "internal-config-location";

    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let source_root = fixture_root.join("rom-import");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    let target = fake_device_root
        .join("storage/emulated/0/Android/data/com.retroarch.aarch64/files/retroarch.cfg");
    fs::create_dir_all(&source_root).expect("source directory should be created");
    fs::create_dir_all(fake_device_root.join("storage/emulated/0"))
        .expect("fake internal storage root should be created");
    fs::write(
        source_root.join("retroarch.cfg"),
        b"generic Setup Location payload",
    )
    .expect("source configuration should be written");

    let mut plan = retroarch_provision_with_generic_copy(
        "konkr.pocket_advance",
        retroarch_source("directory_path", &source_root, "host"),
        "unused-destination",
        "merge",
        Some("directory"),
    );
    plan.steps[0].params.insert(
        "dest".to_string(),
        literal(json!({
            "type": "setup_location_ref",
            "value": LOCATION_ID,
            "location": "device"
        })),
    );
    plan.device_plan = Some(ExecutionDevicePlanSnapshot {
        id: "test.device_plan".to_string(),
        name: None,
        description: None,
    });
    plan.source.device_plan_ref = "test.device_plan".to_string();
    let binding = StorageTargetBinding {
        id: LOCATION_ID.to_string(),
        device_plan: "test.device_plan".to_string(),
        session_epoch: 1,
        name: "Internal config path".to_string(),
        relative_path: "Android/data/com.retroarch.aarch64/files".to_string(),
        volume_handle: "1".repeat(32),
        volume_kind: StorageTargetVolumeKind::InternalShared,
        mount_root: "/storage/emulated/0".to_string(),
        volume_identity: "2".repeat(32),
        volume_continuity: "3".repeat(32),
        observation_token: "4".repeat(32),
    };
    let mut runner = ExecutorRunner::new(sandbox_adapters(
        &runtime_root,
        &cache_root,
        &fake_device_root,
        vec![fixture_root],
    ));

    let review = runner.prepare_copy_commit_snapshots_with_storage_targets(&mut plan, &[binding]);
    let actual = serde_json::to_value(runner.run(&plan)).expect("result should serialize");
    let target_exists = target.exists();
    let commands = runner.adapters().device().commands();
    let review_error = review.expect_err("generic Setup Location writer must fail review");

    assert!(
        review_error.contains("protected RetroArch configuration target")
            && actual["success"] == false
            && !target_exists
            && commands.is_empty(),
        "generic Setup Location configuration write must be rejected before mutation; review={review_error}, execution={actual:#}, target_exists={target_exists}, device_commands={commands:?}"
    );
}

#[test]
fn generic_file_and_path_list_copies_cannot_reach_retroarch_config_aliases() {
    const SENTINEL: &[u8] = b"configuration sentinel";

    for (source_type, alias_destination, destination_kind) in [
        (
            "file_path",
            "/storage/self/primary/Android/data/com.retroarch.aarch64/files/./retroarch.cfg",
            None,
        ),
        (
            "path_list",
            "/sdcard/Android/data/com.retroarch.aarch64/files/../files",
            Some("directory"),
        ),
    ] {
        let tmp = tempfile::tempdir().expect("temp root should be created");
        let fixture_root = tmp.path().join("fixtures");
        let source_path = fixture_root.join("retroarch.cfg");
        let runtime_root = tmp.path().join(".emuchef_runtime");
        let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
        let fake_device_root = tmp.path().join("fake_device");
        let target_path = fake_device_root
            .join("storage/emulated/0/Android/data/com.retroarch.aarch64/files/retroarch.cfg");
        fs::create_dir_all(&fixture_root).expect("source directory should be created");
        fs::write(&source_path, b"generic source bytes").expect("source should be written");
        fs::create_dir_all(target_path.parent().unwrap())
            .expect("fake device destination should be created");
        fs::write(&target_path, SENTINEL).expect("sentinel should be written");

        let source = if source_type == "path_list" {
            RuntimeValue {
                type_name: source_type.to_string(),
                value: json!([source_path.to_string_lossy().to_string()]),
                location: Some("host".to_string()),
            }
        } else {
            retroarch_source(source_type, &source_path, "host")
        };
        let plan = retroarch_provision_with_generic_copy(
            "konkr.pocket_advance",
            source,
            alias_destination,
            "merge",
            destination_kind,
        );
        let (actual, runner) = run_value(
            &plan,
            sandbox_adapters(
                &runtime_root,
                &cache_root,
                &fake_device_root,
                vec![fixture_root],
            ),
        );

        assert!(
            actual["success"] == false
                && fs::read(&target_path).unwrap() == SENTINEL
                && runner.adapters().device().commands().is_empty(),
            "generic {source_type} write through {alias_destination} must fail before mutation; execution={actual:#}, commands={:?}",
            runner.adapters().device().commands()
        );
    }
}

#[test]
fn nested_directory_copy_cannot_reach_retroarch_config_from_android_data_root() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let source_root = fixture_root.join("nested-app-tree");
    let source_config = source_root
        .join("com.retroarch.aarch64")
        .join("files")
        .join("retroarch.cfg");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    let target = fake_device_root
        .join("storage/emulated/0/Android/data/com.retroarch.aarch64/files/retroarch.cfg");
    fs::create_dir_all(source_config.parent().unwrap()).expect("nested source should be created");
    fs::write(&source_config, b"nested generic config").expect("nested config should be written");
    fs::write(source_root.join("safe.rom"), b"unrelated file")
        .expect("unrelated source file should be written");
    fs::create_dir_all(target.parent().unwrap()).expect("target parent should be created");
    let sentinel = b"pre-existing config";
    fs::write(&target, sentinel).expect("target sentinel should be written");

    let mut plan = retroarch_provision_with_generic_copy(
        "konkr.pocket_advance",
        retroarch_source("directory_path", &source_root, "host"),
        "/storage/emulated/0/Android/data",
        "merge",
        None,
    );
    let mut runner = ExecutorRunner::new(sandbox_adapters(
        &runtime_root,
        &cache_root,
        &fake_device_root,
        vec![fixture_root],
    ));

    assert!(
        runner.prepare_copy_commit_snapshots(&mut plan).is_err(),
        "a nested source tree must not reach the protected target through an ancestor destination"
    );
    let actual = serde_json::to_value(runner.run(&plan)).expect("result should serialize");

    assert_eq!(actual["success"], false, "execution={actual:#}");
    assert_eq!(fs::read(&target).unwrap(), sentinel);
    assert!(
        !fake_device_root
            .join("storage/emulated/0/Android/data/safe.rom")
            .exists(),
        "rejected writer must not publish earlier safe entries"
    );
    assert!(runner.adapters().device().commands().is_empty());
}

#[test]
fn generic_file_copy_cannot_create_absent_retroarch_config() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let source = fixture_root.join("retroarch.cfg");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    let target = fake_device_root
        .join("storage/emulated/0/Android/data/com.retroarch.aarch64/files/retroarch.cfg");
    fs::create_dir_all(&fixture_root).expect("source root should be created");
    fs::write(&source, b"generic file payload").expect("source should be written");

    let plan = retroarch_provision_with_generic_copy(
        "konkr.pocket_advance",
        retroarch_source("file_path", &source, "host"),
        "/storage/self/primary/Android/data/com.retroarch.aarch64/files/./retroarch.cfg",
        "merge",
        Some("file"),
    );
    let (actual, runner) = run_value(
        &plan,
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root],
        ),
    );

    assert_eq!(actual["success"], false, "execution={actual:#}");
    assert!(
        !target.exists(),
        "rejected copy must leave the target absent"
    );
    assert!(runner.adapters().device().commands().is_empty());
}

#[test]

fn unrelated_core_file_copy_to_retroarch_files_parent_remains_available() {
    const FILES_DESTINATION: &str = "/storage/emulated/0/Android/data/com.retroarch.aarch64/files";
    const CONFIG_SENTINEL: &[u8] = b"existing configuration sentinel";

    let workspace = tempfile::tempdir().expect("executor temp root should be created");
    let fixture_root = workspace.path().join("fixtures");
    let source = fixture_root.join("core.so");
    let runtime_root = workspace.path().join("runtime");
    let cache_root = workspace.path().join("cache");
    let fake_device_root = workspace.path().join("fake-device");
    let files_path =
        fake_device_root.join("storage/emulated/0/Android/data/com.retroarch.aarch64/files");
    let core_path = files_path.join("core.so");
    let config_path = files_path.join("retroarch.cfg");
    fs::create_dir_all(&fixture_root).expect("source root should be created");
    fs::write(&source, b"core bytes").expect("core source should be written");
    fs::create_dir_all(&files_path).expect("fake files directory should be created");
    fs::write(&config_path, CONFIG_SENTINEL).expect("configuration sentinel should be written");

    let mut plan = retroarch_provision_with_generic_copy(
        "konkr.pocket_advance",
        retroarch_source("file_path", &source, "host"),
        FILES_DESTINATION,
        "merge",
        None,
    );
    let mut adapters = sandbox_adapters(
        &runtime_root,
        &cache_root,
        &fake_device_root,
        vec![fixture_root],
    );
    adapters
        .device_mut()
        .remote_dirs_mut()
        .insert(FILES_DESTINATION.to_string());
    let mut runner = ExecutorRunner::new(adapters);

    runner
        .prepare_copy_commit_snapshots(&mut plan)
        .expect("a single core file has a disjoint files-directory target");
    let result =
        serde_json::to_value(runner.run(&plan)).expect("execution result should serialize");

    assert_eq!(result["success"], true, "execution={result:#}");
    assert_eq!(
        fs::read(&core_path).expect("core file should be copied into the files directory"),
        b"core bytes"
    );
    assert_eq!(
        fs::read(&config_path).expect("configuration sentinel should remain readable"),
        CONFIG_SENTINEL
    );
    assert!(
        runner.adapters().device().commands().iter().all(|command| {
            command
                .get(2)
                .is_none_or(|path| !path.ends_with("/files/retroarch.cfg"))
        }),
        "the generic writer must never target retroarch.cfg"
    );
}

#[test]
fn unrelated_core_file_copy_rejects_a_symlinked_files_parent_before_mutation() {
    const FILES_DESTINATION: &str = "/storage/emulated/0/Android/data/com.retroarch.aarch64/files";
    const CONFIG_SENTINEL: &[u8] = b"existing configuration sentinel";

    let workspace = tempfile::tempdir().expect("executor temp root should be created");
    let fixture_root = workspace.path().join("fixtures");
    let source = fixture_root.join("core.so");
    let runtime_root = workspace.path().join("runtime");
    let cache_root = workspace.path().join("cache");
    let fake_device_root = workspace.path().join("fake-device");
    let files_path =
        fake_device_root.join("storage/emulated/0/Android/data/com.retroarch.aarch64/files");
    let core_path = files_path.join("core.so");
    let config_path = files_path.join("retroarch.cfg");
    fs::create_dir_all(&fixture_root).expect("source root should be created");
    fs::write(&source, b"core bytes").expect("core source should be written");
    fs::create_dir_all(&files_path).expect("fake files directory should be created");
    fs::write(&config_path, CONFIG_SENTINEL).expect("configuration sentinel should be written");

    let mut plan = retroarch_provision_with_generic_copy(
        "konkr.pocket_advance",
        retroarch_source("file_path", &source, "host"),
        FILES_DESTINATION,
        "merge",
        None,
    );
    let mut adapters = sandbox_adapters(
        &runtime_root,
        &cache_root,
        &fake_device_root,
        vec![fixture_root],
    );
    adapters
        .device_mut()
        .remote_dirs_mut()
        .insert(FILES_DESTINATION.to_string());
    adapters
        .device_mut()
        .remote_symlinks_mut()
        .insert(FILES_DESTINATION.to_string());
    let mut runner = ExecutorRunner::new(adapters);

    runner
        .prepare_copy_commit_snapshots(&mut plan)
        .expect("the static single-file effect is disjoint");
    let result =
        serde_json::to_value(runner.run(&plan)).expect("execution result should serialize");
    let commands = runner.adapters().device().commands();

    assert_eq!(result["success"], false, "execution={result:#}");
    assert!(
        !core_path.exists(),
        "a symlinked parent must not receive a copy"
    );
    assert_eq!(
        fs::read(&config_path).expect("configuration sentinel should remain readable"),
        CONFIG_SENTINEL
    );
    assert!(
        commands.iter().all(|command| {
            !command.first().is_some_and(|operation| {
                matches!(
                    operation.as_str(),
                    "remove_tree" | "mkdir_p" | "push" | "copy_on_device"
                )
            })
        }),
        "symbolic-link rejection must precede copy mutations: {commands:?}"
    );
}

#[test]
fn directory_source_cannot_claim_the_single_file_copy_effect() {
    const FILES_DESTINATION: &str = "/storage/emulated/0/Android/data/com.retroarch.aarch64/files";

    let workspace = tempfile::tempdir().expect("executor temp root should be created");
    let fixture_root = workspace.path().join("fixtures");
    let disguised_source = fixture_root.join("core.so");
    let runtime_root = workspace.path().join("runtime");
    let cache_root = workspace.path().join("cache");
    let fake_device_root = workspace.path().join("fake-device");
    fs::create_dir_all(&disguised_source).expect("directory source should be created");
    fs::write(
        disguised_source.join("retroarch.cfg"),
        b"nested configuration",
    )
    .expect("nested configuration should be written");
    fs::create_dir_all(&fake_device_root).expect("fake device root should be created");

    let mut plan = retroarch_provision_with_generic_copy(
        "konkr.pocket_fit",
        retroarch_source("file_path", &disguised_source, "host"),
        FILES_DESTINATION,
        "merge",
        None,
    );
    let mut adapters = sandbox_adapters(
        &runtime_root,
        &cache_root,
        &fake_device_root,
        vec![fixture_root],
    );
    adapters
        .device_mut()
        .remote_dirs_mut()
        .insert(FILES_DESTINATION.to_string());
    let mut runner = ExecutorRunner::new(adapters);

    let review_error = runner
        .prepare_copy_commit_snapshots(&mut plan)
        .expect_err("a directory mislabeled as file_path is not a proven single-file effect");
    assert!(
        review_error.contains("protected RetroArch configuration target"),
        "unexpected review result: {review_error}"
    );
    let result = serde_json::to_value(runner.run(&plan)).expect("result should serialize");
    let commands = runner.adapters().device().commands();

    assert_eq!(result["success"], false, "execution={result:#}");
    assert!(
        !fake_device_root
            .join("storage/emulated/0/Android/data/com.retroarch.aarch64/files/core.so")
            .exists(),
        "rejected directory source must not be published"
    );
    assert!(
        commands.is_empty(),
        "rejection must precede mutation: {commands:?}"
    );
}

#[test]
fn destructive_single_file_policies_do_not_use_the_disjoint_copy_allowance() {
    const FILES_DESTINATION: &str = "/storage/emulated/0/Android/data/com.retroarch.aarch64/files";
    const CONFIG_SENTINEL: &[u8] = b"existing configuration sentinel";

    for copy_policy in ["replace", "sync"] {
        let workspace = tempfile::tempdir().expect("executor temp root should be created");
        let fixture_root = workspace.path().join("fixtures");
        let source = fixture_root.join("core.so");
        let runtime_root = workspace.path().join("runtime");
        let cache_root = workspace.path().join("cache");
        let fake_device_root = workspace.path().join("fake-device");
        let files_path =
            fake_device_root.join("storage/emulated/0/Android/data/com.retroarch.aarch64/files");
        let config_path = files_path.join("retroarch.cfg");
        fs::create_dir_all(&fixture_root).expect("source root should be created");
        fs::write(&source, b"core bytes").expect("core source should be written");
        fs::create_dir_all(&files_path).expect("fake files directory should be created");
        fs::write(&config_path, CONFIG_SENTINEL).expect("sentinel should be written");

        let mut plan = retroarch_provision_with_generic_copy(
            "konkr.pocket_fit",
            retroarch_source("file_path", &source, "host"),
            FILES_DESTINATION,
            copy_policy,
            None,
        );
        let mut adapters = sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root],
        );
        adapters
            .device_mut()
            .remote_dirs_mut()
            .insert(FILES_DESTINATION.to_string());
        let mut runner = ExecutorRunner::new(adapters);

        let review_error = runner
            .prepare_copy_commit_snapshots(&mut plan)
            .expect_err("destructive policies must keep the overlapping parent blocked");
        assert!(
            review_error.contains("protected RetroArch configuration target"),
            "{copy_policy}: {review_error}"
        );
        let result = serde_json::to_value(runner.run(&plan)).expect("result should serialize");
        let commands = runner.adapters().device().commands();

        assert_eq!(result["success"], false, "{copy_policy}: {result:#}");
        assert_eq!(
            fs::read(&config_path).expect("sentinel should remain readable"),
            CONFIG_SENTINEL,
            "{copy_policy} must preserve RetroArch configuration"
        );
        assert!(
            commands.is_empty(),
            "{copy_policy} must not mutate: {commands:?}"
        );
    }
}

#[test]
fn device_archive_extraction_cannot_write_retroarch_config() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let runtime_root = tmp.path().join("runtime");
    let cache_root = tmp.path().join("cache");
    let fake_device_root = tmp.path().join("fake-device");
    let archive = tmp.path().join("archive.zip");
    write_zip(
        &archive,
        &[(
            "com.retroarch.aarch64/files/retroarch.cfg",
            "archive config",
        )],
    );
    let target = fake_device_root
        .join("storage/emulated/0/Android/data/com.retroarch.aarch64/files/retroarch.cfg");
    fs::create_dir_all(target.parent().unwrap()).expect("target parent should be created");
    let sentinel = b"archive sentinel";
    fs::write(&target, sentinel).expect("target sentinel should be written");
    let mut step = extract_archive_step("example.recipe/extract-device", &archive);
    step.params
        .insert("extract_on".to_string(), literal(json!("device")));
    step.params.insert(
        "dest".to_string(),
        literal(json!("/storage/emulated/0/Android/data")),
    );

    let (actual, runner) = run_value(
        &plan(vec![step]),
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![tmp.path().to_path_buf()],
        ),
    );

    assert_eq!(actual["success"], false, "execution={actual:#}");
    assert_eq!(fs::read(&target).unwrap(), sentinel);
    assert!(runner.adapters().device().commands().is_empty());
}

#[test]
fn reviewed_directory_source_changes_fail_before_device_mutation() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let source_root = fixture_root.join("roms");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    fs::create_dir_all(&source_root).expect("source directory should be created");
    fs::write(source_root.join("game.nes"), b"reviewed source")
        .expect("source file should be written");
    fs::create_dir_all(&fake_device_root).expect("fake device root should be created");
    let mut plan = retroarch_provision_with_generic_copy(
        "konkr.pocket_fit",
        retroarch_source("directory_path", &source_root, "host"),
        "/storage/emulated/0/RetroArch/ROMs",
        "merge",
        None,
    );
    let mut runner = ExecutorRunner::new(sandbox_adapters(
        &runtime_root,
        &cache_root,
        &fake_device_root,
        vec![fixture_root],
    ));
    runner
        .prepare_copy_commit_snapshots(&mut plan)
        .expect("unrelated ROM write should be reviewable");
    fs::write(source_root.join("game.nes"), b"changed after review")
        .expect("source should change after review");

    let actual = serde_json::to_value(runner.run(&plan)).expect("result should serialize");
    let copied_game = fake_device_root.join("storage/emulated/0/RetroArch/ROMs/game.nes");

    assert_eq!(actual["success"], false, "execution={actual:#}");
    assert!(
        !copied_game.exists(),
        "stale reviewed source must not be copied"
    );
    assert!(runner.adapters().device().commands().is_empty());
}

#[test]
fn typed_device_path_input_cannot_bypass_retroarch_config_destination_guard() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let source = fixture_root.join("payload.cfg");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    let target = fake_device_root
        .join("storage/emulated/0/Android/data/com.retroarch.aarch64/files/retroarch.cfg");
    fs::create_dir_all(&fixture_root).expect("source root should be created");
    fs::write(&source, b"typed input payload").expect("source should be written");
    let mut plan = retroarch_provision_with_generic_copy(
        "konkr.pocket_advance",
        retroarch_source("file_path", &source, "host"),
        "/storage/emulated/0/RetroArch/ROMs",
        "merge",
        Some("file"),
    );
    plan.steps[0].params.insert(
        "dest".to_string(),
        literal(json!({
            "type": "device_path",
            "value": "/storage/emulated/0/Android/data/com.retroarch.aarch64/files/retroarch.cfg",
            "location": "device"
        })),
    );

    let (actual, runner) = run_value(
        &plan,
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root],
        ),
    );

    assert_eq!(actual["success"], false, "execution={actual:#}");
    let failure = actual["steps"][0]["message"].as_str().unwrap_or_default();
    assert!(
        failure.contains("protected RetroArch configuration target"),
        "typed device destination should fail at the protected-target guard: {actual:#}"
    );
    assert!(
        !target.exists(),
        "rejected copy must leave the target absent"
    );
    assert!(runner.adapters().device().commands().is_empty());
}

#[test]
fn input_bound_device_path_cannot_bypass_retroarch_config_destination_guard() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let source = fixture_root.join("payload.cfg");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    let target = fake_device_root
        .join("storage/emulated/0/Android/data/com.retroarch.aarch64/files/retroarch.cfg");
    fs::create_dir_all(&fixture_root).expect("source root should be created");
    fs::write(&source, b"input-bound payload").expect("source should be written");
    let mut plan = retroarch_provision_with_generic_copy(
        "konkr.pocket_advance",
        retroarch_source("file_path", &source, "host"),
        "/storage/emulated/0/RetroArch/ROMs",
        "merge",
        Some("file"),
    );
    plan.inputs.push(crate::planner::ExecutionInputValue {
        id: "retroarch.config_destination".to_string(),
        value: crate::planner::RuntimeValue {
            type_name: "device_path".to_string(),
            value: json!(
                "/storage/emulated/0/Android/data/com.retroarch.aarch64/files/retroarch.cfg"
            ),
            location: Some("device".to_string()),
        },
    });
    plan.steps[0].params.insert(
        "dest".to_string(),
        ExecutionParamValue::Ref {
            ref_value: "inputs.retroarch.config_destination".to_string(),
        },
    );

    let (actual, runner) = run_value(
        &plan,
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root],
        ),
    );

    assert_eq!(actual["success"], false, "execution={actual:#}");
    let failure = actual["steps"][0]["message"].as_str().unwrap_or_default();
    assert!(
        failure.contains("protected RetroArch configuration target"),
        "input-bound device destination should fail at the protected-target guard: {actual:#}"
    );
    assert!(
        !target.exists(),
        "rejected copy must leave the target absent"
    );
    assert!(runner.adapters().device().commands().is_empty());
}

#[test]
fn runtime_extraction_output_cannot_feed_generic_retroarch_config_copy() {
    let mut params = OrderedMap::new();
    params.insert(
        "source".to_string(),
        ExecutionParamValue::Ref {
            ref_value: "steps.extract.outputs.extracted_paths".to_string(),
        },
    );
    params.insert(
        "dest".to_string(),
        literal(json!(
            "/sdcard/Android/data/com.retroarch.aarch64/files/retroarch.cfg"
        )),
    );
    params.insert("copy_policy".to_string(), literal(json!("merge")));
    let step = ExecutionStep {
        id: "feature.copy_roms/import-extracted".to_string(),
        recipe_ref: "feature.copy_roms".to_string(),
        app_id: None,
        type_name: "copy_files".to_string(),
        name: "Copy extracted files".to_string(),
        note: "Copy extracted files".to_string(),
        dependencies: vec!["example.recipe/extract".to_string()],
        constraints: constraints(),
        permission_plan: None,
        params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    };

    let error = crate::executor::validate_supported_copy_plan(&plan(vec![step]))
        .expect_err("an extraction output must not authorize a generic config writer");

    assert!(
        error.contains("protected RetroArch configuration target"),
        "{error}"
    );
}

#[test]
fn generic_copy_with_unresolved_destination_fails_closed() {
    let mut params = OrderedMap::new();
    params.insert(
        "source".to_string(),
        ExecutionParamValue::Literal {
            value: serde_json::to_value(retroarch_source(
                "file_path",
                Path::new("/tmp/game.rom"),
                "host",
            ))
            .unwrap(),
        },
    );
    params.insert(
        "dest".to_string(),
        ExecutionParamValue::Ref {
            ref_value: "steps.resolve.outputs.device_path".to_string(),
        },
    );
    let step = ExecutionStep {
        id: "feature.copy_roms/import-dynamic".to_string(),
        recipe_ref: "feature.copy_roms".to_string(),
        app_id: None,
        type_name: "copy_files".to_string(),
        name: "Copy file".to_string(),
        note: "Copy file".to_string(),
        dependencies: vec!["example.recipe/resolve".to_string()],
        constraints: constraints(),
        permission_plan: None,
        params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    };

    let error = crate::executor::validate_supported_copy_plan(&plan(vec![step]))
        .expect_err("an unresolved writer destination cannot be proven safe");

    assert!(error.contains("unresolved destination"), "{error}");
}

#[test]
fn generic_bios_copy_remains_available_with_configuration_opted_out() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let source_root = fixture_root.join("bios");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    let bios_bytes = b"bios image";
    fs::create_dir_all(&source_root).expect("BIOS source directory should be created");
    fs::write(source_root.join("scph1001.bin"), bios_bytes).expect("BIOS source should be written");
    fs::create_dir_all(&fake_device_root).expect("fake device root should be created");
    let mut plan = retroarch_provision_with_generic_copy(
        "konkr.pocket_fit",
        retroarch_source("directory_path", &source_root, "host"),
        "/storage/emulated/0/RetroArch/system",
        "merge",
        None,
    );
    let mut runner = ExecutorRunner::new(sandbox_adapters(
        &runtime_root,
        &cache_root,
        &fake_device_root,
        vec![fixture_root],
    ));
    runner
        .prepare_copy_commit_snapshots(&mut plan)
        .expect("unrelated BIOS destination should be reviewable");

    let actual = serde_json::to_value(runner.run(&plan)).expect("result should serialize");
    let copied_bios = fake_device_root.join("storage/emulated/0/RetroArch/system/scph1001.bin");

    assert_eq!(actual["success"], true, "execution={actual:#}");
    assert_eq!(fs::read(copied_bios).unwrap(), bios_bytes);
}

#[test]
fn generic_rom_copy_remains_available_with_configuration_opted_out() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let source_root = fixture_root.join("roms");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    fs::create_dir_all(&source_root).expect("source directory should be created");
    fs::write(source_root.join("game.nes"), b"rom bytes").expect("ROM should be written");
    fs::create_dir_all(&fake_device_root).expect("fake device root should be created");
    let mut plan = retroarch_provision_with_generic_copy(
        "konkr.pocket_fit",
        retroarch_source("directory_path", &source_root, "host"),
        "/storage/emulated/0/RetroArch/ROMs",
        "merge",
        None,
    );
    let mut runner = ExecutorRunner::new(sandbox_adapters(
        &runtime_root,
        &cache_root,
        &fake_device_root,
        vec![fixture_root],
    ));
    runner
        .prepare_copy_commit_snapshots(&mut plan)
        .expect("unrelated ROM write should be reviewable");

    let actual = serde_json::to_value(runner.run(&plan)).expect("result should serialize");

    assert_eq!(actual["success"], true, "execution={actual:#}");
    assert_eq!(
        fs::read(fake_device_root.join("storage/emulated/0/RetroArch/ROMs/game.nes"))
            .expect("ROM copy should be present"),
        b"rom bytes"
    );
}

#[cfg(unix)]
#[test]
fn copy_rejects_fake_device_symlink_escape() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    fs::create_dir_all(&fixture_root).expect("fixture root should be created");
    let source = fixture_root.join("core.so");
    fs::write(&source, "core").unwrap();
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(fake_device_root.join("sdcard")).unwrap();
    std::os::unix::fs::symlink(&outside, fake_device_root.join("sdcard/cores")).unwrap();
    let mut params = OrderedMap::new();
    params.insert(
        "source".to_string(),
        literal(runtime_value(
            "file_path",
            json!(source.to_string_lossy().to_string()),
            Some("host"),
        )),
    );
    params.insert("dest".to_string(), literal(json!("/sdcard/cores/core.so")));
    let execution_plan = plan(vec![ExecutionStep {
        id: "example.recipe/copy".to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: None,
        type_name: "copy_files".to_string(),
        name: "Copy".to_string(),
        note: "Copy".to_string(),
        dependencies: Vec::new(),
        constraints: constraints(),
        permission_plan: None,
        params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    }]);

    let (actual, _) = run_value(
        &execution_plan,
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root],
        ),
    );

    assert_eq!(actual["success"], false);
    assert!(!outside.join("core.so").exists());
}

#[cfg(unix)]
#[test]
fn copy_rejects_symlinked_fake_device_root_before_writing() {
    let tmp = tempfile::tempdir().expect("temp root should be created");
    let fixture_root = tmp.path().join("fixtures");
    let runtime_root = tmp.path().join(".emuchef_runtime");
    let cache_root = tmp.path().join(".emuchef_cache").join("artifacts");
    let fake_device_root = tmp.path().join("fake_device");
    fs::create_dir_all(&fixture_root).expect("fixture root should be created");
    let source = fixture_root.join("core.so");
    fs::write(&source, "core").unwrap();
    let outside = tmp.path().join("outside_device");
    fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, &fake_device_root).unwrap();
    let mut params = OrderedMap::new();
    params.insert(
        "source".to_string(),
        literal(runtime_value(
            "file_path",
            json!(source.to_string_lossy().to_string()),
            Some("host"),
        )),
    );
    params.insert("dest".to_string(), literal(json!("/sdcard/core.so")));
    let execution_plan = plan(vec![ExecutionStep {
        id: "example.recipe/copy".to_string(),
        recipe_ref: "example.recipe".to_string(),
        app_id: None,
        type_name: "copy_files".to_string(),
        name: "Copy".to_string(),
        note: "Copy".to_string(),
        dependencies: Vec::new(),
        constraints: constraints(),
        permission_plan: None,
        params,
        skip_if: Vec::new(),
        verify: Vec::new(),
    }]);

    let (actual, _) = run_value(
        &execution_plan,
        sandbox_adapters(
            &runtime_root,
            &cache_root,
            &fake_device_root,
            vec![fixture_root],
        ),
    );

    assert_eq!(actual["success"], false);
    assert!(!outside.join("sdcard/core.so").exists());
}

#[test]
fn cooperative_cancellation_preserves_completed_work_and_schedules_no_later_steps() {
    let execution_plan = plan(vec![
        wait_step("example.recipe/first", "First", 1),
        wait_step("example.recipe/second", "Second", 1),
        wait_step("example.recipe/third", "Third", 1),
    ]);
    let checks = Cell::new(0usize);
    let mut runner = ExecutorRunner::default();
    let result = runner.run_with_progress_and_cancel(
        &execution_plan,
        |_| {},
        || {
            let current = checks.get();
            checks.set(current + 1);
            current >= 1
        },
    );

    assert!(!result.success);
    assert!(result.cancelled);
    assert_eq!(
        result.steps[0].status,
        crate::executor::StepRunStatus::Executed
    );
    assert_eq!(
        result.steps[1].status,
        crate::executor::StepRunStatus::Cancelled
    );
    assert_eq!(
        result.steps[2].status,
        crate::executor::StepRunStatus::Cancelled
    );
    assert_eq!(runner.adapters().sleep_calls(), &[0.001]);
}

#[test]
fn download_remote_file_filename_output_reaches_the_next_url_parser() {
    let workspace = tempfile::tempdir().expect("executor temp root should be created");
    let (base_url, requests, server) = spawn_executor_http_server(vec![b"first download"]);
    let first = download_remote_file_step(
        "download",
        literal(json!(format!("{base_url}/source.apk"))),
        Vec::new(),
    );
    let second = download_remote_file_step(
        "download-again",
        ExecutionParamValue::Ref {
            ref_value: "steps.download.outputs.filename".to_string(),
        },
        vec!["download".to_string()],
    );
    let execution_plan = plan(vec![first, second]);

    let (actual, _) = run_value(
        &execution_plan,
        sandbox_adapters(
            &workspace.path().join("runtime"),
            &workspace.path().join("cache"),
            &workspace.path().join("device"),
            vec![workspace.path().to_path_buf()],
        ),
    );
    server.join().expect("local HTTP server should finish");

    assert_eq!(requests.load(Ordering::Relaxed), 1);
    let second_message = actual["steps"][1]["message"]
        .as_str()
        .expect("second download should report its URL failure");
    assert!(
        second_message.starts_with("artifact_url_invalid:"),
        "the filename ref should reach URL parsing, got: {actual:#}"
    );
    assert!(
        !second_message.contains("download_remote_file requires url"),
        "the filename ref should resolve to a scalar string before URL parsing: {actual:#}"
    );
}

#[test]
fn download_remote_file_materializes_a_generic_host_path() {
    let workspace = tempfile::tempdir().expect("executor temp root should be created");
    let bytes = b"fixture apk bytes";
    let (base_url, requests, server) = spawn_executor_http_server(vec![bytes]);
    let download = download_remote_file_step(
        "download",
        literal(json!(format!("{base_url}/app.apk"))),
        Vec::new(),
    );

    let (actual, runner) = run_value(
        &plan(vec![download]),
        sandbox_adapters(
            &workspace.path().join("runtime"),
            &workspace.path().join("cache"),
            &workspace.path().join("device"),
            vec![workspace.path().to_path_buf()],
        ),
    );
    server.join().expect("local HTTP server should finish");

    assert_eq!(requests.load(Ordering::Relaxed), 1);
    assert_eq!(actual["success"], true, "{actual:#}");
    let downloaded_path = actual["steps"][0]["outputs"]["local_path"]["value"]
        .as_str()
        .expect("generic download should report its local path");
    let downloaded_path = PathBuf::from(downloaded_path);
    assert!(downloaded_path.is_file(), "{downloaded_path:?}");
    assert_eq!(
        downloaded_path.extension().and_then(|value| value.to_str()),
        Some("apk")
    );
    assert_eq!(
        fs::read(&downloaded_path).expect("downloaded bytes should be readable"),
        bytes
    );
    assert!(runner.adapters().device().commands().is_empty());
}

#[test]
fn app_context_package_mismatch_blocks_install_after_canonical_artifact_resolution() {
    let workspace = tempfile::tempdir().expect("executor temp root should be created");
    let apk = crate::apk_manifest::tests::write_valid_test_apk(&workspace);
    let (base_url, requests, server) = spawn_executor_http_server_with_body(
        fs::read(&apk).expect("fixture APK should be readable"),
    );
    let provenance = crate::planner::ExecutionArtifactAppProvenance {
        app_id: "example-app".to_string(),
        artifact_id: "apk".to_string(),
        kind: "apk".to_string(),
    };
    let execution_plan = app_context_install_plan(
        format!("{base_url}/app.apk"),
        "com.example.expected",
        Some(provenance),
    );

    let (actual, runner) = run_value(
        &execution_plan,
        sandbox_adapters(
            &workspace.path().join("runtime"),
            &workspace.path().join("cache"),
            &workspace.path().join("device"),
            vec![workspace.path().to_path_buf()],
        ),
    );
    server.join().expect("local HTTP server should finish");

    assert_eq!(requests.load(Ordering::Relaxed), 1);
    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"][0]["status"], "executed");
    assert_eq!(actual["steps"][1]["status"], "failed");
    assert!(actual["steps"][1]["message"]
        .as_str()
        .unwrap()
        .starts_with("apk_package_mismatch:"));
    assert!(runner.adapters().device().commands().is_empty());
}

#[test]
fn direct_url_cached_checksum_mismatch_blocks_install_before_device_mutation() {
    let workspace = tempfile::tempdir().expect("executor temp root should be created");
    let url = "https://downloads.example.com/app.apk?channel=stable".to_string();
    let mut execution_plan = app_context_install_plan(
        url.clone(),
        "com.example.expected",
        Some(crate::planner::ExecutionArtifactAppProvenance {
            app_id: "example-app".to_string(),
            artifact_id: "apk".to_string(),
            kind: "apk".to_string(),
        }),
    );
    execution_plan.artifacts[0].source = crate::planner::ExecutionArtifactSource::DirectUrl {
        url: url.clone(),
        sha256: Some("a".repeat(64)),
    };
    let cache_root = workspace.path().join("cache");
    fs::create_dir_all(&cache_root).expect("cache root should be created");
    fs::write(
        cache_root.join(artifact_local_filename(
            &execution_plan.artifacts[0].id,
            &url,
            "default",
        )),
        b"corrupted cached APK",
    )
    .expect("corrupted cache fixture should be written");

    let (actual, runner) = run_value(
        &execution_plan,
        sandbox_adapters(
            &workspace.path().join("runtime"),
            &cache_root,
            &workspace.path().join("device"),
            vec![workspace.path().to_path_buf()],
        ),
    );

    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"][0]["status"], "failed");
    assert!(actual["steps"][0]["message"]
        .as_str()
        .unwrap()
        .starts_with("artifact_sha256_mismatch:"));
    assert_eq!(actual["steps"][1]["status"], "blocked");
    assert!(actual.get("resolved_artifacts").is_none());
    assert!(runner.adapters().device().commands().is_empty());
}

#[test]
fn direct_url_cached_apk_package_mismatch_blocks_install_before_device_mutation() {
    let workspace = tempfile::tempdir().expect("executor temp root should be created");
    let apk = crate::apk_manifest::tests::write_valid_test_apk(&workspace);
    let url = "https://downloads.example.com/app.apk".to_string();
    let mut execution_plan = app_context_install_plan(
        url.clone(),
        "com.example.expected",
        Some(crate::planner::ExecutionArtifactAppProvenance {
            app_id: "example-app".to_string(),
            artifact_id: "apk".to_string(),
            kind: "apk".to_string(),
        }),
    );
    execution_plan.artifacts[0].source = crate::planner::ExecutionArtifactSource::DirectUrl {
        url: url.clone(),
        sha256: None,
    };
    let cache_root = workspace.path().join("cache");
    fs::create_dir_all(&cache_root).expect("cache root should be created");
    fs::copy(
        &apk,
        cache_root.join(artifact_local_filename(
            &execution_plan.artifacts[0].id,
            &url,
            "default",
        )),
    )
    .expect("valid test APK should seed the direct URL cache");

    let (actual, runner) = run_value(
        &execution_plan,
        sandbox_adapters(
            &workspace.path().join("runtime"),
            &cache_root,
            &workspace.path().join("device"),
            vec![workspace.path().to_path_buf()],
        ),
    );

    assert_eq!(actual["success"], false);
    assert_eq!(actual["steps"][0]["status"], "executed");
    assert_eq!(actual["steps"][1]["status"], "failed");
    let failure_message = actual["steps"][1]["message"].as_str().unwrap();
    assert!(
        failure_message.starts_with("apk_package_mismatch:"),
        "unexpected cached direct APK install failure: {failure_message}"
    );
    assert_eq!(actual["resolved_artifacts"][0]["cacheHit"], true);
    assert!(actual["resolved_artifacts"][0]
        .get("redactedFinalUrl")
        .is_none());
    assert!(runner.adapters().device().commands().is_empty());
}

#[test]
fn app_context_install_rejects_missing_apk_provenance_before_device_install() {
    let workspace = tempfile::tempdir().expect("executor temp root should be created");
    let apk = crate::apk_manifest::tests::write_valid_test_apk(&workspace);
    let (base_url, requests, server) = spawn_executor_http_server_with_body(
        fs::read(&apk).expect("fixture APK should be readable"),
    );
    let execution_plan =
        app_context_install_plan(format!("{base_url}/app.apk"), "com.example.qualified", None);

    let (actual, runner) = run_value(
        &execution_plan,
        sandbox_adapters(
            &workspace.path().join("runtime"),
            &workspace.path().join("cache"),
            &workspace.path().join("device"),
            vec![workspace.path().to_path_buf()],
        ),
    );
    server.join().expect("local HTTP server should finish");

    assert_eq!(requests.load(Ordering::Relaxed), 1);
    assert_eq!(actual["success"], false);
    assert_eq!(
        actual["steps"][1]["message"],
        "app_install_artifact_provenance_invalid: Reviewed APK artifact provenance is unavailable."
    );
    assert!(runner.adapters().device().commands().is_empty());
}

#[test]
fn app_context_install_with_matching_package_uses_the_reviewed_package_condition() {
    let workspace = tempfile::tempdir().expect("executor temp root should be created");
    let apk = crate::apk_manifest::tests::write_valid_test_apk(&workspace);
    let (base_url, requests, server) = spawn_executor_http_server_with_body(
        fs::read(&apk).expect("fixture APK should be readable"),
    );
    let provenance = crate::planner::ExecutionArtifactAppProvenance {
        app_id: "example-app".to_string(),
        artifact_id: "apk".to_string(),
        kind: "apk".to_string(),
    };
    let execution_plan = app_context_install_plan(
        format!("{base_url}/app.apk"),
        "com.example.qualified",
        Some(provenance),
    );

    let (actual, runner) = run_value(
        &execution_plan,
        sandbox_adapters(
            &workspace.path().join("runtime"),
            &workspace.path().join("cache"),
            &workspace.path().join("device"),
            vec![workspace.path().to_path_buf()],
        ),
    );
    server.join().expect("local HTTP server should finish");

    assert_eq!(requests.load(Ordering::Relaxed), 1);
    assert_eq!(actual["success"], true, "{actual:#}");
    assert_eq!(actual["steps"][1]["status"], "executed");
    assert!(runner
        .adapters()
        .device()
        .commands()
        .iter()
        .any(|command| command.first().is_some_and(|value| value == "install_apk")));
}
