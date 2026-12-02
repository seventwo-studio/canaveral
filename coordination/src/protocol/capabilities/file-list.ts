import { ServiceError, object } from "../../errors.ts";
import type { FileEntry } from "./adapters.ts";
import { boundedList, compareNames } from "./bounded-list.ts";
import type { BoundedList } from "./bounded-list.ts";

export const FILE_LIST_ENTRIES = 2000;

/** Validate and normalize a listing produced by a pinned backend. If it
 * truncated, the backend must have selected a bytewise-sorted prefix. */
export function pinnedFileList(value: unknown): BoundedList<FileEntry> {
  const { entries, truncated } = object(value);
  if (!Array.isArray(entries) || entries.length > FILE_LIST_ENTRIES || typeof truncated !== "boolean") {
    throw new ServiceError("Invalid pinned file listing.", 409);
  }
  const names = new Set<string>();
  const normalized = entries.map((value): FileEntry => {
    const { name, kind } = object(value);
    if (typeof name !== "string" || !name || name === "." || name === ".." ||
        name.includes("/") || name.includes("\0") || names.has(name) ||
        (kind !== "file" && kind !== "directory" && kind !== "other" && kind !== "symlink")) {
      throw new ServiceError("Invalid pinned file entry.", 409);
    }
    names.add(name);
    return { name, kind };
  });
  const result = boundedList(normalized, FILE_LIST_ENTRIES, compareNames);
  return { entries: result.entries, truncated: truncated || result.truncated };
}
