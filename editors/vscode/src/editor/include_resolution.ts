import * as vscode from "vscode";
import { DygnosisClient, isAnalysisDocument } from "../client/client";
import { captureSelection, commandEditor } from "../client/editor_target";
import { location, Location, record, Range } from "../client/protocol";
import { refuse, runCommand } from "../client/refusal";

const scheme = "dygnosis-include-resolution";
const command = "dynare/explainIncludeResolution";
const follow = "dygnosis.openIncludeResolutionLocation";

interface Resolution {
  schema_version: 1; root_uri: string; document_uri: string; document_version: number;
  revision: string; configuration: string;
  include_resolution: {
    directive: string; location: Location; complete: boolean; message?: string;
    executions: {
      filename: string; target?: Location; cause?: string;
      attempts: { path: string; origin: string; result: string; location?: Location }[];
      values: { name: string; value: string; location?: Location; origin: string }[];
      include_chain: Location[]; context?: string;
    }[];
  };
}

function optionalString(value: unknown): boolean { return value === undefined || typeof value === "string"; }
function optionalLocation(value: unknown): boolean { return value === undefined || location(value); }
function parse(value: unknown): Resolution {
  if (!record(value) || value.schema_version !== 1 || typeof value.root_uri !== "string" ||
      typeof value.document_uri !== "string" || !Number.isSafeInteger(value.document_version) ||
      typeof value.revision !== "string" || !value.revision || typeof value.configuration !== "string" ||
      !record(value.include_resolution)) refuse("The engine returned an unsupported include resolution report.");
  const r = value.include_resolution;
  if (typeof r.directive !== "string" || !location(r.location) || typeof r.complete !== "boolean" || !optionalString(r.message) ||
      !Array.isArray(r.executions) || !r.executions.every(e => record(e) && typeof e.filename === "string" &&
        optionalLocation(e.target) && optionalString(e.cause) && optionalString(e.context) &&
        Array.isArray(e.attempts) && e.attempts.every(a => record(a) && typeof a.path === "string" &&
          typeof a.origin === "string" && typeof a.result === "string" && optionalLocation(a.location)) &&
        Array.isArray(e.values) && e.values.every(v => record(v) && typeof v.name === "string" &&
          typeof v.value === "string" && typeof v.origin === "string" && optionalLocation(v.location)) &&
        Array.isArray(e.include_chain) && e.include_chain.every(location))) {
    refuse("The engine returned an unsupported include resolution report.");
  }
  return value as unknown as Resolution;
}

/** Each link retains the engine's location and the precise line displaying it. */
export function renderIncludeResolution(result: Resolution): { text: string; links: { line: number; target: Location }[] } {
  const lines: string[] = [], links: { line: number; target: Location }[] = [];
  const clean = (s: string): string => s.replace(/[\r\n\0]/g, " ");
  const add = (text: string, target?: Location): void => {
    if (target) links.push({ line: lines.length, target });
    lines.push(clean(text));
  };
  const r = result.include_resolution;
  const first = r.executions[0];
  const selected = first?.attempts.find(a => a.result === "Selected")?.path ?? first?.target?.uri;
  if (r.executions.length > 1) add(`${r.executions.length} include executions`);
  else if (selected) add(`Resolved to ${selected}`, first.target);
  else add(first?.cause ?? r.message ?? "Include resolution");
  add(`Model: ${result.root_uri}`);
  add(`Configuration: ${result.configuration}`);
  add(`Directive: ${r.directive}`, r.location);
  if (!r.complete) add("Coverage is incomplete. Some execution details may be unavailable.");
  if (r.message && lines[0] !== r.message) add(r.message);
  if (!r.executions.length) add("No include executions were recorded.");
  r.executions.forEach((e, index) => {
    add("");
    add(`Execution ${index + 1}: ${e.filename}`);
    if (e.context) add(`  Context: ${e.context}`);
    if (e.target) add(`  Selected: ${e.target.uri}:${e.target.range.start.line + 1}`, e.target);
    if (e.cause && e.cause !== lines[0]) add(`  ${e.cause}`);
    e.include_chain.forEach(l => add(`  Included from: ${l.uri}:${l.range.start.line + 1}`, l));
    e.values.forEach(v => add(`  ${v.name} = ${v.value} (${v.origin})`, v.location));
    e.attempts.forEach(a => add(`  ${a.path} — ${a.origin}: ${a.result}`, a.location));
  });
  return { text: lines.join("\n") + "\n", links };
}

function sameLocation(a: Location, b: Location): boolean {
  return a.uri === b.uri && a.range.start.line === b.range.start.line &&
    a.range.start.character === b.range.start.character && a.range.end.line === b.range.end.line &&
    a.range.end.character === b.range.end.character;
}

interface Session {
  root: vscode.Uri; document: vscode.TextDocument; version: number; instance: number;
  args: unknown; result: Resolution; rendered: ReturnType<typeof renderIncludeResolution>;
  changed: boolean; watcher: vscode.Disposable;
}

export function registerIncludeResolution(service: DygnosisClient): vscode.Disposable {
  const sessions = new Map<string, Session>();
  let sequence = 0, disposed = false;
  const current = (s: Session): boolean => !disposed && !s.changed && !s.document.isClosed &&
    s.document.version === s.version && service.currentInstance === s.instance;
  const validRoot = async (s: Session): Promise<boolean> => current(s) &&
    (await service.rootForDocument(s.document))?.toString() === s.root.toString() && current(s);
  const provider = vscode.workspace.registerTextDocumentContentProvider(scheme, {
    provideTextDocumentContent(uri) { return sessions.get(uri.toString())?.rendered.text ?? "This include report is no longer available."; },
  });
  const links = vscode.languages.registerDocumentLinkProvider({ scheme }, {
    provideDocumentLinks(document) {
      const session = sessions.get(document.uri.toString());
      if (!session) return [];
      return session.rendered.links.map((link, index) => {
        const target = vscode.Uri.parse(`command:${follow}?${encodeURIComponent(JSON.stringify([document.uri.toString(), index]))}`);
        const range = new vscode.Range(link.line, 0, link.line, document.lineAt(link.line).text.length);
        return new vscode.DocumentLink(range, target);
      });
    },
  });
  const open = vscode.commands.registerCommand("dygnosis.explainIncludeResolution", (resource?: unknown) => runCommand(service, async () => {
    const editor = commandEditor(resource), document = editor?.document;
    if (!editor || !document || document.isClosed || !isAnalysisDocument(document)) refuse("Open a Dynare source file to explain an include.");
    const selection: Range = captureSelection(editor, "include directive"), version = document.version;
    const active = (): boolean => !disposed && !document.isClosed && document.version === version && vscode.window.activeTextEditor === editor;
    const root = await service.rootForDocument(document, true);
    if (!root) refuse("Choose a model owner for this include first.");
    await service.ensureStarted();
    const instance = service.currentInstance;
    const capabilities: unknown = service.client?.initializeResult?.capabilities.experimental;
    if (!record(capabilities) || !record(capabilities.dygnosis) || !record(capabilities.dygnosis.includeResolution) ||
        capabilities.dygnosis.includeResolution.command !== command || capabilities.dygnosis.includeResolution.schema_version !== 1)
      refuse("This engine cannot explain include resolution. Use the bundled engine or update Server Path.");
    let changed = false;
    let session: Session | undefined;
    const watcher = service.onDidChangeAnalysis(e => {
      if (e.root === root.toString()) { changed = true; if (session) session.changed = true; }
    });
    let retained = false;
    try {
      const args = { root_uri: root.toString(), document_uri: document.uri.toString(), document_version: version,
        position: selection.start, selection };
      if (!active() || changed) refuse("The source or model changed. Explain the include again.");
      const result = parse(await service.execute(command, [args]));
      session = { root, document, version, instance, args, result, rendered: renderIncludeResolution(result),
        changed, watcher };
      // Keep observing changes after the report opens.
      if (!active() || changed || !await validRoot(session) || !active() || result.root_uri !== args.root_uri ||
          result.document_uri !== args.document_uri || result.document_version !== version) refuse("The source or model changed. Explain the include again.");
      const uri = vscode.Uri.from({ scheme, path: `/${++sequence}/Include resolution` });
      sessions.set(uri.toString(), session);
      try {
        const report = await vscode.workspace.openTextDocument(uri);
        if (!active() || !current(session)) refuse("The source or model changed. Explain the include again.");
        await vscode.window.showTextDocument(report, { viewColumn: vscode.ViewColumn.Beside, preview: false });
        retained = true;
      } finally {
        if (!retained) sessions.delete(uri.toString());
      }
    } finally { if (!retained) watcher.dispose(); }
  }));
  const navigate = vscode.commands.registerCommand(follow, (uri: unknown, index: unknown) => runCommand(service, async () => {
    if (typeof uri !== "string" || typeof index !== "number" || !Number.isSafeInteger(index)) refuse("This include link is unavailable.");
    const s = sessions.get(uri), target = s?.rendered.links[index]?.target;
    if (!s || !target) refuse("This include report has closed.");
    const verify = async (): Promise<boolean> => {
      if (!await validRoot(s)) return false;
      const fresh = parse(await service.execute(command, [s.args]));
      return fresh.root_uri === s.result.root_uri && fresh.document_uri === s.result.document_uri &&
        fresh.document_version === s.version && fresh.revision === s.result.revision &&
        renderIncludeResolution(fresh).links.some(link => sameLocation(link.target, target)) && await validRoot(s);
    };
    if (!await verify()) refuse("The model or include location changed. Explain the include again.");
    await service.openLocation(target, s.root, async loaded => {
      const version = loaded.version;
      return await verify() && !loaded.isClosed && loaded.version === version && current(s);
    });
  }));
  const close = vscode.workspace.onDidCloseTextDocument(document => {
    const s = sessions.get(document.uri.toString());
    if (s) { s.watcher.dispose(); sessions.delete(document.uri.toString()); }
  });
  return vscode.Disposable.from(provider, links, open, navigate, close, { dispose() {
    disposed = true;
    for (const s of sessions.values()) s.watcher.dispose();
    sessions.clear();
  } });
}
