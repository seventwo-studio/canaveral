import { ApiError, UncertainMutationError } from "@canaveral/sdk";
import { expect, it } from "vitest";
import { problem } from "./shared";

const refusal = (status: number, code: "unauthenticated" | "forbidden") =>
  new ApiError(status, { status, code, type: `urn:canaveral:problem:${code}`, title: "Refused" }, null);

it("keeps a refused retry of an uncertain mutation uncertain in the message", () => {
  const signedOut = new UncertainMutationError("00000000-0000-4000-8000-000000000001", "refused", refusal(401, "unauthenticated"));
  expect(problem(signedOut)).toMatch(/may already have been applied.*session ended.*Sign in again/);
  const forbidden = new UncertainMutationError("00000000-0000-4000-8000-000000000001", "refused", refusal(403, "forbidden"));
  expect(problem(forbidden)).toMatch(/may already have been applied, and the retry was refused/);
  const lost = new UncertainMutationError("00000000-0000-4000-8000-000000000001", "transport");
  expect(problem(lost)).toMatch(/response was lost/);
});
