const assert = require("node:assert/strict");
const fs = require("node:fs/promises");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");
const { setTimeout: delay } = require("node:timers/promises");
const { spawn } = require("node:child_process");
const { runHost, stopGroup } = require("../scripts/package-host.cjs");

async function fixture(t, mode, copies = 8192) {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), "dygnosis host logs "));
  t.after(async () => {
    const owned = path.resolve(root);
    assert.equal(path.dirname(owned), path.resolve(os.tmpdir()));
    assert.ok(path.basename(owned).startsWith("dygnosis host logs "));
    if (!t.passed) {
      for (const file of ["run.json", "launcher-stderr.log", "launcher-stdout.log"]) {
        try { process.stderr.write(`${file}: ${await fs.readFile(path.join(root, "run with spaces", "host-evidence", file), "utf8")}\n`); } catch { /* Unix has no launcher log. */ }
      }
    }
    await fs.rm(owned, { recursive: true, force: true });
  });
  // Use a separate profile directory, as the short macOS profile does.
  const profile = path.join(root, "outside run", "profile with spaces");
  const runRoot = path.join(root, "run with spaces");
  await fs.mkdir(runRoot);
  const host = path.join(root, "fake host.cjs");
  await fs.writeFile(host, `
const fs = require("node:fs");
const path = require("node:path");
const { spawn } = require("node:child_process");
const [mode, profile, root, copies] = process.argv.slice(2);
const logRoot = path.join(profile, "logs", "session", "window1", "exthost");
fs.mkdirSync(logRoot, { recursive: true });
fs.writeFileSync(path.join(profile, "logs", "session", "main.log"), "editor log\\n");
fs.writeFileSync(path.join(logRoot, "exthost.log"), "extension host log\\n");
process.stdout.write("complete stdout ".repeat(Number(copies)) + "stdout end\\n");
process.stderr.write("complete stderr ".repeat(Number(copies)) + "stderr end\\n");
if (mode === "timeout" || mode === "fail-worker") {
  const worker = spawn(process.execPath, ["-e", "const fs=require('node:fs'); const path=require('node:path'); setInterval(()=>{if(!fs.existsSync(path.dirname(process.argv[1]))) process.exit(); fs.appendFileSync(process.argv[1],'.');},20); setTimeout(()=>process.exit(),10000)", path.join(root, "heartbeat")], { stdio: "ignore" });
  fs.writeFileSync(path.join(root, "worker-pid"), String(worker.pid));
  worker.unref();
  if (mode === "timeout") setInterval(() => {}, 1000);
  else {
    const ready = setInterval(() => {
      const heartbeat = path.join(root, "heartbeat");
      if (!fs.existsSync(heartbeat) || fs.readFileSync(heartbeat, "utf8").length < 3) return;
      clearInterval(ready);
      fs.writeFileSync(path.join(root, "installed-host.json"), JSON.stringify({ passed: false }));
      process.exitCode = 7;
    }, 20);
  }
} else {
  fs.writeFileSync(path.join(root, "installed-host.json"), JSON.stringify({ passed: mode === "pass" }));
  process.exitCode = mode === "pass" ? 0 : 7;
}
`);
  return { root: runRoot, profile, executable: process.execPath, args: [host, mode, profile, runRoot, String(copies)], env: process.env, identity: { runId: mode, target: "test", requested_vscode: "test" }, timeoutMs: mode === "timeout" ? 3000 : 10000 };
}

async function assertLogs(root, copies = 8192) {
  const evidence = path.join(root, "host-evidence");
  assert.equal(await fs.readFile(path.join(evidence, "stdout.log"), "utf8"), "complete stdout ".repeat(Number(copies)) + "stdout end\n");
  assert.equal(await fs.readFile(path.join(evidence, "stderr.log"), "utf8"), "complete stderr ".repeat(Number(copies)) + "stderr end\n");
  assert.equal(await fs.readFile(path.join(evidence, "editor-logs", "session", "main.log"), "utf8"), "editor log\n");
  assert.equal(await fs.readFile(path.join(evidence, "editor-logs", "session", "window1", "exthost", "exthost.log"), "utf8"), "extension host log\n");
  return JSON.parse(await fs.readFile(path.join(evidence, "run.json"), "utf8"));
}

async function assertWorkerStopped(root, record) {
  assert.equal(record.cleanup_verified, true);
  assert.equal(record.cleanup_error, undefined, "Successful cleanup must not report a second stop against an exited PID");
  if (process.platform !== "win32") assert.throws(() => process.kill(-record.root_pid, 0), { code: "ESRCH" }, "The owned Unix group must be absent before logs are copied");
  await delay(100);
  const heartbeat = path.join(root, "heartbeat");
  const stopped = await fs.readFile(heartbeat, "utf8");
  assert.ok(stopped.length > 0, "The descendant must run before root exit or timeout");
  await delay(200);
  assert.equal(await fs.readFile(heartbeat, "utf8"), stopped, "The owned descendant must stop before logs are collected");
}

test("installed host preserves full output and separate profile logs on success", async t => {
  const options = await fixture(t, "pass");
  await runHost(options);
  const record = await assertLogs(options.root);
  assert.equal(record.passed, true);
  assert.equal(record.runId, "pass");
  if (process.platform === "win32") assert.equal(record.startup_timeout_ms, 60000);
  assert.equal(JSON.parse(await fs.readFile(path.join(options.root, "host-evidence", "installed-host.json"), "utf8")).passed, true);
});

test("installed host keeps failed output and result without passing verification", async t => {
  const options = await fixture(t, "fail");
  await assert.rejects(runHost(options), /VS Code host exited/);
  const record = await assertLogs(options.root);
  assert.equal(record.passed, false);
  assert.equal(JSON.parse(await fs.readFile(path.join(options.root, "host-evidence", "installed-host.json"), "utf8")).passed, false);
});

test("installed host timeout stops owned descendants and retains logs without host JSON", async t => {
  const options = await fixture(t, "timeout");
  await assert.rejects(runHost(options), /did not finish within its timeout/);
  const record = await assertLogs(options.root);
  assert.equal(record.passed, false);
  assert.equal(record.timed_out, true);
  await assert.rejects(fs.stat(path.join(options.root, "host-evidence", "installed-host.json")), { code: "ENOENT" });
  await assertWorkerStopped(options.root, record);
});

test("installed host nonzero root exit stops its already running owned descendant", async t => {
  const options = await fixture(t, "fail-worker");
  await assert.rejects(runHost(options), /VS Code host exited/);
  const record = await assertLogs(options.root);
  assert.equal(record.passed, false);
  if (process.platform === "win32") assert.equal(record.launcher.exit_code, 7);
  else assert.equal(record.code, 7);
  await assertWorkerStopped(options.root, record);
});

async function delayedLauncher(options, milliseconds, continueToHost) {
  const script = path.join(options.root, "delayed launcher.ps1");
  const realLauncher = path.resolve(__dirname, "../scripts/launch-host.ps1").replace(/'/g, "''");
  await fs.writeFile(script, `param([string]$LaunchFile, [string]$Lifecycle)
${continueToHost ? "" : `[System.IO.File]::WriteAllText($Lifecycle + '.001', '{"stage":"compiling","host_ready":false,"cleanup_verified":false}')`}
Start-Sleep -Milliseconds ${milliseconds}
${continueToHost ? `& '${realLauncher}' -LaunchFile $LaunchFile -Lifecycle $Lifecycle` : "exit 9"}
`);
  return script;
}

// Changing log length or the installed host's outcome must not charge
// launcher compilation to the much shorter host deadline.
for (const [mode, timeoutMs, copies] of [["pass", 1000, 8192], ["fail", 1600, 257]]) {
  test(`Windows startup delay keeps a separate budget for a ${mode} host`, { skip: process.platform !== "win32" }, async t => {
    const options = await fixture(t, mode, copies);
    const startupMs = timeoutMs + 200;
    options.launcherScript = await delayedLauncher(options, startupMs, true);
    options.startupTimeoutMs = 60000;
    options.timeoutMs = timeoutMs;
    if (mode === "pass") await runHost(options);
    else await assert.rejects(runHost(options), /VS Code host exited/);
    const record = await assertLogs(options.root, copies);
    assert.equal(record.passed, mode === "pass");
    assert.ok(record.startup_ms >= startupMs);
    assert.equal(record.launcher.host_ready, true);
    assert.equal(record.cleanup_verified, true);
    assert.equal(record.timeout_ms, timeoutMs);
    assert.equal(record.startup_timeout_ms, 60000);
  });
}
test("Windows startup timeout retains the last boundary and empty host streams", { skip: process.platform !== "win32" }, async t => {
  const options = await fixture(t, "pass");
  options.launcherScript = await delayedLauncher(options, 5000, false);
  options.startupTimeoutMs = 1000;
  await assert.rejects(runHost(options), /launcher did not become ready.*(launcher_starting|compiling)/);
  const evidence = path.join(options.root, "host-evidence");
  const record = JSON.parse(await fs.readFile(path.join(evidence, "run.json"), "utf8"));
  assert.equal(record.passed, false);
  assert.equal(record.startup_timed_out, true);
  assert.ok(["launcher_starting", "compiling"].includes(record.launcher.stage));
  assert.equal(record.launcher.host_ready, false);
  assert.equal(record.cleanup_verified, false);
  assert.equal(await fs.readFile(path.join(evidence, "stdout.log"), "utf8"), "");
  assert.equal(await fs.readFile(path.join(evidence, "stderr.log"), "utf8"), "");
  assert.throws(() => process.kill(record.root_pid, 0), { code: "ESRCH" });
});

test("Windows validation failure writes lifecycle evidence before any host exists", { skip: process.platform !== "win32" }, async t => {
  const options = await fixture(t, "pass");
  options.executable = "relative.exe";
  await assert.rejects(runHost(options), /launcher failed during validating/);
  const evidence = path.join(options.root, "host-evidence");
  const record = JSON.parse(await fs.readFile(path.join(evidence, "run.json"), "utf8"));
  assert.equal(record.passed, false);
  assert.equal(record.launcher.stage, "validating");
  assert.equal(record.launcher.host_ready, false);
  assert.equal(record.cleanup_verified, true);
  assert.match(record.launcher.error, /absolute VS Code executable path/);
  assert.equal(await fs.readFile(path.join(evidence, "stdout.log"), "utf8"), "");
});

test("Windows launcher publishes cleanup while an earlier lifecycle record stays open", { skip: process.platform !== "win32" }, async t => {
  const options = await fixture(t, "pass");
  const wrapper = path.join(options.root, "hold previous lifecycle.ps1");
  const launcher = path.resolve(__dirname, "../scripts/launch-host.ps1").replace(/'/g, "''");
  await fs.writeFile(wrapper, `param([string]$LaunchFile, [string]$Lifecycle)
$previous = $Lifecycle + '.000'
if (-not [System.IO.File]::Exists($previous)) { $previous = $Lifecycle }
$reader = [System.IO.File]::Open($previous, 'Open', 'Read', 'Read')
try { & '${launcher}' -LaunchFile $LaunchFile -Lifecycle $Lifecycle }
finally { $reader.Dispose() }
`);
  await runHost({ ...options, launcherScript: wrapper });
  const record = await assertLogs(options.root);
  assert.equal(record.launcher.stage, "complete");
  assert.equal(record.cleanup_verified, true);
});

test("Windows candidate staging reuses identical locked bytes and reports a different locked engine", { skip: process.platform !== "win32" }, async t => {
  const { stageEngine } = require("../scripts/package.cjs");
  const { root } = await fixture(t, "pass");
  const source = path.join(root, "build.exe"), destination = path.join(root, "staged.exe"), ready = path.join(root, "locked");
  await fs.writeFile(source, "candidate bytes");
  await stageEngine(source, destination, true);
  assert.equal(await fs.readFile(destination, "utf8"), "candidate bytes");
  const locker = spawn("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", `
    $lock = [IO.File]::Open($env:DYGNOSIS_TEST_LOCK_TARGET, 'Open', 'Read', 'Read')
    try { [IO.File]::WriteAllText($env:DYGNOSIS_TEST_LOCK_READY, 'ready'); Start-Sleep -Seconds 10 }
    finally { $lock.Dispose() }`], { windowsHide: true, env: { ...process.env, DYGNOSIS_TEST_LOCK_TARGET: destination, DYGNOSIS_TEST_LOCK_READY: ready } });
  const stopped = new Promise((resolve, reject) => { locker.once("exit", resolve); locker.once("error", reject); });
  try {
    let locked = false;
    for (let i = 0; i < 100 && !locked; ++i) {
      locked = await fs.stat(ready).then(() => true, () => false);
      if (!locked) await delay(20);
    }
    assert.equal(locked, true, "the destination is held before exercising the staging path");
    await stageEngine(source, destination, true);
    await fs.writeFile(source, "new candidate bytes");
    await assert.rejects(stageEngine(source, destination, true), /Close the editor or MCP client/);
    assert.equal(await fs.readFile(destination, "utf8"), "candidate bytes");
  } finally {
    locker.kill(); await stopped;
  }
});

test("Unix cleanup requires group absence after every sequence of live and denied probes", async () => {
  // Darwin can report EPERM while terminating a group. It must never count
  // as proof that a child has gone, even after apparently successful probes.
  for (let length = 0; length <= 3; length++) {
    for (let mask = 0; mask < 2 ** length; mask++) {
      const calls = [];
      let probe = 0;
      await stopGroup(42, (pid, signal) => {
        calls.push([pid, signal]);
        if (signal === "SIGKILL") return true;
        const attempt = probe++;
        if (attempt === length) throw Object.assign(new Error("gone"), { code: "ESRCH" });
        if (mask & (1 << attempt)) throw Object.assign(new Error("teardown"), { code: "EPERM" });
        return true;
      });
      assert.deepEqual(calls, [[-42, "SIGKILL"], ...Array.from({ length: length + 1 }, () => [-42, 0])]);
    }
  }
});
test("Unix cleanup fails immediately if the initial SIGKILL is denied", async () => {
  const failure = Object.assign(new Error("kill EPERM"), { code: "EPERM" });
  let calls = 0;
  await assert.rejects(stopGroup(42, (pid, signal) => {
    calls++;
    assert.equal(pid, -42);
    assert.equal(signal, "SIGKILL");
    throw failure;
  }), error => error === failure);
  assert.equal(calls, 1);
});

test("Unix cleanup cannot pass persistent EPERM without an absence proof", async () => {
  let probes = 0;
  await assert.rejects(stopGroup(42, (pid, signal) => {
    assert.equal(pid, -42);
    if (signal === "SIGKILL") return true;
    probes++;
    throw Object.assign(new Error("kill EPERM"), { code: "EPERM" });
  }, 30), /did not stop/);
  assert.ok(probes > 0);
});
