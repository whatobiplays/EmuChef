use std::{
    collections::BTreeMap,
    io::{BufRead, Cursor, IsTerminal, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{
    adb_protocol::SelectedTransport,
    adb_server::DirectAdbServer,
    reviewed::{CompletionEvidence, ExecutionResult, VerifiedRomTerminal},
    safety_state::{
        OperationObligation, RemoteArtifactCleanup, RomOperationDescriptor, RomPhase, SafetyState,
        SettledOutcome,
    },
    CancellationToken, Engine, EngineError,
};
use crate::executor::copy_commit::{CopyEntryKind, ReviewedSourceTree};
use crate::{catalog_source::CatalogSnapshot, device_probe::DetectedDeviceFacts};

const MAX_REQUEST_BYTES: u64 = 64 * 1024;
const MAX_DESTINATION_MANIFEST_BYTES: usize = 16 * 1024 * 1024;
const DEVICE_PROPERTY_COMMAND: &str = "printf 'SERIAL=%s\\nFINGERPRINT=%s\\nMANUFACTURER=%s\\nBRAND=%s\\nMODEL=%s\\nPRODUCT=%s\\nDEVICE=%s\\nBOARD=%s\\nHARDWARE=%s\\nABIS=%s\\nRELEASE=%s\\nSDK=%s\\n' \"$(getprop ro.serialno)\" \"$(getprop ro.build.fingerprint)\" \"$(getprop ro.product.manufacturer)\" \"$(getprop ro.product.brand)\" \"$(getprop ro.product.model)\" \"$(getprop ro.product.name)\" \"$(getprop ro.product.device)\" \"$(getprop ro.product.board)\" \"$(getprop ro.hardware)\" \"$(getprop ro.product.cpu.abilist)\" \"$(getprop ro.build.version.release)\" \"$(getprop ro.build.version.sdk)\"";

#[cfg(test)]
#[path = "rom_cli_test_server.rs"]
mod cli_test_server;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum RomOperation {
    Add,
    Update,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RomRequest {
    schema_version: u8,
    operation: RomOperation,
    source: PathBuf,
    serial: String,
    profile_id: String,
    setup_location: SetupLocationRequest,
    adb_path: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SetupLocationRequest {
    id: String,
    name: String,
    volume_kind: VolumeKind,
    relative_path: PathBuf,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
enum VolumeKind {
    InternalShared,
    Removable,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct ReviewedSourceEntry {
    relative_path: String,
    kind: CopyEntryKind,
    sha256: Option<String>,
    length: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
enum DestinationEntryState {
    Absent,
    Directory {
        identity: String,
    },
    File {
        identity: String,
        length: u64,
        sha256: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct ReviewedDestinationEntry {
    relative_path: String,
    kind: CopyEntryKind,
    state: DestinationEntryState,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct ReviewSnapshot {
    operation_id: String,
    operation: RomOperation,
    source_root: String,
    source_manifest_digest: String,
    source_entries: Vec<ReviewedSourceEntry>,
    source_bytes: u64,
    profile_id: String,
    profile_name: String,
    serial: String,
    transport_id: u64,
    device_facts: DetectedDeviceFacts,
    server_identity_digest: String,
    selected_root: String,
    selected_root_identity: String,
    setup_location: SetupLocationRequest,
    destination: String,
    destination_entries: Vec<ReviewedDestinationEntry>,
    destination_manifest: Vec<ReviewedDestinationEntry>,
}

/// Retains the read-only identities needed to recheck one ROM review.
pub(super) struct RomEffect {
    request: RomRequest,
    source: ReviewedSourceTree,
    server: DirectAdbServer,
    snapshot: ReviewSnapshot,
}

#[derive(Debug, Default)]
struct RomCliOptions {
    request: Option<PathBuf>,
    operation_id: Option<String>,
    review_only: bool,
    approved_review: Option<String>,
    evidence_path: Option<PathBuf>,
}

pub(super) fn run_cli(args: &[String]) -> crate::ProcessOutput {
    run_cli_with_operation_id(args, next_operation_id)
}

/// Runs the same CLI path with a stable identifier in subprocess tests.
#[cfg(test)]
pub(super) fn run_cli_with_test_operation_id(
    args: &[String],
    operation_id: &str,
) -> crate::ProcessOutput {
    run_cli_with_operation_id(args, || Ok(operation_id.to_owned()))
}

fn run_cli_with_operation_id(
    args: &[String],
    operation_id: impl FnOnce() -> Result<String, String>,
) -> crate::ProcessOutput {
    let error = |message: String, exit_code| crate::ProcessOutput {
        exit_code,
        stdout: String::new(),
        stderr: format!("{message}\n"),
    };
    if args.first().map(String::as_str) != Some("rom") {
        return error(engine_usage().to_owned(), 2);
    }
    let Some(command) = args.get(1).map(String::as_str) else {
        return error(rom_usage().to_owned(), 2);
    };
    if command == "inspect" {
        return run_inspect(&args[2..]);
    }
    if command == "reconcile" {
        return run_reconcile(&args[2..]);
    }
    let operation = match command {
        "add" => RomOperation::Add,
        "update" => RomOperation::Update,
        _ => return error(rom_usage().to_owned(), 2),
    };
    let options = match parse_cli_options(&args[2..]) {
        Ok(options) => options,
        Err(message) => return error(message, 2),
    };
    if options.operation_id.is_some() {
        return error(
            "--operation-id is only valid with inspect or reconcile".to_owned(),
            2,
        );
    }
    let Some(request_path) = options.request else {
        return error("emuchef engine rom: --request is required".to_owned(), 2);
    };
    let request = match read_request(&request_path, operation) {
        Ok(request) => request,
        Err(message) => {
            return error(
                format!("emuchef engine rom {command}: invalid request: {message}"),
                2,
            );
        }
    };
    let source = match crate::executor::copy_commit::ReviewedSourceTree::open(&request.source) {
        Ok(source) => source,
        Err(message) => {
            return error(
                format!("emuchef engine rom {command}: invalid source: {message}"),
                2,
            );
        }
    };
    let operation_id = match operation_id() {
        Ok(operation_id) => operation_id,
        Err(message) => return error(format!("emuchef engine rom {command}: {message}"), 2),
    };
    let effect = match RomEffect::prepare_for_operation(request, source, operation_id) {
        Ok(effect) => effect,
        Err(message) => {
            return error(format!("emuchef engine rom {command}: {message}"), 2);
        }
    };
    let mut engine = match Engine::open() {
        Ok(engine) => engine,
        Err(engine_error) => {
            return error(
                format!("cannot start Engine invocation: {engine_error:?}"),
                2,
            )
        }
    };
    let review = match engine.review_effect(super::reviewed::Effect::Rom(effect)) {
        Ok(review) => review,
        Err(review_error) => return error(format!("ROM review failed: {review_error:?}"), 2),
    };
    let review_document = review.document().clone();
    let review_digest = review.digest().to_owned();
    let review_json = match serde_json::to_string_pretty(&review_document) {
        Ok(json) => format!("{json}\n"),
        Err(format_error) => return error(format!("cannot format ROM review: {format_error}"), 2),
    };
    if options.review_only {
        return crate::ProcessOutput {
            exit_code: 0,
            stdout: review_json,
            stderr: String::new(),
        };
    }
    if review_document
        .get("mutationEligible")
        .and_then(Value::as_bool)
        != Some(true)
    {
        let reason = review_document
            .get("mutationIneligibilityReason")
            .and_then(Value::as_str)
            .unwrap_or("ROM mutation is not eligible on this host")
            .to_owned();
        return crate::ProcessOutput {
            exit_code: 1,
            stdout: review_json,
            stderr: format!("{reason}\n"),
        };
    }
    if let Err(message) = confirm_review(&review, options.approved_review.as_deref()) {
        return error(message, 2);
    }
    let mut consent = match engine.consent_to(review) {
        Ok(consent) => consent,
        Err(consent_error) => return error(format!("ROM consent failed: {consent_error:?}"), 2),
    };
    let finished = match engine.admit_reviewed(&mut consent) {
        Ok(finished) => finished,
        Err(admission_error) => {
            return error(
                format!("ROM operation could not be admitted or settled: {admission_error:?}"),
                1,
            )
        }
    };
    let export_error = options
        .evidence_path
        .as_deref()
        .and_then(|path| engine.export_qualification_evidence(&finished, path).err());
    let result = serde_json::json!({
        "schemaVersion": 1,
        "reviewDigest": review_digest,
        "outcome": finished.outcome(),
        "operation": finished.operation(),
        "evidenceExported": options.evidence_path.is_some() && export_error.is_none(),
    });
    let stdout = serde_json::to_string_pretty(&result)
        .map(|json| format!("{json}\n"))
        .unwrap_or_else(|_| "{\"outcome\":\"unresolved\"}\n".to_owned());
    if let Some(export_error) = export_error {
        return crate::ProcessOutput {
            exit_code: 1,
            stdout,
            stderr: format!("operation settled, but evidence export failed: {export_error}\n"),
        };
    }
    crate::ProcessOutput {
        exit_code: if finished.outcome() == super::reviewed::ExecutionResult::Settled {
            0
        } else {
            1
        },
        stdout,
        stderr: String::new(),
    }
}

fn run_inspect(args: &[String]) -> crate::ProcessOutput {
    let error = |message: String, exit_code| crate::ProcessOutput {
        exit_code,
        stdout: String::new(),
        stderr: format!("{message}\n"),
    };
    let options = match parse_cli_options(args) {
        Ok(options) => options,
        Err(message) => return error(message, 2),
    };
    if options.request.is_some()
        || options.approved_review.is_some()
        || options.evidence_path.is_some()
        || options.review_only
    {
        return error("inspect accepts only --operation-id".to_owned(), 2);
    }
    let Some(operation_id) = options.operation_id else {
        return error("inspect requires --operation-id".to_owned(), 2);
    };
    let engine = match Engine::open() {
        Ok(engine) => engine,
        Err(engine_error) => {
            return error(
                format!("cannot start Engine invocation: {engine_error:?}"),
                2,
            )
        }
    };
    let inspection = match engine.inspect_rom_operation(&operation_id) {
        Ok(inspection) => inspection,
        Err(engine_error) => {
            return error(format!("cannot inspect ROM operation: {engine_error:?}"), 1)
        }
    };
    json_output(inspection, 0)
}

fn run_reconcile(args: &[String]) -> crate::ProcessOutput {
    let error = |message: String, exit_code| crate::ProcessOutput {
        exit_code,
        stdout: String::new(),
        stderr: format!("{message}\n"),
    };
    let options = match parse_cli_options(args) {
        Ok(options) => options,
        Err(message) => return error(message, 2),
    };
    if options.approved_review.is_some() || options.evidence_path.is_some() || options.review_only {
        return error(
            "reconcile is read-only and does not accept mutation options".to_owned(),
            2,
        );
    }
    let Some(operation_id) = options.operation_id else {
        return error("reconcile requires --operation-id".to_owned(), 2);
    };
    let Some(request_path) = options.request else {
        return error("reconcile requires --request".to_owned(), 2);
    };
    let request = match read_request_for_reconcile(&request_path) {
        Ok(request) => request,
        Err(message) => return error(format!("invalid reconciliation request: {message}"), 2),
    };
    let source = match ReviewedSourceTree::open(&request.source) {
        Ok(source) => source,
        Err(message) => return error(format!("invalid reconciliation source: {message}"), 2),
    };
    let engine = match Engine::open() {
        Ok(engine) => engine,
        Err(engine_error) => {
            return error(
                format!("cannot start Engine invocation: {engine_error:?}"),
                2,
            )
        }
    };
    let local_inspection = match engine.inspect_rom_operation(&operation_id) {
        Ok(inspection) => inspection,
        Err(engine_error) => {
            return error(format!("cannot inspect ROM operation: {engine_error:?}"), 1)
        }
    };
    let stored_obligation =
        match serde_json::from_value::<OperationObligation>(local_inspection["obligation"].clone())
        {
            Ok(obligation) => obligation,
            Err(parse_error) => {
                return error(
                    format!("stored ROM obligation is malformed: {parse_error}"),
                    1,
                )
            }
        };
    let effect = match RomEffect::prepare_for_operation(request, source, operation_id) {
        Ok(effect) => effect,
        Err(message) => return error(format!("cannot inspect current ROM target: {message}"), 1),
    };
    let report = match effect.reconcile(&stored_obligation, local_inspection) {
        Ok(report) => report,
        Err(message) => {
            return error(
                format!("ROM reconciliation could not be completed: {message}"),
                1,
            )
        }
    };
    let exit_code = if report["reconciliationIdentityMatches"] == true {
        0
    } else {
        1
    };
    json_output(report, exit_code)
}

fn json_output(value: Value, exit_code: i32) -> crate::ProcessOutput {
    match serde_json::to_string_pretty(&value) {
        Ok(json) => crate::ProcessOutput {
            exit_code,
            stdout: format!("{json}\n"),
            stderr: String::new(),
        },
        Err(error) => crate::ProcessOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("cannot format ROM result: {error}\n"),
        },
    }
}

fn confirm_review(
    review: &super::reviewed::Review,
    approved_digest: Option<&str>,
) -> Result<(), String> {
    if let Some(approved_digest) = approved_digest {
        if !is_sha256(approved_digest) || approved_digest != review.digest() {
            return Err("--approve-review must exactly match the current review digest".to_owned());
        }
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        return Err("noninteractive ROM mutation requires --approve-review DIGEST".to_owned());
    }
    let mut stderr = std::io::stderr().lock();
    let document = serde_json::to_vec_pretty(review.document())
        .map_err(|error| format!("cannot format ROM review: {error}"))?;
    stderr
        .write_all(&document)
        .and_then(|_| stderr.write_all(b"\nType this exact review digest to consent: "))
        .and_then(|_| stderr.flush())
        .map_err(|error| format!("cannot display ROM review before consent: {error}"))?;
    let mut response = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut response)
        .map_err(|error| format!("cannot read ROM consent: {error}"))?;
    while response.ends_with(['\r', '\n']) {
        response.pop();
    }
    if response != review.digest() {
        return Err("typed ROM consent did not match the current review digest".to_owned());
    }
    Ok(())
}

impl RomEffect {
    fn prepare(request: RomRequest, source: ReviewedSourceTree) -> Result<Self, String> {
        Self::prepare_for_operation(request, source, next_operation_id()?)
    }

    fn prepare_for_operation(
        request: RomRequest,
        source: ReviewedSourceTree,
        operation_id: String,
    ) -> Result<Self, String> {
        let server = DirectAdbServer::connect(request.adb_path.as_deref())
            .map_err(|error| format!("cannot use pinned ADB server: {error}"))?;
        let transport = server
            .select_transport_for_serial(&request.serial)
            .map_err(|error| format!("selected transport is unavailable: {error}"))?;
        let device_facts = inspect_device(&server, &transport)?;
        let profile_name = require_profile_match(&request.profile_id, &device_facts)?;
        let destination = resolve_destination(&request.setup_location)?;
        let selected_root = "/storage/emulated/0".to_owned();
        let selected_root_identity = inspect_selected_root(&server, &transport)?;
        let source_entries = collect_source_entries(&source)?;
        let source_bytes = total_source_bytes(&source_entries)?;
        let source_manifest_digest = digest_json(&source_entries)?;
        let destination_manifest = inspect_destination_manifest(
            &server,
            &transport,
            &selected_root,
            &request.setup_location,
        )?;
        let destination_entries = inspect_destination_entries(
            &request.setup_location,
            &source_entries,
            &destination_manifest,
        )?;
        let snapshot = ReviewSnapshot {
            operation_id,
            operation: request.operation,
            source_root: source.root().to_string_lossy().into_owned(),
            source_manifest_digest,
            source_entries,
            source_bytes,
            profile_id: request.profile_id.clone(),
            profile_name,
            serial: transport.serial,
            transport_id: transport.transport_id,
            device_facts,
            server_identity_digest: server.identity_digest(),
            selected_root,
            selected_root_identity,
            setup_location: request.setup_location.clone(),
            destination,
            destination_entries,
            destination_manifest,
        };
        source.revalidate()?;
        Ok(Self {
            request,
            source,
            server,
            snapshot,
        })
    }

    pub(super) fn review_document(
        &self,
        _obligation: &OperationObligation,
    ) -> Result<Value, String> {
        let digest = digest_json(&self.snapshot)?;
        let mutation_ineligibility_reason = self.mutation_ineligibility_reason();
        Ok(serde_json::json!({
            "schemaVersion": 1,
            "reviewSnapshotSha256": digest,
            "operationId": self.snapshot.operation_id,
            "operation": operation_name(self.snapshot.operation),
            "semantics": "A = B union S; source files win and destination-only entries remain",
            "profile": {
                "id": self.snapshot.profile_id,
                "name": self.snapshot.profile_name,
            },
            "source": {
                "root": self.snapshot.source_root,
                "manifestSha256": self.snapshot.source_manifest_digest,
                "entryCount": self.snapshot.source_entries.len(),
                "fileCount": self.snapshot.source_entries.iter().filter(|entry| entry.kind == CopyEntryKind::File).count(),
                "bytes": self.snapshot.source_bytes,
                "entries": self.snapshot.source_entries,
            },
            "setupLocation": self.snapshot.setup_location,
            "destination": {
                "path": self.snapshot.destination,
                "reviewedEntries": self.snapshot.destination_entries,
            "baselineManifest": self.snapshot.destination_manifest,
                "destinationOnlyEntries": "retained",
            },
            "device": {
                "serial": self.snapshot.serial,
                "transportId": self.snapshot.transport_id,
                "facts": self.snapshot.device_facts,
                "adbServerIdentitySha256": self.snapshot.server_identity_digest,
                "selectedRootIdentity": self.snapshot.selected_root_identity,
            },
            "mutationEligible": mutation_ineligibility_reason.is_none(),
            "mutationIneligibilityReason": mutation_ineligibility_reason,
        }))
    }

    pub(super) fn observe_identity(&self) -> Result<OperationObligation, EngineError> {
        self.revalidate().map_err(EngineError::review)?;
        let stable_device_identity_digest = digest_json(&serde_json::json!({
            "adbServerIdentitySha256": self.snapshot.server_identity_digest,
            "deviceFacts": self.snapshot.device_facts,
            "transportId": self.snapshot.transport_id,
            "selectedRoot": self.snapshot.selected_root,
            "selectedRootIdentity": self.snapshot.selected_root_identity,
            "profileId": self.snapshot.profile_id,
            "setupLocation": self.snapshot.setup_location,
        }))
        .map_err(EngineError::review)?;
        let target_identity_digest = digest_json(&serde_json::json!({
            "adbServerIdentitySha256": self.snapshot.server_identity_digest,
            "deviceFacts": self.snapshot.device_facts,
            "transportId": self.snapshot.transport_id,
            "selectedRoot": self.snapshot.selected_root,
            "selectedRootIdentity": self.snapshot.selected_root_identity,
            "profileId": self.snapshot.profile_id,
            "setupLocation": self.snapshot.setup_location,
            "destinationEntries": self.snapshot.destination_entries,
        "destinationManifest": self.snapshot.destination_manifest,
        }))
        .map_err(EngineError::review)?;
        let descriptor = RomOperationDescriptor::new(
            operation_name(self.snapshot.operation),
            self.snapshot.profile_id.clone(),
            self.snapshot.source_root.clone(),
            self.snapshot.source_manifest_digest.clone(),
            self.snapshot.destination.clone(),
            target_identity_digest,
            stable_device_identity_digest,
            self.snapshot.transport_id,
        )
        .map_err(|error| EngineError::review(format!("invalid ROM obligation: {error:?}")))?;
        OperationObligation::new_rom(self.snapshot.operation_id.clone(), descriptor)
            .map_err(|error| EngineError::review(format!("invalid ROM obligation: {error:?}")))
    }

    pub(super) fn mutation_ineligibility_reason(&self) -> Option<String> {
        if cfg!(target_os = "windows") {
            return Some(
                "Windows ROM mutation remains disabled until native qualification passes"
                    .to_owned(),
            );
        }
        if !cfg!(any(target_os = "macos", target_os = "linux")) {
            return Some(
                "ROM mutation is enabled only for native macOS and Linux builds".to_owned(),
            );
        }
        if !self
            .snapshot
            .source_entries
            .iter()
            .any(|entry| entry.kind == CopyEntryKind::File)
        {
            return Some("the reviewed ROM source contains no regular files".to_owned());
        }
        let Some(abi) = self.snapshot.device_facts.abis.first() else {
            return Some("the connected device did not report supported ABI".to_owned());
        };
        #[cfg(all(feature = "real-execution", feature = "android-copy-commit-helper"))]
        if crate::qualification_build::verified_android_helper(abi).is_none() {
            return Some(
                "this build has no verified Android mutation helper for the selected ABI"
                    .to_owned(),
            );
        }
        #[cfg(not(all(feature = "real-execution", feature = "android-copy-commit-helper")))]
        {
            let _ = abi;
            return Some("this build does not embed a verified Android mutation helper".to_owned());
        }
        None
    }

    pub(super) fn execute(
        self,
        obligation: &OperationObligation,
        cancellation: &CancellationToken,
        safety: &SafetyState,
    ) -> (ExecutionResult, Option<CompletionEvidence>) {
        if cancellation.is_requested() {
            return self.not_dispatched(obligation);
        }
        if self.mutation_ineligibility_reason().is_some() {
            return (ExecutionResult::Unresolved, None);
        }
        match self.execute_rom(obligation, safety) {
            Ok(proof) => (
                ExecutionResult::Settled,
                Some(CompletionEvidence::Rom(proof)),
            ),
            Err(_failure) => (ExecutionResult::Unresolved, None),
        }
    }

    /// Applies the reviewed tree after durable admission and settles only verified completion.
    fn execute_rom(
        &self,
        obligation: &OperationObligation,
        safety: &SafetyState,
    ) -> Result<VerifiedRomTerminal, String> {
        if cfg!(target_os = "windows") {
            return Err("Windows ROM mutation is disabled pending native qualification".to_owned());
        }
        self.revalidate()?;
        let abi = self
            .snapshot
            .device_facts
            .abis
            .first()
            .ok_or_else(|| "the selected device did not report an ABI".to_owned())?;
        let helper = embedded_android_helper(abi)?;
        let helper_digest = hex::encode(Sha256::digest(helper));
        let operation_id = &self.snapshot.operation_id;
        let bootstrap_id = format!("{operation_id}-bootstrap");
        let remote_root = format!("/data/local/tmp/emuchef-rom-{operation_id}");
        let helper_path = format!("{remote_root}/copy-commit");
        let stage_root = format!("{remote_root}/journal");

        append_rom_phase(
            safety,
            obligation,
            RomPhase::BootstrapStarted,
            &serde_json::json!({
                "helperSha256": &helper_digest,
                "remoteRoot": &remote_root,
                "transportId": self.snapshot.transport_id,
            }),
        )?;
        let bootstrap_command =
            bootstrap_command(&remote_root, &helper_path, &stage_root, &bootstrap_id);
        let mut helper_payload = Cursor::new(helper);
        let bootstrap = self
            .server
            .shell_v2_authorized_with_payload(
                self.snapshot.transport_id,
                &bootstrap_command,
                &bootstrap_id,
                1024,
                1024,
                &mut helper_payload,
                helper.len() as u64,
            )
            .map_err(|error| format!("Android helper bootstrap failed: {error}"))?;
        if bootstrap.exit_code != 0 || !bootstrap.stderr.is_empty() {
            return Err("Android helper bootstrap failed".to_owned());
        }
        let remote_root_identity = parse_bootstrap_ack(&bootstrap.stdout, &bootstrap_id)?;
        append_rom_phase(
            safety,
            obligation,
            RomPhase::HelperReady,
            &serde_json::json!({
                "helperSha256": &helper_digest,
                "remoteRootIdentity": &remote_root_identity,
                "stdoutSha256": hex::encode(Sha256::digest(&bootstrap.stdout)),
            }),
        )?;

        self.revalidate()?;
        append_rom_phase(
            safety,
            obligation,
            RomPhase::TransactionStarted,
            &serde_json::json!({
                "operationId": operation_id,
                "sourceManifestSha256": self.snapshot.source_manifest_digest,
            }),
        )?;

        let mut helper_terminals = Vec::new();
        for (index, (source, destination)) in self
            .snapshot
            .source_entries
            .iter()
            .zip(&self.snapshot.destination_entries)
            .enumerate()
        {
            if source.kind != CopyEntryKind::File {
                continue;
            }
            let expected_digest = source
                .sha256
                .as_deref()
                .ok_or_else(|| "reviewed ROM file has no content digest".to_owned())?;
            let expected_length = source
                .length
                .ok_or_else(|| "reviewed ROM file has no content length".to_owned())?;
            let expected_precondition = destination_precondition(&destination.state)?;
            let helper_operation_id = format!("{operation_id}-f{index:06}");
            let command = helper_publish_stream_command(
                &helper_path,
                &self.snapshot.selected_root,
                &self.snapshot.selected_root_identity,
                &stage_root,
                &destination.relative_path,
                &expected_precondition,
                expected_digest,
                &helper_operation_id,
                expected_length,
            );
            let mut source_file = self.source.open_file(&source.relative_path)?;
            let output = self
                .server
                .shell_v2_authorized_with_payload(
                    self.snapshot.transport_id,
                    &command,
                    &helper_operation_id,
                    2048,
                    1024,
                    &mut source_file,
                    expected_length,
                )
                .map_err(|error| format!("ROM file helper failed: {error}"))?;
            let expected_output = format!(
                "READY {helper_operation_id}\nAPPLIED {expected_digest} {expected_length}\n"
            );
            if output.exit_code != 0
                || !output.stderr.is_empty()
                || output.stdout != expected_output.as_bytes()
            {
                return Err(format!(
                    "ROM helper did not acknowledge the reviewed file {}",
                    source.relative_path
                ));
            }
            helper_terminals.push(serde_json::json!({
                "operationId": helper_operation_id,
                "path": destination.relative_path,
                "sha256": expected_digest,
                "length": expected_length,
                "stdoutSha256": hex::encode(Sha256::digest(&output.stdout)),
            }));
        }

        let mut directories = self
            .snapshot
            .source_entries
            .iter()
            .zip(&self.snapshot.destination_entries)
            .filter(|(source, _)| source.kind == CopyEntryKind::Directory)
            .collect::<Vec<_>>();
        directories.sort_by_key(|(_, destination)| {
            (
                destination.relative_path.matches('/').count(),
                destination.relative_path.clone(),
            )
        });
        let transport = SelectedTransport {
            serial: self.snapshot.serial.clone(),
            transport_id: self.snapshot.transport_id,
        };
        for (index, (source, destination)) in directories.into_iter().enumerate() {
            let file_descendant = self.snapshot.destination_entries.iter().any(|entry| {
                entry.kind == CopyEntryKind::File
                    && entry
                        .relative_path
                        .strip_prefix(&destination.relative_path)
                        .is_some_and(|suffix| suffix.starts_with('/'))
            });
            let current = inspect_destination_entry(
                &self.server,
                &transport,
                &self.snapshot.selected_root,
                &destination.relative_path,
            )?;
            match (&destination.state, current, file_descendant) {
                (
                    DestinationEntryState::Directory { identity },
                    DestinationEntryState::Directory { identity: current },
                    _,
                ) if identity == &current => continue,
                (DestinationEntryState::Absent, DestinationEntryState::Directory { .. }, true) => {
                    continue;
                }
                (DestinationEntryState::Absent, DestinationEntryState::Absent, false) => {}
                _ => {
                    return Err(format!(
                        "reviewed ROM directory changed: {}",
                        source.relative_path
                    ));
                }
            }
            let helper_operation_id = format!("{operation_id}-d{index:06}");
            let command = helper_publish_directory_command(
                &helper_path,
                &self.snapshot.selected_root,
                &self.snapshot.selected_root_identity,
                &stage_root,
                &destination.relative_path,
                &helper_operation_id,
            );
            let output = self
                .server
                .shell_v2_authorized(
                    self.snapshot.transport_id,
                    &command,
                    &helper_operation_id,
                    1024,
                    1024,
                )
                .map_err(|error| format!("ROM directory helper failed: {error}"))?;
            let expected_output =
                format!("READY {helper_operation_id}\nDIRECTORY_CREATED {helper_operation_id}\n");
            if output.exit_code != 0
                || !output.stderr.is_empty()
                || output.stdout != expected_output.as_bytes()
            {
                return Err(format!(
                    "ROM helper did not acknowledge directory {}",
                    source.relative_path
                ));
            }
            helper_terminals.push(serde_json::json!({
                "operationId": helper_operation_id,
                "path": destination.relative_path,
                "kind": "directory",
                "stdoutSha256": hex::encode(Sha256::digest(&output.stdout)),
            }));
        }

        let payload_evidence = serde_json::json!({
            "helperTerminals": &helper_terminals,
            "sourceManifestSha256": self.snapshot.source_manifest_digest,
        });
        append_rom_phase(
            safety,
            obligation,
            RomPhase::PayloadApplied,
            &payload_evidence,
        )?;
        let readback = inspect_destination_manifest(
            &self.server,
            &transport,
            &self.snapshot.selected_root,
            &self.snapshot.setup_location,
        )?;
        verify_destination_union_readback(
            &self.snapshot.destination_manifest,
            &self.snapshot.source_entries,
            &readback,
        )?;
        append_rom_phase(safety, obligation, RomPhase::DestinationVerified, &readback)?;
        let quiescence_evidence = serde_json::json!({
            "operationId": operation_id,
            "transportId": self.snapshot.transport_id,
            "serverIdentitySha256": self.snapshot.server_identity_digest,
            "helperTerminals": &helper_terminals,
        });
        append_rom_phase(
            safety,
            obligation,
            RomPhase::RemoteQuiescent,
            &quiescence_evidence,
        )?;

        let cleanup = run_verified_shell(
            &self.server,
            self.snapshot.transport_id,
            &cleanup_command(&remote_root, &remote_root_identity, operation_id),
            1024,
        )?;
        let cleanup_expected = format!("CLEANED {operation_id}\n");
        if cleanup != cleanup_expected.as_bytes() {
            return Err("remote ROM helper artifacts were not fully removed".to_owned());
        }
        append_rom_phase(
            safety,
            obligation,
            RomPhase::RemoteArtifactsRemoved,
            &serde_json::json!({
                "cleanupStdoutSha256": hex::encode(Sha256::digest(&cleanup)),
                "remoteRoot": &remote_root,
            }),
        )?;
        let evidence_digest = digest_json(&serde_json::json!({
            "helperSha256": helper_digest,
            "helperTerminals": helper_terminals,
            "destinationReadback": readback,
            "cleanupStdout": String::from_utf8_lossy(&cleanup),
            "reviewSnapshotSha256": digest_json(&self.snapshot)?,
        }))?;
        Ok(VerifiedRomTerminal::remote_quiescent(
            obligation.clone(),
            SettledOutcome::Applied,
            evidence_digest,
            RemoteArtifactCleanup::Cleaned,
        ))
    }

    /// Compares a stored operation with current state without changing its authority.
    pub(super) fn reconcile(
        self,
        stored_obligation: &OperationObligation,
        local_inspection: Value,
    ) -> Result<Value, String> {
        let observed_obligation = self
            .observe_identity()
            .map_err(|error| format!("cannot revalidate the supplied ROM identity: {error:?}"))?;
        let stored_descriptor = stored_obligation
            .rom_descriptor()
            .ok_or_else(|| "stored operation is not a ROM obligation".to_owned())?;
        let observed_descriptor = observed_obligation
            .rom_descriptor()
            .ok_or_else(|| "current request did not produce a ROM identity".to_owned())?;
        let identity_matches =
            stored_descriptor.matches_reconciliation_identity(observed_descriptor);
        let destination_matches_source = verify_destination_readback(
            &self.snapshot.source_entries,
            &self.snapshot.destination_entries,
        )
        .is_ok();
        let remote_artifacts = self.inspect_remote_artifact_state()?;
        Ok(serde_json::json!({
            "schemaVersion": 1,
            "operationId": self.snapshot.operation_id,
            "readOnly": true,
            "localSafetyState": local_inspection,
            "reconciliationIdentityMatches": identity_matches,
            "sourceManifestSha256": self.snapshot.source_manifest_digest,
            "destinationMatchesSource": destination_matches_source,
            "currentDestination": self.snapshot.destination_entries,
            "remoteArtifacts": remote_artifacts,
            "authorityChanged": false,
            "operationResumed": false,
            "rollbackAttempted": false,
        }))
    }

    /// Reads the operation-specific helper directory without changing it.
    fn inspect_remote_artifact_state(&self) -> Result<String, String> {
        let operation_id = &self.snapshot.operation_id;
        let remote_root = format!("/data/local/tmp/emuchef-rom-{operation_id}");
        let helper_path = format!("{remote_root}/copy-commit");
        let stage_root = format!("{remote_root}/journal");
        let root = shell_quote(&remote_root);
        let helper = shell_quote(&helper_path);
        let stage = shell_quote(&stage_root);
        let command = format!(
            "if [ -L {root} ]; then printf 'SYMLINK\\n'; \
             elif [ -d {root} ]; then \
               identity=$(toybox stat -c '%d:%i' {root}) || exit 51; \
               if [ -f {helper} ] && [ -x {helper} ] && [ ! -L {helper} ] && [ -d {stage} ] && [ ! -L {stage} ]; then \
                 printf 'PRESENT %s\\n' \"$identity\"; \
               else printf 'INCOMPLETE %s\\n' \"$identity\"; fi; \
             elif [ -e {root} ]; then printf 'OTHER\\n'; else printf 'ABSENT\\n'; fi"
        );
        let output = run_read_only_shell(
            &self.server,
            &SelectedTransport {
                serial: self.snapshot.serial.clone(),
                transport_id: self.snapshot.transport_id,
            },
            &command,
            1024,
        )?;
        let value = output.trim_end_matches(['\r', '\n']);
        if matches!(value, "ABSENT" | "OTHER" | "SYMLINK")
            || value
                .strip_prefix("PRESENT ")
                .or_else(|| value.strip_prefix("INCOMPLETE "))
                .is_some_and(valid_filesystem_identity)
        {
            Ok(value.to_owned())
        } else {
            Err("remote ROM artifact inspection returned malformed data".to_owned())
        }
    }

    pub(super) fn not_dispatched(
        self,
        obligation: &OperationObligation,
    ) -> (ExecutionResult, Option<CompletionEvidence>) {
        (
            ExecutionResult::NotDispatched,
            Some(CompletionEvidence::Rom(
                VerifiedRomTerminal::not_dispatched(
                    obligation.clone(),
                    "Engine cancellation before ROM dispatch",
                ),
            )),
        )
    }

    fn revalidate(&self) -> Result<(), String> {
        self.source.revalidate()?;
        let transport = self
            .server
            .select_transport_for_serial(&self.request.serial)
            .map_err(|error| format!("selected transport could not be revalidated: {error}"))?;
        if transport.transport_id != self.snapshot.transport_id {
            return Err("selected ADB transport changed after review".to_owned());
        }
        let device_facts = inspect_device(&self.server, &transport)?;
        let profile_name = require_profile_match(&self.request.profile_id, &device_facts)?;
        let destination = resolve_destination(&self.request.setup_location)?;
        let selected_root_identity = inspect_selected_root(&self.server, &transport)?;
        let source_entries = collect_source_entries(&self.source)?;
        let source_bytes = total_source_bytes(&source_entries)?;
        let source_manifest_digest = digest_json(&source_entries)?;
        let destination_manifest = inspect_destination_manifest(
            &self.server,
            &transport,
            &self.snapshot.selected_root,
            &self.request.setup_location,
        )?;
        let destination_entries = inspect_destination_entries(
            &self.request.setup_location,
            &source_entries,
            &destination_manifest,
        )?;
        let current = ReviewSnapshot {
            operation_id: self.snapshot.operation_id.clone(),
            operation: self.request.operation,
            source_root: self.source.root().to_string_lossy().into_owned(),
            source_manifest_digest,
            source_entries,
            source_bytes,
            profile_id: self.request.profile_id.clone(),
            profile_name,
            serial: transport.serial,
            transport_id: transport.transport_id,
            device_facts,
            server_identity_digest: self.server.identity_digest(),
            selected_root: self.snapshot.selected_root.clone(),
            selected_root_identity,
            setup_location: self.request.setup_location.clone(),
            destination,
            destination_entries,
            destination_manifest,
        };
        if current != self.snapshot {
            return Err(
                "reviewed ROM source, destination, Profile, device, or ADB server changed"
                    .to_owned(),
            );
        }
        Ok(())
    }
}

#[cfg(all(feature = "real-execution", feature = "android-copy-commit-helper"))]
fn embedded_android_helper(abi: &str) -> Result<&'static [u8], String> {
    crate::qualification_build::verified_android_helper(abi)
        .filter(|bytes| !bytes.is_empty())
        .ok_or_else(|| "the build has no verified Android helper for the selected ABI".to_owned())
}

#[cfg(not(all(feature = "real-execution", feature = "android-copy-commit-helper")))]
fn embedded_android_helper(_abi: &str) -> Result<&'static [u8], String> {
    Err("the build does not embed a verified Android mutation helper".to_owned())
}

fn bootstrap_command(
    remote_root: &str,
    helper_path: &str,
    stage_root: &str,
    operation_id: &str,
) -> String {
    let remote_root = shell_quote(remote_root);
    let helper_path = shell_quote(helper_path);
    let stage_root = shell_quote(stage_root);
    format!(
        "printf 'READY {operation_id}\\n'; \
         IFS= read -r commit || exit 71; \
         [ \"$commit\" = 'COMMIT {operation_id}' ] || exit 72; \
         umask 077; \
         toybox mkdir {remote_root} || exit 73; \
         toybox mkdir {stage_root} || exit 74; \
         toybox cat > {helper_path} || exit 75; \
         toybox chmod 700 {helper_path} || exit 76; \
         identity=$(toybox stat -c '%d:%i' {remote_root}) || exit 77; \
         printf 'BOOTSTRAP_OK {operation_id} %s\\n' \"$identity\""
    )
}

fn parse_bootstrap_ack(stdout: &[u8], operation_id: &str) -> Result<String, String> {
    let stdout = std::str::from_utf8(stdout)
        .map_err(|_| "Android helper bootstrap returned non-UTF-8 output".to_owned())?;
    let prefix = format!("READY {operation_id}\nBOOTSTRAP_OK {operation_id} ");
    let identity = stdout
        .strip_prefix(&prefix)
        .and_then(|value| value.strip_suffix('\n'))
        .ok_or_else(|| {
            "Android helper bootstrap returned a malformed acknowledgement".to_owned()
        })?;
    if !valid_filesystem_identity(identity) {
        return Err("Android helper bootstrap returned an invalid artifact identity".to_owned());
    }
    Ok(identity.to_owned())
}

fn helper_publish_stream_command(
    helper_path: &str,
    selected_root: &str,
    selected_identity: &str,
    stage_root: &str,
    relative_path: &str,
    precondition: &str,
    source_digest: &str,
    operation_id: &str,
    source_length: u64,
) -> String {
    format!(
        "{} {} {} {} {} publish-stream {} {} {} {} {}",
        shell_quote(helper_path),
        shell_quote(selected_root),
        shell_quote(selected_root),
        shell_quote(selected_identity),
        shell_quote(stage_root),
        shell_quote(relative_path),
        shell_quote(precondition),
        source_digest,
        operation_id,
        source_length,
    )
}

fn helper_publish_directory_command(
    helper_path: &str,
    selected_root: &str,
    selected_identity: &str,
    stage_root: &str,
    relative_path: &str,
    operation_id: &str,
) -> String {
    format!(
        "{} {} {} {} {} publish-directory {} absent {}",
        shell_quote(helper_path),
        shell_quote(selected_root),
        shell_quote(selected_root),
        shell_quote(selected_identity),
        shell_quote(stage_root),
        shell_quote(relative_path),
        operation_id,
    )
}

fn cleanup_command(remote_root: &str, expected_identity: &str, operation_id: &str) -> String {
    let remote_root = shell_quote(remote_root);
    format!(
        "set -e; test -d {remote_root}; test ! -L {remote_root}; \
         identity=$(toybox stat -c '%d:%i' {remote_root}); \
         test \"$identity\" = '{}'; \
         toybox rm -r {remote_root}; \
         test ! -e {remote_root}; test ! -L {remote_root}; \
         printf 'CLEANED {operation_id}\\n'",
        expected_identity,
    )
}

fn run_verified_shell(
    server: &DirectAdbServer,
    transport_id: u64,
    command: &str,
    output_limit: usize,
) -> Result<Vec<u8>, String> {
    let output = server
        .shell_v2(transport_id, command, output_limit, 1024)
        .map_err(|error| format!("direct ADB terminal command failed: {error}"))?;
    if output.exit_code != 0 || !output.stderr.is_empty() {
        return Err("direct ADB terminal command did not complete cleanly".to_owned());
    }
    Ok(output.stdout)
}

fn append_rom_phase(
    safety: &SafetyState,
    obligation: &OperationObligation,
    phase: RomPhase,
    evidence: &impl Serialize,
) -> Result<(), String> {
    let digest = digest_json(evidence)?;
    safety
        .append_rom_phase(obligation, phase, digest)
        .map_err(|error| format!("cannot persist ROM transaction phase: {error:?}"))
}

fn destination_precondition(state: &DestinationEntryState) -> Result<String, String> {
    match state {
        DestinationEntryState::Absent => Ok("absent".to_owned()),
        DestinationEntryState::Directory { identity } => Ok(format!("directory|{identity}")),
        DestinationEntryState::File {
            identity, sha256, ..
        } => Ok(format!("file|{identity}|{sha256}")),
    }
}

fn verify_destination_readback(
    source_entries: &[ReviewedSourceEntry],
    destination_entries: &[ReviewedDestinationEntry],
) -> Result<(), String> {
    if source_entries.len() != destination_entries.len() {
        return Err("ROM destination readback returned a different entry count".to_owned());
    }
    for (source, destination) in source_entries.iter().zip(destination_entries) {
        if source.relative_path != destination.relative_path {
            return Err("ROM destination readback changed an entry path".to_owned());
        }
        if source.kind != destination.kind {
            return Err("ROM destination readback changed an entry type".to_owned());
        }
        match source.kind {
            CopyEntryKind::Directory
                if matches!(destination.state, DestinationEntryState::Directory { .. }) => {}
            CopyEntryKind::File => {
                let Some(expected_digest) = source.sha256.as_deref() else {
                    return Err("reviewed ROM file has no content digest".to_owned());
                };
                let Some(expected_length) = source.length else {
                    return Err("reviewed ROM file has no content length".to_owned());
                };
                match &destination.state {
                    DestinationEntryState::File { length, sha256, .. }
                        if *length == expected_length && sha256 == expected_digest => {}
                    _ => {
                        return Err("ROM destination content failed independent readback".to_owned())
                    }
                }
            }
            _ => return Err("ROM destination directory failed independent readback".to_owned()),
        }
    }
    Ok(())
}

fn verify_destination_union_readback(
    baseline: &[ReviewedDestinationEntry],
    source_entries: &[ReviewedSourceEntry],
    readback: &[ReviewedDestinationEntry],
) -> Result<(), String> {
    let mut expected = BTreeMap::<String, (CopyEntryKind, Option<u64>, Option<String>)>::new();
    for entry in baseline {
        let (length, sha256) = match (&entry.kind, &entry.state) {
            (CopyEntryKind::Directory, DestinationEntryState::Directory { .. }) => (None, None),
            (CopyEntryKind::File, DestinationEntryState::File { length, sha256, .. })
                if is_sha256(sha256) =>
            {
                (Some(*length), Some(sha256.clone()))
            }
            _ => return Err("reviewed ROM destination manifest is inconsistent".to_owned()),
        };
        expected.insert(entry.relative_path.clone(), (entry.kind, length, sha256));
    }

    for source in source_entries {
        let (length, sha256) = match source.kind {
            CopyEntryKind::Directory => (None, None),
            CopyEntryKind::File => {
                let length = source
                    .length
                    .ok_or_else(|| "reviewed ROM file has no content length".to_owned())?;
                let sha256 = source
                    .sha256
                    .as_ref()
                    .filter(|digest| is_sha256(digest))
                    .ok_or_else(|| "reviewed ROM file has no valid content digest".to_owned())?;
                (Some(length), Some(sha256.clone()))
            }
        };
        if expected
            .get(&source.relative_path)
            .is_some_and(|(kind, _, _)| *kind != source.kind)
        {
            return Err("reviewed ROM source conflicts with destination entry type".to_owned());
        }
        expected.insert(source.relative_path.clone(), (source.kind, length, sha256));
    }

    if expected.len() != readback.len() {
        return Err(
            "ROM destination readback differs from the reviewed destination union".to_owned(),
        );
    }
    for ((expected_path, (expected_kind, expected_length, expected_digest)), actual) in
        expected.iter().zip(readback)
    {
        if expected_path != &actual.relative_path {
            return Err("ROM destination readback contains an unexpected entry path".to_owned());
        }
        if expected_kind != &actual.kind {
            return Err("ROM destination readback changed an entry type".to_owned());
        }
        match (&actual.kind, &actual.state) {
            (CopyEntryKind::Directory, DestinationEntryState::Directory { .. }) => {}
            (CopyEntryKind::File, DestinationEntryState::File { length, sha256, .. })
                if Some(length) == expected_length.as_ref()
                    && Some(sha256) == expected_digest.as_ref() => {}
            _ => return Err("ROM destination content failed union readback".to_owned()),
        }
    }
    Ok(())
}

fn total_source_bytes(entries: &[ReviewedSourceEntry]) -> Result<u64, String> {
    entries
        .iter()
        .try_fold(0_u64, |total, entry| {
            total.checked_add(entry.length.unwrap_or_default())
        })
        .ok_or_else(|| "ROM source size exceeds the supported integer range".to_owned())
}

fn collect_source_entries(source: &ReviewedSourceTree) -> Result<Vec<ReviewedSourceEntry>, String> {
    let mut reviewed = Vec::with_capacity(source.entries().len());
    for entry in source.entries() {
        validate_relative_source_path(&entry.relative_path)?;
        let (sha256, length) = if entry.kind == CopyEntryKind::File {
            let sha256 = entry
                .sha256
                .as_ref()
                .filter(|digest| is_sha256(digest))
                .ok_or_else(|| "reviewed ROM file has no valid content digest".to_owned())?;
            let file = source.open_file(&entry.relative_path)?;
            (
                Some(sha256.clone()),
                Some(file.metadata().map_err(|error| error.to_string())?.len()),
            )
        } else {
            (None, None)
        };
        reviewed.push(ReviewedSourceEntry {
            relative_path: entry.relative_path.clone(),
            kind: entry.kind,
            sha256,
            length,
        });
    }
    Ok(reviewed)
}

fn validate_relative_source_path(relative: &str) -> Result<(), String> {
    if relative.is_empty()
        || relative.len() >= 256
        || relative.starts_with('/')
        || relative.contains('\\')
        || relative.chars().any(char::is_control)
        || relative
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err("ROM source path is outside the helper's reviewed path bounds".to_owned());
    }
    Ok(())
}

fn inspect_selected_root(
    server: &DirectAdbServer,
    transport: &SelectedTransport,
) -> Result<String, String> {
    const ROOT: &str = "/storage/emulated/0";
    let command =
        format!("if [ -d '{ROOT}' ]; then toybox stat -c '%d:%i' '{ROOT}'; else exit 41; fi");
    let output = run_read_only_shell(server, transport, &command, 1024)?;
    parse_filesystem_identity(&output)
}

fn inspect_destination_entries(
    location: &SetupLocationRequest,
    source_entries: &[ReviewedSourceEntry],
    destination_manifest: &[ReviewedDestinationEntry],
) -> Result<Vec<ReviewedDestinationEntry>, String> {
    let location_relative = location
        .relative_path
        .to_str()
        .ok_or_else(|| "setupLocation.relativePath is not valid UTF-8".to_owned())?;
    let destination_by_path = destination_manifest
        .iter()
        .map(|entry| (entry.relative_path.as_str(), entry))
        .collect::<BTreeMap<_, _>>();
    let mut reviewed = Vec::with_capacity(source_entries.len());
    for source in source_entries {
        let relative_path = format!("{location_relative}/{}", source.relative_path);
        if relative_path.len() >= 256 {
            return Err("ROM destination path exceeds the helper's 255-byte limit".to_owned());
        }
        let parent_components = source.relative_path.split('/').count().saturating_sub(1);
        let mut parent = String::new();
        for component in source.relative_path.split('/').take(parent_components) {
            if !parent.is_empty() {
                parent.push('/');
            }
            parent.push_str(component);
            if destination_by_path
                .get(parent.as_str())
                .is_some_and(|entry| entry.kind == CopyEntryKind::File)
            {
                return Err(format!(
                    "ROM destination parent is a file: {location_relative}/{parent}"
                ));
            }
        }
        let state = destination_by_path
            .get(source.relative_path.as_str())
            .map(|entry| entry.state.clone())
            .unwrap_or(DestinationEntryState::Absent);
        match (&source.kind, &state) {
            (
                CopyEntryKind::Directory,
                DestinationEntryState::Absent | DestinationEntryState::Directory { .. },
            )
            | (
                CopyEntryKind::File,
                DestinationEntryState::Absent | DestinationEntryState::File { .. },
            ) => {}
            _ => {
                return Err(format!(
                    "ROM destination entry has an incompatible type: {relative_path}"
                ));
            }
        }
        reviewed.push(ReviewedDestinationEntry {
            relative_path,
            kind: source.kind,
            state,
        });
    }
    Ok(reviewed)
}

/// Reads the complete destination subtree so readback can verify retained files too.
fn inspect_destination_manifest(
    server: &DirectAdbServer,
    transport: &SelectedTransport,
    selected_root: &str,
    location: &SetupLocationRequest,
) -> Result<Vec<ReviewedDestinationEntry>, String> {
    let location_relative = location
        .relative_path
        .to_str()
        .ok_or_else(|| "setupLocation.relativePath is not valid UTF-8".to_owned())?;
    let mut prefix = String::new();
    for component in location_relative.split('/') {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(component);
        match inspect_destination_entry(server, transport, selected_root, &prefix)? {
            DestinationEntryState::Directory { .. } => {}
            DestinationEntryState::Absent => return Ok(Vec::new()),
            DestinationEntryState::File { .. } => {
                return Err(format!(
                    "ROM destination path component is not a directory: {prefix}"
                ));
            }
        }
    }

    let destination = format!("{selected_root}/{location_relative}");
    let command = format!(
        "toybox find {} -mindepth 1 -exec sh -c 'for entry do \
if [ -L \"$entry\" ]; then printf \"%s\\tSYMLINK\\n\" \"$entry\"; \
elif [ -d \"$entry\" ]; then \
identity=$(toybox stat -c \"%d:%i\" \"$entry\") || exit 61; \
printf \"%s\\tDIRECTORY\\t%s\\n\" \"$entry\" \"$identity\"; \
elif [ -f \"$entry\" ]; then \
identity=$(toybox stat -c \"%d:%i\" \"$entry\") || exit 62; \
length=$(toybox stat -c \"%s\" \"$entry\") || exit 63; \
checksum=$(toybox sha256sum \"$entry\") || exit 64; \
digest=$(printf \"%s\\n\" \"$checksum\" | toybox cut -d \" \" -f 1) || exit 65; \
printf \"%s\\tFILE\\t%s\\t%s\\t%s\\n\" \"$entry\" \"$identity\" \"$length\" \"$digest\"; \
else printf \"%s\\tOTHER\\n\" \"$entry\"; fi; \
done' sh {{}} +",
        shell_quote(&destination)
    );
    let output = run_read_only_shell(server, transport, &command, MAX_DESTINATION_MANIFEST_BYTES)?;
    parse_destination_manifest(&output, &destination)
}

fn inspect_destination_entry(
    server: &DirectAdbServer,
    transport: &SelectedTransport,
    selected_root: &str,
    relative_path: &str,
) -> Result<DestinationEntryState, String> {
    validate_relative_source_path(relative_path)?;
    let mut command = String::from("set -e; ");
    let mut prefix = selected_root.to_owned();
    for component in relative_path.split('/') {
        prefix.push('/');
        prefix.push_str(component);
        command.push_str(&format!(
            "if [ -L {} ]; then printf 'SYMLINK\\n'; exit 0; fi; ",
            shell_quote(&prefix)
        ));
    }
    let target = format!("{selected_root}/{relative_path}");
    let quoted_target = shell_quote(&target);
    command.push_str(&format!(
        "p={quoted_target}; \
         if [ -d \"$p\" ]; then \
           identity=$(toybox stat -c '%d:%i' \"$p\") || exit 42; \
           printf 'DIRECTORY %s\\n' \"$identity\"; \
         elif [ -f \"$p\" ]; then \
           identity=$(toybox stat -c '%d:%i' \"$p\") || exit 43; \
           length=$(toybox stat -c '%s' \"$p\") || exit 44; \
           checksum=$(toybox sha256sum \"$p\") || exit 45; \
           digest=${{checksum%% *}}; \
           printf 'FILE %s %s %s\\n' \"$identity\" \"$length\" \"$digest\"; \
         elif [ -e \"$p\" ]; then printf 'OTHER\\n'; \
         else printf 'ABSENT\\n'; fi"
    ));
    let output = run_read_only_shell(server, transport, &command, 1024)?;
    parse_destination_state(&output)
}

fn run_read_only_shell(
    server: &DirectAdbServer,
    transport: &SelectedTransport,
    command: &str,
    output_limit: usize,
) -> Result<String, String> {
    let output = run_read_only_shell_bytes(server, transport, command, output_limit)?;
    String::from_utf8(output)
        .map_err(|_| "Android read-only inspection returned non-UTF-8 data".to_owned())
}

fn run_read_only_shell_bytes(
    server: &DirectAdbServer,
    transport: &SelectedTransport,
    command: &str,
    output_limit: usize,
) -> Result<Vec<u8>, String> {
    let output = server
        .shell_v2(transport.transport_id, command, output_limit, 1024)
        .map_err(|error| format!("direct ADB read-only command failed: {error}"))?;
    if output.exit_code != 0 || !output.stderr.is_empty() {
        return Err("Android read-only inspection failed".to_owned());
    }
    Ok(output.stdout)
}

fn parse_destination_manifest(
    output: &str,
    destination: &str,
) -> Result<Vec<ReviewedDestinationEntry>, String> {
    if output.is_empty() {
        return Ok(Vec::new());
    }
    if !output.ends_with('\n') {
        return Err("Android destination manifest returned a truncated record".to_owned());
    }

    let destination_prefix = format!("{destination}/");
    let mut entries = Vec::new();
    for line in output.lines() {
        let fields = line.split('\t').collect::<Vec<_>>();
        let absolute_path = fields
            .first()
            .ok_or_else(|| "Android destination manifest returned malformed data".to_owned())?;
        let relative_path = absolute_path
            .strip_prefix(&destination_prefix)
            .ok_or_else(|| "Android destination manifest escaped its reviewed root".to_owned())?;
        validate_relative_source_path(relative_path)?;
        let (kind, state) = match fields.as_slice() {
            [_, "DIRECTORY", identity] if valid_filesystem_identity(identity) => (
                CopyEntryKind::Directory,
                DestinationEntryState::Directory {
                    identity: (*identity).to_owned(),
                },
            ),
            [_, "FILE", identity, length, digest]
                if valid_filesystem_identity(identity)
                    && length.parse::<u64>().is_ok()
                    && is_sha256(digest) =>
            {
                (
                    CopyEntryKind::File,
                    DestinationEntryState::File {
                        identity: (*identity).to_owned(),
                        length: length.parse().map_err(|_| {
                            "Android destination manifest has invalid length".to_owned()
                        })?,
                        sha256: (*digest).to_owned(),
                    },
                )
            }
            [_, "SYMLINK", ..] => {
                return Err("ROM destination contains symlink or reparse-like path".to_owned());
            }
            [_, "OTHER", ..] => {
                return Err("ROM destination contains an unsupported filesystem object".to_owned());
            }
            _ => return Err("Android destination manifest returned malformed data".to_owned()),
        };
        entries.push(ReviewedDestinationEntry {
            relative_path: relative_path.to_owned(),
            kind,
            state,
        });
    }

    entries.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    if entries
        .windows(2)
        .any(|pair| pair[0].relative_path == pair[1].relative_path)
    {
        return Err("Android destination manifest contains duplicate paths".to_owned());
    }
    Ok(entries)
}

fn parse_destination_state(output: &str) -> Result<DestinationEntryState, String> {
    let fields = output.split_ascii_whitespace().collect::<Vec<_>>();
    match fields.as_slice() {
        ["ABSENT"] => Ok(DestinationEntryState::Absent),
        ["DIRECTORY", identity] if valid_filesystem_identity(identity) => {
            Ok(DestinationEntryState::Directory {
                identity: (*identity).to_owned(),
            })
        }
        ["FILE", identity, length, digest]
            if valid_filesystem_identity(identity)
                && length.parse::<u64>().is_ok()
                && is_sha256(digest) =>
        {
            Ok(DestinationEntryState::File {
                identity: (*identity).to_owned(),
                length: length
                    .parse()
                    .map_err(|_| "invalid file length".to_owned())?,
                sha256: (*digest).to_owned(),
            })
        }
        ["SYMLINK"] => Err("ROM destination contains a symlink or reparse-like path".to_owned()),
        ["OTHER"] => Err("ROM destination contains an unsupported filesystem object".to_owned()),
        _ => Err("Android destination inspection returned malformed data".to_owned()),
    }
}

fn parse_filesystem_identity(output: &str) -> Result<String, String> {
    let identity = output.trim();
    if valid_filesystem_identity(identity) {
        Ok(identity.to_owned())
    } else {
        Err("Android selected-root identity was malformed".to_owned())
    }
}

fn valid_filesystem_identity(identity: &str) -> bool {
    let Some((device, inode)) = identity.split_once(':') else {
        return false;
    };
    !device.is_empty()
        && !inode.is_empty()
        && device.bytes().all(|byte| byte.is_ascii_digit())
        && inode.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_sha256(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn operation_name(operation: RomOperation) -> &'static str {
    match operation {
        RomOperation::Add => "add",
        RomOperation::Update => "update",
    }
}

fn next_operation_id() -> Result<String, String> {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "system clock is before the Unix epoch".to_owned())?
        .as_nanos();
    let sequence = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    Ok(format!("rom-{}-{nanos}-{sequence}", std::process::id()))
}

fn digest_json(value: &impl Serialize) -> Result<String, String> {
    serde_json::to_vec(value)
        .map(|bytes| hex::encode(Sha256::digest(bytes)))
        .map_err(|error| format!("cannot bind the reviewed ROM data: {error}"))
}

fn inspect_device(
    server: &DirectAdbServer,
    transport: &SelectedTransport,
) -> Result<DetectedDeviceFacts, String> {
    let uid = server
        .shell_v2(transport.transport_id, "id -u", 64, 1024)
        .map_err(|error| format!("cannot inspect Android shell identity: {error}"))?;
    if uid.exit_code != 0 || !uid.stderr.is_empty() || trim_line(&uid.stdout)? != "2000" {
        return Err("ROM mutation requires the ordinary Android shell UID 2000".to_owned());
    }
    let output = server
        .shell_v2(transport.transport_id, DEVICE_PROPERTY_COMMAND, 4096, 1024)
        .map_err(|error| format!("cannot inspect Android device identity: {error}"))?;
    if output.exit_code != 0 || !output.stderr.is_empty() {
        return Err("Android device identity could not be read without a shell error".to_owned());
    }
    let values = parse_device_properties(&output.stdout)?;
    device_facts_from_properties(values, &transport.serial)
}

fn trim_line(bytes: &[u8]) -> Result<&str, String> {
    std::str::from_utf8(bytes)
        .map(|value| value.trim_end_matches(['\r', '\n']))
        .map_err(|_| "Android shell returned non-UTF-8 identity output".to_owned())
}

fn parse_device_properties(
    bytes: &[u8],
) -> Result<std::collections::BTreeMap<String, String>, String> {
    let output = std::str::from_utf8(bytes)
        .map_err(|_| "Android device properties were not UTF-8".to_owned())?;
    let mut values = std::collections::BTreeMap::new();
    for line in output.lines() {
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| "Android device properties were malformed".to_owned())?;
        if value.len() > 1024 || value.chars().any(char::is_control) {
            return Err("Android device property exceeds its review bound".to_owned());
        }
        if values.insert(key.to_owned(), value.to_owned()).is_some() {
            return Err("Android device properties contained a duplicate key".to_owned());
        }
    }
    const REQUIRED_KEYS: [&str; 12] = [
        "SERIAL",
        "FINGERPRINT",
        "MANUFACTURER",
        "BRAND",
        "MODEL",
        "PRODUCT",
        "DEVICE",
        "BOARD",
        "HARDWARE",
        "ABIS",
        "RELEASE",
        "SDK",
    ];
    if values.len() != REQUIRED_KEYS.len()
        || REQUIRED_KEYS.iter().any(|key| !values.contains_key(*key))
    {
        return Err(
            "Android device properties did not include the complete identity set".to_owned(),
        );
    }
    Ok(values)
}

/// Converts the bounded direct-device property response into profile facts.
///
/// The selected transport serial and Android's own serial must agree before
/// the properties can identify the reviewed target.
fn device_facts_from_properties(
    values: std::collections::BTreeMap<String, String>,
    expected_serial: &str,
) -> Result<DetectedDeviceFacts, String> {
    let serial = values.get("SERIAL").filter(|value| !value.is_empty());
    if serial.map(String::as_str) != Some(expected_serial) {
        return Err("Android serial does not match the selected ADB transport".to_owned());
    }
    let firmware_build = values
        .get("FINGERPRINT")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Android build fingerprint must be available".to_owned())?;
    let release = values
        .get("RELEASE")
        .and_then(|value| {
            let digits = value.chars().take_while(char::is_ascii_digit).count();
            (digits > 0)
                .then(|| value[..digits].parse::<i64>().ok())
                .flatten()
        })
        .filter(|value| *value > 0)
        .ok_or_else(|| "Android release version is unavailable or malformed".to_owned())?;
    let api_level = values
        .get("SDK")
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| "Android API level is unavailable or malformed".to_owned())?;
    let mut abis = Vec::new();
    if let Some(value) = values.get("ABIS") {
        for abi in value
            .split(',')
            .map(str::trim)
            .filter(|abi| !abi.is_empty())
        {
            if !abis.iter().any(|known| known == abi) {
                abis.push(abi.to_owned());
            }
        }
    }
    Ok(DetectedDeviceFacts {
        serial: Some(expected_serial.to_owned()),
        manufacturer: values
            .get("MANUFACTURER")
            .cloned()
            .filter(|value| !value.is_empty()),
        brand: values
            .get("BRAND")
            .cloned()
            .filter(|value| !value.is_empty()),
        model: values
            .get("MODEL")
            .cloned()
            .filter(|value| !value.is_empty()),
        product: values
            .get("PRODUCT")
            .cloned()
            .filter(|value| !value.is_empty()),
        device: values
            .get("DEVICE")
            .cloned()
            .filter(|value| !value.is_empty()),
        board: values
            .get("BOARD")
            .cloned()
            .filter(|value| !value.is_empty()),
        hardware: values
            .get("HARDWARE")
            .cloned()
            .filter(|value| !value.is_empty()),
        abis,
        android_version: Some(release),
        android_api_level: Some(api_level),
        firmware_build: Some(firmware_build.clone()),
        device_tags: Vec::new(),
    })
}

/// Resolve the catalog used to validate a ROM request's device profile.
///
/// macOS app bundles use `Contents/Resources/catalog`; development builds search
/// workspace ancestors. Both layouts must match the catalog digest embedded at
/// build time.
fn resolve_authored_profile_catalog_root(
    executable_path: &Path,
    working_directory: &Path,
    expected_catalog_sha256: &str,
) -> Result<PathBuf, String> {
    let matches_build_catalog = |root: &Path| {
        let Ok(metadata) = std::fs::symlink_metadata(root) else {
            return false;
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return false;
        }
        if !["apps", "device_plans", "device_profiles", "recipes"]
            .iter()
            .all(|directory| root.join(directory).is_dir())
        {
            return false;
        }
        crate::catalog_source::compute_catalog_sha256(root)
            .is_ok_and(|digest| digest.eq_ignore_ascii_case(expected_catalog_sha256))
    };

    let app_contents = executable_path
        .parent()
        .filter(|directory| directory.file_name().and_then(|name| name.to_str()) == Some("MacOS"))
        .and_then(Path::parent)
        .filter(|contents| {
            contents.file_name().and_then(|name| name.to_str()) == Some("Contents")
                && contents
                    .parent()
                    .and_then(Path::extension)
                    .and_then(|extension| extension.to_str())
                    == Some("app")
        });
    if let Some(contents) = app_contents {
        let root = contents.join("Resources/catalog");
        return if matches_build_catalog(&root) {
            Ok(root)
        } else {
            Err("packaged profile catalog does not match the Engine build identity".to_owned())
        };
    }

    for start in [executable_path, working_directory] {
        for ancestor in start.ancestors() {
            let root = ancestor.join("authored");
            let manifest = ancestor.join("crates/emuchef-rust-backend/Cargo.toml");
            if manifest.is_file() && matches_build_catalog(&root) {
                return Ok(root);
            }
        }
    }

    Err("authored profile catalog could not be resolved with the Engine build identity".to_owned())
}

fn require_profile_match(profile_id: &str, facts: &DetectedDeviceFacts) -> Result<String, String> {
    let executable_path =
        std::env::current_exe().map_err(|_| "Engine executable path is unavailable".to_owned())?;
    let working_directory = std::env::current_dir()
        .map_err(|_| "Engine working directory is unavailable".to_owned())?;
    let authored_root = resolve_authored_profile_catalog_root(
        &executable_path,
        &working_directory,
        env!("EMUCHEF_AUTHORED_CATALOG_SHA256"),
    )?;
    let snapshot = CatalogSnapshot::legacy_local(&authored_root)
        .map_err(|error| format!("authored profile catalog is unavailable: {error}"))?;
    let matches = crate::device_profile_resolution::match_device(&snapshot, facts)
        .map_err(|error| format!("device profile matching failed: {error:?}"))?;
    let profile = matches
        .get("profiles")
        .and_then(Value::as_array)
        .and_then(|profiles| {
            profiles.iter().find(|profile| {
                profile.get("profileId").and_then(Value::as_str) == Some(profile_id)
            })
        })
        .ok_or_else(|| format!("Profile {profile_id} is not present in the authored catalog"))?;
    if profile.get("generic").and_then(Value::as_bool) != Some(false)
        || profile.get("eligibility").and_then(Value::as_str) != Some("eligible")
    {
        return Err(format!(
            "Profile {profile_id} is not an eligible match for the connected device"
        ));
    }
    let profile_path = ["yaml", "yml"]
        .into_iter()
        .map(|extension| {
            snapshot
                .root()
                .join("device_profiles")
                .join(format!("{profile_id}.{extension}"))
        })
        .find(|path| path.is_file())
        .ok_or_else(|| format!("Profile {profile_id} is missing its authored definition"))?;
    let profile_bytes = std::fs::read(profile_path)
        .map_err(|error| format!("cannot read selected Profile definition: {error}"))?;
    let definition: crate::authored_models::DeviceProfileV1 =
        serde_yaml::from_slice(&profile_bytes)
            .map_err(|error| format!("selected Profile definition is invalid: {error}"))?;
    if definition.id != profile_id {
        return Err("selected Profile identifier does not match its authored file".to_owned());
    }
    if !definition.capability_defaults.adb_available
        || !definition.capability_defaults.shell_command
    {
        return Err(format!(
            "Profile {profile_id} does not enable the required ADB shell capability"
        ));
    }
    if !definition.capability_defaults.shared_storage_write {
        return Err(format!(
            "Profile {profile_id} disables shared storage write capability"
        ));
    }
    profile
        .get("profileName")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "matched profile has no display name".to_owned())
}

fn resolve_destination(location: &SetupLocationRequest) -> Result<String, String> {
    let root = match location.volume_kind {
        VolumeKind::InternalShared => "/storage/emulated/0",
        VolumeKind::Removable => {
            return Err(
                "removable Setup Locations are not supported by the direct Engine CLI".to_owned(),
            );
        }
    };
    let relative = location
        .relative_path
        .to_str()
        .ok_or_else(|| "setupLocation.relativePath is not valid UTF-8".to_owned())?;
    if relative
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == ".." || part.contains('\\'))
        || relative.chars().any(char::is_control)
    {
        return Err("setupLocation.relativePath contains an unsafe component".to_owned());
    }
    Ok(format!("{root}/{relative}"))
}

fn parse_cli_options(args: &[String]) -> Result<RomCliOptions, String> {
    let mut options = RomCliOptions::default();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--request" | "--operation-id" | "--approve-review" | "--export-evidence" => {
                let option = args[index].as_str();
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| format!("{option} requires one argument"))?;
                match option {
                    "--request" if options.request.is_none() => {
                        options.request = Some(PathBuf::from(value));
                    }
                    "--operation-id" if options.operation_id.is_none() => {
                        if !valid_operation_id(value) {
                            return Err(
                                "--operation-id must be a safe operation identifier".to_owned()
                            );
                        }
                        options.operation_id = Some(value.clone());
                    }
                    "--approve-review" if options.approved_review.is_none() => {
                        options.approved_review = Some(value.clone());
                    }
                    "--export-evidence" if options.evidence_path.is_none() => {
                        options.evidence_path = Some(PathBuf::from(value));
                    }
                    _ => return Err(format!("{option} may be supplied only once")),
                }
            }
            "--review-only" if !options.review_only => options.review_only = true,
            value => return Err(format!("unexpected argument {value}")),
        }
        index += 1;
    }
    Ok(options)
}

fn read_request(path: &Path, command_operation: RomOperation) -> Result<RomRequest, String> {
    let metadata = std::fs::metadata(path).map_err(|error| error.to_string())?;
    if metadata.len() > MAX_REQUEST_BYTES {
        return Err("request exceeds the 64 KiB limit".to_owned());
    }
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    let request: RomRequest = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    validate_request(&request, command_operation)?;
    Ok(request)
}

fn read_request_for_reconcile(path: &Path) -> Result<RomRequest, String> {
    let metadata = std::fs::metadata(path).map_err(|error| error.to_string())?;
    if metadata.len() > MAX_REQUEST_BYTES {
        return Err("request exceeds the 64 KiB limit".to_owned());
    }
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    let request: RomRequest = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    validate_request(&request, request.operation)?;
    Ok(request)
}

fn validate_request(request: &RomRequest, command_operation: RomOperation) -> Result<(), String> {
    if request.schema_version != 1 {
        return Err(format!(
            "unsupported schemaVersion {}; expected 1",
            request.schema_version
        ));
    }
    if request.operation != command_operation {
        return Err("request operation does not match the CLI command".to_owned());
    }
    if !request.source.is_absolute() {
        return Err("source must be an absolute directory path".to_owned());
    }
    if request.serial.is_empty()
        || request.serial.len() > 512
        || request.serial.chars().any(char::is_control)
    {
        return Err("serial must contain 1 to 512 non-control characters".to_owned());
    }
    if !valid_profile_id(&request.profile_id) {
        return Err("profileId is invalid".to_owned());
    }
    validate_setup_location(&request.setup_location)?;
    if request
        .adb_path
        .as_ref()
        .is_some_and(|path| !path.is_absolute())
    {
        return Err("adbPath must be an absolute path when supplied".to_owned());
    }
    Ok(())
}

fn validate_setup_location(location: &SetupLocationRequest) -> Result<(), String> {
    if location.id.is_empty()
        || location.id.len() > 128
        || location.name.is_empty()
        || location.name.len() > 256
        || location.id.chars().any(char::is_control)
        || location.name.chars().any(char::is_control)
    {
        return Err("setupLocation id and name must be bounded and nonempty".to_owned());
    }
    if location.relative_path.as_os_str().is_empty()
        || location.relative_path.is_absolute()
        || location
            .relative_path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(
            "setupLocation.relativePath must contain only normal path components".to_owned(),
        );
    }
    let _volume_kind = location.volume_kind;
    Ok(())
}

fn valid_profile_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn valid_operation_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn engine_usage() -> &'static str {
    "usage: emuchef engine rom {add,update,inspect,reconcile} ..."
}

fn rom_usage() -> &'static str {
    "usage: emuchef engine rom add|update --request PATH [--review-only] [--approve-review DIGEST] [--export-evidence PATH]; inspect --operation-id ID; reconcile --operation-id ID --request PATH"
}

#[cfg(test)]
mod tests {
    use super::cli_test_server::{FakeAdbServer, ServerBehavior};
    use super::*;

    fn copy_catalog_tree(source: &Path, destination: &Path) {
        std::fs::create_dir_all(destination).unwrap();
        for entry in std::fs::read_dir(source).unwrap() {
            let entry = entry.unwrap();
            let source_path = entry.path();
            let destination_path = destination.join(entry.file_name());
            let metadata = std::fs::symlink_metadata(&source_path).unwrap();
            assert!(!metadata.file_type().is_symlink());
            if metadata.is_dir() {
                copy_catalog_tree(&source_path, &destination_path);
            } else {
                std::fs::copy(source_path, destination_path).unwrap();
            }
        }
    }

    fn catalog_source_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../authored")
    }

    #[test]
    fn build_profile_catalog_digest_matches_runtime_catalog_digest() {
        let expected = env!("EMUCHEF_AUTHORED_CATALOG_SHA256");
        let actual = crate::catalog_source::compute_catalog_sha256(&catalog_source_root()).unwrap();

        assert_eq!(expected, actual);
    }

    #[test]
    fn development_profile_catalog_is_resolved_from_build_workspace() {
        let temporary = tempfile::tempdir().unwrap();
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        let executable = workspace.join("target/release/emuchef");

        let resolved = resolve_authored_profile_catalog_root(
            &executable,
            temporary.path(),
            env!("EMUCHEF_AUTHORED_CATALOG_SHA256"),
        )
        .unwrap();

        assert_eq!(resolved, workspace.join("authored"));
    }

    #[test]
    fn packaged_profile_catalog_is_bound_to_build_digest() {
        let temporary = tempfile::tempdir().unwrap();
        let app_contents = temporary.path().join("EmuChef.app/Contents");
        let executable = app_contents.join("MacOS/emuchef");
        let packaged_catalog = app_contents.join("Resources/catalog");
        copy_catalog_tree(&catalog_source_root(), &packaged_catalog);

        let resolved = resolve_authored_profile_catalog_root(
            &executable,
            temporary.path(),
            env!("EMUCHEF_AUTHORED_CATALOG_SHA256"),
        )
        .unwrap();

        assert_eq!(resolved, packaged_catalog);
    }

    #[test]
    fn packaged_profile_catalog_digest_mismatch_fails_without_workspace_fallback() {
        let temporary = tempfile::tempdir().unwrap();
        let app_contents = temporary.path().join("EmuChef.app/Contents");
        let executable = app_contents.join("MacOS/emuchef");
        let packaged_catalog = app_contents.join("Resources/catalog");
        copy_catalog_tree(&catalog_source_root(), &packaged_catalog);
        let profile = packaged_catalog.join("device_profiles/konkr.pocket_advance.yaml");
        let mut contents = std::fs::read(&profile).unwrap();
        contents.push(b'\n');
        std::fs::write(profile, contents).unwrap();

        let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        assert!(resolve_authored_profile_catalog_root(
            &executable,
            &workspace,
            env!("EMUCHEF_AUTHORED_CATALOG_SHA256"),
        )
        .is_err());
    }

    #[test]
    fn development_profile_catalog_resolution_rejects_changed_content() {
        let temporary = tempfile::tempdir().unwrap();
        let workspace = temporary.path().join("workspace");
        let authored = workspace.join("authored");
        copy_catalog_tree(&catalog_source_root(), &authored);
        let crate_directory = workspace.join("crates/emuchef-rust-backend");
        std::fs::create_dir_all(&crate_directory).unwrap();
        std::fs::write(crate_directory.join("Cargo.toml"), "[package]\n").unwrap();
        let profile = authored.join("device_profiles/konkr.pocket_advance.yaml");
        let mut contents = std::fs::read(&profile).unwrap();
        contents.push(b'\n');
        std::fs::write(profile, contents).unwrap();
        let executable = workspace.join("target/release/emuchef");

        assert!(resolve_authored_profile_catalog_root(
            &executable,
            &workspace,
            env!("EMUCHEF_AUTHORED_CATALOG_SHA256"),
        )
        .is_err());
    }

    #[test]
    fn operation_inspection_options_accept_only_safe_ids() {
        let options = parse_cli_options(&["--operation-id".to_owned(), "rom-op_1".to_owned()])
            .expect("valid operation id");
        assert_eq!(options.operation_id.as_deref(), Some("rom-op_1"));
        assert!(parse_cli_options(&["--operation-id".to_owned(), "../rom".to_owned()]).is_err());
    }

    #[test]
    fn helper_bootstrap_waits_for_the_exact_commit_before_device_writes() {
        let command = bootstrap_command(
            "/data/local/tmp/emuchef-rom-op",
            "/data/local/tmp/emuchef-rom-op/copy-commit",
            "/data/local/tmp/emuchef-rom-op/journal",
            "op-bootstrap",
        );
        let ready = command.find("READY op-bootstrap").unwrap();
        let read = command.find("IFS= read -r commit").unwrap();
        let check = command.find("COMMIT op-bootstrap").unwrap();
        let create = command.find("toybox mkdir").unwrap();
        let write = command.find("toybox cat >").unwrap();

        assert!(ready < read && read < check && check < create && create < write);
    }

    #[test]
    fn helper_bootstrap_ack_requires_a_valid_root_identity() {
        assert_eq!(
            parse_bootstrap_ack(
                b"READY op-bootstrap\nBOOTSTRAP_OK op-bootstrap 8:91\n",
                "op-bootstrap"
            )
            .unwrap(),
            "8:91"
        );
        assert!(parse_bootstrap_ack(
            b"READY op-bootstrap\nBOOTSTRAP_OK op-bootstrap ../91\n",
            "op-bootstrap"
        )
        .is_err());
    }

    #[test]
    fn device_properties_separate_android_release_from_api_level() {
        let values = parse_device_properties(
            b"SERIAL=device-1\nFINGERPRINT=vendor/device/build\nMANUFACTURER=Vendor\nBRAND=Vendor\nMODEL=Handheld\nPRODUCT=handheld\nDEVICE=handheld\nBOARD=board\nHARDWARE=hardware\nABIS=arm64-v8a\nRELEASE=13.0\nSDK=33\n",
        )
        .unwrap();

        let facts = device_facts_from_properties(values, "device-1").unwrap();

        assert_eq!(facts.android_version, Some(13));
        assert_eq!(facts.android_api_level, Some(33));
    }

    #[test]
    fn device_properties_must_match_selected_transport_serial() {
        let values = parse_device_properties(
            b"SERIAL=other-device\nFINGERPRINT=vendor/device/build\nMANUFACTURER=Vendor\nBRAND=Vendor\nMODEL=Handheld\nPRODUCT=handheld\nDEVICE=handheld\nBOARD=board\nHARDWARE=hardware\nABIS=arm64-v8a\nRELEASE=13\nSDK=33\n",
        )
        .unwrap();

        let error = device_facts_from_properties(values, "device-1").unwrap_err();

        assert!(error.contains("serial"), "{error}");
    }

    #[test]
    fn profile_match_does_not_override_disabled_shared_storage_write_capability() {
        let facts = DetectedDeviceFacts {
            serial: Some("device-1".to_owned()),
            manufacturer: Some("ARBOR".to_owned()),
            model: Some("GT78-VN".to_owned()),
            android_version: Some(34),
            ..DetectedDeviceFacts::default()
        };

        let error = require_profile_match("konkr.pocket_advance", &facts).unwrap_err();

        assert!(error.contains("shared storage write"), "{error}");
    }

    fn valid_request() -> RomRequest {
        RomRequest {
            schema_version: 1,
            operation: RomOperation::Add,
            source: std::env::temp_dir(),
            serial: "device-1".to_owned(),
            profile_id: "konkr.pocket_advance".to_owned(),
            setup_location: SetupLocationRequest {
                id: "internal".to_owned(),
                name: "Internal storage".to_owned(),
                volume_kind: VolumeKind::InternalShared,
                relative_path: PathBuf::from("EmuChef"),
            },
            adb_path: None,
        }
    }

    struct IsolatedCli {
        temporary: tempfile::TempDir,
        home: PathBuf,
        local_app_data: PathBuf,
        safety_state: PathBuf,
        result_path: PathBuf,
    }

    impl IsolatedCli {
        fn new() -> Self {
            let temporary = tempfile::tempdir().unwrap();
            let home = temporary.path().join("home");
            let local_app_data = temporary.path().join("local-app-data");
            let safety_state = temporary.path().join("safety-state");
            let result_path = temporary.path().join("rom-cli-result.json");
            for directory in [&home, &local_app_data, &safety_state] {
                std::fs::create_dir_all(directory).unwrap();
            }
            Self {
                temporary,
                home,
                local_app_data,
                safety_state,
                result_path,
            }
        }

        fn root(&self) -> &Path {
            self.temporary.path()
        }

        fn run(
            &self,
            args: &[String],
            endpoint: Option<std::net::SocketAddr>,
            operation_id: Option<&str>,
        ) -> Value {
            let _ = std::fs::remove_file(&self.result_path);
            let mut child = super::super::test_support::make_child_command(
                &self.home,
                &self.local_app_data,
                &self.safety_state,
            );
            child
                .env(super::super::test_support::CHILD_MODE, "rom-cli")
                .env(
                    super::super::test_support::ROM_CLI_ARGS,
                    serde_json::to_string(args).unwrap(),
                )
                .env(super::super::test_support::RESULT_PATH, &self.result_path)
                .env_remove(super::super::test_support::ROM_CLI_TEST_ADB_ENDPOINT)
                .env_remove(super::super::test_support::ROM_CLI_TEST_ADB_SERVER_PID)
                .env_remove(super::super::test_support::ROM_CLI_TEST_ADB_SERVER_EXECUTABLE)
                .env_remove(super::super::test_support::ROM_CLI_TEST_OPERATION_ID);
            if let Some(endpoint) = endpoint {
                child
                    .env(
                        super::super::test_support::ROM_CLI_TEST_ADB_ENDPOINT,
                        endpoint.to_string(),
                    )
                    .env(
                        super::super::test_support::ROM_CLI_TEST_ADB_SERVER_PID,
                        std::process::id().to_string(),
                    )
                    .env(
                        super::super::test_support::ROM_CLI_TEST_ADB_SERVER_EXECUTABLE,
                        test_adb_path(),
                    );
            }
            if let Some(operation_id) = operation_id {
                child.env(
                    super::super::test_support::ROM_CLI_TEST_OPERATION_ID,
                    operation_id,
                );
            }
            let mut child = child.spawn().unwrap();
            super::super::test_support::wait_for_exit(&mut child);
            serde_json::from_slice(&std::fs::read(&self.result_path).unwrap()).unwrap()
        }
    }
    fn run_isolated_cli(args: &[String]) -> Value {
        IsolatedCli::new().run(args, None, None)
    }

    fn write_cli_request(
        cli: &IsolatedCli,
        operation: RomOperation,
        serial: &str,
        adb_path: PathBuf,
    ) -> PathBuf {
        let source = cli.root().join("rom-source");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("game.rom"), b"reviewed ROM bytes").unwrap();

        let mut request = valid_request();
        request.operation = operation;
        request.source = source;
        request.serial = serial.to_owned();
        request.profile_id = "ayaneo.pocket_s_mini".to_owned();
        request.adb_path = Some(adb_path);
        let request_path = cli.root().join("rom-request.json");
        std::fs::write(&request_path, serde_json::to_vec(&request).unwrap()).unwrap();
        request_path
    }

    fn cli_rom_args(operation: RomOperation, request_path: &Path) -> Vec<String> {
        vec![
            "rom".to_owned(),
            operation_name(operation).to_owned(),
            "--request".to_owned(),
            request_path.to_string_lossy().into_owned(),
        ]
    }

    fn test_adb_path() -> PathBuf {
        std::env::current_exe().unwrap()
    }

    fn create_mismatched_adb_path(cli: &IsolatedCli) -> PathBuf {
        #[cfg(windows)]
        let path = cli.root().join("different-adb.exe");
        #[cfg(not(windows))]
        let path = cli.root().join("different-adb");
        std::fs::write(&path, b"not the process serving the test endpoint").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&path, permissions).unwrap();
        }
        path
    }

    fn assert_request_error(request: &RomRequest, command_operation: RomOperation, expected: &str) {
        let error = validate_request(request, command_operation).unwrap_err();
        assert!(error.contains(expected), "{error}");
    }

    fn reviewed_source_file(length: u64, sha256: &str) -> ReviewedSourceEntry {
        ReviewedSourceEntry {
            relative_path: "game.rom".to_owned(),
            kind: CopyEntryKind::File,
            sha256: Some(sha256.to_owned()),
            length: Some(length),
        }
    }

    fn reviewed_destination_file(length: u64, sha256: &str) -> ReviewedDestinationEntry {
        ReviewedDestinationEntry {
            relative_path: "game.rom".to_owned(),
            kind: CopyEntryKind::File,
            state: DestinationEntryState::File {
                identity: "1:2".to_owned(),
                length,
                sha256: sha256.to_owned(),
            },
        }
    }

    fn device_property_response(release: &str, sdk: &str, abis: &str) -> String {
        format!(
            "SERIAL=device-1\nFINGERPRINT=vendor/device/build\nMANUFACTURER=AYANEO\nBRAND=AYANEO\nMODEL=Pocket S2\nPRODUCT=pocket_s2\nDEVICE=pocket_s2\nBOARD=board\nHARDWARE=hardware\nABIS={abis}\nRELEASE={release}\nSDK={sdk}\n"
        )
    }

    #[test]
    fn request_validation_accepts_add_and_update() {
        for operation in [RomOperation::Add, RomOperation::Update] {
            let mut request = valid_request();
            request.operation = operation;
            validate_request(&request, operation).unwrap();
        }
    }

    #[test]
    fn request_validation_rejects_unsupported_schema_and_operation_mismatch() {
        let mut request = valid_request();
        request.schema_version = 2;
        assert_request_error(&request, RomOperation::Add, "unsupported schemaVersion");

        let request = valid_request();
        assert_request_error(
            &request,
            RomOperation::Update,
            "does not match the CLI command",
        );
    }

    #[test]
    fn request_validation_rejects_relative_source_and_adb_paths() {
        let mut request = valid_request();
        request.source = PathBuf::from("roms");
        assert_request_error(&request, RomOperation::Add, "source must be an absolute");

        let mut request = valid_request();
        request.adb_path = Some(PathBuf::from("adb"));
        assert_request_error(&request, RomOperation::Add, "adbPath must be an absolute");
    }

    #[test]
    fn request_validation_rejects_invalid_serial_and_profile_id() {
        for serial in [String::new(), "x".repeat(513), "device\n1".to_owned()] {
            let mut request = valid_request();
            request.serial = serial;
            assert_request_error(&request, RomOperation::Add, "serial must contain");
        }

        for profile_id in [String::new(), "bad/profile".to_owned(), "x".repeat(129)] {
            let mut request = valid_request();
            request.profile_id = profile_id;
            assert_request_error(&request, RomOperation::Add, "profileId is invalid");
        }
    }

    #[test]
    fn request_validation_rejects_invalid_setup_location() {
        for (id, name, relative_path) in [
            (
                String::new(),
                "Internal".to_owned(),
                PathBuf::from("EmuChef"),
            ),
            (
                "internal".to_owned(),
                "x".repeat(257),
                PathBuf::from("EmuChef"),
            ),
            (
                "internal".to_owned(),
                "Internal".to_owned(),
                PathBuf::from("../outside"),
            ),
            (
                "internal".to_owned(),
                "Internal".to_owned(),
                PathBuf::from("/absolute/path"),
            ),
        ] {
            let mut request = valid_request();
            request.setup_location.id = id;
            request.setup_location.name = name;
            request.setup_location.relative_path = relative_path;
            assert_request_error(&request, RomOperation::Add, "setupLocation");
        }
    }

    #[test]
    fn cli_options_parse_supported_values_and_reject_malformed_arguments() {
        let parsed = parse_cli_options(&[
            "--request".to_owned(),
            "request.json".to_owned(),
            "--review-only".to_owned(),
            "--approve-review".to_owned(),
            "a".repeat(64),
            "--export-evidence".to_owned(),
            "evidence.json".to_owned(),
        ])
        .unwrap();
        assert_eq!(parsed.request, Some(PathBuf::from("request.json")));
        assert!(parsed.review_only);
        assert_eq!(
            parsed.approved_review.as_deref(),
            Some("a".repeat(64).as_str())
        );
        assert_eq!(parsed.evidence_path, Some(PathBuf::from("evidence.json")));

        for (args, expected) in [
            (vec!["--request"], "requires one argument"),
            (
                vec!["--request", "one.json", "--request", "two.json"],
                "may be supplied only once",
            ),
            (
                vec!["--operation-id", "../unsafe"],
                "safe operation identifier",
            ),
            (vec!["--unknown"], "unexpected argument"),
            (
                vec!["--review-only", "--review-only"],
                "unexpected argument",
            ),
        ] {
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            let error = parse_cli_options(&args).unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn destination_state_parser_accepts_absent_directory_and_file() {
        let digest = "a".repeat(64);
        assert_eq!(
            parse_destination_state("ABSENT").unwrap(),
            DestinationEntryState::Absent
        );
        assert_eq!(
            parse_destination_state("DIRECTORY 1:2").unwrap(),
            DestinationEntryState::Directory {
                identity: "1:2".to_owned()
            }
        );
        assert_eq!(
            parse_destination_state(&format!("FILE 1:2 42 {digest}")).unwrap(),
            DestinationEntryState::File {
                identity: "1:2".to_owned(),
                length: 42,
                sha256: digest,
            }
        );
    }

    #[test]
    fn destination_state_parser_rejects_links_unsupported_objects_and_bad_records() {
        let digest = "a".repeat(64);
        for (record, expected) in [
            ("SYMLINK".to_owned(), "symlink"),
            ("OTHER".to_owned(), "unsupported filesystem object"),
            ("DIRECTORY x:2".to_owned(), "malformed data"),
            (format!("FILE 1:2 nope {digest}"), "malformed data"),
            (format!("FILE 1:2 42 {}", "A".repeat(64)), "malformed data"),
            (format!("FILE 1:2 42 {digest} extra"), "malformed data"),
        ] {
            let error = parse_destination_state(&record).unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn destination_manifest_parser_sorts_files_and_directories_under_the_reviewed_root() {
        let destination = "/storage/emulated/0/Games/roms";
        let digest = "a".repeat(64);
        let output = format!(
            "{destination}/ps1\tDIRECTORY\t1:2\n{destination}/old.rom\tFILE\t1:3\t4\t{digest}\n"
        );

        let manifest = parse_destination_manifest(&output, destination).unwrap();

        assert_eq!(manifest.len(), 2);
        assert_eq!(manifest[0].relative_path, "old.rom");
        assert_eq!(manifest[0].kind, CopyEntryKind::File);
        assert_eq!(manifest[1].relative_path, "ps1");
        assert_eq!(manifest[1].kind, CopyEntryKind::Directory);
    }

    #[test]
    fn destination_manifest_parser_rejects_unsafe_or_incomplete_records() {
        let destination = "/storage/emulated/0/Games/roms";
        for (output, expected) in [
            (format!("{destination}/link\tSYMLINK\n"), "symlink"),
            (
                format!("{destination}/socket\tOTHER\n"),
                "unsupported filesystem object",
            ),
            (
                format!("{destination}evil/file\tFILE\t1:2\t1\t{}\n", "a".repeat(64)),
                "escaped its reviewed root",
            ),
            (
                format!("{destination}/bad\tFILE\t1:2\t1\t{}", "a".repeat(64)),
                "truncated record",
            ),
            (
                format!("{destination}/bad\tDIRECTORY\tx:2\n"),
                "malformed data",
            ),
        ] {
            let error = parse_destination_manifest(&output, destination).unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn destination_readback_accepts_matching_file_and_directory_entries() {
        let digest = "b".repeat(64);
        let sources = vec![
            ReviewedSourceEntry {
                relative_path: "roms".to_owned(),
                kind: CopyEntryKind::Directory,
                sha256: None,
                length: None,
            },
            reviewed_source_file(42, &digest),
        ];
        let destinations = vec![
            ReviewedDestinationEntry {
                relative_path: "roms".to_owned(),
                kind: CopyEntryKind::Directory,
                state: DestinationEntryState::Directory {
                    identity: "1:3".to_owned(),
                },
            },
            reviewed_destination_file(42, &digest),
        ];

        verify_destination_readback(&sources, &destinations).unwrap();
    }

    #[test]
    fn destination_union_readback_preserves_baseline_entries_and_lets_source_win() {
        let baseline_digest = "a".repeat(64);
        let source_digest = "b".repeat(64);
        let retained_digest = "c".repeat(64);
        let sources = vec![reviewed_source_file(42, &source_digest)];
        let mut baseline_replacement = reviewed_destination_file(17, &baseline_digest);
        baseline_replacement.relative_path = "game.rom".to_owned();
        let mut destination_only = reviewed_destination_file(8, &retained_digest);
        destination_only.relative_path = "old.rom".to_owned();
        let baseline = vec![baseline_replacement, destination_only.clone()];
        let mut source_result = reviewed_destination_file(42, &source_digest);
        source_result.relative_path = "game.rom".to_owned();
        let readback = vec![source_result, destination_only];

        verify_destination_union_readback(&baseline, &sources, &readback).unwrap();
    }

    #[test]
    fn destination_preconditions_come_from_the_reviewed_tree_manifest() {
        let digest = "a".repeat(64);
        let source = reviewed_source_file(42, &digest);
        let baseline = vec![reviewed_destination_file(42, &digest)];
        let location = valid_request().setup_location;

        let entries = inspect_destination_entries(&location, &[source], &baseline).unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].relative_path, "EmuChef/game.rom");
        assert_eq!(
            entries[0].state,
            DestinationEntryState::File {
                identity: "1:2".to_owned(),
                length: 42,
                sha256: digest,
            }
        );
    }

    #[test]
    fn destination_preconditions_reject_a_file_in_a_source_parent_path() {
        let mut source = reviewed_source_file(42, &"a".repeat(64));
        source.relative_path = "nested/game.rom".to_owned();
        let mut parent = reviewed_destination_file(1, &"b".repeat(64));
        parent.relative_path = "nested".to_owned();
        let location = valid_request().setup_location;

        let error = inspect_destination_entries(&location, &[source], &[parent]).unwrap_err();

        assert!(error.contains("destination parent is a file"), "{error}");
    }

    #[test]
    fn destination_union_readback_rejects_missing_or_unexpected_entries() {
        let source_digest = "b".repeat(64);
        let retained_digest = "c".repeat(64);
        let sources = vec![reviewed_source_file(42, &source_digest)];
        let mut retained = reviewed_destination_file(8, &retained_digest);
        retained.relative_path = "old.rom".to_owned();
        let baseline = vec![retained.clone()];
        let source_result = reviewed_destination_file(42, &source_digest);

        assert!(verify_destination_union_readback(
            &baseline,
            &sources,
            std::slice::from_ref(&source_result),
        )
        .is_err());

        let mut unexpected = reviewed_destination_file(5, &"d".repeat(64));
        unexpected.relative_path = "unexpected.rom".to_owned();
        let readback = vec![source_result, retained, unexpected];
        assert!(verify_destination_union_readback(&baseline, &sources, &readback).is_err());
    }

    #[test]
    fn destination_union_readback_rejects_changed_destination_only_content() {
        let source_digest = "b".repeat(64);
        let retained_digest = "c".repeat(64);
        let sources = vec![reviewed_source_file(42, &source_digest)];
        let mut baseline_retained = reviewed_destination_file(8, &retained_digest);
        baseline_retained.relative_path = "old.rom".to_owned();
        let baseline = vec![baseline_retained];
        let mut actual_retained = reviewed_destination_file(8, &"d".repeat(64));
        actual_retained.relative_path = "old.rom".to_owned();
        let readback = vec![
            reviewed_destination_file(42, &source_digest),
            actual_retained,
        ];

        assert!(verify_destination_union_readback(&baseline, &sources, &readback).is_err());
    }

    #[test]
    fn destination_readback_rejects_a_different_relative_path() {
        let digest = "b".repeat(64);
        let source = reviewed_source_file(42, &digest);
        let mut destination = reviewed_destination_file(42, &digest);
        destination.relative_path = "other.rom".to_owned();

        assert!(verify_destination_readback(&[source], &[destination]).is_err());
    }

    #[test]
    fn destination_readback_rejects_count_type_length_and_digest_mismatches() {
        let digest = "c".repeat(64);
        let source = reviewed_source_file(42, &digest);
        let matching = reviewed_destination_file(42, &digest);
        assert!(verify_destination_readback(&[source.clone()], &[]).is_err());

        let mut wrong_kind = matching.clone();
        wrong_kind.kind = CopyEntryKind::Directory;
        assert!(verify_destination_readback(&[source.clone()], &[wrong_kind]).is_err());

        for destination in [
            reviewed_destination_file(43, &digest),
            reviewed_destination_file(42, &"d".repeat(64)),
            ReviewedDestinationEntry {
                relative_path: "game.rom".to_owned(),
                kind: CopyEntryKind::File,
                state: DestinationEntryState::Directory {
                    identity: "1:2".to_owned(),
                },
            },
        ] {
            assert!(verify_destination_readback(&[source.clone()], &[destination]).is_err());
        }
    }

    #[test]
    fn destination_readback_rejects_missing_source_file_metadata() {
        let source = ReviewedSourceEntry {
            relative_path: "game.rom".to_owned(),
            kind: CopyEntryKind::File,
            sha256: None,
            length: None,
        };
        let destination = reviewed_destination_file(42, &"e".repeat(64));
        let error = verify_destination_readback(&[source], &[destination]).unwrap_err();
        assert!(error.contains("no content digest"), "{error}");

        let mut source = reviewed_source_file(42, &"e".repeat(64));
        source.length = None;
        let destination = reviewed_destination_file(42, &"e".repeat(64));
        let error = verify_destination_readback(&[source], &[destination]).unwrap_err();
        assert!(error.contains("no content length"), "{error}");
    }

    #[test]
    fn source_size_sums_files_and_rejects_overflow() {
        let mut entries = vec![reviewed_source_file(42, &"f".repeat(64))];
        entries.push(ReviewedSourceEntry {
            relative_path: "roms".to_owned(),
            kind: CopyEntryKind::Directory,
            sha256: None,
            length: None,
        });
        assert_eq!(total_source_bytes(&entries).unwrap(), 42);

        entries[0].length = Some(u64::MAX);
        entries[1].length = Some(1);
        assert!(total_source_bytes(&entries).is_err());
    }

    #[test]
    fn json_digest_is_stable_lowercase_sha256() {
        let value = serde_json::json!({"a": 1});
        assert_eq!(
            digest_json(&value).unwrap(),
            "015abd7f5cc57a2dd94b7590f04ad8084273905ee33ec5cebeae62276a97f862"
        );
    }

    #[test]
    fn destination_precondition_binds_absent_directory_and_file_states() {
        assert_eq!(
            destination_precondition(&DestinationEntryState::Absent).unwrap(),
            "absent"
        );
        assert_eq!(
            destination_precondition(&DestinationEntryState::Directory {
                identity: "1:2".to_owned(),
            })
            .unwrap(),
            "directory|1:2"
        );
        assert_eq!(
            destination_precondition(&DestinationEntryState::File {
                identity: "1:3".to_owned(),
                length: 42,
                sha256: "a".repeat(64),
            })
            .unwrap(),
            format!("file|1:3|{}", "a".repeat(64))
        );
    }

    #[test]
    fn relative_source_paths_reject_traversal_and_nonportable_components() {
        validate_relative_source_path("roms/ps1/game.rom").unwrap();
        for path in [
            "",
            "/outside.rom",
            "../outside.rom",
            "roms/../outside.rom",
            "roms//game.rom",
            "roms\\game.rom",
            "roms/game\n.rom",
        ] {
            assert!(validate_relative_source_path(path).is_err(), "{path:?}");
        }
        assert!(validate_relative_source_path(&"x".repeat(256)).is_err());
    }

    #[test]
    fn selected_root_identity_parser_requires_two_numeric_components() {
        assert_eq!(parse_filesystem_identity(" 12:34\n").unwrap(), "12:34");
        for identity in ["", "12", "12:x", ":34", "12:34:56"] {
            assert!(parse_filesystem_identity(identity).is_err(), "{identity:?}");
        }
    }

    #[test]
    fn setup_location_resolution_is_bounded_to_internal_shared_storage() {
        let mut location = valid_request().setup_location;
        assert_eq!(
            resolve_destination(&location).unwrap(),
            "/storage/emulated/0/EmuChef"
        );

        location.volume_kind = VolumeKind::Removable;
        assert!(resolve_destination(&location)
            .unwrap_err()
            .contains("removable Setup Locations"));

        location.volume_kind = VolumeKind::InternalShared;
        location.relative_path = PathBuf::from("../outside");
        assert!(resolve_destination(&location)
            .unwrap_err()
            .contains("unsafe component"));
    }

    #[test]
    fn reconcile_request_reader_validates_bounded_request_files() {
        let temporary = tempfile::tempdir().unwrap();
        let request_path = temporary.path().join("request.json");
        let request = valid_request();
        std::fs::write(&request_path, serde_json::to_vec(&request).unwrap()).unwrap();
        assert_eq!(read_request_for_reconcile(&request_path).unwrap(), request);

        std::fs::write(&request_path, b"not-json").unwrap();
        assert!(read_request_for_reconcile(&request_path).is_err());

        std::fs::write(&request_path, vec![b'x'; MAX_REQUEST_BYTES as usize + 1]).unwrap();
        assert!(read_request_for_reconcile(&request_path)
            .unwrap_err()
            .contains("64 KiB limit"));
    }

    #[test]
    fn explicit_review_approval_must_match_the_current_digest() {
        let digest = "a".repeat(64);
        let review = super::super::reviewed::Review::with_test_digest(digest.clone());
        confirm_review(&review, Some(&digest)).unwrap();
        assert!(confirm_review(&review, Some(&"b".repeat(64))).is_err());
        assert!(confirm_review(&review, Some(&"A".repeat(64))).is_err());
        if !std::io::stdin().is_terminal() {
            assert!(confirm_review(&review, None)
                .unwrap_err()
                .contains("noninteractive ROM mutation"));
        }
    }

    #[test]
    fn helper_acknowledgement_rejects_malformed_and_non_utf8_output() {
        assert!(
            parse_bootstrap_ack(b"READY other\nBOOTSTRAP_OK other 1:2\n", "expected")
                .unwrap_err()
                .contains("malformed acknowledgement")
        );
        assert!(parse_bootstrap_ack(&[0xff], "expected")
            .unwrap_err()
            .contains("non-UTF-8"));
    }

    #[test]
    fn helper_lookup_rejects_an_unsupported_abi() {
        assert!(embedded_android_helper("unsupported-abi").is_err());
    }

    #[test]
    fn helper_commands_bind_reviewed_paths_and_cleanup_identity() {
        let digest = "a".repeat(64);
        assert_eq!(
            helper_publish_stream_command(
                "/tmp/helper",
                "/storage/emulated/0",
                "1:2",
                "/tmp/stage",
                "roms/game.rom",
                "absent",
                &digest,
                "op-1",
                42,
            ),
            format!(
                "'/tmp/helper' '/storage/emulated/0' '/storage/emulated/0' '1:2' '/tmp/stage' publish-stream 'roms/game.rom' 'absent' {digest} op-1 42"
            )
        );
        assert_eq!(
            helper_publish_directory_command(
                "/tmp/helper",
                "/storage/emulated/0",
                "1:2",
                "/tmp/stage",
                "roms",
                "op-1",
            ),
            "'/tmp/helper' '/storage/emulated/0' '/storage/emulated/0' '1:2' '/tmp/stage' publish-directory 'roms' absent op-1"
        );

        let cleanup = cleanup_command("/tmp/remote", "1:2", "op-1");
        assert!(cleanup.contains("test ! -L '/tmp/remote'"));
        assert!(cleanup.contains("test \"$identity\" = '1:2'"));
        assert!(cleanup.contains("toybox rm -r '/tmp/remote'"));
        assert!(cleanup.contains("CLEANED op-1"));
    }

    #[cfg(unix)]
    #[test]
    fn source_collection_records_file_digest_length_and_directories() {
        let temporary = tempfile::tempdir().unwrap();
        let rom_directory = temporary.path().join("roms");
        std::fs::create_dir(&rom_directory).unwrap();
        std::fs::write(rom_directory.join("game.rom"), b"ROM!").unwrap();
        let source = ReviewedSourceTree::open(temporary.path()).unwrap();

        let entries = collect_source_entries(&source).unwrap();
        let directory = entries
            .iter()
            .find(|entry| entry.relative_path == "roms")
            .unwrap();
        assert_eq!(directory.kind, CopyEntryKind::Directory);
        assert_eq!(directory.sha256, None);
        assert_eq!(directory.length, None);

        let file = entries
            .iter()
            .find(|entry| entry.relative_path == "roms/game.rom")
            .unwrap();
        assert_eq!(file.kind, CopyEntryKind::File);
        assert_eq!(file.length, Some(4));
        assert!(file.sha256.as_deref().is_some_and(is_sha256));
    }

    #[cfg(windows)]
    #[test]
    fn windows_reviewed_source_fails_closed_without_file_identity() {
        let temporary = tempfile::tempdir().unwrap();
        let source_directory = temporary.path().join("roms");
        std::fs::create_dir(&source_directory).unwrap();
        std::fs::write(source_directory.join("game.rom"), b"ROM!").unwrap();

        let error = match ReviewedSourceTree::open(&source_directory) {
            Ok(_) => panic!("reviewed source should reject missing Windows file identity"),
            Err(error) => error,
        };
        assert!(
            error.contains("reviewed ROM source file identity changed"),
            "{error}"
        );
    }

    #[test]
    fn device_property_parser_rejects_incomplete_duplicate_malformed_and_unbounded_data() {
        let valid = device_property_response("14.0", "34", "arm64-v8a");
        let cases = [
            (valid.replace("SDK=34\n", ""), "complete identity set"),
            (format!("{valid}EXTRA=value\n"), "complete identity set"),
            (format!("{valid}SDK=34\n"), "duplicate key"),
            (valid.replace("SDK=34\n", "not-a-property\n"), "malformed"),
            (
                valid.replace(
                    "MODEL=Pocket S2\n",
                    &format!("MODEL={}\n", "x".repeat(1025)),
                ),
                "review bound",
            ),
            (
                valid.replace("MODEL=Pocket S2\n", "MODEL=bad\tmodel\n"),
                "review bound",
            ),
        ];
        for (response, expected) in cases {
            let error = parse_device_properties(response.as_bytes()).unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
        assert!(parse_device_properties(&[0xff])
            .unwrap_err()
            .contains("not UTF-8"));
    }

    #[test]
    fn device_facts_validate_release_and_api_level_and_deduplicate_abis() {
        let values = parse_device_properties(
            device_property_response("14.0", "34", "arm64-v8a,arm64-v8a,x86_64").as_bytes(),
        )
        .unwrap();
        let facts = device_facts_from_properties(values, "device-1").unwrap();
        assert_eq!(facts.android_version, Some(14));
        assert_eq!(facts.android_api_level, Some(34));
        assert_eq!(
            facts.abis,
            vec!["arm64-v8a".to_owned(), "x86_64".to_owned()]
        );

        for (release, sdk, expected) in [
            ("unknown", "34", "release version"),
            ("0", "34", "release version"),
            ("14", "bad", "API level"),
            ("14", "0", "API level"),
        ] {
            let values = parse_device_properties(
                device_property_response(release, sdk, "arm64-v8a").as_bytes(),
            )
            .unwrap();
            let error = device_facts_from_properties(values, "device-1").unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn shell_identity_lines_trim_terminators_and_reject_non_utf8() {
        assert_eq!(trim_line(b"2000\r\n").unwrap(), "2000");
        assert!(trim_line(&[0xff])
            .unwrap_err()
            .contains("non-UTF-8 identity output"));
    }

    #[test]
    fn profile_match_accepts_an_eligible_profile_and_rejects_unknown_selection() {
        let facts = DetectedDeviceFacts {
            serial: Some("device-1".to_owned()),
            manufacturer: Some("AYANEO".to_owned()),
            brand: Some("AYANEO".to_owned()),
            model: Some("Pocket S2".to_owned()),
            android_version: Some(14),
            ..DetectedDeviceFacts::default()
        };
        assert_eq!(
            require_profile_match("ayaneo.pocket_s2", &facts).unwrap(),
            "AYANEO Pocket S2"
        );
        assert!(require_profile_match("ayaneo.generic", &facts)
            .unwrap_err()
            .contains("not an eligible match"));
        assert!(require_profile_match("unknown.profile", &facts)
            .unwrap_err()
            .contains("not present in the authored catalog"));
    }

    #[test]
    fn json_output_preserves_exit_code_and_emits_one_json_document() {
        let value = serde_json::json!({"result":"ok"});
        let output = json_output(value.clone(), 7);
        assert_eq!(output.exit_code, 7);
        assert_eq!(
            serde_json::from_str::<Value>(&output.stdout).unwrap(),
            value
        );
        assert!(output.stderr.is_empty());
    }

    #[test]
    fn operation_names_match_the_cli_add_update_commands() {
        assert_eq!(operation_name(RomOperation::Add), "add");
        assert_eq!(operation_name(RomOperation::Update), "update");
    }

    #[test]
    fn cli_reports_usage_for_missing_or_unknown_rom_commands() {
        let output = run_cli(&[]);
        assert_eq!(output.exit_code, 2);
        assert!(output.stderr.contains(&engine_usage()));

        for args in [vec!["rom"], vec!["rom", "unknown"]] {
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            let output = run_cli(&args);
            assert_eq!(output.exit_code, 2);
            assert!(output.stderr.contains(&rom_usage()));
        }
    }

    #[test]
    fn inspect_and_reconcile_reject_mutation_options_before_engine_access() {
        let inspect = run_inspect(&[]);
        assert_eq!(inspect.exit_code, 2);
        assert!(inspect.stderr.contains("inspect requires --operation-id"));

        let inspect = run_inspect(&["--request".to_owned(), "request.json".to_owned()]);
        assert_eq!(inspect.exit_code, 2);
        assert!(inspect
            .stderr
            .contains("inspect accepts only --operation-id"));

        let reconcile = run_reconcile(&[]);
        assert_eq!(reconcile.exit_code, 2);
        assert!(reconcile
            .stderr
            .contains("reconcile requires --operation-id"));

        let reconcile = run_reconcile(&["--operation-id".to_owned(), "rom-op-1".to_owned()]);
        assert_eq!(reconcile.exit_code, 2);
        assert!(reconcile.stderr.contains("reconcile requires --request"));

        let reconcile = run_reconcile(&[
            "--operation-id".to_owned(),
            "rom-op-1".to_owned(),
            "--review-only".to_owned(),
        ]);
        assert_eq!(reconcile.exit_code, 2);
        assert!(reconcile.stderr.contains("read-only"));
    }

    #[test]
    fn inspect_and_reconcile_cli_open_an_isolated_engine_without_device_access() {
        let inspect = run_isolated_cli(&[
            "rom".to_owned(),
            "inspect".to_owned(),
            "--operation-id".to_owned(),
            "rom-op-1".to_owned(),
        ]);
        assert_eq!(inspect["exitCode"], 1, "inspect output: {inspect}");
        assert!(inspect["stderr"]
            .as_str()
            .unwrap()
            .contains("cannot inspect ROM operation"));

        let temporary = tempfile::tempdir().unwrap();
        let source_directory = temporary.path().join("roms");
        std::fs::create_dir(&source_directory).unwrap();
        let request_path = temporary.path().join("request.json");
        let mut request = valid_request();
        request.source = source_directory;
        std::fs::write(&request_path, serde_json::to_vec(&request).unwrap()).unwrap();
        let reconcile = run_isolated_cli(&[
            "rom".to_owned(),
            "reconcile".to_owned(),
            "--operation-id".to_owned(),
            "rom-op-1".to_owned(),
            "--request".to_owned(),
            request_path.to_string_lossy().into_owned(),
        ]);
        assert_eq!(reconcile["exitCode"], 1, "reconcile output: {reconcile}");
        assert!(reconcile["stderr"]
            .as_str()
            .unwrap()
            .contains("cannot inspect ROM operation"));
    }

    // Windows source and process identity eligibility remains unestablished.
    #[cfg(not(target_os = "windows"))]
    #[test]
    fn cli_rejects_a_test_server_whose_process_identity_does_not_match_adb_path() {
        let cli = IsolatedCli::new();
        let server = FakeAdbServer::start(
            "device-identity-mismatch",
            ServerBehavior::Stable,
            Vec::new(),
        );
        let request = write_cli_request(
            &cli,
            RomOperation::Add,
            "device-identity-mismatch",
            create_mismatched_adb_path(&cli),
        );
        let args = {
            let mut args = cli_rom_args(RomOperation::Add, &request);
            args.push("--review-only".to_owned());
            args
        };

        let result = cli.run(&args, Some(server.endpoint()), None);
        assert_ne!(
            result["exitCode"], 0,
            "CLI unexpectedly accepted the server: {result}"
        );
        assert!(result["stderr"]
            .as_str()
            .unwrap()
            .contains("cannot use pinned ADB server"));
        let observed = server.snapshot();
        assert!(observed.host_requests.is_empty());
        assert_eq!(observed.publish_dispatches, 0);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn cli_rejects_a_transport_id_that_changes_during_review() {
        let cli = IsolatedCli::new();
        let server = FakeAdbServer::start(
            "device-transport-change",
            ServerBehavior::ChangeTransportAfterFirstListing,
            Vec::new(),
        );
        let request = write_cli_request(
            &cli,
            RomOperation::Add,
            "device-transport-change",
            test_adb_path(),
        );
        let mut args = cli_rom_args(RomOperation::Add, &request);
        args.push("--review-only".to_owned());

        let result = cli.run(
            &args,
            Some(server.endpoint()),
            Some("rom-cli-transport-change"),
        );
        let observed = server.snapshot();
        assert_ne!(
            result["exitCode"], 0,
            "CLI unexpectedly accepted the changed transport: {result}; fake ADB: {observed:?}"
        );
        assert!(observed.transport_listing_requests >= 2);
        assert_eq!(observed.publish_dispatches, 0);
        assert!(!observed
            .shell_commands
            .iter()
            .any(|command| command.contains("publish-stream")));
    }

    #[cfg(all(
        feature = "real-execution",
        feature = "android-copy-commit-helper",
        not(target_os = "windows")
    ))]
    #[test]
    fn cli_add_and_update_admit_transfer_verify_settle_and_export_evidence() {
        for operation in [RomOperation::Add, RomOperation::Update] {
            let cli = IsolatedCli::new();
            let serial = "device-success";
            let operation_id = match operation {
                RomOperation::Add => "rom-cli-add-success",
                RomOperation::Update => "rom-cli-update-success",
            };
            let mut initial_files = vec![("EmuChef/keep.bin".to_owned(), b"keep me".to_vec())];
            if operation == RomOperation::Update {
                initial_files.push(("EmuChef/game.rom".to_owned(), b"old ROM bytes".to_vec()));
            }
            let server = FakeAdbServer::start(serial, ServerBehavior::Stable, initial_files);
            assert_ne!(server.endpoint().port(), 5037);
            let request = write_cli_request(&cli, operation, serial, test_adb_path());

            let mut review_args = cli_rom_args(operation, &request);
            review_args.push("--review-only".to_owned());
            let review_result = cli.run(&review_args, Some(server.endpoint()), Some(operation_id));
            assert_eq!(
                review_result["exitCode"],
                0,
                "review failed: {review_result}; fake ADB: {:?}",
                server.snapshot()
            );
            let review: Value =
                serde_json::from_str(review_result["stdout"].as_str().unwrap()).unwrap();
            assert_eq!(review["mutationEligible"], true, "review: {review}");
            let review_digest = review["reviewDigest"].as_str().unwrap();

            let evidence_path = cli.root().join("qualification-evidence.json");
            let mut mutation_args = cli_rom_args(operation, &request);
            mutation_args.extend([
                "--approve-review".to_owned(),
                review_digest.to_owned(),
                "--export-evidence".to_owned(),
                evidence_path.to_string_lossy().into_owned(),
            ]);
            let mutation_result =
                cli.run(&mutation_args, Some(server.endpoint()), Some(operation_id));
            assert_eq!(
                mutation_result["exitCode"],
                0,
                "approved CLI workflow failed: {mutation_result}; fake ADB: {:?}",
                server.snapshot()
            );
            let outcome: Value =
                serde_json::from_str(mutation_result["stdout"].as_str().unwrap()).unwrap();
            assert_eq!(outcome["outcome"], "settled");
            assert_eq!(outcome["evidenceExported"], true);
            assert!(evidence_path.is_file());

            let inspection = cli.run(
                &[
                    "rom".to_owned(),
                    "inspect".to_owned(),
                    "--operation-id".to_owned(),
                    operation_id.to_owned(),
                ],
                None,
                None,
            );
            assert_eq!(inspection["exitCode"], 0, "inspect failed: {inspection}");
            let inspection: Value =
                serde_json::from_str(inspection["stdout"].as_str().unwrap()).unwrap();
            assert_eq!(inspection["status"], "settled");
            assert!(inspection["receipt"].is_object());

            let observed = server.snapshot();
            assert!(observed.failures.is_empty(), "{:?}", observed.failures);
            assert_eq!(observed.publish_dispatches, 1);
            assert_eq!(
                observed.published_payloads,
                vec![b"reviewed ROM bytes".to_vec()]
            );
            assert!(observed.helper_payload_bytes > 0);
            assert_eq!(
                observed.files.get("EmuChef/game.rom").map(Vec::as_slice),
                Some(b"reviewed ROM bytes".as_slice())
            );
            assert_eq!(
                observed.files.get("EmuChef/keep.bin").map(Vec::as_slice),
                Some(b"keep me".as_slice())
            );
        }
    }

    #[cfg(all(
        feature = "real-execution",
        feature = "android-copy-commit-helper",
        not(target_os = "windows")
    ))]
    #[test]
    fn cli_retains_an_unresolved_obligation_after_disconnect_post_dispatch() {
        let cli = IsolatedCli::new();
        let serial = "device-disconnect";
        let operation_id = "rom-cli-disconnect";
        let server = FakeAdbServer::start(
            serial,
            ServerBehavior::DisconnectAfterPublishDispatch,
            vec![("EmuChef/keep.bin".to_owned(), b"keep me".to_vec())],
        );
        let request = write_cli_request(&cli, RomOperation::Add, serial, test_adb_path());
        let mut review_args = cli_rom_args(RomOperation::Add, &request);
        review_args.push("--review-only".to_owned());
        let review_result = cli.run(&review_args, Some(server.endpoint()), Some(operation_id));
        assert_eq!(
            review_result["exitCode"],
            0,
            "review failed: {review_result}; fake ADB: {:?}",
            server.snapshot()
        );
        let review: Value =
            serde_json::from_str(review_result["stdout"].as_str().unwrap()).unwrap();
        let mut mutation_args = cli_rom_args(RomOperation::Add, &request);
        mutation_args.extend([
            "--approve-review".to_owned(),
            review["reviewDigest"].as_str().unwrap().to_owned(),
        ]);

        let mutation_result = cli.run(&mutation_args, Some(server.endpoint()), Some(operation_id));
        assert_eq!(
            mutation_result["exitCode"],
            1,
            "disconnect was treated as settled: {mutation_result}; fake ADB: {:?}",
            server.snapshot()
        );
        let outcome: Value =
            serde_json::from_str(mutation_result["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(outcome["outcome"], "unresolved");

        let inspection = cli.run(
            &[
                "rom".to_owned(),
                "inspect".to_owned(),
                "--operation-id".to_owned(),
                operation_id.to_owned(),
            ],
            None,
            None,
        );
        assert_eq!(inspection["exitCode"], 0, "inspect failed: {inspection}");
        let inspection: Value =
            serde_json::from_str(inspection["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(inspection["status"], "unresolved");
        assert!(inspection["receipt"].is_null());
        assert!(!inspection["phases"].as_array().unwrap().is_empty());
        let observed = server.snapshot();
        assert_eq!(observed.publish_dispatches, 1);
        assert_eq!(
            observed.files.get("EmuChef/game.rom").map(Vec::as_slice),
            Some(b"reviewed ROM bytes".as_slice())
        );
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn concurrent_cli_harnesses_use_distinct_loopback_endpoints_and_state() {
        let left_cli = IsolatedCli::new();
        let right_cli = IsolatedCli::new();
        assert_ne!(left_cli.safety_state, right_cli.safety_state);
        let left_server =
            FakeAdbServer::start("device-concurrent-left", ServerBehavior::Stable, Vec::new());
        let right_server = FakeAdbServer::start(
            "device-concurrent-right",
            ServerBehavior::Stable,
            Vec::new(),
        );
        let left_endpoint = left_server.endpoint();
        let right_endpoint = right_server.endpoint();
        assert_ne!(left_endpoint, right_endpoint);
        assert_ne!(left_endpoint.port(), 5037);
        assert_ne!(right_endpoint.port(), 5037);
        let left_request = write_cli_request(
            &left_cli,
            RomOperation::Add,
            "device-concurrent-left",
            test_adb_path(),
        );
        let right_request = write_cli_request(
            &right_cli,
            RomOperation::Add,
            "device-concurrent-right",
            test_adb_path(),
        );
        let mut left_args = cli_rom_args(RomOperation::Add, &left_request);
        left_args.push("--review-only".to_owned());
        let mut right_args = cli_rom_args(RomOperation::Add, &right_request);
        right_args.push("--review-only".to_owned());

        let left = std::thread::spawn(move || left_cli.run(&left_args, Some(left_endpoint), None));
        let right =
            std::thread::spawn(move || right_cli.run(&right_args, Some(right_endpoint), None));
        let left_result = left.join().unwrap();
        let right_result = right.join().unwrap();
        assert_eq!(left_result["exitCode"], 0, "left CLI failed: {left_result}");
        assert_eq!(
            right_result["exitCode"], 0,
            "right CLI failed: {right_result}"
        );
        let left_review: Value =
            serde_json::from_str(left_result["stdout"].as_str().unwrap()).unwrap();
        let right_review: Value =
            serde_json::from_str(right_result["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(left_review["device"]["serial"], "device-concurrent-left");
        assert_eq!(right_review["device"]["serial"], "device-concurrent-right");
        assert!(left_server.snapshot().failures.is_empty());
        assert!(right_server.snapshot().failures.is_empty());
    }
}
