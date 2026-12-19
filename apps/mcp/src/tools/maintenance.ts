import { z } from "zod";
import { ArchivrApiError, ToolUserError } from "../client/errors";
import { seg } from "../client/http";
import { BlobCleanupResultSchema, BlobCleanupScanSchema } from "../client/schemas";
import { jsonResult } from "../lib/output";
import { archiveInput, confirmInput, defineTool, DESTRUCTIVE, READ, type ToolModule } from "./registry";

/** Cleanup may include queued remote work. */
const SCAN_TIMEOUT_MS = 120_000;
const CLEANUP_TIMEOUT_MS = 600_000;
const MAX_REPORTED_ERRORS = 20;

const cleanupInput = {
  grace_seconds: z.number().int().min(60).max(Number.MAX_SAFE_INTEGER).optional()
    .describe("Minimum orphan age in seconds (at least 60; server default 900)."),
  include_remote: z.boolean().optional().describe("Include remote orphan accounting."),
};

/** 409 means captures or subtitle fetches are active; turn it into advice rather than a bare conflict. */
function busyMessage(error: ArchivrApiError, action: string): ToolUserError {
  const detail = error.serverMessage === "" ? "" : ` Server said: ${error.serverMessage}.`;
  return new ToolUserError(
    `Cannot ${action} right now: captures or subtitle fetches are still in progress.${detail} ` +
      "Wait for them to finish (list_capture_jobs) and try again.",
  );
}

export const blobCleanupScan = defineTool({
  name: "blob_cleanup_scan",
  title: "Scan for orphaned blobs",
  description:
    "Admin. Dry run: count orphaned blobs past the grace period, reclaimable bytes and pending remote deletions. " +
    "Changes nothing. Refused (with advice) while captures are running. Run blob_cleanup_run to delete.",
  toolset: "admin",
  minRole: "admin",
  annotations: READ,
  input: { ...archiveInput, ...cleanupInput },
  async handler(args, ctx) {
    const archive = await ctx.archive(args);
    try {
      const scan = await ctx.client.request("GET", `/api/archives/${seg(archive)}/blob-cleanup`, {
        schema: BlobCleanupScanSchema,
        query: { grace_seconds: args.grace_seconds, include_remote: args.include_remote },
        timeoutMs: SCAN_TIMEOUT_MS,
      });
      return jsonResult({ archive, ...scan });
    } catch (error) {
      if (error instanceof ArchivrApiError && error.status === 409) throw busyMessage(error, "scan for orphaned blobs");
      throw error;
    }
  },
});

export const blobCleanupRun = defineTool({
  name: "blob_cleanup_run",
  title: "Delete orphaned blobs",
  description:
    "Admin. Permanently delete orphaned blobs past the grace period: local files are removed now, remote deletions are queued until reachable. Run blob_cleanup_scan " +
    "first. Refused (409) while captures or subtitle fetches are running. Can take minutes on large archives. Irreversible.",
  toolset: "admin",
  minRole: "admin",
  annotations: DESTRUCTIVE,
  input: { ...archiveInput, ...cleanupInput, ...confirmInput },
  async handler(args, ctx) {
    const archive = await ctx.archive(args);
    try {
      const result = await ctx.client.request("DELETE", `/api/archives/${seg(archive)}/blob-cleanup`, {
        schema: BlobCleanupResultSchema,
        query: { grace_seconds: args.grace_seconds, include_remote: args.include_remote },
        timeoutMs: CLEANUP_TIMEOUT_MS,
      });
      const { errors, ...counts } = result;
      return jsonResult({
        archive,
        ...counts,
        error_count: errors.length,
        errors: errors.slice(0, MAX_REPORTED_ERRORS),
        ...(errors.length > MAX_REPORTED_ERRORS ? { errors_truncated: true } : {}),
      });
    } catch (error) {
      if (error instanceof ArchivrApiError && error.status === 409) throw busyMessage(error, "clean up blobs");
      throw error;
    }
  },
});

export const maintenanceTools: ToolModule = () => [blobCleanupScan, blobCleanupRun];
