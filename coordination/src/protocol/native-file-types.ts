import type { FileEntry } from "./capabilities/adapters.ts";
import type { BoundedList } from "./capabilities/bounded-list.ts";

export interface RunOptions { env: Record<string, string>; timeoutMs: number; maxBytes: number; input?: Uint8Array; displayInput?: boolean; waitForExit?: boolean }
/** read must return at most count bytes, write may be short; implementations enforce timeoutMs. */
export interface NativePipe {
  read(count: number, timeoutMs: number): Promise<Uint8Array>;
  write(data: Uint8Array, timeoutMs: number): Promise<number>;
  end(): Promise<void>;
  wait(timeoutMs: number): Promise<number>;
  close(): Promise<void>;
  /** Graceful stop of the retained direct child, with a confirmed zero exit. */
  interrupt?(): Promise<void>;
  resize?(rows: number, cols: number): Promise<void>;
}
export interface ByteReader { read(count: number): Promise<Uint8Array> }
export interface Download extends ByteReader { size: number; verify(): Promise<boolean>; close(): Promise<void> }
/** Native adapter must anchor all operations to open descriptors, disallow symlink traversal,
 * reject nonregular files, and verify descriptor/path identities, including nanosecond times. */
export interface ContainerFiles {
  openRoot(root: string): Promise<ContainerDirectory>;
}
export interface ContainerDirectory {
  directory(name: string): Promise<ContainerDirectory>;
  exists(name: string): Promise<boolean>;
  list(): Promise<{ name: string; kind: "file" | "directory" }[]>;
  /** Separate from the legacy scan, which caps before sorting. */
  listPinned?(): Promise<BoundedList<FileEntry>>;
  download(name: string): Promise<Download>;
  createExclusive(name: string): Promise<{ write(data: Uint8Array): Promise<number>; sync(): Promise<void>; close(): Promise<void> }>;
  /** rename must check the staged entry still identifies the exclusively created file. */
  renameOwned(from: string, to: string): Promise<void>;
  publishOwned(from: string, to: string, replace: boolean): Promise<"published" | "exists">;
  removeOwned(name: string): Promise<void>;
  sync(): Promise<void>;
  close(): Promise<void>;
}
