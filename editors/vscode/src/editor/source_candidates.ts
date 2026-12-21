import * as vscode from "vscode";
import type { DygnosisClient } from "../client/client";
import { location, record } from "../client/protocol";
import type { Location } from "../client/protocol";
import { CommandCancelled, refuse, runCommand } from "../client/refusal";
import { captureSelection, commandEditor, comparePositions } from "../client/editor_target";
import { displayPath, sameSourceUri } from "../client/source_uri";

export interface SourceCandidate {
  source_id: string;
  name: string;
  kind?: string | null;
  label: "source candidate · unverified";
  availability: "active" | "inactive" | "mixed" | "unknown";
  location: Location;
  document_version?: number | null;
  executed?: boolean;
}
export interface SourceCandidates {
  schema_version: 1;
  document_uri: string;
  document_version: number;
  source_revision: string;
  candidates: SourceCandidate[];
  message: string;
  root_uri?: string;
  complete?: boolean;
}

/** Source identity proves written bytes only; it never proves a semantic binding. */
export function parseSourceCandidates(value: unknown, document: vscode.TextDocument, root?: vscode.Uri): SourceCandidates {
  if (record(value) && typeof value.error === "string") throw new Error(value.error);
  if (!record(value) || value.schema_version !== 1 || value.document_uri !== document.uri.toString() ||
      value.document_version !== document.version || typeof value.source_revision !== "string" || !value.source_revision ||
      (root && value.root_uri !== root.toString()) ||
      !(value.complete === undefined || typeof value.complete === "boolean") ||
      typeof value.message !== "string" || !Array.isArray(value.candidates) || !value.candidates.every((candidate: unknown) => {
        if (!record(candidate) || typeof candidate.source_id !== "string" || !candidate.source_id ||
            typeof candidate.name !== "string" || !candidate.name || candidate.label !== "source candidate · unverified" ||
            !(candidate.kind === undefined || candidate.kind === null || typeof candidate.kind === "string") ||
            !["active", "inactive", "mixed", "unknown"].includes(String(candidate.availability)) || !location(candidate.location) ||
            !(candidate.executed === undefined || typeof candidate.executed === "boolean") ||
            !(candidate.document_version === undefined || candidate.document_version === null ||
              (Number.isSafeInteger(candidate.document_version) && Number(candidate.document_version) >= 0))) return false;
        if (candidate.location.uri !== document.uri.toString()) {
          if (!root) return false;
          try { if (!["file", "untitled"].includes(vscode.Uri.parse(candidate.location.uri).scheme)) return false; }
          catch { return false; }
          return true;
        }
        if (candidate.document_version != null && candidate.document_version !== document.version) return false;
        const range = candidate.location.range;
        return [range.start, range.end].every(position => position.line < document.lineCount && position.character <= document.lineAt(position.line).text.length) &&
          document.getText(new vscode.Range(range.start.line, range.start.character, range.end.line, range.end.character)) === candidate.name;
      })) {
    throw new Error("Written source candidates are stale or invalid. Request source candidates again.");
  }
  return value as unknown as SourceCandidates;
}

function sameCandidate(left: SourceCandidate, right: SourceCandidate): boolean {
  return left.source_id === right.source_id && left.name === right.name && left.location.uri === right.location.uri &&
    left.location.range.start.line === right.location.range.start.line && left.location.range.start.character === right.location.range.start.character &&
    left.location.range.end.line === right.location.range.end.line && left.location.range.end.character === right.location.range.end.character;
}

/** Always ask, even for one candidate, because this is unverified source navigation. */
export function registerSourceCandidates(service: Pick<DygnosisClient, "ensureStarted" | "currentInstance" | "execute" | "log" | "openLocation" | "client" | "rootForDocument" | "documentContextIdentity" | "onDidChangeAnalysis">): vscode.Disposable {
  let disposed = false;
  const registration = vscode.commands.registerCommand("dygnosis.goToSourceCandidate", (resource?: unknown) => runCommand(service, async () => {
    const editor = commandEditor(resource);
    if (!editor || editor.document.isClosed || !["file", "untitled"].includes(editor.document.uri.scheme)) {
      refuse("Open the written Dynare source and place the cursor on a name before finding source candidates.");
    }
    const document = editor.document, version = document.version;
    const selection = captureSelection(editor, "name");
    await service.ensureStarted();
    const instance = service.currentInstance;
    const experimental: unknown = service.client?.initializeResult?.capabilities.experimental;
    const crossFile = record(experimental) && record(experimental.dygnosis) &&
      record(experimental.dygnosis.analysisConfiguration) && experimental.dygnosis.analysisConfiguration.cross_file_candidates === true;
    const root = crossFile ? await service.rootForDocument(document, true) : undefined;
    if (crossFile && !root) refuse("Choose a model owner before finding declarations across macro branches.");
    const context = crossFile ? service.documentContextIdentity(document.uri) : undefined;
    let analysisChanged = false;
    const subscription = root ? service.onDidChangeAnalysis?.(event => {
      if (event.root === root.toString()) analysisChanged = true;
    }) : undefined;
    try {
      const current = (): boolean => !disposed && !document.isClosed && document.version === version &&
        vscode.window.activeTextEditor === editor && service.currentInstance === instance &&
        !analysisChanged && (!crossFile || service.documentContextIdentity(document.uri) === context);
      if (!current()) refuse("The source or server changed. Request source candidates again.");
      const args = [{ textDocument: { uri: document.uri.toString() }, position: selection.start,
        ...(root ? { cross_file: true, root_uri: root.toString() } : {}) }];
      const response = await service.execute("dynare/sourceCandidates", args);
      if (!current()) refuse("The source or server changed. Request source candidates again.");
      const proof = parseSourceCandidates(response, document, root);
      if (!proof.candidates.length) refuse(proof.message);
      if (comparePositions(selection.start, selection.end) !== 0) {
        const { start, end } = selection;
        const selected = document.getText(new vscode.Range(start.line, start.character, end.line, end.character));
        if (selected !== proof.candidates[0].name) refuse("Select one name and try again.");
      }
      const pick = await vscode.window.showQuickPick(proof.candidates.map(candidate => ({
        label: candidate.name, description: `${candidate.kind ?? "declaration"} · ${candidate.availability === "mixed" ? "active in some expansions" : candidate.availability}`,
        detail: `${displayPath(vscode.workspace.asRelativePath(root ? vscode.Uri.parse(candidate.location.uri) : document.uri))}:${String(candidate.location.range.start.line + 1)}`, candidate,
      })), { title: "Dynare: Source declarations", placeHolder: proof.complete === false ? proof.message : "Choose a declaration; this does not establish references" });
      if (!pick) throw new CommandCancelled();
      if (!current()) refuse("The source or server changed while choosing a candidate. Request source candidates again.");
      // A dormant route proves written reachability only. Recheck it below
      // without trying to install an execution owner on the destination.
      const targetRoot = root && pick.candidate.executed !== false && pick.candidate.location.uri !== document.uri.toString() ? root : undefined;
      await service.openLocation(pick.candidate.location, targetRoot, async target => {
        const targetVersion = target.version;
        if (!current() || (root ? !sameSourceUri(target.uri, vscode.Uri.parse(pick.candidate.location.uri)) :
            target.uri.toString() !== document.uri.toString()) ||
            (pick.candidate.document_version != null && pick.candidate.document_version !== targetVersion) ||
            (!root && targetVersion !== version)) return false;
        const range = pick.candidate.location.range;
        if (![range.start, range.end].every(p => p.line < target.lineCount && p.character <= target.lineAt(p.line).text.length) ||
            target.getText(new vscode.Range(range.start.line, range.start.character, range.end.line, range.end.character)) !== pick.candidate.name) return false;
        if (root && (await service.rootForDocument(document))?.toString() !== root.toString()) return false;
        if (!current()) return false;
        const fresh = parseSourceCandidates(await service.execute("dynare/sourceCandidates", args), document, root);
        const row = fresh.candidates.find(candidate => sameCandidate(candidate, pick.candidate));
        if (!current() || fresh.source_revision !== proof.source_revision || !row ||
            (row.document_version != null && row.document_version !== targetVersion)) return false;
        if (root && (await service.rootForDocument(document))?.toString() !== root.toString()) return false;
        return { isCurrent: () => current() && !target.isClosed && target.version === targetVersion };
      });
    } finally { subscription?.dispose(); }
  }, () => !disposed));
  return new vscode.Disposable(() => { disposed = true; registration.dispose(); });
}
