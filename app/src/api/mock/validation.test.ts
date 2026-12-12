import { expect, it } from "vitest";
import fixtures from "../../../../crates/daemon/tests/fixtures/mock-contract.json";
import { ErrorCode } from "../transport";
import { MockTransport } from "./transport";

it.each(fixtures)("$name", async ({ call, error }) => {
  const transport = new MockTransport(undefined, { request: 0 });
  const result = transport.call(call.method, call.params);
  if (error === null) {
    await result;
  } else {
    await expect(result).rejects.toMatchObject({
      code: ErrorCode.INVALID_PARAMS,
      message: expect.stringContaining(error),
    });
  }
});

it.each(["bundle_ab", "measure_play", "measure_stop", "measure_status", "measure_run"])(
  "replies to unsupported %s with an unknown-method error",
  async (method) => {
    const transport = new MockTransport(undefined, { request: 0 });
    await expect(transport.call(method)).rejects.toMatchObject({
      code: ErrorCode.INVALID_REQUEST,
      message: `unknown method "${method}"`,
    });
  },
);
