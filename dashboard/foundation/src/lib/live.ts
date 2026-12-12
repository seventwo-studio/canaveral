import { ApiError } from "@canaveral/sdk";
import type { CanaveralClient, WatchScope, WatchState } from "@canaveral/sdk";
import { useContext, useEffect, useRef, useState } from "react";
import { OperatorAccess, resolveOperatorError } from "./operator-access";
import { watchView } from "./watch";

interface Snapshot<T> { data: T; cursor: string | null }
type Read<T> = (signal: AbortSignal) => Promise<Snapshot<T>>;
type View<T> = { data?: T; error?: unknown; connection: WatchState };

export function useLiveView<T>(client: CanaveralClient, scope: WatchScope, read: Read<T>, checkAccount: () => void, signedOut: () => void) {
  const access = useContext(OperatorAccess);
  const [view, setView] = useState<View<T>>({ connection: "connecting" });
  const refresh = useRef<() => void>(() => {});
  // The keyed screen owns a fixed scope. Keep the latest callbacks without
  // reconnecting when account data refreshes or a dialog changes state.
  const inputs = useRef({ scope, read, checkAccount, signedOut });
  useEffect(() => { inputs.current = { scope, read, checkAccount, signedOut }; }, [scope, read, checkAccount, signedOut]);
  useEffect(() => {
    const controller = new AbortController();
    const signal = access ? AbortSignal.any([controller.signal, access.signal]) : controller.signal;
    let stop: (() => void) | undefined;
    let timer: ReturnType<typeof setTimeout>;
    let pending = false;
    let dirty = false;
    let request = 0;
    async function readSnapshot(readSignal = signal) {
      const current = ++request;
      try {
        const { data, cursor } = await inputs.current.read(readSignal);
        if (!signal.aborted && !readSignal.aborted && current === request) {
          setView(previous => ({ ...previous, data, error: undefined }));
        }
        return cursor;
      } catch (error) {
        if (!signal.aborted && !readSignal.aborted && current === request) await resolveOperatorError(access, error);
        if (!signal.aborted && !readSignal.aborted && current === request) {
          const denied = error instanceof ApiError && [401, 403, 404].includes(error.status);
          if (denied && (!access || error.status === 401)) inputs.current.checkAccount();
          setView(previous => ({ ...previous, data: denied ? undefined : previous.data, error }));
        }
        throw error;
      }
    }
    function schedule() {
      if (signal.aborted) return;
      dirty = true;
      if (!pending) {
        clearTimeout(timer);
        timer = setTimeout(() => void update(), 100);
      }
    }
    async function update() {
      if (signal.aborted || pending) return;
      pending = true;
      dirty = false;
      try {
        const cursor = await readSnapshot();
        if (!signal.aborted && !stop) {
          let bridgeSnapshot = cursor === null;
          stop = watchView(client, {
            ...inputs.current.scope,
            cursor,
            relist: readSnapshot,
            onCheckpoint() { if (bridgeSnapshot) { bridgeSnapshot = false; schedule(); } },
            onChange: schedule,
            onState(connection) {
              setView(previous => ({ ...previous, connection }));
              if (connection === "signed-out") inputs.current.signedOut();
              if (connection === "access-lost") {
                request++;
                clearTimeout(timer);
                dirty = false;
                setView({ connection });
                access?.deny();
              }
            },
          });
        }
      } catch {
        // readSnapshot publishes the error. A user reload or watch event can retry.
      } finally {
        pending = false;
        if (dirty) schedule();
      }
    }
    refresh.current = schedule;
    void update();
    return () => {
      controller.abort();
      stop?.();
      clearTimeout(timer);
    };
  }, [client, access]);
  return { ...view, reload: () => refresh.current() };
}
