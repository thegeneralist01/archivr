import { jobArchive, type Job } from "./core";
import type { CaptureCollectionsResponse, CaptureCollectionAdded } from "./messages";

type Collection = {
  collection_uid: string;
  name: string;
  slug: string;
  default_visibility_bits: number;
  requires_auth: boolean;
};
type Membership = { collection_uid: string };
type Api = (path: string, method?: string, body?: unknown) => Promise<unknown>;

function isCollection(value: unknown): value is Collection {
  return typeof value === "object" && value !== null &&
    "collection_uid" in value && typeof value.collection_uid === "string" &&
    "name" in value && typeof value.name === "string" &&
    "slug" in value && typeof value.slug === "string" &&
    "default_visibility_bits" in value && typeof value.default_visibility_bits === "number" &&
    Number.isInteger(value.default_visibility_bits) && value.default_visibility_bits >= 0 &&
    "requires_auth" in value && typeof value.requires_auth === "boolean";
}

function isMembership(value: unknown): value is Membership {
  return typeof value === "object" && value !== null &&
    "collection_uid" in value && typeof value.collection_uid === "string";
}

/** Only saved worker jobs and fresh server output determine the entries to file. */
export async function captureCollections(
  message: { type: "GET_CAPTURE_COLLECTIONS" | "ADD_CAPTURE_TO_COLLECTION"; jobUids: string[]; collectionUid?: string },
  context: { origin: string; jobs: Job[]; tabId?: number; api: Api },
): Promise<CaptureCollectionsResponse | CaptureCollectionAdded> {
  const validUid = (value: unknown): value is string =>
    typeof value === "string" && value.trim().length > 0 && value.length <= 100;
  if (!Array.isArray(message.jobUids) || !message.jobUids.length || message.jobUids.length > 100 || !message.jobUids.every(validUid))
    throw new Error("Invalid capture jobs.");
  if (message.type === "ADD_CAPTURE_TO_COLLECTION" && !validUid(message.collectionUid))
    throw new Error("Invalid collection.");

  const jobUids = [...new Set(message.jobUids)];
  const archives = jobUids.map((uid) => jobArchive(context.jobs, uid, context.origin, context.tabId));
  const archiveId = archives[0]!;
  if (archives.some((archive) => archive !== archiveId))
    throw new Error("These captures belong to different archives.");
  const jobs = jobUids.map((uid) => context.jobs.find((job) =>
    job.job_uid === uid && job.origin === context.origin && job.archiveId === archiveId &&
    (context.tabId === undefined || job.tabId === context.tabId))!);
  if (jobs.some((job) => !["completed", "failed"].includes(job.status)))
    throw new Error("Wait for these captures to finish before adding them to a collection.");

  const base = `/api/archives/${encodeURIComponent(archiveId)}`;
  const entries = new Set<string>();
  for (const job of jobs) {
    if (job.status === "failed") continue;
    const result = await context.api(`${base}/capture_jobs/${encodeURIComponent(job.job_uid)}`);
    if (typeof result !== "object" || result === null || !("status" in result))
      throw new Error("Invalid capture job response.");
    if (result.status === "failed") continue;
    if (result.status !== "completed")
      throw new Error("Wait for these captures to finish before adding them to a collection.");
    // An explicit array is authoritative; never fall back to a stale legacy UID.
    const uids = "entry_uids" in result
      ? result.entry_uids
      : ["entry_uid" in result ? result.entry_uid : undefined];
    if (!Array.isArray(uids) || !uids.length || !uids.every(validUid))
      throw new Error("This capture has no completed entries to add.");
    for (const uid of uids) entries.add(uid);
  }
  if (!entries.size) throw new Error("These captures have no completed entries to add.");

  const rows = await context.api(`${base}/collections`);
  if (!Array.isArray(rows) || !rows.every(isCollection))
    throw new Error("Invalid collection response.");
  const collections = rows.filter((collection) => collection.slug !== "_default_");
  const selected = message.type === "ADD_CAPTURE_TO_COLLECTION"
    ? collections.find((collection) => collection.collection_uid === message.collectionUid)
    : undefined;
  if (message.type === "ADD_CAPTURE_TO_COLLECTION" && !selected)
    throw new Error("This collection is not available in the capture archive.");

  const memberships = new Map<string, Set<string>>();
  for (const uid of entries) {
    const rows = await context.api(`${base}/entries/${encodeURIComponent(uid)}/collections`);
    if (!Array.isArray(rows) || !rows.every(isMembership))
      throw new Error("Invalid collection membership response.");
    memberships.set(uid, new Set(rows.map((row) => row.collection_uid)));
  }
  if (!selected) return {
    collections: collections.map((collection) => {
      let alreadyAdded = true;
      for (const existing of memberships.values()) {
        if (!existing.has(collection.collection_uid)) {
          alreadyAdded = false;
          break;
        }
      }
      return {
        collection_uid: collection.collection_uid,
        name: collection.name,
        default_visibility_bits: collection.default_visibility_bits,
        requires_auth: collection.requires_auth,
        already_added: alreadyAdded,
      };
    }),
    entryCount: entries.size,
  };

  for (const [uid, existing] of memberships) {
    if (existing.has(selected.collection_uid)) continue;
    await context.api(`${base}/collections/${encodeURIComponent(selected.collection_uid)}/entries`, "POST", {
      entry_uid: uid,
      visibility_bits: selected.default_visibility_bits,
    });
  }
  return { collection_uid: selected.collection_uid, name: selected.name, entry_count: entries.size };
}
