import type { ByteReader, VerifiedDownload } from "../transfers.ts";
import type { SessionChannel } from "../session-protocol.ts";
import type { BoundedList } from "./bounded-list.ts";
import type { ChunkedUpload, TransferIntent } from "./chunked-transfer.ts";
import type { CapabilityDescriptor } from "./descriptor.ts";
import type { CapabilityName } from "./names.ts";
import type { StreamSessionView } from "./stream-session.ts";

export interface AdapterContext {
  machine: Readonly<Record<string, unknown>>;
  image: Readonly<Record<string, unknown>>;
  folder: string;
  /** Identity of an already admitted queued operation, when dispatching one. */
  operationId?: string;
  /** Must be rechecked immediately before each effect and after asynchronous preparation. */
  authorized(): boolean;
  signal: AbortSignal;
}

interface Adapter<Name extends CapabilityName> {
  descriptor(ctx: AdapterContext): CapabilityDescriptor<Name>;
}

export interface FileEntry {
  name: string;
  kind: "file" | "directory" | "symlink" | "other";
  size?: number;
  modifiedAt?: string;
}

export interface FilePathRequest { path: string; app?: string }
export interface FileWriteRequest extends FilePathRequest { data: string }
export interface FileListResult extends BoundedList<FileEntry> { path: string }
export interface FileReadResult { data: string; mediaType: string; bytes: number; sha256: string }
export interface FileWriteResult { bytes: number; sha256: string; durable: true }
export type TransferMode = "steps" | "stream";
export type TransferState = "created" | "writing" | "reading" | "committed" | "verified" | "aborted" | "failed" | "unknown";
export type TransferResource = Pick<TransferIntent, "id" | "direction"> & {
  target: string;
  mode: TransferMode;
  state: TransferState;
  offset: number;
  bytes: number | null;
  sha256: string | null;
  durable: boolean;
  updatedAt: string;
  error: string | null;
  generation?: string;
  attachBefore?: string;
};
export interface FilesAdapter extends Adapter<"files"> {
  list?(ctx: AdapterContext, path: string, app?: string): Promise<BoundedList<FileEntry>>;
  read?(ctx: AdapterContext, path: string, app?: string): Promise<{ data: Uint8Array; mediaType: string }>;
  write?(ctx: AdapterContext, path: string, data: Uint8Array, app?: string): Promise<FileWriteResult>;
  upload?(ctx: AdapterContext, path: string, reader: ByteReader, size: number, replace: boolean, app?: string): Promise<{ uploaded: number; durable: true }>;
  download?(ctx: AdapterContext, path: string, app?: string): Promise<VerifiedDownload>;
  uploadSteps?(ctx: AdapterContext): Promise<ChunkedUpload>;
  stat?(ctx: AdapterContext, path: string, app?: string): Promise<FileEntry>;
  delete?(ctx: AdapterContext, path: string, app?: string): Promise<void>;
}

export interface SessionOpenRequest { id: string }
export interface TerminalOpenRequest extends SessionOpenRequest { cols?: number; rows?: number }
export interface TerminalSessionView extends StreamSessionView<"terminal"> { reconnect: boolean }
export interface TerminalAdapter extends Adapter<"terminal"> {
  open?(ctx: AdapterContext, request: TerminalOpenRequest, channel: SessionChannel): Promise<void>;
}

export interface CommandRunRequest { argv: readonly string[]; timeoutMs?: number }
export interface CommandCancelRequest { operation: string }
export interface CommandResult {
  exitCode: number | null;
  signal: number | null;
  timedOut: boolean | null;
  durationMs: number | null;
  stdoutBase64: string | null;
  stderrBase64: string | null;
  stdoutBytes: number | null;
  stderrBytes: number | null;
  truncated: boolean | null;
  terminationConfirmed: boolean | null;
}
export interface CommandsAdapter extends Adapter<"commands"> {
  run?(ctx: AdapterContext, request: CommandRunRequest): Promise<CommandResult>;
  cancel?(ctx: AdapterContext, request: CommandCancelRequest): Promise<void>;
}

export interface ScreenshotResult { data: string; mediaType: "image/png"; width?: number; height?: number }
export interface DisplayLiveRequest extends SessionOpenRequest { ttlSeconds?: number }
export interface DisplayRecordRequest extends SessionOpenRequest { fps: 30; durationSeconds: number; bitRate: number }
export interface DisplayAdapter extends Adapter<"display"> {
  screenshot?(ctx: AdapterContext): Promise<ScreenshotResult>;
  view?(ctx: AdapterContext, request: SessionOpenRequest, channel: SessionChannel): Promise<void>;
  live?(ctx: AdapterContext, request: DisplayLiveRequest, channel: SessionChannel): Promise<void>;
  record?(ctx: AdapterContext, request: DisplayRecordRequest, channel: SessionChannel): Promise<void>;
}

export interface TapRequest { x: number; y: number }
export interface SwipeRequest extends TapRequest { toX: number; toY: number; durationMs: number }
export interface TextRequest { text: string }
export interface KeyRequest { key: string }
export interface RotateRequest { orientation: "PORTRAIT" | "PORTRAIT_UPSIDE_DOWN" | "LANDSCAPE_LEFT" | "LANDSCAPE_RIGHT" }
export interface LocationRequest { latitude: number; longitude: number }
export interface InputAdapter extends Adapter<"input"> {
  tap?(ctx: AdapterContext, request: TapRequest): Promise<void>;
  swipe?(ctx: AdapterContext, request: SwipeRequest): Promise<void>;
  text?(ctx: AdapterContext, request: TextRequest): Promise<void>;
  key?(ctx: AdapterContext, request: KeyRequest): Promise<void>;
  rotate?(ctx: AdapterContext, request: RotateRequest): Promise<void>;
  location?(ctx: AdapterContext, request: LocationRequest): Promise<void>;
}

export interface AccessibilityNode extends Record<string, unknown> {
  id: string;
  parentId: string | null;
  depth: number;
  role: string;
  name: string;
  identifier: string;
  states: Record<string, unknown> | string[];
  actions: string[];
  bounds: { x: number; y: number; width: number; height: number } | null;
  properties: Record<string, unknown>;
}
export interface AccessibilitySnapshot extends Record<string, unknown> {
  snapshotId: string;
  capturedAt: number;
  source: string;
  coordinateSpace: "screen-pixels" | "screen-points";
  nodes: AccessibilityNode[];
  truncated: boolean;
  coverage: string;
}
export interface AccessibilityActionRequest { snapshotId: string; nodeId: string; nativeAction: string }
export type NativeHierarchy = string | Record<string, unknown> | readonly unknown[];
export interface AccessibilityAdapter extends Adapter<"accessibility"> {
  tree?(ctx: AdapterContext): Promise<AccessibilitySnapshot>;
  raw?(ctx: AdapterContext): Promise<NativeHierarchy>;
  act?(ctx: AdapterContext, request: AccessibilityActionRequest): Promise<void>;
}

export interface AppEntry { app: string; name?: string }
export type ArtifactFormat = "apk" | "ios-app-tar";
export interface ArtifactUploadRequest { format: ArtifactFormat; bytes: number; sha256: string }
export interface ArtifactReceipt extends ArtifactUploadRequest {
  id: string;
  target: string;
  received: number;
  state: "uploading" | "ready" | "deleted";
  chunkBytes: number;
}
export interface ArtifactUpload {
  read(): Promise<ArtifactReceipt>;
  write(offset: number, data: Uint8Array): Promise<ArtifactReceipt>;
  complete(): Promise<ArtifactReceipt>;
  delete(): Promise<ArtifactReceipt>;
}
export interface AppInstallRequest { artifact: string }
export interface InspectInstallRequest extends AppInstallRequest { operation: string }
export interface AppRequest { app: string }
export interface AppUrlRequest { url: string }
export interface PermissionRequest extends AppRequest { permission: string; state: "grant" | "revoke" | "reset" }
export interface AppsAdapter extends Adapter<"apps"> {
  list?(ctx: AdapterContext): Promise<{ apps: AppEntry[] }>;
  upload?(ctx: AdapterContext, request: ArtifactUploadRequest & SessionOpenRequest): Promise<ArtifactUpload>;
  install?(ctx: AdapterContext, request: AppInstallRequest): Promise<void>;
  "inspect-install"?(ctx: AdapterContext, request: InspectInstallRequest): Promise<Record<string, unknown>>;
  launch?(ctx: AdapterContext, request: AppRequest): Promise<void>;
  terminate?(ctx: AdapterContext, request: AppRequest): Promise<void>;
  uninstall?(ctx: AdapterContext, request: AppRequest): Promise<void>;
  "open-url"?(ctx: AdapterContext, request: AppUrlRequest): Promise<void>;
  permission?(ctx: AdapterContext, request: PermissionRequest): Promise<void>;
  logs?(ctx: AdapterContext): Promise<{ output: string }>;
}

export interface TunnelRequest extends SessionOpenRequest { direction: "reverse" | "forward"; devicePort: number; idleSeconds?: number }
export interface TunnelView extends StreamSessionView<"network"> {
  direction: TunnelRequest["direction"];
  devicePort: number;
  idleSeconds: number;
  mappingRemoved: boolean;
  endReason?: string;
  limits: { connections: number; windowBytes: number };
}
export interface NetworkAdapter extends Adapter<"network"> {
  tunnel?(ctx: AdapterContext, request: TunnelRequest, channel: SessionChannel): Promise<void>;
  list?(ctx: AdapterContext): Promise<readonly TunnelView[]>;
}

export interface LifecycleAbortRequest { operationId: string }
export interface LifecycleAbandonRequest { confirmMachineId: string; loss: "host" | "store" }
export interface LifecycleAdapter extends Adapter<"lifecycle"> {
  /** Desired state updates have no caller operation UUID. */
  start?(ctx: AdapterContext): Promise<void>;
  stop?(ctx: AdapterContext): Promise<void>;
  "power-off"?(ctx: AdapterContext): Promise<void>;
  delete?(ctx: AdapterContext): Promise<void>;
  park?(ctx: AdapterContext): Promise<void>;
  restore?(ctx: AdapterContext): Promise<void>;
  "park-abort"?(ctx: AdapterContext, request: LifecycleAbortRequest): Promise<void>;
  "restore-abort"?(ctx: AdapterContext, request: LifecycleAbortRequest): Promise<void>;
  "delete-parked"?(ctx: AdapterContext): Promise<void>;
  abandon?(ctx: AdapterContext, request: LifecycleAbandonRequest): Promise<void>;
  snapshot?(ctx: AdapterContext): Promise<void>;
}

export interface CapabilityAdapters {
  files: FilesAdapter;
  terminal: TerminalAdapter;
  commands: CommandsAdapter;
  display: DisplayAdapter;
  input: InputAdapter;
  accessibility: AccessibilityAdapter;
  apps: AppsAdapter;
  network: NetworkAdapter;
  lifecycle: LifecycleAdapter;
}
