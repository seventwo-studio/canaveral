import { constants, createReadStream, lstatSync, readFileSync, readdirSync } from "node:fs";
import { createHash } from "node:crypto";
import { basename, isAbsolute, join, resolve } from "node:path";
import { APPLE_LINUX_COLD_FILES, COLD_APPLE_INSTALLER_FILE, classifyColdAppleSourceEntry } from "../cold-storage/contracts.ts";
import type { ColdAppleSourceDirectory, ColdArchiveManifest } from "../cold-storage/contracts.ts";
import type { ColdSourceFile } from "../cold-storage/archive.ts";
import { failure } from "../cold-storage/archive-io.ts";
import { ServiceError, object } from "../errors.ts";
import { userData } from "../control/preparation.ts";
import { loadHelperArtifacts, prepareRecipe } from "../guest/access.ts";
import type { GuestRecipe } from "../guest/access.ts";
import { appleSeedNetwork, assignmentFingerprint, legacyDigest, present, readRecord, safePath } from "./apple.ts";
import type { Data } from "./apple.ts";
import { guestMAC } from "./guest-tls.ts";

export interface AppleColdPaths { storage: string; assignment: string }
export interface AppleColdIdentity { dev: string; ino: string }
export interface AppleColdRoot {
  parent: AppleColdIdentity;
  directory: AppleColdIdentity;
  marker: string;
}

export function coldDirectory(path: string): AppleColdIdentity {
  safePath(path);
  const stat = lstatSync(path, { bigint: true });
  if (!stat.isDirectory() || stat.uid !== BigInt(process.getuid!()) || stat.mode & 0o022n) {
    throw failure("uncertain", "Cold directory custody is unproven.");
  }
  return { dev: String(stat.dev), ino: String(stat.ino) };
}

function file(path: string) {
  safePath(path);
  const stat = lstatSync(path);
  if (!stat.isFile() || stat.nlink !== 1 || stat.uid !== process.getuid?.()) {
    throw failure("sourceLayout", "Cold layout contains an unsafe file.");
  }
  return stat;
}

function readSmall(path: string, maximum = 65_536): Buffer {
  if (file(path).size > maximum) throw failure("uncertain", "Cold ownership evidence exceeds its bound.");
  return readFileSync(path, { flag: constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK });
}

async function sha256(path: string, signal: AbortSignal): Promise<string> {
  file(path);
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(path, { flags: (constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK) as unknown as string, signal })) {
    hash.update(chunk);
  }
  return hash.digest("hex");
}

export function coldOwner(path: string): string {
  return readSmall(path).toString("hex");
}

export function appleColdSources(paths: AppleColdPaths, machineId: string, abort = false): ColdSourceFile[] {
  const folders = { storage: paths.storage, "storage/native": join(paths.storage, machineId.toUpperCase()), assignment: paths.assignment };
  const sources: ColdSourceFile[] = [];
  for (const [prefix, folder] of Object.entries(folders) as [ColdAppleSourceDirectory, string][]) {
    coldDirectory(folder);
    const entries = readdirSync(folder);
    for (const name of entries) {
      const sourcePath = join(folder, name);
      const stat = lstatSync(sourcePath);
      let kind;
      try { kind = classifyColdAppleSourceEntry(prefix, machineId, name, stat); }
      catch (error) {
        // Abort leaves unfamiliar entries untouched. Known files still need positive custody.
        if (abort && !Object.values(APPLE_LINUX_COLD_FILES[prefix]).some(names => (names as readonly string[]).includes(name)) &&
            !name.startsWith("legacy-power-off-") && !COLD_APPLE_INSTALLER_FILE.test(name)) continue;
        throw error;
      }
      if (stat.uid !== process.getuid?.()) throw failure("sourceLayout", "Cold layout is not owned by the service account.");
      if (kind === "excluded" || kind === "native-directory") continue;
      if (stat.mode & 0o7022) throw failure("sourceLayout", "Cold source has unsupported permissions.");
      sources.push({ path: prefix + "/" + name, sourcePath });
    }
    for (const name of APPLE_LINUX_COLD_FILES[prefix].required) {
      if (!sources.some(source => source.path === prefix + "/" + name)) throw failure("sourceLayout", "Cold source lacks a required file.");
    }
  }
  return sources.sort((a, b) => a.path < b.path ? -1 : a.path > b.path ? 1 : 0);
}

export function validateAppleColdManifest(manifest: ColdArchiveManifest): void {
  for (const entry of manifest.files) {
    const slash = entry.path.lastIndexOf("/");
    const directory = entry.path.slice(0, slash) as ColdAppleSourceDirectory;
    if (!Object.hasOwn(APPLE_LINUX_COLD_FILES, directory)) throw failure("integrity", "Unknown Apple archive directory.");
    const kind = classifyColdAppleSourceEntry(directory, manifest.machine.machineId, entry.path.slice(slash + 1), { isFile: () => true, isDirectory: () => false, nlink: 1 });
    if (kind === "excluded") throw failure("integrity", "Runtime-only file in Apple archive.");
  }
  for (const [directory, files] of Object.entries(APPLE_LINUX_COLD_FILES)) {
    if (files.required.some(name => !manifest.files.some(entry => entry.path === directory + "/" + name))) {
      throw failure("integrity", "Apple archive lacks a required file.");
    }
  }
}

export function requireAppleCold(machine: Data, image: Data): void {
  if (image.os !== "linux" || machine.lease || machine.warm) {
    throw new ServiceError("Cold storage requires a persistent Apple Linux machine.", 409, { code: "capability_unsupported" });
  }
}

export async function validateAppleColdPayload(machine: Data, image: Data, paths: AppleColdPaths,
  finalStorage: string, signal: AbortSignal, abort = false): Promise<string> {
  const id = String(machine.id), native = join(paths.storage, id.toUpperCase());
  const assignment = readRecord(join(paths.assignment, "assignment.json"));
  const owner = readRecord(join(paths.storage, "canaveral-owner.json"));
  const fingerprint = assignment.fingerprint;
  if (typeof fingerprint !== "string" || !/^[a-f0-9]{64}$/.test(fingerprint) || assignment.leaseId || assignment.warmId ||
      owner.fingerprint !== fingerprint || !abort && fingerprint !== assignmentFingerprint(machine)) {
    throw failure("assignment", "Apple cold ownership differs from the assignment.");
  }
  const definition = readRecord(join(native, "machine.json"));
  const resources = object(machine.resources);
  if (String(definition.id).toLowerCase() !== id || definition.os !== "linux" || definition.executionLeaseID ||
      definition.directBoot || definition.macAddress !== guestMAC(id) ||
      (!abort && (definition.mode !== (image.mode === "headless" ? "server" : "desktop") || definition.cpuCount !== resources.cpu ||
        Number(definition.memoryGiB) * 1024 !== resources.memoryMiB || definition.diskGiB !== resources.diskGiB)) ||
      !Number.isSafeInteger(definition.diskGiB) || Number(definition.diskGiB) <= 0 ||
      !["ready", "pending"].includes(String(definition.installation)) ||
      readSmall(join(native, "native-prepared")).toString("utf8") !== "prepared\n" ||
      file(join(native, "disk.img")).size !== Number(definition.diskGiB) * 1024 ** 3 ||
      ["efi.bin", "identity.bin"].some(name => !file(join(native, name)).size)) {
    throw failure("integrity", "Apple Linux native definition differs from its owned payload.");
  }
  const finalNative = join(finalStorage, id.toUpperCase());
  const installers = readdirSync(native).filter(name => COLD_APPLE_INSTALLER_FILE.test(name));
  const installer = definition.installerPath;
  if (definition.installation === "pending" && installer == null) throw failure("integrity", "Pending Apple installation lacks its media.");
  if (installer != null) {
    if (typeof installer !== "string" || !isAbsolute(installer) || resolve(installer) !== installer) {
      throw failure("integrity", "Apple installer path is invalid.");
    }
    if (installer === join(finalNative, basename(installer)) && COLD_APPLE_INSTALLER_FILE.test(basename(installer))) {
      if (!installers.includes(basename(installer)) || installers.length !== 1) throw failure("integrity", "Apple installer is missing or ambiguous.");
    } else {
      const digest = image.artifactSha256 ?? object(image.source ?? {}).sha256;
      if (installers.length || installer !== image.image || typeof digest !== "string" || !/^[a-f0-9]{64}$/.test(digest)) {
        throw failure("integrity", "Apple installer is outside the pinned storage.");
      }
      if (await sha256(installer, signal) !== digest) throw failure("integrity", "Pinned external Apple installer differs.");
    }
  } else if (installers.length && !abort) throw failure("integrity", "Unexpected owned Apple installer.");

  const preparePath = join(paths.storage, "apple-prepare.json");
  const sourceSeed = join(paths.storage, "cloud-init.iso"), nativeSeed = join(native, "cloud-init.iso");
  const seedPath = join(paths.storage, "seed.json");
  if (present(preparePath)) {
    const preparation = readRecord(preparePath), request = object(preparation.request);
    if (preparation.fingerprint !== fingerprint || request.id !== id || request.os !== "linux" ||
        request.directory !== finalStorage || request.cpu !== definition.cpuCount ||
        request.memoryMiB !== Number(definition.memoryGiB) * 1024 || request.diskGiB !== definition.diskGiB ||
        (request.seedISO != null && request.seedISO !== join(finalStorage, "cloud-init.iso"))) {
      throw failure("integrity", "Apple preparation evidence differs.");
    }
    if (request.seedISO && !present(sourceSeed)) throw failure("integrity", "Apple preparation seed is missing.");
  }
  if (present(seedPath) || present(sourceSeed) || present(nativeSeed)) {
    if (!present(sourceSeed) || !present(nativeSeed) || !/^[a-f0-9]{64}$/.test(String(readRecord(seedPath).fingerprint)) ||
        file(sourceSeed).size < 32768 || await sha256(sourceSeed, signal) !== await sha256(nativeSeed, signal)) {
      throw failure("integrity", "Apple seed media differs from preparation.");
    }
  }
  const prepare = object(image.prepare ?? {}), preparation = object(machine.preparation ?? {});
  const preparationPath = join(paths.assignment, "preparation.json");
  let preparationToken: string | undefined;
  if (image.prepare || preparation.tokenHash || present(preparationPath)) {
    const token = readRecord(preparationPath).token;
    if (typeof token !== "string" || !/^[A-Za-z0-9_-]{43}$/.test(token) || preparation.tokenHash && legacyDigest(token) !== preparation.tokenHash) {
      throw failure("integrity", "Apple preparation token binding differs.");
    }
    preparationToken = token;
    if (!abort && prepare.driver !== "ssh" && image.prepare && !present(sourceSeed)) throw failure("integrity", "Apple cloud-init media is missing.");
  }
  const sshPrepared = join(paths.assignment, "ssh-prepared.json");
  if (present(sshPrepared) && !abort && readRecord(sshPrepared).recipeDigest !== object(machine.template).recipeDigest) {
    throw failure("integrity", "Apple SSH preparation recipe differs.");
  }
  const key = join(paths.assignment, "ssh_host_ed25519_key");
  const accessToken = join(paths.assignment, "access-token.json");
  let recipeImage = image;
  const settings = object(image._coldPreparation ?? {});
  if (image.guestAccess || present(key) || present(key + ".pub") || present(accessToken)) {
    const token = readRecord(accessToken).token;
    const publicKey = readSmall(key + ".pub").toString("utf8").trim(), privateKey = readSmall(key).toString("utf8");
    if (typeof token !== "string" || !/^[\x21-\x7e]{32,4096}$/.test(token) ||
        !/^ssh-ed25519 [A-Za-z0-9+/=]+(?: [^\r\n]*)?$/.test(publicKey) ||
        !privateKey.startsWith("-----BEGIN OPENSSH PRIVATE KEY-----")) {
      throw failure("integrity", "Apple guest credential material is incomplete.");
    }
    if (!abort && image.guestAccess) {
      if (typeof settings.identityFile !== "string" || typeof settings.helperManifest !== "string" ||
          (image.mode !== "headless" && image.mode !== "desktop")) throw failure("integrity", "Apple guest access configuration is missing.");
      file(settings.identityFile);
      const clientKey = readSmall(settings.identityFile + ".pub").toString("utf8").trim().split(/\s+/).slice(0, 2).join(" ");
      if (!Array.isArray(prepare.sshAuthorizedKeys) || !prepare.sshAuthorizedKeys.some(value =>
        typeof value === "string" && value.trim().split(/\s+/).slice(0, 2).join(" ") === clientKey)) {
        throw failure("integrity", "Host SSH client identity differs from preparation.");
      }
      recipeImage = { ...image, prepare: prepareRecipe(prepare as unknown as GuestRecipe, id, token, privateKey, publicKey,
        loadHelperArtifacts(settings.helperManifest), image.mode) };
    }
  }
  if (!abort && image.prepare && prepare.driver !== "ssh") {
    if (!preparationToken || typeof settings.url !== "string") throw failure("integrity", "Apple seed binding is unavailable.");
    const data = userData(recipeImage, { id }, settings.url, preparationToken, settings.allowHTTP === true, image.guestAccess !== true);
    const network = appleSeedNetwork(image, id);
    if (!data || readRecord(seedPath).fingerprint !== legacyDigest({ userData: data, id, ...(network ? { network } : {}) })) {
      throw failure("integrity", "Apple seed fingerprint differs from the assignment and credentials.");
    }
  }
  signal.throwIfAborted();
  return fingerprint;
}
