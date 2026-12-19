import { describe, expect, test } from "bun:test";
import { blobCleanupRun, blobCleanupScan } from "../../src/tools/maintenance";
import { entryStorage, storageRun, storageStatus } from "../../src/tools/storage";
import { callTool, connectInMemory, directContext, jsonOf, textOf } from "../helpers/inMemory";
import { ME, MockApi, testConfig } from "../helpers/mockFetch";

const backend = {
  id: "cold", label: "Cold", kind: "directory", enabled: true, priority: 10, required_for_eviction: true, encrypt: false,
  status: "offline", error_code: "storage_backend_offline", last_error: "unmounted", last_ok_at: null,
  last_sync_at: null, last_backup_at: null, last_scrub_at: null,
  present_count: 2, present_bytes: 10, pending_upload_count: 1, pending_upload_bytes: 5, pending_delete_count: 3,
  config: { path: "/private/storage-path" }, secrets: {}, prefix: "private-prefix",
};
const status = {
  archive_uid: "archive-uid", configured: true,
  policy: { mode: "remote_primary", keep_local_below_bytes: 1048576, max_local_bytes: null, min_local_age_hours: 168,
    min_free_disk_bytes: 2147483648, read_cache_max_bytes: 2147483648, read_cache_small_threshold_bytes: 4194304 },
  backup: { enabled: true, target_backends: ["cold"], interval_minutes: 360, retain_count: 14, encrypt: false, last_backup_at: null },
  encryption: { enabled: false, key_id: null, key_loaded: false, key_ref_kind: null },
  local: { blob_count: 1, blob_bytes: 5, cache_bytes: 0, spool_bytes: 0, disk_free_bytes: 100, disk_total_bytes: 200 },
  only_local_count: 1, only_local_bytes: 5, backends: [backend],
};
const placement = {
  pinned_local: false, summary: { all_local: false, remote_backends: ["cold"], offline_only: true },
  artifacts: [{ artifact_index: 0, artifact_role: "primary_media", sha256: "abc", byte_size: 10, pinned_local: false,
    local: false, available: false, locations: [{ backend_id: "cold", backend_label: "Cold", state: "present", encrypted: false, backend_status: "offline" }] }],
};

describe("storage tools", () => {
  test("status summarizes health and backlog without returning backend config", async () => {
    const api = new MockApi().on("GET", "/api/archives/:id/storage/status", { json: status });
    const result = await callTool(storageStatus, { archive: "main" }, directContext({ api }));
    expect(jsonOf(result)).toMatchObject({ archive: "main", only_local_count: 1, backends: [{ status: "offline", pending_delete_count: 3 }] });
    for (const hidden of ["/private/storage-path", "private-prefix", '"secrets"', '"config"']) expect(textOf(result)).not.toContain(hidden);
  });

  test("entry placement preserves remote-only offline state and encodes the entry id", async () => {
    const api = new MockApi().on("GET", "/api/archives/:id/entries/:uid/storage", { json: placement });
    const result = await callTool(entryStorage, { archive: "main", entry_uid: "entry/a" }, directContext({ api }));
    expect(jsonOf(result)).toMatchObject({ entry_uid: "entry/a", summary: { offline_only: true }, artifacts: [{ available: false }] });
    expect(api.requests[0]?.path).toBe("/api/archives/main/entries/entry%2Fa/storage");
  });

  test("actions forward exactly the contract bodies and return storage job ids", async () => {
    const api = new MockApi();
    const cases = [
      [{ action: "sync" }, { backend_id: null }],
      [{ action: "sync", backend_id: "cold" }, { backend_id: "cold" }],
      [{ action: "backup" }, {}],
      [{ action: "scrub", backend_id: "cold", mode: "deep", sample_percent: 25 }, { backend_id: "cold", mode: "deep", sample_percent: 25 }],
      [{ action: "reconcile", backend_id: "cold" }, { backend_id: "cold", delete_orphans: false, grace_seconds: 86400 }],
      [{ action: "reconcile", backend_id: "cold", delete_orphans: true, grace_seconds: 120 }, { backend_id: "cold", delete_orphans: true, grace_seconds: 120 }],
    ] as const;
    for (const [args, body] of cases) {
      api.on("POST", `/api/archives/:id/storage/actions/${args.action}`, { status: 202, json: { job_id: 17 } });
      expect(jsonOf(await callTool(storageRun, { archive: "main", confirm: true, ...args }, directContext({ api })))).toEqual({ archive: "main", action: args.action, job_id: 17 });
      expect(api.requests.at(-1)?.json).toEqual(body);
    }
  });

  test("invalid or inapplicable action inputs never reach the server", async () => {
    const api = new MockApi();
    for (const args of [
      { action: "scrub" }, { action: "reconcile" }, { action: "backup", backend_id: "cold" },
      { action: "sync", mode: "deep" }, { action: "scrub", backend_id: "cold", delete_orphans: false },
    ]) {
      const result = await callTool(storageRun, { confirm: true, ...args }, directContext({ api }));
      expect(result.isError).toBe(true);
    }
    for (const args of [
      { action: "sync" }, { action: "unknown", confirm: true },
      { action: "scrub", confirm: true, backend_id: "cold", sample_percent: 0 },
      { action: "reconcile", confirm: true, backend_id: "cold", grace_seconds: -1 },
    ]) await expect(callTool(storageRun, args, directContext({ api }))).rejects.toThrow();
    expect(api.requests).toHaveLength(0);
  });

  test("cleanup preserves legacy fields and forwards grace and remote options", async () => {
    const api = new MockApi()
      .on("GET", "/api/archives/:id/blob-cleanup", { json: { orphaned_blob_rows: 1, deletable_files: 1, total_bytes: 10, grace_seconds: 120, pending_remote_deletions: 2 } })
      .on("DELETE", "/api/archives/:id/blob-cleanup", { json: { deleted_blob_rows: 1, deleted_files: 1, freed_bytes: 10, errors: [], queued_remote_deletions: 3 } });
    expect(jsonOf(await callTool(blobCleanupScan, { archive: "main", grace_seconds: 120, include_remote: true }, directContext({ api })))).toMatchObject({ total_bytes: 10, grace_seconds: 120, pending_remote_deletions: 2 });
    expect(jsonOf(await callTool(blobCleanupRun, { archive: "main", confirm: true, grace_seconds: 120, include_remote: true }, directContext({ api })))).toMatchObject({ freed_bytes: 10, queued_remote_deletions: 3 });
    for (const req of api.requests) expect(req.query).toEqual({ grace_seconds: "120", include_remote: "true" });
    await expect(callTool(blobCleanupScan, { grace_seconds: 59 }, directContext({ api }))).rejects.toThrow();
  });

  test("roles and read-only mode expose only authorized storage tools", async () => {
    for (const [me, readonly, expected] of [
      [ME.guest, false, []], [ME.user, false, ["entry_storage"]],
      [ME.admin, false, ["entry_storage", "storage_run", "storage_status"]],
      [ME.owner, true, ["entry_storage", "storage_status"]],
    ] as const) {
      const connection = await connectInMemory({ me, config: testConfig({ readonly }) });
      try {
        const { tools } = await connection.client.listTools();
        expect(tools.map((t) => t.name).filter((n) => ["entry_storage", "storage_run", "storage_status"].includes(n)).sort()).toEqual([...expected]);
      } finally { await connection.close(); }
    }
  });
});
