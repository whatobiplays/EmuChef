import assert from "node:assert/strict";
import test from "node:test";

import { apiBytes, workflowJobs } from "./publication-admission.mjs";

test("artifact redirects do not forward the GitHub token to another origin", async () => {
  const calls = [];
  const fetchImpl = async (url, options) => {
    calls.push({ url: new URL(url), options });
    if (calls.length === 1) {
      return new Response(null, {
        status: 302,
        headers: { location: "https://artifact-storage.example/signed" },
      });
    }
    return new Response(Uint8Array.from([1, 2, 3]), { status: 200 });
  };

  const bytes = await apiBytes(
    "https://api.github.com/repos/whatobiplays/EmuChef/actions/artifacts/1/zip",
    "synthetic-token",
    fetchImpl,
  );

  assert.deepEqual([...bytes], [1, 2, 3]);
  assert.equal(calls[0].options.headers.Authorization, "Bearer synthetic-token");
  assert.equal(calls[1].options.headers.Authorization, undefined);
  assert.equal(calls[1].options.headers["X-GitHub-Api-Version"], undefined);
});

test("artifact redirects reject non-HTTPS destinations", async () => {
  let calls = 0;
  const fetchImpl = async () => {
    calls += 1;
    return new Response(null, {
      status: 302,
      headers: { location: "http://artifact-storage.example/signed" },
    });
  };

  await assert.rejects(
    apiBytes("https://api.github.com/repos/whatobiplays/EmuChef/actions/artifacts/1/zip", "token", fetchImpl),
    /must use HTTPS/,
  );
  assert.equal(calls, 1);
});

test("workflow jobs preserve the selected attempt and job metadata across authenticated pages", async () => {
  const first = { name: "Backend behavior", status: "completed", conclusion: "success", head_sha: "a".repeat(40) };
  const last = {
    name: "Native Engine (ubuntu-24.04, restricted-candidate)",
    status: "in_progress",
    conclusion: null,
    head_sha: "b".repeat(40),
  };
  const pages = [
    [first, ...Array.from({ length: 99 }, (_, index) => ({ ...first, name: `job-${index}` }))],
    [last],
  ];
  let page = 0;
  const fetchImpl = async (url, options) => {
    page += 1;
    assert.equal(url, `https://api.github.com/repos/whatobiplays/EmuChef/actions/runs/200/attempts/2/jobs?per_page=100&page=${page}`);
    assert.equal(options.headers.Authorization, "Bearer synthetic-token");
    return Response.json({ jobs: pages[page - 1] });
  };

  const jobs = await workflowJobs("https://api.github.com", "whatobiplays", "EmuChef", 200, 2, "synthetic-token", fetchImpl);
  assert.equal(page, 2);
  assert.equal(jobs.length, 101);
  assert.deepEqual(jobs[0], {
    name: first.name, status: "completed", conclusion: "success", headSha: first.head_sha, runId: 200, runAttempt: 2,
  });
  assert.deepEqual(jobs.at(-1), {
    name: last.name, status: "in_progress", conclusion: null, headSha: last.head_sha, runId: 200, runAttempt: 2,
  });
});

test("workflow job retrieval rejects malformed responses", async () => {
  const fetchImpl = async () => Response.json({ jobs: null });
  await assert.rejects(
    workflowJobs("https://api.github.com", "whatobiplays", "EmuChef", 200, 1, "token", fetchImpl),
    /invalid jobs response/,
  );
});

test("workflow job pagination fails closed at its page limit", async () => {
  let calls = 0;
  const fetchImpl = async () => {
    calls += 1;
    return new Response(JSON.stringify({
      jobs: Array.from({ length: 100 }, (_, index) => ({ name: `job-${index}` })),
    }), { status: 200, headers: { "content-type": "application/json" } });
  };

  await assert.rejects(
    workflowJobs("https://api.github.com", "whatobiplays", "EmuChef", 1, 1, "token", fetchImpl),
    /exceeded the job evidence page limit/,
  );
  assert.equal(calls, 21);
});
