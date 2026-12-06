import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, expect, it } from "vitest";
import { bytes, DateTime, enumLabel } from "./presentation";

afterEach(cleanup);

it("uses the established date order and gives each date a full timestamp", () => {
  const local = new Date(2026, 11, 6, 1, 15);
  render(<DateTime seconds={local.getTime() / 1000} />);
  const time = screen.getByText("6 Dec 2026, 01:15");
  expect(time.getAttribute("title")).toBe(local.toISOString());
});

it("uses decimal storage units and sentence case enum labels", () => {
  expect([bytes(1000), bytes(1e6), bytes(1e9)]).toEqual(["1 KB", "1 MB", "1 GB"]);
  expect(["owner", "viewer", "active", "healthy"].map(enumLabel)).toEqual(["Owner", "Viewer", "Active", "Healthy"]);
});
