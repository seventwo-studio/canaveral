import { validateTargetDescriptor } from "../../protocol/capabilities/descriptor.ts";
import type { TargetDescriptor } from "../../protocol/capabilities/descriptor.ts";
import type { TargetRef } from "../../protocol/capabilities/target.ts";
import { accessibility } from "./accessibility.ts";
import { apps } from "./apps.ts";
import { commands } from "./commands.ts";
import { display } from "./display.ts";
import { files } from "./files.ts";
import { input } from "./input.ts";
import { lifecycle } from "./lifecycle.ts";
import { network } from "./network.ts";
import { terminal } from "./terminal.ts";
import { TargetTransport, targetAddress } from "./transport.ts";
import type { TargetClientOptions } from "./transport.ts";

export { formatTarget } from "../../protocol/capabilities/target.ts";
export type { TargetRef } from "../../protocol/capabilities/target.ts";
export type { TargetDescriptor } from "../../protocol/capabilities/descriptor.ts";
export type { TargetClientOptions, TargetReceipt } from "./transport.ts";

export class TargetClient {
  readonly #transport: TargetTransport;
  readonly accessibility;
  readonly apps;
  readonly commands;
  readonly display;
  readonly files;
  readonly input;
  readonly lifecycle;
  readonly network;
  readonly terminal;

  constructor(options: TargetClientOptions) {
    const transport = this.#transport = new TargetTransport(options);
    this.accessibility = accessibility(transport);
    this.apps = apps(transport);
    this.commands = commands(transport);
    this.display = display(transport);
    this.files = files(transport);
    this.input = input(transport);
    this.lifecycle = lifecycle(transport);
    this.network = network(transport);
    this.terminal = terminal(transport);
  }

  async capabilities(target: TargetRef): Promise<TargetDescriptor> {
    const address = targetAddress(target);
    return (await this.#transport.call(target, "capabilities", "GET", undefined, value => {
      const descriptor = validateTargetDescriptor(value);
      if (descriptor.target !== address) throw new TypeError("Invalid target descriptor binding.");
      return descriptor;
    })).value;
  }

  operation(target: TargetRef, operationId: string) {
    return this.#transport.operation(target, operationId);
  }
}
