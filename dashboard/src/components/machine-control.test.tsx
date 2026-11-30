import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, expect, test, vi } from "vitest";
import { MachineControl } from "./machine-control";
import { operate } from "@/lib/machine-operations";
import type { WorkspaceMachine } from "@/lib/workspace";

vi.mock("@/lib/machine-operations", () => ({
  operate: vi.fn(async (_machine: string, action: string) =>
    action === "list-files" ? { path: "/", entries: [] } : {},
  ),
}));
vi.mock("./machine-terminal", () => ({
  MachineTerminal: () => <div aria-label="Fixture terminal" />,
}));
vi.mock("./desktop-view", () => ({
  DesktopView: () => <div aria-label="Fixture display" />,
}));
afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

const machine = (): WorkspaceMachine => ({
  id: "headless",
  name: "Headless Linux",
  observed: "running",
  ready: true,
  template: { os: "linux", arch: "arm64", mode: "headless", guestAccess: true },
  capabilities: {
    desktopStream: false,
    files: true,
    shell: true,
    accessibility: false,
  },
});

test("headless workspace exposes files and more than eight shells without mounting graphics", async () => {
  render(<MachineControl machine={machine()} onClose={() => {}} />);
  expect(screen.queryByRole("button", { name: "Desktop" })).toBeNull();
  expect(screen.queryByRole("button", { name: "Inspect" })).toBeNull();
  await waitFor(() =>
    expect(operate).toHaveBeenCalledWith("headless", "list-files", {
      path: "/",
    }),
  );
  fireEvent.click(screen.getByRole("button", { name: "Terminals" }));
  for (let index = 0; index < 9; index++) {
    fireEvent.click(screen.getAllByRole("button", { name: "New shell" })[0]!);
    await screen.findByRole("button", { name: "Shell " + (index + 1) });
  }
  expect(
    vi
      .mocked(operate)
      .mock.calls.filter(([, action]) => action === "shell-open"),
  ).toHaveLength(9);
});

test("iOS never exposes a shell even if a malformed capability report claims one", () => {
  const ios = machine();
  ios.template = { os: "ios", arch: "arm64", mode: "device" };
  render(<MachineControl machine={ios} onClose={() => {}} />);
  expect(
    screen.getByRole<HTMLButtonElement>("button", { name: "Terminals" })
      .disabled,
  ).toBe(true);
  expect(screen.getByText("iOS simulators have no shell.")).toBeTruthy();
  expect(screen.getByRole("button", { name: "Files" })).toBeTruthy();
  expect(
    vi.mocked(operate).mock.calls.some(([, action]) => action === "shell-open"),
  ).toBe(false);
});

test.each(["android", "ios"])(
  "%s opens the viewer only when device display is advertised",
  (os) => {
    const device = machine();
    device.template = { os, arch: "arm64", mode: "device" };
    device.capabilities = { desktopStream: true, files: true };
    const rendered = render(
      <MachineControl machine={device} onClose={() => {}} />,
    );
    expect(screen.queryByRole("button", { name: "Desktop" })).toBeNull();
    expect(screen.getByRole("button", { name: "Inspect" })).toBeTruthy();
    rendered.rerender(
      <MachineControl
        machine={{
          ...device,
          capabilities: { ...device.capabilities, deviceDisplay: true },
        }}
        onClose={() => {}}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "Desktop" }));
    expect(screen.getByLabelText("Fixture display")).toBeTruthy();
    rendered.rerender(<MachineControl machine={device} onClose={() => {}} />);
    expect(screen.queryByLabelText("Fixture display")).toBeNull();
  },
);

test("capability changes select a supported view instead of retaining a hidden file screen", async () => {
  const initial = machine();
  initial.capabilities!.shell = false;
  const rendered = render(
    <MachineControl machine={initial} onClose={() => {}} />,
  );
  await screen.findByRole("button", { name: "Files" });
  rendered.rerender(
    <MachineControl
      machine={{
        ...initial,
        capabilities: { desktopStream: false, files: false, shell: true },
      }}
      onClose={() => {}}
    />,
  );
  expect(screen.queryByRole("button", { name: "Files" })).toBeNull();
  expect(
    await screen.findByText(
      "Independent shell sessions with their own working directory, environment and running processes.",
    ),
  ).toBeTruthy();
});

test.each([undefined, false, true])(
  "standalone workspace honors remote terminal capability %s",
  (remoteTerminal) => {
    const standalone = machine();
    standalone.attachedFiles = false;
    standalone.attachedShell = false;
    standalone.capabilities = {
      ...standalone.capabilities,
      ...(remoteTerminal === undefined ? {} : { remoteTerminal }),
    };
    render(<MachineControl machine={standalone} onClose={() => {}} />);
    expect(
      screen.getByRole<HTMLButtonElement>("button", { name: "Files" }).disabled,
    ).toBe(true);
    expect(
      screen.getByText(/Files require a locally attached runner/),
    ).toBeTruthy();
    expect(
      screen.getByRole<HTMLButtonElement>("button", { name: "Terminals" })
        .disabled,
    ).toBe(remoteTerminal !== true);
    expect(
      screen.queryByText(/Remote terminals are unavailable/) !== null,
    ).toBe(remoteTerminal !== true);
    expect(
      screen.queryAllByRole("button", { name: "New shell" }).length > 0,
    ).toBe(remoteTerminal === true);
    expect(operate).not.toHaveBeenCalled();
  },
);
