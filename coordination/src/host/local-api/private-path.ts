import { lstatSync, mkdirSync } from "node:fs";
import { parse, resolve, sep } from "node:path";
import { ServiceError } from "../../errors.ts";

/** Walk and create one component at a time. Never follow a link, including after a sticky ancestor. */
export function trustedPrivateDirectory(path: string): void {
  const absolute = resolve(path), uid = process.getuid?.();
  let directory = parse(absolute).root, requireOwner = false;
  const components = ["", ...absolute.slice(directory.length).split(sep).filter(Boolean)];
  const untrusted = () => new ServiceError("The host-local path has an untrusted directory ancestor.", 409);

  for (const [index, component] of components.entries()) {
    if (component) directory = resolve(directory, component);
    let info, made = false;
    try { info = lstatSync(directory); }
    catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "ENOENT" || !component) throw error;
      mkdirSync(directory, { mode: 0o700 });
      made = true;
      info = lstatSync(directory);
    }
    const writable = (info.mode & 0o022) !== 0;
    const mode = info.mode & 0o7777;
    const privateComponent = made || requireOwner || index === components.length - 1;
    if (!info.isDirectory() || (uid !== undefined && (privateComponent ?
        info.uid !== uid || (mode !== 0o700 && mode !== 0o2700) :
        (info.uid !== 0 && info.uid !== uid) || (writable && !(info.mode & 0o1000))))) throw untrusted();
    requireOwner = uid !== undefined && writable;
  }
}
