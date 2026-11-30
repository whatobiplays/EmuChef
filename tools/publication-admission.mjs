/**
 * Reads workflow, artifact, and check metadata, then prints a policy decision.
 * This adapter has read-only GitHub permissions and does not create releases.
 */
import { createHash } from "node:crypto";
import { spawnSync } from "node:child_process";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";

import {
  evaluatePublicationAdmission,
  ownerAuthorizationPredicates,
  trustedEvaluationWorkflowIdentity,
} from "./publication-admission-policy.mjs";

const API_VERSION = "2022-11-28";
const MAX_MANIFEST_ARCHIVE_BYTES = 16 * 1024 * 1024;
const MAX_ARTIFACT_REDIRECTS = 5;
const MAX_WORKFLOW_JOB_PAGES = 20;
const MANIFEST_NAME = "publication-candidate.json";

function positiveInteger(value) {
  const number = Number(value);
  return Number.isSafeInteger(number) && number > 0 ? number : null;
}

function parseJsonInput(value) {
  if (typeof value !== "string" || value.length === 0) {
    return null;
  }
  try {
    const parsed = JSON.parse(value);
    return parsed !== null && typeof parsed === "object" && !Array.isArray(parsed)
      ? parsed
      : null;
  } catch {
    return null;
  }
}

function repositoryCoordinates(value) {
  const parts = typeof value === "string" ? value.split("/") : [];
  if (parts.length !== 2 || parts.some((part) => !/^[A-Za-z0-9_.-]+$/.test(part))) {
    throw new Error("The repository context is missing or malformed.");
  }
  return parts;
}

function apiBase(value) {
  const url = new URL(value);
  if (url.protocol !== "https:" || url.username || url.password) {
    throw new Error("The GitHub API URL must use HTTPS and contain no credentials.");
  }
  return url.toString().replace(/\/$/, "");
}

function workflowFilePath(value) {
  return typeof value === "string" ? value.split("@", 1)[0] : null;
}

async function apiJson(url, token, fetchImpl = fetch) {
  const response = await fetchImpl(url, {
    headers: {
      Accept: "application/vnd.github+json",
      Authorization: `Bearer ${token}`,
      "X-GitHub-Api-Version": API_VERSION,
    },
  });
  if (!response.ok) {
    const safePath = new URL(url).pathname;
    throw new Error(`GitHub API request failed with HTTP ${response.status} at ${safePath}.`);
  }
  return response.json();
}

/** Downloads an artifact without forwarding GitHub credentials across origins. */
export async function apiBytes(url, token, fetchImpl = fetch) {
  const apiUrl = new URL(url);
  if (apiUrl.protocol !== "https:" || apiUrl.username || apiUrl.password) {
    throw new Error("The GitHub artifact URL must use HTTPS and contain no credentials.");
  }
  const apiOrigin = apiUrl.origin;
  let requestUrl = apiUrl;
  let response;
  for (let redirectCount = 0; redirectCount <= MAX_ARTIFACT_REDIRECTS; redirectCount += 1) {
    const headers = { Accept: "application/vnd.github+json" };
    if (requestUrl.origin === apiOrigin) {
      headers.Authorization = `Bearer ${token}`;
      headers["X-GitHub-Api-Version"] = API_VERSION;
    }
    const currentResponse = await fetchImpl(requestUrl, { headers, redirect: "manual" });
    if (currentResponse.status < 300 || currentResponse.status >= 400) {
      response = currentResponse;
      break;
    }
    if (redirectCount === MAX_ARTIFACT_REDIRECTS) {
      throw new Error("The GitHub artifact download exceeded the redirect limit.");
    }
    const location = currentResponse.headers.get("location");
    if (!location) {
      throw new Error("The GitHub artifact download returned a redirect without a location.");
    }
    const redirectUrl = new URL(location, requestUrl);
    if (redirectUrl.protocol !== "https:" || redirectUrl.username || redirectUrl.password) {
      throw new Error("The GitHub artifact redirect must use HTTPS and contain no credentials.");
    }
    await currentResponse.body?.cancel();
    requestUrl = redirectUrl;
  }
  if (!response) {
    throw new Error("The GitHub artifact download did not produce a response.");
  }
  if (!response.ok) {
    throw new Error(`GitHub artifact download failed with HTTP ${response.status}.`);
  }
  const declaredSize = Number(response.headers.get("content-length"));
  if (Number.isFinite(declaredSize) && declaredSize > MAX_MANIFEST_ARCHIVE_BYTES) {
    throw new Error("The candidate evidence artifact is larger than the allowed manifest archive.");
  }
  const reader = response.body?.getReader();
  if (!reader) {
    throw new Error("The candidate evidence artifact has no readable response body.");
  }
  const chunks = [];
  let size = 0;
  while (true) {
    const { done, value } = await reader.read();
    if (done) {
      break;
    }
    size += value.length;
    if (size > MAX_MANIFEST_ARCHIVE_BYTES) {
      await reader.cancel();
      throw new Error("The candidate evidence artifact is larger than the allowed manifest archive.");
    }
    chunks.push(Buffer.from(value));
  }
  return Buffer.concat(chunks, size);
}

/** Reads every workflow job while limiting pagination to a bounded number of pages. */
export async function workflowJobs(base, owner, repository, runId, attempt, token, fetchImpl) {
  const jobs = [];
  for (let page = 1; page <= MAX_WORKFLOW_JOB_PAGES + 1; page += 1) {
    const url = `${base}/repos/${owner}/${repository}/actions/runs/${runId}/attempts/${attempt}/jobs?per_page=100&page=${page}`;
    const response = await apiJson(url, token, fetchImpl);
    if (!Array.isArray(response.jobs)) {
      throw new Error("The candidate workflow returned an invalid jobs response.");
    }
    if (page > MAX_WORKFLOW_JOB_PAGES) {
      if (response.jobs.length === 0) {
        return jobs;
      }
      throw new Error("The candidate workflow exceeded the job evidence page limit.");
    }
    jobs.push(...response.jobs.map((job) => ({
      name: job.name,
      status: job.status,
      conclusion: job.conclusion,
      headSha: job.head_sha,
      runId,
      runAttempt: attempt,
    })));
    if (response.jobs.length < 100) {
      return jobs;
    }
  }
  throw new Error("The candidate workflow job list could not be completed within the page limit.");
}

async function readManifest(bytes) {
  const temporaryDirectory = await mkdtemp(path.join(os.tmpdir(), "emuchef-publication-evidence-"));
  const archivePath = path.join(temporaryDirectory, "candidate.zip");
  try {
    await writeFile(archivePath, bytes, { mode: 0o600 });
    const listing = spawnSync("unzip", ["-Z", "-1", archivePath], {
      encoding: "utf8",
      maxBuffer: MAX_MANIFEST_ARCHIVE_BYTES,
    });
    if (listing.status !== 0) {
      throw new Error("The selected artifact is not a readable ZIP archive.");
    }
    const members = listing.stdout.trim().split(/\r?\n/).filter(Boolean);
    if (members.length !== 1 || members[0] !== MANIFEST_NAME) {
      throw new Error(`The evidence artifact must contain only ${MANIFEST_NAME}.`);
    }
    const extraction = spawnSync("unzip", ["-p", archivePath, MANIFEST_NAME], {
      encoding: "utf8",
      maxBuffer: MAX_MANIFEST_ARCHIVE_BYTES,
    });
    if (extraction.status !== 0) {
      throw new Error("The candidate manifest could not be read from its artifact.");
    }
    const manifest = JSON.parse(extraction.stdout);
    if (manifest === null || typeof manifest !== "object" || Array.isArray(manifest)) {
      throw new Error("The candidate manifest must contain a JSON object.");
    }
    return manifest;
  } finally {
    await rm(temporaryDirectory, { recursive: true, force: true });
  }
}

function candidateFromInputs(env) {
  return {
    kind: env.INPUT_CANDIDATE_KIND,
    revision: env.INPUT_CANDIDATE_REVISION,
    sourceRunId: positiveInteger(env.INPUT_CANDIDATE_RUN_ID),
    sourceRunAttempt: positiveInteger(env.INPUT_CANDIDATE_RUN_ATTEMPT),
    artifact: {
      id: positiveInteger(env.INPUT_ARTIFACT_ID),
      digest: env.INPUT_ARTIFACT_DIGEST,
    },
    engineIdentity: parseJsonInput(env.INPUT_ENGINE_IDENTITY),
    operatorCliIdentity: parseJsonInput(env.INPUT_OPERATOR_CLI_IDENTITY),
    releaseScope: env.INPUT_RELEASE_SCOPE,
  };
}

function writeSummary(result, error, env) {
  const lines = [
    "## Publication admission evaluation",
    "",
    "**Admission result: denied.** This workflow has no publishing capability.",
    "",
    "The policy-test check reports whether its tests pass. It does not authorize publication.",
  ];
  if (error) {
    lines.push("", `Evidence could not be fully evaluated: ${error.message}`);
  }
  lines.push(
    "",
    "### Owner evaluation binding",
    "",
    "Owner approval authorizes this read-only evaluation only. It is not release authorization.",
    "",
    "```json",
    JSON.stringify(result.authorizationBinding, null, 2),
    "```",
  );
  lines.push("", "### Decision predicates", "", "| Predicate | Result |", "| --- | --- |");
  for (const [name, passed] of Object.entries(result.predicates)) {
    lines.push(`| ${name} | ${passed ? "pass" : "deny"} |`);
  }
  lines.push("", "### Denial reasons", "");
  for (const denial of result.denials) {
    lines.push(`- \`${denial.code}\`: ${denial.message}`);
  }
  if (env.GITHUB_STEP_SUMMARY) {
    return writeFile(env.GITHUB_STEP_SUMMARY, `${lines.join("\n")}\n`, { flag: "a" });
  }
  process.stdout.write(`${lines.join("\n")}\n`);
  return Promise.resolve();
}

async function loadEvidence(env) {
  const [owner, repository] = repositoryCoordinates(env.GITHUB_REPOSITORY);
  const base = apiBase(env.GITHUB_API_URL);
  const token = env.GITHUB_TOKEN;
  if (!token) {
    throw new Error("The read-only GitHub token is unavailable.");
  }
  const root = `${base}/repos/${owner}/${repository}`;
  const currentRunId = positiveInteger(env.GITHUB_RUN_ID);
  const currentRunAttempt = positiveInteger(env.GITHUB_RUN_ATTEMPT);
  if (!currentRunId || !currentRunAttempt) {
    throw new Error("The current workflow run identity is unavailable.");
  }

  const [repo, currentRun] = await Promise.all([
    apiJson(root, token),
    apiJson(`${root}/actions/runs/${currentRunId}/attempts/${currentRunAttempt}`, token),
  ]);
  const candidate = candidateFromInputs(env);
  const evidence = {
    repository: {
      id: repo.id,
      ownerId: repo.owner?.id,
      ownerType: repo.owner?.type,
      defaultBranch: repo.default_branch,
    },
    invocation: {
      event: currentRun.event,
      runId: currentRun.id,
      runAttempt: currentRun.run_attempt,
      contextRunId: currentRunId,
      contextRunAttempt: currentRunAttempt,
      actorId: currentRun.actor?.id,
      triggeringActorId: currentRun.triggering_actor?.id,
      workflowId: currentRun.workflow_id,
      workflowPath: workflowFilePath(currentRun.path),
      workflowSha: env.GITHUB_WORKFLOW_SHA,
      headSha: currentRun.head_sha,
      headBranch: currentRun.head_branch,
    },
    approval: { explicit: env.INPUT_OWNER_APPROVAL === "true" },
    candidate,
    sourceRun: {},
    artifact: {},
    checks: [],
  };

  const ownerAuthorization = ownerAuthorizationPredicates(evidence);
  const authorizedForEvidenceRead = ownerAuthorization.explicitlyApproved
    && ownerAuthorization.ownerIsUser
    && ownerAuthorization.actorIsOwner
    && ownerAuthorization.triggeringActorIsOwner
    && trustedEvaluationWorkflowIdentity(evidence)
    && evidence.invocation.runId === currentRunId
    && evidence.invocation.runAttempt === currentRunAttempt;
  if (!authorizedForEvidenceRead
    || !candidate.sourceRunId
    || !candidate.sourceRunAttempt
    || !candidate.artifact.id) {
    return evidence;
  }

  const [sourceRun, artifactMetadata, checks] = await Promise.all([
    apiJson(`${root}/actions/runs/${candidate.sourceRunId}/attempts/${candidate.sourceRunAttempt}`, token),
    apiJson(`${root}/actions/artifacts/${candidate.artifact.id}`, token),
    workflowJobs(base, owner, repository, candidate.sourceRunId, candidate.sourceRunAttempt, token),
  ]);
  if (Number.isFinite(artifactMetadata.size_in_bytes)
    && artifactMetadata.size_in_bytes > MAX_MANIFEST_ARCHIVE_BYTES) {
    throw new Error("The candidate evidence artifact is larger than the allowed manifest archive.");
  }
  const artifactRun = artifactMetadata.workflow_run ?? {};
  const artifactBytes = await apiBytes(`${root}/actions/artifacts/${candidate.artifact.id}/zip`, token);
  const downloadedDigest = `sha256:${createHash("sha256").update(artifactBytes).digest("hex")}`;
  const manifest = await readManifest(artifactBytes);
  const latestSourceRun = await apiJson(`${root}/actions/runs/${candidate.sourceRunId}`, token);

  evidence.sourceRun = {
    id: sourceRun.id,
    runAttempt: sourceRun.run_attempt,
    latestRunAttempt: latestSourceRun.run_attempt,
    repositoryId: sourceRun.repository?.id ?? sourceRun.repository_id,
    headRepositoryId: sourceRun.head_repository?.id,
    event: sourceRun.event,
    headSha: sourceRun.head_sha,
    headBranch: sourceRun.head_branch,
    workflowId: sourceRun.workflow_id,
    workflowPath: workflowFilePath(sourceRun.path),
    status: sourceRun.status,
    conclusion: sourceRun.conclusion,
    createdAt: sourceRun.created_at,
    updatedAt: sourceRun.updated_at,
  };
  evidence.artifact = {
    id: artifactMetadata.id,
    digest: artifactMetadata.digest,
    downloadedDigest,
    createdAt: artifactMetadata.created_at,
    expired: artifactMetadata.expired,
    repositoryId: artifactRun.repository_id,
    workflowRunId: artifactRun.id,
    headSha: artifactRun.head_sha,
    manifest,
  };
  evidence.checks = checks;
  return evidence;
}

function failedEvidence() {
  return {
    repository: {},
    invocation: {},
    approval: { explicit: false },
    candidate: {},
    sourceRun: {},
    artifact: {},
    checks: [],
  };
}

async function main(env = process.env) {
  let evidence = failedEvidence();
  let retrievalError;
  try {
    evidence = await loadEvidence(env);
  } catch (error) {
    retrievalError = error instanceof Error ? error : new Error("Unknown evidence retrieval error.");
    evidence.candidate = candidateFromInputs(env);
    evidence.approval = { explicit: env.INPUT_OWNER_APPROVAL === "true" };
  }
  evidence.now = new Date().toISOString();
  const result = evaluatePublicationAdmission(evidence);
  await writeSummary(result, retrievalError, env);
}

if (import.meta.url === `file://${process.argv[1]}`) {
  await main();
}
