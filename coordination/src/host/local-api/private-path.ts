import { lstatSync } from "node:fs";
import { parse, resolve, sep } from "node:path";
import { ServiceError } from "../../errors.ts";
import { present, privateDirectory } from "../../runtime-process.ts";

/** Check existing ancestors before mkdir, then check the complete chain in place. */
export function trustedPrivateDirectory(path: string): void {
  const absolute = resolve(path);
  const check = () => {
    const uid = process.getuid?.();
    if (uid === undefined) return;
    let directory = parse(absolute).root, requireOwner = false;
    for (const component of ["", ...absolute.slice(directory.length).split(sep).filter(Boolean)]) {
      if (component) directory = resolve(directory, component);
      if (!present(directory)) break;
      const info = lstatSync(directory);
      const writable = (info.mode & 0o022) !== 0;
      if (!info.isDirectory() || (info.uid !== 0 && info.uid !== uid) ||
          (requireOwner && (info.uid !== uid || writable)) ||
          (writable && !(info.mode & 0o1000))) {
        throw new ServiceError("The host-local path has an untrusted directory ancestor.", 409);
      }
      requireOwner = writable;
    }
  };
  check();
  privateDirectory(absolute);
  check();
}
