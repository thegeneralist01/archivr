import { Database } from "bun:sqlite";
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { join } from "node:path";
import { ARCHIVE_ID, E2E_DISABLED, Fixture, obj } from "./harness";

// A durable waiting graph, not a browser/network capture fixture. Exercise real
// HTTP authorization and command persistence through the real stdio MCP server.
describe.skipIf(E2E_DISABLED)("e2e: remote crawl review isolation", () => {
  let fx: Fixture;
  beforeAll(async () => { fx = await Fixture.create(); });
  afterAll(async () => { await fx.teardown(); });

  test("waiting links can be inspected and denied only by their creator or an admin", async () => {
    const user = await fx.mcp(fx.cast.user.token);
    const other = await fx.mcp(fx.cast.user2.token);
    const admin = await fx.mcp(fx.cast.admin.token);
    // Use a real capture solely to obtain a valid local archive user/run owner.
    const captured = obj(await user.call("capture_text", { title: "Crawl fixture owner", body: "fixture", wait: true }));
    const db = new Database(join(fx.server.archivePath, "archivr.sqlite"));
    const jobUid = "job_crawl_review_e2e";
    const runUid = "run_crawl_review_e2e";
    let targetId: number;
    try {
      db.exec("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;");
      db.transaction(() => {
        const owner = db.query("SELECT created_by_user_id AS id FROM archive_runs WHERE run_uid = ?")
          .get(captured["run_uid"]) as { id: number };
        const now = new Date().toISOString();
        db.query("INSERT INTO archive_runs (run_uid, created_by_user_id, started_at, status) VALUES (?, ?, ?, 'in_progress')")
          .run(runUid, owner.id, now);
        db.query("INSERT INTO capture_jobs (job_uid, archive_id, run_uid, status, crawl_state, created_at, updated_at, created_by) VALUES (?, ?, ?, 'running', 'awaiting_review', ?, ?, ?)")
          .run(jobUid, ARCHIVE_ID, runUid, now, now, fx.cast.user.uid);
        db.query("INSERT INTO crawl_sessions (run_uid, job_uid, locator, seed_url, seed_origin, seed_host, seed_prefix, scope_url, scope_mode, external_mode, max_depth, max_pages, capture_recipe_json, node_count, next_discovery_ordinal, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, '/', ?, 'host', 'prompt', 3, 100, '{}', 2, 3, ?, ?)")
          .run(runUid, jobUid, "https://seed.example/", "https://seed.example/", "https://seed.example", "seed.example", "https://seed.example/", now, now);
        const seed = db.query("INSERT INTO crawl_nodes (run_uid, request_key, page_key, fetch_url, exact_origin, normalized_host, scope_bucket, discovery_ordinal, first_discovered_depth, acquisition_state, review_state, produced_entry_id, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, 'in_scope', 1, 0, 'saved', 'auto', (SELECT id FROM archived_entries WHERE entry_uid = ?), ?, ?)")
          .run(runUid, "https://seed.example/", "https://seed.example/", "https://seed.example/", "https://seed.example", "seed.example", captured["entry_uids"][0], now, now);
        const target = db.query("INSERT INTO crawl_nodes (run_uid, request_key, page_key, fetch_url, exact_origin, normalized_host, scope_bucket, primary_parent_node_id, discovery_ordinal, first_discovered_depth, acquisition_state, review_state, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, 'external_host', ?, 2, 1, 'unfetched', 'pending_review', ?, ?)")
          .run(runUid, "https://outside.example/research", "https://outside.example/research", "https://outside.example/research", "https://outside.example", "outside.example", Number(seed.lastInsertRowid), now, now);
        targetId = Number(target.lastInsertRowid);
        db.query("INSERT INTO crawl_edges (run_uid, from_node_id, to_node_id, edge_kind, raw_href, target_origin, created_at) VALUES (?, ?, ?, 'link', ?, ?, ?)")
          .run(runUid, Number(seed.lastInsertRowid), targetId, "https://outside.example/research", "https://outside.example", now);
      })();
    } finally { db.close(); }

    const waiting = obj(await user.call("get_capture_job", { job_uid: jobUid, wait: true }));
    expect(waiting["status"]).toBe("awaiting_review");
    const tree = await user.call("get_crawl_tree", { job_uid: jobUid });
    expect(tree.isError).toBe(false);
    expect(tree.text).toContain("outside.example");
    const nodes = await user.call("list_crawl_nodes", { job_uid: jobUid, review_state: "pending_review" });
    expect(nodes.isError).toBe(false);
    expect(nodes.text).toContain("https://outside.example/research");
    for (const tool of ["get_crawl_tree", "list_crawl_nodes"]) {
      const denied = await other.call(tool, { job_uid: jobUid });
      expect(denied.isError).toBe(true);
      expect(denied.text).toContain("404");
    }
    expect((await admin.call("get_crawl_tree", { job_uid: jobUid })).isError).toBe(false);

    const command = { job_uid: jobUid, action: "deny", node_ids: [targetId!], expected_policy_version: 1, client_command_id: "0b8f2d4e-1a3c-4b5d-9e6f-7a8b9c0d1e2f" };
    const forbidden = await other.call("decide_crawl_links", command);
    expect(forbidden.isError).toBe(true);
    expect(forbidden.text).toContain("404");
    const readToken = await fx.server.mintToken(fx.cast.user.cookie, "crawl-read", { scope: "read" });
    const readOnly = await fx.mcp(readToken.token);
    const readDenied = await readOnly.call("decide_crawl_links", command);
    expect(readDenied.isError).toBe(true);
    expect(readDenied.text).toContain("403");
    const result = await user.call("decide_crawl_links", command);
    expect(result.isError, result.text).toBe(false);
    const replay = await user.call("decide_crawl_links", command);
    expect(replay.isError).toBe(false);
    expect(obj(replay)["command_id"]).toBe(obj(result)["command_id"]);
    const deniedNodes = await user.call("list_crawl_nodes", { job_uid: jobUid, review_state: "denied" });
    expect(deniedNodes.isError).toBe(false);
    expect(deniedNodes.text).toContain("https://outside.example/research");
  });
});
