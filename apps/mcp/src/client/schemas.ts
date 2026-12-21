import { z } from "zod";

/**
 * Response schemas for the Archivr REST API.
 *
 * Existing endpoints are derived from the server's serde structs (Rust `Option<T>` is
 * always serialized, so those fields are `.nullable()`). Fields added by the MCP API
 * extensions (docs/api-contract.md, superseded by the precise spec in the archivr repo
 * at docs/superpowers/specs/2026-10-08-mcp-api-extensions.md) are `.optional()` so the
 * client keeps working against a server that predates them.
 *
 * All objects are loose: unknown extra fields pass through untouched.
 */

const looseObject = z.looseObject;
const nullableString = z.string().nullable();
const uidList = z.array(z.string());

// ── Archives ────────────────────────────────────────────────────────────────

/** GET /api/archives. `archive_path` is redacted for non-admins (A: hardening), so optional. */
export const MountedArchiveSchema = looseObject({
  id: z.string(),
  label: z.string(),
  archive_path: z.string().optional(),
});
export const MountedArchiveListSchema = z.array(MountedArchiveSchema);

/** GET /api/archives/:id/info (I1, ADMIN): counts and sizes only, no filesystem paths. */
export const ArchiveInfoSchema = looseObject({
  archive_id: z.string(),
  label: z.string(),
  name: z.string().nullable().optional(),
  entry_count: z.number(),
  root_entry_count: z.number(),
  child_entry_count: z.number().optional(),
  artifact_count: z.number(),
  blob_count: z.number(),
  blob_bytes: z.number(),
  tag_count: z.number(),
  collection_count: z.number(),
  run_count: z.number(),
  summary_count: z.number(),
  job_counts: looseObject({
    pending: z.number(),
    running: z.number(),
    completed: z.number(),
    failed: z.number(),
  }),
  db_bytes: z.number().optional(),
});

// ── Entries ─────────────────────────────────────────────────────────────────

export const EntrySummarySchema = looseObject({
  entry_uid: z.string(),
  archived_at: z.string(),
  source_kind: z.string(),
  entity_kind: z.string(),
  title: nullableString,
  visibility: z.string(),
  original_url: nullableString,
  artifact_count: z.number(),
  total_artifact_bytes: z.number(),
  parent_entry_uid: nullableString,
  has_favicon: z.boolean(),
  cached_bytes: z.number(),
  child_count: z.number(),
  cacheable_bytes: z.number(),
});
export const EntrySummaryListSchema = z.array(EntrySummarySchema);

/** Where a search matched inside an entry's contents (search results only). */
export const SearchMatchSchema = looseObject({
  field: z.string(),
  snippet: z.string(),
  count: z.number(),
  child_entry_uid: z.string().optional(),
  child_title: nullableString.optional(),
});
export const SearchHitListSchema = z.array(
  EntrySummarySchema.extend({ matches: z.array(SearchMatchSchema).optional() }),
);

export const EntryArtifactSummarySchema = looseObject({
  artifact_role: z.string(),
  storage_area: z.string(),
  relpath: z.string(),
  byte_size: z.number().nullable(),
});

export const SummaryStatusSchema = z.string(); // "pending" | "completed" | "failed" (server-defined)

export const EntrySummaryRecordSchema = looseObject({
  summary_uid: z.string(),
  entry_uid: z.string(),
  provider_kind: z.string(),
  resolved_model: nullableString,
  provider_model: nullableString,
  prompt_version: z.string(),
  input_sha256: z.string(),
  status: SummaryStatusSchema,
  summary_text: nullableString,
  error_text: nullableString,
  created_at: z.string(),
  updated_at: z.string(),
  completed_at: nullableString,
});

export const SubtitleTrackInfoSchema = looseObject({
  artifact_index: z.number(),
  relpath: z.string(),
  language: nullableString,
  kind: z.string(),
  format: z.string(),
  engine: nullableString.optional(),
  model: nullableString.optional(),
});

export const EntryTranscriptionRecordSchema = looseObject({
  transcription_uid: z.string(),
  entry_uid: z.string(),
  engine_kind: z.string(),
  engine_model: nullableString,
  language: nullableString,
  status: SummaryStatusSchema,
  artifact_relpath: nullableString,
  error_text: nullableString,
  created_at: z.string(),
  updated_at: z.string(),
  completed_at: nullableString,
});

/** GET /api/archives/:id/entries/:uid */
export const EntryDetailSchema = looseObject({
  summary: EntrySummarySchema,
  note: nullableString.optional(),
  structured_root_relpath: z.string(), // Empty for content-addressed archives; retained for older servers.
  source_metadata_json: z.string(),
  display_metadata_json: nullableString,
  artifacts: z.array(EntryArtifactSummarySchema),
  subtitle_tracks: z.array(SubtitleTrackInfoSchema).optional(),
  latest_transcription: EntryTranscriptionRecordSchema.nullable().optional(),
  transcription_attempt: EntryTranscriptionRecordSchema.nullable().optional(),
  transcribable: z.boolean().optional(),
  latest_summary: EntrySummaryRecordSchema.nullable(),
  summary_attempt: EntrySummaryRecordSchema.nullable(),
});

/** PUT .../entries/:uid/note */
export const EntryNoteResponseSchema = looseObject({ note: nullableString });

/** GET .../entries/:uid/summary. `attempt` is omitted for guests. */
export const EntrySummaryResponseSchema = looseObject({
  entry_uid: z.string(),
  summary: EntrySummaryRecordSchema.nullable(),
  attempt: EntrySummaryRecordSchema.nullable().optional(),
});

/** POST .../entries/:uid/summary: 200 (cached completed row) or 202 (pending row). */
export const RequestSummaryResponseSchema = EntrySummaryRecordSchema;

/** GET .../entries/:uid/transcription. `transcription` and `attempt` are omitted for guests. */
export const EntryTranscriptionResponseSchema = looseObject({
  entry_uid: z.string(),
  transcribable: z.boolean().optional(),
  tracks: z.array(SubtitleTrackInfoSchema).optional(),
  transcription: EntryTranscriptionRecordSchema.nullable().optional(),
  attempt: EntryTranscriptionRecordSchema.nullable().optional(),
});

/** POST .../entries/:uid/transcription: 202 Accepted. */
export const RequestTranscriptionResponseSchema = looseObject({
  transcription_uid: z.string(),
  entry_uid: z.string(),
  engine_kind: z.string().optional(),
  engine_model: nullableString.optional(),
  language: nullableString.optional(),
  status: SummaryStatusSchema,
});

export const TranscriptionEngineSchema = looseObject({
  kind: z.string(),
  label: z.string(),
  english_only: z.boolean().optional(),
  languages: z.array(z.string()).optional(),
});
export const TranscriptionEngineListSchema = z.array(TranscriptionEngineSchema);

export const ThreadTitleResponseSchema = looseObject({ entry_uid: z.string(), title: z.string() });
export const TextTitleResponseSchema = looseObject({ title: z.string() });
export const MediaTokenResponseSchema = looseObject({ url: z.string(), expires_in_secs: z.number() });

// ── Tags ────────────────────────────────────────────────────────────────────

export const TagSchema = looseObject({
  tag_uid: z.string(),
  name: z.string(),
  slug: z.string(),
  full_path: z.string(),
});
export const TagListSchema = z.array(TagSchema);

export interface TagNode {
  tag: z.infer<typeof TagSchema>;
  entry_count: number;
  subtree_count: number;
  children: TagNode[];
  [key: string]: unknown;
}
export const TagNodeSchema: z.ZodType<TagNode> = z.lazy(() =>
  looseObject({
    tag: TagSchema,
    entry_count: z.number(),
    subtree_count: z.number(),
    children: z.array(TagNodeSchema),
  }),
);
export const TagTreeSchema = z.array(TagNodeSchema);

// ── Collections ─────────────────────────────────────────────────────────────

export const CollectionSummarySchema = looseObject({
  collection_uid: z.string(),
  name: z.string(),
  slug: z.string(),
  default_visibility_bits: z.number(),
  requires_auth: z.boolean(),
  created_at: z.string(),
});
export const CollectionListSchema = z.array(CollectionSummarySchema);

export const CollectionEntrySchema = looseObject({
  entry_uid: z.string(),
  title: nullableString,
  source_kind: z.string(),
  archived_at: z.string(),
  original_url: nullableString,
  collection_visibility_bits: z.number(),
});
export const CollectionDetailSchema = CollectionSummarySchema.extend({
  entries: z.array(CollectionEntrySchema),
});

export const EntryCollectionMembershipSchema = looseObject({
  collection_uid: z.string(),
  name: z.string(),
  visibility_bits: z.number(),
});
export const EntryCollectionMembershipListSchema = z.array(EntryCollectionMembershipSchema);

// ── Captures, jobs, runs, uploads ───────────────────────────────────────────

/** 202 from POST captures / captures/text / rearchive. */
export const CaptureAcceptedSchema = looseObject({ job_uid: z.string(), status: z.string() });

/** 202 from POST capture_jobs/:uid/cancel. */
export const CaptureCancelSchema = looseObject({
  job_uid: z.string(),
  status: z.string(),
  cancel_requested: z.boolean(),
});

export const UploadResultSchema = looseObject({
  /** `file://` locator of the staged upload; the only `file:` locator capture accepts. */
  locator: z.string(),
  filename: z.string(),
  size: z.number(),
});

/** One item of a capture job (J2: `items[]`, capped at 200 server-side). */
export const CaptureJobItemSchema = looseObject({
  requested_locator: nullableString.optional(),
  status: z.string().optional(),
  error_text: nullableString.optional(),
  entry_uid: nullableString.optional(),
});

// ── Crawls (external-link review, design 2026-12-20) ────────────────────────

const optionalCount = z.number().optional();

/** Revision counters of a crawl; `policy` is the `expected_policy_version` for decisions. */
export const CrawlRevisionsSchema = looseObject({
  data: z.number(),
  policy: z.number(),
  classifier: z.number(),
});

/** Per-state node counts of a crawl. */
export const CrawlCountsSchema = looseObject({
  saved: optionalCount,
  pending_review: optionalCount,
  queued: optionalCount,
  in_progress: optionalCount,
  denied: optionalCount,
  depth_capped: optionalCount,
  failed: optionalCount,
  skipped: optionalCount,
  discovered: optionalCount,
});

/** `crawl` on GET .../capture_jobs/:uid: null for non-crawl jobs and older servers omit it. */
export const CrawlJobViewSchema = looseObject({
  state: z.string(),
  external_mode: z.string().optional(),
  seed_url: z.string().optional(),
  scope: z.string().optional(),
  scope_url: z.string().optional(),
  max_depth: optionalCount,
  max_pages: optionalCount,
  max_pages_per_external_host: optionalCount,
  respect_robots: z.boolean().optional(),
  counts: CrawlCountsSchema.optional(),
  global_slots_used: optionalCount,
  root_entry_uid: nullableString.optional(),
  preview_ready: z.boolean().optional(),
  needs_session_resupply: z.boolean().optional(),
  discovery_capped: z.boolean().optional(),
  context_capped: z.boolean().optional(),
  classifier: looseObject({
    enabled: z.boolean().optional(),
    calls_used: optionalCount,
    calls_cap: optionalCount,
    auto_candidates_used: optionalCount,
  }).optional(),
  revisions: CrawlRevisionsSchema.optional(),
});

/** `crawl` inside a job's `notes_json` (progress summary written by the crawl engine). */
export const CrawlNotesSchema = looseObject({
  state: z.string().optional(),
  external_mode: z.string().optional(),
  pending_review: optionalCount,
  queued: optionalCount,
  saved: optionalCount,
  denied: optionalCount,
  failed: optionalCount,
  root_entry_uid: nullableString.optional(),
  preview_ready: z.boolean().optional(),
  needs_session_resupply: z.boolean().optional(),
  stop_reason: nullableString.optional(),
});

/** One node of a crawl graph (shared by tree, nodes and node detail). URLs come from crawled pages. */
export const CrawlNodeSchema = looseObject({
  id: z.number(),
  url: z.string(),
  label: z.string().optional(),
  host: z.string().optional(),
  scope_bucket: z.string().optional(),
  entity_hint: z.string().optional(),
  depth: optionalCount,
  hops_left: optionalCount,
  acquisition_state: z.string().optional(),
  review_state: z.string().optional(),
  skip_reason: nullableString.optional(),
  child_count: optionalCount,
  verdict: nullableString.optional(),
  verdict_source: nullableString.optional(),
  entry_uid: nullableString.optional(),
});

const CrawlNodeBucketSchema = looseObject({
  total: z.number(),
  nodes: z.array(CrawlNodeSchema),
  next_cursor: nullableString.optional(),
});

export const CrawlHostClusterSchema = looseObject({
  host: z.string(),
  count: z.number(),
  recommended: optionalCount,
  pending: optionalCount,
  queued: optionalCount,
  saved: optionalCount,
  denied: optionalCount,
});

/** GET .../capture_jobs/:uid/crawl/tree */
export const CrawlTreeSchema = looseObject({
  parent: CrawlNodeSchema,
  lineage: z.array(CrawlNodeSchema).optional(),
  in_scope: CrawlNodeBucketSchema.optional(),
  outside_prefix: CrawlNodeBucketSchema.optional(),
  external: looseObject({
    total_hosts: z.number(),
    total_urls: optionalCount,
    hosts: z.array(CrawlHostClusterSchema),
    next_cursor: nullableString.optional(),
  }).optional(),
  depth_capped: looseObject({ count: z.number() }).optional(),
  revisions: CrawlRevisionsSchema.optional(),
});

/** GET .../capture_jobs/:uid/crawl/nodes */
export const CrawlNodesPageSchema = looseObject({
  total: z.number(),
  nodes: z.array(CrawlNodeSchema),
  next_cursor: nullableString.optional(),
  revisions: CrawlRevisionsSchema.optional(),
});

/** 200 from POST .../capture_jobs/:uid/crawl/decisions (replays return the same body). */
export const CrawlCommandResponseSchema = looseObject({
  command_id: z.string(),
  policy_version: z.number(),
  data_revision: z.number().optional(),
  queued_count: optionalCount,
  deferred_by_host_cap_count: optionalCount,
  deferred_node_ids: z.array(z.number()).optional(),
  denied_count: optionalCount,
  reverted_count: optionalCount,
  already_started_count: optionalCount,
  undo_available: z.boolean().optional(),
});

/** GET .../capture_jobs/:uid (J2 adds `created_by`, `entry_uids`, `items`, `items_truncated`; crawls add `crawl`). */
export const CaptureJobSchema = looseObject({
  job_uid: z.string(),
  archive_id: z.string(),
  run_uid: nullableString,
  status: z.string(),
  error_text: nullableString,
  /** JSON string with progress/partial-playlist notes. */
  notes_json: nullableString,
  created_at: z.string(),
  updated_at: z.string(),
  created_by: nullableString.optional(),
  entry_uids: uidList.optional(),
  items: z.array(CaptureJobItemSchema).optional(),
  items_truncated: z.boolean().optional(),
  crawl: CrawlJobViewSchema.nullable().optional(),
});
/** GET .../capture_jobs (J1). Row shape may omit `entry_uids`/`items`. */
export const CaptureJobListSchema = z.array(CaptureJobSchema);

export const RunSummarySchema = looseObject({
  run_uid: z.string(),
  started_at: z.string(),
  finished_at: nullableString,
  status: z.string(),
  requested_count: z.number(),
  discovered_count: z.number(),
  completed_count: z.number(),
  failed_count: z.number(),
  error_summary: nullableString,
});
export const RunSummaryListSchema = z.array(RunSummarySchema);

/** GET .../captures/probe */
export const ProbeResultSchema = looseObject({
  has_video: z.boolean(),
  has_audio: z.boolean().optional(),
  qualities: z.array(z.string()),
});

export const PlaylistItemProbeSchema = looseObject({
  id: z.string(),
  url: z.string(),
  title: nullableString,
  qualities: z.array(z.string()),
  has_audio: z.boolean(),
});
export const PlaylistProbeResultSchema = looseObject({
  playlist_id: z.string(),
  title: nullableString,
  uploader: nullableString,
  items: z.array(PlaylistItemProbeSchema),
});

export const CaptureOptionsSchema = looseObject({
  ublock_enabled: z.boolean(),
  cookie_ext_enabled: z.boolean(),
  modal_closer_enabled: z.boolean(),
  ublock_ext_available: z.boolean(),
  cookie_ext_available: z.boolean(),
  reader_mode: z.boolean(),
  via_freedium: z.boolean(),
  download_subtitles: z.boolean(),
  title_providers: z.array(looseObject({ kind: z.string(), label: z.string() })),
  /** Instance default for `crawl_max_pages_per_external_host` (newer servers). */
  crawl_max_pages_per_external_host: optionalCount,
  /** Whether `crawl_classify_external` can be requested (a classifier is configured). */
  crawl_classifier_available: z.boolean().optional(),
});

// ── Account ─────────────────────────────────────────────────────────────────

/** A role as returned inside `roles[]` of /api/auth/me (M1). Slugs or {slug,name} objects are both accepted. */
export const MeRoleSchema = z.union([
  z.string(),
  looseObject({ slug: z.string(), name: z.string().optional() }),
]);

/** GET /api/auth/me. `user_uid` and `roles` are additive (M1). */
export const MeSchema = looseObject({
  role_bits: z.number(),
  username: z.string(),
  display_name: nullableString,
  humanize_slugs: z.boolean(),
  can_reorder_children: z.boolean(),
  user_uid: z.string().optional(),
  roles: z.array(MeRoleSchema).optional(),
});

export const TokenScopeSchema = z.enum(["full", "read"]);

/** GET /api/auth/tokens (T2 adds expires_at, scope; last_used_at is now actually maintained). */
export const ApiTokenRecordSchema = looseObject({
  token_uid: z.string(),
  name: z.string(),
  created_at: z.string(),
  last_used_at: nullableString,
  expires_at: nullableString.optional(),
  scope: TokenScopeSchema.optional(),
});
export const ApiTokenListSchema = z.array(ApiTokenRecordSchema);

/** POST /api/auth/tokens (201). `raw_token` is shown once. */
export const TokenCreatedSchema = looseObject({
  token_uid: z.string(),
  raw_token: z.string(),
  name: z.string(),
  expires_at: nullableString.optional(),
  scope: TokenScopeSchema.optional(),
});

/**
 * GET /api/auth/sessions (S1). `session_handle` is the first 16 hex of hash_token(session_uid);
 * the session id itself (the cookie value) is never returned.
 */
export const SessionRecordSchema = looseObject({
  session_handle: z.string(),
  created_at: z.string(),
  last_seen_at: z.string(),
  expires_at: z.string(),
  user_agent: nullableString,
  current: z.boolean(),
});
export const SessionListSchema = z.array(SessionRecordSchema);

/** DELETE /api/auth/sessions (S3) and DELETE /api/admin/users/:uid/sessions (U3). */
export const RevokedCountSchema = looseObject({ revoked: z.number() });

// ── Admin: users, roles, tokens ─────────────────────────────────────────────

export const UserSummarySchema = looseObject({
  user_uid: z.string(),
  username: z.string(),
  email: nullableString,
  status: z.string(),
  created_at: z.string(),
  role_slugs: z.array(z.string()),
  role_bits: z.number(),
});
export const UserSummaryListSchema = z.array(UserSummarySchema);

export const UserCreatedSchema = looseObject({ user_uid: z.string(), username: z.string() });

export const RoleRecordSchema = looseObject({
  role_uid: z.string(),
  slug: z.string(),
  name: z.string(),
  level: z.number(),
  bit_position: z.number(),
  is_builtin: z.boolean(),
});
export const RoleRecordListSchema = z.array(RoleRecordSchema);

/** GET /api/admin/users/:uid/tokens (U4). Same item shape as the caller's own token list (T2). */
export const UserTokenListSchema = ApiTokenListSchema;

/** POST /api/admin/users/:uid/password (U2). */
export const PasswordResetResultSchema = looseObject({
  user_uid: z.string(),
  sessions_revoked: z.number(),
  tokens_revoked: z.number(),
});

/** DELETE /api/admin/roles/:slug (R2): 200 with a summary (not 204). */
export const RoleDeletedSchema = looseObject({
  slug: z.string(),
  users_affected: z.number(),
  reorder_mask_cleared: z.boolean(),
});

// ── Admin: settings, tooling, cookie rules, effective config ────────────────

const TitleModelInfoSchema = looseObject({
  model: z.string().nullable().optional(),
  source: z.string().optional(),
  fallback_model: z.string().nullable().optional(),
  fallback_source: z.string().optional(),
  env_var: z.string().optional(),
});

/** GET /api/admin/instance-settings */
export const InstanceSettingsSchema = looseObject({
  public_index_enabled: z.boolean(),
  public_entry_content_enabled: z.boolean(),
  open_registration_enabled: z.boolean(),
  default_entry_visibility: z.number(),
  ublock_enabled: z.boolean(),
  cookie_ext_enabled: z.boolean(),
  modal_closer_enabled: z.boolean(),
  reorder_children_role_bits: z.number(),
  title_model_anthropic_http: nullableString,
  title_model_openai_compatible: nullableString,
  title_model_claude_cli: nullableString,
  title_model_codex_cli: nullableString,
  ublock_ext_available: z.boolean().optional(),
  cookie_ext_available: z.boolean().optional(),
  title_models: z.record(z.string(), TitleModelInfoSchema).optional(),
});

const ToolCandidateSchema = looseObject({
  role: z.string(),
  label: z.string(),
  path: nullableString,
  version: nullableString,
  chosen: z.boolean(),
  invalid: nullableString,
});
const ChosenToolSchema = looseObject({
  role: nullableString,
  kind: nullableString.optional(),
  path: nullableString,
  version: nullableString,
});

/** GET /api/admin/yt-dlp. Contains filesystem paths: admin-only, passed through as the server sends it. */
export const YtDlpStatusSchema = looseObject({
  yt_dlp: z.array(ToolCandidateSchema),
  yt_dlp_chosen: ChosenToolSchema,
  js_runtime: z.array(ToolCandidateSchema),
  js_runtime_chosen: ChosenToolSchema.nullable(),
  state_dir: nullableString,
  yt_dlp_target: nullableString,
  yt_dlp_installed: z.boolean(),
  deno_target: nullableString,
  deno_installed: z.boolean(),
  update_running: z.boolean().optional(),
  js_runtime_in_use: looseObject({ kind: z.string(), path: nullableString }).nullable().optional(),
});

const ComponentOutcomeSchema = looseObject({ ok: z.boolean(), message: z.string() });
/** POST /api/admin/yt-dlp/update (can take minutes). */
export const YtDlpUpdateResultSchema = looseObject({
  yt_dlp: ComponentOutcomeSchema,
  deno: ComponentOutcomeSchema,
  status: YtDlpStatusSchema,
});

/** GET /api/admin/cookie-rules. `cookies_json` holds secrets: the MCP never returns its values. */
export const CookieRuleSchema = looseObject({
  rule_uid: z.string(),
  url_pattern: nullableString,
  pattern_kind: z.string(),
  cookies_json: z.string(),
  ordinal: z.number(),
  created_at: z.string(),
});
export const CookieRuleListSchema = z.array(CookieRuleSchema);

/** One env var row of GET /api/admin/effective-config (I2). Secrets expose only `set`; `value` is null for them. */
export const EffectiveConfigVarSchema = looseObject({
  name: z.string(),
  group: z.string(),
  description: z.string(),
  secret: z.boolean(),
  default: nullableString,
  set: z.boolean(),
  source: z.enum(["env", "default", "unset"]).optional(),
  value: nullableString,
});

/** GET /api/admin/effective-config (I2): flat read-only view of env-derived configuration. */
export const EffectiveConfigSchema = looseObject({
  server: looseObject({
    version: z.string().optional(),
    bind: looseObject({ value: nullableString, source: z.string() }).optional(),
    archives: z.array(looseObject({ id: z.string(), label: z.string() })).optional(),
  }),
  env_vars: z.array(EffectiveConfigVarSchema),
  summary_providers: z.array(
    looseObject({
      kind: z.string(),
      configured: z.boolean(),
      model: nullableString.optional(),
      error: nullableString.optional(),
      missing_env: z.array(z.string()).optional(),
    }),
  ),
  title_models: z.record(
    z.string(),
    looseObject({ model: nullableString, source: z.string(), env_var: z.string().optional() }),
  ),
  transcription_engines: z.array(
    looseObject({
      kind: z.string(),
      enabled: z.boolean().optional(),
      configured: z.boolean().optional(),
      // The server sends explicit nulls for engines that are disabled / not configured.
      label: nullableString.optional(),
      english_only: z.boolean().nullable().optional(),
      languages: z.array(z.string()).nullable().optional(),
      error: nullableString.optional(),
    }),
  ),
  extensions: z.record(z.string(), looseObject({ available: z.boolean() })),
});

// ── Store transfer ──────────────────────────────────────────────────────────

export const StoreImportReportSchema = looseObject({
  source_archive_uid: z.string(),
  source_archive_name: z.string(),
  exported_at: z.string(),
  entries_imported: z.number(),
  entries_skipped: z.number(),
  artifacts_imported: z.number(),
  blobs_imported: z.number(),
  blobs_reused: z.number(),
  files_imported: z.number(),
  bytes_imported: z.number(),
  tags_assigned: z.number(),
  collections_created: z.number(),
  collections_merged: z.number(),
  summaries_imported: z.number(),
  transcriptions_imported: z.number(),
  runs_imported: z.number(),
  warnings: z.array(z.string()),
});

export const StoreImportJobSchema = looseObject({
  job_uid: z.string(),
  kind: z.string(),
  status: z.enum(["pending", "running", "completed", "failed"]),
  stage: nullableString,
  error: nullableString,
  report: StoreImportReportSchema.nullable().optional(),
  created_at: z.string(),
  updated_at: z.string(),
  finished_at: nullableString,
});

export const StoreImportAcceptedSchema = looseObject({ job_uid: z.string() });

// ── Maintenance ─────────────────────────────────────────────────────────────

export const BlobCleanupScanSchema = looseObject({
  orphaned_blob_rows: z.number(),
  deletable_files: z.number(),
  total_bytes: z.number(),
  grace_seconds: z.number().optional(),
  pending_remote_deletions: z.number().optional(),
});
export const BlobCleanupResultSchema = looseObject({
  deleted_blob_rows: z.number(),
  deleted_files: z.number(),
  freed_bytes: z.number(),
  errors: z.array(z.string()),
  queued_remote_deletions: z.number().optional(),
});

// ── Storage (remote storage contract §13) ───────────────────────────────────

export const StorageBackendStatusSchema = looseObject({
  id: z.string(),
  label: z.string(),
  kind: z.enum(["directory", "sftp", "s3"]),
  enabled: z.boolean(),
  priority: z.number(),
  required_for_eviction: z.boolean(),
  encrypt: z.boolean(),
  status: z.enum(["online", "degraded", "offline", "misconfigured", "unknown"]),
  error_code: nullableString,
  last_error: nullableString,
  last_ok_at: nullableString,
  last_sync_at: nullableString,
  last_backup_at: nullableString,
  last_scrub_at: nullableString,
  present_count: z.number(),
  present_bytes: z.number(),
  pending_upload_count: z.number(),
  pending_upload_bytes: z.number(),
  pending_delete_count: z.number(),
});

export const StorageStatusSchema = looseObject({
  archive_uid: z.string(),
  configured: z.boolean(),
  policy: looseObject({
    mode: z.enum(["local_only", "remote_primary", "tiered", "replicated"]),
    keep_local_below_bytes: z.number(),
    max_local_bytes: z.number().nullable(),
    min_local_age_hours: z.number(),
    min_free_disk_bytes: z.number(),
    read_cache_max_bytes: z.number(),
    read_cache_small_threshold_bytes: z.number(),
  }),
  backup: looseObject({
    enabled: z.boolean(),
    target_backends: z.array(z.string()),
    interval_minutes: z.number(),
    retain_count: z.number(),
    encrypt: z.boolean(),
    last_backup_at: nullableString,
  }),
  encryption: looseObject({
    enabled: z.boolean(),
    key_id: nullableString,
    key_loaded: z.boolean(),
    key_ref_kind: z.enum(["env", "file", "auth_db"]).nullable(),
  }),
  local: looseObject({
    blob_count: z.number(),
    blob_bytes: z.number(),
    cache_bytes: z.number(),
    spool_bytes: z.number(),
    disk_free_bytes: z.number(),
    disk_total_bytes: z.number(),
  }),
  only_local_count: z.number(),
  only_local_bytes: z.number(),
  backends: z.array(StorageBackendStatusSchema),
});

export const StorageActionAcceptedSchema = looseObject({ job_id: z.number().int().positive() });

export const EntryStorageSchema = looseObject({
  pinned_local: z.boolean(),
  summary: looseObject({
    all_local: z.boolean(),
    remote_backends: z.array(z.string()),
    offline_only: z.boolean(),
  }),
  artifacts: z.array(looseObject({
    artifact_index: z.number(),
    artifact_role: z.string(),
    sha256: z.string(),
    byte_size: z.number(),
    pinned_local: z.boolean(),
    local: z.boolean(),
    available: z.boolean(),
    locations: z.array(looseObject({
      backend_id: z.string(),
      backend_label: z.string(),
      state: z.enum(["present", "uploading", "missing", "corrupt"]),
      encrypted: z.boolean(),
      backend_status: z.enum(["online", "degraded", "offline", "misconfigured", "unknown"]),
    })),
  })),
});

// ── Error body ──────────────────────────────────────────────────────────────

export const ApiErrorBodySchema = looseObject({ error: z.string() });

// ── Inferred types ──────────────────────────────────────────────────────────

export type MountedArchive = z.infer<typeof MountedArchiveSchema>;
export type EntrySummary = z.infer<typeof EntrySummarySchema>;
export type SearchHit = z.infer<typeof SearchHitListSchema>[number];
export type EntryDetail = z.infer<typeof EntryDetailSchema>;
export type EntrySummaryRecord = z.infer<typeof EntrySummaryRecordSchema>;
export type SubtitleTrackInfo = z.infer<typeof SubtitleTrackInfoSchema>;
export type EntryTranscriptionRecord = z.infer<typeof EntryTranscriptionRecordSchema>;
export type Tag = z.infer<typeof TagSchema>;
export type CollectionSummary = z.infer<typeof CollectionSummarySchema>;
export type CollectionDetail = z.infer<typeof CollectionDetailSchema>;
export type CaptureJob = z.infer<typeof CaptureJobSchema>;
export type CrawlJobView = z.infer<typeof CrawlJobViewSchema>;
export type CrawlNotes = z.infer<typeof CrawlNotesSchema>;
export type CrawlTree = z.infer<typeof CrawlTreeSchema>;
export type RunSummary = z.infer<typeof RunSummarySchema>;
export type MeResponse = z.infer<typeof MeSchema>;
export type ApiTokenRecord = z.infer<typeof ApiTokenRecordSchema>;
export type SessionRecord = z.infer<typeof SessionRecordSchema>;
export type UserSummary = z.infer<typeof UserSummarySchema>;
export type RoleRecord = z.infer<typeof RoleRecordSchema>;
export type InstanceSettings = z.infer<typeof InstanceSettingsSchema>;
export type CookieRule = z.infer<typeof CookieRuleSchema>;
export type EffectiveConfig = z.infer<typeof EffectiveConfigSchema>;
export type ArchiveInfo = z.infer<typeof ArchiveInfoSchema>;
