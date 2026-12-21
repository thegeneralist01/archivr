import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { importStore, importStoreRemote, exportStore, storeImportStatus } from "../../src/tools/transfer";
import { callTool, directContext, jsonOf, textOf } from "../helpers/inMemory";
import { CANARY_TOKEN, MockApi } from "../helpers/mockFetch";

let root: string;
let downloads: string;
beforeAll(async () => {
  root = await mkdtemp(join(tmpdir(), "archivr-transfer-"));
  downloads = join(root, "downloads");
  await writeFile(join(root, "placeholder"), "x");
});
afterAll(async () => {
  await rm(root, { recursive: true, force: true });
});

const report = {
  source_archive_uid: "arch_src",
  source_archive_name: "Source",
  exported_at: "2026-12-21T00:00:00Z",
  entries_imported: 2,
  entries_skipped: 0,
  artifacts_imported: 3,
  blobs_imported: 1,
  blobs_reused: 1,
  files_imported: 0,
  bytes_imported: 10,
  tags_assigned: 1,
  collections_created: 1,
  collections_merged: 0,
  summaries_imported: 0,
  transcriptions_imported: 0,
  runs_imported: 1,
  warnings: [],
};

function job(status: string, overrides: Record<string, unknown> = {}) {
  return {
    job_uid: "xfer_1",
    kind: "import_file",
    status,
    stage: status === "running" ? "importing" : null,
    error: null,
    report: status === "completed" ? report : null,
    created_at: "2026-12-21T00:00:00Z",
    updated_at: "2026-12-21T00:00:00Z",
    finished_at: status === "completed" ? "2026-12-21T00:00:01Z" : null,
    ...overrides,
  };
}

describe("store transfer tools", () => {
  test("export_store streams the bundle into the download directory", async () => {
    const bytes = new Uint8Array([0x50, 0x4b, 0x03, 0x04, 1, 2, 3]);
    const api = new MockApi().on("GET", "/api/archives/:id/store/export", () =>
      new Response(bytes, {
        status: 200,
        headers: {
          "content-type": "application/zip",
          "content-disposition": 'attachment; filename="archivr-store-main.zip"',
        },
      }),
    );
    const result = await callTool(exportStore, { archive: "main" }, directContext({
      api,
      config: { downloadDir: downloads },
    }));
    const body = jsonOf(result) as { saved_to: string; bytes: number; content_type: string; archive: string };
    expect(body.archive).toBe("main");
    expect(body.bytes).toBe(bytes.length);
    expect(body.content_type).toBe("application/zip");
    expect(body.saved_to).toBe(join(downloads, "archivr-store-main.zip"));
    expect([...new Uint8Array(await readFile(body.saved_to))]).toEqual([...bytes]);
    expect(api.requests[0]?.path).toBe("/api/archives/main/store/export");
  });

  test("import_store streams options and file in multipart and returns the job", async () => {
    const bundle = join(root, "bundle.zip");
    await writeFile(bundle, "PK-test-bundle");
    const api = new MockApi().on("POST", "/api/archives/:id/store/import", { status: 202, json: { job_uid: "xfer_1" } });
    const result = await callTool(importStore, {
      archive: "main",
      path: bundle,
      dates: "now",
      collections: "merge",
      tags: "skip",
      visibility: "private",
      ids: "new",
      wait: false,
    }, directContext({
      api,
      config: { uploadRoots: [root], maxUploadBytes: 1024, downloadDir: downloads },
    }));
    expect(jsonOf(result)).toMatchObject({ status: "accepted", job_uid: "xfer_1" });
    const request = api.requests.at(-1)!;
    expect(request.path).toBe("/api/archives/main/store/import");
    const form = await new Response(request.bodyBytes, {
      headers: { "content-type": request.headers.get("content-type") ?? "" },
    }).formData();
    expect(JSON.parse(form.get("options") as string)).toEqual({
      dates: "now",
      collections: "merge",
      tags: "skip",
      visibility: "private",
      ids: "new",
    });
    expect(await (form.get("file") as File).text()).toBe("PK-test-bundle");
  });

  test("import_store with wait=true returns the completed report", async () => {
    const bundle = join(root, "bundle-wait.zip");
    await writeFile(bundle, "PK-wait");
    const api = new MockApi()
      .on("POST", "/api/archives/:id/store/import", { status: 202, json: { job_uid: "xfer_1" } })
      .on("GET", "/api/archives/:id/store/import_jobs/:uid", { json: job("completed") });
    const result = await callTool(importStore, {
      archive: "main",
      path: bundle,
      wait: true,
      wait_timeout_s: 1,
    }, directContext({ api, config: { uploadRoots: [root], maxUploadBytes: 1024 } }));
    expect(jsonOf(result)).toMatchObject({
      status: "completed",
      job_uid: "xfer_1",
      report: { entries_imported: 2, blobs_imported: 1 },
    });
  });

  test("import_store_remote forwards the source token but never echoes it", async () => {
    const api = new MockApi()
      .on("POST", "/api/archives/:id/store/import/remote", {
        status: 400,
        json: { error: `source rejected ${CANARY_TOKEN}` },
      });
    const result = await callTool(importStoreRemote, {
      archive: "main",
      source_url: "https://archivr-a.example",
      source_archive_id: "personal",
      source_token: CANARY_TOKEN,
      wait: false,
    }, directContext({ api }));
    expect(result.isError).toBe(true);
    expect(textOf(result)).not.toContain(CANARY_TOKEN);
    const request = api.requests.at(-1)!;
    expect(request.path).toBe("/api/archives/main/store/import/remote");
    expect(request.json).toEqual({
      source_url: "https://archivr-a.example",
      source_archive_id: "personal",
      source_token: CANARY_TOKEN,
      options: { dates: "preserve", collections: "new", tags: "merge", visibility: "preserve", ids: "preserve" },
    });
  });

  test("store_import_status reads a job and waits when asked", async () => {
    const api = new MockApi()
      .on("GET", "/api/archives/:id/store/import_jobs/:uid", { json: job("running") });
    const immediate = await callTool(storeImportStatus, { archive: "main", job_uid: "xfer_1" }, directContext({ api }));
    expect(jsonOf(immediate)).toMatchObject({ job_uid: "xfer_1", status: "running", stage: "importing" });

    const doneApi = new MockApi()
      .on("GET", "/api/archives/:id/store/import_jobs/:uid", { json: job("completed") });
    const waited = await callTool(storeImportStatus, {
      archive: "main", job_uid: "xfer_1", wait: true, wait_timeout_s: 1,
    }, directContext({ api: doneApi }));
    expect(jsonOf(waited)).toMatchObject({ status: "completed", report: { entries_imported: 2 } });
  });

  test("download and upload limits are enforced before calling the server", async () => {
    const api = new MockApi();
    const outside = join(tmpdir(), "outside-archivr-transfer.zip");
    await writeFile(outside, "x");
    try {
      const result = await callTool(importStore, { archive: "main", path: outside, wait: false }, directContext({
        api,
        config: { uploadRoots: [root], maxUploadBytes: 1024 },
      }));
      expect(result.isError).toBe(true);
      expect(api.requests).toHaveLength(0);
    } finally {
      await rm(outside, { force: true });
    }
    const dest = await callTool(exportStore, { archive: "main", dest_dir: "../escape" }, directContext({
      api,
      config: { downloadDir: downloads },
    }));
    expect(dest.isError).toBe(true);
    expect(api.requests).toHaveLength(0);
  });
});
