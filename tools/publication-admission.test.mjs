import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { evaluatePublicationAdmission } from "./publication-admission-policy.mjs";

// Every evidence object in this suite is synthetic policy-test data, not qualification evidence.
const REPOSITORY_ID = 1_192_019_359;
const OWNER_ID = 219_249_021;
const REVISION = "e2b74a91cc566920b4c8b484812bc28c41588030";
const DIGEST = `sha256:${"a".repeat(64)}`;
const SOURCE_CREATED_AT = "2026-11-30T11:00:00.000Z";
const ARTIFACT_CREATED_AT = "2026-11-30T11:30:00.000Z";
// Keep the synthetic inventory independent of the evaluator and the workflow under test.
const SINGLE_JOBS = {
  "product-behavior": "Backend behavior",
  "android-qualification-fixture": "Phase 6C.1 Android fixture contract",
  "security-policy": "Execution feature policy",
};
const NATIVE_CHECKS = [
  ...["macos-15", "windows-2025", "ubuntu-24.04"].flatMap((os) => [
    `Native Engine (${os}, default)`,
    `Native Engine (${os}, real-execution)`,
    `Native Engine (${os}, android-copy-commit-helper)`,
    `Native Engine (${os}, combined)`,
  ]),
  "Native Engine (macos-15, restricted-candidate)",
  "Native Engine (ubuntu-24.04, restricted-candidate)",
];
const EXPECTED_ENGINE_CHECKS = [...Object.values(SINGLE_JOBS), ...NATIVE_CHECKS];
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

function syntheticPolicyEvidence() {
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
      headBranch: "main",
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
      latestRunAttempt: 1,
      repositoryId: REPOSITORY_ID,
      headRepositoryId: REPOSITORY_ID,
      event: "push",
      headSha: REVISION,
      headBranch: "main",
      workflowId: 42,
      workflowPath: ".github/workflows/emuchef-execution-feature-matrix.yml",
      status: "completed",
      conclusion: "success",
      createdAt: SOURCE_CREATED_AT,
      updatedAt: NOW,
    },
    artifact: {
      id: 300,
      digest: DIGEST,
      downloadedDigest: DIGEST,
      createdAt: ARTIFACT_CREATED_AT,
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
          createdAt: ARTIFACT_CREATED_AT,
        },
      },
    },
    checks: EXPECTED_ENGINE_CHECKS.map((name) => ({
        name,
        status: "completed",
        conclusion: "success",
        headSha: REVISION,
        runId: 200,
        runAttempt: 1,
      })),
    securityAuthority: { configured: true },
    publicationEnabled: true,
    now: NOW,
  };
}

function denialCodes(input) {
  return new Set(evaluatePublicationAdmission(input).denials.map(({ code }) => code));
}

test("the execution workflow declares exactly the jobs used by the Engine evidence fixture", () => {
  const path = new URL("../.github/workflows/emuchef-execution-feature-matrix.yml", import.meta.url);
  // Pin the workflow's block layout so new jobs or matrix dimensions require an inventory review.
  const workflow = readFileSync(path, "utf8").replaceAll("\r\n", "\n").replace(/^ *(?:#.*)?\n/gm, "");
  const [, jobSection] = workflow.split("\njobs:\n");
  assert.ok(jobSection, "expected a top-level jobs block in the execution workflow");
  const jobs = jobSection.split(/\n(?=  \S)/);
  const expected = {
    ...SINGLE_JOBS,
    "native-engine-matrix": "Native Engine (${{ matrix.os }}, ${{ matrix.configuration }})",
  };
  const headers = jobs.map((job) => job.split("\n", 1)[0]);
  assert.deepEqual(headers.sort(), Object.keys(expected).map((id) => `  ${id}:`).sort());
  for (const [id, name] of Object.entries(expected)) {
    const job = jobs.find((block) => block.startsWith(`  ${id}:\n`));
    assert.ok(job, `expected a job block for ${id}`);
    assert.deepEqual(job.match(/^    name:.*$/gm), [`    name: ${name}`], id);
    if (id !== "native-engine-matrix") {
      assert.doesNotMatch(job, /^    strategy:/m, id);
      continue;
    }

    assert.match(job, /^    strategy:$/m, id);
    const matrix = job.match(/^      matrix:\n((?:        .+\n)+)/m);
    assert.ok(matrix, "expected a native OS and configuration matrix");
    const [osLine, configKey, ...entries] = matrix[1].trimEnd().split("\n");
    const hosts = osLine.match(/^        os: \[(.+)\]$/)?.[1].split(", ");
    assert.ok(hosts, osLine);
    assert.equal(configKey, "        configuration:");
    assert.deepEqual(entries.slice(-3), [
      "        exclude:",
      "          - os: windows-2025",
      "            configuration: restricted-candidate",
    ]);
    const configurations = entries.slice(0, -3).map((line) => {
      assert.match(line, /^          - [a-z-]+$/);
      return line.trim().slice(2);
    });
    const expanded = hosts.flatMap((os) => configurations
      .filter((config) => os !== "windows-2025" || config !== "restricted-candidate")
      .map((config) => `Native Engine (${os}, ${config})`));
    assert.deepEqual(expanded.sort(), NATIVE_CHECKS.toSorted());
  }
});

test("a complete synthetic policy fixture passes evidence predicates but remains denied", () => {
  const input = syntheticPolicyEvidence();
  assert.equal(input.checks.length, 17);
  input.checks.reverse();
  const result = evaluatePublicationAdmission(input);

  assert.equal(result.admitted, false);
  assert.equal(result.predicates.requiredChecksPresent, true);
  assert.equal(result.predicates.requiredChecksPassed, true);
  assert.equal(result.predicates.evidenceValid, true);
  assert.equal(result.predicates.sourceWorkflowTrusted, true);
  assert.equal(result.predicates.ownerAuthorized, true);
  assert.equal(result.predicates.publicationEnabled, false);
  assert.equal(result.predicates.securityAuthorityConfigured, false);
  assert.ok(result.denials.some(({ code }) => code === "publication_frozen"));
  assert.ok(result.denials.some(({ code }) => code === "security_authority_unconfigured"));
  assert.deepEqual(result.authorizationBinding, {
    evaluationPurpose: "read_only_candidate_evaluation",
    releaseAuthorized: false,
    repository: {
      id: REPOSITORY_ID,
      ownerId: OWNER_ID,
      ownerType: "User",
      defaultBranch: "main",
    },
    invocation: {
      event: "workflow_dispatch",
      explicitEvaluationApproval: true,
      actorId: OWNER_ID,
      triggeringActorId: OWNER_ID,
      workflowId: 97,
      workflowPath: ".github/workflows/publication-admission.yml",
      workflowSha: REVISION,
      headSha: REVISION,
      headBranch: "main",
      runId: 700,
      runAttempt: 1,
      contextRunId: 700,
      contextRunAttempt: 1,
    },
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
      latestRunAttempt: 1,
      repositoryId: REPOSITORY_ID,
      headRepositoryId: REPOSITORY_ID,
      event: "push",
      workflowId: 42,
      workflowPath: ".github/workflows/emuchef-execution-feature-matrix.yml",
      headSha: REVISION,
      headBranch: "main",
      status: "completed",
      conclusion: "success",
      createdAt: SOURCE_CREATED_AT,
      updatedAt: NOW,
    },
    artifact: {
      id: 300,
      digest: DIGEST,
      downloadedDigest: DIGEST,
      createdAt: ARTIFACT_CREATED_AT,
      expired: false,
      repositoryId: REPOSITORY_ID,
      workflowRunId: 200,
      headSha: REVISION,
      manifestSchemaVersion: 1,
      manifestCandidate: {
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
        createdAt: ARTIFACT_CREATED_AT,
      },
    },
  });
});

test("Engine qualification runs from another branch are not trusted", () => {
  const input = syntheticPolicyEvidence();
  input.sourceRun.headBranch = "feature/untrusted-workflow";

  const result = evaluatePublicationAdmission(input);
  assert.ok(denialCodes(input).has("source_workflow_untrusted"));
  assert.equal(result.predicates.evidenceValid, false);
});

test("a fork branch named main is not trusted as the repository default branch", () => {
  const input = syntheticPolicyEvidence();
  input.sourceRun.headRepositoryId = REPOSITORY_ID + 1;

  const result = evaluatePublicationAdmission(input);

  assert.equal(result.predicates.sourceWorkflowTrusted, false);
  assert.equal(result.predicates.evidenceValid, false);
  assert.ok(denialCodes(input).has("source_workflow_untrusted"));
});

test("source workflow events other than a default-branch push are not trusted", () => {
  const input = syntheticPolicyEvidence();
  input.sourceRun.event = "pull_request";

  const result = evaluatePublicationAdmission(input);

  assert.equal(result.predicates.sourceWorkflowTrusted, false);
  assert.equal(result.predicates.evidenceValid, false);
  assert.ok(denialCodes(input).has("source_workflow_untrusted"));
});

test("an untrusted dispatch workflow revision cannot establish owner evaluation approval", () => {
  const wrongBranch = syntheticPolicyEvidence();
  wrongBranch.invocation.headBranch = "feature/untrusted-policy";

  const wrongRevision = syntheticPolicyEvidence();
  wrongRevision.invocation.workflowSha = "b476000000000000000000000000000000000000";

  for (const input of [wrongBranch, wrongRevision]) {
    const result = evaluatePublicationAdmission(input);
    assert.equal(result.predicates.workflowIdentity, false);
    assert.equal(result.predicates.ownerAuthorized, false);
  }
});

test("owner approval permits evaluation only and remains separate from release authority", () => {
  const input = syntheticPolicyEvidence();
  input.artifact.manifest = {};

  const result = evaluatePublicationAdmission(input);
  assert.equal(result.predicates.ownerAuthorized, true);
  assert.equal(result.predicates.evidenceValid, false);
  assert.equal(result.admitted, false);
  assert.equal(result.authorizationBinding.evaluationPurpose, "read_only_candidate_evaluation");
  assert.equal(result.authorizationBinding.releaseAuthorized, false);
});

test("frozen GUI applications and Config Editor candidates are rejected independently", () => {
  for (const [kind, expectedCode] of [
    ["gui_app", "frozen_gui_application"],
    ["config_editor", "frozen_config_editor"],
  ]) {
    const input = syntheticPolicyEvidence();
    input.candidate.kind = kind;
    input.artifact.manifest.candidate.kind = kind;

    const result = evaluatePublicationAdmission(input);
    assert.ok(denialCodes(input).has(expectedCode));
    assert.ok(denialCodes(input).has("publication_frozen"));
    assert.equal(result.predicates.evidenceValid, false);
  }
});

test("an unqualified Engine candidate is denied", () => {
  const input = syntheticPolicyEvidence();
  input.sourceRun.conclusion = "failure";

  const result = evaluatePublicationAdmission(input);

  assert.equal(result.predicates.sourceRunSuccessful, false);
  assert.ok(result.denials.some(({ code }) => code === "source_run_unsuccessful"));
});

function assertInvalidInventory(input, label) {
  const result = evaluatePublicationAdmission(input);
  assert.equal(result.predicates.requiredChecksPresent, false, label);
  assert.equal(result.predicates.requiredChecksPassed, false, label);
  assert.equal(result.predicates.evidenceValid, false, label);
  assert.ok(result.denials.some(({ code }) => code === "required_check_missing"), label);
}

test("every expected Engine check is required", () => {
  for (const missingName of EXPECTED_ENGINE_CHECKS) {
    const input = syntheticPolicyEvidence();
    input.checks = input.checks.filter(({ name }) => name !== missingName);
    assertInvalidInventory(input, missingName);
  }
});

test("the 5-job and 19-job inventories with Tauri checks are rejected", () => {
  const clientJobs = [
    "Backend and frontend behavior",
    "Phase 6C.1 Android fixture contract",
    "Execution feature policy",
    "Tauri Rust (simulation-only)",
    "Tauri Rust (real-execution)",
  ];
  for (const names of [clientJobs, [...clientJobs, ...NATIVE_CHECKS]]) {
    const input = syntheticPolicyEvidence();
    input.checks = names.map((name) => ({ ...input.checks[0], name }));
    assertInvalidInventory(input, `${names.length} jobs`);
  }
});

test("extra, duplicate and malformed jobs invalidate the exact inventory", () => {
  for (const name of [
    "Unexpected job", "Native Engine (windows-2025, restricted-candidate)",
    "Execution feature policy", "Backend and frontend behavior", "Backend behavior ", "", "  ", null, 17,
  ]) {
    const input = syntheticPolicyEvidence();
    const job = { ...input.checks[0], name };
    assertInvalidInventory({ ...input, checks: [...input.checks, job] }, `extra ${JSON.stringify(name)}`);
    assertInvalidInventory({ ...input, checks: input.checks.with(0, job) }, `replacement ${JSON.stringify(name)}`);
  }
});

test("every job must finish successfully for the selected run, attempt and revision", () => {
  const cases = [
    [{ conclusion: "skipped" }, "required_check_unsuccessful"],
    [{ conclusion: "failure" }, "required_check_unsuccessful"],
    [{ conclusion: "cancelled" }, "required_check_unsuccessful"],
    [{ conclusion: "neutral" }, "required_check_unsuccessful"],
    [{ status: "in_progress" }, "required_check_unsuccessful"],
    [{ runId: 201 }, "required_check_identity_mismatch"],
    [{ runAttempt: 2 }, "required_check_identity_mismatch"],
    [{ headSha: "b".repeat(40) }, "required_check_identity_mismatch"],
  ];
  for (const [index, name] of EXPECTED_ENGINE_CHECKS.entries()) {
    for (const [change, expectedCode] of cases) {
      const input = syntheticPolicyEvidence();
      Object.assign(input.checks[index], change);
      const result = evaluatePublicationAdmission(input);
      const label = `${name} ${JSON.stringify(change)}`;
      assert.equal(result.predicates.requiredChecksPresent, true, label);
      assert.equal(result.predicates.requiredChecksPassed, false, label);
      assert.equal(result.predicates.evidenceValid, false, label);
      assert.ok(result.denials.some(({ code }) => code === expectedCode), label);
    }
  }
});

test("candidate metadata cannot choose the workflow or shrink the authenticated checks", () => {
  const wrongWorkflow = syntheticPolicyEvidence();
  wrongWorkflow.sourceRun.workflowPath = ".github/workflows/untrusted.yml";
  wrongWorkflow.artifact.manifest.qualification.workflowPath = ".github/workflows/untrusted.yml";
  assert.ok(denialCodes(wrongWorkflow).has("candidate_manifest_mismatch"));

  const candidateSelectedChecks = syntheticPolicyEvidence();
  candidateSelectedChecks.artifact.manifest.qualification.requiredChecks = ["engine-build"];
  candidateSelectedChecks.checks[1].conclusion = "failure";
  assert.ok(denialCodes(candidateSelectedChecks).has("required_check_unsuccessful"));

  const missingJobs = syntheticPolicyEvidence();
  missingJobs.artifact.manifest.qualification.requiredChecks = EXPECTED_ENGINE_CHECKS;
  missingJobs.checks = [];
  assertInvalidInventory(missingJobs, "manifest without authenticated jobs");
});

test("candidate and artifact identity mismatches are rejected", () => {
  const input = syntheticPolicyEvidence();
  input.artifact.manifest.candidate.engineIdentity = "engine:unexpected";
  input.artifact.downloadedDigest = `sha256:${"b".repeat(64)}`;

  const codes = denialCodes(input);
  assert.ok(codes.has("engine_identity_mismatch"));
  assert.ok(codes.has("artifact_digest_mismatch"));
});

test("old but coherent synthetic timestamps do not expire solely because time passed", () => {
  const input = syntheticPolicyEvidence();
  input.sourceRun.createdAt = "2025-11-30T11:00:00.000Z";
  input.artifact.createdAt = "2025-11-30T11:30:00.000Z";
  input.sourceRun.updatedAt = "2025-11-30T12:00:00.000Z";
  input.now = NOW;

  const result = evaluatePublicationAdmission(input);
  assert.equal(result.predicates.authenticatedTimestampsValid, true);
  assert.equal(result.predicates.evidenceValid, true);
});

test("synthetic timestamp cases require authenticated chronology", () => {
  const cases = [
    ["invalid source creation time", (input) => { input.sourceRun.createdAt = "invalid"; }],
    ["source update before creation", (input) => { input.sourceRun.updatedAt = "2026-11-30T10:00:00.000Z"; }],
    ["artifact before source creation", (input) => { input.artifact.createdAt = "2026-11-30T10:00:00.000Z"; }],
    ["artifact after source update", (input) => { input.artifact.createdAt = "2026-11-30T12:01:00.000Z"; }],
    ["artifact timestamp in the future", (input) => { input.artifact.createdAt = "2026-12-01T00:00:00.000Z"; }],
  ];

  for (const [label, mutate] of cases) {
    const input = syntheticPolicyEvidence();
    mutate(input);
    const result = evaluatePublicationAdmission(input);
    assert.equal(result.predicates.authenticatedTimestampsValid, false, label);
    assert.equal(result.predicates.evidenceValid, false, label);
    assert.ok(denialCodes(input).has("evidence_timestamp_invalid"), label);
  }
});

test("empty and incomplete Engine and CLI identities are rejected", () => {
  const cases = [
    ["empty Engine identity", (input) => {
      input.candidate.engineIdentity = {};
      input.artifact.manifest.candidate.engineIdentity = {};
    }, "engine_identity_incomplete"],
    ["missing Engine helpers", (input) => {
      const { helpers, ...identity } = input.candidate.engineIdentity;
      input.candidate.engineIdentity = identity;
      input.artifact.manifest.candidate.engineIdentity = { ...identity };
    }, "engine_identity_incomplete"],
    ["empty CLI identity", (input) => {
      input.candidate.operatorCliIdentity = {};
      input.artifact.manifest.candidate.operatorCliIdentity = {};
    }, "operator_cli_identity_incomplete"],
    ["missing CLI dependency identity", (input) => {
      const { dependencies, ...identity } = input.candidate.operatorCliIdentity;
      input.candidate.operatorCliIdentity = identity;
      input.artifact.manifest.candidate.operatorCliIdentity = { ...identity };
    }, "operator_cli_identity_incomplete"],
  ];

  for (const [label, mutate, expectedCode] of cases) {
    const input = syntheticPolicyEvidence();
    mutate(input);
    const result = evaluatePublicationAdmission(input);
    assert.ok(denialCodes(input).has(expectedCode), label);
    assert.equal(result.predicates.evidenceValid, false, label);
  }
});

test("Operator CLI identity source must match the candidate revision", () => {
  const input = syntheticPolicyEvidence();
  const staleIdentity = {
    ...CLI_IDENTITY,
    source: "b476000000000000000000000000000000000000",
  };
  input.candidate.operatorCliIdentity = staleIdentity;
  input.artifact.manifest.candidate.operatorCliIdentity = { ...staleIdentity };

  const result = evaluatePublicationAdmission(input);
  assert.equal(result.predicates.operatorCliIdentityComplete, false);
  assert.equal(result.predicates.evidenceValid, false);
  assert.ok(denialCodes(input).has("operator_cli_identity_incomplete"));
});

test("an untrusted manifest timestamp cannot refresh authenticated run chronology", () => {
  const input = syntheticPolicyEvidence();
  input.sourceRun.createdAt = "2025-11-30T11:00:00.000Z";
  input.sourceRun.updatedAt = "2025-11-30T12:00:00.000Z";
  input.artifact.createdAt = "2025-11-30T11:30:00.000Z";
  input.artifact.manifest.qualification.createdAt = NOW;

  const result = evaluatePublicationAdmission(input);
  assert.equal(result.predicates.authenticatedTimestampsValid, true);
  assert.equal(result.predicates.evidenceValid, true);
});

test("missing explicit approval and an unauthorized actor are separate denials", () => {
  const missingApproval = syntheticPolicyEvidence();
  missingApproval.approval.explicit = false;
  const missingApprovalResult = evaluatePublicationAdmission(missingApproval);
  assert.ok(denialCodes(missingApproval).has("owner_approval_missing"));
  assert.equal(missingApprovalResult.predicates.ownerAuthorized, false);
  assert.equal(missingApprovalResult.predicates.evidenceValid, true);

  const unauthorized = syntheticPolicyEvidence();
  unauthorized.invocation.actorId = OWNER_ID + 1;
  const unauthorizedResult = evaluatePublicationAdmission(unauthorized);
  assert.ok(denialCodes(unauthorized).has("owner_actor_unauthorized"));
  assert.equal(unauthorizedResult.predicates.ownerAuthorized, false);
  assert.equal(unauthorizedResult.predicates.evidenceValid, true);
});

test("candidate revision, CLI identity, and release scope must match artifact evidence", () => {
  const input = syntheticPolicyEvidence();
  input.candidate.revision = "b476000000000000000000000000000000000000";
  input.candidate.operatorCliIdentity = { ...CLI_IDENTITY, source: "unexpected" };
  input.candidate.releaseScope = "general-release";

  const codes = denialCodes(input);
  assert.ok(codes.has("candidate_revision_mismatch"));
  assert.ok(codes.has("operator_cli_identity_mismatch"));
  assert.ok(codes.has("release_scope_mismatch"));
});

test("reruns and workflow identity mismatches cannot reuse owner authorization", () => {
  const rerun = syntheticPolicyEvidence();
  rerun.invocation.runAttempt = 2;
  rerun.sourceRun.runAttempt = 2;
  rerun.artifact.manifest.qualification.runAttempt = 2;
  rerun.checks.forEach((check) => { check.runAttempt = 2; });
  assert.ok(denialCodes(rerun).has("workflow_rerun_rejected"));

  const wrongWorkflow = syntheticPolicyEvidence();
  wrongWorkflow.invocation.workflowPath = ".github/workflows/other.yml";
  assert.ok(denialCodes(wrongWorkflow).has("workflow_identity_mismatch"));
});

test("a later authenticated source-run attempt supersedes the selected attempt", () => {
  const input = syntheticPolicyEvidence();
  input.sourceRun.latestRunAttempt = 2;

  const result = evaluatePublicationAdmission(input);
  assert.equal(result.predicates.candidateAttemptIsCurrent, false);
  assert.equal(result.predicates.evidenceValid, false);
  assert.ok(denialCodes(input).has("candidate_run_attempt_superseded"));
});

test("security authority stays a separate required predicate", () => {
  const input = syntheticPolicyEvidence();
  input.securityAuthority.configured = true;
  input.publicationEnabled = true;

  const result = evaluatePublicationAdmission(input);

  assert.equal(result.predicates.securityAuthorityConfigured, false);
  assert.equal(result.predicates.evidenceValid, true);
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
    ["absent artifact", (input) => { delete input.artifact; }, "artifact_digest_mismatch"],
    ["artifact belongs to another repository", (input) => { input.artifact.repositoryId += 1; }, "source_run_identity_mismatch"],
    ["artifact belongs to another run", (input) => { input.artifact.workflowRunId += 1; }, "source_run_identity_mismatch"],
    ["artifact revision differs", (input) => { input.artifact.headSha = "b".repeat(40); }, "candidate_revision_mismatch"],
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
    ["invalid run evidence time", (input) => { input.sourceRun.updatedAt = "invalid"; }, "evidence_timestamp_invalid"],
    ["future run evidence", (input) => { input.sourceRun.updatedAt = "2026-12-01T00:00:00.000Z"; }, "evidence_timestamp_invalid"],
  ];

  for (const [label, mutate, expectedCode] of cases) {
    const input = syntheticPolicyEvidence();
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
