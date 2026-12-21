import { assert, describe, it } from "@effect/vitest";

import { comparableExternalMcpExit } from "./lib/external-mcp-comparison.ts";

const code = `syn_pair_v1_${"a".repeat(43)}`;
const rustStdio = { command: "/bin/saint-server", args: ["mcp", "serve", "--integration", "x"] };
const tsStdio = { command: "/bin/bun", args: ["/src/index.ts", ...rustStdio.args] };
const compared = { command: "<saint-server>", args: rustStdio.args };

describe("external MCP conformance", () => {
  it("replaces only the launcher of the server under test and fresh pairing codes", () => {
    const create = (stdio: object) => ({
      _tag: "Success",
      value: { integration: { id: "x", stdio }, pairingCode: code },
    });
    const expected = {
      _tag: "Success",
      value: { integration: { id: "x", stdio: compared }, pairingCode: "<pairing-code>" },
    };
    assert.deepEqual(
      comparableExternalMcpExit("server.createExternalMcpIntegration", create(rustStdio), [
        "/bin/saint-server",
      ]),
      expected,
    );
    assert.deepEqual(
      comparableExternalMcpExit("server.refreshExternalMcpPairing", create(tsStdio), [
        "/bin/bun",
        "/src/index.ts",
      ]),
      expected,
    );
    const list = { _tag: "Success", value: [{ id: "x", stdio: tsStdio }] };
    assert.deepEqual(
      comparableExternalMcpExit("server.listExternalMcpIntegrations", list, [
        "/bin/bun",
        "/src/index.ts",
      ]),
      { _tag: "Success", value: [{ id: "x", stdio: compared }] },
    );
  });

  it("compares top-level stdio and the quoted setup command", () => {
    const reply = {
      _tag: "Success",
      value: {
        stdio: tsStdio,
        setupCommand: `'/bin/bun' '/src/index.ts' 'mcp' 'pair' '--code' '${code}'`,
        pairingCode: code,
      },
    };
    assert.deepEqual(
      comparableExternalMcpExit("server.createExternalMcpIntegration", reply, [
        "/bin/bun",
        "/src/index.ts",
      ]),
      {
        _tag: "Success",
        value: {
          stdio: compared,
          setupCommand: "<saint-server> 'mcp' 'pair' '--code' '<pairing-code>'",
          pairingCode: "<pairing-code>",
        },
      },
    );
    const foreign = { ...reply, value: { ...reply.value, stdio: undefined } };
    const kept = comparableExternalMcpExit("server.createExternalMcpIntegration", foreign, [
      "/bin/node",
    ]) as { value: { setupCommand: string } };
    assert.equal(kept.value.setupCommand, reply.value.setupCommand);
  });

  it("keeps other commands, entries, codes and methods visible", () => {
    const other = {
      _tag: "Success",
      value: { integration: { stdio: tsStdio }, pairingCode: "short" },
    };
    for (const launcher of [
      ["/bin/node", "/src/index.ts"],
      ["/bin/bun", "/other.ts"],
    ]) {
      assert.deepEqual(
        comparableExternalMcpExit("server.createExternalMcpIntegration", other, launcher),
        other,
      );
    }
    const reply = { _tag: "Success", value: { integration: { stdio: rustStdio } } };
    assert.strictEqual(
      comparableExternalMcpExit("server.getConfig", reply, ["/bin/saint-server"]),
      reply,
    );
  });
});
