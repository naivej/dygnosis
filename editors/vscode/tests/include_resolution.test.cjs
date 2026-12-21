const test = require("node:test");
const assert = require("node:assert/strict");
const Module = require("node:module");
let host;
class Disposable {
  constructor(fn = () => {}) { this.fn = fn; }
  dispose() { this.fn(); }
  static from(...items) { return new Disposable(() => items.forEach(item => item.dispose())); }
}
class Uri {
  constructor(value) { this.value = value; }
  toString() { return this.value; }
  static from({ scheme, path }) { return new Uri(scheme + ":" + path); }
  static parse(value) { return new Uri(value); }
}
class Range {
  constructor(line, character, endLine, endCharacter) {
    this.start = { line, character }; this.end = { line: endLine, character: endCharacter };
  }
}
const vscode = {
  Uri, Range, Disposable, ViewColumn: { Beside: 2 },
  DocumentLink: class { constructor(range, target) { this.range = range; this.target = target; } },
  commands: { registerCommand(id, fn) { host.commands.set(id, fn); return new Disposable(() => host.commands.delete(id)); } },
  window: {
    get activeTextEditor() { return host.editor; },
    async showTextDocument(document) { host.report = document; host.editor = { document }; },
    async showInformationMessage(message) { host.messages.push(message); },
  },
  workspace: {
    registerTextDocumentContentProvider(_, provider) { host.provider = provider; return new Disposable(); },
    onDidCloseTextDocument(fn) { host.close = fn; return new Disposable(); },
    async openTextDocument(uri) {
      return { uri, lineAt: line => ({ text: host.provider.provideTextDocumentContent(uri).split("\n")[line] }) };
    },
  },
  languages: { registerDocumentLinkProvider(_, provider) { host.links = provider; return new Disposable(); } },
};
const load = Module._load;
Module._load = function(id, ...args) {
  if (id === "vscode") return vscode;
  if (id === "../client/client") return { isAnalysisDocument: () => true };
  return load.call(this, id, ...args);
};
const { registerIncludeResolution, renderIncludeResolution } = require("../out/editor/include_resolution.js");
Module._load = load;
const loc = { uri: "file:///main.mod", range: { start: { line: 0, character: 0 }, end: { line: 0, character: 8 } } };
function setup() {
  const root = Uri.parse("file:///main.mod");
  const document = { uri: root, version: 1, isClosed: false };
  const selection = { start: loc.range.start, end: loc.range.start, active: loc.range.start };
  const result = { schema_version: 1, root_uri: root.toString(), document_uri: root.toString(), document_version: 1,
    revision: "r1", configuration: "Source", include_resolution: { directive: '@#include "a.inc"', location: loc,
      complete: false, message: "Partial evidence", executions: [1, 2].map(() => ({
        filename: "a.inc", target: loc, attempts: [{ path: "a.inc", origin: "root", result: "selected", location: loc }],
        values: [], include_chain: [],
      })) } };
  host = { commands: new Map(), messages: [], calls: 0, editor: { document, selection } };
  const service = { currentInstance: 1, client: { initializeResult: { capabilities: { experimental: { dygnosis: {
    includeResolution: { command: "dynare/explainIncludeResolution", schema_version: 1 },
  } } } } }, log() {}, async ensureStarted() {}, async rootForDocument() { return root; },
    onDidChangeAnalysis(fn) { host.change = fn; return new Disposable(); },
    async execute() { host.calls++; return globalThis.structuredClone(host.calls > 1 && host.fresh ? host.fresh : result); },
    async openLocation(target, _, guard) { if (await guard(document)) host.opened = target; },
  };
  const registration = registerIncludeResolution(service);
  return { result, document, registration, invoke: () => host.commands.get("dygnosis.explainIncludeResolution")() };
}
test("report retains repeated calls and incomplete evidence", () => {
  const state = setup();
  const report = renderIncludeResolution(state.result);
  assert.match(report.text, /Execution 1/);
  assert.match(report.text, /Execution 2/);
  assert.match(report.text, /Coverage is incomplete/);
  assert.equal(report.links.length, 5);
  state.registration.dispose();
});
test("links requery incomplete reports and reject changed revisions", async () => {
  const state = setup();
  await state.invoke();
  const uri = host.report.uri.toString();
  assert.ok(host.links.provideDocumentLinks(host.report).length);
  host.fresh = { ...state.result, revision: "r2" };
  await host.commands.get("dygnosis.openIncludeResolutionLocation")(uri, 0);
  assert.equal(host.opened, undefined);
  assert.match(host.messages[0], /changed/);
  state.registration.dispose();
});
test("closing a report removes its links and watcher", async () => {
  const state = setup();
  await state.invoke();
  host.close(host.report);
  assert.deepEqual(host.links.provideDocumentLinks(host.report), []);
  state.registration.dispose();
});
