import { expect, test } from "bun:test";
import { captureCollections } from "../src/capture-collections";
import type { Job } from "../src/core";

const origin = "https://archive.example";
const base = "/api/archives/saved%20archive";
const collection = { collection_uid: "reading", name: "Reading", slug: "reading", default_visibility_bits: 6, requires_auth: true };
const job: Job = { job_uid: "job", archiveId: "saved archive", origin, tabId: 7, status: "completed", createdAt: 1, entry_uid: "stale-local-entry" };
const list = { type: "GET_CAPTURE_COLLECTIONS" as const, jobUids: ["job"] };
const add = { type: "ADD_CAPTURE_TO_COLLECTION" as const, jobUids: ["job"], collectionUid: "reading" };

type Call = { path: string; method: string; body: unknown };
function fixture(options: {
  jobs?: Job[];
  details?: Record<string, unknown>;
  collections?: (typeof collection)[];
  memberships?: Record<string, { collection_uid: string; visibility_bits?: number }[]>;
  errorPath?: string;
} = {}) {
  const calls: Call[] = [];
  const failure = Object.assign(new Error("Server denied collection access."), { status: 403 });
  const context = {
    origin,
    jobs: options.jobs ?? [job],
    tabId: 7 as number | undefined,
    // Selection is deliberately unrelated to the saved archive; handler must not use it.
    archiveId: "new-default-archive",
    api: async (path: string, method = "GET", body?: unknown) => {
      calls.push({ path, method, body });
      if (path === options.errorPath) throw failure;
      if (!path.startsWith(`${base}/`)) throw new Error(`Unexpected archive: ${path}`);
      if (method === "POST") return null;
      const detail = path.match(/\/capture_jobs\/(.+)$/);
      if (detail) return options.details?.[decodeURIComponent(detail[1]!)] ?? { status: "completed", entry_uids: ["entry-a", "entry-b"] };
      if (path === `${base}/collections`) return options.collections ?? [
        { ...collection, collection_uid: "default", slug: "_default_" }, collection,
        { ...collection, collection_uid: "finished", name: "Finished" },
      ];
      const memberships = path.match(/\/entries\/(.+)\/collections$/);
      if (memberships) return options.memberships?.[decodeURIComponent(memberships[1]!)] ?? [{ collection_uid: "finished", visibility_bits: 1 }];
      throw new Error(`Unexpected route: ${path}`);
    },
  };
  return { context, calls, failure };
}

test("lists fresh server entries in saved archive after selection changes, excludes default, marks complete memberships", async () => {
  const f = fixture({ memberships: {
    "entry-a": [{ collection_uid: "reading", visibility_bits: 1 }, { collection_uid: "finished" }],
    "entry-b": [{ collection_uid: "finished" }],
  } });
  expect(await captureCollections(list, f.context)).toEqual({
    collections: [
      { collection_uid: "reading", name: "Reading", default_visibility_bits: 6, requires_auth: true, already_added: false },
      { collection_uid: "finished", name: "Finished", default_visibility_bits: 6, requires_auth: true, already_added: true },
    ], entryCount: 2,
  });
  expect(f.calls.map((call) => call.path)).toEqual([
    `${base}/capture_jobs/job`, `${base}/collections`, `${base}/entries/entry-a/collections`, `${base}/entries/entry-b/collections`,
  ]);
});

test("adds only fresh captured entries with server defaults and preserves existing membership visibility", async () => {
  const f = fixture({ memberships: { "entry-a": [{ collection_uid: "reading", visibility_bits: 1 }] } });
  const forged = { ...add, archiveId: "evil", entry_uid: "evil", entry_uids: ["evil"], visibility_bits: 0 };
  expect(await captureCollections(forged, f.context)).toEqual({ collection_uid: "reading", name: "Reading", entry_count: 2 });
  expect(f.calls.filter((call) => call.method === "POST")).toEqual([
    { path: `${base}/collections/reading/entries`, method: "POST", body: { entry_uid: "entry-b", visibility_bits: 6 } },
  ]);
});

test("already-added captures succeed without rewriting any visibility", async () => {
  const f = fixture({ memberships: {
    "entry-a": [{ collection_uid: "reading", visibility_bits: 1 }],
    "entry-b": [{ collection_uid: "reading", visibility_bits: 2 }],
  } });
  expect(await captureCollections(add, f.context)).toEqual({ collection_uid: "reading", name: "Reading", entry_count: 2 });
  expect(f.calls.some((call) => call.method !== "GET")).toBe(false);
});

test("unions completed batch entries and deduplicates jobs, skipping failed captures", async () => {
  const f = fixture({
    jobs: [job, { ...job, job_uid: "second" }, { ...job, job_uid: "failed", status: "failed" }],
    details: {
      job: { status: "completed", entry_uids: ["entry-a", "entry-b", "entry-a"] },
      second: { status: "completed", entry_uids: ["entry-b", "entry-c"] },
    },
  });
  expect(await captureCollections({ ...add, jobUids: ["job", "second", "failed", "job"] }, f.context)).toEqual({ collection_uid: "reading", name: "Reading", entry_count: 3 });
  expect(f.calls.filter((call) => call.path.includes("/capture_jobs/")).map((call) => call.path)).toEqual([`${base}/capture_jobs/job`, `${base}/capture_jobs/second`]);
  expect(f.calls.filter((call) => call.method === "POST").map((call) => call.body)).toEqual([
    { entry_uid: "entry-a", visibility_bits: 6 },
    { entry_uid: "entry-b", visibility_bits: 6 },
    { entry_uid: "entry-c", visibility_bits: 6 },
  ]);
});

test("authorizes every saved job before API access, rejecting wrong origin/tab, unknown jobs and mixed archives", async () => {
  for (const jobs of [
    [], [{ ...job, origin: "https://other.example" }], [{ ...job, tabId: 8 }],
    [job, { ...job, job_uid: "second", archiveId: "other" }],
    [job, { ...job, job_uid: "second", tabId: 8 }],
  ]) {
    const f = fixture({ jobs });
    await expect(captureCollections({ ...list, jobUids: jobs.length > 1 ? ["job", "second"] : ["job"] }, f.context)).rejects.toThrow();
    expect(f.calls).toEqual([]);
  }
  const trusted = fixture({ jobs: [{ ...job, tabId: 8 }] });
  trusted.context.tabId = undefined;
  expect(await captureCollections(list, trusted.context)).toHaveProperty("entryCount", 2);
});

test("rejects unfinished local jobs before access and fresh noncompleted or empty output before membership mutations", async () => {
  for (const status of ["pending", "running", "cancelled"]) {
    const f = fixture({ jobs: [{ ...job, status }] });
    await expect(captureCollections(add, f.context)).rejects.toThrow();
    expect(f.calls).toEqual([]);
  }
  for (const detail of [
    { status: "pending", entry_uids: ["entry-a"] },
    { status: "running", entry_uids: ["entry-a"] },
    { status: "completed", entry_uids: [], entry_uid: "must-not-fallback" },
    { status: "completed", entry_uids: ["entry-a", ""] },
    { status: "completed" }, { status: "failed" },
  ]) {
    const f = fixture({ details: { job: detail } });
    await expect(captureCollections(add, f.context)).rejects.toThrow();
    expect(f.calls).toEqual([{ path: `${base}/capture_jobs/job`, method: "GET", body: undefined }]);
  }
  const failed = fixture({ jobs: [{ ...job, status: "failed" }] });
  await expect(captureCollections(add, failed.context)).rejects.toThrow();
  expect(failed.calls).toEqual([]);
});

test("supports legacy server entry_uid only when no entry_uids array is supplied", async () => {
  const f = fixture({ details: { job: { status: "completed", entry_uid: "legacy" } } });
  expect(await captureCollections(add, f.context)).toEqual({ collection_uid: "reading", name: "Reading", entry_count: 1 });
  expect(f.calls.at(-1)?.body).toEqual({ entry_uid: "legacy", visibility_bits: 6 });
});

test("rejects unknown and system collections instead of trusting caller metadata", async () => {
  for (const collectionUid of ["unknown", "default"]) {
    const f = fixture();
    await expect(captureCollections({ ...add, collectionUid }, f.context)).rejects.toThrow("not available");
    expect(f.calls.some((call) => call.method === "POST")).toBe(false);
  }
});

test("propagates read failures unchanged without mutation or retries", async () => {
  for (const errorPath of [`${base}/capture_jobs/job`, `${base}/collections`, `${base}/entries/entry-b/collections`]) {
    const f = fixture({ errorPath });
    await expect(captureCollections(add, f.context)).rejects.toBe(f.failure);
    expect(f.calls.filter((call) => call.path === errorPath)).toHaveLength(1);
    expect(f.calls.some((call) => call.method === "POST")).toBe(false);
  }
});

test("a partial multi-entry save rejects with the API error, stops, and never retries", async () => {
  const calls: Call[] = [];
  const f = fixture({ details: { job: { status: "completed", entry_uids: ["entry-a", "entry-b", "entry-c"] } } });
  const api = f.context.api;
  f.context.api = async (path, method = "GET", body) => {
    calls.push({ path, method, body });
    if (method === "POST" && typeof body === "object" && body !== null && "entry_uid" in body && body.entry_uid === "entry-b") throw f.failure;
    return api(path, method, body);
  };
  await expect(captureCollections(add, f.context)).rejects.toBe(f.failure);
  expect(calls.filter((call) => call.method === "POST").map((call) => call.body)).toEqual([
    { entry_uid: "entry-a", visibility_bits: 6 },
    { entry_uid: "entry-b", visibility_bits: 6 },
  ]);
});
