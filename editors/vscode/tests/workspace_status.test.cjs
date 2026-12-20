const { compiledModule } = require("./helpers/extension_modules.cjs");
const assert = require("node:assert/strict");
const { createHash } = require("node:crypto");
const { MarkdownString, tooltipText } = require("./helpers/markdown.cjs");
const test = require("node:test");
const Module = require("node:module");
const { URL } = require("node:url");
const path = require("node:path");

class Disposable {
  constructor(callback) { this.callback = callback; }
  dispose() { this.callback?.(); this.callback = undefined; }
  static from(...values) { return new Disposable(() => values.forEach(value => value.dispose())); }
}
class Emitter {
  listeners = new Set();
  event = listener => { this.listeners.add(listener); return new Disposable(() => this.listeners.delete(listener)); };
  fire(value) { for (const listener of [...this.listeners]) listener(value); }
  dispose() { this.listeners.clear(); }
}
class CancellationTokenSource {
  token = { isCancellationRequested: false };
  cancel() { this.token.isCancellationRequested = true; }
  dispose() {}
}
function uri(value) {
  const parsed = new URL(value), pathname = decodeURIComponent(parsed.pathname);
  return { scheme: parsed.protocol.slice(0, -1), path: pathname,
    fsPath: process.platform === "win32" ? pathname.replace(/^\//, "").replaceAll("/", "\\") : pathname,
    toString: () => value };
}
function file(value) {
  let pathname = value.replaceAll("\\", "/");
  if (!pathname.startsWith("/")) pathname = `/${pathname}`;
  return uri(`file://${pathname.split("/").map(encodeURIComponent).join("/").replace(/%3A/i, ":")}`);
}
const workspace = "file:///C:/workspace", other = "file:///C:/other";
function folder(value = workspace, name = "workspace") { return { uri: uri(value), name, index: 0 }; }
function document(value = `${workspace}/main.mod`) { return { uri: uri(value), languageId: "dynare", version: 1, isClosed: false }; }
function deferred() { let resolve, reject; const promise = new Promise((done, fail) => { resolve = done; reject = fail; }); return { promise, resolve, reject }; }
const flush = () => new Promise(resolve => setImmediate(resolve));
let host;
const vscode = {
  Disposable, MarkdownString, EventEmitter: Emitter, CancellationTokenSource,
  Uri: { parse: uri, file }, ThemeIcon: class { constructor(id) { this.id = id; } },
  TreeItem: class { constructor(label, collapsibleState) { this.label = label; this.collapsibleState = collapsibleState; } },
  TreeItemCollapsibleState: { None: 0, Collapsed: 1, Expanded: 2 }, StatusBarAlignment: { Left: 1 },
  FileType: { File: 1 },
  RelativePattern: class { constructor(baseUri, pattern) { this.baseUri = baseUri; this.pattern = pattern; } },
  ConfigurationTarget: { WorkspaceFolder: 3 },
  window: {
    showInformationMessage: async (message, ...options) => {
      host.notifications.push(message); host.notificationOptions.push(options);
      return options.find(option => option === host.notificationChoice);
    },
    get activeTextEditor() { return host.editor; },
    tabGroups: { get activeTabGroup() { return { viewColumn: host.viewColumn ?? 2 }; } },
    createStatusBarItem: (id, alignment, priority) => {
      const item = { id, alignment, priority, visible: false, disposed: false, show() { this.visible = true; }, hide() { this.visible = false; }, dispose() { this.disposed = true; } };
      host.items.push(item); return item;
    },
    createTreeView: (id, options) => {
      const view = { id, options, onDidCollapseElement: host.collapsed.event, onDidExpandElement: host.expanded.event, disposed: false, dispose() { this.disposed = true; } };
      host.views.push(view); return view;
    },
    onDidChangeActiveTextEditor: listener => host.active.event(listener),
    showQuickPick: async (items, options) => {
      host.picks.push({ items, options });
      const choice = host.choices.shift();
      return typeof choice === "function" ? choice(items) : items.find(item => typeof item === "string" ? item === choice : item.action === choice || item.label === choice);
    },
    showInputBox: async options => { host.inputs.push(options); return host.inputValues.shift(); },
  },
  workspace: {
    fs: { stat: async target => {
      if (host.missing === target.toString()) throw new Error("File not found.");
      await host.beforeStat?.();
      return { type: 1 };
    } },
    get workspaceFolders() { return host.freshFolders ? host.folders.map(folder => ({ ...folder })) : host.folders; },
    asRelativePath: (value, includeFolder) => {
      host.relativePaths.push({ value, includeFolder });
      return value.path.split("/").slice(-1)[0];
    },
    getConfiguration: (section, resource) => {
      host.scopes.push({ section, resource });
      const resolved = resource?.uri ?? resource;
      return {
        get: (key, fallback) => host.resources.get(resolved?.toString())?.[key] ?? host.settings[key] ?? fallback,
        update: async (key, value, target) => host.updates.push({ key, value, target, resource: resolved }),
      };
    },
    createFileSystemWatcher: pattern => {
      const watcher = { pattern, created: new Emitter(), changed: new Emitter(), deleted: new Emitter(), disposed: false,
        dispose() { this.disposed = true; } };
      watcher.onDidCreate = watcher.created.event; watcher.onDidChange = watcher.changed.event; watcher.onDidDelete = watcher.deleted.event;
      host.watchers.push(watcher); return watcher;
    },
    onDidChangeWorkspaceFolders: listener => host.folderChanged.event(listener),
    onDidOpenTextDocument: listener => host.opened.event(listener),
    onDidChangeConfiguration: listener => host.configured.event(listener),
    onDidChangeTextDocument: listener => host.edited.event(event => listener({ contentChanges: [{ text: "changed" }], ...event })),
    onDidCloseTextDocument: listener => host.closed.event(listener),
  },
  commands: {
    registerCommand: (name, callback) => { host.commands.set(name, callback); return new Disposable(() => host.commands.delete(name)); },
    executeCommand: async (name, ...args) => { host.executed.push({ name, args }); },
  },
};
const originalLoad = Module._load;
Module._load = function(id, ...args) { if (id === "vscode") return vscode; return originalLoad.call(this, id, ...args); };
const { parseWorkspaceStatus, parseWorkspaceCapability, workspaceStatusContent, registerWorkspaceStatus: register } = require(compiledModule("workspace_status"));
Module._load = originalLoad;

function root(state = "checked", extra = {}) {
  const reason = ["incomplete", "failed"].includes(state) ? { message: "Check did not finish.", location: null } : null;
  return { root_uri: `${workspace}/main.mod`, state, revision: "model-input-1", errors: 0, warnings: 0, reason, dependency_candidates: [], ...extra };
}
function facts(roots = [root()], extra = {}) {
  const counts = { pending: 0, checking: 0, checked: 0, incomplete: 0, failed: 0, excluded: 0 };
  for (const entry of roots) ++counts[entry.state];
  const complete = counts.pending === 0 && counts.checking === 0;
  return { schema_version: 2, pass_revision: 1, enabled: true, discovery: "complete", cancelled: false, complete,
    coverage_complete: complete && !counts.incomplete && !counts.failed, counts, roots, include_files: [], discovery_failures: [],
    metrics: { discovery_ms: 5, analysis_ms: 20, completed_jobs: 1, reused_jobs: 0, elapsed_ms: 25 }, ...extra };
}
const capability = { schema_version: 2, status_command: "dynare/workspaceStatus", recheck_command: "dynare/recheckWorkspace", cancel_command: "dynare/cancelWorkspace",
  check_location_command: "dynare/workspaceCheckLocation",
  active_model_notification: "dynare/activeModelChanged", status_notification: "dynare/workspaceStatusChanged", typing_pause_ms: 250 };
function initializeResult(extra = {}) { return { capabilities: { experimental: { dygnosis: { workspaceDiagnostics: { ...capability, ...extra } } },
  executeCommandProvider: { commands: [capability.status_command, capability.recheck_command, capability.cancel_command, capability.check_location_command] } } }; }
function connection(result = initializeResult()) {
  const value = { initializeResult: result, running: true, subscriptions: new Map(), sent: [], isRunning() { return this.running; },
    onNotification(name, callback) { const emitter = this.subscriptions.get(name) ?? new Emitter(); this.subscriptions.set(name, emitter); return emitter.event(callback); },
    sendNotification: async (name, params) => { value.sent.push({ name, params }); },
    notify(status) { this.subscriptions.get(capability.status_notification)?.fire(status); } };
  return value;
}
function registerWorkspaceStatus(service) { return register(service, host.workspaceState); }
function setup(options = {}) {
  const stored = options.stored ?? new Map();
  host = { folders: options.folders ?? [folder()], settings: options.settings ?? {}, resources: new Map(), scopes: [],
    editor: options.editor, items: [], views: [], watchers: [], picks: [], choices: [], inputs: [], inputValues: [], updates: [], executed: [], relativePaths: [], commands: new Map(), notifications: [], notificationOptions: [],
    collapsed: new Emitter(), expanded: new Emitter(), active: new Emitter(), folderChanged: new Emitter(), configured: new Emitter(), opened: new Emitter(), edited: new Emitter(), closed: new Emitter() };
  host.workspaceState = { get: key => stored.get(key), update: async (key, value) => { stored.set(key, value); } };
  const changed = new Emitter(), updated = new Emitter();
  const service = { client: options.client, currentInstance: 1, starts: 0, queries: [], logged: [], status: options.status ?? facts(), onDidChange: changed.event,
    log: message => service.logged.push(message), onDidUpdateModelInfo: updated.event,
    ensureStarted: async () => { if (!service.client) { ++service.starts; service.client = connection(); changed.fire(); } },
    execute: async (command, args, token) => { service.queries.push({ command, args, token }); return service.status; },
    chosenRootForDocument: current => current.languageId === "dynare" && /\.(mod|dyn)$/i.test(current.uri.path) ? current.uri : undefined,
  };
  const configure = (key, value) => { host.settings[key] = value; host.configured.fire({ affectsConfiguration: section => section === "dynare" || `dynare.${key}`.startsWith(section) }); };
  return { host, service, changed, updated, configure };
}
test("the workspace filter restores the last choice and toolbar state after activation", async () => {
  // Guards persisting only the toolbar or only the tree during a reload.
  const stored = new Map();
  const env = setup({ client: connection(), stored });
  const first = registerWorkspaceStatus(env.service);
  await env.host.commands.get("dygnosis.showNotFullyCheckedModels")();
  first.dispose();
  const reopened = setup({ client: connection(), stored });
  const second = registerWorkspaceStatus(reopened.service);
  try {
    await flush();
    assert.ok(reopened.host.executed.some(({ name, args }) => name === "setContext" && args[0] === "dygnosis.workspaceNotFullyCheckedOnly" && args[1] === true));
    assert.equal(reopened.host.views[0].description, "0 affected");
  } finally { second.dispose(); }
});

test("Outline filters retain workspace status and dependency watchers", async () => {
  // Guards a presentation-only setting replacing checked rows with a pending workspace pass.
  const env = setup({ client: connection() });
  const registration = registerWorkspaceStatus(env.service);
  try {
    await flush();
    const watchers = [...env.host.watchers], queries = env.service.queries.length;
    env.configure("outline.activity", "inactive"); await flush();
    assert.ok(watchers.every(watcher => !watcher.disposed));
    assert.equal(env.host.watchers.length, watchers.length);
    assert.equal(env.service.queries.length, queries);
  } finally { registration.dispose(); }
});

function rows(env) { return env.host.views[0].options.treeDataProvider.getChildren(); }
function child(item, label) { return item.children.find(row => row.label === label); }
function liveWatchers(env, pattern) { return env.host.watchers.filter(watcher => !watcher.disposed && (!pattern || watcher.pattern.pattern === pattern)); }

test("capability requires supported schema, exact commands, notification names and command advertisement", () => {
  assert.ok(parseWorkspaceCapability(initializeResult()));
  assert.ok(parseWorkspaceCapability(initializeResult({ future_field: true })));
  for (const extra of [{ schema_version: 1 }, { cancel_command: "somewhere/else" }, { active_model_notification: "other/active" }]) assert.equal(parseWorkspaceCapability(initializeResult(extra)), undefined);
  const result = initializeResult(); result.capabilities.executeCommandProvider.commands.pop();
  assert.equal(parseWorkspaceCapability(result), undefined);
  assert.equal(parseWorkspaceCapability({ capabilities: {} }), undefined);
});
test("status schema checks required fields, counts and consistency but allows additions", () => {
  assert.equal(parseWorkspaceStatus({ ...facts(), future_field: 7 }).counts.checked, 1);
  assert.equal(parseWorkspaceStatus(facts([], { metrics: { discovery_ms: 0, analysis_ms: 0, completed_jobs: 0, reused_jobs: 0, elapsed_ms: null } })).roots.length, 0);
  const cases = [
    { schema_version: 1 }, { pass_revision: -1 }, { counts: { checked: 1 } }, { metrics: {} }, { discovery: "guessing" },
    { roots: [root("checked", { dependency_candidates: ["http://external/file"] })] }, { roots: [root(), root()] },
    { roots: [root("checked", { revision: undefined })] }, { counts: { ...facts().counts, pending: 1 } },
    { enabled: false }, { discovery_failures: [{ folder_uri: workspace, failure: 10 }] },
  ];
  for (const extra of cases) assert.throws(() => parseWorkspaceStatus({ ...facts(), ...extra }), /Unsupported workspace status/);
  assert.throws(() => parseWorkspaceStatus(facts([root("pending")], { complete: true })), /Unsupported/);
  assert.throws(() => parseWorkspaceStatus(facts([root("failed")], { coverage_complete: true })), /Unsupported/);
  for (const target of [null, { message: "Missing include", location: { uri: "http://invalid", range: {} } }]) {
    assert.throws(() => parseWorkspaceStatus(facts([root("incomplete", { reason: target })])), /Unsupported/);
  }
});
test("coverage is independent of diagnostics and distinguishes failure, incomplete, pending, cancellation, off and no roots", () => {
  const checked = workspaceStatusContent(parseWorkspaceStatus(facts([root("checked", { errors: 3, warnings: 2 })])));
  assert.equal(checked.text, "$(check) Dynare Workspace: 1/1 checked");
  assert.equal(checked.accessibilityLabel, "Dynare Workspace: 1/1 checked. Checked: 1. Open Dynare Workspace.");
  assert.match(checked.tooltip.value, /^\*\*Models in workspace\*\*/);
  assert.match(checked.tooltip.value, /<td align="left">Checked<\/td><td align="right">1<\/td>/);
  assert.doesNotMatch(tooltipText(checked.tooltip), /Errors|Warnings|Click|Recheck|unopened|saved|Not fully checked|Excluded|Pending|Checking|discovery failures/);
  for (const state of ["incomplete", "failed"]) assert.equal(workspaceStatusContent(parseWorkspaceStatus(facts([root(state)]))).text, "$(warning) Dynare Workspace: 0/1 checked");
  assert.match(workspaceStatusContent(parseWorkspaceStatus(facts([root("pending")]))).text, /0\/1 finished/);
  assert.match(workspaceStatusContent(parseWorkspaceStatus(facts([root("checking")]))).text, /sync~spin/);
  assert.match(workspaceStatusContent(parseWorkspaceStatus(facts([root("pending")], { cancelled: true }))).text, /cancelled/);
  assert.match(workspaceStatusContent(parseWorkspaceStatus(facts([], { enabled: false, discovery: "disabled", complete: false, coverage_complete: false }))).text, /off/);
  assert.match(workspaceStatusContent(parseWorkspaceStatus(facts([]))).text, /no root models/);
  assert.match(workspaceStatusContent(parseWorkspaceStatus(facts([root("excluded")]))).text, /all root models excluded/);
  assert.match(workspaceStatusContent(parseWorkspaceStatus(facts([], { discovery: "discovering", complete: false, coverage_complete: false }))).text, /discovering/);
});
test("workspace hover combines incomplete and failed without counting queued work as a failure", () => {
  // Guards the grouped total including queued work or counting diagnostic errors as failed checks.
  for (const checked of [1, 2]) for (const incomplete of [1, 3]) for (const failed of [1, 4]) {
    for (const pending of [1, 5]) for (const excluded of [1, 6]) {
      const states = { checked, incomplete, failed, pending, checking: 1, excluded };
      const entries = Object.entries(states).flatMap(([state, count]) => Array.from({ length: count }, (_, i) =>
        root(state, { root_uri: `${workspace}/${state}-${i}.mod`, errors: state === "checked" ? i + 2 : 0 })));
      const content = workspaceStatusContent(parseWorkspaceStatus(facts(entries)));
      const finished = checked + incomplete + failed;
      assert.ok(content.text.includes(`${finished}/${entries.length - excluded} finished`), content.text);
      for (const [label, count] of [["Checked", checked], ["Not fully checked", incomplete + failed], ["Excluded", excluded]]) {
        assert.ok(content.tooltip.value.includes(`<td align="left">${label}</td><td align="right">${count}</td>`));
      }
      assert.doesNotMatch(content.tooltip.value, /Pending|Checking/);
      assert.ok(content.accessibilityLabel.includes(`Checked: ${checked}. Not fully checked: ${incomplete + failed}. Incomplete: ${incomplete}. Failed: ${failed}. Excluded: ${excluded}.`));
    }
  }
});

test("workspace hover retains cancellation, discovery and disabled outcomes beside the summary", () => {
  // Guards simplification hiding unchecked models, an incomplete folder list, or the resume action.
  const cancelled = workspaceStatusContent(parseWorkspaceStatus(facts([root("pending")], { cancelled: true })));
  assert.match(tooltipText(cancelled.tooltip), /Cancelled\. 1 model was not checked\. Completed results remain/);
  assert.match(tooltipText(cancelled.tooltip), /file edit\/change or Recheck/);
  const discovery = workspaceStatusContent(parseWorkspaceStatus(facts([], { coverage_complete: false,
    discovery_failures: [{ folder_uri: workspace, failure: "Permission denied" }] })));
  assert.match(tooltipText(discovery.tooltip), /workspace: Permission denied.*The model list may be incomplete/);
  const disabled = workspaceStatusContent(parseWorkspaceStatus(facts([], { enabled: false, discovery: "disabled", complete: false, coverage_complete: false })));
  assert.match(tooltipText(disabled.tooltip), /Enable dynare\.workspaceDiagnostics in Settings/);
  assert.doesNotMatch(disabled.tooltip.value, /\| Models \|/);
});

test("default-on folder-only startup uses native coverage and folder tree without opening documents", async () => {
  const env = setup(); const registration = registerWorkspaceStatus(env.service); await flush();
  assert.equal(env.service.starts, 1); assert.equal(env.host.editor, undefined);
  assert.equal(env.host.items[0].id, "dygnosis.workspaceCoverage"); assert.equal(env.host.items[0].name, "Dynare workspace coverage");
  assert.equal(env.host.items[0].command, "dygnosis.workspaceStatus"); assert.match(env.host.items[0].text, /1\/1 checked/);
  assert.match(env.host.items[0].accessibilityInformation.label, /Dynare Workspace/);
  assert.equal(env.host.views[0].id, "dygnosis.workspace");
  assert.equal(rows(env)[0].label, "workspace"); assert.equal(rows(env)[0].contextValue, "dygnosis.workspaceFolder");
  assert.equal(rows(env)[0].children[0].description, "");
  assert.equal(rows(env)[0].children[0].command.command, "vscode.open");
  assert.ok(env.service.queries.every(query => query.args.length === 0));
  await env.host.commands.get("dygnosis.workspaceStatus")(); assert.equal(env.host.executed.at(-1).name, "dygnosis.workspace.focus");
  registration.dispose();
});
test("off and virtual/no-folder windows do not start workspace work", async () => {
  for (const options of [{ settings: { workspaceDiagnostics: false } }, { folders: [] }, { folders: [folder("remote:/workspace")] }]) {
    const env = setup(options); const registration = registerWorkspaceStatus(env.service); await flush();
    assert.equal(env.service.starts, 0); assert.equal(env.service.queries.length, 0); assert.equal(liveWatchers(env).length, 0);
    assert.match(env.host.items[0].text, options.settings ? /off/ : /no folders/); registration.dispose();
  }
});

test("nested model and include rows use basenames, sorted folders and exact open targets", async () => {
  const env = setup({ status: facts([
    root("checked", { root_uri: `${workspace}/models/deep/variant.dyn`, errors: 1 }),
    root("checked", { root_uri: `${workspace}/sibling/main.mod` }), root(),
  ], { include_files: [`${workspace}/models/shared.inc`, `${workspace}/includes/unused.inc`] }) });
  const registration = registerWorkspaceStatus(env.service); await flush();
  const top = rows(env)[0];
  assert.deepEqual(top.children.map(item => item.label), ["includes", "models", "sibling", "main.mod"]);
  const variant = child(child(child(top, "models"), "deep"), "variant.dyn");
  assert.equal(variant.description, "1 error");
  assert.equal(variant.command.arguments[0].toString(), `${workspace}/models/deep/variant.dyn`);
  const include = child(child(top, "includes"), "unused.inc");
  assert.equal(include.description, "Include file");
  assert.equal(include.collapsibleState, vscode.TreeItemCollapsibleState.None);
  assert.equal(include.command.arguments[0].toString(), `${workspace}/includes/unused.inc`);
  assert.match(env.host.items[0].text, /3\/3 checked/);
  registration.dispose();
});

test("collapsed branches survive refresh and removal preserves include-only folders", async () => {
  const uri = `${workspace}/models/main.mod`, include = `${workspace}/models/part.inc`;
  const env = setup({ status: facts([root("checked", { root_uri: uri })], { include_files: [include] }) });
  const registration = registerWorkspaceStatus(env.service); await flush();
  const branch = child(rows(env)[0], "models");
  env.host.collapsed.fire({ element: branch });
  env.service.client.notify(facts([root("checked", { root_uri: uri, errors: 2 })], { include_files: [include] }));
  assert.equal(child(rows(env)[0], "models").id, branch.id);
  assert.equal(child(rows(env)[0], "models").collapsibleState, vscode.TreeItemCollapsibleState.Collapsed);
  env.service.client.notify(facts([], { include_files: [include] }));
  assert.deepEqual(child(rows(env)[0], "models").children.map(item => item.label), ["part.inc"]);
  assert.ok(child(rows(env)[0], "No root .mod or .dyn models"));
  env.host.expanded.fire({ element: child(rows(env)[0], "models") });
  env.service.client.notify(facts([], { include_files: [include] }));
  assert.equal(child(rows(env)[0], "models").collapsibleState, vscode.TreeItemCollapsibleState.Expanded);
  env.service.client.notify(facts([], { include_files: [] }));
  assert.equal(child(rows(env)[0], "models"), undefined);
  registration.dispose();
});

test("overlapping workspace folders own each file once, including trailing folder separators", async () => {
  const env = setup({ folders: [folder(`${workspace}/`), folder(`${workspace}/models`, "nested")],
    status: facts([root(), root("checked", { root_uri: `${workspace}/models/main.mod` })],
      { include_files: [`${workspace}/models/part.inc`] }) });
  const registration = registerWorkspaceStatus(env.service); await flush();
  assert.deepEqual(rows(env)[0].children.map(item => item.label), ["main.mod"]);
  assert.deepEqual(rows(env)[1].children.map(item => item.label), ["main.mod", "part.inc"]);
  assert.equal(rows(env)[1].children[0].command.arguments[0].toString(), `${workspace}/models/main.mod`);
  assert.ok(rows(env).every(row => row.contextValue === "dygnosis.workspaceFolder"));
  registration.dispose();
});

test("include inventory is validated and old engines explain the missing file list", async () => {
  for (const include_files of ["bad", ["https://example.com/file.inc"], [`${workspace}/wrong.txt`], [`${workspace}/a.inc`, `${workspace}/a.inc`]]) {
    assert.throws(() => parseWorkspaceStatus(facts([], { include_files })), /Unsupported workspace status/);
  }
  const env = setup({ status: facts([root("checked", { dependency_candidates: [`${workspace}/missing.inc`] })], { include_files: undefined }) });
  const registration = registerWorkspaceStatus(env.service); await flush();
  assert.match(env.host.views[0].message, /Include files are not listed by this engine/);
  assert.deepEqual(rows(env)[0].children.map(item => item.label), ["main.mod"]);
  registration.dispose();
});
test("failed startup is unavailable instead of indefinitely starting", async () => {
  const env = setup(); env.service.ensureStarted = async () => {};
  const registration = registerWorkspaceStatus(env.service); await flush();
  assert.match(env.host.items[0].text, /unavailable/); assert.match(tooltipText(env.host.items[0].tooltip), /Restart.*Output/);
  registration.dispose();
});
test("unsupported engine stays visible with recovery and sends no workspace protocol messages", async () => {
  const env = setup({ client: connection(initializeResult({ schema_version: 99 })) });
  const registration = registerWorkspaceStatus(env.service); await flush();
  assert.equal(env.service.queries.length, 0); assert.equal(env.service.client.sent.length, 0); assert.equal(liveWatchers(env).length, 0);
  assert.match(tooltipText(env.host.items[0].tooltip), /bundled binary.*dynare.serverPath/); registration.dispose();
});
test("folder discovery failure cannot make another folder's successful roots look fully covered", async () => {
  const env = setup({ folders: [folder(), folder(other, "other")], status: facts([root("checked", { errors: 2 })],
    { coverage_complete: false, discovery_failures: [{ folder_uri: other, failure: "Permission denied" }] }) });
  const registration = registerWorkspaceStatus(env.service); await flush();
  assert.equal(env.host.items[0].text, "$(warning) Dynare Workspace: 1/1 checked"); assert.match(env.host.views[0].message, /discovery failed/);
  assert.equal(rows(env).length, 2); assert.equal(rows(env)[0].children[0].description, "2 errors");
  assert.equal(rows(env)[1].children[0].label, "Discovery failed"); assert.equal(rows(env)[1].children[0].tooltip, "Permission denied");
  registration.dispose();
});

test("workspace outcomes use the toolbar Help instead of an extra tree row", async () => {
  const states = [facts([]), facts([root("excluded")]), facts([root("incomplete")]), facts([root("failed")]),
    facts([], { coverage_complete: false, discovery_failures: [{ folder_uri: workspace, failure: "Permission denied" }] })];
  for (const status of states) {
    const env = setup({ status }), registration = registerWorkspaceStatus(env.service); await flush();
    const help = env.host.views[0].options.treeDataProvider.getChildren().find(row => row.id === "help");
    assert.equal(help, undefined);
    if (status.counts.incomplete || status.counts.failed) assert.equal(env.host.views[0].message, undefined);
    registration.dispose();
  }
});
test("check detail rows expose causes and retain their collapse state", async () => {
  // Guards losing the readable cause or keyboard action and collapsing it on refresh.
  const configurationName = "Low persistence with separate productivity assumptions for households and firms";
  const configurationLabel = `${configurationName.slice(0, 70)}…`;
  const entries = [root("incomplete", { reason: { message: "Cannot open missing.inc\nSearched the model folder", location: null } }),
    root("failed", { root_uri: workspace + "/failed.mod", revision: null, reason: { message: "Could not read model", location: null } }),
    root("checked", { root_uri: workspace + "/configured.mod", errors: 1, warnings: 2,
      analysis: { source: false, preview: false, name: configurationName, label: configurationLabel } }),
    root("checked", { root_uri: workspace + "/preview.mod", warnings: 75,
      analysis: { source: false, preview: true, name: "Macro inputs", label: "Flag=true" } })];
  const env = setup({ status: facts(entries) }); const registration = registerWorkspaceStatus(env.service); await flush();
  const model = child(rows(env)[0], "main.mod"), reason = model.children[0];
  assert.equal(model.command.command, "vscode.open"); assert.equal(model.collapsibleState, vscode.TreeItemCollapsibleState.Expanded);
  assert.equal(reason.label, "Cannot open missing.inc"); assert.equal(reason.tooltip, entries[0].reason.message);
  assert.match(reason.accessibilityInformation.label, /main.mod.*Cannot open missing.inc/);
  assert.equal(reason.command.command, "dygnosis.openWorkspaceCheckDetails");
  await env.host.commands.get(reason.command.command)(...reason.command.arguments);
  assert.match(env.host.notifications.at(-1), /Cannot open missing.inc.*\n[\s\S]*location is unavailable/);
  assert.deepEqual(env.host.notificationOptions.at(-1), ["Recheck workspace"]);
  const failed = child(rows(env)[0], "failed.mod").children[0];
  assert.equal(failed.label, entries[1].reason.message);
  await env.host.commands.get(failed.command.command)(...failed.command.arguments);
  assert.equal(env.host.notifications.at(-1), entries[1].reason.message);
  assert.deepEqual(env.host.notificationOptions.at(-1), [], "a read failure shows a non-modal message");
  // A clipped configuration must leave the counts first and the full name in the hover.
  const configured = child(rows(env)[0], "configured.mod");
  assert.equal(configured.description, `1 error · 2 warnings · ${configurationLabel}`);
  assert.ok(configured.tooltip.endsWith(configurationName));
  const preview = child(rows(env)[0], "preview.mod");
  assert.equal(preview.description, "75 warnings · Flag=true");
  assert.ok(preview.tooltip.endsWith("Flag=true"));
  env.host.collapsed.fire({ element: model }); env.service.client.notify(facts(entries, { pass_revision: 2 }));
  assert.equal(child(rows(env)[0], "main.mod").collapsibleState, vscode.TreeItemCollapsibleState.Collapsed);
  registration.dispose();
});

test("a workspace reason opens only its verified written range", async () => {
  // Guards opening a stale row, a shifted directive, or a deleted file still loaded in the editor.
  const source = '// Calibration\n@#include "missing.inc"\n';
  const location = { uri: `${workspace}/blocks/calibration.inc`,
    range: { start: { line: 1, character: 0 }, end: { line: 1, character: 23 } } };
  const entry = root("incomplete", { reason: { message: "Could not open missing.inc.", location } });
  const env = setup({ client: connection(), status: facts([entry]) });
  const execute = env.service.execute, proofs = [], opened = [];
  const proof = { status: "ready", location, text_sha256: createHash("sha256").update(source).digest("hex") };
  env.service.execute = async (command, args, token) => {
    if (command !== capability.check_location_command) return execute(command, args, token);
    proofs.push(args);
    return proof;
  };
  const target = { ...document(location.uri), getText: () => source.replaceAll("\n", "\r\n") };
  env.service.openLocation = async (place, rootUri, guard, options) => {
    assert.equal(rootUri, undefined, "the jump keeps the user's explicit model context");
    assert.deepEqual(options, { viewColumn: vscode.window.tabGroups.activeTabGroup.viewColumn, preview: false });
    const result = await guard(target);
    if (result.isCurrent()) opened.push(place);
  };
  const registration = registerWorkspaceStatus(env.service);
  try {
    await flush();
    const row = child(rows(env)[0], "main.mod").children[0];
    const click = () => env.host.commands.get(row.command.command)(...row.command.arguments);
    const accepted = [];
    for (const ending of ["\n", "\r\n", "\r"]) {
      target.getText = () => source.replaceAll("\n", ending);
      await click();
      accepted.push(location);
      assert.deepEqual(proofs.at(-1), [{ root_uri: entry.root_uri, revision: entry.revision }]);
      assert.deepEqual(opened, accepted);
      assert.deepEqual(env.host.notifications, []);
    }

    // A moved directive and a same-length edit must both invalidate the
    // text proof, including when only the comment or final line changed.
    const unchanged = target.getText;
    for (const changed of ["\n" + source, source.replace("missing", "another"),
      source.replace("Calibration", "calibration"), source + "// λ 🚀"]) {
      target.getText = () => changed;
      const notices = env.host.notifications.length;
      await click();
      assert.equal(env.host.notifications.length, notices + 1);
      assert.match(env.host.notifications.at(-1), /Could not open missing.inc\.[\s\S]*written source changed/);
      assert.deepEqual(env.host.notificationOptions.at(-1), ["Recheck workspace"]);
      assert.deepEqual(opened, accepted);
    }

    target.getText = unchanged;
    env.host.missing = location.uri;
    env.host.notificationChoice = "Recheck workspace";
    await click();
    assert.match(env.host.notifications.at(-1), /Could not open missing.inc\.[\s\S]*File not found/);
    assert.equal(env.host.executed.at(-1).name, "dygnosis.recheckWorkspace");
    env.host.notificationChoice = undefined;

    env.host.missing = undefined;
    env.host.beforeStat = async () => { env.host.viewColumn = 3; };
    await click();
    assert.match(env.host.notifications.at(-1), /The active editor group changed/);
    assert.deepEqual(env.host.notificationOptions.at(-1), []);

    env.host.viewColumn = 2;
    const started = deferred(), blocked = deferred();
    env.host.beforeStat = () => { started.resolve(); return blocked.promise; };
    const opening = click();
    await started.promise;
    env.service.client.notify(facts([root("checked", { revision: "model-input-2" })], { pass_revision: 2 }));
    blocked.resolve();
    await opening;
    assert.match(env.host.notifications.at(-1), /Could not open missing.inc\.[\s\S]*check result changed/);

    const priorProofs = proofs.length;
    await click();
    assert.match(env.host.notifications.at(-1), /Could not open missing.inc\.[\s\S]*check result changed/);
    assert.equal(proofs.length, priorProofs, "a stale row never requests a new location");
    assert.deepEqual(opened, accepted, "unavailable targets never reveal an editor range");
  } finally { registration.dispose(); }
});

test("not fully checked filter reveals affected paths and restores full-tree collapse choices", async () => {
  // Guards hiding affected models beneath collapsed folders or mixing queued/diagnostic-error models into the filter.
  const entries = [root("incomplete", { root_uri: `${workspace}/models/deep/partial.mod` }),
    root("failed", { root_uri: `${other}/broken.dyn`, reason: { message: "Could not read model", location: null } }),
    root("checked", { root_uri: `${workspace}/checked.mod`, errors: 2 }),
    ...["pending", "checking", "excluded"].map(state => root(state, { root_uri: `${workspace}/${state}.mod` }))];
  const env = setup({ folders: [folder(), folder(other, "other"), folder("file:///C:/empty", "empty")],
    status: facts(entries, { include_files: [`${workspace}/models/part.inc`] }) });
  const registration = registerWorkspaceStatus(env.service); await flush();
  const branch = child(rows(env)[0], "models");
  env.host.collapsed.fire({ element: rows(env)[0] }); env.host.collapsed.fire({ element: branch });
  const queries = env.service.queries.length;
  assert.equal(env.host.views[0].description, "1/5 checked");
  assert.equal(env.host.views[0].message, undefined);
  await env.host.commands.get("dygnosis.showNotFullyCheckedModels")();
  assert.deepEqual(rows(env).map(row => row.label), ["workspace", "other"]);
  const top = rows(env)[0], models = child(top, "models"), deep = child(models, "deep");
  assert.deepEqual(top.children.map(row => row.label), ["models"]);
  assert.deepEqual(models.children.map(row => row.label), ["deep"]);
  assert.deepEqual(deep.children.map(row => row.label), ["partial.mod"]);
  for (const row of [top, models, deep]) assert.equal(row.collapsibleState, vscode.TreeItemCollapsibleState.Expanded);
  assert.equal(deep.children[0].command.arguments[0].toString(), entries[0].root_uri);
  const failed = rows(env)[1].children[0];
  assert.equal(failed.label, "broken.dyn"); assert.match(failed.tooltip, /Could not read model/);
  assert.match(failed.accessibilityInformation.label, /Could not read model/);
  assert.equal(env.host.views[0].description, "1 incomplete · 1 failed");
  assert.equal(env.host.executed.findLast(call => call.name === "setContext").args[1], true);
  await env.host.commands.get("dygnosis.showAllWorkspaceFiles")();
  assert.equal(rows(env)[0].collapsibleState, vscode.TreeItemCollapsibleState.Collapsed);
  assert.equal(child(rows(env)[0], "models").collapsibleState, vscode.TreeItemCollapsibleState.Collapsed);
  assert.ok(child(child(rows(env)[0], "models"), "part.inc"));
  assert.ok(child(rows(env)[0], "checked.mod")); assert.equal(rows(env).length, 3);
  assert.equal(env.host.executed.findLast(call => call.name === "setContext").args[1], false);
  assert.equal(env.service.queries.length, queries, "filtering uses the existing status without running checks");
  registration.dispose();
});

test("filtered results follow current status and retain unreadable-folder failures", async () => {
  // Guards stale affected files after a successful recheck and silently hiding failed folder discovery.
  const env = setup({ status: facts([root("incomplete")]) });
  const registration = registerWorkspaceStatus(env.service); await flush();
  await env.host.commands.get("dygnosis.showNotFullyCheckedModels")();
  env.service.client.notify(facts([root()]));
  assert.deepEqual(rows(env), []);
  assert.equal(env.host.views[0].description, "0 affected");
  assert.equal(env.host.views[0].message, "No incomplete or failed checks.");
  assert.match(env.host.items[0].text, /1\/1 checked/);
  env.service.client.notify(facts([], { coverage_complete: false,
    discovery_failures: [{ folder_uri: workspace, failure: "Permission denied" }] }));
  assert.equal(rows(env)[0].children[0].label, "Discovery failed");
  assert.equal(rows(env)[0].children[0].tooltip, "Permission denied");
  assert.match(env.host.views[0].message, /folder discovery failed/);
  env.service.client.notify(facts([root("failed", { root_uri: `${workspace}/new.dyn`, reason: { message: "Read failed", location: null } })]));
  assert.equal(rows(env)[0].children[0].label, "new.dyn");
  assert.equal(env.host.views[0].description, "1 failed");
  registration.dispose();
});

test("replacing a saved preview model keeps the workspace tree during refresh", async t => {
  // Opening another model can close its previous preview tab; the close event must not erase the browsed tree.
  const env = setup({ status: facts([root("incomplete", { root_uri: `${workspace}/models/partial.mod` })]) });
  const registration = registerWorkspaceStatus(env.service); t.after(() => registration.dispose()); await flush();
  await env.host.commands.get("dygnosis.showNotFullyCheckedModels")();
  const previous = rows(env);
  env.host.closed.fire(document(`${workspace}/previous.mod`));
  assert.deepEqual(rows(env), previous, "the last tree stays visible while the next status is pending");
});

test("a filtered affected model stays visible while its replacement check is pending", async t => {
  // Guards opening an affected model removing it from the filtered list before its new result arrives.
  const env = setup({ status: facts([root("incomplete")]) });
  const registration = registerWorkspaceStatus(env.service); t.after(() => registration.dispose()); await flush();
  await env.host.commands.get("dygnosis.showNotFullyCheckedModels")();
  env.service.client.notify(facts([root("pending")], { pass_revision: 2 }));
  assert.equal(rows(env)[0]?.children[0]?.label, "main.mod");
  assert.equal(rows(env)[0].children[0].description, "Pending");
  assert.equal(env.host.views[0].message, undefined);
  env.service.client.notify(facts([root("checking")], { pass_revision: 2 }));
  assert.equal(rows(env)[0].children[0].description, "Checking");
  env.service.client.notify(facts([root("checked")], { pass_revision: 2 }));
  assert.deepEqual(rows(env), [], "a completed successful check removes the model from the affected list");
});

test("only the chosen owner is sent for priority, including include roots, null and untitled", async () => {
  const doc = document(`${workspace}/fragment.inc`), env = setup({ editor: { document: doc } });
  const registration = registerWorkspaceStatus(env.service); await flush();
  assert.deepEqual(env.service.client.sent.find(sent => sent.name === capability.active_model_notification).params, { root_uri: null });
  env.service.chosenRootForDocument = () => uri(`${other}/owner.mod`); env.changed.fire(); await flush();
  assert.deepEqual(env.service.client.sent.at(-1).params, { root_uri: `${other}/owner.mod` });
  const count = env.service.client.sent.length; env.changed.fire(); assert.equal(env.service.client.sent.length, count);
  env.host.editor = undefined; env.host.active.fire(); assert.deepEqual(env.service.client.sent.at(-1).params, { root_uri: null });
  env.host.editor = { document: document("untitled:/scratch.mod") }; env.service.chosenRootForDocument = current => current.uri;
  env.host.active.fire(); assert.deepEqual(env.service.client.sent.at(-1).params, { root_uri: "untitled:/scratch.mod" });
  registration.dispose();
});
test("restored model facts signal chosen priority without workspace queries, broad invalidation or stale owner guesses", async () => {
  const child = document(`${workspace}/shared.inc`), env = setup({ editor: { document: child } });
  let chosen;
  env.service.chosenRootForDocument = () => chosen;
  const registration = registerWorkspaceStatus(env.service); await flush();
  const beforeQueries = env.service.queries.length, beforeUpdates = env.service.client.sent.length;
  chosen = uri(`${other}/owner.mod`);
  env.updated.fire({ client_instance: env.service.currentInstance, root_uri: chosen.toString() });
  assert.equal(env.service.queries.length, beforeQueries);
  assert.equal(env.service.client.sent.length, beforeUpdates + 1);
  assert.deepEqual(env.service.client.sent.at(-1).params, { root_uri: `${other}/owner.mod` });
  env.updated.fire({ client_instance: env.service.currentInstance, root_uri: `${workspace}/obsolete-owner.mod` });
  assert.equal(env.service.client.sent.length, beforeUpdates + 1, "proof event payload cannot choose its own root");
  chosen = undefined; env.changed.fire(); assert.deepEqual(env.service.client.sent.at(-1).params, { root_uri: null });
  chosen = uri(`${other}/owner.mod`); const afterInvalidation = env.service.client.sent.length;
  env.updated.fire({ client_instance: env.service.currentInstance - 1, root_uri: chosen.toString() });
  assert.equal(env.service.client.sent.length, afterInvalidation, "an old-instance restoration event is ignored");
  env.updated.fire({ client_instance: env.service.currentInstance, root_uri: chosen.toString() });
  assert.deepEqual(env.service.client.sent.at(-1).params, { root_uri: chosen.toString() });
  assert.equal(env.service.queries.length, beforeQueries); registration.dispose(); assert.equal(env.updated.listeners.size, 0);
});
test("metadata-only editor events preserve workspace coverage without querying or advancing the pass", async () => {
  const env = setup(), registration = registerWorkspaceStatus(env.service); await flush();
  const before = env.service.queries.length; env.host.edited.fire({ document: document(), contentChanges: [] });
  assert.match(env.host.items[0].text, /1\/1 checked/); await flush(); assert.equal(env.service.queries.length, before); registration.dispose();
});
test("exact arbitrary-extension, missing and companion candidate watches treat glob characters literally", async () => {
  const candidates = [`${other}/part%5B1%5D%7Bcopy%7D.data`, `${other}/missing.noext`, `${other}/main_steadystate.m`];
  const env = setup({ status: facts([root("checked", { dependency_candidates: candidates })]) });
  const registration = registerWorkspaceStatus(env.service); await flush();
  const watcher = liveWatchers(env, "*")[0]; assert.equal(liveWatchers(env, "*").length, 1);
  assert.equal(watcher.pattern.baseUri.fsPath, path.dirname(uri(candidates[0]).fsPath)); assert.equal(watcher.pattern.pattern, "*");
  const before = env.service.client.sent.length; watcher.changed.fire(uri(`${other}/part1copy.data`)); await flush();
  assert.equal(env.service.client.sent.length, before);
  env.service.status = facts([root("checked", { dependency_candidates: candidates })], { pass_revision: 2 });
  watcher.created.fire(uri(candidates[0])); watcher.deleted.fire(uri(candidates[1])); watcher.changed.fire(uri(candidates[2])); await flush();
  const events = env.service.client.sent.filter(sent => sent.name === "workspace/didChangeWatchedFiles");
  assert.deepEqual(events.map(event => event.params.changes[0].type), [1, 3, 2]);
  assert.deepEqual(events.map(event => event.params.changes[0].uri), candidates);
  env.service.client.notify(facts([root("excluded")], { pass_revision: 2 })); assert.equal(liveWatchers(env, "*").length, 0);
  registration.dispose();
});
test("unchanged dependency directories reuse watchers while candidate sets update", async () => {
  const first = `${other}/a.inc`, second = `${other}/b.any`, env = setup({ status: facts([root("checked", { dependency_candidates: [first] })]) });
  const registration = registerWorkspaceStatus(env.service); await flush();
  const watcher = liveWatchers(env, "*")[0];
  env.service.client.notify(facts([root("checked", { dependency_candidates: [second] })]));
  assert.equal(liveWatchers(env, "*")[0], watcher); assert.equal(watcher.disposed, false);
  const before = env.service.client.sent.length; watcher.changed.fire(uri(first)); await flush(); assert.equal(env.service.client.sent.length, before);
  watcher.created.fire(uri(second)); await flush(); assert.equal(env.service.client.sent.at(-1).params.changes[0].uri, second);
  registration.dispose();
});
test("a newly reported dependency is watched before the next full Workspace snapshot", async () => {
  const dependencyNotification = "dynare/workspaceDependenciesChanged";
  const client = connection(initializeResult({ dependency_notification: dependencyNotification }));
  const env = setup({ client, status: facts([root("pending")], { pass_revision: 2 }) });
  const registration = registerWorkspaceStatus(env.service); await flush();
  const updates = client.subscriptions.get(dependencyNotification);
  const next = `${other}/new.data`;
  const update = { pass_revision: 2, root_uri: root().root_uri, dependency_candidates: [next] };
  updates.fire({ ...update, pass_revision: 1 });
  assert.equal(liveWatchers(env, "*").length, 0);
  let finishRefresh;
  const execute = env.service.execute;
  env.service.execute = () => new Promise(resolve => { finishRefresh = resolve; });
  env.host.edited.fire({ document: document(), contentChanges: [{ text: "x" }] });
  await new Promise(resolve => setTimeout(resolve, 100));
  assert.ok(finishRefresh, "the older full status request is in flight");
  const requests = env.service.queries.length;
  updates.fire(update);
  assert.equal(env.service.queries.length, requests, "a dependency update does not refresh the whole view");
  finishRefresh(env.service.status); await flush();
  const watcher = liveWatchers(env, "*")[0];
  assert.ok(watcher, "an older full response cannot remove the new watch");
  env.service.execute = execute;
  watcher.created.fire(uri(next)); await flush();
  assert.ok(client.sent.some(message => message.name === "workspace/didChangeWatchedFiles" && message.params.changes[0].uri === next));
  client.notify(facts([root("excluded")], { pass_revision: 2 }));
  assert.equal(watcher.disposed, true);
  registration.dispose();
  assert.equal(updates.listeners.size, 0);
});
test("a buffered terminal Workspace snapshot reconciles the dependency watches", async () => {
  // The last full snapshot already accounts for the earlier delta. A slow
  // command reply must not keep a retired watch after the pass completes.
  const dependencyNotification = "dynare/workspaceDependenciesChanged";
  const client = connection(initializeResult({ dependency_notification: dependencyNotification }));
  const old = `${other}/retired/body.data`, next = `${other}/current/body.data`;
  const env = setup({ client, status: facts([root("checked", { dependency_candidates: [old] })]) });
  const registration = registerWorkspaceStatus(env.service);
  try {
    await flush();
    const retired = liveWatchers(env, "*")[0];
    assert.ok(retired);
    const reply = deferred();
    env.service.execute = () => reply.promise;
    const command = env.host.commands.get("dygnosis.recheckWorkspace")();
    await flush();
    client.subscriptions.get(dependencyNotification).fire({
      pass_revision: 2, root_uri: root().root_uri, dependency_candidates: [next],
    });
    assert.equal(liveWatchers(env, "*").length, 2);
    client.notify(facts([root("checked", { dependency_candidates: [next] })], { pass_revision: 2 }));
    reply.resolve(facts([root("pending")], { pass_revision: 2 }));
    await command;
    assert.equal(retired.disposed, true);
    assert.equal(liveWatchers(env, "*").length, 1);
  } finally { registration.dispose(); }
});
test("root creation and deletion are watched per folder; removed folders and exclusions clear watchers", async () => {
  const env = setup({ folders: [folder(), folder(other, "other")] }); const registration = registerWorkspaceStatus(env.service); await flush();
  assert.equal(liveWatchers(env, "**/*.{[mM][oO][dD],[dD][yY][nN],[iI][nN][cC]}").length, 2);
  const removed = liveWatchers(env, "**/*.{[mM][oO][dD],[dD][yY][nN],[iI][nN][cC]}")[1]; env.host.folders = [folder()];
  env.service.status = facts([], { pass_revision: 2 }); env.host.folderChanged.fire(); await flush();
  assert.equal(removed.disposed, true); assert.equal(rows(env).length, 1);
  const watcher = liveWatchers(env, "**/*.{[mM][oO][dD],[dD][yY][nN],[iI][nN][cC]}")[0]; watcher.created.fire(uri(`${workspace}/new.mod`)); watcher.deleted.fire(uri(`${workspace}/old.mod`)); await flush();
  assert.deepEqual(env.service.client.sent.filter(value => value.name === "workspace/didChangeWatchedFiles").map(value => value.params.changes[0].type), [1, 3]);
  registration.dispose();
});
test("newer notifications and passes reject obsolete query responses", async () => {
  const pending = deferred(), env = setup({ client: connection() }); env.service.execute = async () => pending.promise;
  const registration = registerWorkspaceStatus(env.service); await flush();
  env.service.client.notify(facts([root("checked", { errors: 4 })], { pass_revision: 3 }));
  pending.resolve(facts([root("pending")], { pass_revision: 1 })); await flush();
  assert.match(env.host.items[0].text, /1\/1 checked/);
  assert.equal(rows(env)[0].children[0].description, "4 errors");
  env.service.client.notify(facts([root("pending")], { pass_revision: 2 }));
  assert.equal(rows(env)[0].children[0].description, "4 errors");
  registration.dispose();
});
for (const action of ["edit", "Recheck", "settings"]) {
  test(`${action} retains a same-pass completed notification received before its delayed pending reply`, async () => {
    const env = setup(), registration = registerWorkspaceStatus(env.service); await flush();
    const pending = deferred(); env.service.execute = async () => pending.promise;
    const trigger = async () => {
      if (action === "edit") { env.host.edited.fire({ document: document() }); await new Promise(resolve => setTimeout(resolve, 90)); }
      else if (action === "Recheck") env.host.commands.get("dygnosis.recheckWorkspace")();
      else env.configure("workspaceExcludePaths", ["generated/**"]);
      await flush();
    };
    await trigger();
    env.service.client.notify(facts([root("checked", { errors: 4 })], { pass_revision: 2 }));
    pending.resolve(facts([root("pending")], { pass_revision: 2 })); await flush();
    assert.match(env.host.items[0].text, /1\/1 checked/);
    assert.equal(rows(env)[0].children[0].description, "4 errors");
    assert.doesNotMatch(env.host.items[0].text, /0\/1 finished/);
    const later = deferred(); env.service.execute = async () => later.promise; await trigger();
    env.service.client.notify(facts([root("checked", { errors: 99 })], { pass_revision: 2 }));
    later.resolve(facts([root("pending")], { pass_revision: 3 })); await flush();
    assert.match(env.host.items[0].text, /0\/1 finished/);
    assert.equal(rows(env)[0].children[0].description, "Pending");
    registration.dispose();
  });
}
test("refresh discards pre-action passes and superseded-epoch notification buffers", async () => {
  const env = setup(), registration = registerWorkspaceStatus(env.service); await flush();
  const first = deferred(), second = deferred(); env.service.execute = async () => first.promise;
  env.host.commands.get("dygnosis.recheckWorkspace")(); await flush();
  env.service.client.notify(facts([root("checked", { errors: 99 })], { pass_revision: 1 }));
  env.service.client.notify(facts([root("checked", { errors: 4 })], { pass_revision: 2 }));
  env.service.execute = async () => second.promise; env.configure("workspaceExcludePaths", ["generated/**"]); await flush();
  first.resolve(facts([root("pending")], { pass_revision: 2 }));
  second.resolve(facts([root("pending")], { pass_revision: 3 })); await flush();
  assert.match(env.host.items[0].text, /0\/1 finished/);
  assert.equal(rows(env)[0].children[0].description, "Pending"); registration.dispose();
});
test("an acknowledged later pass supersedes an earlier buffered completion", async () => {
  const env = setup(), registration = registerWorkspaceStatus(env.service); await flush();
  const pending = deferred(); env.service.execute = async () => pending.promise;
  env.host.commands.get("dygnosis.recheckWorkspace")(); await flush();
  env.service.client.notify(facts([root("checked", { errors: 99 })], { pass_revision: 2 }));
  pending.resolve(facts([root("pending")], { pass_revision: 3 })); await flush();
  assert.match(env.host.items[0].text, /0\/1 finished/);
  assert.equal(rows(env)[0].children[0].description, "Pending"); registration.dispose();
});
test("a buffered old-instance completion cannot replace a restarted instance's status", async () => {
  const env = setup(), registration = registerWorkspaceStatus(env.service); await flush();
  const oldClient = env.service.client, pending = deferred(); env.service.execute = async () => pending.promise;
  env.host.commands.get("dygnosis.recheckWorkspace")(); await flush();
  oldClient.notify(facts([root("checked", { errors: 99 })], { pass_revision: 2 }));
  env.service.client = connection(); ++env.service.currentInstance; env.service.execute = async () => facts([], { pass_revision: 0 }); env.changed.fire(); await flush();
  pending.resolve(facts([root("pending")], { pass_revision: 2 })); await flush();
  assert.match(env.host.items[0].text, /no root models/);
  assert.equal(rows(env)[0].children[0].label, "No root .mod or .dyn models"); registration.dispose();
});
test("cancel reply defeats a same-pass pre-cancel notification while retaining a newer cancelled report", async () => {
  for (const newerCancelled of [false, true]) {
    const env = setup(), registration = registerWorkspaceStatus(env.service); await flush();
    const pending = deferred(); env.service.execute = async () => pending.promise;
    env.host.commands.get("dygnosis.cancelWorkspace")(); await flush();
    env.service.client.notify(facts([root("checked", { errors: newerCancelled ? 4 : 99 })],
      newerCancelled ? { cancelled: true, complete: false, coverage_complete: false } : {}));
    if (newerCancelled) env.service.client.notify(facts([root("checked", { errors: 99 })]));
    pending.resolve(facts([root("pending")], { cancelled: true })); await flush();
    assert.match(env.host.items[0].text, /cancelled/);
    assert.equal(rows(env)[0].children[0].description, newerCancelled ? "4 errors" : "Pending");
    registration.dispose();
  }
});
test("folder and settings changes reject replies captured under old inputs and clear contributions immediately", async () => {
  for (const change of ["folder", "settings"]) {
    const env = setup({ client: connection() }), first = deferred(), second = deferred();
    env.service.execute = async () => first.promise;
    const registration = registerWorkspaceStatus(env.service); await flush();
    env.service.execute = async () => second.promise;
    if (change === "folder") { env.host.folders = [folder(other, "other")]; env.host.folderChanged.fire(); }
    else { env.configure("workspaceExcludePaths", ["generated/**"]); }
    assert.equal(rows(env).length, 0); await flush();
    first.resolve(facts([root("checked", { errors: 99 })])); await flush(); assert.equal(rows(env).length, 0);
    second.resolve(facts([root("checked", { root_uri: `${env.host.folders[0].uri.toString()}/main.mod`, errors: 2 })], { pass_revision: 2 })); await flush();
    assert.match(env.host.items[0].text, /1\/1 checked/);
    assert.equal(rows(env)[0].children[0].description, "2 errors"); registration.dispose();
  }
});
test("disabling queued work clears the workspace contribution and cannot be undone by a late enabled reply", async () => {
  const env = setup(), pending = deferred(); const registration = registerWorkspaceStatus(env.service); await flush();
  env.service.execute = async () => pending.promise; env.host.commands.get("dygnosis.recheckWorkspace")(); await flush();
  env.configure("workspaceDiagnostics", false); assert.match(env.host.items[0].text, /off/); assert.equal(rows(env).length, 0);
  assert.equal(liveWatchers(env).length, 0);
  pending.resolve(facts([root("checked", { errors: 99 })], { pass_revision: 2 })); await flush();
  assert.match(env.host.items[0].text, /off/); assert.equal(rows(env).length, 0); registration.dispose();
});
test("server replacement drops old subscriptions, watchers and responses, then queries the new instance", async () => {
  const first = connection(), pending = deferred(), env = setup({ client: first }); env.service.execute = async () => pending.promise;
  const registration = registerWorkspaceStatus(env.service); await flush();
  const second = connection(); env.service.client = second; ++env.service.currentInstance; env.service.execute = async () => facts([], { pass_revision: 0 }); env.changed.fire(); await flush();
  assert.equal(first.subscriptions.get(capability.status_notification).listeners.size, 0);
  assert.equal(liveWatchers(env, "**/*.{[mM][oO][dD],[dD][yY][nN],[iI][nN][cC]}").length, 1); assert.match(env.host.items[0].text, /no root models/);
  pending.resolve(facts([root("checked", { errors: 99 })])); first.notify(facts([root("checked", { errors: 99 })])); await flush();
  assert.match(env.host.items[0].text, /no root models/);
  assert.equal(rows(env)[0].children[0].label, "No root .mod or .dyn models");
  assert.ok(second.sent.some(value => value.name === capability.active_model_notification));
  second.running = false; env.changed.fire(); assert.equal(second.subscriptions.get(capability.status_notification).listeners.size, 0); assert.equal(liveWatchers(env).length, 0);
  registration.dispose();
});
test("Recheck and Cancel use advertised commands and preserve their different lifetimes", async () => {
  const env = setup(); const registration = registerWorkspaceStatus(env.service); await flush();
  env.service.status = facts([root("pending")], { pass_revision: 2 }); env.host.commands.get("dygnosis.recheckWorkspace")(); await flush();
  assert.equal(env.service.queries.at(-1).command, capability.recheck_command); assert.match(env.host.items[0].text, /0\/1 finished/);
  env.service.status = facts([root("pending")], { pass_revision: 2, cancelled: true }); env.host.commands.get("dygnosis.cancelWorkspace")(); await flush();
  assert.equal(env.service.queries.at(-1).command, capability.cancel_command); assert.match(env.host.items[0].text, /cancelled/);
  assert.equal(env.host.settings.workspaceDiagnostics, undefined); assert.match(tooltipText(env.host.items[0].tooltip), /file edit\/change or Recheck/);
  env.service.client.notify(facts([root()], { pass_revision: 3 })); assert.match(env.host.items[0].text, /1\/1 checked/);
  registration.dispose();
});

// Guards explicit actions dropping their promise or retaining stale rows after a failed request/startup.
test("Recheck and Cancel wait for failure, clear retained rows and show the cause once", async () => {
  for (const command of ["dygnosis.recheckWorkspace", "dygnosis.cancelWorkspace"]) {
    for (const stage of ["execute", "ensureStarted"]) {
      const env = setup({ status: facts([root("incomplete")]) }), registration = registerWorkspaceStatus(env.service); await flush();
      await env.host.commands.get("dygnosis.showNotFullyCheckedModels")();
      assert.equal(rows(env)[0].children[0].label, "main.mod");
      const pending = deferred(); env.service[stage] = () => pending.promise;
      let finished = false; const action = env.host.commands.get(command)().then(() => { finished = true; }); await flush();
      assert.equal(finished, false); pending.reject(new Error("engine request failed")); await action;
      assert.deepEqual(env.host.notifications, ["engine request failed"]);
      assert.match(env.host.items[0].text, /unavailable/); assert.match(env.host.views[0].message, /engine request failed/);
      assert.equal(rows(env).length, 0);
      await env.host.commands.get("dygnosis.showAllWorkspaceFiles")(); assert.equal(rows(env).length, 0);
      assert.match(env.host.items[0].text, /unavailable/); assert.match(env.host.views[0].message, /engine request failed/);
      registration.dispose();
    }
  }
});

// Guards automatic startup failure retaining stale rows or leaking a rejection into a notification.
test("a background workspace startup failure clears retained rows and logs without notifying", async () => {
  const env = setup({ status: facts([root("incomplete")]) }), registration = registerWorkspaceStatus(env.service); await flush();
  await env.host.commands.get("dygnosis.showNotFullyCheckedModels")(); assert.equal(rows(env)[0].children[0].label, "main.mod");
  env.service.ensureStarted = async () => { throw new Error("startup failed"); };
  env.host.edited.fire({ document: document() }); await new Promise(resolve => setTimeout(resolve, 90)); await flush();
  assert.ok(env.service.logged.some(message => /startup failed/.test(message))); assert.deepEqual(env.host.notifications, []);
  assert.match(env.host.items[0].text, /unavailable/); assert.match(env.host.views[0].message, /startup failed/);
  assert.equal(rows(env).length, 0);
  await env.host.commands.get("dygnosis.showAllWorkspaceFiles")(); assert.equal(rows(env).length, 0);
  assert.match(env.host.items[0].text, /unavailable/); assert.match(env.host.views[0].message, /startup failed/); registration.dispose();
});
test("rapid overlay edits coalesce a status query and close refreshes saved coverage", async () => {
  const env = setup(), registration = registerWorkspaceStatus(env.service); await flush();
  const doc = document(), before = env.service.queries.length;
  const untitled = document("untitled:Untitled-1"), savedStatus = env.host.items[0].text;
  env.host.edited.fire({ document: untitled });
  env.host.closed.fire(untitled);
  assert.equal(env.host.items[0].text, savedStatus, "untitled model edits and close keep saved coverage current");
  env.service.status = facts([root("pending")], { pass_revision: 2 });
  for (let index = 0; index < 4; ++index) { ++doc.version; env.host.edited.fire({ document: doc }); }
  assert.match(env.host.items[0].text, /updating/); assert.equal(env.service.queries.length, before);
  await new Promise(resolve => setTimeout(resolve, 90)); await flush();
  assert.equal(env.service.queries.length, before + 1); assert.match(env.host.items[0].text, /0\/1 finished/);
  env.service.status = facts([root("checked", { errors: 1 })], { pass_revision: 3 }); doc.isClosed = true; env.host.closed.fire(doc);
  assert.match(env.host.items[0].text, /updating/); await new Promise(resolve => setTimeout(resolve, 90)); await flush();
  assert.match(env.host.items[0].text, /1\/1 checked/);
  assert.equal(rows(env)[0].children[0].description, "1 error"); registration.dispose();
});
test("per-folder exclusion controls write only the chosen resource and reset its override", async () => {
  const env = setup({ folders: [folder(), folder(other, "other")] }); env.host.resources.set(other, { workspaceExcludePaths: ["old/**"] });
  const registration = registerWorkspaceStatus(env.service); await flush();
  env.host.choices.push("other", "add"); env.host.inputValues.push("generated/**"); await env.host.commands.get("dygnosis.configureWorkspaceExclusions")();
  assert.deepEqual(env.host.updates[0].value, ["old/**", "generated/**"]); assert.equal(env.host.updates[0].target, vscode.ConfigurationTarget.WorkspaceFolder);
  assert.equal(env.host.updates[0].resource.toString(), other);
  env.host.choices.push("reset"); await env.host.commands.get("dygnosis.configureWorkspaceExclusions")(rows(env)[1]); assert.equal(env.host.updates[1].value, undefined);
  env.host.choices.push("remove", "old/**"); await env.host.commands.get("dygnosis.configureWorkspaceExclusions")(rows(env)[1]); assert.deepEqual(env.host.updates[2].value, []);
  registration.dispose();
});

test("Ignore this folder adds a scoped subtree once and preserves include entries", async () => {
  const include = `${other}/models/part.inc`;
  const env = setup({ folders: [folder(), folder(other, "other")], status: facts([
    root(), root("checked", { root_uri: `${other}/models/main.dyn` }),
  ], { include_files: [include] }) });
  env.host.resources.set(other, { workspaceExcludePaths: ["existing/**"] });
  const registration = registerWorkspaceStatus(env.service); await flush();
  const subtree = child(rows(env)[1], "models");
  assert.equal(subtree.contextValue, "dygnosis.workspaceDirectory");
  await env.host.commands.get("dygnosis.ignoreWorkspaceFolder")(subtree);
  assert.deepEqual(env.host.updates[0].value, ["existing/**", "models/**"]);
  assert.equal(env.host.updates[0].resource.toString(), other);
  assert.equal(env.host.updates[0].target, vscode.ConfigurationTarget.WorkspaceFolder);
  assert.equal(env.host.picks.length, 0);
  env.host.resources.set(other, { workspaceExcludePaths: env.host.updates[0].value });
  await env.host.commands.get("dygnosis.ignoreWorkspaceFolder")(subtree);
  assert.equal(env.host.updates.length, 1);
  await env.host.commands.get("dygnosis.ignoreWorkspaceFolder")(rows(env)[1]);
  assert.deepEqual(env.host.updates[1].value, ["existing/**", "models/**", "**"]);
  assert.ok(child(child(rows(env)[1], "models"), "part.inc"));
  await env.host.commands.get("dygnosis.ignoreWorkspaceFolder")(child(subtree, "part.inc"));
  assert.match(env.host.notifications.at(-1), /Choose a folder/);
  assert.equal(env.host.updates.length, 2);
  env.host.folders = [folder()];
  await env.host.commands.get("dygnosis.ignoreWorkspaceFolder")(subtree);
  assert.match(env.host.notifications.at(-1), /workspace folder changed/);
  assert.equal(env.host.updates.length, 2);
  registration.dispose();
});

test("Ignore this folder refuses a literal name that the exclusion grammar cannot represent", async () => {
  const env = setup({ status: facts([root("checked", { root_uri: `${workspace}/a%3Fb/main.mod` })]) });
  const registration = registerWorkspaceStatus(env.service); await flush();
  await env.host.commands.get("dygnosis.ignoreWorkspaceFolder")(child(rows(env)[0], "a?b"));
  assert.equal(env.host.updates.length, 0);
  assert.match(env.host.notifications[0], /No exclusion was added/);
  registration.dispose();
});

test("Ignore this folder accepts the plain item payload delivered by the native row action", async () => {
  const env = setup({ status: facts([root("checked", { root_uri: `${workspace}/alpha/main.mod` })]) });
  const registration = registerWorkspaceStatus(env.service); await flush();
  const item = child(rows(env)[0], "alpha");
  const nativePayload = Object.fromEntries(Object.entries(item));
  await env.host.commands.get("dygnosis.ignoreWorkspaceFolder")(nativePayload);
  assert.equal(env.host.updates.length, 1);
  assert.deepEqual(env.host.updates[0].value, ["alpha/**"]);
  assert.equal(env.host.updates[0].resource.toString(), workspace);
  registration.dispose();
});

test("Ignore this folder resolves its owner when workspace snapshots return new folder objects", async () => {
  const env = setup({ status: facts([root("checked", { root_uri: `${workspace}/alpha/main.mod` })]) });
  env.host.freshFolders = true;
  const registration = registerWorkspaceStatus(env.service); await flush();
  await env.host.commands.get("dygnosis.ignoreWorkspaceFolder")(Object.fromEntries(Object.entries(child(rows(env)[0], "alpha"))));
  assert.deepEqual(env.host.updates[0].value, ["alpha/**"]);
  assert.equal(env.host.updates[0].resource.toString(), workspace);
  registration.dispose();
});
test("malformed notification clears stale coverage, and disposal prevents late updates and releases every listener", async () => {
  const env = setup(); const registration = registerWorkspaceStatus(env.service); await flush();
  env.service.client.notify({ ...facts(), schema_version: 9 }); assert.match(env.host.items[0].text, /unavailable/); assert.equal(rows(env).length, 0);
  const pending = deferred(); env.service.execute = async () => pending.promise; env.host.commands.get("dygnosis.recheckWorkspace")(); await flush();
  registration.dispose(); pending.resolve(facts([root("checked", { errors: 99 })])); await flush();
  assert.equal(env.host.items[0].visible, false); assert.equal(env.host.items[0].disposed, true); assert.equal(env.host.views[0].disposed, true);
  assert.equal(liveWatchers(env).length, 0); assert.equal(env.host.commands.size, 0);
  for (const emitter of [env.changed, env.updated, env.host.active, env.host.folderChanged, env.host.configured, env.host.edited, env.host.closed]) assert.equal(emitter.listeners.size, 0);
  assert.equal(env.service.client.subscriptions.get(capability.status_notification).listeners.size, 0);
});
