import { ServiceError } from '../errors.ts';

/** The attachment lock belongs to the runner, including when a local dashboard is embedded. */
export class TerminalAttachments {
  private readonly attached = new Set<string>();
  claim(machine: string, terminal: string): () => void {
    const key = machine + ':' + terminal;
    if (this.attached.has(key)) throw new ServiceError('This terminal already has a viewer.', 409);
    this.attached.add(key);
    return () => { this.attached.delete(key); };
  }
}

const byRunner = new WeakMap<object, TerminalAttachments>();
export function terminalAttachments(runner: object): TerminalAttachments {
  let authority = byRunner.get(runner);
  if (!authority) { authority = new TerminalAttachments(); byRunner.set(runner, authority); }
  return authority;
}
