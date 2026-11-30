import { useEffect, useRef, useState } from "react";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import "@xterm/xterm/css/xterm.css";
import { api, errorMessage } from "@/lib/api";
import { Button } from "@/components/ui/button";
import { cspNonce } from "@/lib/csp";
import { roleColor } from "@/lib/appearance";
import { shellStatus } from "@/lib/workspace";
export function MachineTerminal({
  machine,
  session,
  active,
  remote = false,
  onError,
}: {
  machine: string;
  session: string;
  active: boolean;
  remote?: boolean;
  onError: (message: string) => void;
}) {
  const element = useRef<HTMLDivElement>(null);
  const [attempt, setAttempt] = useState(0);
  const [disconnected, setDisconnected] = useState(false);
  const [reconnecting, setReconnecting] = useState(false);
  async function reconnect() {
    setReconnecting(true);
    try {
      await api(
        `machines/${machine}/terminal-sessions/${session}/reconnect`,
        {},
      );
      onError("");
      setDisconnected(false);
      setAttempt((current) => current + 1);
    } catch (error) {
      onError(errorMessage(error));
    } finally {
      setReconnecting(false);
    }
  }
  useEffect(() => {
    const terminalElement = element.current;
    if (!terminalElement) return;
    // Scope generated terminal styles to this response's CSP nonce.
    const terminalDocument = new Proxy(document, {
      get(target, key) {
        if (key === "createElement")
          return (name: string, options?: ElementCreationOptions) => {
            const element = target.createElement(name, options);
            if (name === "style") element.nonce = cspNonce() ?? "";
            return element;
          };
        const value: unknown = Reflect.get(target, key, target);
        return typeof value === "function" ? value.bind(target) : value;
      },
    });
    const term = new Terminal({
      documentOverride: terminalDocument,
      cursorBlink: true,
      fontFamily: '"Geist Mono", monospace',
      fontSize: 13,
      scrollback: 2000,
      theme: { background: roleColor("--console", "#090909") },
    });
    const fit = new FitAddon();
    term.loadAddon(fit);
    // xterm 6's viewport uses the global document despite documentOverride.
    // Apply the same nonce during its synchronous initialization, then restore it.
    const createElement = document.createElement;
    try {
      document.createElement = function (
        this: Document,
        name: string,
        options?: ElementCreationOptions,
      ) {
        const node = createElement.call(this, name, options);
        if (name === "style") node.nonce = cspNonce() ?? "";
        return node;
      } as Document["createElement"];
      term.open(terminalElement);
    } finally {
      document.createElement = createElement;
    }
    let disposed = false;
    const url = new URL(
      `/api/v1/machines/${machine}/shells/${session}/stream`,
      location.href,
    );
    url.protocol = location.protocol === "https:" ? "wss:" : "ws:";
    const socket = new WebSocket(
      url,
      remote ? ["canaveral-session-v1"] : undefined,
    );
    socket.binaryType = "arraybuffer";
    let connected = false,
      ended = false;
    const send = (action: string, args: Record<string, unknown>) => {
      if (!connected || socket.readyState !== WebSocket.OPEN) return;
      const message = JSON.stringify({ action, arguments: args });
      if (remote && new TextEncoder().encode(message).length > 16384) {
        onError("Terminal input exceeds 16 KiB. Paste a smaller block.");
        return;
      }
      socket.send(message);
    };
    socket.onmessage = (event) => {
      if (disposed) return;
      if (event.data instanceof ArrayBuffer)
        term.write(new Uint8Array(event.data));
      else {
        let value;
        try {
          const status: unknown = JSON.parse(String(event.data));
          if (
            remote &&
            !connected &&
            status &&
            typeof status === "object" &&
            "type" in status &&
            status.type === "ready" &&
            "capability" in status &&
            status.capability === "pty" &&
            "sessionId" in status &&
            status.sessionId === session
          ) {
            connected = true;
            resize();
            return;
          }
          value = shellStatus(String(event.data));
        } catch {
          socket.close();
          onError(
            "Terminal status was not confirmed. Inspect the session before continuing.",
          );
          return;
        }
        if (value.truncated) term.writeln("\r\n[Earlier output was truncated]");
        if (value.exited) {
          ended = true;
          term.writeln(`\r\n[Shell exited: ${value.exitCode ?? "unknown"}]`);
          socket.close();
        }
        if (value.error) {
          ended = true;
          onError(value.error);
          socket.close();
        }
      }
    };
    socket.onopen = () => {
      if (!remote) {
        connected = true;
        resize();
      }
    };
    socket.onclose = () => {
      if (!disposed && !ended) {
        setDisconnected(true);
        onError(
          connected
            ? "Terminal disconnected. Input may have been delivered; open a new connection before continuing."
            : remote
              ? "Could not connect to the terminal. Check that the machine is running and remote terminals are available."
              : "Could not connect to the terminal. Check the locally attached runner.",
        );
      }
    };
    const listener = term.onData((text) => {
      if (!connected || socket.readyState !== WebSocket.OPEN) {
        onError("Terminal is not connected; input was not sent.");
        return;
      }
      if (socket.bufferedAmount > 65536) {
        socket.close();
        onError(
          "Terminal input is blocked. Inspect the session before retrying.",
        );
        return;
      }
      send("shell-write", { text });
    });
    let dimensions = "";
    const resize = () => {
      if (!element.current?.clientWidth) return;
      fit.fit();
      const next = `${term.rows}:${term.cols}`;
      if (
        next !== dimensions &&
        connected &&
        socket.readyState === WebSocket.OPEN
      ) {
        dimensions = next;
        send("shell-resize", { rows: term.rows, cols: term.cols });
      }
    };
    const observer = new ResizeObserver(resize);
    observer.observe(terminalElement);
    resize();
    return () => {
      disposed = true;
      socket.close();
      observer.disconnect();
      listener.dispose();
      term.dispose();
    };
  }, [machine, session, remote, attempt]);
  return (
    <div className={active ? "flex h-full flex-col" : "hidden"}>
      {remote && disconnected && (
        <Button
          className="m-2 self-start"
          size="sm"
          variant="outline"
          disabled={reconnecting}
          onClick={reconnect}
        >
          Reconnect terminal
        </Button>
      )}
      <div
        ref={element}
        className={
          active ? "min-h-48 flex-1 min-w-0 bg-console p-2 sm:p-3" : "hidden"
        }
        aria-label="Shell terminal"
      />
    </div>
  );
}
