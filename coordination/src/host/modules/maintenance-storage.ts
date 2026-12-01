import { lstatSync } from "node:fs";
import { isAbsolute, join, resolve } from "node:path";
import { identifier } from "../../consumers.ts";
import { object, ServiceError } from "../../errors.ts";
import { assignmentFingerprint, noLinks, present, readRecord } from "../../runtime-process.ts";
import type { RecordValue } from "../../runtime-process.ts";
import type { Runtime, StoragePresence } from "./runtime.ts";

export function ownedDirectory(path: string): boolean {
  noLinks(path);
  if (!present(path)) return false;
  const stat = lstatSync(path);
  if (!stat.isDirectory() || (process.getuid && stat.uid !== process.getuid()) || stat.mode & 0o022) throw new ServiceError("Expected an owned machine directory.", 409);
  return true;
}
export function readOwnedRecord(path: string): RecordValue {
  noLinks(path);
  const stat = lstatSync(path);
  if (!stat.isFile() || stat.nlink !== 1 || (process.getuid && stat.uid !== process.getuid()) || stat.mode & 0o022) throw new ServiceError("Expected an owned machine record.", 409);
  return readRecord(path, 4096);
}

export function maintenanceStorageRoot(runtime: Runtime): string | undefined {
  const root = runtime.config?.storage;
  if (["apple", "hyperv", "libvirt", "android", "ios"].includes(runtime.kind) && typeof root === "string" && isAbsolute(root)) return resolve(root);
}
export async function maintenanceStorage(machine: RecordValue, image: RecordValue, folder: string, runtime: Runtime): Promise<StoragePresence> {
  const hasAssignment = ownedDirectory(folder), fingerprint = assignmentFingerprint(machine);
  if (hasAssignment) {
    const owner = readOwnedRecord(join(folder, "assignment.json"));
    if (owner.fingerprint !== fingerprint || (owner.leaseId ?? null) !== (machine.lease ? object(machine.lease).id : null)) return "unknown";
  }
  const root = runtime.config?.storage;
  if (runtime.maintenanceStorage) return runtime.maintenanceStorage(machine, image, folder);
  const id = identifier(machine.id);
  const disk = runtime.kind === "apple" ? join(id.toUpperCase(), "disk.img") : runtime.kind === "hyperv" ? "disk.vhdx" : undefined;
  if (!disk) return "unsupported";
  if (typeof root !== "string" || !isAbsolute(root)) return "unknown";
  const storage = join(root, id);
  if (!ownedDirectory(storage)) return "absent";
  if (readOwnedRecord(join(storage, "canaveral-owner.json")).fingerprint !== fingerprint) return "unknown";
  const path = join(storage, disk);
  noLinks(path);
  if (!present(path)) {
    if (runtime.kind === "apple" && !present(join(storage, id.toUpperCase())) &&
        !["apple-prepare.json", "guest-launch.json"].some(file => present(join(storage, file))) &&
        !["apple-boot-request.json", "provisioning.json"].some(file => present(join(folder, file)))) return "notMaterialized";
    if (runtime.kind === "hyperv" &&
        !["hyperv-owner.json", "hyperv-operation.json"].some(file => present(join(folder, file)))) return "notMaterialized";
    return "absent";
  }
  const stat = lstatSync(path);
  return stat.isFile() && stat.nlink === 1 && (!process.getuid || stat.uid === process.getuid()) ? "present" : "unknown";
}
