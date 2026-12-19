import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { ARCHIVE_ID, E2E_DISABLED, Fixture, obj, restPoll } from "./harness";
import { assertNoLeaks } from "./leaks";

describe.skipIf(E2E_DISABLED)("e2e: storage status, placement and maintenance", () => {
  let fx: Fixture;
  beforeAll(async () => { fx = await Fixture.create(); });
  afterAll(async () => { await fx.teardown(); });

  test("local capture has readable placement; only admins see maintenance and can queue work", async () => {
    const user = await fx.mcp(fx.cast.user.token);
    const admin = await fx.mcp(fx.cast.admin.token);
    const captured = obj(await user.call("capture_text", { title: "Storage placement", body: "Storage scenario content", wait: true }));
    const entry_uid: string = captured["entry_uids"][0];
    const placement = obj(await user.call("entry_storage", { entry_uid }));
    expect(placement).toMatchObject({ pinned_local: false, summary: { all_local: true, remote_backends: [], offline_only: false } });
    expect(placement["artifacts"][0]).toMatchObject({ local: true, available: true, pinned_local: false });
    const missing = await user.call("entry_storage", { entry_uid: "entry_missing" });
    expect(missing.isError).toBe(true);
    expect(missing.text).toContain("404");
    expect(user.toolNames).not.toContain("storage_status");
    expect(user.toolNames).not.toContain("storage_run");

    const status = obj(await admin.call("storage_status"));
    expect(status).toMatchObject({ configured: false, policy: { mode: "local_only" }, backends: [] });
    expect(status["local"]["blob_count"]).toBeGreaterThanOrEqual(1);
    const sync = obj(await admin.call("storage_run", { action: "sync", confirm: true }));
    expect(sync["job_id"]).toBeGreaterThan(0);
    expect(sync["action"]).toBe("sync");

    const scan = obj(await admin.call("blob_cleanup_scan", { grace_seconds: 120, include_remote: true }));
    expect(scan).toMatchObject({ grace_seconds: 120, pending_remote_deletions: 0 });
    const cleanup = obj(await admin.call("blob_cleanup_run", { grace_seconds: 120, include_remote: true, confirm: true }));
    expect(cleanup["queued_remote_deletions"]).toBe(0);
    // Grace and artifact references keep the just-captured content readable.
    expect((await user.call("get_artifact", { entry_uid, artifact_index: 0 })).text).toContain("Storage scenario content");

    const token = await fx.server.mintToken(fx.cast.admin.cookie, "storage-read", { scope: "read" });
    const readOnly = await fx.mcp(token.token);
    expect((await readOnly.call("storage_status")).isError).toBe(false);
    const refused = await readOnly.call("storage_run", { action: "sync", confirm: true });
    expect(refused.isError).toBe(true);
    expect(refused.text).toContain("403");
    expect(refused.text).toContain("read scope");
    const direct = await fx.server.rest("GET", `/api/archives/${ARCHIVE_ID}/storage/status`, { token: fx.cast.user.token });
    expect(direct.status).toBe(403);
    assertNoLeaks(fx);
  });

  test("directory replication, scrub, snapshot backup and dry-run reconciliation via MCP", async () => {
    const admin = await fx.mcp(fx.cast.admin.token);
    const auth = { token: fx.cast.admin.token };
    const storagePath = `/api/archives/${ARCHIVE_ID}/storage`;
    const initial = obj(await admin.call("storage_status"));
    const root = join(fx.workDir, "storage-remote");
    const prefix = `archives/${initial["archive_uid"]}`;
    // Provisioning is deliberately REST-only in this fixture, not an MCP credential/setup tool.
    const added = await fx.server.rest("POST", `${storagePath}/backends`, {
      ...auth,
      body: { id: "cold", label: "Cold disk", kind: "directory", enabled: true, priority: 10,
        required_for_eviction: true, encrypt: false, prefix, config: { path: root }, init_directory: true },
    });
    expect(added.status, added.text).toBe(201);
    const policy = await fx.server.rest("PUT", `${storagePath}/policy`, {
      ...auth,
      body: { local: { ...initial["policy"], mode: "replicated" },
        backup: { enabled: true, target_backends: ["cold"], interval_minutes: 360, retain_count: 2, encrypt: false } },
    });
    expect(policy.status, policy.text).toBe(200);
    const captured = obj(await admin.call("capture_text", { title: "Remote replica", body: "replicated storage content", wait: true }));
    const entry_uid: string = captured["entry_uids"][0];

    for (const args of [
      { action: "sync", backend_id: "cold" },
      { action: "scrub", backend_id: "cold", mode: "deep", sample_percent: 100 },
      { action: "backup" },
      { action: "reconcile", backend_id: "cold", delete_orphans: false, grace_seconds: 86400 },
    ]) {
      const accepted = obj(await admin.call("storage_run", { ...args, confirm: true }));
      const jobs = await restPoll(fx.server, `${storagePath}/jobs?limit=50`, auth,
        (body) => body?.jobs?.some((job: { id: number; status: string }) => job.id === accepted["job_id"] && job.status !== "running"));
      expect(jobs.jobs.find((job: { id: number }) => job.id === accepted["job_id"])).toMatchObject({ status: "completed" });
    }
    const placement = obj(await admin.call("entry_storage", { entry_uid }));
    expect(placement["summary"]).toMatchObject({ all_local: true, remote_backends: ["cold"], offline_only: false });
    expect(placement["artifacts"][0]["locations"]).toContainEqual(expect.objectContaining({ backend_id: "cold", state: "present" }));
    const status = obj(await admin.call("storage_status"));
    expect(status["backends"][0]).toMatchObject({ id: "cold", status: "online", pending_upload_count: 0 });
    const latest = JSON.parse(readFileSync(join(root, prefix, "snapshots", "latest.json"), "utf8"));
    expect(latest.encrypted).toBe(false);
    expect(existsSync(join(root, latest.db_key))).toBe(true);
    expect(existsSync(join(root, latest.meta_key))).toBe(true);
    assertNoLeaks(fx);
  });
});
