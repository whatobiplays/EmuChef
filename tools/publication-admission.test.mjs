import assert from "node:assert/strict";
import { test } from "node:test";

import { evaluatePublicationAdmission } from "./publication-admission-policy.mjs";

const REPOSITORY_ID = 1_192_019_359;
const OWNER_ID = 219_249_021;
const REVISION = "e2b74a91cc566920b4c8b484812bc28c41588030";
const DIGEST = `sha256:${"a".repeat(64)}`;
const ENGINE_IDENTITY = {
  source: REVISION,
  dependencies: `sha256:${"c".repeat(64)}`,
  features: ["android", "safe-storage"],
  target: "aarch64-linux-android",
  toolchain: "ndk-r27",
  helpers: { arm64: `sha256:${"d".repeat(64)}` },
};
const CLI_IDENTITY = {
  source: REVISION,
  dependencies: `sha256:${"e".repeat(64)}`,
  features: ["operator"],
  target: "host-independent",
  toolchain: "rust-1.88",
};
const NOW = "2026-11-30T12:00:00.000Z";

function validEvidence() {
  return {
    repository: {
      id: REPOSITORY_ID,
      ownerId: OWNER_ID,
      ownerType: "User",
      defaultBranch: "main",
    },
    invocation: {
      event: "workflow_dispatch",
      runId: 700,
      runAttempt: 1,
      contextRunId: 700,
      contextRunAttempt: 1,
      actorId: OWNER_ID,
      triggeringActorId: OWNER_ID,
      workflowId: 97,
      workflowPath: ".github/workflows/publication-admission.yml",
      workflowSha: REVISION,
      headSha: REVISION,
    },
    approval: { explicit: true },
    candidate: {
      kind: "engine",
      revision: REVISION,
      sourceRunId: 200,
      sourceRunAttempt: 1,
      artifact: { id: 300, digest: DIGEST },
      engineIdentity: ENGINE_IDENTITY,
      operatorCliIdentity: CLI_IDENTITY,
      releaseScope: "engine-preview",
    },
    sourceRun: {
      id: 200,
      runAttempt: 1,
      repositoryId: REPOSITORY_ID,
      headSha: REVISION,
      headBranch: "main",
      workflowId: 42,
      workflowPath: ".github/workflows/emuchef-execution-feature-matrix.yml",
      status: "completed",
      conclusion: "success",
      updatedAt: NOW,
    },
    artifact: {
      id: 300,
      digest: DIGEST,
      downloadedDigest: DIGEST,
      createdAt: NOW,
      expired: false,
      repositoryId: REPOSITORY_ID,
      workflowRunId: 200,
      headSha: REVISION,
      manifest: {
        schemaVersion: 1,
        candidate: {
          kind: "engine",
          revision: REVISION,
          engineIdentity: ENGINE_IDENTITY,
          operatorCliIdentity: CLI_IDENTITY,
          releaseScope: "engine-preview",
        },
        qualification: {
          runId: 200,
          runAttempt: 1,
          workflowId: 42,
          workflowPath: ".github/workflows/emuchef-execution-feature-matrix.yml",
          createdAt: NOW,
        },
      },
    },
    checks: [
      {
        name: "engine-build",
        status: "completed",
        conclusion: "success",
        headSha: REVISION,
        runId: 200,
        runAttempt: 1,
      },
      {
        name: "engine-qualification",
        status: "completed",
        conclusion: "success",
        headSha: REVISION,
        runId: 200,
        runAttempt: 1,
      },
    ],
    securityAuthority: { configured: true },
    publicationEnabled: true,
    now: NOW,
  };
}

function denialCodes(input) {
  return new Set(evaluatePublicationAdmission(input).denials.map(({ code }) => code));
}

test("a complete Engine candidate remains denied while publication is frozen", () => {
  const result = evaluatePublicationAdmission(validEvidence());

  assert.equal(result.admitted, false);
  assert.equal(result.predicates.evidenceValid, true);
  assert.equal(result.predicates.sourceWorkflowTrusted, true);
  assert.equal(result.predicates.ownerAuthorized, true);
  assert.equal(result.predicates.publicationEnabled, false);
  assert.equal(result.predicates.securityAuthorityConfigured, false);
  assert.ok(result.denials.some(({ code }) => code === "publication_frozen"));
  assert.ok(result.denials.some(({ code }) => code === "security_authority_unconfigured"));
  assert.deepEqual(result.authorizationBinding, {
    explicitApproval: true,
    actorId: OWNER_ID,
    workflowId: 97,
    workflowPath: ".github/workflows/publication-admission.yml",
    workflowSha: REVISION,
    runId: 700,
    runAttempt: 1,
    contextRunId: 700,
    contextRunAttempt: 1,
    candidateRevision: REVISION,
    sourceRunId: 200,
    sourceRunAttempt: 1,
    artifactId: 300,
    artifactDigest: DIGEST,
    engineIdentity: ENGINE_IDENTITY,
    operatorCliIdentity: CLI_IDENTITY,
    releaseScope: "engine-preview",
  });
});

test("Engine qualification runs from another branch are not trusted", () => {
  const input = validEvidence();
  input.sourceRun.headBranch = "feature/untrusted-workflow";

  assert.ok(denialCodes(input).has("source_workflow_untrusted"));
});

test("frozen GUI applications and Config Editor candidates are rejected independently", () => {
  for (const [kind, expectedCode] of [
    ["gui_app", "frozen_gui_application"],
    ["config_editor", "frozen_config_editor"],
  ]) {
    const input = validEvidence();
    input.candidate.kind = kind;
    input.artifact.manifest.candidate.kind = kind;

    assert.ok(denialCodes(input).has(expectedCode));
    assert.ok(denialCodes(input).has("publication_frozen"));
  }
});

test("an unqualified Engine candidate is denied", () => {
  const input = validEvidence();
  input.sourceRun.conclusion = "failure";

  const result = evaluatePublicationAdmission(input);

  assert.equal(result.predicates.sourceRunSuccessful, false);
  assert.ok(result.denials.some(({ code }) => code === "source_run_unsuccessful"));
});

test("missing and unsuccessful checks are both reported", () => {
  const missing = validEvidence();
  missing.checks = [];
  assert.ok(denialCodes(missing).has("required_check_missing"));

  const unsuccessful = validEvidence();
  unsuccessful.checks[1].conclusion = "failure";
  assert.ok(denialCodes(unsuccessful).has("required_check_unsuccessful"));
});

test("candidate metadata cannot choose the workflow or shrink the authenticated checks", () => {
  const wrongWorkflow = validEvidence();
  wrongWorkflow.sourceRun.workflowPath = ".github/workflows/untrusted.yml";
  wrongWorkflow.artifact.manifest.qualification.workflowPath = ".github/workflows/untrusted.yml";
  assert.ok(denialCodes(wrongWorkflow).has("candidate_manifest_mismatch"));

  const candidateSelectedChecks = validEvidence();
  candidateSelectedChecks.artifact.manifest.qualification.requiredChecks = ["engine-build"];
  candidateSelectedChecks.checks[1].conclusion = "failure";
  assert.ok(denialCodes(candidateSelectedChecks).has("required_check_unsuccessful"));
});

test("candidate and artifact identity mismatches are rejected", () => {
  const input = validEvidence();
  input.artifact.manifest.candidate.engineIdentity = "engine:unexpected";
  input.artifact.downloadedDigest = `sha256:${"b".repeat(64)}`;

  const codes = denialCodes(input);
  assert.ok(codes.has("engine_identity_mismatch"));
  assert.ok(codes.has("artifact_digest_mismatch"));
});

test("candidate evidence expires after the 15-minute limit", () => {
  const atLimit = validEvidence();
  const atLimitTime = new Date(Date.parse(NOW) - 15 * 60 * 1000).toISOString();
  atLimit.sourceRun.updatedAt = atLimitTime;
  atLimit.artifact.createdAt = atLimitTime;
  assert.ok(!denialCodes(atLimit).has("evidence_stale"));

  const overLimit = validEvidence();
  const overLimitTime = new Date(Date.parse(NOW) - 15 * 60 * 1000 - 1).toISOString();
  overLimit.sourceRun.updatedAt = overLimitTime;
  assert.ok(denialCodes(overLimit).has("evidence_stale"));

  const staleArtifact = validEvidence();
  staleArtifact.artifact.createdAt = overLimitTime;
  assert.ok(denialCodes(staleArtifact).has("evidence_stale"));
});

test("a fresh manifest cannot refresh an old authenticated source run", () => {
  const input = validEvidence();
  const staleTime = new Date(Date.parse(NOW) - 15 * 60 * 1000 - 1).toISOString();
  input.sourceRun.updatedAt = staleTime;

  assert.equal(input.artifact.manifest.qualification.createdAt, NOW);
  assert.ok(denialCodes(input).has("evidence_stale"));
});

test("missing explicit approval and an unauthorized actor are separate denials", () => {
  const missingApproval = validEvidence();
  missingApproval.approval.explicit = false;
  assert.ok(denialCodes(missingApproval).has("owner_approval_missing"));

  const unauthorized = validEvidence();
  unauthorized.invocation.actorId = OWNER_ID + 1;
  assert.ok(denialCodes(unauthorized).has("owner_actor_unauthorized"));
});

test("candidate revision, CLI identity, and release scope must match artifact evidence", () => {
  const input = validEvidence();
  input.candidate.revision = "b476000000000000000000000000000000000000";
  input.candidate.operatorCliIdentity = { ...CLI_IDENTITY, source: "unexpected" };
  input.candidate.releaseScope = "general-release";

  const codes = denialCodes(input);
  assert.ok(codes.has("candidate_revision_mismatch"));
  assert.ok(codes.has("operator_cli_identity_mismatch"));
  assert.ok(codes.has("release_scope_mismatch"));
});

test("reruns and workflow identity mismatches cannot reuse owner authorization", () => {
  const rerun = validEvidence();
  rerun.invocation.runAttempt = 2;
  rerun.sourceRun.runAttempt = 2;
  rerun.artifact.manifest.qualification.runAttempt = 2;
  rerun.checks.forEach((check) => { check.runAttempt = 2; });
  assert.ok(denialCodes(rerun).has("workflow_rerun_rejected"));

  const wrongWorkflow = validEvidence();
  wrongWorkflow.invocation.workflowPath = ".github/workflows/other.yml";
  assert.ok(denialCodes(wrongWorkflow).has("workflow_identity_mismatch"));
});

test("security authority stays a separate required predicate", () => {
  const input = validEvidence();
  input.securityAuthority.configured = true;
  input.publicationEnabled = true;

  const result = evaluatePublicationAdmission(input);

  assert.equal(result.predicates.securityAuthorityConfigured, false);
  assert.ok(result.denials.some(({ code }) => code === "security_authority_unconfigured"));
});

test("malformed run, actor, artifact, and manifest bindings each fail their own gate", () => {
  const cases = [
    ["non-dispatch event", (input) => { input.invocation.event = "push"; }, "owner_authorization_invalid"],
    ["organization owner", (input) => { input.repository.ownerType = "Organization"; }, "owner_actor_unauthorized"],
    ["missing owner ID", (input) => { input.repository.ownerId = 0; }, "owner_actor_unauthorized"],
    ["different triggering actor", (input) => { input.invocation.triggeringActorId += 1; }, "owner_actor_unauthorized"],
    ["source rerun", (input) => { input.sourceRun.runAttempt = 2; }, "workflow_rerun_rejected"],
    ["manifest rerun", (input) => { input.artifact.manifest.qualification.runAttempt = 2; }, "workflow_rerun_rejected"],
    ["unknown workflow ID", (input) => { input.invocation.workflowId = 0; }, "workflow_identity_mismatch"],
    ["different run context", (input) => { input.invocation.contextRunId += 1; }, "workflow_identity_mismatch"],
    ["different context attempt", (input) => { input.invocation.contextRunAttempt += 1; }, "workflow_identity_mismatch"],
    ["invalid workflow SHA", (input) => { input.invocation.workflowSha = "short"; }, "workflow_identity_mismatch"],
    ["candidate revision is not a full SHA", (input) => { input.candidate.revision = "short"; }, "candidate_revision_invalid"],
    ["different source run", (input) => { input.candidate.sourceRunId += 1; }, "source_run_identity_mismatch"],
    ["different source attempt", (input) => { input.candidate.sourceRunAttempt += 1; }, "source_run_identity_mismatch"],
    ["different source repository", (input) => { input.sourceRun.repositoryId += 1; }, "source_run_identity_mismatch"],
    ["source run still running", (input) => { input.sourceRun.status = "in_progress"; }, "source_run_unsuccessful"],
    ["artifact belongs to another repository", (input) => { input.artifact.repositoryId += 1; }, "source_run_identity_mismatch"],
    ["different artifact ID", (input) => { input.artifact.id += 1; }, "artifact_digest_mismatch"],
    ["invalid artifact digest", (input) => { input.artifact.digest = "invalid"; }, "artifact_digest_mismatch"],
    ["expired artifact", (input) => { input.artifact.expired = true; }, "artifact_digest_mismatch"],
    ["unsupported manifest schema", (input) => { input.artifact.manifest.schemaVersion = 2; }, "candidate_manifest_mismatch"],
    ["different manifest run", (input) => { input.artifact.manifest.qualification.runId += 1; }, "candidate_manifest_mismatch"],
    ["different manifest workflow", (input) => { input.artifact.manifest.qualification.workflowId += 1; }, "candidate_manifest_mismatch"],
    ["different manifest workflow path", (input) => { input.artifact.manifest.qualification.workflowPath = "other.yml"; }, "candidate_manifest_mismatch"],
    ["manifest candidate surface differs", (input) => { input.artifact.manifest.candidate.kind = "config_editor"; }, "candidate_kind_unsupported"],
    ["unknown candidate surface", (input) => { input.candidate.kind = "other"; input.artifact.manifest.candidate.kind = "other"; }, "candidate_kind_unsupported"],
    ["invalid CLI identity", (input) => { input.candidate.operatorCliIdentity = null; }, "operator_cli_identity_mismatch"],
    ["empty release scope", (input) => { input.candidate.releaseScope = ""; }, "release_scope_mismatch"],
    ["invalid run evidence time", (input) => { input.sourceRun.updatedAt = "invalid"; }, "evidence_stale"],
    ["future run evidence", (input) => { input.sourceRun.updatedAt = "2026-12-01T00:00:00.000Z"; }, "evidence_stale"],
    ["check belongs to another run", (input) => { input.checks[0].runId += 1; }, "required_check_identity_mismatch"],
    ["check belongs to another attempt", (input) => { input.checks[0].runAttempt += 1; }, "required_check_identity_mismatch"],
    ["check belongs to another revision", (input) => { input.checks[0].headSha = "b476000000000000000000000000000000000000"; }, "required_check_identity_mismatch"],
    ["check has not completed", (input) => { input.checks[0].status = "in_progress"; }, "required_check_unsuccessful"],
  ];

  for (const [label, mutate, expectedCode] of cases) {
    const input = validEvidence();
    mutate(input);
    assert.ok(denialCodes(input).has(expectedCode), label);
  }
});

test("invalid top-level evidence is denied without throwing", () => {
  const result = evaluatePublicationAdmission(null);

  assert.equal(result.admitted, false);
  assert.equal(result.predicates.ownerAuthorized, false);
  assert.equal(result.predicates.evidenceValid, false);
  assert.ok(result.denials.some(({ code }) => code === "publication_frozen"));
});
