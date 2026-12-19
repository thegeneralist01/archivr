import { z } from "zod";
import { ToolUserError } from "../client/errors";
import { seg } from "../client/http";
import { EntryStorageSchema, StorageActionAcceptedSchema, StorageStatusSchema } from "../client/schemas";
import { jsonResult } from "../lib/output";
import { archiveInput, confirmInput, defineTool, DESTRUCTIVE, READ, type ToolModule } from "./registry";

export const storageStatus = defineTool({
  name: "storage_status",
  title: "Archive storage status",
  description:
    "Admin. Read storage policy, encryption/key availability, local/cache/spool usage, backend health, sync/delete backlog and last backup/scrub. " +
    "No credentials or backend configuration are returned. Backend CRUD, secrets and encryption setup are web-UI only (Settings → Storage).",
  toolset: "admin",
  minRole: "admin",
  annotations: READ,
  input: { ...archiveInput },
  async handler(args, ctx) {
    const archive = await ctx.archive(args);
    const status = await ctx.client.request("GET", `/api/archives/${seg(archive)}/storage/status`, { schema: StorageStatusSchema });
    return jsonResult({
      archive,
      archive_uid: status.archive_uid,
      configured: status.configured,
      policy: status.policy,
      backup: status.backup,
      encryption: status.encryption,
      local: status.local,
      only_local_count: status.only_local_count,
      only_local_bytes: status.only_local_bytes,
      backends: status.backends.map((b) => ({
        id: b.id, label: b.label, kind: b.kind, enabled: b.enabled, priority: b.priority,
        required_for_eviction: b.required_for_eviction, encrypt: b.encrypt,
        status: b.status, error_code: b.error_code, last_error: b.last_error, last_ok_at: b.last_ok_at,
        last_sync_at: b.last_sync_at, last_backup_at: b.last_backup_at, last_scrub_at: b.last_scrub_at,
        present_count: b.present_count, present_bytes: b.present_bytes,
        pending_upload_count: b.pending_upload_count, pending_upload_bytes: b.pending_upload_bytes,
        pending_delete_count: b.pending_delete_count,
      })),
    });
  },
});

export const storageRun = defineTool({
  name: "storage_run",
  title: "Run storage maintenance",
  description:
    "Admin. Queue sync (including policy eviction), backup, scrub or reconcile; returns a numeric storage job_id, not a capture job_uid. " +
    "Requires confirm:true because sync can offload local copies and reconcile can permanently delete orphans. " +
    "backend_id is optional for sync, required for scrub/reconcile, unavailable for backup. Scrub mode defaults to fast; sample_percent (1–100) applies only to scrub. " +
    "Reconcile defaults to a dry run; delete_orphans and grace_seconds (default 86400) apply only to reconcile. " +
    "Monitor jobs in Settings → Storage. Backend CRUD, secrets and encryption setup are web-UI only.",
  toolset: "admin",
  minRole: "admin",
  annotations: DESTRUCTIVE,
  input: {
    ...archiveInput,
    ...confirmInput,
    action: z.enum(["sync", "backup", "scrub", "reconcile"]),
    backend_id: z.string().min(1).optional(),
    mode: z.enum(["fast", "deep"]).optional(),
    sample_percent: z.number().min(1).max(100).optional(),
    delete_orphans: z.boolean().optional(),
    grace_seconds: z.number().int().min(0).max(Number.MAX_SAFE_INTEGER).optional(),
  },
  async handler(args, ctx) {
    const { action, backend_id, mode, sample_percent, delete_orphans, grace_seconds } = args;
    if ((action === "scrub" || action === "reconcile") && backend_id === undefined) {
      throw new ToolUserError(`backend_id is required for ${action}.`);
    }
    if (action === "backup" && backend_id !== undefined) throw new ToolUserError("backup uses the configured target_backends; omit backend_id.");
    if (action !== "scrub" && (mode !== undefined || sample_percent !== undefined)) {
      throw new ToolUserError("mode and sample_percent apply only to scrub.");
    }
    if (action !== "reconcile" && (delete_orphans !== undefined || grace_seconds !== undefined)) {
      throw new ToolUserError("delete_orphans and grace_seconds apply only to reconcile.");
    }
    const archive = await ctx.archive(args);
    const json = action === "sync" ? { backend_id: backend_id ?? null }
      : action === "backup" ? {}
      : action === "scrub" ? { backend_id, mode: mode ?? "fast", sample_percent: sample_percent ?? 100 }
      : { backend_id, delete_orphans: delete_orphans ?? false, grace_seconds: grace_seconds ?? 86400 };
    const accepted = await ctx.client.request("POST", `/api/archives/${seg(archive)}/storage/actions/${action}`, {
      json,
      schema: StorageActionAcceptedSchema,
    });
    return jsonResult({ archive, action, job_id: accepted.job_id });
  },
});

export const entryStorage = defineTool({
  name: "entry_storage",
  title: "Entry storage placement",
  description: "Read an entry's per-artifact local/remote placement, encryption, pin and availability status. Hidden entries answer 404. Pin/offload controls are in the web UI.",
  toolset: "core",
  minRole: "user",
  annotations: READ,
  input: { ...archiveInput, entry_uid: z.string().min(1) },
  async handler(args, ctx) {
    const archive = await ctx.archive(args);
    const placement = await ctx.client.request("GET", `/api/archives/${seg(archive)}/entries/${seg(args.entry_uid)}/storage`, {
      schema: EntryStorageSchema,
    });
    return jsonResult({ archive, entry_uid: args.entry_uid, ...placement });
  },
});

export const storageTools: ToolModule = () => [storageStatus, storageRun, entryStorage];
