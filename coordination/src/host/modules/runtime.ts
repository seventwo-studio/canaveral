import type { GuestHelperBinding } from "../../protocol/session-protocol.ts";
import type { OwnedGuestAuthority } from "../../providers/apple-binding.ts";
import type { SimulatorDisplayProvider } from "../../providers/simulator-display.ts";
import type { OrphanEvidence, OrphanRemoval, RuntimeContext, RuntimeReport } from "../../providers/mobile-runtimes.ts";
import type { ByteReader, VerifiedDownload } from "../../protocol/transfers.ts";
import type { DisplayConnection } from "../../guest/display.ts";
import type { NativeProvider } from "../../providers/index.ts";
import type { TunnelEndpoint, TunnelSpec } from "../../providers/android-tunnels.ts";
import type { LeaseAuthorization, ProcessSupervisor, RecordValue } from "../../runtime-process.ts";
import type { WarmAuthorization } from "../../providers/mobile.ts";
export interface GuestAccess {
  closeMachine?(id: string): Promise<void>;
  prepare?(machine: RecordValue, image: RecordValue, folder: string): Promise<RecordValue>;
  control(machine: RecordValue, image: RecordValue, folder: string, operation: RecordValue): Promise<RecordValue>;
  sweep?(active: Set<string>): Promise<unknown>;
  close?(): Promise<void>;
  streamUpload?(machine: RecordValue, image: RecordValue, folder: string, path: string, app: string | undefined, reader: ByteReader, size: number, authorized: () => boolean): Promise<RecordValue>;
  streamDownload?(machine: RecordValue, image: RecordValue, folder: string, path: string, app?: string, authorized?: () => boolean): Promise<VerifiedDownload>;
  desktop?(machine: RecordValue, image: RecordValue, folder: string): Promise<DisplayConnection>;
  /** Readiness of a guest connection that needs no preparation recipe (macOS desktops). */
  ready?(machine: RecordValue, image: RecordValue, folder: string): Promise<boolean>;
}

export interface Runtime extends NativeProvider, SimulatorDisplayProvider {
  guestHelperBinding?(machine: RecordValue, image: RecordValue, folder: string, authority: OwnedGuestAuthority): Promise<GuestHelperBinding>;
  closeMachine?(id: string): Promise<void>;
  observeLocal?(machine: RecordValue, image: RecordValue, folder: string, authorized: () => boolean): Promise<"running" | "stopped" | undefined>;
  assignmentGone?(id: string, machine?: RecordValue, folder?: string): Promise<boolean>;
  updateStopped?(machine: RecordValue, image: RecordValue, folder: string, readOnly?: boolean): Promise<boolean>;
  confirmExecutionStopped?(machine: RecordValue, folder: string, readOnly?: boolean): RecordValue | null;
  deletionFingerprint?(machine: RecordValue, image: RecordValue): string;
  maintenanceStorage?(machine: RecordValue, image: RecordValue, folder: string): Promise<StoragePresence>;
  readonly state?: string;
  readonly config?: RecordValue;
  operate?(machine: RecordValue, image: RecordValue, folder: string, operation: RecordValue, authorized?: () => boolean, handler?: (request: import('../../providers/mobile.ts').DeviceRequest) => Promise<RecordValue>): Promise<RecordValue>;
  installArtifact?(machine: RecordValue, image: RecordValue, folder: string, source: import('../../providers/mobile.ts').Download, sha256: string, authorized: () => boolean): Promise<RecordValue>;
  inspectInstall?(machine: RecordValue, image: RecordValue, args: RecordValue): Promise<RecordValue>;
  openVideo?(machine: RecordValue, image: RecordValue, folder: string, options: { fps: number; durationSeconds: number; bitRate: number }, authorized: () => boolean, cleanupAuthorized?: () => boolean, beforeDispatch?: () => Promise<void>): Promise<import('../../providers/mobile.ts').NativePipe>;
  pipe?(argv: readonly string[]): Promise<import('../../providers/mobile.ts').NativePipe>;
  /** Installs one lease tunnel mapping. Throws TunnelMappingError once a mapping may exist; any other error means none was installed. */
  openTunnel?(machine: RecordValue, image: RecordValue, folder: string, spec: TunnelSpec, authorized: () => boolean, onConnection: (socket: import('node:net').Socket) => void): Promise<TunnelEndpoint>;
  tunnelMappingAbsent?(machine: RecordValue, image: RecordValue, spec: TunnelSpec, authorized: () => boolean): Promise<boolean>;
  closeTunnels?(machine: RecordValue): Promise<void>;
  refreshExecution?(machine: RecordValue, image: RecordValue, folder: string, authorization: () => LeaseAuthorization): Promise<RecordValue | undefined>;
  removeOwnedStorage?(machine: RecordValue, image: RecordValue, folder: string, requestId: string, preboot?: boolean): Promise<RecordValue>;
  canDeleteLocal?(image: RecordValue): boolean;
  stopForCleanup?(machine: RecordValue, image: RecordValue, folder: string): Promise<RecordValue>;
  ownsStorage?(machine: RecordValue, image: RecordValue, storage: string): boolean;
  settleClaim?(machine: RecordValue, image: RecordValue, folder: string): Promise<void>;
  saveBaseline?(machine: RecordValue, image: RecordValue, folder: string, request: { id: string; name: string; revision: string }, authorized: () => boolean): Promise<RecordValue>;
  removeBaseline?(request: { id: string; name: string; revision: string }): RecordValue;
  baselineInventory?(): RecordValue[];
  sweep?(active: Set<string>): Promise<unknown>;
  close?(): Promise<unknown>;
  resourceProcesses?(machine: RecordValue, image: RecordValue, folder: string): Promise<unknown[]>;
  streamUpload?: GuestAccess["streamUpload"];
  streamDownload?: GuestAccess["streamDownload"];
  desktop?: GuestAccess["desktop"];
  closeShells?(machine: RecordValue): Promise<void>;
  /** Mobile runtimes only: operator-requested runtime changes and orphan storage evidence. */
  runtimeOperation?(kind: string, args: RecordValue, context: RuntimeContext): Promise<RuntimeReport>;
  orphanEvidence?(name: string): Promise<OrphanEvidence>;
  purgeOrphan?(name: string, requestId: string, hostId: string | undefined): Promise<{ assignmentFingerprint: string | undefined; removed: OrphanRemoval[] }>;
  strayDevices?(): Promise<{ name: string; machineId: string; kind: string }[]>;
}

export type StoragePresence = "present" | "absent" | "unknown" | "unsupported" | "notMaterialized";

export interface HostWorkContext {
  signal: AbortSignal; authorized(): boolean; processes: ProcessSupervisor;
}
export interface HostTaskAdapter {
  execute(task: RecordValue, context: HostWorkContext): Promise<RecordValue>;
  close?(): Promise<void>;
  closeMachine?(id: string): Promise<void>;
}
