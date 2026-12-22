const { compiledModule, importedModule } = require("./helpers/extension_modules.cjs");
const assert = require("node:assert/strict");
const test = require("node:test");
const Module = require("node:module");
const { URL } = require("node:url");
const path = require("node:path");
const { minimatch } = require("minimatch");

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
  cancelled = new Emitter();
  token = { isCancellationRequested: false, onCancellationRequested: this.cancelled.event };
  cancel() { if (!this.token.isCancellationRequested) { this.token.isCancellationRequested = true; this.cancelled.fire(); } }
  dispose() { this.disposed = true; this.cancelled.dispose(); }
}
class Range {
  constructor(line, character, endLine = line, endCharacter = character) {
    this.start = { line, character }; this.end = { line: endLine, character: endCharacter };
  }
  isEqual(other) { return JSON.stringify(this) === JSON.stringify(other); }
}
class DocumentSymbol {
  constructor(name, detail, kind, range, selectionRange) {
    Object.assign(this, { name, detail, kind, range, selectionRange, children: [] });
  }
}
function uri(value) {
  const parsed = new URL(value);
  return { scheme: parsed.protocol.slice(0, -1), path: parsed.pathname, fsPath: decodeURIComponent(parsed.pathname),
    query: parsed.search, fragment: parsed.hash, toString: () => value };
}
function doc(value, text = "model;\ny=1;\nend;", version = 1) {
  return { uri: uri(value), text, version, languageId: "dynare", isClosed: false,
    getText() { return this.text; }, get lineCount() { return this.text.split(/\r\n|\r|\n/).length; },
    lineAt(line) { return { text: this.text.split(/\r\n|\r|\n/)[line] }; },
    validateRange(range) { return range; } };
}
function deferred() { let resolve; const promise = new Promise(done => { resolve = done; }); return { promise, resolve }; }
function matches(pattern, value) {
  const relative = typeof pattern === "string" ? value.fsPath.replace(/^\/+/, "") : path.relative(pattern.base.fsPath, value.fsPath).replaceAll("\\", "/");
  return minimatch(relative, typeof pattern === "string" ? pattern : pattern.pattern, { dot: true });
}
const flush = () => new Promise(resolve => setImmediate(resolve));
let host;
class TabInputText { constructor(uri) { this.uri = uri; } }
const vscode = {
  Disposable, EventEmitter: Emitter, CancellationTokenSource, Range, DocumentSymbol, TreeItem: class {}, TabInputText, ViewColumn: { Beside: 2, One: 1 },
  DecorationRangeBehavior: { ClosedClosed: 1 },
  ThemeColor: class ThemeColor { constructor(id) { this.id = id; } },
  MarkdownString: class MarkdownString { constructor(value) { this.value = value; } },
  RelativePattern: class { constructor(base, pattern) { this.base = base; this.pattern = pattern; } },
  Uri: { parse: uri, file: value => uri(`file://${value.startsWith("/") ? "" : "/"}${value.replaceAll("\\", "/")}`),
    from: value => uri(`${value.scheme}:${value.path.split("/").map(encodeURIComponent).join("/")}`) },
  commands: {
    registerCommand: (id, action) => { host.commands.set(id, action); return new Disposable(() => host.commands.delete(id)); },
    executeCommand: async (id, ...args) => {
      if (id === "setContext") { host.contexts.set(args[0], args[1]); return; }
      return host.commands.get(id)?.(...args);
    },
  },
  languages: {
    setTextDocumentLanguage: async (document, language) => { document.languageId = language; return document; },
    registerDocumentSymbolProvider: (selector, provider) => {
      host.outline = { selector, provider }; return new Disposable(() => { host.outline = undefined; });
    },
    registerHoverProvider: (selector, provider) => {
      host.hover = { selector, provider }; return new Disposable(() => { host.hover = undefined; });
    },
  },
  window: {
    get activeTextEditor() { return host.editor; },
    get visibleTextEditors() { return host.visibleEditors ?? (host.editor ? [host.editor] : []); },
    tabGroups: { get all() { return host.tabGroups ?? []; } },
    onDidChangeActiveTextEditor: listener => host.active.event(listener),
    onDidChangeVisibleTextEditors: listener => (host.visible ?? host.active).event(listener),
    onDidChangeTextEditorSelection: listener => host.selection.event(listener),
    showQuickPick: async (items, options) => { host.picks.push({ items, options }); return host.pick ? host.pick(items) : items[0]; },
    showInformationMessage: async message => { host.messages.push(message); },
    createOutputChannel: () => ({ appendLine: message => host.clientLogs.push(message), append() {}, show() {}, dispose() {} }),
    showErrorMessage: async message => { host.messages.push(message); },
    showTextDocument: async (document, options) => {
      host.shown.push({ document, options }); host.editor = { document, selection: new Range(1, 0), viewColumn: options?.viewColumn, setDecorations() {},
        revealRange(range) { host.revealed = range; } };
      host.active.fire(host.editor); return host.editor;
    },
    createTextEditorDecorationType: () => ({ dispose() {}, key: "macro" }),
  },
  workspace: {
    get textDocuments() { return [...host.documents.values()]; },
    get workspaceFolders() { return []; },
    onDidOpenTextDocument: listener => host.opened.event(listener),
    onDidChangeWorkspaceFolders: listener => host.foldersChanged.event(listener),
    onDidChangeTextDocument: listener => host.edited.event(listener),
    onDidCloseTextDocument: listener => host.closed.event(listener),
    onDidChangeConfiguration: listener => host.configured.event(listener),
    getConfiguration: () => ({ get: (key, fallback) => Object.hasOwn(host.settings, key) ? host.settings[key] : fallback,
      inspect: key => ({ globalValue: host.settings[key] }) }),
    asRelativePath: value => value.path.split("/").at(-1),
    registerTextDocumentContentProvider: (scheme, provider) => {
      host.providers.set(scheme, provider);
      const changed = provider.onDidChange?.(value => {
        const document = host.documents.get(value.toString());
        if (document) { document.text = provider.provideTextDocumentContent(value); ++document.version; host.edited.fire({ document, contentChanges: [{ text: document.text }] }); }
      });
      return new Disposable(() => { changed?.dispose(); host.providers.delete(scheme); });
    },
    createFileSystemWatcher: pattern => {
      const create = new Emitter(), change = new Emitter(), remove = new Emitter();
      const subscribe = event => listener => event(value => { if (matches(pattern, value)) listener(value); });
      const watcher = { pattern, create, change, remove, onDidCreate: subscribe(create.event), onDidChange: subscribe(change.event), onDidDelete: subscribe(remove.event),
        dispose() { this.disposed = true; create.dispose(); change.dispose(); remove.dispose(); } };
      host.watchers.push(watcher); return watcher;
    },
    openTextDocument: async value => {
      host.loads.push(value.toString());
      if (host.load && !host.providers.has(value.scheme)) return host.load(value);
      let document = host.documents.get(value.toString());
      if (!document) {
        const provider = host.providers.get(value.scheme);
        const content = provider?.provideTextDocumentContent(value) ?? "model;\ny=1;\nend;";
        document = doc(value.toString(), host.normalizePreview && provider ? host.normalizePreview(content) : content);
        host.documents.set(value.toString(), document);
      }
      return document;
    },
  },
};
const originalLoad = Module._load;
Module._load = function(id, ...args) {
  if (id === "vscode") return vscode;
  if (id === "vscode-languageclient/node") return { DocumentSymbolRequest: { method: "textDocument/documentSymbol" }, RenameRequest: { method: "textDocument/rename" }, ExecuteCommandRequest: { type: "workspace/executeCommand" }, State: { Stopped: 1 } };
  if (importedModule(id, args[0]) === "client" && /(?:model_navigation|preview)\.js$/.test(args[0]?.filename ?? "")) return {
    isAnalysisDocument: document => document.languageId === "dynare" && ["file", "untitled"].includes(document.uri.scheme),
  };
  return originalLoad.call(this, id, ...args);
};
const { effectivePreviewArguments, registerEffectivePreview } = require(compiledModule("preview"));
const { registerOriginJumps, parsePreviewNavigation, previewRowAt, previewRegionAt, writtenSourcePicks, projectRegionTarget, macroTintRanges } = require(compiledModule("origin_jumps"));
const contributed = require("../package.json").contributes;
const originCommands = ["dygnosis.goToWrittenSource", "dygnosis.refreshEffectiveModel"];
const originJumpContributions = { commands: contributed.commands.filter(item => originCommands.includes(item.command)),
  menus: Object.fromEntries(Object.entries(contributed.menus).map(([key, items]) => [key, items.filter(item => originCommands.includes(item.command))])),
  keybindings: contributed.keybindings.filter(item => originCommands.includes(item.command)) };
const { DygnosisClient } = require(compiledModule("client"));
Module._load = originalLoad;

const main = "file:///workspace/main.mod";
function target(value = main, range = new Range(1, 0, 1, 3), version = 1) { return { uri: value, range, document_version: version }; }
function row(extra = {}) {
  return { id: "e1", statement_id: "s1", effective_range: new Range(1, 0, 1, 5), written_locations: [target()], macro_frames: [],
    kind: "equation", active: true, number: 1, scope: "aggregate", dimension: null, ...extra };
}
function payload(extra = {}) {
  return { effective_text: "model;\ny = 1;\nend;", root_uri: main, revision: "current", document_version: 1,
    complete: true, navigation_schema_version: 1, navigation: [row()], dependency_candidates: [main], ...extra };
}
function setup(options = {}) {
  host = { commands: new Map(), contexts: new Map(), providers: new Map(), documents: new Map(), watchers: [], shown: [], loads: [],
    picks: [], messages: [], clientLogs: [], settings: {}, visibleEditors: undefined, tabGroups: [],
    active: new Emitter(), selection: new Emitter(), edited: new Emitter(), closed: new Emitter(), configured: new Emitter(),
    opened: new Emitter(), foldersChanged: new Emitter() };
  const rootDocument = doc(main); host.documents.set(main, rootDocument); host.editor = { document: rootDocument, selection: new Range(1, 0), viewColumn: 1, setDecorations() {} };
  const changed = new Emitter(), presentation = new Emitter(), analysis = new Emitter();
  const service = { currentInstance: 1, changed, presentation, analysis, onDidChangeAnalysis: analysis.event, onDidChange: presentation.event, onDidInvalidate: changed.event,
    logged: [], requests: [], validations: [], jumps: [],
    client: { initializeResult: { capabilities: { experimental: { dygnosis: { effectivePreview: {
      command: "dynare/showEffectiveModel", navigation_schema_version: 1, dependency_candidates: true, source_layout: true,
    } } } } } },
    log: message => service.logged.push(message), failure: async error => service.logged.push(error instanceof Error ? error.message : String(error)),
    ensureStarted: async () => {},
    rootForDocument: async document => service.root ?? document.uri,
    value: payload(),
    execute: async (command, args, token) => {
      service.requests.push({ command, args, token });
      return service.executeHook ? service.executeHook(command, args, token) : JSON.parse(JSON.stringify(service.value));
    },
    revalidate: async (root, revision, instance, resource, token) => {
      service.validations.push({ root: root.toString(), revision, instance, resource: resource.toString(), token });
      if (service.validateHook) return service.validateHook(root, revision, instance, resource, token);
      return instance === service.currentInstance && service.value.revision === revision
        ? { complete: service.value.complete, revision, document_version: service.value.document_version } : undefined;
    },
    openLocation: async (location, root, guard, options) => {
      const document = await vscode.workspace.openTextDocument(uri(location.uri));
      const decision = await guard(document);
      if (typeof decision === "boolean" ? !decision : decision.isCurrent() !== true) return;
      service.jumps.push({ location, root: root.toString(), options }); await vscode.window.showTextDocument(document, { ...options, selection: location.range });
    },
  };
  Object.assign(service, options);
  const previews = registerEffectivePreview(service), registration = registerOriginJumps(service, previews);
  const run = id => host.commands.get(`dygnosis.${id}`)();
  const show = async () => {
    await run("showEffectiveModel"); await flush();
    // Most navigation tests use the older engine handshake. Only subsequent
    // action outcomes belong to the navigation assertions.
    if (host.messages[0]?.includes("cannot locate written positions")) host.messages.shift();
    return previews.sessions().at(-1);
  };
  const activate = session => { host.editor = { document: session.document, selection: new Range(1, 0), setDecorations() {} }; host.active.fire(host.editor); };
  const edit = (document = rootDocument) => { ++document.version; host.edited.fire({ document, contentChanges: [{ text: "changed" }] }); };
  const close = session => { session.document.isClosed = true; host.documents.delete(session.uri.toString()); host.closed.fire(session.document); };
  return { host, rootDocument, service, previews, registration, run, show, activate, edit, close };
}

test("effective preview requires the advertised source layout", () => {
  // Guards requesting an unsupported or different display layout from the engine.
  const root = uri(main);
  const service = layout => ({ client: { initializeResult: { capabilities: { experimental: { dygnosis: { effectivePreview: layout } } } } } });
  assert.deepEqual(effectivePreviewArguments(service({ command: "dynare/showEffectiveModel", source_layout: true }), root), [{ root_uri: main, layout: "source" }]);
  assert.throws(() => effectivePreviewArguments(service({ command: "dynare/showEffectiveModel", readable_layout: true }), root), /does not advertise the source-preserving macro expansion layout/);
  assert.throws(() => effectivePreviewArguments(service({ navigation_schema_version: 1 }), root), /does not advertise the source-preserving macro expansion layout/);
});
test("preview menu URI retains the root picker and opens the selected preview", async () => {
  // Guards a context-menu URI bypassing root selection or suppressing the preview.
  const env = setup(), calls = [];
  env.service.rootForDocument = async (document, choose) => { calls.push({ document, choose }); return document.uri; };
  await env.host.commands.get("dygnosis.showEffectiveModel")(env.rootDocument.uri);
  assert.ok(calls.some(call => call.document === env.rootDocument && call.choose === true));
  assert.deepEqual(env.service.requests.map(({ command, args }) => ({ command, args })),
    [{ command: "dynare/showEffectiveModel", args: [{ root_uri: main, layout: "source" }] }]);
  assert.equal(env.host.shown.length, 1);
  assert.match(env.host.messages[0], /cannot locate written positions.*Showing the start/);
  env.registration.dispose(); env.previews.dispose();
});

test("written position opens the selected occurrence from the captured selection", async () => {
  // Guards losing the initial selection or jumping to the first repeated expansion.
  const env = setup();
  env.service.client.initializeResult.capabilities.experimental.dygnosis.effectivePreview.written_position = true;
  env.host.editor.selection = { start: { line: 1, character: 2 }, active: { line: 1, character: 4 }, end: { line: 1, character: 4 } };
  env.host.editor.selections = [env.host.editor.selection, new Range(0, 0)];
  env.service.value = payload({ written_matches: { complete: true, matches: [
    { effective_range: new Range(1, 0, 1, 1), snippet: "y", context: "first" },
    { effective_range: new Range(2, 0, 2, 3), snippet: "end", context: "second" },
  ] } });
  env.host.pick = items => items[1];
  await env.run("showEffectiveModel");
  assert.deepEqual(env.service.requests[0].args[0].written_position, {
    document_uri: main, document_version: 1, position: { line: 1, character: 2 },
  });
  assert.deepEqual(env.host.revealed, new Range(2, 0, 2, 3));
  assert.ok(env.service.validations.length >= 1);
  env.registration.dispose(); env.previews.dispose();
});

test("cancelled and stale written-position choices leave the source open", async () => {
  // Guards navigation after cancellation or an edit during the picker.
  for (const stale of [false, true]) {
    const env = setup();
    env.service.client.initializeResult.capabilities.experimental.dygnosis.effectivePreview.written_position = true;
    env.service.value = payload({ written_matches: { complete: false, matches: [
      { effective_range: new Range(1, 0, 1, 1), snippet: "y" },
    ] } });
    env.host.pick = items => { if (stale) { env.edit(); return items[0]; } return undefined; };
    await env.run("showEffectiveModel");
    assert.equal(env.host.shown.length, 0);
    assert.equal(env.previews.sessions().length, 0);
    env.registration.dispose(); env.previews.dispose();
  }
});

// Guards stale snapshots and canceled requests returning hover for a replaced preview.
test("preview hover uses its captured snapshot and drops stale replies", async () => {
  const env = setup();
  env.service.client.initializeResult.capabilities.experimental.dygnosis.effectivePreview.hover = true;
  env.service.value.hover_snapshot_id = "snapshot-1";
  const calls = [], reply = deferred();
  env.service.client.sendRequest = (method, params, token) => { calls.push({ method, params, token }); return reply.promise; };
  env.service.client.sendNotification = async (method, params) => { calls.push({ method, params }); };
  env.service.client.protocol2CodeConverter = { asHover: value => value };
  const session = await env.show(), token = new CancellationTokenSource();
  assert.equal(env.service.requests[0].args[0].hover, true);
  const pending = env.host.hover.provider.provideHover(session.document, { line: 1, character: 2 }, token.token);
  assert.deepEqual(calls[0].params, { root_uri: main, snapshot_id: "snapshot-1", position: { line: 1, character: 2 }, definition_link: true });
  assert.equal(calls[0].method, "dynare/effectivePreviewHover");
  env.previews.markOutdated(session, "Changed.");
  reply.resolve({ contents: "old" });
  assert.equal(await pending, undefined);
  assert.equal(await env.host.hover.provider.provideHover(session.document, { line: 1, character: 2 }, token.token), undefined);
  env.registration.dispose(); env.previews.dispose();
  assert.deepEqual(calls.at(-1), { method: "dynare/effectivePreviewClosed", params: { root_uri: main, snapshot_id: "snapshot-1" } });
});

// A canceled query cannot hide its live sibling. A stale preview must hide both replies.
test("in-flight hover follows each request and the displayed snapshot in either reply order", async () => {
  for (const reason of ["current", "edit", "outdated", "closed", "restart", "client", "replace"]) {
    for (const order of [[0, 1], [1, 0]]) {
      const env = setup(), tokens = [new CancellationTokenSource(), new CancellationTokenSource()];
      const client = env.service.client, replies = [deferred(), deferred()];
      client.initializeResult.capabilities.experimental.dygnosis.effectivePreview.hover = true;
      env.service.value.hover_snapshot_id = "original";
      client.sendNotification = async () => {};
      client.protocol2CodeConverter = { asHover: value => value };
      client.sendRequest = (_method, params) => replies[params.position.character].promise;
      try {
        const session = await env.show();
        const pending = tokens.map(({ token }, character) =>
          env.host.hover.provider.provideHover(session.document, { line: 1, character }, token));
        tokens[0].cancel();
        if (reason === "edit") ++session.document.version;
        if (reason === "outdated") env.previews.markOutdated(session, "Changed.");
        if (reason === "closed") session.document.isClosed = true;
        if (reason === "restart") ++env.service.currentInstance;
        if (reason === "client") env.service.client = { ...client };
        if (reason === "replace") assert.ok(await env.previews.replace(session, payload({ hover_snapshot_id: "next" })));
        for (const i of order) {
          const result = { contents: ["name " + i] };
          replies[i].resolve(result);
          assert.deepEqual(await pending[i], reason === "current" && i === 1 ? result : undefined,
            JSON.stringify({ reason, order, i }));
        }
      } finally {
        for (const token of tokens) token.dispose();
        env.registration.dispose(); env.previews.dispose();
      }
    }
  }
});

// Guards command URI decoding, trusting server Markdown, and stale targets.
test("preview Definition links trust only their command and refuse changed targets", async () => {
  const env = setup();
  env.service.client.initializeResult.capabilities.experimental.dygnosis.effectivePreview.hover = true;
  env.service.value.hover_snapshot_id = "definition";
  const contents = { value: "Model-local variable" }, definition = target();
  env.service.client.sendNotification = async () => {};
  env.service.client.sendRequest = async () => ({ contents: [contents], definition });
  env.service.client.protocol2CodeConverter = { asHover: value => ({ contents: value.contents }) };
  const session = await env.show(), token = new CancellationTokenSource();
  const hover = await env.host.hover.provider.provideHover(session.document, { line: 1, character: 0 }, token.token);
  assert.equal(hover.contents[0].isTrusted, undefined);
  const [link] = hover.contents.slice(1);
  const [, command, args] = link.value.match(/\[Definition\]\(command:([^?]+)\?([^)]*)\)/);
  assert.deepEqual(link.isTrusted, { enabledCommands: [command] });
  // VS Code decodes the URI query and then decodes the command arguments.
  const invoke = () => vscode.commands.executeCommand(command, ...JSON.parse(decodeURIComponent(decodeURIComponent(args))));
  const previewEditor = env.host.editor;
  env.host.editor = { document: env.rootDocument };
  env.host.visibleEditors = [env.host.editor, previewEditor];
  await invoke();
  assert.deepEqual(env.host.messages, [], "the rendered Definition link opens without a refusal");
  assert.deepEqual(env.service.jumps, [{ location: definition, root: main, options: { reuseOpen: true } }]);
  env.activate(session);
  ++env.rootDocument.version; // Simulate a VS Code edit still in flight to the engine.
  await invoke();
  assert.equal(env.service.jumps.length, 1);
  assert.match(env.host.messages.at(-1), /definition link is no longer available/i);
  env.registration.dispose(); env.previews.dispose();
});

// Guards old engines, cancellation, and a successful hover on the displayed text.
test("preview hover respects capability, cancellation and document version", async () => {
  const env = setup();
  const first = await env.show();
  assert.equal(env.service.requests[0].args[0].hover, undefined);
  const token = new CancellationTokenSource();
  assert.equal(await env.host.hover.provider.provideHover(first.document, { line: 0, character: 0 }, token.token), undefined);
  env.service.client.initializeResult.capabilities.experimental.dygnosis.effectivePreview.hover = true;
  env.service.value.hover_snapshot_id = "snapshot-2";
  env.service.client.sendNotification = async () => {};
  env.service.client.sendRequest = async () => ({ contents: "variable" });
  env.service.client.protocol2CodeConverter = { asHover: value => value };
  env.host.editor = { document: env.rootDocument, selection: new Range(0, 0), setDecorations() {} };
  const second = await env.show();
  assert.deepEqual(await env.host.hover.provider.provideHover(second.document, { line: 1, character: 0 }, token.token), { contents: "variable" });
  token.cancel();
  assert.equal(await env.host.hover.provider.provideHover(second.document, { line: 1, character: 0 }, token.token), undefined);
  ++second.document.version;
  assert.equal(await env.host.hover.provider.provideHover(second.document, { line: 1, character: 0 }, new CancellationTokenSource().token), undefined);
  env.registration.dispose(); env.previews.dispose();
});

// Guards preview availability when the editor normalizes or changes provider text.
test("preview hover accepts CRLF normalization and withholds mismatched display text", async () => {
  const env = setup();
  env.service.client.initializeResult.capabilities.experimental.dygnosis.effectivePreview.hover = true;
  env.service.value = payload({ effective_text: "model;\r\ny = 1;\r\nend;", hover_snapshot_id: "normalized" });
  env.service.client.sendNotification = async () => {};
  env.service.client.sendRequest = async () => ({ contents: "hover" });
  env.service.client.protocol2CodeConverter = { asHover: value => value };
  env.host.normalizePreview = text => text.replaceAll("\r\n", "\n");
  const first = await env.show(), token = new CancellationTokenSource();
  assert.ok(first);
  assert.deepEqual(await env.host.hover.provider.provideHover(first.document, { line: 1, character: 0 }, token.token), { contents: "hover" });
  env.host.normalizePreview = text => `${text}changed`;
  const second = await env.previews.replace(first, payload({ hover_snapshot_id: "mismatch" }));
  assert.ok(second, "mismatched text must not refuse replacement");
  assert.equal(await env.host.hover.provider.provideHover(second.document, { line: 1, character: 0 }, token.token), undefined);
  env.registration.dispose(); env.previews.dispose();
});

// Guards retaining a snapshot from a Refresh superseded before publication.
test("superseded refresh releases its returned hover snapshot", async () => {
  const env = setup(), notifications = [], reply = deferred();
  env.service.client.initializeResult.capabilities.experimental.dygnosis.effectivePreview.hover = true;
  env.service.client.sendNotification = async (method, params) => notifications.push({ method, params });
  const session = await env.show();
  env.activate(session);
  env.service.executeHook = () => reply.promise;
  const pending = env.run("refreshEffectiveModel");
  await flush();
  env.close(session);
  reply.resolve(payload({ hover_snapshot_id: "abandoned" }));
  await pending;
  assert.ok(notifications.some(item => item.method === "dynare/effectivePreviewClosed" && item.params.snapshot_id === "abandoned"));
  env.registration.dispose(); env.previews.dispose();
});

async function realClientSetup() {
  const base = setup(); base.registration.dispose(); base.previews.dispose();
  const engine = { value: payload(), infos: [], hold: false };
  engine.snapshot = () => ({ schema_version: 1, root_uri: main, document_uri: main, document_version: base.rootDocument.version,
    revision: engine.value.revision, complete: true, owner_roots: [main], statements: [], declarations: [], equations: [], related_files: [],
    block_categories: [], first_model_anchor: null, dependency_candidates: engine.value.dependency_candidates,
    n_endogenous: 1, n_exogenous: 0, n_parameters: 0, n_equations: 1, endogenous: ["y"], exogenous: [], parameters: [],
    static: ["y"], predetermined: [], forward_looking: [], mixed: [], heterogeneity_dimensions: [] });
  const service = new DygnosisClient({}, {
    resolve: async () => ({ path: "test engine", version: "one", override: true }),
    create: (_binary, _output, _middleware, _settings, capture) => {
      const client = {
        initializeResult: { capabilities: { documentSymbolProvider: true, executeCommandProvider: { commands: ["dynare/modelInfo", "dynare/showEffectiveModel"] },
          experimental: { dygnosis: { modelInfo: { schema_version: 1 }, effectivePreview: { command: "dynare/showEffectiveModel", navigation_schema_version: 1, dependency_candidates: true, source_layout: true } } } } },
        sendNotification: async () => {}, onNotification: () => new Disposable(), onDidChangeState: () => new Disposable(),
        getFeature: () => ({ clear() {}, unregister() {}, register() {} }),
        sendRequest: (_method, params, token) => {
          if (params.command === "dynare/showEffectiveModel") return Promise.resolve(JSON.parse(JSON.stringify(engine.value)));
          const reply = deferred(), call = { token, reply }; engine.infos.push(call);
          if (engine.infoHook?.(call)) return reply.promise;
          if (!engine.hold) reply.resolve(engine.snapshot());
          return reply.promise;
        },
      };
      return { client, start: async () => { capture({ workspaceFolders: [] }); }, dispose: async () => {} };
    },
  });
  await service.ensureStarted();
  assert.ok(service.supportsModelInfo, `real-client setup must complete the engine handshake: ${base.host.messages.join("; ")}`);
  const previews = registerEffectivePreview(service), registration = registerOriginJumps(service, previews);
  const show = async () => { base.host.editor = { document: base.rootDocument, selection: new Range(1, 0), setDecorations() {} }; await base.run("showEffectiveModel"); await flush(); return previews.sessions().at(-1); };
  return { ...base, engine, service, previews, registration, show,
    dispose: async () => { registration.dispose(); previews.dispose(); await service.shutdown(); } };
}

// Guards preview Outline using source-file positions, stale ranges after Refresh, or unowned virtual documents.
test("preview Outline uses its captured display ranges and follows Refresh and close", async () => {
  const env = setup();
  const model = { name: "model", kind: 2, range: new Range(0, 0, 2, 4), selectionRange: new Range(0, 0, 0, 5),
    children: [{ name: "1 · y", kind: 12, range: new Range(1, 0, 1, 5), selectionRange: new Range(1, 0, 1, 5) }] };
  env.service.value.document_symbols = [model];
  const session = await env.show();
  assert.deepEqual(env.host.outline.selector, { language: "dynare", scheme: "dygnosis-effective" });
  const provide = document => env.host.outline.provider.provideDocumentSymbols(document);
  const before = env.service.requests.length;
  const rows = provide(session.document);
  assert.equal(rows[0].kind, 1, "LSP symbol kinds convert to VS Code's zero-based enum");
  assert.deepEqual(rows[0].children[0].selectionRange, new Range(1, 0, 1, 5));
  assert.deepEqual(provide(env.rootDocument), []);
  assert.deepEqual(provide(doc("dygnosis-effective:/unknown.mod")), []);
  assert.equal(env.service.requests.length, before, "Outline reads the displayed snapshot without re-expanding");
  const refreshed = payload({ effective_text: "// heading\nmodel;\ny = 1;\nend;", document_symbols: [{ ...model,
    range: new Range(1, 0, 3, 4), selectionRange: new Range(1, 0, 1, 5),
    children: [{ ...model.children[0], range: new Range(2, 0, 2, 5), selectionRange: new Range(2, 0, 2, 5) }] }] });
  const next = await env.previews.replace(session, refreshed);
  assert.ok(next); assert.notEqual(next.uri.toString(), session.uri.toString());
  assert.deepEqual(provide(session.document), [], "old display has no current Outline");
  assert.equal(session.result.document_symbols[0].range.start.line, 0);
  assert.deepEqual(provide(next.document)[0].children[0].selectionRange, new Range(2, 0, 2, 5));
  next.document.text += "changed"; assert.deepEqual(provide(next.document), []);
  env.close(next); assert.deepEqual(provide(next.document), []);
  env.registration.dispose(); env.previews.dispose(); assert.equal(env.host.outline, undefined);
});

// Guards malformed engine ranges and partial-preview banners selecting unrelated display text.
test("preview Outline validates hierarchy and offsets partial previews without parsing their text", async () => {
  const env = setup();
  const leaf = { name: "y", kind: 12, range: new Range(1, 0, 1, 5), selectionRange: new Range(1, 0, 1, 1) };
  let session = await env.show(); const provide = () => env.host.outline.provider.provideDocumentSymbols(session.document);
  for (const row of [
    { ...leaf, kind: 99 }, { ...leaf, range: new Range(1, 0, 4, 0) },
    { ...leaf, selectionRange: new Range(1, 0, 1, 6) },
    { ...leaf, children: [{ ...leaf, range: new Range(0, 0, 0, 3) }] },
  ]) {
    session = await env.previews.replace(session, payload({ document_symbols: [row] })); assert.deepEqual(provide(), []);
  }
  session = await env.previews.replace(session, payload()); assert.deepEqual(provide(), [], "older engines omit preview symbols");
  session = await env.previews.replace(session, payload({ complete: false, status: "incomplete", message: "Missing include.", document_symbols: [leaf] }));
  assert.deepEqual(provide()[0].selectionRange, new Range(3, 0, 3, 1));
  session = await env.previews.replace(session, payload({ effective_text: "// 😀\nmodel;\ny=1;\nend;", document_symbols: [
    { ...leaf, range: new Range(0, 0, 0, 5), selectionRange: new Range(0, 3, 0, 4) },
  ] }));
  assert.deepEqual(provide(), [], "a range cannot split a UTF-16 surrogate pair");
  env.registration.dispose(); env.previews.dispose();
});

test("navigation schema checks exact UTF-16 and CRLF bounds without recovering rows from text", () => {
  const value = payload({ effective_text: "model;\r\ny = '😀';\r\nend;", navigation: [row({ effective_range: new Range(1, 0, 1, 8) })] });
  assert.equal(parsePreviewNavigation(value, uri(main)).navigation.length, 1);
  for (const changes of [
    { navigation_schema_version: 2 }, { root_uri: "file:///wrong.mod" }, { document_version: -1 }, { revision: "" },
    { complete: false }, { dependency_candidates: ["https://wrong/file.mod"] },
    { navigation: [row(), row()] }, { navigation: [row({ effective_range: new Range(1, 0, 1, 6) })] },
    { navigation: [row({ effective_range: new Range(1, 0, 4, 0) })] },
    { navigation: [row({ written_locations: [target("https://wrong/model.mod")] })] },
    { navigation: [row({ written_locations: [target(main, new Range(1, 4, 1, 1))] })] },
  ]) assert.throws(() => parsePreviewNavigation({ ...value, ...changes }, uri(main)), /navigation/);
  assert.equal(parsePreviewNavigation(payload({ complete: false, navigation: [] }), uri(main)).complete, false);
});

test("cursor and selections respect half-open ranges and reject ambiguous rows", () => {
  const rows = [row(), row({ id: "local", number: null, kind: "local", effective_range: new Range(2, 0, 2, 10) })];
  assert.equal(previewRowAt(rows, new Range(1, 0)).id, "e1");
  assert.equal(previewRowAt(rows, new Range(1, 5)), undefined);
  assert.equal(previewRowAt(rows, new Range(0, 0)), undefined);
  assert.equal(previewRowAt(rows, new Range(2, 2, 2, 4)).id, "local");
  assert.equal(previewRowAt(rows, new Range(1, 2, 2, 4)), undefined);
  assert.equal(previewRowAt([row({ effective_range: new Range(1, 0, 3, 5) })], new Range(2, 9)).id, "e1");
});

test("source pick labels retain scope, occurrence and preview line", () => {
  const value = row({ scope: "heterogeneous", dimension: "households", macro_frames: [
    { kind: "for", variable: "country", value: '"US"', directive_locations: [target(main, new Range(0, 0, 0, 9))], body_locations: [target("file:///workspace/body.inc", new Range(2, 0, 2, 3), null)] },
  ] });
  assert.match(writtenSourcePicks(value)[0].description, /Dimension households.*Preview line 2/);
});

test("menus and native keys are preview-scoped and toolbar placements have separate controls", () => {
  assert.deepEqual(originJumpContributions.commands.map(command => command.command), ["dygnosis.goToWrittenSource", "dygnosis.refreshEffectiveModel"]);
  assert.equal(contributed.commands.some(command => command.command === "dygnosis.showMacroOrigins"), false);
  for (const items of Object.values(originJumpContributions.menus)) for (const item of items) assert.match(item.when, /resourceScheme == dygnosis-effective/);
  for (const binding of originJumpContributions.keybindings) assert.match(binding.when, /dygnosis-effective.*editorTextFocus/);
  assert.match(originJumpContributions.menus["editor/title"][0].when, /previewToolbarActions/);
  assert.match(originJumpContributions.menus["editor/context"][0].when, /previewContextActions/);
  assert.match(originJumpContributions.menus["editor/context"][0].when, /previewHasOrigins/);
});

test("preview rows without any written destinations hide Go to written source", async () => {
  // A legacy navigation row alone cannot supply a jump target.
  const env = setup();
  env.service.value = payload({ navigation: [row({ written_locations: [] })] });
  await env.show();
  assert.equal(env.host.contexts.get("dygnosis.previewHasOrigins"), false);
  env.registration.dispose(); env.previews.dispose();
});

test("one verified source reuses an open editor with its stored root", async () => {
  const env = setup(), session = await env.show();
  assert.equal(env.host.contexts.get("dygnosis.previewHasOrigins"), true);
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true);
  await env.run("goToWrittenSource");
  assert.equal(env.service.jumps.length, 1);
  assert.equal(env.service.jumps[0].root, main);
  assert.deepEqual(env.service.jumps[0].options, { reuseOpen: true });
  assert.equal(env.host.picks.length, 0);
  assert.equal(session.uri.scheme, "dygnosis-effective");
  assert.equal(session.document.languageId, "dynare");
  assert.equal(env.previews.sessions().length, 1);
  env.registration.dispose(); env.previews.dispose();
});

test("included and split rows offer every verified written portion", async () => {
  const env = setup();
  env.service.value = payload({ navigation: [row({ written_locations: [target(), target("file:///workspace/body.inc", new Range(0, 0, 0, 3), null)] })], dependency_candidates: [main, "file:///workspace/body.inc"] });
  const session = await env.show();
  env.host.pick = items => items[1];
  await env.run("goToWrittenSource");
  assert.equal(env.host.picks[0].items.length, 2);
  assert.equal(env.service.jumps[0].location.uri, "file:///workspace/body.inc");
  assert.equal(env.service.jumps[0].root, session.root.toString());
  env.registration.dispose(); env.previews.dispose();
});

test("unmapped text and ambiguous selections do no request or source load", async () => {
  const env = setup();
  env.service.value.navigation.push(row({ id: "local", kind: "local", number: null, effective_range: new Range(2, 0, 2, 3) }));
  await env.show(); const calls = env.service.requests.length;
  for (const selection of [new Range(0, 1), new Range(1, 5), new Range(1, 0, 2, 2)]) {
    env.host.editor.selection = selection; env.host.selection.fire(); await env.run("goToWrittenSource");
  }
  assert.equal(env.service.requests.length, calls); assert.equal(env.service.jumps.length, 0);
  env.registration.dispose(); env.previews.dispose();
});

test("root edits disable jumps until refresh atomically replaces text and navigation", async () => {
  const env = setup(), session = await env.show();
  env.edit(); env.service.value = payload({ revision: "edited", document_version: 2, effective_text: "model;\ny = 22;\nend;", navigation: [row({ id: "changed", effective_range: new Range(1, 0, 1, 6), written_locations: [target(main, new Range(1, 0, 1, 4), 2)] })] });
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
  await env.run("goToWrittenSource"); assert.equal(env.service.jumps.length, 0);
  await env.run("refreshEffectiveModel");
  assert.equal(env.previews.sessions().at(-1).text, env.service.value.effective_text);
  assert.notEqual(env.previews.sessions().at(-1).uri.toString(), session.uri.toString());
  assert.equal(env.previews.sessions().at(-1).result.navigation[0].id, "changed");
  assert.equal(session.result.navigation[0].id, "e1", "old captured result stays unchanged");
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true);
  await env.run("goToWrittenSource"); assert.equal(env.service.jumps.length, 1);
  env.registration.dispose(); env.previews.dispose();
});

test("an explicit expansion refusal preserves its engine cause and opens no preview", async () => {
  const env = setup();
  env.service.value = { success: false, message: "The selected definition changed. Reset or select the configuration again." };
  await env.run("showEffectiveModel");
  assert.equal(env.previews.sessions().length, 0);
  assert.equal(env.host.editor.document, env.rootDocument);
  assert.equal(env.service.validations.length, 0, "a refused result cannot start a navigation proof");
  assert.match(env.host.messages.at(-1), /selected definition changed/);
  env.registration.dispose(); env.previews.dispose();
});

test("a refused refresh retains the captured display and reports its engine cause", async () => {
  const env = setup(), original = await env.show(), validations = env.service.validations.length;
  env.service.changed.fire({ reason: "input", root: main });
  env.service.value = { success: false, message: "The selected branch changed. Reset or select the configuration again." };
  await env.run("refreshEffectiveModel");
  assert.equal(env.previews.sessions()[0], original);
  assert.equal(env.host.editor.document, original.document);
  assert.equal(original.result.revision, "current");
  assert.equal(env.service.validations.length, validations, "a refused refresh cannot start another proof");
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
  assert.match(env.host.messages.at(-1), /selected branch changed.*displayed text keeps its old configuration/);
  env.registration.dispose(); env.previews.dispose();
});

test("a hidden configured preview keeps its old label and refreshes once before current actions on reveal", async () => {
  const env = setup(), original = await env.show();
  env.host.visibleEditors = [];
  env.service.value = payload({ revision: "configured", effective_text: "model;\ny = 2;\nend;" });
  const before = env.service.requests.length;
  env.service.analysis.fire({ root: main });
  assert.equal(env.service.requests.length, before, "hidden displays defer expansion");
  assert.match(original.document.getText(), /OUTDATED EXPANSION/);
  assert.match(original.text, /y = 1/);
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
  const editor = { document: original.document, selection: new Range(1, 0), setDecorations() {} };
  env.host.visibleEditors = [editor]; env.host.editor = editor;
  env.host.active.fire(editor);
  await new Promise(resolve => setTimeout(resolve, 90));
  await flush(); await flush();
  const current = env.previews.sessions().at(-1);
  assert.notEqual(current.uri.toString(), original.uri.toString());
  assert.match(current.text, /y = 2/);
  assert.equal(env.service.requests.length, before + 1);
  assert.equal(env.service.validations.length, 2, "initial proof and one retained refresh proof");
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true);
  env.registration.dispose(); env.previews.dispose();
});

test("real client refresh explains an engine refusal and retains the prior usable captured result", async () => {
  const env = await realClientSetup();
  try {
    const original = await env.show();
    assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true);
    assert.match(original.text, /y = 1/);
    const proofs = env.engine.infos.length;
    env.engine.value = { success: false, message: "The selected branch changed. Reset or select the configuration again." };
    env.service.invalidate(main);
    await env.run("refreshEffectiveModel");
    assert.equal(env.previews.sessions()[0], original);
    assert.equal(env.host.editor.document, original.document);
    assert.equal(original.result.revision, "current");
    assert.equal(env.engine.infos.length, proofs);
    assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
    const message = env.host.messages.at(-1);
    assert.match(message, /selected branch changed.*displayed text keeps its old configuration/);
    assert.equal(message.split("selected branch changed").length - 1, 1);
    assert.equal(message.split("displayed text keeps its old configuration").length - 1, 1);
  } finally { await env.dispose(); }
});

test("a late input notification retries the accepted configuration refresh without publishing the cancelled result", async () => {
  const env = setup(), original = await env.show(), held = deferred();
  let attempts = 0;
  env.service.value = payload({ revision: "configured", effective_text: "model;\ny = 2;\nend;" });
  env.service.executeHook = () => ++attempts === 1 ? held.promise : JSON.parse(JSON.stringify(env.service.value));
  env.service.analysis.fire({ root: main });
  await new Promise(resolve => setTimeout(resolve, 90));
  env.service.changed.fire({ reason: "input", root: main });
  held.resolve(payload({ revision: "obsolete" }));
  await new Promise(resolve => setTimeout(resolve, 90)); await flush();
  const current = env.previews.sessions().at(-1);
  assert.notEqual(current.uri.toString(), original.uri.toString());
  assert.equal(current.result.revision, "configured");
  assert.equal(attempts, 2);
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true);
  env.registration.dispose(); env.previews.dispose();
});

test("dependency candidates watch missing arbitrary-extension files and invalidate on create/change/delete", async () => {
  for (const event of ["create", "change", "remove"]) {
    const env = setup(); env.service.value.dependency_candidates.push("file:///workspace/missing.macro"); await env.show();
    assert.ok(env.host.watchers.every(watcher => watcher.pattern.pattern === "*"));
    for (const watcher of env.host.watchers) watcher[event].fire(uri("file:///workspace/missing.macro"));
    assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
    await env.run("goToWrittenSource"); assert.equal(env.service.jumps.length, 0);
    env.registration.dispose(); env.previews.dispose(); assert.ok(env.host.watchers.every(watcher => watcher.disposed));
  }
});

test("document change and close retain their file cause after client invalidation", async () => {
  // Guards later document listeners replacing a known input file with generic stale text.
  for (const event of ["changed", "closed"]) {
    const env = setup(), dependency = "file:///workspace/policy.inc", source = doc(dependency);
    env.host.documents.set(dependency, source);
    env.service.value.dependency_candidates.push(dependency);
    const session = await env.show();
    env.service.changed.fire({ reason: "file", root: main, uri: dependency });
    if (event === "changed") env.edit(source);
    else env.host.closed.fire(source);
    assert.ok(session.outdated.includes(`policy.inc ${event}.`), session.outdated);
    assert.match(session.document.getText(), /policy\.inc (changed|closed)\./);
    assert.ok(session.document.getText().endsWith(session.text));
    assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
    env.registration.dispose(); env.previews.dispose();
  }
});

test("settings and server invalidation withhold origins and obey action placement controls", async () => {
  const env = setup(); await env.show();
  env.host.settings.editorActions = [];
  env.host.configured.fire({ affectsConfiguration: () => true });
  assert.equal(env.host.contexts.get("dygnosis.previewToolbarActions"), false);
  assert.equal(env.host.contexts.get("dygnosis.previewContextActions"), false);
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
  await env.run("refreshEffectiveModel");
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true);
  ++env.service.currentInstance; env.service.changed.fire({ reason: "input" });
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
  await env.run("refreshEffectiveModel");
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true);
  env.registration.dispose(); env.previews.dispose();
});

test("several previews retain independent roots and refresh an unopened root", async () => {
  const env = setup(), first = await env.show();
  const other = "file:///workspace/other.dyn", otherDocument = doc(other);
  env.host.documents.set(other, otherDocument); env.host.editor = { document: otherDocument, selection: new Range(1, 0), setDecorations() {} };
  env.service.value = payload({ root_uri: other, navigation: [row({ written_locations: [target(other)] })], dependency_candidates: [other] });
  const second = await env.show(); assert.equal(env.previews.sessions().length, 2);
  env.host.documents.delete(main); env.rootDocument.isClosed = true;
  env.service.value = payload({ document_version: null, navigation: [row({ written_locations: [target(main, new Range(1, 0, 1, 3), null)] })] });
  env.activate(first); await env.run("refreshEffectiveModel");
  assert.equal(env.service.requests.at(-1).args[0].root_uri, main);
  assert.equal(env.previews.sessions().find(item => item.root.toString() === main).result.document_version, null);
  assert.equal(first.result.document_version, 1); assert.equal(second.result.root_uri, other);
  env.host.load = async value => {
    const loaded = doc(value.toString()); env.host.documents.set(value.toString(), loaded);
    env.service.value.document_version = loaded.version; env.service.value.navigation[0].written_locations[0].document_version = loaded.version;
    return loaded;
  };
  await env.run("goToWrittenSource"); assert.equal(env.service.jumps[0].root, main);
  env.registration.dispose(); env.previews.dispose();
});

test("source-layout preview open Refresh and both jump proofs use one layout and display the returned text", async () => {
  const env = setup();
  env.service.client.initializeResult.capabilities.experimental.dygnosis.effectivePreview.readable_layout = true;
  const displayed = "model;\n    y = 1;\nend;", mapped = row({ effective_range: new Range(1, 4, 1, 9),
    macro_frames: [{ kind: "for", variable: "i", value: "1", directive_locations: [target()], body_locations: [target()] }] });
  env.service.executeHook = (_command, args) => {
    assert.deepEqual(args, [{ root_uri: main, layout: "source" }]);
    return payload({ effective_text: displayed, navigation: [mapped] });
  };
  const session = await env.show();
  assert.equal(session.document.getText(), displayed, "copyable virtual document uses the engine's line breaks");
  env.host.editor.selection = new Range(1, 4);
  await env.run("goToWrittenSource"); assert.equal(env.service.jumps.length, 1);
  env.activate(session); await env.run("refreshEffectiveModel");
  assert.equal(session.document.getText(), displayed);
  assert.ok(env.service.requests.length >= 5, "initial open, guarded jump, and Refresh reached the engine");
  assert.equal(env.service.logged.length, 0);
  env.registration.dispose(); env.previews.dispose();
});

test("source preview open Refresh and jump proofs prefer source_layout over readable", async () => {
  const env = setup();
  Object.assign(env.service.client.initializeResult.capabilities.experimental.dygnosis.effectivePreview, {
    readable_layout: true, source_layout: true, source_navigation_schema_version: 1,
  });
  const displayed = "model;\ny=c;\nend;", mapped = row({ effective_range: new Range(1, 0, 1, 3) });
  const region = { id: "r0", effective_range: new Range(1, 0, 1, 3), written_location: target(main, new Range(1, 0, 1, 3)), kind: "copy" };
  env.service.executeHook = (_command, args) => {
    assert.deepEqual(args, [{ root_uri: main, layout: "source" }]);
    return payload({ effective_text: displayed, navigation: [mapped], source_navigation_schema_version: 1, source_navigation: [region] });
  };
  const session = await env.show();
  assert.equal(session.document.getText(), displayed);
  env.host.editor.selection = new Range(1, 0);
  await env.run("goToWrittenSource"); assert.equal(env.service.jumps.length, 1);
  assert.deepEqual(env.service.jumps[0].options, { reuseOpen: true });
  env.activate(session); await env.run("refreshEffectiveModel");
  assert.equal(session.document.getText(), displayed);
  for (const request of env.service.requests.filter(request => request.command === "dynare/showEffectiveModel")) {
    assert.deepEqual(request.args, [{ root_uri: main, layout: "source" }]);
  }
  env.registration.dispose(); env.previews.dispose();
});

test("incomplete text keeps its label and supplies no origins", async () => {
  const env = setup(); env.service.value = payload({ complete: false, status: "incomplete", navigation: [] });
  const session = await env.show(); assert.match(session.text, /^\/\/ INCOMPLETE EXPANSION/);
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
  await env.run("goToWrittenSource"); assert.equal(env.service.jumps.length, 0);
  env.registration.dispose(); env.previews.dispose();
});

test("unsupported advertised schema reports recovery without guessed targets", async () => {
  const env = setup(); env.service.value.navigation_schema_version = 2; await env.show();
  assert.match(env.service.logged[0], /Unsupported or invalid effective-model navigation/);
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
  env.registration.dispose(); env.previews.dispose();
});

test("picker cancellation, cursor movement, and input invalidation cannot open old targets", async () => {
  for (const kind of ["cancel", "cursor", "edit", "root"]) {
    const env = setup(); env.service.value.navigation[0].written_locations.push(target(main, new Range(2, 0, 2, 3))); await env.show();
    env.host.pick = items => {
      if (kind === "cancel") return undefined;
      if (kind === "cursor") env.host.editor.selection = new Range(0, 0);
      if (kind === "edit") env.edit();
      if (kind === "root") env.host.editor = { document: env.rootDocument, selection: new Range(1, 0), setDecorations() {} };
      return items[0];
    };
    await env.run("goToWrittenSource"); assert.equal(env.service.jumps.length, 0, kind);
    env.registration.dispose(); env.previews.dispose();
  }
});

test("chosen target disappearing after picker disables the stale snapshot", async () => {
  const env = setup(); env.service.value.navigation[0].written_locations.push(target(main, new Range(2, 0, 2, 3))); await env.show();
  env.host.pick = items => { env.service.value.navigation[0].written_locations = [items[1].target]; return items[0]; };
  await env.run("goToWrittenSource"); assert.equal(env.service.jumps.length, 0);
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
  assert.match(env.host.messages[0], /Refresh macro expansion/);
  env.registration.dispose(); env.previews.dispose();
});

test("source load validates URI identity and live source version before owner or editor change", async () => {
  for (const kind of ["wrong-uri", "version", "edited-model", "closed", "missing", "range", "unobserved-dirty"]) {
    const env = setup();
    if (kind === "unobserved-dirty") env.service.value.navigation[0].written_locations[0].document_version = null;
    await env.show();
    env.host.load = async value => {
      if (kind === "missing") throw new Error("file missing");
      const source = doc(kind === "wrong-uri" ? "file:///other/model.mod" : value.toString());
      if (kind === "version") source.version = 2;
      if (kind === "edited-model") env.service.value.revision = "changed";
      if (kind === "closed") source.isClosed = true;
      if (kind === "range") source.text = "";
      if (kind === "unobserved-dirty") source.isDirty = true;
      return source;
    };
    await env.run("goToWrittenSource"); assert.equal(env.service.jumps.length, 0, kind);
    assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false, `${kind} must disable its current snapshot`);
    env.registration.dispose(); env.previews.dispose();
  }
});

test("native Windows source identity survives changed URI spelling after loading", async () => {
  const env = setup(), source = "file:///C:/Models/Body.inc";
  env.service.value.navigation[0].written_locations = [target(source, new Range(0, 0, 0, 3), null)]; await env.show();
  env.host.load = async () => doc("file:///c:/models/body.inc");
  await env.run("goToWrittenSource");
  assert.equal(env.service.jumps.length, process.platform === "win32" ? 1 : 0);
  env.registration.dispose(); env.previews.dispose();
});

test("superseded refresh cancels old result and publishes one text/navigation pair", async () => {
  const env = setup(), session = await env.show(), first = deferred(), second = deferred();
  const results = [first, second]; env.service.executeHook = () => results.shift().promise;
  const oldRefresh = env.run("refreshEffectiveModel"), oldToken = env.service.requests.at(-1).token;
  const latestRefresh = env.run("refreshEffectiveModel"); assert.equal(oldToken.isCancellationRequested, true);
  second.resolve(payload({ effective_text: "model;\ny = 2;\nend;", navigation: [row({ id: "second" })] })); await latestRefresh;
  first.resolve(payload({ effective_text: "model;\ny = 9;\nend;", navigation: [row({ id: "first" })] })); await oldRefresh;
  assert.equal(env.previews.sessions().at(-1).result.navigation[0].id, "second"); assert.match(env.previews.sessions().at(-1).text, /y = 2/);
  assert.equal(session.result.navigation[0].id, "e1");
  env.registration.dispose(); env.previews.dispose();
});

test("refresh rejects changed source version, dependency/settings input, and engine instance mid-request", async () => {
  for (const kind of ["version", "edit", "settings", "restart"]) {
    const env = setup(), session = await env.show(), pending = deferred(); env.service.executeHook = () => pending.promise;
    const refresh = env.run("refreshEffectiveModel");
    if (kind === "version") ++env.rootDocument.version;
    if (kind === "edit") env.edit();
    if (kind === "settings") env.host.configured.fire({ affectsConfiguration: () => true });
    if (kind === "restart") ++env.service.currentInstance;
    pending.resolve(payload({ effective_text: "model;\ny = 8;\nend;" })); await refresh;
    assert.match(session.text, /y = 1/, kind); assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
    env.registration.dispose(); env.previews.dispose();
  }
});

test("closing a preview cancels work and disposes its subscriptions and dependency watchers", async () => {
  const env = setup(), session = await env.show(), pending = deferred(); env.service.executeHook = () => pending.promise;
  const refreshing = env.run("refreshEffectiveModel"), token = env.service.requests.at(-1).token;
  env.close(session);
  assert.equal(token.isCancellationRequested, true); assert.equal(env.service.changed.listeners.size, 0);
  assert.ok(env.host.watchers.every(watcher => watcher.disposed)); assert.equal(env.previews.sessions().length, 0);
  pending.resolve(payload({ effective_text: "late" })); await refreshing;
  assert.equal(env.host.contexts.get("dygnosis.effectivePreview"), false);
  env.registration.dispose(); env.previews.dispose(); assert.equal(env.host.providers.size, 0);
});

test("commands outside a registered virtual preview do no model work", async () => {
  const env = setup(); await env.show(); env.host.editor = { document: env.rootDocument, selection: new Range(1, 0), setDecorations() {} }; env.host.active.fire();
  const calls = env.service.requests.length;
  for (const id of ["goToWrittenSource", "refreshEffectiveModel"]) await env.run(id);
  assert.equal(env.service.requests.length, calls); assert.equal(env.host.contexts.get("dygnosis.effectivePreview"), false);
  env.registration.dispose(); env.previews.dispose();
});

test("owner presentation updates do not stale previews and root invalidations stay scoped", async () => {
  const env = setup(), first = await env.show();
  env.service.presentation.fire(); assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true);
  const other = "file:///workspace/second.mod", otherDocument = doc(other);
  env.host.documents.set(other, otherDocument); env.host.editor = { document: otherDocument, selection: new Range(1, 0), setDecorations() {} };
  env.service.value = payload({ root_uri: other, navigation: [row({ written_locations: [target(other)] })], dependency_candidates: [other] });
  const second = await env.show(); env.service.changed.fire({ root: other, reason: "input" });
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
  env.activate(first); assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true);
  env.activate(second); assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
  env.registration.dispose(); env.previews.dispose();
});

test("pending preview checks the actual revision after a dependency notification", async () => {
  for (const changed of [true, false]) {
    const env = setup(), pending = deferred();
    env.service.executeHook = () => pending.promise;
    const showing = env.show(); await flush();
    env.service.changed.fire({ root: main, reason: "input" });
    if (changed) env.service.value.revision = "edited";
    pending.resolve(payload()); await showing;
    assert.ok(env.service.validations.some(call => call.revision === payload().revision));
    assert.equal(env.host.shown.length, changed ? 0 : 1);
    env.registration.dispose(); env.previews.dispose();
  }
});

test("initial preview discards old engine and native document contexts before exposing a session", async () => {
  for (const kind of ["restart", "edit", "owner", "active"]) {
    const env = setup(), pending = deferred(); env.service.executeHook = () => pending.promise;
    const showing = env.show(); await flush();
    if (kind === "restart") ++env.service.currentInstance;
    if (kind === "edit") env.edit();
    if (kind === "owner") env.service.root = uri("file:///other/root.mod");
    if (kind === "active") env.host.editor = undefined;
    pending.resolve(payload()); await showing;
    assert.equal(env.previews.sessions().length, 0, kind);
    assert.equal(env.host.shown.length, 0, kind);
    env.registration.dispose(); env.previews.dispose();
  }
});

test("source region hit testing rejects crossing selections and projects copy subranges", () => {
  const regions = [
    { id: "r0", effective_range: new Range(0, 0, 0, 5), written_location: target(main, new Range(2, 0, 2, 5)), kind: "copy" },
    { id: "r1", effective_range: new Range(0, 5, 0, 6), written_location: target(main, new Range(2, 5, 2, 8)), kind: "substitution" },
    { id: "r2", effective_range: new Range(1, 0, 1, 6), written_location: target(main, new Range(3, 0, 3, 8)), kind: "identifier" },
  ];
  assert.equal(previewRegionAt(regions, new Range(0, 0)).id, "r0");
  assert.equal(previewRegionAt(regions, new Range(0, 5)).id, "r1");
  assert.equal(previewRegionAt(regions, new Range(0, 6)), undefined);
  assert.equal(previewRegionAt(regions, new Range(0, 2, 0, 4)).id, "r0");
  assert.equal(previewRegionAt(regions, new Range(0, 2, 0, 6)), undefined);
  assert.equal(previewRegionAt(regions, new Range(1, 0, 1, 6)).id, "r2");
  assert.deepEqual(projectRegionTarget(regions[0], new Range(0, 1, 0, 3)).range, { start: { line: 2, character: 1 }, end: { line: 2, character: 3 } });
  assert.deepEqual(projectRegionTarget(regions[2], new Range(1, 1)).range, regions[2].written_location.range);
});

test("source edits during post-loader revalidation are rejected by the loaded document guard", async () => {
  const env = setup(); await env.show();
  let loaded;
  env.host.load = async value => { loaded = doc(value.toString()); return loaded; };
  let calls = 0;
  env.service.executeHook = () => {
    ++calls;
    if (calls === 3) ++loaded.version;
    return JSON.parse(JSON.stringify(env.service.value));
  };
  await env.run("goToWrittenSource"); assert.equal(env.service.jumps.length, 0);
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
  env.registration.dispose(); env.previews.dispose();
});

test("a superseded source load cannot stale a newer refresh for valid or invalid loaded documents", async () => {
  for (const kind of ["valid", "closed", "wrong-uri", "version", "range"]) {
    const env = setup(), session = await env.show(), held = deferred();
    env.host.load = () => held.promise;
    const oldNavigation = env.run("goToWrittenSource"); await flush();
    assert.equal(env.host.loads.length, 2, "the source load must be pending after both navigation checks");
    env.service.value = payload({ revision: "newer", effective_text: "model;\ny = 2;\nend;", navigation: [row({ id: "newer-row" })] });
    await env.run("refreshEffectiveModel");
    assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true);
    const loaded = doc(kind === "wrong-uri" ? "file:///wrong/model.mod" : main);
    if (kind === "closed") loaded.isClosed = true;
    if (kind === "version") ++loaded.version;
    if (kind === "range") loaded.text = "";
    held.resolve(loaded); await oldNavigation;
    assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true, kind);
    assert.equal(env.previews.sessions().at(-1).result.navigation[0].id, "newer-row"); assert.notEqual(session.uri.toString(), env.previews.sessions().at(-1).uri.toString()); assert.match(env.previews.sessions().at(-1).text, /y = 2/);
    assert.equal(env.service.jumps.length, 0); assert.equal(env.host.messages.length, 0);
    env.registration.dispose(); env.previews.dispose();
  }
});

test("a superseded post-loader validation cannot disable newly committed navigation", async () => {
  const env = setup(), session = await env.show(), held = deferred(), original = payload();
  let requests = 0;
  env.service.executeHook = () => ++requests === 3 ? held.promise : JSON.parse(JSON.stringify(env.service.value));
  const oldNavigation = env.run("goToWrittenSource"); await flush();
  assert.equal(requests, 3, "the post-loader validation must be pending");
  env.service.value = payload({ revision: "newer", effective_text: "model;\ny = 2;\nend;", navigation: [row({ id: "newer-row" })] });
  await env.run("refreshEffectiveModel");
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true);
  held.resolve(original); await oldNavigation;
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true);
  assert.equal(env.previews.sessions().at(-1).result.navigation[0].id, "newer-row"); assert.notEqual(session.uri.toString(), env.previews.sessions().at(-1).uri.toString()); assert.match(env.previews.sessions().at(-1).text, /y = 2/);
  assert.equal(env.service.jumps.length, 0); assert.equal(env.host.messages.length, 0);
  env.registration.dispose(); env.previews.dispose();
});

test("preview watcher patterns actually match literal bracket/brace candidates and filter unrelated names", async () => {
  for (const filename of ["[part].macro", "{part,other}.macro"]) for (const event of ["create", "change", "remove"]) {
    const env = setup(), candidate = uri(`file:///workspace/${filename}`);
    env.service.value.dependency_candidates.push(candidate.toString()); await env.show();
    assert.ok(env.host.watchers.every(watcher => matches(watcher.pattern, candidate)));
    for (const watcher of env.host.watchers) watcher[event].fire(uri("file:///workspace/unrelated.macro"));
    assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true);
    for (const watcher of env.host.watchers) watcher[event].fire(candidate);
    assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false, `${filename} ${event}`);
    env.registration.dispose(); env.previews.dispose();
  }
});

test("real client cancellation releases the initial preview proof on close", async () => {
  const env = await realClientSetup(); env.engine.hold = true;
  const session = await env.show(); assert.equal(env.engine.infos.length, 1);
  env.close(session); assert.equal(env.engine.infos[0].token.isCancellationRequested, true);
  env.engine.hold = false;
  const current = await env.service.revalidate(uri(main), "current", env.service.currentInstance, uri(main));
  assert.equal(current.revision, "current"); assert.equal(env.engine.infos.length, 2);
  env.engine.infos[0].reply.resolve(env.engine.snapshot()); await env.dispose();
});

test("a delayed root file observation after the initial proof requires Refresh before a source jump", async () => {
  const env = await realClientSetup(), show = vscode.window.showTextDocument;
  let observed = false;
  vscode.window.showTextDocument = async (document, options) => {
    if (!observed && document.uri.scheme === "dygnosis-effective") {
      await flush();
      assert.equal(env.engine.infos.length, 1, "the initial preview proof has completed");
      observed = true;
      // Replay native root-create delivery after its proof, before the preview
      // becomes active. The bytes and engine revision have not changed.
      env.service.invalidate(undefined, uri(main));
    }
    return show(document, options);
  };
  try {
    const session = await env.show();
    assert.equal(observed, true);
    assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
    const requests = env.engine.infos.length;
    await env.run("goToWrittenSource");
    assert.equal(env.host.editor.document, session.document, "stale mappings cannot reveal a source");
    assert.equal(env.engine.infos.length, requests, "an unavailable action does not silently refresh its mapping");
    await env.run("refreshEffectiveModel");
    assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true);
    assert.equal(session.result.revision, "current");
    await env.run("goToWrittenSource");
    assert.equal(env.host.editor.document, env.rootDocument);
    assert.deepEqual(env.host.shown.at(-1).options.selection, new Range(1, 0, 1, 3));
  } finally { vscode.window.showTextDocument = show; await env.dispose(); }
});

test("unrelated root notifications during source loading preserve the current preview proof", async context => {
  for (const interruptions of [1, 3, 4]) await context.test(`${interruptions} interruptions`, async () => {
    const env = await realClientSetup(), include = "file:///workspace/unopened.inc";
    let interrupted = 0, proofRequests = 0;
    try {
      env.engine.value = payload({ effective_text: "model;\ny = 3;\nend;", navigation: [row({ written_locations: [target(include, new Range(0, 0, 0, 3), null)] })], dependency_candidates: [main, include] });
      const session = await env.show();
      env.host.load = async value => {
        const loaded = doc(value.toString(), "y=3;\n"); env.host.documents.set(value.toString(), loaded); env.host.opened.fire(loaded);
        env.engine.value.navigation[0].written_locations[0].document_version = loaded.version;
        return loaded;
      };
      env.engine.infoHook = call => {
        if (!env.host.documents.has(include)) return false;
        ++proofRequests;
        if (interrupted) return false;
        void Promise.resolve().then(() => {
          for (; interrupted < interruptions; ++interrupted) env.service.invalidate("file:///workspace/other.mod");
          call.reply.resolve(env.engine.snapshot());
        });
        return true;
      };
      await env.run("goToWrittenSource");
      assert.equal(interrupted, interruptions);
      assert.equal(proofRequests, 1, "unrelated roots cannot discard a current source-jump proof");
      assert.equal(session.result.revision, "current");
      assert.equal(env.host.editor.document.uri.toString(), include);
      assert.deepEqual(env.host.shown.at(-1).options.selection, new Range(0, 0, 0, 3));
    } finally { await env.dispose(); }
  });
});

test("loader proof retries reject changed bytes and relevant hard input after an unrelated interruption", async context => {
  for (const change of ["revision", "source-version", "root-notification", "global-notification"]) await context.test(change, async () => {
    const env = await realClientSetup(), include = "file:///workspace/unopened.inc";
    let interrupted = false;
    try {
      env.engine.value = payload({ effective_text: "model;\ny = 3;\nend;", navigation: [row({ written_locations: [target(include, new Range(0, 0, 0, 3), null)] })], dependency_candidates: [main, include] });
      const session = await env.show(); let loaded;
      env.host.load = async value => {
        loaded = doc(value.toString(), "y=3;\n"); env.host.documents.set(value.toString(), loaded); env.host.opened.fire(loaded);
        env.engine.value.navigation[0].written_locations[0].document_version = loaded.version;
        return loaded;
      };
      env.engine.infoHook = call => {
        if (!loaded || interrupted) return false;
        interrupted = true;
        void Promise.resolve().then(() => {
          env.service.invalidate("file:///workspace/other.mod");
          if (change === "revision") { env.engine.value.revision = "changed"; env.engine.value.effective_text = "model;\ny = 4;\nend;"; }
          if (change === "source-version") { ++loaded.version; loaded.text = "y=4;\n"; env.host.edited.fire({ document: loaded, contentChanges: [{ text: loaded.text }] }); }
          if (change === "root-notification") env.service.invalidate(main);
          if (change === "global-notification") env.service.invalidate();
          call.reply.resolve(env.engine.snapshot());
        });
        return true;
      };
      await env.run("goToWrittenSource");
      assert.equal(interrupted, true);
      assert.equal(env.host.editor.document, session.document);
      assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
    } finally { await env.dispose(); }
  });
});

test("real client Refresh supersedes an unresolved initial proof without waiting for it", async () => {
  const env = await realClientSetup(); env.engine.hold = true;
  const session = await env.show(); env.engine.hold = false;
  env.engine.value = payload({ revision: "newer", effective_text: "model;\ny = 2;\nend;", navigation: [row({ id: "newer-row" })] });
  const refreshing = env.run("refreshEffectiveModel"); await flush();
  assert.equal(env.engine.infos[0].token.isCancellationRequested, true); assert.equal(env.engine.infos.length, 2);
  await refreshing; assert.equal(env.previews.sessions().at(-1).result.navigation[0].id, "newer-row"); assert.notEqual(session.uri.toString(), env.previews.sessions().at(-1).uri.toString());
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true);
  env.engine.infos[0].reply.resolve(env.engine.snapshot()); await env.dispose();
});

test("real client supersede and close cancel only obsolete proofs while two other preview refreshes remain current", async () => {
  const env = await realClientSetup(), first = await env.show(), second = await env.show(), third = await env.show();
  const baseline = env.engine.infos.length; env.engine.hold = true;
  env.activate(first); const obsoleteNavigation = env.run("goToWrittenSource"); await flush();
  assert.equal(env.engine.infos.length, baseline + 1);
  env.activate(second); const secondRefresh = env.run("refreshEffectiveModel"); await flush();
  env.activate(third); const thirdRefresh = env.run("refreshEffectiveModel"); await flush();
  assert.equal(env.engine.infos.length, baseline + 1, "both other views must be queued behind the active proof");
  env.activate(first); const obsoleteRefresh = env.run("refreshEffectiveModel"); await flush();
  assert.equal(env.engine.infos[baseline].token.isCancellationRequested, true);
  assert.equal(env.engine.infos.length, baseline + 2, "the first live queued proof starts without the obsolete reply");
  env.close(first); await obsoleteNavigation; await obsoleteRefresh; await flush();
  assert.equal(env.engine.infos.length, baseline + 2); assert.equal(env.engine.infos[baseline + 1].token.isCancellationRequested, false);
  env.engine.infos[baseline + 1].reply.resolve(env.engine.snapshot()); await secondRefresh; await flush(); const updatedSecond = env.previews.sessions().at(-1);
  assert.equal(env.engine.infos.length, baseline + 3); assert.equal(env.engine.infos[baseline + 2].token.isCancellationRequested, false);
  env.engine.infos[baseline + 2].reply.resolve(env.engine.snapshot()); await thirdRefresh; const updatedThird = env.previews.sessions().at(-1);
  env.activate(updatedSecond); assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true);
  env.activate(updatedThird); assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true);
  assert.equal(env.engine.infos.length, baseline + 3, "the closed view's queued proof never starts");
  env.engine.infos[baseline].reply.resolve(env.engine.snapshot()); await env.dispose();
});

test("real client opens an unchanged unopened include despite load-time input observations", async context => {
  for (const observation of ["metadata", "file"]) await context.test(observation, async () => {
    const env = await realClientSetup(), include = "file:///workspace/unopened.inc";
    try {
      env.engine.value = payload({ effective_text: "model;\ny = 3;\nend;", navigation: [row({ written_locations: [target(include, new Range(0, 0, 0, 3), null)] })], dependency_candidates: [main, include] });
      await env.show();
      env.host.load = async value => {
        const loaded = doc(value.toString(), "y=3;\n"); env.host.documents.set(value.toString(), loaded);
        env.engine.value.navigation[0].written_locations[0].document_version = loaded.version;
        env.host.opened.fire(loaded);
        if (observation === "metadata") env.host.edited.fire({ document: loaded, contentChanges: [] });
        else for (const watcher of [...env.host.watchers]) watcher.create.fire(loaded.uri);
        return loaded;
      };
      await env.run("goToWrittenSource");
      assert.equal(env.host.editor.document.uri.toString(), include, observation);
      assert.equal(env.host.shown.at(-1).options.viewColumn, vscode.ViewColumn.Beside);
    } finally { await env.dispose(); }
  });
});

test("changed disk or unsaved include bytes cannot use the old source mapping", async () => {
  for (const change of ["disk", "unsaved"]) {
    const env = await realClientSetup(), include = "file:///workspace/unopened.inc";
    try {
      env.engine.value = payload({ effective_text: "model;\ny = 3;\nend;", navigation: [row({ written_locations: [target(include, new Range(0, 0, 0, 3), null)] })], dependency_candidates: [main, include] });
      const session = await env.show(); let loaded;
      env.host.load = async value => {
        loaded = doc(value.toString(), "y=4;\n", change === "unsaved" ? 2 : 1); loaded.isDirty = change === "unsaved";
        env.host.documents.set(value.toString(), loaded); env.host.opened.fire(loaded);
        env.engine.value.revision = "changed"; env.engine.value.effective_text = "model;\ny = 4;\nend;";
        env.engine.value.navigation[0].written_locations[0].document_version = loaded.version;
        for (const watcher of [...env.host.watchers]) watcher.change.fire(loaded.uri);
        if (change === "unsaved") env.host.edited.fire({ document: loaded, contentChanges: [{ text: loaded.text }] });
        return loaded;
      };
      await env.run("goToWrittenSource");
      assert.equal(env.host.editor.document, session.document, change);
      assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
      env.host.load = async () => loaded;
      await env.run("refreshEffectiveModel"); await env.run("goToWrittenSource");
      assert.equal(env.host.editor.document.uri.toString(), include, "Refresh may navigate the newly observed source version");
    } finally { await env.dispose(); }
  }
});

test("interleaved filesystem observations retry fresh proofs within a fixed bound", async () => {
  for (const observations of [3, 4]) {
    const env = await realClientSetup(), include = "file:///workspace/unopened.inc";
    try {
      env.engine.value = payload({ effective_text: "model;\ny = 3;\nend;", navigation: [row({ written_locations: [target(include, new Range(0, 0, 0, 3), null)] })], dependency_candidates: [main, include] });
      const session = await env.show(), baseline = env.engine.infos.length; let remaining = observations;
      env.host.load = async value => {
        const loaded = doc(value.toString(), "y=3;\n"); env.host.documents.set(value.toString(), loaded); env.host.opened.fire(loaded);
        env.engine.value.navigation[0].written_locations[0].document_version = loaded.version;
        return loaded;
      };
      env.engine.infoHook = () => {
        if (!env.host.documents.has(include) || remaining === 0) return false;
        --remaining;
        for (const watcher of [...env.host.watchers]) watcher.change.fire(uri(include));
        assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false, "actions stay unavailable until a stable proof");
        return true;
      };
      await env.run("goToWrittenSource");
      assert.equal(env.engine.infos.length, baseline + 6, "two pre-load proofs and no more than four post-load attempts");
      assert.equal(env.host.editor.document === session.document, observations === 4);
      if (observations === 3) assert.equal(env.host.editor.document.uri.toString(), include);
      else assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
    } finally { await env.dispose(); }
  }
});

test("new-epoch independent callers remain current while the source loader retries an obsolete filesystem proof", async () => {
  const env = await realClientSetup(), include = "file:///workspace/unopened.inc";
  try {
    env.engine.value = payload({ effective_text: "model;\ny = 3;\nend;", navigation: [row({ written_locations: [target(include, new Range(0, 0, 0, 3), null)] })], dependency_candidates: [main, include] });
    await env.show(); let held;
    env.host.load = async value => {
      const loaded = doc(value.toString(), "y=3;\n"); env.host.documents.set(value.toString(), loaded); env.host.opened.fire(loaded);
      env.engine.value.navigation[0].written_locations[0].document_version = loaded.version; return loaded;
    };
    env.engine.infoHook = call => { if (!held && env.host.documents.has(include)) { held = call; return true; } return false; };
    const jump = env.run("goToWrittenSource"); await flush(); assert.ok(held);
    for (const watcher of [...env.host.watchers]) watcher.change.fire(uri(include));
    const first = env.service.revalidate(uri(main), "current", env.service.currentInstance, uri(main));
    const second = env.service.revalidate(uri(main), "current", env.service.currentInstance, uri(main));
    assert.equal((await first).revision, "current"); assert.equal((await second).revision, "current"); await jump;
    assert.equal(held.token.isCancellationRequested, true); assert.equal(env.host.editor.document.uri.toString(), include);
    held.reply.resolve(env.engine.snapshot());
  } finally { await env.dispose(); }
});

test("Refresh still supersedes a source load made unavailable by filesystem observations", async () => {
  const env = await realClientSetup(), include = "file:///workspace/unopened.inc", held = deferred();
  try {
    env.engine.value = payload({ effective_text: "model;\ny = 3;\nend;", navigation: [row({ written_locations: [target(include, new Range(0, 0, 0, 3), null)] })], dependency_candidates: [main, include] });
    const session = await env.show(); let loaded;
    env.host.load = value => {
      loaded = doc(value.toString(), "y=3;\n"); env.host.documents.set(value.toString(), loaded); env.host.opened.fire(loaded);
      env.engine.value.navigation[0].written_locations[0].document_version = loaded.version;
      for (const watcher of [...env.host.watchers]) watcher.change.fire(loaded.uri);
      return held.promise;
    };
    const oldJump = env.run("goToWrittenSource"); await flush();
    assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
    await env.run("refreshEffectiveModel"); held.resolve(loaded); await oldJump;
    assert.equal(env.host.editor.document, env.previews.sessions().at(-1).document); assert.notEqual(env.host.editor.document, session.document); assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true);
    assert.equal(session.result.navigation[0].written_locations[0].document_version, null, "old captured mapping is unchanged");
    assert.equal(env.previews.sessions().at(-1).result.navigation[0].written_locations[0].document_version, 1);
  } finally { await env.dispose(); }
});

test("hard input changes still cancel a source load awaiting filesystem revalidation", async () => {
  for (const input of ["text", "settings", "restart", "close"]) {
    const env = await realClientSetup(), include = "file:///workspace/unopened.inc", held = deferred();
    try {
      env.engine.value = payload({ effective_text: "model;\ny = 3;\nend;", navigation: [row({ written_locations: [target(include, new Range(0, 0, 0, 3), null)] })], dependency_candidates: [main, include] });
      const session = await env.show(); let loaded;
      env.host.load = value => {
        loaded = doc(value.toString(), "y=3;\n"); env.host.documents.set(value.toString(), loaded); env.host.opened.fire(loaded);
        env.engine.value.navigation[0].written_locations[0].document_version = loaded.version;
        for (const watcher of [...env.host.watchers]) watcher.change.fire(loaded.uri);
        return held.promise;
      };
      const jump = env.run("goToWrittenSource"); await flush();
      assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
      if (input === "text") { ++loaded.version; env.host.edited.fire({ document: loaded, contentChanges: [{ text: "y=3;\n" }] }); }
      if (input === "settings") env.host.configured.fire({ affectsConfiguration: () => true });
      if (input === "restart") await env.service.restart();
      if (input === "close") env.close(session);
      held.resolve(loaded); await jump;
      assert.notEqual(env.host.editor.document.uri.toString(), include, input);
      assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
    } finally { await env.dispose(); }
  }
});

test("a filesystem change after proof completion cannot reveal the source from the old input revision", async () => {
  const env = await realClientSetup(), include = "file:///workspace/unopened.inc", dependency = "file:///workspace/other.macro";
  try {
    env.engine.value = payload({ effective_text: "model;\ny = 3;\nend;", navigation: [row({ written_locations: [target(include, new Range(0, 0, 0, 3), null)] })], dependency_candidates: [main, include, dependency] });
    const session = await env.show(); let injected = false;
    env.host.load = async value => {
      const loaded = doc(value.toString(), "y=3;\n"); env.host.documents.set(value.toString(), loaded); env.host.opened.fire(loaded);
      env.engine.value.navigation[0].written_locations[0].document_version = loaded.version;
      return loaded;
    };
    const original = env.service.revalidate.bind(env.service);
    env.service.revalidate = async (...args) => {
      const info = await original(...args);
      if (env.host.documents.has(include) && !injected) {
        // Let validated() finish its synchronous proof checks, then deliver the
        // file event before the awaiting native loader guard resumes.
        void Promise.resolve().then(() => Promise.resolve().then(() => {
          injected = true; env.engine.value.revision = "late-changed";
          env.engine.value.effective_text = "model;\ny = 4;\nend;";
          for (const watcher of [...env.host.watchers]) watcher.change.fire(uri(dependency));
        }));
      }
      return info;
    };
    await env.run("goToWrittenSource");
    assert.equal(injected, true);
    assert.equal(env.host.editor.document, session.document, "the just-completed old proof must not reveal a source");
    env.activate(session);
    assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false, "the late observation must keep the preview stale");
  } finally { await env.dispose(); }
});

test("a filesystem change after the loader guard completes is rechecked before source reveal", async () => {
  const env = await realClientSetup(), include = "file:///workspace/unopened.inc", dependency = "file:///workspace/other.macro";
  try {
    env.engine.value = payload({ effective_text: "model;\ny = 3;\nend;", navigation: [row({ written_locations: [target(include, new Range(0, 0, 0, 3), null)] })], dependency_candidates: [main, include, dependency] });
    const session = await env.show(); let injected = false;
    env.host.load = async value => {
      const loaded = doc(value.toString(), "y=3;\n"); env.host.documents.set(value.toString(), loaded); env.host.opened.fire(loaded);
      env.engine.value.navigation[0].written_locations[0].document_version = loaded.version;
      return loaded;
    };
    const original = env.service.revalidate.bind(env.service);
    env.service.revalidate = async (...args) => {
      const info = await original(...args);
      if (env.host.documents.has(include) && !injected) {
        void Promise.resolve().then(() => Promise.resolve().then(() => Promise.resolve().then(() => {
          injected = true; env.engine.value.revision = "late-changed";
          env.engine.value.effective_text = "model;\ny = 4;\nend;";
          for (const watcher of [...env.host.watchers]) watcher.change.fire(uri(dependency));
        })));
      }
      return info;
    };
    await env.run("goToWrittenSource"); assert.equal(injected, true);
    assert.equal(env.host.editor.document, session.document);
    env.activate(session); assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
  } finally { await env.dispose(); }
});

test("the final guard decision rejects late loaded-version, closed and dirty changes", async () => {
  for (const change of ["version", "closed", "dirty"]) {
    const env = await realClientSetup(), include = "file:///workspace/unopened.inc";
    try {
      env.engine.value = payload({ effective_text: "model;\ny = 3;\nend;", navigation: [row({ written_locations: [target(include, new Range(0, 0, 0, 3), null)] })], dependency_candidates: [main, include] });
      const session = await env.show(); let loaded, injected = false;
      env.host.load = async value => {
        loaded = doc(value.toString(), "y=3;\n"); env.host.documents.set(value.toString(), loaded); env.host.opened.fire(loaded);
        env.engine.value.navigation[0].written_locations[0].document_version = loaded.version; return loaded;
      };
      const original = env.service.revalidate.bind(env.service);
      env.service.revalidate = async (...args) => {
        const info = await original(...args);
        if (loaded && !injected) {
          void Promise.resolve().then(() => Promise.resolve().then(() => Promise.resolve().then(() => {
            injected = true;
            if (change === "version") ++loaded.version;
            if (change === "closed") loaded.isClosed = true;
            if (change === "dirty") loaded.isDirty = true;
          })));
        }
        return info;
      };
      await env.run("goToWrittenSource"); assert.equal(injected, true);
      assert.equal(env.host.editor.document, session.document, change);
    } finally { await env.dispose(); }
  }
});

test("macro tint uses complete source ranges and skips a stale incomplete label", () => {
  const range = { start: { line: 1, character: 0 }, end: { line: 1, character: 4 } };
  const text = "var y;\nbeta\n";
  const parsed = parsePreviewNavigation({
    effective_text: text,
    navigation_schema_version: 1,
    root_uri: main,
    revision: "abc",
    document_version: 1,
    complete: true,
    navigation: [],
    dependency_candidates: [main],
    macro_ranges: [range],
  }, vscode.Uri.parse(main));
  const document = { getText: () => text, lineCount: 3 };
  const applied = macroTintRanges(parsed, document, text);
  assert.equal(applied.length, 1);
  assert.deepEqual(applied[0], new Range(1, 0, 1, 4));
  const labelled = "// INCOMPLETE EXPANSION — this preview is partial.\n" + text;
  const shifted = macroTintRanges(parsed, { getText: () => labelled, lineCount: 4 }, labelled);
  assert.equal(shifted[0].start.line, 2);
  assert.deepEqual(macroTintRanges({ ...parsed, complete: false }, document, text), []);
  assert.deepEqual(macroTintRanges(parsed, document, "stale"), []);
});

test("macro tint toggles preserve source jumps and restore decoration without Refresh", async () => {
  const env = setup();
  env.service.client.initializeResult.capabilities.experimental.dygnosis.effectivePreview.macro_ranges = true;
  env.service.value.macro_ranges = [new Range(1, 0, 1, 5)];
  const session = await env.show(); env.activate(session);
  const paints = [];
  env.host.editor.setDecorations = (_type, ranges) => paints.push(ranges);
  env.host.active.fire();
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true);
  const count = env.service.requests.length;
  const event = { affectsConfiguration: key => ["dynare", "dynare.effectiveModel.macroTint"].includes(key) };
  env.host.settings["effectiveModel.macroTint"] = false;
  env.host.configured.fire(event);
  assert.deepEqual(paints.at(-1), []);
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true);
  env.host.settings["effectiveModel.macroTint"] = true;
  env.host.configured.fire(event);
  assert.equal(paints.at(-1).length, 1);
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true);
  assert.equal(env.service.requests.length, count);
  for (const setting of ["outline.activity", "nameDetails.tex", "parameterValueHints"]) {
    env.host.configured.fire({ affectsConfiguration: key => ["dynare", `dynare.${setting}`, `dynare.${setting.split(".")[0]}`].includes(key) });
    assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), true, `${setting} preserves source navigation`);
    assert.equal(env.service.requests.length, count, `${setting} needs no expansion`);
  }
  env.host.configured.fire({ affectsConfiguration: key => ["dynare", "dynare.effectiveModel.macroTint", "dynare.searchPaths"].includes(key) });
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false, "simultaneous input changes still invalidate");
  env.registration.dispose(); env.previews.dispose();
});

test("every UTF-16 subrange of copied preview text lands on the same written characters", () => {
  // Guards projection across CR-only lines, different first columns, and surrogate pairs.
  const point = text => {
    const lines = text.split(/\r\n|\r|\n/);
    return { line: lines.length - 1, character: lines.at(-1).length };
  };
  for (const newline of ["\n", "\r", "\r\n"]) {
    const body = ["x", "🌙", newline, "e", "\u0301", newline, newline, "Z"];
    for (const prefix of ["", "🌙 ", "var x;" + newline + "  "]) {
      const original = "model;" + newline + "  y = ";
      const marks = Array.from({ length: body.length + 1 }, (_, i) => body.slice(0, i).join(""));
      const span = text => ({ start: point(text), end: point(text + body.join("")) });
      const region = { id: "copy", kind: "copy", effective_range: span(prefix), written_location: target(main, span(original)) };
      const model = parsePreviewNavigation(payload({ effective_text: prefix + body.join("") + ";", navigation: [],
        source_navigation_schema_version: 1, source_navigation: [region] }), uri(main));
      for (const left of marks) for (const right of marks) {
        if (right.length < left.length || left === marks.at(-1)) continue;
        const selection = { start: point(prefix + left), end: point(prefix + right) };
        const match = previewRegionAt(model.source_navigation, selection);
        assert.deepEqual(projectRegionTarget(match, selection), target(main, {
          start: point(original + left), end: point(original + right),
        }), JSON.stringify({ prefix, left, right }));
      }
    }
  }
});

test("source hits agree with unique containment across gaps, overlaps and unordered engines", () => {
  // Guards silently navigating to the wrong origin when display ranges are ambiguous.
  const ranges = [[0, 2], [2, 4], [5, 7], [7, 9]];
  for (const layout of [ranges, [...ranges].reverse(), [...ranges, [1, 7]], [[0, 2], [0, 2], [3, 9]], []]) {
    const regions = layout.map(([a, b], index) => ({ id: String(index), effective_range: new Range(0, a, 0, b),
      written_location: target(main, new Range(1, a, 1, b)), kind: "copy" }));
    const model = parsePreviewNavigation(payload({ effective_text: "0123456789", navigation: [],
      source_navigation_schema_version: 1, source_navigation: regions }), uri(main));
    for (let start = 0; start <= 10; ++start) for (let end = start; end <= 10; ++end) {
      const possible = layout.flatMap(([a, b], index) => a <= start && start < b && end <= b ? [String(index)] : []);
      assert.equal(previewRegionAt(model.source_navigation, new Range(0, start, 0, end))?.id,
        possible.length === 1 ? possible[0] : undefined, JSON.stringify({ layout, start, end }));
    }
  }
});

test("moving the cursor updates source availability without repainting an unchanged expansion", async () => {
  // Guards sending the whole document's macro decoration list to VS Code on every selection.
  const env = setup();
  env.service.client.initializeResult.capabilities.experimental.dygnosis.effectivePreview.macro_ranges = true;
  env.service.value.macro_ranges = [new Range(1, 0, 1, 5)];
  const session = await env.show(); env.activate(session);
  const paints = [];
  env.host.editor.setDecorations = (_type, ranges) => paints.push(ranges);
  env.host.active.fire();
  assert.deepEqual(paints.at(-1), [{ range: new Range(1, 0, 1, 5) }]);
  paints.length = 0;
  for (const line of [0, 1, 2, 1]) {
    env.host.editor.selection = new Range(line, 0);
    env.host.selection.fire({ textEditor: env.host.editor });
    assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), line === 1);
  }
  assert.deepEqual(paints, []);
  env.edit();
  assert.deepEqual(paints.at(-1), []);
  assert.equal(env.host.contexts.get("dygnosis.previewWrittenSource"), false);
  env.registration.dispose(); env.previews.dispose();
});
