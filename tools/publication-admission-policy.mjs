const ADMISSION_WORKFLOW_PATH = ".github/workflows/publication-admission.yml";
/** Only authenticated runs of this workflow on the repository default branch supply candidate Engine check records. */
const EXPECTED_ENGINE_WORKFLOW_PATH = ".github/workflows/emuchef-execution-feature-matrix.yml";
/** Qualification evidence is current for at most fifteen minutes. */
const EVIDENCE_MAX_AGE_MS = 15 * 60 * 1000;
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

function isFreshTimestamp(value, now) {
  const timestamp = typeof value === "string" ? Date.parse(value) : Number.NaN;
  return Number.isFinite(now)
    && Number.isFinite(timestamp)
    && timestamp <= now
    && now - timestamp <= EVIDENCE_MAX_AGE_MS;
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
  const now = Date.parse(evidence.now);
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

  const invocationIsFirstOwnerDispatch = gate(
    "ownerAuthorized",
    invocation.event === "workflow_dispatch"
      && ownerAuthorization.ownerIsUser
      && ownerAuthorization.actorIsOwner
      && ownerAuthorization.triggeringActorIsOwner
      && ownerAuthorization.explicitlyApproved,
    "owner_authorization_invalid",
    "A verified repository owner must explicitly approve this workflow dispatch.",
  );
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
    invocation.runAttempt === 1
      && sourceRun.runAttempt === 1
      && qualification.runAttempt === 1,
    "workflow_rerun_rejected",
    "Reruns cannot reuse an earlier owner approval or candidate artifact.",
  );
  const validWorkflowIdentity = gate(
    "workflowIdentity",
    invocation.event === "workflow_dispatch"
      && invocation.workflowPath === ADMISSION_WORKFLOW_PATH
      && isPositiveInteger(invocation.workflowId)
      && isPositiveInteger(invocation.runId)
      && invocation.runId === invocation.contextRunId
      && invocation.runAttempt === invocation.contextRunAttempt
      && SHA_RE.test(invocation.workflowSha ?? "")
      && invocation.workflowSha === invocation.headSha,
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
      && candidate.sourceRunAttempt === sourceRun.runAttempt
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

  gate(
    "sourceWorkflowTrusted",
    typeof repository.defaultBranch === "string"
      && repository.defaultBranch.length > 0
      && sourceRun.headBranch === repository.defaultBranch,
    "source_workflow_untrusted",
    "Required Engine checks must come from a run on the repository default branch.",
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
  gate(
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

  const engineIdentityMatches = gate(
    "engineIdentityMatches",
    sameJson(candidate.engineIdentity, manifestCandidate.engineIdentity),
    "engine_identity_mismatch",
    "The Engine identity differs from the identity recorded in the candidate artifact.",
  );
  const operatorCliIdentityMatches = gate(
    "operatorCliIdentityMatches",
    sameJson(candidate.operatorCliIdentity, manifestCandidate.operatorCliIdentity),
    "operator_cli_identity_mismatch",
    "The Operator CLI identity differs from the identity recorded in the candidate artifact.",
  );
  const releaseScopeMatches = gate(
    "releaseScopeMatches",
    typeof candidate.releaseScope === "string"
      && candidate.releaseScope.length > 0
      && candidate.releaseScope === manifestCandidate.releaseScope,
    "release_scope_mismatch",
    "The requested release scope differs from the scope recorded in the candidate artifact.",
  );

  const evidenceIsFresh = gate(
    "evidenceFresh",
    isFreshTimestamp(sourceRun.updatedAt, now)
      && isFreshTimestamp(artifact.createdAt, now),
    "evidence_stale",
    "The authenticated source-run or artifact timestamp is missing, from the future, or older than fifteen minutes.",
  );

  const checksArePresent = checks.length > 0
    && checks.every((check) => isRecord(check)
      && typeof check.name === "string"
      && check.name.trim() === check.name
      && check.name.length > 0);
  gate(
    "requiredChecksPresent",
    checksArePresent,
    "required_check_missing",
    "The authenticated Engine workflow returned no usable check records.",
  );
  let allChecksPassed = checksArePresent;
  if (checksArePresent) {
    for (const check of checks) {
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
    && validWorkflowIdentity
    && candidateRevisionIsValid
    && sourceRunIsBound
    && candidateRevisionMatches
    && sourceRunIsSuccessful
    && artifactIdentityIsValid
    && manifestIsBound
    && manifestKindMatches
    && engineIdentityMatches
    && operatorCliIdentityMatches
    && releaseScopeMatches
    && evidenceIsFresh
    && allChecksPassed;
  predicates.evidenceValid = evidenceValid;
  const ownerAuthorized = invocationIsFirstOwnerDispatch && validInvocationAttempt && validWorkflowIdentity;
  predicates.ownerAuthorized = ownerAuthorized;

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
      explicitApproval: ownerAuthorization.explicitlyApproved,
      actorId: invocation.actorId ?? null,
      workflowId: invocation.workflowId ?? null,
      workflowPath: invocation.workflowPath ?? null,
      workflowSha: invocation.workflowSha ?? null,
      runId: invocation.runId ?? null,
      runAttempt: invocation.runAttempt ?? null,
      contextRunId: invocation.contextRunId ?? null,
      contextRunAttempt: invocation.contextRunAttempt ?? null,
      candidateRevision: candidateRevision ?? null,
      sourceRunId: candidate.sourceRunId ?? null,
      sourceRunAttempt: candidate.sourceRunAttempt ?? null,
      artifactId: candidate.artifact?.id ?? null,
      artifactDigest: candidate.artifact?.digest ?? null,
      engineIdentity: candidate.engineIdentity ?? null,
      operatorCliIdentity: candidate.operatorCliIdentity ?? null,
      releaseScope: candidate.releaseScope ?? null,
    },
  };
}
