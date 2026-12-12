const ADMISSION_WORKFLOW_PATH = ".github/workflows/publication-admission.yml";
/** Candidate Engine checks require an authenticated same-repository push to its default branch. */
const EXPECTED_ENGINE_WORKFLOW_PATH = ".github/workflows/emuchef-execution-feature-matrix.yml";
const EXPECTED_ENGINE_SOURCE_EVENT = "push";
/** The authenticated Engine workflow must report each of these job names exactly once. */
const EXPECTED_ENGINE_CHECKS = Object.freeze([
  "Backend behavior",
  "Phase 6C.1 Android fixture contract",
  "Execution feature policy",
  "Native Engine (macos-15, default)",
  "Native Engine (macos-15, real-execution)",
  "Native Engine (macos-15, android-copy-commit-helper)",
  "Native Engine (macos-15, combined)",
  "Native Engine (macos-15, restricted-candidate)",
  "Native Engine (windows-2025, default)",
  "Native Engine (windows-2025, real-execution)",
  "Native Engine (windows-2025, android-copy-commit-helper)",
  "Native Engine (windows-2025, combined)",
  "Native Engine (ubuntu-24.04, default)",
  "Native Engine (ubuntu-24.04, real-execution)",
  "Native Engine (ubuntu-24.04, android-copy-commit-helper)",
  "Native Engine (ubuntu-24.04, combined)",
  "Native Engine (ubuntu-24.04, restricted-candidate)",
]);
const PUBLICATION_ENABLED = false;
const SECURITY_AUTHORITY_CONFIGURED = false;
const SHA_RE = /^[a-f0-9]{40}$/i;
const DIGEST_RE = /^sha256:[a-f0-9]{64}$/i;

function isRecord(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function isPositiveInteger(value) {
  return Number.isSafeInteger(value) && value > 0;
}

function timestamp(value) {
  const timestamp = typeof value === "string" ? Date.parse(value) : Number.NaN;
  return Number.isFinite(timestamp) ? timestamp : null;
}

function isNonEmptyString(value) {
  return typeof value === "string" && value.length > 0 && value.trim() === value;
}

function hasNonEmptyFeatures(value) {
  return Array.isArray(value)
    && value.length > 0
    && value.every(isNonEmptyString);
}

function hasBaseBuildIdentity(value) {
  return isRecord(value)
    && SHA_RE.test(value.source ?? "")
    && isNonEmptyString(value.dependencies)
    && hasNonEmptyFeatures(value.features)
    && isNonEmptyString(value.target)
    && isNonEmptyString(value.toolchain);
}

/** Validates the Engine identity fields defined by ADR 0014 and binds its source to the candidate revision. */
function hasCompleteEngineIdentity(value, revision) {
  return hasBaseBuildIdentity(value)
    && value.source === revision
    && isRecord(value.helpers)
    && Object.keys(value.helpers).length > 0
    && Object.entries(value.helpers).every(([name, digest]) =>
      isNonEmptyString(name) && isNonEmptyString(digest));
}

/** Binds the exact Operator CLI identity to the candidate repository revision. */
function hasCompleteOperatorCliIdentity(value, revision) {
  return hasBaseBuildIdentity(value) && value.source === revision;
}

/** Checks GitHub run and artifact timestamp order; elapsed age alone never expires evidence. */
function hasBoundAuthenticatedTimestamps(sourceRun, artifact, now) {
  const sourceCreatedAt = timestamp(sourceRun.createdAt);
  const sourceUpdatedAt = timestamp(sourceRun.updatedAt);
  const artifactCreatedAt = timestamp(artifact.createdAt);
  const evaluatedAt = timestamp(now);
  return sourceCreatedAt !== null
    && sourceUpdatedAt !== null
    && artifactCreatedAt !== null
    && evaluatedAt !== null
    && sourceCreatedAt <= sourceUpdatedAt
    && sourceCreatedAt <= artifactCreatedAt
    && artifactCreatedAt <= sourceUpdatedAt
    && sourceUpdatedAt <= evaluatedAt
    && artifactCreatedAt <= evaluatedAt;
}

function canonicalJson(value) {
  if (Array.isArray(value)) {
    return `[${value.map(canonicalJson).join(",")}]`;
  }
  if (!isRecord(value)) {
    return JSON.stringify(value);
  }
  const entries = Object.keys(value)
    .sort()
    .map((key) => `${JSON.stringify(key)}:${canonicalJson(value[key])}`);
  return `{${entries.join(",")}}`;
}

function sameJson(left, right) {
  return isRecord(left) && isRecord(right) && canonicalJson(left) === canonicalJson(right);
}

/** Shares the owner and approval facts used by evidence retrieval and policy evaluation. */
export function ownerAuthorizationPredicates(evidence) {
  const repository = isRecord(evidence?.repository) ? evidence.repository : {};
  const invocation = isRecord(evidence?.invocation) ? evidence.invocation : {};
  const approval = isRecord(evidence?.approval) ? evidence.approval : {};
  const ownerIsUser = repository.ownerType === "User" && isPositiveInteger(repository.ownerId);
  return {
    ownerIsUser,
    actorIsOwner: ownerIsUser && invocation.actorId === repository.ownerId,
    triggeringActorIsOwner: ownerIsUser && invocation.triggeringActorId === repository.ownerId,
    explicitlyApproved: approval.explicit === true,
  };
}

/** A dispatch can authorize evaluation only when the checked workflow revision is on the default branch. */
export function trustedEvaluationWorkflowIdentity(evidence) {
  const repository = isRecord(evidence?.repository) ? evidence.repository : {};
  const invocation = isRecord(evidence?.invocation) ? evidence.invocation : {};
  return invocation.event === "workflow_dispatch"
    && invocation.workflowPath === ADMISSION_WORKFLOW_PATH
    && isPositiveInteger(invocation.workflowId)
    && isPositiveInteger(invocation.runId)
    && invocation.runId === invocation.contextRunId
    && invocation.runAttempt === invocation.contextRunAttempt
    && invocation.runAttempt === 1
    && SHA_RE.test(invocation.workflowSha ?? "")
    && invocation.workflowSha === invocation.headSha
    && isNonEmptyString(repository.defaultBranch)
    && invocation.headBranch === repository.defaultBranch;
}

/**
 * Evaluates a candidate against authenticated GitHub run and artifact evidence.
 *
 * The caller supplies dispatch values alongside metadata obtained from the
 * GitHub API. This policy reports every failed gate and keeps admission closed
 * until a later, separately authorized change enables it. It never creates or
 * publishes a release, and production security authority remains disabled.
 */
export function evaluatePublicationAdmission(input) {
  const evidence = isRecord(input) ? input : {};
  const repository = isRecord(evidence.repository) ? evidence.repository : {};
  const invocation = isRecord(evidence.invocation) ? evidence.invocation : {};
  const candidate = isRecord(evidence.candidate) ? evidence.candidate : {};
  const sourceRun = isRecord(evidence.sourceRun) ? evidence.sourceRun : {};
  const artifact = isRecord(evidence.artifact) ? evidence.artifact : {};
  const manifest = isRecord(artifact.manifest) ? artifact.manifest : {};
  const manifestCandidate = isRecord(manifest.candidate) ? manifest.candidate : {};
  const qualification = isRecord(manifest.qualification) ? manifest.qualification : {};
  const checks = Array.isArray(evidence.checks) ? evidence.checks : [];
  const denials = [];
  const predicates = {};
  const ownerAuthorization = ownerAuthorizationPredicates(evidence);

  function gate(name, passed, code, message) {
    const result = passed === true;
    predicates[name] = result;
    if (!result) {
      denials.push({ code, message });
    }
    return result;
  }

  gate(
    "ownerApprovalExplicit",
    ownerAuthorization.explicitlyApproved,
    "owner_approval_missing",
    "The owner approval input was not explicitly enabled.",
  );
  gate(
    "ownerActorAuthorized",
    ownerAuthorization.ownerIsUser
      && ownerAuthorization.actorIsOwner
      && ownerAuthorization.triggeringActorIsOwner,
    "owner_actor_unauthorized",
    "The dispatch actor does not match the verified repository owner account.",
  );

  const validInvocationAttempt = gate(
    "firstAttempt",
    invocation.runAttempt === 1,
    "workflow_rerun_rejected",
    "A rerun cannot reuse an earlier owner approval.",
  );
  const validCandidateAttempt = gate(
    "candidateFirstAttempt",
    sourceRun.runAttempt === 1 && qualification.runAttempt === 1,
    "workflow_rerun_rejected",
    "Candidate evidence from a workflow rerun cannot reuse an earlier attempt.",
  );
  const candidateAttemptIsCurrent = gate(
    "candidateAttemptIsCurrent",
    isPositiveInteger(sourceRun.latestRunAttempt)
      && sourceRun.latestRunAttempt === sourceRun.runAttempt,
    "candidate_run_attempt_superseded",
    "A later attempt superseded the selected candidate workflow attempt.",
  );
  const validWorkflowIdentity = gate(
    "workflowIdentity",
    trustedEvaluationWorkflowIdentity(evidence),
    "workflow_identity_mismatch",
    "The dispatch did not run the expected workflow revision and identity.",
  );

  const candidateRevision = candidate.revision;
  const candidateRevisionIsValid = gate(
    "candidateRevisionValid",
    SHA_RE.test(candidateRevision ?? ""),
    "candidate_revision_invalid",
    "The candidate revision is not a full commit SHA.",
  );
  const sourceRunIsBound = gate(
    "sourceRunBound",
    isPositiveInteger(candidate.sourceRunId)
      && candidate.sourceRunId === sourceRun.id
      && isPositiveInteger(candidate.sourceRunAttempt)
      && candidate.sourceRunAttempt === sourceRun.runAttempt
      && isPositiveInteger(sourceRun.workflowId)
      && sourceRun.id === artifact.workflowRunId
      && sourceRun.repositoryId === repository.id
      && artifact.repositoryId === repository.id,
    "source_run_identity_mismatch",
    "The source workflow run, repository, or artifact does not match the candidate.",
  );
  const candidateRevisionMatches = gate(
    "candidateRevisionMatches",
    candidateRevision === sourceRun.headSha
      && candidateRevision === artifact.headSha
      && candidateRevision === manifestCandidate.revision,
    "candidate_revision_mismatch",
    "The candidate revision differs from the source run or artifact manifest.",
  );
  const sourceRunIsSuccessful = gate(
    "sourceRunSuccessful",
    sourceRun.status === "completed" && sourceRun.conclusion === "success",
    "source_run_unsuccessful",
    "The candidate source workflow did not complete successfully.",
  );

  const sourceWorkflowTrusted = gate(
    "sourceWorkflowTrusted",
    isNonEmptyString(repository.defaultBranch)
      && isPositiveInteger(sourceRun.headRepositoryId)
      && sourceRun.headRepositoryId === repository.id
      && sourceRun.event === EXPECTED_ENGINE_SOURCE_EVENT
      && sourceRun.headBranch === repository.defaultBranch,
    "source_workflow_untrusted",
    "Required Engine checks must come from a same-repository push to its default branch.",
  );

  const artifactIdentityIsValid = gate(
    "artifactIdentityValid",
    isPositiveInteger(candidate.artifact?.id)
      && candidate.artifact.id === artifact.id
      && DIGEST_RE.test(candidate.artifact?.digest ?? "")
      && candidate.artifact.digest === artifact.digest
      && artifact.digest === artifact.downloadedDigest
      && artifact.expired === false,
    "artifact_digest_mismatch",
    "The selected artifact is expired or its GitHub and downloaded digests do not match.",
  );
  const manifestIsBound = gate(
    "manifestBound",
    manifest.schemaVersion === 1
      && qualification.runId === sourceRun.id
      && qualification.runAttempt === sourceRun.runAttempt
      && qualification.workflowId === sourceRun.workflowId
      && sourceRun.workflowPath === EXPECTED_ENGINE_WORKFLOW_PATH
      && qualification.workflowPath === sourceRun.workflowPath
      && manifestCandidate.revision === candidateRevision,
    "candidate_manifest_mismatch",
    "The candidate manifest does not match the authenticated source run.",
  );

  const candidateKind = candidate.kind;
  const manifestKindMatches = candidateKind === manifestCandidate.kind;
  const candidateKindSupported = gate(
    "candidateKindSupported",
    manifestKindMatches && candidateKind === "engine",
    candidateKind === "gui_app"
      ? "frozen_gui_application"
      : candidateKind === "config_editor"
        ? "frozen_config_editor"
        : "candidate_kind_unsupported",
    candidateKind === "gui_app"
      ? "Frozen graphical applications cannot enter the publication gate."
      : candidateKind === "config_editor"
        ? "Config Editor cannot enter the publication gate."
        : "Only an Engine candidate can be evaluated by this gate.",
  );

  const engineIdentityComplete = gate(
    "engineIdentityComplete",
    hasCompleteEngineIdentity(candidate.engineIdentity, candidateRevision)
      && hasCompleteEngineIdentity(manifestCandidate.engineIdentity, candidateRevision),
    "engine_identity_incomplete",
    "The Engine identity must include its source, dependencies, features, target, toolchain, and helper digests.",
  );
  const engineIdentityMatches = gate(
    "engineIdentityMatches",
    sameJson(candidate.engineIdentity, manifestCandidate.engineIdentity),
    "engine_identity_mismatch",
    "The Engine identity differs from the identity recorded in the candidate artifact.",
  );
  const operatorCliIdentityComplete = gate(
    "operatorCliIdentityComplete",
    hasCompleteOperatorCliIdentity(candidate.operatorCliIdentity, candidateRevision)
      && hasCompleteOperatorCliIdentity(manifestCandidate.operatorCliIdentity, candidateRevision),
    "operator_cli_identity_incomplete",
    "The Operator CLI identity must include its source, dependencies, features, target, and toolchain, and match the candidate revision.",
  );
  const operatorCliIdentityMatches = gate(
    "operatorCliIdentityMatches",
    sameJson(candidate.operatorCliIdentity, manifestCandidate.operatorCliIdentity),
    "operator_cli_identity_mismatch",
    "The Operator CLI identity differs from the identity recorded in the candidate artifact.",
  );
  const releaseScopeMatches = gate(
    "releaseScopeMatches",
    isNonEmptyString(candidate.releaseScope)
      && candidate.releaseScope === manifestCandidate.releaseScope,
    "release_scope_mismatch",
    "The requested release scope differs from the scope recorded in the candidate artifact.",
  );

  const authenticatedTimestampsValid = gate(
    "authenticatedTimestampsValid",
    hasBoundAuthenticatedTimestamps(sourceRun, artifact, evidence.now),
    "evidence_timestamp_invalid",
    "Authenticated run and artifact timestamps are missing, future-dated, or outside their run chronology.",
  );

  const namedChecks = checks.filter((check) => isRecord(check) && isNonEmptyString(check.name));
  const checkCounts = new Map();
  for (const check of namedChecks) {
    checkCounts.set(check.name, (checkCounts.get(check.name) ?? 0) + 1);
  }
  const missingChecks = EXPECTED_ENGINE_CHECKS.filter((name) => checkCounts.get(name) !== 1);
  const unexpectedChecks = namedChecks.filter(({ name }) => !EXPECTED_ENGINE_CHECKS.includes(name));
  const malformedChecks = namedChecks.length !== checks.length;
  const checksArePresent = missingChecks.length === 0
    && unexpectedChecks.length === 0
    && !malformedChecks
    && checks.length === EXPECTED_ENGINE_CHECKS.length;
  const requiredChecksPresent = gate(
    "requiredChecksPresent",
    checksArePresent,
    "required_check_missing",
    "The authenticated Engine workflow must return each expected check exactly once and no unexpected checks.",
  );
  let allChecksPassed = checksArePresent;
  for (const check of namedChecks) {
    if (isRecord(check)) {
      const sameRun = check.runId === sourceRun.id
        && check.runAttempt === sourceRun.runAttempt
        && check.headSha === candidateRevision;
      const successful = check.status === "completed" && check.conclusion === "success";
      if (!sameRun) {
        allChecksPassed = false;
        denials.push({
          code: "required_check_identity_mismatch",
          message: `Check “${check.name}” belongs to a different run, attempt, or revision.`,
        });
      } else if (!successful) {
        allChecksPassed = false;
        denials.push({
          code: "required_check_unsuccessful",
          message: `Check “${check.name}” did not complete successfully.`,
        });
      }
    }
  }
  predicates.requiredChecksPassed = allChecksPassed;

  const evidenceValid = validInvocationAttempt
    && validCandidateAttempt
    && candidateAttemptIsCurrent
    && validWorkflowIdentity
    && candidateRevisionIsValid
    && sourceRunIsBound
    && candidateRevisionMatches
    && sourceRunIsSuccessful
    && sourceWorkflowTrusted
    && artifactIdentityIsValid
    && manifestIsBound
    && candidateKindSupported
    && engineIdentityComplete
    && engineIdentityMatches
    && operatorCliIdentityComplete
    && operatorCliIdentityMatches
    && releaseScopeMatches
    && authenticatedTimestampsValid
    && requiredChecksPresent
    && allChecksPassed;
  predicates.evidenceValid = evidenceValid;
  const ownerAuthorized = gate(
    "ownerAuthorized",
    invocation.event === "workflow_dispatch"
      && ownerAuthorization.ownerIsUser
      && ownerAuthorization.actorIsOwner
      && ownerAuthorization.triggeringActorIsOwner
      && ownerAuthorization.explicitlyApproved
      && validInvocationAttempt
      && validWorkflowIdentity,
    "owner_authorization_invalid",
    "A verified repository owner must approve evaluation from the trusted workflow revision.",
  );

  predicates.publicationEnabled = PUBLICATION_ENABLED;
  predicates.securityAuthorityConfigured = SECURITY_AUTHORITY_CONFIGURED;
  denials.push({
    code: "publication_frozen",
    message: "Publication admission is disabled for the current release scope.",
  });
  denials.push({
    code: "security_authority_unconfigured",
    message: "The security authorization authority remains unconfigured.",
  });

  const uniqueDenials = [...new Map(denials.map((denial) => [denial.code, denial])).values()];
  return {
    admitted: false,
    outcome: "denied",
    predicates,
    denials: uniqueDenials,
    authorizationBinding: {
      evaluationPurpose: "read_only_candidate_evaluation",
      releaseAuthorized: false,
      repository: {
        id: repository.id ?? null,
        ownerId: repository.ownerId ?? null,
        ownerType: repository.ownerType ?? null,
        defaultBranch: repository.defaultBranch ?? null,
      },
      invocation: {
        event: invocation.event ?? null,
        explicitEvaluationApproval: ownerAuthorization.explicitlyApproved,
        actorId: invocation.actorId ?? null,
        triggeringActorId: invocation.triggeringActorId ?? null,
        workflowId: invocation.workflowId ?? null,
        workflowPath: invocation.workflowPath ?? null,
        workflowSha: invocation.workflowSha ?? null,
        headSha: invocation.headSha ?? null,
        headBranch: invocation.headBranch ?? null,
        runId: invocation.runId ?? null,
        runAttempt: invocation.runAttempt ?? null,
        contextRunId: invocation.contextRunId ?? null,
        contextRunAttempt: invocation.contextRunAttempt ?? null,
      },
      candidate: {
        kind: candidate.kind ?? null,
        revision: candidateRevision ?? null,
        sourceRunId: candidate.sourceRunId ?? null,
        sourceRunAttempt: candidate.sourceRunAttempt ?? null,
        artifact: {
          id: candidate.artifact?.id ?? null,
          digest: candidate.artifact?.digest ?? null,
        },
        engineIdentity: candidate.engineIdentity ?? null,
        operatorCliIdentity: candidate.operatorCliIdentity ?? null,
        releaseScope: candidate.releaseScope ?? null,
      },
      sourceRun: {
        id: sourceRun.id ?? null,
        runAttempt: sourceRun.runAttempt ?? null,
        latestRunAttempt: sourceRun.latestRunAttempt ?? null,
        repositoryId: sourceRun.repositoryId ?? null,
        headRepositoryId: sourceRun.headRepositoryId ?? null,
        event: sourceRun.event ?? null,
        workflowId: sourceRun.workflowId ?? null,
        workflowPath: sourceRun.workflowPath ?? null,
        headSha: sourceRun.headSha ?? null,
        headBranch: sourceRun.headBranch ?? null,
        status: sourceRun.status ?? null,
        conclusion: sourceRun.conclusion ?? null,
        createdAt: sourceRun.createdAt ?? null,
        updatedAt: sourceRun.updatedAt ?? null,
      },
      artifact: {
        id: artifact.id ?? null,
        digest: artifact.digest ?? null,
        downloadedDigest: artifact.downloadedDigest ?? null,
        createdAt: artifact.createdAt ?? null,
        expired: artifact.expired ?? null,
        repositoryId: artifact.repositoryId ?? null,
        workflowRunId: artifact.workflowRunId ?? null,
        headSha: artifact.headSha ?? null,
        manifestSchemaVersion: manifest.schemaVersion ?? null,
        manifestCandidate: {
          kind: manifestCandidate.kind ?? null,
          revision: manifestCandidate.revision ?? null,
          engineIdentity: manifestCandidate.engineIdentity ?? null,
          operatorCliIdentity: manifestCandidate.operatorCliIdentity ?? null,
          releaseScope: manifestCandidate.releaseScope ?? null,
        },
        qualification: {
          runId: qualification.runId ?? null,
          runAttempt: qualification.runAttempt ?? null,
          workflowId: qualification.workflowId ?? null,
          workflowPath: qualification.workflowPath ?? null,
          createdAt: qualification.createdAt ?? null,
        },
      },
    },
  };
}
