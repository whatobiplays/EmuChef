use super::*;
use crate::catalog_source::CatalogSnapshot;
use crate::runtime_configuration::{
    plan_configuration, ConfigurationContextRequest, DeviceContextOverride,
    RuntimeCapabilityAvailability,
};
use std::fs;

const CONFIG_RECIPE_ID: &str = "app.retroarch.configure";
const CONFIG_STEP_ID: &str = "app.retroarch.configure/seed_retroarch_cfg";

fn config_create_plan() -> ExecutionPlan {
    let catalog = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../authored");
    let mut explicit_bindings = OrderedMap::new();
    explicit_bindings.insert(
        format!("{CONFIG_RECIPE_ID}/retroarch_cfg_source"),
        json!("managed"),
    );
    plan_configuration(ConfigurationContextRequest {
        catalog: CatalogSnapshot::legacy_local(&catalog).unwrap(),
        configuration_root: None,
        user_configuration: None,
        device_plan: Some("ayaneo.konkr_pocket_fit.base".to_string()),
        selected_recipes: Some(vec![CONFIG_RECIPE_ID.to_string()]),
        explicit_bindings,
        device_context: Some(DeviceContextOverride {
            android_api_level: Some(33),
            ..Default::default()
        }),
        target_device: None,
        runtime_capability_availability: Some(RuntimeCapabilityAvailability {
            root_shell: true,
            app_data_write: true,
            root_shell_route: Some(crate::planner::RootShellRoute::SuCommand),
        }),
    })
    .unwrap()
    .plan
    .unwrap()
}

fn prepare(manager: &ExecutionSessionManager) -> (ExecutionPlan, RootProof<'_>) {
    let (plan, authority, _) = manager
        .prepare_review_plan_with_storage_targets_and_authority(
            config_create_plan(),
            ExecutionMode::DryRun,
            None,
            Vec::new(),
        )
        .unwrap();
    // Observe only the root just created by this fixture's exclusive review,
    // before allowing any other fixture action or filesystem replacement.
    let root = RootProof::capture(manager, &authority.unwrap()).unwrap();
    (plan, root)
}

#[test]
fn dry_run_retention_proof_requires_original_root_and_completed_attempt() {
    let temp = tempfile::tempdir().unwrap();
    let session = manager(temp.path());
    let (plan, root) = prepare(&session);
    assert!(lock(&session.state)
        .pending_execution_review_authorities
        .contains_key(&root.authority));

    let started = root.start(plan).unwrap();
    wait_for_completed_fixture_attempt(&started);
    assert_eq!(
        started.classify(&root.path),
        RetentionProof::OriginalCompletedAttempt
    );
    assert!(root.path.is_dir(), "proof must not change retention");
}

fn wait_for_completed_fixture_attempt(attempt: &AttemptProof<'_, '_>) {
    let session = attempt.root.session;
    let report = wait_for_terminal(session, &attempt.execution_id);
    assert_eq!(report["status"], "succeeded");
    assert_eq!(
        report["recipes"][0]["steps"][0]["outputs"]["configuration_create_report"]["value"]
            ["outcome"],
        "simulated_create_verified"
    );
    // Publication of the terminal report precedes release of the worker slot.
    for _ in 0..100 {
        if lock(&session.state).active_execution_id.is_none() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("the completed fixture attempt still owns the execution slot");
}

// Evidence prototype only. A fixture can bind an admitted execution to a
// freshly observed review root. Production neither retains this binding nor
// has a durable terminal receipt. This is not a reclamation decision.
#[derive(Debug, PartialEq, Eq)]
enum RetentionProof {
    Retain,
    OriginalCompletedAttempt,
}

struct RootProof<'a> {
    session: &'a ExecutionSessionManager,
    path: PathBuf,
    authority: String,
    digest: String,
    // Keeping handles open prevents inode reuse in these serialized fixtures.
    directories: [(PathBuf, fs::File); 3],
}

impl<'a> RootProof<'a> {
    fn capture(session: &'a ExecutionSessionManager, authority: &str) -> Option<Self> {
        let state = session.state.lock().ok()?;
        let review = state.pending_execution_review_authorities.get(authority)?;
        let runtime = session.config.runtime_root.clone();
        let parent = runtime.join("copy-review-preparation");
        let path = review.sandbox_root.as_ref()?.clone();
        if review.mode != ExecutionMode::DryRun || path.parent()? != parent {
            return None;
        }
        let pinned_runtime = pin_directory(runtime)?;
        let pinned_parent = pin_directory(parent)?;
        let pinned_root = pin_directory(path.clone())?;
        Some(Self {
            session,
            path,
            authority: authority.to_string(),
            digest: review.plan_digest.clone(),
            directories: [pinned_runtime, pinned_parent, pinned_root],
        })
    }

    fn original_path(&self, candidate: &Path) -> bool {
        candidate == self.path
            && self.directories.iter().all(|(path, handle)| {
                let handle_identity = handle.metadata().ok().as_ref().and_then(directory_identity);
                handle_identity.is_some()
                    && handle_identity
                        == fs::symlink_metadata(path)
                            .ok()
                            .as_ref()
                            .and_then(directory_identity)
            })
    }

    fn start(&self, plan: ExecutionPlan) -> Result<AttemptProof<'_, 'a>, ApiError> {
        // The harness is the sole caller in the fixture. Do not infer this
        // binding afterward from a filename or the execution number.
        assert!(self.original_path(&self.path));
        let started = self.session.start_with_review_authority(
            plan,
            self.digest.clone(),
            ExecutionMode::DryRun,
            None,
            None,
            Some(self.authority.clone()),
        )?;
        let execution_id = started["execution"]["executionId"].as_str().unwrap();
        Ok(AttemptProof {
            root: self,
            execution_id: execution_id.to_string(),
        })
    }
}

fn pin_directory(path: PathBuf) -> Option<(PathBuf, fs::File)> {
    let before = directory_identity(&fs::symlink_metadata(&path).ok()?)?;
    let handle = fs::File::open(&path).ok()?;
    (directory_identity(&handle.metadata().ok()?)? == before).then_some((path, handle))
}

fn directory_identity(metadata: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    metadata.is_dir().then(|| (metadata.dev(), metadata.ino()))
}

struct AttemptProof<'root, 'session> {
    root: &'root RootProof<'session>,
    execution_id: String,
}

impl AttemptProof<'_, '_> {
    fn classify(&self, candidate: &Path) -> RetentionProof {
        let Ok(state) = self.root.session.state.lock() else {
            return RetentionProof::Retain;
        };
        let id = &self.execution_id;
        let review_still_holds_root = state
            .pending_execution_review_authorities
            .values()
            .any(|review| review.sandbox_root.as_deref() == Some(candidate));
        if state.active_execution_id.as_ref() == Some(id)
            || review_still_holds_root
            || !self.root.original_path(candidate)
        {
            return RetentionProof::Retain;
        }
        let Some(record) = state.records.get(id) else {
            return RetentionProof::Retain;
        };
        let report = &record.report;
        if report.execution_id == *id
            && report.plan_digest == self.root.digest
            && report.mode == ExecutionMode::DryRun
            && report.simulated
            && report.verification_scope == "simulated_only"
            && report.status == ExecutionStatus::Succeeded
            && report.errors.is_empty()
            && report.finished_at.is_some()
            && has_verified_config_create_receipt(report)
            && record.events.last().is_some_and(|event| {
                event.execution_id == *id
                    && event.event_type == "execution_completed"
                    && event.status.as_deref() == Some("succeeded")
                    && event.sequence == report.latest_sequence
            })
        {
            RetentionProof::OriginalCompletedAttempt
        } else {
            RetentionProof::Retain
        }
    }
}

fn has_verified_config_create_receipt(report: &ExecutionReport) -> bool {
    let mut steps = report
        .recipes
        .iter()
        .filter(|recipe| recipe.recipe_id == CONFIG_RECIPE_ID)
        .flat_map(|recipe| recipe.steps.iter())
        .filter(|step| step.step_id == CONFIG_STEP_ID);
    let Some(step) = steps.next() else {
        return false;
    };
    step.recipe_id == CONFIG_RECIPE_ID
        && step.status == StepExecutionStatus::Succeeded
        && steps.next().is_none()
        && step
            .outputs
            .get("configuration_create_report")
            .is_some_and(|receipt| {
                let data = &receipt.value;
                data["operation"] == "create"
                    && data["outcome"] == "simulated_create_verified"
                    && data["verificationScope"] == "dry_run_sandbox"
                    && data["verified"] == true
                    && data["simulated"] == true
                    && data["appliedToDevice"] == false
            })
}

#[test]
fn a_new_manager_cannot_admit_roots_owned_by_another_manager() {
    let temp = tempfile::tempdir().unwrap();
    let session = manager(temp.path());
    let (_, first) = prepare(&session);
    let (_, second) = prepare(&session);
    assert_ne!(first.path, second.path);

    // The original manager is still live. A separate manager cannot infer
    // ownership from paths on disk, even if given the original authority IDs.
    let other = manager(temp.path());
    assert!(RootProof::capture(&other, &first.authority).is_none());
    assert!(RootProof::capture(&other, &second.authority).is_none());
    assert!(first.path.is_dir() && second.path.is_dir());
}

#[test]
fn completed_attempt_does_not_establish_ownership_of_replaced_or_other_roots() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let session = manager(temp.path());
    let (plan, root) = prepare(&session);
    let attempt = root.start(plan).unwrap();
    wait_for_completed_fixture_attempt(&attempt);
    let parent = root.path.parent().unwrap();

    let foreign = parent.join("unbound-review");
    fs::create_dir(&foreign).unwrap();
    assert_eq!(attempt.classify(&foreign), RetentionProof::Retain);

    let moved = parent.join("moved-original");
    fs::rename(&root.path, &moved).unwrap();
    assert_eq!(attempt.classify(&root.path), RetentionProof::Retain);
    fs::create_dir(&root.path).unwrap();
    assert_eq!(attempt.classify(&root.path), RetentionProof::Retain);
    fs::rename(&root.path, parent.join("replacement")).unwrap();
    symlink(&moved, &root.path).unwrap();
    assert_eq!(attempt.classify(&root.path), RetentionProof::Retain);

    // Even moving the original child back under a new parent must not restore
    // the proof. The leaf inode alone is not sufficient.
    let old_parent = parent.with_extension("original");
    fs::rename(parent, &old_parent).unwrap();
    fs::create_dir(parent).unwrap();
    fs::rename(old_parent.join("moved-original"), &root.path).unwrap();
    assert_eq!(attempt.classify(&root.path), RetentionProof::Retain);
    assert!(root.path.is_dir() && old_parent.is_dir());
}

#[test]
fn completed_attempt_is_retained_when_lifecycle_evidence_is_missing_or_conflicting() {
    let temp = tempfile::tempdir().unwrap();
    let session = manager(temp.path());
    let (plan, root) = prepare(&session);
    let attempt = root.start(plan).unwrap();
    wait_for_completed_fixture_attempt(&attempt);
    let id = &attempt.execution_id;
    let authority = &root.authority;

    // Drive only the fixture state after the worker has fully released it.
    lock(&session.state).active_execution_id = Some(id.clone());
    assert_eq!(attempt.classify(&root.path), RetentionProof::Retain);
    lock(&session.state).active_execution_id = None;

    lock(&session.state)
        .pending_execution_review_authorities
        .insert(
            authority.clone(),
            PreparedExecutionReviewAuthority {
                plan_digest: root.digest.clone(),
                mode: ExecutionMode::DryRun,
                target: None,
                sandbox_root: Some(root.path.clone()),
                restricted_runtime_generation: None,
            },
        );
    assert_eq!(attempt.classify(&root.path), RetentionProof::Retain);
    lock(&session.state)
        .pending_execution_review_authorities
        .remove(authority);

    let mut actual = lock(&session.state).records.remove(id).unwrap();
    assert_eq!(attempt.classify(&root.path), RetentionProof::Retain);
    let final_report = actual.report.clone();
    let mut missing_finished_at = final_report.clone();
    missing_finished_at.finished_at = None;
    let mut foreign_attempt = final_report.clone();
    foreign_attempt.execution_id = "another-attempt".to_string();
    let mut stale_digest = final_report.clone();
    stale_digest.plan_digest = "former-review".to_string();
    let mut uncertain = final_report.clone();
    uncertain.status = ExecutionStatus::Failed;
    for report in [
        missing_finished_at,
        foreign_attempt,
        stale_digest,
        uncertain,
    ] {
        actual.report = report;
        lock(&session.state).records.insert(id.clone(), actual);
        assert_eq!(attempt.classify(&root.path), RetentionProof::Retain);
        actual = lock(&session.state).records.remove(id).unwrap();
    }

    actual.report = final_report;
    let terminal_event = actual.events.pop().unwrap();
    lock(&session.state).records.insert(id.clone(), actual);
    assert_eq!(attempt.classify(&root.path), RetentionProof::Retain);
    let mut actual = lock(&session.state).records.remove(id).unwrap();
    actual.events.push(terminal_event);
    lock(&session.state).records.insert(id.clone(), actual);
    assert_eq!(
        attempt.classify(&root.path),
        RetentionProof::OriginalCompletedAttempt
    );
    assert!(root.path.is_dir());
}

#[test]
fn completed_attempt_requires_the_verified_configuration_create_receipt() {
    let temp = tempfile::tempdir().unwrap();
    let session = manager(temp.path());
    let (plan, root) = prepare(&session);
    let attempt = root.start(plan).unwrap();
    wait_for_completed_fixture_attempt(&attempt);

    let edit_step = |edit: &dyn Fn(&mut ExecutionStepReport)| {
        let mut state = lock(&session.state);
        let record = state.records.get_mut(&attempt.execution_id).unwrap();
        edit(&mut record.report.recipes[0].steps[0]);
    };
    let original = lock(&session.state).records[&attempt.execution_id]
        .report
        .recipes[0]
        .steps[0]
        .clone();
    edit_step(&|step| {
        step.outputs.shift_remove("configuration_create_report");
    });
    assert_eq!(attempt.classify(&root.path), RetentionProof::Retain);

    edit_step(&|step| {
        *step = original.clone();
        step.outputs
            .get_mut("configuration_create_report")
            .unwrap()
            .value["outcome"] = json!("simulated_create_unverified");
    });
    assert_eq!(attempt.classify(&root.path), RetentionProof::Retain);

    edit_step(&|step| {
        *step = original.clone();
        step.step_id = "unrelated-step".to_string();
    });
    assert_eq!(attempt.classify(&root.path), RetentionProof::Retain);

    edit_step(&|step| *step = original.clone());
    assert_eq!(
        attempt.classify(&root.path),
        RetentionProof::OriginalCompletedAttempt
    );
}
