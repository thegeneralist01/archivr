import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { UNTRUSTED_NOTICE } from "../../src/lib/output";
import { captureUrl } from "../../src/tools/capture";
import {
  classifyCrawlLinks,
  decideCrawlLinks,
  getCaptureJob,
  getCrawlTree,
  listCaptureJobs,
  listCrawlNodes,
} from "../../src/tools/jobs";
import { callTool, connectInMemory, directContext, jsonOf, textOf } from "../helpers/inMemory";
import { installFakeClock, sequence, type FakeClock } from "../helpers/fakeClock";
import { ME, MockApi } from "../helpers/mockFetch";

const A = "main";
const CAPTURES = `/api/archives/${A}/captures`;
const JOBS = `/api/archives/${A}/capture_jobs`;
const JOB = `${JOBS}/:job_uid`;
const TREE = `${JOB}/crawl/tree`;
const NODES = `${JOB}/crawl/nodes`;
const DECISIONS = `${JOB}/crawl/decisions`;

const counts = { saved: 18, pending_review: 1136, queued: 0, in_progress: 0, denied: 1, depth_capped: 85, failed: 0, skipped: 0, discovered: 1240 };
const crawlView = (state: string, extra: Record<string, unknown> = {}) => ({
  state,
  external_mode: "prompt",
  seed_url: "https://docs.example/guide/",
  scope: "prefix",
  scope_url: "https://docs.example/guide/",
  max_depth: 5,
  max_pages: 100,
  max_pages_per_external_host: 30,
  respect_robots: true,
  counts,
  global_slots_used: 18,
  root_entry_uid: "ent_root",
  preview_ready: true,
  needs_session_resupply: false,
  discovery_capped: false,
  context_capped: false,
  classifier: { enabled: true, calls_used: 0, calls_cap: 40, auto_candidates_used: 0 },
  revisions: { data: 42, policy: 7, classifier: 3 },
  ...extra,
});
const job = (status: string, extra: Record<string, unknown> = {}) => ({
  job_uid: "job_1",
  archive_id: A,
  run_uid: null,
  status,
  error_text: null,
  notes_json: null,
  created_at: "t",
  updated_at: "t",
  created_by: "usr_user",
  ...extra,
});
const waitingJob = (state = "awaiting_review", view: Record<string, unknown> = {}) =>
  job("running", {
    notes_json: JSON.stringify({ crawl: { state, external_mode: "prompt", pending_review: 1136, saved: 18 } }),
    crawl: crawlView(state, view),
  });
const node = (id: number, extra: Record<string, unknown> = {}) => ({
  id,
  url: `https://other.org/a${id}`,
  label: `other.org/a${id}`,
  host: "other.org",
  scope_bucket: "external_host",
  entity_hint: "page",
  depth: 3,
  hops_left: 2,
  acquisition_state: "unfetched",
  review_state: "pending_review",
  skip_reason: null,
  child_count: 0,
  verdict: "unclassified",
  verdict_source: null,
  entry_uid: null,
  ...extra,
});
const tree = {
  parent: node(1, { url: "https://docs.example/guide/", scope_bucket: "in_scope", review_state: "auto" }),
  lineage: [],
  in_scope: { total: 0, nodes: [], next_cursor: null },
  outside_prefix: { total: 0, nodes: [], next_cursor: null },
  external: {
    total_hosts: 312,
    total_urls: 1122,
    hosts: [
      { host: "github.com", count: 47, recommended: 12, pending: 47, queued: 0, saved: 0, denied: 0 },
      { host: "other.org", count: 9, recommended: 0, pending: 9, queued: 0, saved: 0, denied: 0 },
    ],
    next_cursor: "h2",
  },
  depth_capped: { count: 85 },
  revisions: { data: 42, policy: 7, classifier: 3 },
};
const commandResponse = (extra: Record<string, unknown> = {}) => ({
  command_id: "cmd_1",
  policy_version: 8,
  data_revision: 43,
  queued_count: 2,
  deferred_by_host_cap_count: 0,
  deferred_node_ids: [],
  denied_count: 0,
  reverted_count: 0,
  already_started_count: 0,
  undo_available: true,
  ...extra,
});

/** Parse a result whose JSON follows the untrusted-data notice line. */
function untrustedJsonOf(result: unknown): unknown {
  const text = textOf(result);
  expect(text.startsWith(`${UNTRUSTED_NOTICE}\n`)).toBe(true);
  return JSON.parse(text.slice(UNTRUSTED_NOTICE.length + 1)) as unknown;
}

let clock: FakeClock;
beforeEach(() => {
  clock = installFakeClock();
});
afterEach(() => clock.restore());

const setup = () => {
  const api = new MockApi();
  return { api, direct: directContext({ api, config: { archive: A } }) };
};

describe("capture_url external crawl options", () => {
  test("forwards the external-link fields and rejects values outside the contract", async () => {
    const { api, direct } = setup();
    api.on("POST", CAPTURES, { status: 202, json: { job_uid: "job_1", status: "pending" } });
    await callTool(
      captureUrl,
      {
        locator: "https://docs.example/guide/",
        crawl: true,
        crawl_external_mode: "prompt",
        crawl_max_pages_per_external_host: 0,
        crawl_classify_external: true,
        wait: false,
      },
      direct,
    );
    expect(api.calls("POST", CAPTURES)[0]?.json).toEqual({
      locator: "https://docs.example/guide/",
      crawl: true,
      crawl_external_mode: "prompt",
      crawl_max_pages_per_external_host: 0,
      crawl_classify_external: true,
    });
    for (const bad of [
      { crawl_external_mode: "ask" },
      { crawl_max_pages_per_external_host: 1001 },
      { crawl_max_pages_per_external_host: -1 },
      { crawl_max_pages_per_external_host: 2.5 },
      { crawl_classify_external: "yes" },
    ]) {
      await expect(callTool(captureUrl, { locator: "https://x.test", ...bad }, direct)).rejects.toThrow();
    }
  });

  test("a crawl that parks for review ends the wait early with counts, top hosts and the decision tool", async () => {
    const { api, direct } = setup();
    api.on("POST", CAPTURES, { status: 202, json: { job_uid: "job_1", status: "pending" } });
    api.on(
      "GET",
      JOB,
      sequence([
        { json: job("running", { crawl: crawlView("crawling") }) },
        { json: waitingJob() },
      ]),
    );
    api.on("GET", TREE, { json: tree });
    const result = await callTool(captureUrl, { locator: "https://docs.example/guide/", crawl: true, crawl_external_mode: "prompt" }, direct);
    expect(result.isError).toBeUndefined();
    const body = jsonOf(result) as Record<string, unknown>;
    expect(body).toMatchObject({
      status: "awaiting_review",
      server_status: "running",
      job_uid: "job_1",
      external_mode: "prompt",
      pending_review: 1136,
      counts,
      root_entry_uid: "ent_root",
      preview_ready: true,
      needs_session_resupply: false,
      policy_version: 7,
      external_hosts: 312,
      top_hosts: [
        { host: "github.com", count: 47, pending: 47, recommended: 12 },
        { host: "other.org", count: 9, pending: 9, recommended: 0 },
      ],
    });
    expect(body["hint"]).toContain("decide_crawl_links");
    expect(body["hint"]).toContain("1136");
    expect(api.calls("GET", `${JOBS}/job_1`)).toHaveLength(2);
    expect(api.calls("GET", `${JOBS}/job_1/crawl/tree`)[0]?.query).toEqual({ node_limit: "1", host_limit: "10" });
    // It did not wait out the timeout.
    expect(clock.elapsed()).toBeLessThan(120_000);
  });

  test("notes-only waiting state (no crawl view) still ends the wait, and a tree failure only drops the host overview", async () => {
    const { api, direct } = setup();
    api.on("POST", CAPTURES, { status: 202, json: { job_uid: "job_1", status: "pending" } });
    api.on("GET", JOB, {
      json: job("running", { notes_json: JSON.stringify({ crawl: { state: "awaiting_review", pending_review: 4, saved: 2, root_entry_uid: "ent_r" } }) }),
    });
    api.on("GET", TREE, { status: 500, json: { error: "boom" } });
    const body = jsonOf(await callTool(captureUrl, { locator: "https://docs.example/", crawl: true }, direct)) as Record<string, unknown>;
    expect(body).toMatchObject({ status: "awaiting_review", pending_review: 4, root_entry_uid: "ent_r", counts: { saved: 2, pending_review: 4 } });
    expect(body).not.toHaveProperty("top_hosts");
  });
});

describe("get_capture_job and crawl state", () => {
  test("without wait the job exposes the crawl view and a review hint", async () => {
    const { api, direct } = setup();
    api.on("GET", JOB, { json: waitingJob() });
    const body = jsonOf(await callTool(getCaptureJob, { job_uid: "job_1" }, direct)) as Record<string, unknown>;
    expect(body).toMatchObject({ status: "running", crawl: { state: "awaiting_review", root_entry_uid: "ent_root", revisions: { policy: 7 } } });
    expect(body["hint"]).toContain("decide_crawl_links");
    expect(api.calls("GET", `${JOBS}/job_1/crawl/tree`)).toHaveLength(0);
  });

  test("a running crawl from notes only gets a crawl summary without a waiting hint", async () => {
    const { api, direct } = setup();
    api.on("GET", JOB, { json: job("running", { notes_json: JSON.stringify({ crawl: { state: "crawling", saved: 3 } }) }) });
    const body = jsonOf(await callTool(getCaptureJob, { job_uid: "job_1" }, direct)) as Record<string, unknown>;
    expect(body["crawl"]).toEqual({ state: "crawling", saved: 3 });
    expect(body).not.toHaveProperty("hint");
  });

  test("wait=true on an already waiting crawl returns its summary at once", async () => {
    const { api, direct } = setup();
    api.on("GET", JOB, { json: waitingJob() });
    api.on("GET", TREE, { json: tree });
    const body = jsonOf(await callTool(getCaptureJob, { job_uid: "job_1", wait: true }, direct)) as Record<string, unknown>;
    expect(body["status"]).toBe("awaiting_review");
    expect(api.calls("GET", `${JOBS}/job_1`)).toHaveLength(1);
    expect(clock.elapsed()).toBe(0);
  });

  test("a crawl paused after a restart names the session choices", async () => {
    const { api, direct } = setup();
    api.on("GET", JOB, { json: waitingJob("paused_restart", { needs_session_resupply: true }) });
    api.on("GET", TREE, { json: tree });
    const result = await callTool(getCaptureJob, { job_uid: "job_1", wait: true }, direct);
    expect(result.isError).toBeUndefined();
    const body = jsonOf(result) as Record<string, unknown>;
    expect(body).toMatchObject({ status: "paused_restart", needs_session_resupply: true });
    expect(body["hint"]).toContain("resume_without_session");
  });

  test("a finished crawl whose notes still say awaiting_review is terminal, not waiting", async () => {
    const { api, direct } = setup();
    api.on("GET", JOB, { json: job("completed", { crawl: crawlView("completed"), notes_json: JSON.stringify({ crawl: { state: "awaiting_review" } }) }) });
    const body = jsonOf(await callTool(getCaptureJob, { job_uid: "job_1", wait: true }, direct)) as Record<string, unknown>;
    expect(body["status"]).toBe("completed");
    expect(body).not.toHaveProperty("hint");
  });

  test("list rows carry the crawl state", async () => {
    const { api, direct } = setup();
    api.on("GET", JOBS, { json: [waitingJob(), job("completed")] });
    const body = jsonOf(await callTool(listCaptureJobs, {}, direct)) as { items: Array<Record<string, unknown>> };
    expect(body.items[0]?.["crawl_state"]).toBe("awaiting_review");
    expect(body.items[1]).not.toHaveProperty("crawl_state");
  });
});

describe("get_crawl_tree and list_crawl_nodes", () => {
  test("tree forwards paging and filters, encodes the job and marks URLs as untrusted data", async () => {
    const { api, direct } = setup();
    api.on("GET", TREE, { json: tree });
    const result = await callTool(
      getCrawlTree,
      { job_uid: "../job", parent: 5, host_q: "git", node_limit: 10, host_limit: 5, host_cursor: "h2" },
      direct,
    );
    expect(untrustedJsonOf(result)).toMatchObject({ external: { total_hosts: 312 }, revisions: { policy: 7 } });
    const request = api.requests[0];
    expect(request?.path).toBe(`${JOBS}/..%2Fjob/crawl/tree`);
    expect(request?.query).toEqual({ parent: "5", host_q: "git", node_limit: "10", host_limit: "5", host_cursor: "h2" });
  });

  test("nodes forwards the review-queue filters", async () => {
    const { api, direct } = setup();
    api.on("GET", NODES, { json: { total: 1, nodes: [node(9)], next_cursor: null, revisions: tree.revisions } });
    const result = await callTool(
      listCrawlNodes,
      { job_uid: "job_1", review_state: "pending_review", verdict: "recommended", host: "github.com", sort: "depth", limit: 100, cursor: "c1" },
      direct,
    );
    expect(untrustedJsonOf(result)).toMatchObject({ total: 1, nodes: [{ id: 9, review_state: "pending_review" }] });
    expect(api.calls("GET", `${JOBS}/job_1/crawl/nodes`)[0]?.query).toEqual({
      review_state: "pending_review",
      verdict: "recommended",
      host: "github.com",
      sort: "depth",
      limit: "100",
      cursor: "c1",
    });
    await expect(callTool(listCrawlNodes, { job_uid: "job_1", review_state: "waiting" }, direct)).rejects.toThrow();
  });
});

describe("decide_crawl_links", () => {
  test("reads the current policy version, generates a command id and defaults approvals to site mode", async () => {
    const { api, direct } = setup();
    api.on("GET", JOB, { json: waitingJob() });
    api.on("POST", DECISIONS, { json: commandResponse() });
    const result = await callTool(decideCrawlLinks, { job_uid: "job_1", action: "approve", node_ids: [3, 4] }, direct);
    expect(result.isError).toBeUndefined();
    const sent = api.calls("POST", `${JOBS}/job_1/crawl/decisions`)[0]?.json as Record<string, unknown>;
    expect(sent).toMatchObject({ expected_policy_version: 7, action: "approve", node_ids: [3, 4], mode: "site" });
    expect(sent).not.toHaveProperty("expected_classifier_revision");
    expect(String(sent["client_command_id"])).toMatch(/^[0-9a-f-]{36}$/);
    const body = jsonOf(result) as Record<string, unknown>;
    expect(body).toMatchObject({ command_id: "cmd_1", queued_count: 2, client_command_id: sent["client_command_id"], action: "approve" });
    expect(body["hint"]).toContain("action=undo command_id=cmd_1");
  });

  test("an explicit version and command id are sent as given without reading the job", async () => {
    const { api, direct } = setup();
    api.on("POST", DECISIONS, { json: commandResponse({ deferred_by_host_cap_count: 3, deferred_node_ids: [7, 8, 9] }) });
    const result = await callTool(
      decideCrawlLinks,
      { job_uid: "job_1", action: "approve_host", host: "github.com", recommended_only: true, mode: "page", expected_policy_version: 5, expected_classifier_revision: 3, client_command_id: "6f1c2a3b-4d5e-4f60-8a71-92b3c4d5e6f7" },
      direct,
    );
    expect(api.calls("GET", `${JOBS}/job_1`)).toHaveLength(0);
    expect(api.requests[0]?.json).toEqual({
      client_command_id: "6f1c2a3b-4d5e-4f60-8a71-92b3c4d5e6f7",
      expected_policy_version: 5,
      expected_classifier_revision: 3,
      action: "approve_host",
      host: "github.com",
      recommended_only: true,
      mode: "page",
    });
    expect((jsonOf(result) as Record<string, unknown>)["hint"]).toContain("3 link(s) stayed pending");
  });

  test("recommended host approvals pin the classifier revision even with an explicit policy version", async () => {
    const { api, direct } = setup();
    api.on("GET", JOB, { json: waitingJob() });
    api.on("POST", DECISIONS, { json: commandResponse() });
    const result = await callTool(decideCrawlLinks, {
      job_uid: "job_1", action: "approve_host", host: "github.com",
      recommended_only: true, expected_policy_version: 7,
    }, direct);
    expect(result.isError).toBeUndefined();
    expect(api.calls("POST", `${JOBS}/job_1/crawl/decisions`)[0]?.json).toMatchObject({
      action: "approve_host", expected_policy_version: 7, expected_classifier_revision: 3,
    });
  });

  test("approve_all_pending pins the classifier revision too; parameterless actions send no params", async () => {
    const { api, direct } = setup();
    api.on("GET", JOB, { json: waitingJob() });
    api.on("POST", DECISIONS, { json: commandResponse() });
    await callTool(decideCrawlLinks, { job_uid: "job_1", action: "approve_all_pending" }, direct);
    await callTool(decideCrawlLinks, { job_uid: "job_1", action: "finish" }, direct);
    const [all, finish] = api.calls("POST", `${JOBS}/job_1/crawl/decisions`).map((r) => r.json as Record<string, unknown>);
    expect(all).toMatchObject({ action: "approve_all_pending", expected_policy_version: 7, expected_classifier_revision: 3 });
    expect(Object.keys(finish ?? {}).sort()).toEqual(["action", "client_command_id", "expected_policy_version"]);
  });

  test("missing or unrelated parameters are refused before any request", async () => {
    const { api, direct } = setup();
    for (const [args, message] of [
      [{ action: "approve" }, "action approve needs node_ids."],
      [{ action: "undo" }, "action undo needs command_id."],
      [{ action: "deny", node_ids: [1], mode: "page" }, "mode is not used by action deny."],
      [{ action: "finish", host: "a.org" }, "host is not used by action finish."],
    ] as const) {
      const result = await callTool(decideCrawlLinks, { job_uid: "job_1", ...args }, direct);
      expect(result.isError).toBe(true);
      expect(textOf(result)).toBe(message);
    }
    expect(api.requests).toHaveLength(0);
    await expect(callTool(decideCrawlLinks, { job_uid: "job_1", action: "classify" }, direct)).rejects.toThrow();
    await expect(callTool(decideCrawlLinks, { job_uid: "job_1", action: "approve", node_ids: [] }, direct)).rejects.toThrow();
  });

  test("decision conflicts explain how to recover; other errors keep their code", async () => {
    const { api, direct } = setup();
    api.on("POST", DECISIONS, sequence([
      { status: 409, json: { error: "policy changed", code: "stale_policy_version" } },
      { status: 409, json: { error: "host is full", code: "host_budget_reached" } },
      { status: 400, json: { error: "bad", code: "invalid_command" } },
    ]));
    const args = { job_uid: "job_1", action: "approve", node_ids: [1], expected_policy_version: 1 };
    const stale = await callTool(decideCrawlLinks, args, direct);
    expect(stale.isError).toBe(true);
    expect(textOf(stale)).toContain("Conflict (409)");
    expect(textOf(stale)).toContain("(code: stale_policy_version)");
    expect(textOf(stale)).toContain("Re-read get_crawl_tree");
    expect(textOf(await callTool(decideCrawlLinks, args, direct))).toContain("approve_host queues up to the remaining slots");
    const invalid = textOf(await callTool(decideCrawlLinks, args, direct));
    expect(invalid).toContain("Invalid request (400). Server said: bad (code: invalid_command)");
  });

  test("a read-scope token's refusal is surfaced", async () => {
    const { api, direct } = setup();
    api.on("POST", DECISIONS, { status: 403, text: "read-only token" });
    const result = await callTool(decideCrawlLinks, { job_uid: "job_1", action: "deny", node_ids: [1], expected_policy_version: 1 }, direct);
    expect(result.isError).toBe(true);
    expect(textOf(result)).toContain("read scope");
  });

  test("a job without a crawl view cannot be decided on without an explicit version", async () => {
    const { api, direct } = setup();
    api.on("GET", JOB, { json: job("running") });
    const result = await callTool(decideCrawlLinks, { job_uid: "job_1", action: "finish" }, direct);
    expect(result.isError).toBe(true);
    expect(textOf(result)).toContain("not a crawl");
    expect(api.calls("POST", `${JOBS}/job_1/crawl/decisions`)).toHaveLength(0);
  });
});

describe("classify_crawl_links", () => {
  test("posts a classify command with the current policy version", async () => {
    const { api, direct } = setup();
    api.on("GET", JOB, { json: waitingJob() });
    api.on("POST", DECISIONS, { json: commandResponse({ queued_count: 0 }) });
    const result = await callTool(classifyCrawlLinks, { job_uid: "job_1", limit: 25 }, direct);
    expect(result.isError).toBeUndefined();
    expect(api.calls("POST", `${JOBS}/job_1/crawl/decisions`)[0]?.json).toMatchObject({
      action: "classify",
      limit: 25,
      expected_policy_version: 7,
    });
    expect((jsonOf(result) as Record<string, unknown>)["hint"]).toContain("verdict=recommended");
  });
});

describe("visibility", () => {
  test("read-only mode keeps the crawl views and hides the crawl decisions", async () => {
    const c = await connectInMemory({ me: ME.user, config: { readonly: true } });
    try {
      const names = (await c.client.listTools()).tools.map((t) => t.name);
      expect(names).toContain("get_crawl_tree");
      expect(names).toContain("list_crawl_nodes");
      expect(names).not.toContain("decide_crawl_links");
      expect(names).not.toContain("classify_crawl_links");
    } finally {
      await c.close();
    }
  });

  test("guests do not see crawl tools", async () => {
    const c = await connectInMemory({ me: ME.guest });
    try {
      const names = (await c.client.listTools()).tools.map((t) => t.name);
      for (const name of ["get_crawl_tree", "list_crawl_nodes", "decide_crawl_links", "classify_crawl_links"]) {
        expect(names).not.toContain(name);
      }
    } finally {
      await c.close();
    }
  });
});
