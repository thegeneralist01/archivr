import { lstat, unlink } from "node:fs/promises";
import { join } from "node:path";
import type { CallToolResult } from "@modelcontextprotocol/sdk/types.js";
import { z } from "zod";
import { seg } from "../client/http";
import { StoreImportAcceptedSchema, StoreImportJobSchema } from "../client/schemas";
import { openDownloadTarget, resolveUploadFile, sanitizeFileName } from "../lib/files";
import { openMultipartFile } from "../lib/multipart";
import { jsonResult } from "../lib/output";
import { resolveDestDir } from "./artifacts";
import { waitFor, waitInput } from "./jobs";
import { archiveInput, defineTool, openWorld, READ, WRITE, type ToolModule } from "./registry";

type StoreImportJob = z.infer<typeof StoreImportJobSchema>;

const STORE_TRANSFER_TIMEOUT_MS = 24 * 60 * 60 * 1000;
const STORE_IMPORT_WAIT_S = 120;

const importOptionsInput = {
  dates: z.enum(["preserve", "now"]).optional().describe("preserve (default) keeps original entry/collection/run dates; now stamps the import time."),
  collections: z.enum(["new", "merge"]).optional().describe("new (default) recreates source collections; merge maps by slug into existing collections."),
  tags: z.enum(["merge", "skip"]).optional().describe("merge (default) creates and assigns tag paths; skip leaves tags untouched."),
  visibility: z.enum(["preserve", "private"]).optional().describe("preserve (default) keeps source visibility; private forces entries and memberships private."),
  ids: z.enum(["preserve", "new"]).optional().describe("preserve (default) keeps entry UIDs and skips existing ones; new assigns fresh UIDs."),
};

function buildImportOptions(args: {
  dates?: "preserve" | "now";
  collections?: "new" | "merge";
  tags?: "merge" | "skip";
  visibility?: "preserve" | "private";
  ids?: "preserve" | "new";
}) {
  return {
    dates: args.dates ?? "preserve",
    collections: args.collections ?? "new",
    tags: args.tags ?? "merge",
    visibility: args.visibility ?? "preserve",
    ids: args.ids ?? "preserve",
  };
}

const storeJobPath = (archive: string, jobUid: string): string =>
  `/api/archives/${seg(archive)}/store/import_jobs/${seg(jobUid)}`;

function jobSummary(job: StoreImportJob) {
  return {
    job_uid: job.job_uid,
    kind: job.kind,
    status: job.status,
    stage: job.stage ?? null,
    error: job.error ?? null,
    report: job.report ?? null,
    created_at: job.created_at,
    updated_at: job.updated_at,
    finished_at: job.finished_at ?? null,
  };
}

async function waitForImport(
  ctx: Parameters<typeof waitFor>[0],
  archive: string,
  jobUid: string,
  timeoutS: number,
  extra: Record<string, unknown> = {},
): Promise<CallToolResult> {
  const outcome = await waitFor(
    ctx,
    timeoutS,
    (signal) => ctx.client.request("GET", storeJobPath(archive, jobUid), { schema: StoreImportJobSchema, signal }),
    (job) => job.status === "completed" || job.status === "failed",
    (job) => (job.stage ? `store import ${job.status}: ${job.stage}` : `store import ${job.status}`),
  );
  if (outcome.kind === "done") {
    const job = jobSummary(outcome.value);
    const body = { ...job, ...extra };
    return outcome.value.status === "failed"
      ? { isError: true, content: [{ type: "text", text: JSON.stringify(body) }] }
      : jsonResult(body);
  }
  if (outcome.kind === "aborted") {
    return jsonResult({
      status: "aborted",
      job_uid: jobUid,
      ...(outcome.last?.status === undefined ? {} : { server_status: outcome.last.status }),
      ...extra,
      hint: "Polling was cancelled. The import is NOT cancelled: it continues on the server. Check it with store_import_status.",
    });
  }
  return jsonResult({
    status: "running",
    job_uid: jobUid,
    ...(outcome.last?.status === undefined ? {} : { server_status: outcome.last.status }),
    ...(outcome.last?.stage ? { stage: outcome.last.stage } : {}),
    ...extra,
    hint:
      `Still running after ${timeoutS}s; the import continues on the server. ` +
      "Call store_import_status with this job_uid (wait=true to wait longer).",
  });
}

async function finishImport(
  ctx: Parameters<typeof waitFor>[0],
  archive: string,
  accepted: { job_uid: string },
  args: { wait: boolean; wait_timeout_s: number },
  extra: Record<string, unknown> = {},
): Promise<CallToolResult> {
  if (!args.wait) {
    return jsonResult({
      status: "accepted",
      job_uid: accepted.job_uid,
      ...extra,
      hint: "Store import accepted. Call store_import_status with this job_uid (wait=true to wait) for progress and the report.",
    });
  }
  return waitForImport(ctx, archive, accepted.job_uid, args.wait_timeout_s, extra);
}

async function removeExistingFile(path: string): Promise<void> {
  try {
    const info = await lstat(path);
    if (info.isFile()) await unlink(path);
  } catch {
    // Nothing there.
  }
}

export const exportStore = defineTool({
  name: "export_store",
  title: "Export the archive store",
  description:
    "Admin. Stream the whole archive as an archivr-store ZIP into the local download directory (ARCHIVR_MCP_DOWNLOAD_DIR). " +
    "Includes entries, artifacts, blobs, tags, collections, notes, completed summaries and transcriptions, and run history. " +
    "Excludes accounts, storage backend settings/secrets, capture jobs, crawl graphs and search indexes. " +
    "An existing file is never overwritten unless overwrite: true; otherwise a numbered name is used.",
  toolset: "admin",
  minRole: "admin",
  annotations: WRITE,
  input: {
    ...archiveInput,
    dest_dir: z.string().min(1).optional().describe("Directory inside the download directory (default: the download directory itself)."),
    overwrite: z.boolean().default(false).describe("Replace an existing file with the same name instead of choosing a numbered name."),
  },
  async handler(args, ctx) {
    const archive = await ctx.archive(args);
    const dir = await resolveDestDir(ctx.config.downloadDir, args.dest_dir);
    const response = await ctx.client.stream("GET", `/api/archives/${seg(archive)}/store/export`, {
      timeoutMs: STORE_TRANSFER_TIMEOUT_MS,
    });
    const disposition = response.headers.get("content-disposition") ?? "";
    const serverName = /filename="([^"]+)"/.exec(disposition)?.[1] ?? `archivr-store-${archive}.zip`;
    const name = sanitizeFileName(serverName, "archivr-store.zip");
    if (args.overwrite) await removeExistingFile(join(dir, name));
    const { path, handle } = await openDownloadTarget(dir, name);
    let bytes = 0;
    try {
      const reader = response.body?.getReader();
      if (reader !== undefined) {
        for (;;) {
          const { done, value } = await reader.read();
          if (done) break;
          await handle.write(value);
          bytes += value.byteLength;
        }
      }
      await handle.close();
    } catch (error) {
      await handle.close().catch(() => {});
      throw error;
    }
    return jsonResult({
      saved_to: path,
      bytes,
      content_type: response.headers.get("content-type") || "application/zip",
      archive,
      hint: "The ZIP is untrusted archive data. Move it to the destination instance and import it with import_store, or use import_store_remote there.",
    });
  },
});

export const importStore = defineTool({
  name: "import_store",
  title: "Import a store bundle",
  description:
    "Admin. Upload an archivr-store ZIP from the machine running this MCP server and import it into the archive. " +
    "The path must be absolute, inside ARCHIVR_MCP_UPLOAD_ROOTS, not on the sensitive-file denylist and within ARCHIVR_MCP_MAX_UPLOAD_BYTES. " +
    "The upload is streamed, not loaded into memory. Import options control dates, collections, tags, visibility and entry IDs. " +
    "Returns a store import job_uid; with wait=true (default false) polls until completion and returns the report.",
  toolset: "admin",
  minRole: "admin",
  annotations: WRITE,
  input: {
    ...archiveInput,
    path: z.string().min(1).describe("Absolute path of the archivr-store ZIP"),
    ...importOptionsInput,
    ...waitInput(STORE_IMPORT_WAIT_S, false),
  },
  async handler(args, ctx) {
    const file = await resolveUploadFile(args.path, {
      roots: ctx.config.uploadRoots,
      maxBytes: ctx.config.maxUploadBytes,
    });
    const archive = await ctx.archive(args);
    const options = buildImportOptions(args);
    const multipart = await openMultipartFile({
      path: file.realPath,
      size: file.size,
      fileName: file.name,
      contentType: "application/zip",
      fields: { options: JSON.stringify(options) },
    });
    let accepted;
    try {
      accepted = await ctx.client.request("POST", `/api/archives/${seg(archive)}/store/import`, {
        body: {
          stream: multipart.stream,
          contentType: multipart.contentType,
          contentLength: multipart.contentLength,
        },
        schema: StoreImportAcceptedSchema,
        timeoutMs: STORE_TRANSFER_TIMEOUT_MS,
      });
    } catch (error) {
      throw multipart.failure() ?? error;
    } finally {
      await multipart.dispose();
    }
    return finishImport(ctx, archive, accepted, args, {
      uploaded: { filename: file.name, size: file.size },
    });
  },
});

export const importStoreRemote = defineTool({
  name: "import_store_remote",
  title: "Import a store from another instance",
  description:
    "Admin. Pull an archivr-store bundle directly from another Archivr instance and import it into the archive. " +
    "Requires an API token for an admin on the source instance (a read-scope token is sufficient); the destination server " +
    "uses it once to fetch GET {source_url}/api/archives/{source_archive_id}/store/export and never stores it. " +
    "The source URL must use http or https. Import options control dates, collections, tags, visibility and entry IDs. " +
    "Returns a store import job_uid; with wait=true (default false) polls until completion and returns the report.",
  toolset: "credentials",
  minRole: "admin",
  annotations: openWorld(WRITE),
  input: {
    ...archiveInput,
    source_url: z.string().min(1).describe("Base URL of the source Archivr instance (http or https)"),
    source_archive_id: z.string().min(1).describe("Archive id on the source instance (from its server registry)"),
    source_token: z.string().optional().describe("API token for an admin on the source instance; read scope is sufficient"),
    ...importOptionsInput,
    ...waitInput(STORE_IMPORT_WAIT_S, false),
  },
  async handler(args, ctx) {
    const archive = await ctx.archive(args);
    const accepted = await ctx.client.request("POST", `/api/archives/${seg(archive)}/store/import/remote`, {
      json: {
        source_url: args.source_url,
        source_archive_id: args.source_archive_id,
        source_token: args.source_token ?? null,
        options: buildImportOptions(args),
      },
      schema: StoreImportAcceptedSchema,
      timeoutMs: 60_000,
    });
    return finishImport(ctx, archive, accepted, args);
  },
});

export const storeImportStatus = defineTool({
  name: "store_import_status",
  title: "Store import status",
  description:
    "Admin. Read a store import job's status, stage, error and report. With wait=true polls until the job completes or fails " +
    "(or wait_timeout_s elapses; a timeout returns status 'running', not an error).",
  toolset: "admin",
  minRole: "admin",
  annotations: READ,
  input: {
    ...archiveInput,
    job_uid: z.string().min(1).describe("Store import job uid returned by import_store or import_store_remote"),
    ...waitInput(STORE_IMPORT_WAIT_S, false),
  },
  async handler(args, ctx) {
    const archive = await ctx.archive(args);
    if (!args.wait) {
      const job = await ctx.client.request("GET", storeJobPath(archive, args.job_uid), {
        schema: StoreImportJobSchema,
      });
      return jsonResult({ archive, ...jobSummary(job) });
    }
    return waitForImport(ctx, archive, args.job_uid, args.wait_timeout_s, { archive });
  },
});

export const transferTools: ToolModule = () => [exportStore, importStore, storeImportStatus];
