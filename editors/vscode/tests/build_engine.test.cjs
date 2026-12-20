const assert = require("node:assert/strict");
const childProcess = require("node:child_process");
const test = require("node:test");
const { buildEngine, selectBinaries } = require("../../../scripts/build-engine.cjs");

// A cold native release build has a longer deadline. Both profiles must
// report a Cargo timeout without disguising the underlying failure.
test("engine build deadlines apply independently to release and development", t => {
  let elapsed, release;
  const binaries = { lsp: "target/custom/dygnosis", mcp: "target/custom/dygnosis-mcp" };
  t.mock.method(childProcess, "execFileSync", (command, args, options) => {
    assert.equal(command, "cargo");
    assert.equal(args.includes("--release"), release);
    assert.ok(Number.isFinite(options.timeout) && options.timeout > 0);
    if (elapsed > options.timeout) {
      throw Object.assign(new Error("spawnSync cargo ETIMEDOUT"), { code: "ETIMEDOUT" });
    }
    return [
      { reason: "compiler-artifact", target: { name: "dygnosis", kind: ["bin"] }, executable: binaries.lsp },
      { reason: "compiler-artifact", target: { name: "dygnosis-mcp", kind: ["bin"] }, executable: binaries.mcp },
    ].map(item => JSON.stringify(item)).join("\n");
  });
  for (release of [false, true]) {
    const limit = (release ? 40 : 20) * 60 * 1000;
    for (const target of [undefined, "x86_64-apple-darwin"]) {
      const build = () => buildEngine(undefined, { release, target });
      for (elapsed of [1, limit - 1, 25 * 60 * 1000, limit + 1]) {
        if (elapsed < limit) assert.deepEqual(build(), binaries);
        else assert.throws(build, error => error.cause?.code === "ETIMEDOUT"
          && /Could not build the workspace engine/.test(error.message));
      }
    }
  }
});
test("engine build selection requires Cargo-reported LSP and MCP sibling artifacts", () => {
  const artifacts = [
    { reason: "compiler-artifact", target: { name: "dygnosis", kind: ["lib"] }, executable: "wrong-library" },
    { reason: "compiler-artifact", target: { name: "other", kind: ["bin"] }, executable: "wrong-binary" },
    { reason: "compiler-artifact", target: { name: "dygnosis", kind: ["bin"] }, executable: "target/custom/dygnosis.exe" },
    { reason: "compiler-artifact", target: { name: "dygnosis-mcp", kind: ["bin"] }, executable: "target/custom/dygnosis-mcp.exe" },
  ];
  assert.deepEqual(selectBinaries(artifacts), {
    lsp: "target/custom/dygnosis.exe",
    mcp: "target/custom/dygnosis-mcp.exe",
  });
  // Prevent staging one executable twice or packaging a partial Cargo build.
  assert.throws(() => selectBinaries(artifacts.filter(item => item.target.name !== "dygnosis-mcp")), /did not report the dygnosis-mcp/);
  assert.throws(() => selectBinaries(artifacts.map(item => ({ ...item, executable: "same-path" }))), /separate LSP and MCP/);
});
