import { ServiceError } from "../errors.ts";
import { AppleProvider } from "./apple.ts";
import { HypervProvider } from "./hyperv.ts";
import { LibvirtProvider } from "./libvirt.ts";
import { productionLibvirtAdapters } from "./libvirt-native.ts";
import { AndroidProvider } from "./android.ts";
import { IosProvider } from "./ios.ts";

export type ProviderRecord = Record<string, unknown>;
/** Native effects require an assignment-bound ownership receipt in each adapter. */
export interface NativeProvider {
  readonly kind: string;
  check(): Promise<unknown>;
  reconcile(machine: ProviderRecord, image: ProviderRecord, folder: string): Promise<ProviderRecord>;
}

const providers: Record<string, (config: ProviderRecord, state: string) => NativeProvider> = {
  apple: (config, state) => new AppleProvider(config, state),
  hyperv: (config, state) => new HypervProvider(config, state),
  // Lease execution binds the pinned native helper; fixtures inject their own adapters.
  libvirt: (config, state) => new LibvirtProvider(config.adapters === undefined ? { ...config, adapters: productionLibvirtAdapters(config) } : config, state),
  android: (config, state) => new AndroidProvider(config, state),
  ios: (config, state) => new IosProvider(config, state),
};

export function createProvider(config: ProviderRecord, state: string): NativeProvider {
  const kind = config.provider;
  if (typeof kind !== "string" || !Object.hasOwn(providers, kind)) throw new ServiceError("Configure a supported native provider.", 400);
  return providers[kind]!(config, state);
}
