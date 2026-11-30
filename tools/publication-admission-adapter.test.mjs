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
