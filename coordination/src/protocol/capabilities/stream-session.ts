import { ServiceError } from "../../errors.ts";
import { SESSION_PROTOCOL, encodeControl, validateRelayMessage } from "../session-protocol.ts";
import type { RelayCapability, SessionMessage, SessionSide } from "../session-protocol.ts";
import type { CapabilityName } from "./names.ts";

export type StreamSessionState = "pending" | "attaching" | "ready" | "detached" | "closed" | "expired" | "revoked" | "disconnected";
export interface StreamSessionView<Name extends CapabilityName = CapabilityName> {
  id: string;
  target: string;
  capability: Name;
  generation: string;
  protocol: typeof SESSION_PROTOCOL;
  state: StreamSessionState;
  createdAt: string;
  attachBefore: string;
  authorizationDeadline: string;
}

export interface StreamSessionPolicy {
  attachSeconds: number;
  perTarget: number;
  perHost: number;
  perCredential: number;
  reconnectSeconds?: number;
  authorized(view: StreamSessionView): boolean;
}

export const STREAM_ATTACH_SECONDS = 30;

/** Reference for a single already-admitted session. The broker owns credentials,
 * concurrency quotas, idle/lifetime timers, and actual connection cleanup. */
export class StreamSession {
  readonly #peers = new Set<SessionSide>();
  readonly #pending = new Map<SessionSide, SessionMessage>();
  #detachedUntil = 0;
  #view: StreamSessionView;

  constructor(view: Omit<StreamSessionView, "state" | "protocol" | "attachBefore">,
    private readonly relay: RelayCapability, private readonly policy: StreamSessionPolicy) {
    const createdAt = Date.parse(view.createdAt);
    const deadline = Date.parse(view.authorizationDeadline);
    if (!Number.isFinite(createdAt) || !Number.isFinite(deadline) || deadline <= createdAt ||
        !Number.isSafeInteger(policy.attachSeconds) || policy.attachSeconds < 1 || policy.attachSeconds > STREAM_ATTACH_SECONDS) {
      throw new ServiceError("Invalid session deadlines.", 400);
    }
    this.#view = { ...view, state: "pending", protocol: SESSION_PROTOCOL,
      attachBefore: new Date(createdAt + policy.attachSeconds * 1000).toISOString() };
  }

  get view(): StreamSessionView { return { ...this.#view }; }

  #check(now: number): void {
    if (!Number.isFinite(now)) throw new ServiceError("Invalid session clock.", 400);
    const { state, authorizationDeadline, attachBefore } = this.#view;
    if (!["pending", "attaching", "ready", "detached"].includes(state)) throw new ServiceError("Session ended.", 410);
    if (now >= Date.parse(authorizationDeadline) ||
        ((state === "pending" || state === "attaching") && now >= Date.parse(attachBefore)) ||
        (state === "detached" && now >= this.#detachedUntil)) {
      this.#end("expired");
      throw new ServiceError("Session expired.", 410);
    }
    if (!this.policy.authorized(this.view)) {
      this.#end("revoked");
      throw new ServiceError("Session authorization ended.", 401);
    }
  }

  attach(side: SessionSide, generation: string, now: number): StreamSessionView {
    this.#check(now);
    if (generation !== this.#view.generation || this.#peers.has(side) || this.#view.state === "detached") {
      throw new ServiceError("Session attachment conflicts with the current generation or peer.", 409);
    }
    this.#peers.add(side);
    this.#view.state = this.#peers.size === 2 ? "ready" : "attaching";
    return this.view;
  }

  enqueue(side: SessionSide, message: SessionMessage, now: number): void {
    this.#check(now);
    if (this.#view.state !== "ready" || this.#pending.has(side)) throw new ServiceError("Session is not ready to accept a message.", 409);
    const binary = message instanceof Uint8Array;
    const data = binary ? message : Buffer.from(encodeControl(message));
    const validated = validateRelayMessage(this.relay, side, data, binary);
    this.#pending.set(side, validated instanceof Uint8Array ? Uint8Array.from(validated) : validated);
  }

  take(side: SessionSide, now: number): SessionMessage | undefined {
    this.#check(now);
    const sender = side === "host" ? "consumer" : "host";
    const message = this.#pending.get(sender);
    this.#pending.delete(sender);
    return message;
  }

  disconnect(now: number): StreamSessionView {
    this.#check(now);
    if (this.#view.state === "detached") return this.view;
    if (this.#view.state === "ready" && this.#view.capability === "terminal" && this.policy.reconnectSeconds) {
      this.#end("detached");
      this.#detachedUntil = now + this.policy.reconnectSeconds * 1000;
    } else {
      this.#end("disconnected");
    }
    return this.view;
  }

  reconnect(generation: string, now: number): StreamSessionView {
    this.#check(now);
    if (this.#view.state !== "detached" || !generation || generation === this.#view.generation) {
      throw new ServiceError("Session cannot reconnect with that generation.", 409);
    }
    this.#view = { ...this.#view, generation, state: "pending",
      attachBefore: new Date(now + this.policy.attachSeconds * 1000).toISOString() };
    return this.view;
  }

  close(): StreamSessionView {
    if (["pending", "attaching", "ready", "detached"].includes(this.#view.state)) this.#end("closed");
    return this.view;
  }

  #end(state: StreamSessionState): void {
    this.#view.state = state;
    this.#peers.clear();
    this.#pending.clear();
  }
}
