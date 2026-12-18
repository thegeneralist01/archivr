import { z } from "zod";

/** Count Unicode characters, matching the server rather than UTF-16 code units. */
export const entryNoteInput = z.string().trim().refine((value) => {
  let length = 0;
  for (const _character of value) {
    if (++length > 4000) return false;
  }
  return true;
}, "note must not exceed 4000 characters").describe(
  "Purpose of archiving this (why it is saved / which part matters); stored with the entry (API field `note`) and used as context for summaries and classification. Maximum 4000 characters after trimming.",
);
