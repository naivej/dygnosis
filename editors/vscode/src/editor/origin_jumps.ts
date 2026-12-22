import { refuse, runCommand } from "../client/refusal";
import * as vscode from "vscode";
import type { DygnosisClient, InputInvalidation, NavigationGuard } from "../client/client";
import { sameWrittenLocation } from "./model_navigation";
import type { EffectivePreviewRegistry, EffectivePreviewSession } from "./preview";
import { appendMacroMessages, effectivePreviewArguments } from "./preview";
import { location, record } from "../client/protocol";
import type { Location, Position, Range } from "../client/protocol";
import { analysisSettingsChanged, booleanSetting, listSetting } from "../client/settings";
import { fileLabel } from "../client/failure";
import { commandEditor } from "../client/editor_target";
import { displayPath } from "../client/source_uri";

/** The input-only event and native placement option are integrated with 0.11.2. */
export interface OriginJumpClient extends Pick<DygnosisClient, "client" | "currentInstance" | "log" | "failure" | "revalidate" | "execute" | "output" | "onDidChangeAnalysis"> {
  readonly onDidInvalidate: vscode.Event<InputInvalidation>;
  openLocation(location: Location, root?: vscode.Uri, guard?: NavigationGuard, options?: { viewColumn?: vscode.ViewColumn; reuseOpen?: boolean }): Promise<void>;
}
export interface PreviewLocation extends Location { document_version: number | null }
export interface PreviewFrame {
  kind: string; variable: string | null; value: string | null;
  directive_locations: PreviewLocation[]; body_locations: PreviewLocation[];
}
export interface PreviewRow {
  id: string; statement_id: string; effective_range: Range; written_locations: PreviewLocation[];
  macro_frames: PreviewFrame[]; kind: "equation" | "local" | "static"; active: boolean;
  number: number | null; scope: "aggregate" | "heterogeneous"; dimension: string | null;
}
export interface SourceRegion {
  id: string; effective_range: Range; written_location: PreviewLocation;
  kind: "copy" | "substitution" | "identifier";
}
export interface PreviewNavigation {
  hasOrigins: boolean;
  effective_text: string; navigation_schema_version: 1; root_uri: string; revision: string;
  document_version: number | null; complete: boolean; navigation: PreviewRow[]; dependency_candidates: string[];
  source_navigation_schema_version?: 1; source_navigation?: readonly SourceRegion[];
  macro_ranges?: Range[];
}
function natural(value: unknown): value is number { return typeof value === "number" && Number.isSafeInteger(value) && value >= 0; }
function version(value: unknown): boolean { return value === null || natural(value); }
function nullableString(value: unknown): boolean { return value === null || typeof value === "string"; }
function nativeUri(value: unknown): value is string {
  if (typeof value !== "string") return false;
  try { const uri = vscode.Uri.parse(value); return ["file", "untitled"].includes(uri.scheme) && !uri.query && !uri.fragment; }
  catch { return false; }
}
function source(value: unknown): value is PreviewLocation { return location(value) && nativeUri(value.uri) && record(value) && version(value.document_version); }
function sources(value: unknown): value is PreviewLocation[] { return Array.isArray(value) && value.every(source); }
function before(left: Position, right: Position): boolean { return left.line < right.line || (left.line === right.line && left.character < right.character); }
function boundedRange(value: unknown, lines: string[]): value is Range {
  if (!record(value) || !location({ uri: "", range: value })) return false;
  const range = value as unknown as Range;
  const bounded = (position: Position): boolean => {
    const line = lines[position.line];
    if (line === undefined || position.character > line.length) return false;
    // A UTF-16 coordinate cannot bisect one Unicode character.
    const previous = line.charCodeAt(position.character - 1), next = line.charCodeAt(position.character);
    return !(previous >= 0xd800 && previous <= 0xdbff && next >= 0xdc00 && next <= 0xdfff);
  };
  return before(range.start, range.end) && bounded(range.start) && bounded(range.end);
}
function sameUri(left: string, right: string): boolean {
  const range = { start: { line: 0, character: 0 }, end: { line: 0, character: 0 } };
  return sameWrittenLocation({ uri: left, range }, { uri: right, range });
}
// Only the validator can prove order for an immutable preview. Earlier engines
// may supply overlapping regions, where any second match must disable the jump.
const orderedRegions = new WeakSet<readonly SourceRegion[]>();
function parseSourceRegions(value: unknown, lines: string[]): readonly SourceRegion[] | undefined {
  if (!Array.isArray(value)) return undefined;
  const ids = new Set<string>();
  const regions: SourceRegion[] = [];
  let ordered = true;
  for (const row of value) {
    if (!record(row) || typeof row.id !== "string" || !row.id || ids.has(row.id) || !boundedRange(row.effective_range, lines) ||
        !source(row.written_location) || !["copy", "substitution", "identifier"].includes(String(row.kind))) return undefined;
    if (ordered && regions.length && before(row.effective_range.start, regions[regions.length - 1].effective_range.end)) ordered = false;
    ids.add(row.id);
    regions.push(row as unknown as SourceRegion);
  }
  if (ordered) orderedRegions.add(regions);
  return regions;
}
function parseMacroRanges(value: unknown, lines: string[]): Range[] | undefined {
  if (!Array.isArray(value)) return undefined;
  const ranges: Range[] = [];
  for (const row of value) {
    if (!boundedRange(row, lines)) return undefined;
    ranges.push(row);
  }
  return ranges;
}
/** Malformed supported data is a feature failure; old engines keep their text preview. */
export function parsePreviewNavigation(value: unknown, root: vscode.Uri): PreviewNavigation {
  const bad = (): never => { throw new Error("Unsupported or invalid effective-model navigation. Update dynare.serverPath or use the bundled binary."); };
  if (!record(value) || value.navigation_schema_version !== 1 || !nativeUri(value.root_uri) || !sameUri(value.root_uri, root.toString()) ||
      typeof value.effective_text !== "string" || typeof value.revision !== "string" || !value.revision || !version(value.document_version) ||
      typeof value.complete !== "boolean" || !Array.isArray(value.dependency_candidates) || !value.dependency_candidates.every(nativeUri) ||
      !Array.isArray(value.navigation)) return bad();
  const lines = value.effective_text.split(/\r\n|\r|\n/), ids = new Set<string>();
  let hasOrigins = false;
  for (const row of value.navigation) {
    if (!record(row) || typeof row.id !== "string" || !row.id || ids.has(row.id) || typeof row.statement_id !== "string" || !row.statement_id ||
        !boundedRange(row.effective_range, lines) || !sources(row.written_locations) || !["equation", "local", "static"].includes(String(row.kind)) ||
        typeof row.active !== "boolean" || !(row.number === null || (natural(row.number) && row.number > 0)) ||
        !["aggregate", "heterogeneous"].includes(String(row.scope)) || !nullableString(row.dimension) || !Array.isArray(row.macro_frames) ||
        !row.macro_frames.every(frame => record(frame) && typeof frame.kind === "string" && !!frame.kind && nullableString(frame.variable) &&
          nullableString(frame.value) && sources(frame.directive_locations) && sources(frame.body_locations))) return bad();
    hasOrigins ||= row.written_locations.length > 0;
    ids.add(row.id);
  }
  if (!value.complete && value.navigation.length) return bad();
  let macro_ranges: Range[] | undefined;
  if (value.macro_ranges !== undefined) {
    macro_ranges = parseMacroRanges(value.macro_ranges, lines);
    if (!macro_ranges || (!value.complete && macro_ranges.length)) return bad();
  }
  if (value.source_navigation_schema_version !== undefined || value.source_navigation !== undefined) {
    if (value.source_navigation_schema_version !== 1) return bad();
    const regions = parseSourceRegions(value.source_navigation, lines);
    if (!regions || (!value.complete && regions.length)) return bad();
    return { ...(value as unknown as PreviewNavigation), source_navigation_schema_version: 1, source_navigation: regions, macro_ranges, hasOrigins: regions.length > 0 };
  }
  return { ...(value as unknown as PreviewNavigation), macro_ranges, hasOrigins };
}
/** A selection crossing several mapped rows has no unambiguous source action. */
export function previewRowAt(rows: PreviewRow[], selection: Range): PreviewRow | undefined {
  const empty = !before(selection.start, selection.end);
  const matches = rows.filter(row => empty
    ? !before(selection.start, row.effective_range.start) && before(selection.start, row.effective_range.end)
    : before(selection.start, row.effective_range.end) && before(row.effective_range.start, selection.end));
  return matches.length === 1 ? matches[0] : undefined;
}
/** Half-open region hit test; a nonempty selection must fit inside one region. */
export function previewRegionAt(regions: readonly SourceRegion[], selection: Range): SourceRegion | undefined {
  const empty = !before(selection.start, selection.end);
  const contains = (range: Range): boolean => !before(selection.start, range.start) &&
    (empty ? before(selection.start, range.end) : !before(range.end, selection.end));
  if (orderedRegions.has(regions)) {
    let low = 0, high = regions.length;
    while (low < high) {
      const mid = Math.floor((low + high) / 2);
      if (before(selection.start, regions[mid].effective_range.end)) high = mid;
      else low = mid + 1;
    }
    const hit = regions[low];
    return hit && contains(hit.effective_range) ? hit : undefined;
  }
  let match: SourceRegion | undefined;
  for (const region of regions) if (contains(region.effective_range)) {
    if (match) return undefined;
    match = region;
  }
  return match;
}
function supportsNavigation(service: OriginJumpClient): boolean {
  const experimental: unknown = service.client?.initializeResult?.capabilities.experimental;
  return record(experimental) && record(experimental.dygnosis) && record(experimental.dygnosis.effectivePreview) &&
    experimental.dygnosis.effectivePreview.command === "dynare/showEffectiveModel" &&
    experimental.dygnosis.effectivePreview.navigation_schema_version === 1 && experimental.dygnosis.effectivePreview.dependency_candidates === true;
}
function supportsMacroRanges(service: OriginJumpClient): boolean {
  const experimental: unknown = service.client?.initializeResult?.capabilities.experimental;
  return supportsNavigation(service) && record(experimental) && record(experimental.dygnosis) &&
    record(experimental.dygnosis.effectivePreview) && experimental.dygnosis.effectivePreview.macro_ranges === true;
}
/** Map validated payload ranges onto the preview document, skipping the incomplete label. */
export function macroTintRanges(payload: PreviewNavigation, document: vscode.TextDocument, sessionText: string): vscode.Range[] {
  if (!payload.complete || !payload.macro_ranges?.length || document.getText() !== sessionText) return [];
  const label = "// INCOMPLETE EXPANSION — this preview is partial.\n";
  const offset = sessionText.startsWith(label) ? label.split("\n").length - 1 : 0;
  // Complete source-layout payloads never carry the incomplete label; keep the
  // offset path so a mismatched stale session cannot tint the label line.
  return payload.macro_ranges.flatMap(range => {
    const startLine = range.start.line + offset, endLine = range.end.line + offset;
    if (startLine >= document.lineCount || endLine >= document.lineCount) return [];
    return [new vscode.Range(startLine, range.start.character, endLine, range.end.character)];
  });
}
function loadedVersion(uri: string): number | null {
  return vscode.workspace.textDocuments.find(document => sameUri(document.uri.toString(), uri))?.version ?? null;
}
function targetFitsDocument(target: PreviewLocation, document: vscode.TextDocument): boolean {
  return [target.range.start, target.range.end].every(position => {
    if (position.line >= document.lineCount) return false;
    const line = document.lineAt(position.line).text;
    if (position.character > line.length) return false;
    const previous = line.charCodeAt(position.character - 1), next = line.charCodeAt(position.character);
    return !(previous >= 0xd800 && previous <= 0xdbff && next >= 0xdc00 && next <= 0xdfff);
  });
}
function sourceLabel(target: PreviewLocation): string { return `${displayPath(vscode.workspace.asRelativePath(vscode.Uri.parse(target.uri)))}:${String(target.range.start.line + 1)}`; }
function rowLabel(row: PreviewRow): string {
  return `${row.scope === "aggregate" ? "Aggregate" : `Dimension ${row.dimension ?? "(unnamed)"}`} · ${row.number === null ? row.kind : `Equation ${String(row.number)}`} · Preview line ${String(row.effective_range.start.line + 1)}`;
}
interface SourcePick extends vscode.QuickPickItem { target: PreviewLocation }
export function writtenSourcePicks(row: PreviewRow): SourcePick[] {
  return row.written_locations.map(target => ({ label: sourceLabel(target), description: rowLabel(row), target }));
}
/** Copied text has identical line breaks and UTF-16 lengths. Only the first
 * line's column changes. Substitutions and identifiers select the whole target. */
export function projectRegionTarget(region: SourceRegion, selection: Range): PreviewLocation {
  const target = region.written_location;
  if (region.kind !== "copy") return target;
  const { start, end } = region.effective_range;
  const project = (position: Position): Position => {
    const point = before(position, start) ? start : before(end, position) ? end : position;
    const lines = point.line - start.line;
    return { line: target.range.start.line + lines,
      character: lines === 0 ? target.range.start.character + (point.character - start.character) : point.character };
  };
  const left = project(selection.start);
  return { ...target, range: { start: left, end: before(selection.start, selection.end) ? project(selection.end) : left } };
}
interface State {
  session: EffectivePreviewSession; payload?: PreviewNavigation; instance: number; stale: boolean; closed: boolean;
  epoch: number; operation: number; cancellation?: vscode.CancellationTokenSource; subscriptions: vscode.Disposable[]; watchers: vscode.Disposable[];
  fileEpoch: number; loadingOperation?: number; pendingFile: boolean; refreshOnReveal?: boolean;
  refreshTimer?: ReturnType<typeof setTimeout>; refreshAttempts?: number;
}
export function registerOriginJumps(service: OriginJumpClient, previews: EffectivePreviewRegistry): vscode.Disposable {
  const states = new Map<EffectivePreviewSession, State>();
  let disposed = false;
  const macroDecoration = vscode.window.createTextEditorDecorationType({
    isWholeLine: false,
    rangeBehavior: vscode.DecorationRangeBehavior.ClosedClosed,
    backgroundColor: new vscode.ThemeColor("dynare.effectiveModel.macroBackground"),
  });
  const activeState = (): State | undefined => {
    const document = vscode.window.activeTextEditor?.document;
    const session = document && previews.get(document.uri);
    return session && session.document === document ? states.get(session) : undefined;
  };
  const usable = (state: State): boolean => !disposed && !state.closed && !state.stale && state.payload?.complete === true &&
    state.instance === service.currentInstance && supportsNavigation(service) && !state.session.document.isClosed &&
    state.session.document.getText() === state.session.text;
  const clearMacroTint = (state: State): void => {
    for (const editor of vscode.window.visibleTextEditors) {
      if (editor.document === state.session.document) editor.setDecorations(macroDecoration, []);
    }
  };
  const applyMacroTint = (state: State): void => {
    if (disposed || state.closed) { clearMacroTint(state); return; }
    const enabled = booleanSetting("effectiveModel.macroTint", state.session.root, true, service.log);
    const payload = state.payload;
    const canTint = enabled && !state.stale && payload?.complete === true && supportsMacroRanges(service) &&
      Array.isArray(payload.macro_ranges) && state.instance === service.currentInstance &&
      !state.session.document.isClosed && state.session.document.getText() === state.session.text;
    const ranges = canTint ? macroTintRanges(payload, state.session.document, state.session.text) : [];
    const decorations = ranges.map(range => ({ range }));
    for (const editor of vscode.window.visibleTextEditors) {
      if (editor.document === state.session.document) editor.setDecorations(macroDecoration, decorations);
    }
  };
  const hasSource = (payload: PreviewNavigation, selection: Range): boolean => payload.source_navigation
    ? !!previewRegionAt(payload.source_navigation, selection)
    : !!previewRowAt(payload.navigation, selection)?.written_locations.length;
  let activePreview: { state: State; version: number; hasSource: boolean } | undefined;
  const updateContext = (): void => {
    const state = activeState(), editor = vscode.window.activeTextEditor;
    const actions = listSetting("editorActions", state?.session.root, ["toolbar", "contextMenu"], ["toolbar", "contextMenu"], service.log);
    activePreview = state && editor && usable(state)
      ? { state, version: editor.document.version, hasSource: hasSource(state.payload!, editor.selection) } : undefined;
    const payload = activePreview?.state.payload;
    for (const [key, value] of Object.entries({ effectivePreview: !!state, previewWrittenSource: activePreview?.hasSource ?? false,
      previewHasOrigins: payload?.hasOrigins === true,
      previewToolbarActions: actions.includes("toolbar"), previewContextActions: actions.includes("contextMenu") }))
      void vscode.commands.executeCommand("setContext", `dygnosis.${key}`, value);
    for (const candidate of states.values()) applyMacroTint(candidate);
  };
  // A cursor move cannot change macro tint. Reuse the text check only for the
  // same preview and document version. The jump still validates current inputs.
  const updateSelection = (): void => {
    if (!activePreview) return;
    const { state, version } = activePreview;
    const editor = vscode.window.activeTextEditor;
    if (!editor || state !== activeState() || editor.document.version !== version ||
        state.stale || state.instance !== service.currentInstance) { updateContext(); return; }
    const available = hasSource(state.payload!, editor.selection);
    if (activePreview.hasSource === available) return;
    activePreview.hasSource = available;
    void vscode.commands.executeCommand("setContext", "dygnosis.previewWrittenSource", available);
  };
  const cancel = (state: State): void => {
    ++state.operation; state.cancellation?.cancel(); state.cancellation?.dispose(); state.cancellation = undefined;
    state.loadingOperation = undefined; state.pendingFile = false;
  };
  const stale = (state: State, cause = "Model inputs changed."): void => {
    state.stale = true; ++state.epoch; cancel(state); clearMacroTint(state);
    previews.markOutdated?.(state.session, `${cause} This preview keeps its captured configuration. Refresh macro expansion.`);
    updateContext();
    if (state.refreshOnReveal) scheduleConfigurationRefresh(state);
  };
  const observeFile = (state: State, target: string): void => {
    if (!(state.payload?.dependency_candidates ?? [state.session.root.toString()]).some(candidate => sameUri(candidate, target))) return;
    ++state.fileEpoch;
    if (!disposed && !state.closed && state.loadingOperation === state.operation) {
      // A filesystem notification may describe the unchanged disk file just
      // loaded. Withhold actions and make that loader prove the same snapshot.
      state.pendingFile = true; state.stale = true; updateContext();
    } else stale(state, `${fileLabel(target)} changed.`);
  };
  const watch = (state: State): void => {
    for (const watcher of state.watchers) watcher.dispose();
    state.watchers = [];
    for (const candidate of new Set(state.payload?.dependency_candidates ?? [])) {
      const uri = vscode.Uri.parse(candidate);
      if (uri.scheme !== "file") continue;
      const separator = Math.max(uri.fsPath.lastIndexOf("/"), uri.fsPath.lastIndexOf("\\"));
      const watcher = vscode.workspace.createFileSystemWatcher(new vscode.RelativePattern(vscode.Uri.file(uri.fsPath.slice(0, separator)), "*"));
      const changed = (target: vscode.Uri): void => { if (sameUri(target.toString(), candidate)) observeFile(state, candidate); };
      state.watchers.push(watcher, watcher.onDidCreate(changed), watcher.onDidChange(changed), watcher.onDidDelete(changed));
    }
  };
  const rootVersionMatches = (state: State, payload: PreviewNavigation): boolean => loadedVersion(state.session.root.toString()) === payload.document_version;
  const attach = (session: EffectivePreviewSession): void => {
    const state: State = { session, instance: session.instance, stale: true, closed: false, epoch: 0, operation: 0, fileEpoch: 0, pendingFile: false,
      subscriptions: [], watchers: [] };
    states.set(session, state);
    state.subscriptions.push(service.onDidInvalidate(event => {
      if (event.root && !sameUri(event.root, session.root.toString())) return;
      if (event.reason === "file" && event.uri) observeFile(state, event.uri); else stale(state, event.reason === "lifecycle" ? "The engine stopped or restarted." : "The model inputs or analysis configuration changed.");
    }),
      vscode.workspace.onDidChangeTextDocument(event => {
        if (event.contentChanges.length && (state.payload?.dependency_candidates ?? [session.root.toString()]).some(uri => sameUri(uri, event.document.uri.toString()))) stale(state, `${fileLabel(event.document.uri.toString())} changed.`);
        else if (event.document === session.document) updateContext();
      }),
      vscode.workspace.onDidCloseTextDocument(document => {
        if ((state.payload?.dependency_candidates ?? [session.root.toString()]).some(uri => sameUri(uri, document.uri.toString()))) stale(state, `${fileLabel(document.uri.toString())} closed.`);
      }),
      vscode.workspace.onDidChangeConfiguration(event => {
        if (analysisSettingsChanged(event, session.root) || event.affectsConfiguration("dynare.serverPath", session.root)) stale(state);
      }));
    if (supportsNavigation(service)) {
      try {
        state.payload = parsePreviewNavigation(session.result, session.root); watch(state);
        if (session.navigationProof?.revision === state.payload.revision && session.navigationProof.instance === service.currentInstance &&
            state.payload.complete && rootVersionMatches(state, state.payload)) {
          state.stale = false; updateContext(); return;
        }
        const request = begin(state);
        void service.revalidate(session.root, state.payload.revision, state.instance, session.root, request.token).then(info => {
          if (!disposed && !state.closed && state.operation === request.operation && state.epoch === request.epoch && !request.token.isCancellationRequested &&
              state.instance === service.currentInstance && info?.complete &&
              state.payload?.complete && rootVersionMatches(state, state.payload)) { state.stale = false; updateContext(); }
        }).catch(error => service.log(String(error)));
      } catch (error) { void service.failure(error); }
    }
    updateContext();
  };
  const detach = (session: EffectivePreviewSession): void => {
    const state = states.get(session);
    if (!state) return;
    state.closed = true; cancel(state); clearMacroTint(state);
    if (state.refreshTimer) clearTimeout(state.refreshTimer);
    for (const subscription of [...state.subscriptions, ...state.watchers]) subscription.dispose();
    states.delete(session); updateContext();
  };
  const begin = (state: State): { operation: number; epoch: number; token: vscode.CancellationToken } => {
    cancel(state); state.cancellation = new vscode.CancellationTokenSource();
    return { operation: state.operation, epoch: state.epoch, token: state.cancellation.token };
  };
  const unavailable = (cause = "The captured model or source is no longer current."): never => refuse(`Source navigation stopped: ${cause} Refresh macro expansion, then choose the row again.`);
  const refreshState = async (state: State): Promise<void> => {
    if (disposed) return;
    if (state.refreshTimer) { clearTimeout(state.refreshTimer); state.refreshTimer = undefined; }
    state.stale = true; const request = begin(state); updateContext();
    const instance = service.currentInstance, generation = state.session.generation;
    let result: unknown, adopted = false;
    const current = (): boolean => !disposed && !state.closed && state.operation === request.operation && state.epoch === request.epoch &&
      state.session.generation === generation && !request.token.isCancellationRequested && service.currentInstance === instance;
    try {
      result = await service.execute("dynare/showEffectiveModel", effectivePreviewArguments(service, state.session.root, true), request.token);
      if (!current()) return;
      if (record(result) && result.success === false && typeof result.message === "string")
        refuse(result.message);
      let payload: PreviewNavigation | undefined;
      if (supportsNavigation(service)) {
        payload = parsePreviewNavigation(result, state.session.root);
        if (!rootVersionMatches(state, payload)) { unavailable(); return; }
        const info = await service.revalidate(state.session.root, payload.revision, instance, state.session.root, request.token);
        if (!info || !current()) { if (current()) unavailable(); return; }
      }
      if (!record(result) || typeof result.effective_text !== "string") throw new Error("This engine cannot refresh the effective model. Update dynare.serverPath or use the bundled binary.");
      appendMacroMessages(service.output, result);
      if (!current()) return;
      const replaced = await previews.replace(state.session, result, current,
        payload ? { revision: payload.revision, instance } : undefined);
      if (!replaced) { if (current()) unavailable(); return; }
      adopted = true;
      // The new immutable display reuses this loader's accepted proof.
      updateContext();
    } catch (error) {
      if (current()) throw new Error(`Macro expansion was not refreshed: ${error instanceof Error ? error.message : String(error)} The displayed text keeps its old configuration.`, { cause: error });
    }
    finally {
      if (!adopted) previews.releaseSnapshot(state.session.root, result, instance);
      if (state.operation === request.operation) {
        state.cancellation?.dispose(); state.cancellation = undefined;
      }
    }
  };
  const scheduleConfigurationRefresh = (state: State): void => {
    if (disposed || state.closed || !state.refreshOnReveal) return;
    if (state.refreshTimer) clearTimeout(state.refreshTimer);
    if (!vscode.window.visibleTextEditors.some(editor => editor.document === state.session.document)) return;
    state.refreshTimer = setTimeout(() => {
      state.refreshTimer = undefined;
      if (disposed || state.closed || !state.refreshOnReveal ||
          !vscode.window.visibleTextEditors.some(editor => editor.document === state.session.document)) return;
      if (!(state.refreshAttempts ?? 0)) {
        state.refreshOnReveal = false;
        void service.failure("The analysis configuration changed, but its macro expansion could not stay current. The displayed text keeps its old configuration. Refresh macro expansion again.");
        return;
      }
      state.refreshAttempts = (state.refreshAttempts ?? 0) - 1;
      void refreshState(state).catch(error => service.failure(error));
    }, 75);
  };
  const refresh = async (): Promise<void> => {
    const state = activeState();
    if (!state) refuse("Open a macro expansion preview before refreshing it.");
    await refreshState(state);
  };
  const openTarget = async (state: State, editor: vscode.TextEditor, target: PreviewLocation, proofMatch: (fresh: PreviewNavigation, loadedDocument?: vscode.TextDocument) => boolean): Promise<void> => {
    const request = begin(state), generation = state.session.generation, documentVersion = editor.document.version, instance = state.instance;
    const selection = JSON.stringify(editor.selection), payload = state.payload!;
    const ownsOperation = (): boolean => !disposed && !state.closed && state.operation === request.operation && state.epoch === request.epoch &&
      state.session.generation === generation && state.instance === instance && service.currentInstance === instance && !request.token.isCancellationRequested;
    const loadProofCurrent = (): boolean => state.loadingOperation === request.operation && state.pendingFile && state.payload?.complete === true &&
      supportsNavigation(service) && !state.session.document.isClosed && state.session.document.getText() === state.session.text;
    const current = (): boolean => ownsOperation() && (usable(state) || loadProofCurrent()) && vscode.window.activeTextEditor === editor &&
      editor.document.version === documentVersion && JSON.stringify(editor.selection) === selection;
    interface Proof { fileEpoch: number; root: string; revision: string }
    const validated = async (loadedDocument?: vscode.TextDocument): Promise<Proof | undefined> => {
      for (let attempt = 0; attempt < 4; ++attempt) {
        if (!current()) return undefined;
        const fileEpoch = state.fileEpoch;
        const result = await service.execute("dynare/showEffectiveModel", effectivePreviewArguments(service, state.session.root), request.token);
        if (!current()) return undefined;
        const fresh = parsePreviewNavigation(result, state.session.root);
        if (!fresh.complete || fresh.revision !== payload.revision || fresh.effective_text !== payload.effective_text || !rootVersionMatches(state, fresh)) return undefined;
        if (fresh.document_version !== payload.document_version && !(loadedDocument && payload.document_version === null &&
            sameUri(loadedDocument.uri.toString(), state.session.root.toString()) && fresh.document_version === loadedDocument.version)) return undefined;
        const info = await service.revalidate(state.session.root, payload.revision, state.instance, state.session.root, request.token);
        if (!current()) return undefined;
        if (fileEpoch !== state.fileEpoch && loadedDocument) continue;
        if (!info && loadedDocument) continue;
        if (!info?.complete) return undefined;
        if (!proofMatch(fresh, loadedDocument)) return undefined;
        return { fileEpoch, root: fresh.root_uri, revision: fresh.revision };
      }
      return undefined;
    };
    try {
      if (!await validated()) { if (current()) { unavailable(); } return; }
      state.loadingOperation = request.operation;
      let acceptedProof: Proof | undefined;
      await service.openLocation(target, state.session.root, async document => {
        if (!current()) return false;
        const loaded = document.version;
        if (document.isClosed || !sameUri(document.uri.toString(), target.uri) || !targetFitsDocument(target, document) ||
            (target.document_version !== null && loaded !== target.document_version) ||
            (target.document_version === null && document.isDirty)) { unavailable(`${document.uri.path.split("/").at(-1)} no longer matches the captured source.`); }
        const proof = await validated(document);
        const proofCurrent = (): boolean => !!proof && proof.fileEpoch === state.fileEpoch && proof.revision === payload.revision &&
          sameUri(proof.root, state.session.root.toString()) && current() && !document.isClosed && document.version === loaded &&
          (target.document_version !== null || !document.isDirty);
        if (!proofCurrent()) { if (current()) { unavailable(); } return false; }
        return { isCurrent: (): boolean => {
          if (!proofCurrent()) return false;
          acceptedProof = proof;
          return true;
        } };
      }, { reuseOpen: true });
      if (acceptedProof && acceptedProof.fileEpoch === state.fileEpoch && ownsOperation()) {
        state.pendingFile = false; state.stale = false; updateContext();
      }
    } catch (error) { if (ownsOperation()) { stale(state); throw error; } } finally {
      if (state.loadingOperation === request.operation) {
        state.loadingOperation = undefined;
        if (state.pendingFile && ownsOperation()) stale(state);
      }
    }
  };
  const navigate = async (resource?: unknown): Promise<void> => {
    const editor = commandEditor(resource), state = activeState();
    if (!state || !editor) refuse("Open a macro expansion preview before requesting a written source jump.");
    if (!supportsNavigation(service)) refuse("This engine does not support verified source jumps. Use the bundled binary or update dynare.serverPath.");
    if (!usable(state)) unavailable();
    if (editor.selections?.length > 1) refuse("Select one region in the preview and try again.");
    const regions = state.payload!.source_navigation;
    if (regions) {
      const region = previewRegionAt(regions, editor.selection);
      if (!region) { refuse("This selection has no single verified written source region. Select a smaller region and try again."); }
      const target = projectRegionTarget(region, editor.selection);
      await openTarget(state, editor, target, (fresh, loadedDocument) => {
        const freshRegion = fresh.source_navigation?.find(candidate => candidate.id === region.id);
        if (!freshRegion || JSON.stringify(freshRegion.effective_range) !== JSON.stringify(region.effective_range) ||
            freshRegion.kind !== region.kind) return false;
        const versionOk = freshRegion.written_location.document_version === region.written_location.document_version ||
          (!!loadedDocument && region.written_location.document_version === null &&
            freshRegion.written_location.document_version === loadedDocument.version);
        return versionOk && sameWrittenLocation(freshRegion.written_location, region.written_location);
      });
      return;
    }
    const row = previewRowAt(state.payload!.navigation, editor.selection);
    if (!row) { refuse("This selection has no verified model row. Select an equation or model-local definition."); }
    const picks = writtenSourcePicks(row);
    if (!picks.length) { refuse("The selected row has no verified written source location."); }
    const request = begin(state), generation = state.session.generation, documentVersion = editor.document.version, instance = state.instance;
    const selection = JSON.stringify(editor.selection), payload = state.payload!;
    const ownsOperation = (): boolean => !disposed && !state.closed && state.operation === request.operation && state.epoch === request.epoch &&
      state.session.generation === generation && state.instance === instance && service.currentInstance === instance && !request.token.isCancellationRequested;
    const loadProofCurrent = (): boolean => state.loadingOperation === request.operation && state.pendingFile && state.payload?.complete === true &&
      supportsNavigation(service) && !state.session.document.isClosed && state.session.document.getText() === state.session.text;
    const current = (): boolean => ownsOperation() && (usable(state) || loadProofCurrent()) && vscode.window.activeTextEditor === editor &&
      editor.document.version === documentVersion && JSON.stringify(editor.selection) === selection;
    interface Proof { row: PreviewRow; fileEpoch: number; root: string; revision: string }
    const validated = async (pick?: SourcePick, loadedDocument?: vscode.TextDocument): Promise<Proof | undefined> => {
      for (let attempt = 0; attempt < 4; ++attempt) {
        if (!current()) return undefined;
        const fileEpoch = state.fileEpoch;
        const result = await service.execute("dynare/showEffectiveModel", effectivePreviewArguments(service, state.session.root), request.token);
        if (!current()) return undefined;
        const fresh = parsePreviewNavigation(result, state.session.root);
        if (!fresh.complete || fresh.revision !== payload.revision || fresh.effective_text !== payload.effective_text || !rootVersionMatches(state, fresh)) return undefined;
        if (fresh.document_version !== payload.document_version && !(loadedDocument && payload.document_version === null &&
            sameUri(loadedDocument.uri.toString(), state.session.root.toString()) && fresh.document_version === loadedDocument.version)) return undefined;
        const info = await service.revalidate(state.session.root, payload.revision, state.instance, state.session.root, request.token);
        if (!current()) return undefined;
        if (fileEpoch !== state.fileEpoch && loadedDocument) continue;
        if (!info && loadedDocument) continue;
        if (!info?.complete) return undefined;
        const freshRow = fresh.navigation.find(candidate => candidate.id === row.id && candidate.statement_id === row.statement_id);
        if (!freshRow || JSON.stringify(freshRow.effective_range) !== JSON.stringify(row.effective_range)) return undefined;
        if (pick) {
          const candidates = writtenSourcePicks(freshRow);
          if (!candidates.some(candidate =>
              (candidate.target.document_version === pick.target.document_version || (loadedDocument && pick.target.document_version === null &&
                candidate.target.document_version === loadedDocument.version)) && sameWrittenLocation(candidate.target, pick.target))) return undefined;
        }
        return { row: freshRow, fileEpoch, root: fresh.root_uri, revision: fresh.revision };
      }
      return undefined;
    };
    try {
      if (!await validated()) { if (current()) { unavailable(); } return; }
      const pick = picks.length === 1 ? picks[0] : await vscode.window.showQuickPick(picks, {
        placeHolder: "Choose the written portion of this model row", matchOnDescription: true, matchOnDetail: true,
      });
      if (!pick || !current()) return;
      if (!await validated(pick)) { if (current()) { unavailable(); } return; }
      state.loadingOperation = request.operation;
      let acceptedProof: Proof | undefined;
      await service.openLocation(pick.target, state.session.root, async document => {
        if (!current()) return false;
        const loaded = document.version;
        if (document.isClosed || !sameUri(document.uri.toString(), pick.target.uri) || !targetFitsDocument(pick.target, document) ||
            (pick.target.document_version !== null && loaded !== pick.target.document_version) ||
            (pick.target.document_version === null && document.isDirty)) { unavailable(`${document.uri.path.split("/").at(-1)} no longer matches the captured source.`); }
        const proof = await validated(pick, document);
        const proofCurrent = (): boolean => !!proof && proof.fileEpoch === state.fileEpoch && proof.revision === payload.revision &&
          sameUri(proof.root, state.session.root.toString()) && current() && !document.isClosed && document.version === loaded &&
          (pick.target.document_version !== null || !document.isDirty);
        if (!proofCurrent()) { if (current()) { unavailable(); } return false; }
        return { isCurrent: (): boolean => {
          if (!proofCurrent()) return false;
          acceptedProof = proof;
          return true;
        } };
      }, { reuseOpen: true });
      if (acceptedProof && acceptedProof.fileEpoch === state.fileEpoch && ownsOperation()) {
        state.pendingFile = false; state.stale = false; updateContext();
      }
    } catch (error) { if (ownsOperation()) { stale(state); throw error; } } finally {
      if (state.loadingOperation === request.operation) {
        state.loadingOperation = undefined;
        if (state.pendingFile && ownsOperation()) stale(state);
      }
    }
  };
  const visible = (): void => {
    updateContext();
    for (const state of states.values()) if (state.refreshOnReveal && !state.closed && !state.cancellation)
      scheduleConfigurationRefresh(state);
  };
  const analysisChanged = service.onDidChangeAnalysis?.(event => {
    for (const state of [...states.values()]) if (sameUri(event.root, state.session.root.toString())) {
      stale(state);
      state.refreshOnReveal = true;
      state.refreshAttempts = 4;
      scheduleConfigurationRefresh(state);
    }
  });
  const subscriptions = [previews.onDidCreate(attach), previews.onDidClose(detach),
    vscode.commands.registerCommand("dygnosis.goToWrittenSource", (resource?: unknown) => runCommand(service, () => navigate(resource), () => !disposed)),
    vscode.commands.registerCommand("dygnosis.refreshEffectiveModel", () => runCommand(service, refresh, () => !disposed)),
    vscode.window.onDidChangeActiveTextEditor(updateContext), vscode.window.onDidChangeTextEditorSelection(updateSelection),
    vscode.window.onDidChangeVisibleTextEditors(visible),
    vscode.workspace.onDidChangeConfiguration(event => {
      if (event.affectsConfiguration("dynare.effectiveModel.macroTint") || event.affectsConfiguration("dynare")) updateContext();
    })];
  for (const session of previews.sessions()) attach(session);
  updateContext();
  return new vscode.Disposable(() => {
    disposed = true;
    for (const session of [...states.keys()]) detach(session);
    for (const subscription of subscriptions) subscription.dispose();
    analysisChanged?.dispose();
    macroDecoration.dispose();
    updateContext();
  });
}
