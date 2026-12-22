const { compiledModule } = require("./helpers/extension_modules.cjs");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const { createHost, load, captured, snapshotResponse, deferred, flush, working, historical, comparison, commits, Uri, rootUri, anchorUri, baselineUri, Disposable, CancellationTokenSource, historyScheme, changesViewType } = require("./helpers/changes_host.cjs");
const { resourceData, resourceQuery, resourceName, selector } = require(compiledModule("changes_resource"));

function setup(t) { const env = createHost(); env.host.install(); t.after(() => env.host.registration.dispose()); return env; }
function supportSourceConfiguration(service) {
  service.supportsAnalysisConfiguration = true;
  service.analysisContext = async () => ({ analysis: { configuration: {}, include_paths: [] } });
}
const capturedSource = uri => ({ ...working(uri), analysis: {}, search_paths: [] });
const baselineActions = ["Model file…", "Configuration…"];
function activateHost(env) {
  const { host, service, vscode } = env; host.registeredChanges = 0;
  const registrations = { "changes_editor": { registerChanges: value => { assert.equal(value, service); host.registeredChanges++; return new Disposable(); } },
    "client": {
      DygnosisClient: class { constructor() { return service; } },
      isAnalysisDocument: document => document.uri.scheme === "file",
      isRootUri: uri => /\.(mod|dyn)$/i.test(uri.path),
    },
  };
  for (const [module, name] of [["include_resolution", "registerIncludeResolution"], ["workspace_status", "registerWorkspaceStatus"], ["workspace_mcp", "registerWorkspaceMcp"], ["origin_jumps", "registerOriginJumps"], ["quickfix", "registerDiagnosticActions"], ["color", "registerColors"], ["model_navigation", "registerModelNavigation"], ["status", "registerStatus"], ["mcp", "registerMcp"], ["help", "registerHelp"]]) registrations[module] = { [name]: () => new Disposable() };
  registrations.preview = { registerEffectivePreview: () => Object.assign(new Disposable(), { get: () => undefined }) };
  const { activate } = load("extension", vscode, registrations), context = { subscriptions: [] };
  assert.equal(activate(context), service); return context;
}

// Guards an unreadable include being reported as an owner-selection problem.
test("an include that cannot be opened reports the cause and stops comparison", async t => {
  const { host } = setup(t), included = Uri.joinPath(rootUri, "unreadable.inc");
  host.loadText = async uri => { if (uri.toString() === included.toString()) throw new Error("permission denied"); };
  await host.open({ resourceUri: included });
  assert.equal(host.panels.length, 0);
  assert.match(host.notifications[0], /Could not open unreadable\.inc: permission denied\. Comparison did not start\./);
});

test("Diff webviews load assets from the extension installation", async t => {
  const { host, vscode } = setup(t); await host.open();
  const panel = host.panels[0], [media] = panel.webview.options.localResourceRoots;
  assert.equal(media.toString(), vscode.Uri.file(path.resolve(__dirname, "../media")).toString());
  for (const file of ["diff_view.js", "diff_view.css"]) {
    const uri = vscode.Uri.joinPath(media, file);
    assert.ok(fs.statSync(uri.fsPath).isFile(), file);
    assert.ok(panel.webview.html.includes(uri.toString()), file);
  }
});

test("Open changes offers file and configuration actions beside ordinary Git history, then retains the Working anchor", async t => {
  const { host, vscode, service } = setup(t); supportSourceConfiguration(service); await host.open();
  assert.deepEqual(host.calls.find(call => call.id === "vscode.openWith").args[2], { viewColumn: vscode.ViewColumn.Active, preview: false });
  const choices = host.picks[0].items;
  assert.deepEqual(choices.filter(item => item.mode === "file" || item.mode === "config").map(item => item.label), baselineActions);
  assert.equal(host.nativePickers[0].options.title, "Compare main.mod with");
  assert.equal(host.nativePickers[0].options.placeHolder, "Choose Before");
  assert.equal(host.previous, undefined, "opening the chooser does not make a separate previous-revision lookup");
  assert.ok(choices.some(item => item.mode === "revision" && item.revision.hash === commits.opened), "recent commits are rows in the same picker");
  assert.ok(choices.some(item => item.mode === "ref" && item.label === "release"), "branches and tags are rows in the same picker");
  assert.deepEqual(host.captures[0].resource.before, historical(commits.head, "main.mod", "main"));
  assert.deepEqual(host.captures[0].resource.after, capturedSource()); assert.deepEqual(host.captures[0].resource.anchor, capturedSource());
  assert.equal(host.last().status, "ready"); assert.equal(host.viewType, changesViewType);
  assert.deepEqual(host.last().inputNames, { before: "main.mod", after: "main.mod" });
  assert.equal(host.providerOptions.supportsMultipleEditorsPerDocument, true);
  assert.equal(host.panels[0].webview.options.enableCommandUris, false); assert.match(host.panels[0].webview.html, /default-src 'none'/);
});

test("unavailable Git leaves usable choices and file comparison uses selected Before and anchored After", async t => {
  const { host, service } = setup(t); supportSourceConfiguration(service); host.gitUnavailable = true; host.pick = items => items.find(item => item.mode === "file");
  await host.open(); const choices = host.picks[0]?.items;
  assert.ok(choices, JSON.stringify({ picks: host.picks.length, failures: host.failures, notifications: host.notifications }));
  assert.ok(choices.some(item => item.label === "Model file…")); assert.ok(choices.some(item => item.label === "Configuration…"));
  assert.equal(choices.some(item => /Git revisions unavailable/.test(item.label)), false, "unavailable Git is omitted");
  assert.deepEqual(host.notifications, [], "ordinary Git unavailability needs no notification");
  assert.deepEqual(host.captures[0].resource.before, capturedSource(baselineUri));
  assert.deepEqual(host.captures[0].resource.after, capturedSource()); assert.match(host.dialogs[0].title, /Before.*After/);
});

test("comparison explains Git read failures and keeps usable choices", async t => {
  for (const [operation, available, failed] of [
    ["repositoryFor", "file", "open the Git repository"],
    ["history", "ref", "load Git commit history"],
    ["refs", "revision", "load Git branches and tags"],
  ]) {
    const { host, git } = setup(t);
    git[operation] = async () => { throw new Error("Permission denied."); };
    host.pick = items => items.find(item => item.mode === available);
    await host.open();
    assert.equal(host.last().status, "ready", operation);
    assert.equal(host.notifications.length, 1, operation);
    assert.ok(host.notifications[0].includes(`Could not ${failed}. Permission denied.`), operation);
    assert.ok(host.notifications[0].includes("You can still use"), operation);
  }
});

test("unsupported configuration comparison is omitted", async t => {
  const { host, service } = setup(t);
  service.supportsAnalysisConfiguration = false;
  host.pick = items => items.find(item => item.mode === "file");
  await host.open();
  assert.equal(host.picks[0].items.some(item => item.mode === "config"), false);
});

test("the retained old historical anchor survives revision, ref and file choices while HEAD points elsewhere", async t => {
  for (const mode of ["revision", "ref", "file"]) {
    const { host } = createHost(); host.install(); t.after(() => host.registration.dispose());
    host.editor.document = host.document(Uri.from({ scheme: "git", path: `${anchorUri.path}.git`, query: JSON.stringify({ path: anchorUri.fsPath, ref: commits.opened }) }));
    host.pick = items => items.find(item => item.mode === mode) ?? items.find(item => item.revision) ?? items[0];
    await host.open(); const resource = host.captures[0].resource;
    assert.deepEqual(resource.after, historical()); assert.deepEqual(resource.anchor, historical());
    assert.equal(host.nativePickers[0].options.title, `Compare main.mod (${commits.opened.slice(0, 7)}) with`);
    assert.notEqual(resource.after.commit, commits.head);
    if (mode === "file") assert.deepEqual(resource.before, working(baselineUri));
    else assert.equal(resource.before.kind, "git");
  }
});

test("explicit Source Control resource selects the Working model even when a different text editor is active", async t => {
  const { host } = setup(t), selected = Uri.joinPath(rootUri, "selected.mod");
  host.editor.document = host.document(Uri.joinPath(rootUri, "unrelated.mod"));
  await host.open({ resourceUri: selected });
  assert.deepEqual(host.captures[0].resource.after, working(selected)); assert.deepEqual(host.captures[0].resource.anchor, working(selected));
  assert.equal(host.captures[0].resource.before.root_file, "selected.mod");
});

test("explicit known SCM includes with arbitrary or no extension use their proven model owner", async t => {
  const { host, service, vscode } = setup(t); host.editor.document = host.document(Uri.joinPath(rootUri, "unrelated.txt")); host.editor.document.languageId = "plaintext";
  const setLanguage = vscode.languages.setTextDocumentLanguage;
  vscode.languages.setTextDocumentLanguage = (document, language) => { assert.ok(host.owners.some(value => value.source.toString() === document.uri.toString() && value.root.toString() === anchorUri.toString()), "proven owner is retained before native language reassignment clears cached model facts"); host.modelInfo = () => undefined; return setLanguage(document, language); };
  for (const name of ["definitions.data", "definitions"]) {
    const included = Uri.joinPath(rootUri, name), unsaved = `// unsaved ${name}\r\nmodel; y=99; end;\r\n`, document = host.document(included, unsaved); document.languageId = "plaintext"; document.version = 2;
    host.rootFor = () => undefined; host.knownOwners = uri => uri.toString() === included.toString() ? [anchorUri] : [];
    const proofs = [];
    // Plaintext is outside the LSP selector: include-context document_version is null and its native version cannot match.
    host.modelInfo = (root, source, fresh) => { proofs.push({ root, source, fresh }); return source.toString() === root.toString() ? { revision: `revision:${root.toString()}`, complete: true, related_files: [{ kind: "include", path: included.fsPath }] } : undefined; };
    host.capture = (resource, cancel, history) => {
      assert.equal(document.languageId, "dynare"); assert.equal(document.getText(), unsaved, "native adoption preserves the unsaved include text");
      const result = captured(resource, history, host, service.currentInstance); result.texts.after[included.toString()] = document.getText(); result.sourceUris.after.set(included.toString(), included); result.inputs.after.file_keys.push(included.toString()); result.snapshot.rows[0].navigation.after.written_locations[0].uri = included.toString(); return result;
    };
    await host.open({ resourceUri: included }); assert.equal(host.failures.length, 0, host.failures.join("\n")); assert.equal(host.last().status, "ready"); assert.deepEqual(host.panels.at(-1).document.resource.after, working());
    assert.equal(host.panels.at(-1).document.resource.before.root_file, "main.mod"); assert.equal(document.languageId, "dynare");
    assert.equal(proofs.length, 1); assert.equal(proofs[0].source.toString(), proofs[0].root.toString(), "fresh membership proof uses the model root document context"); assert.equal(proofs[0].fresh, true);
    assert.ok(host.owners.some(value => value.source.toString() === included.toString() && value.root.toString() === anchorUri.toString()));
    if (name === "definitions.data") { host.source("after"); await flush(); assert.equal(host.shown.at(-1).document.getText(), unsaved); }
  }
  assert.equal(host.captures.length, 1, "both proven include entrances reuse the same root comparison");
});

test("plaintext SCM multi-owner selection chooses one freshly proved root and cancellation preserves the document", async t => {
  for (const operation of ["selected", "owner cancelled", "proof cancelled"]) {
    const { host } = setup(t), included = Uri.joinPath(rootUri, "definitions.data"), document = host.document(included), pending = deferred(); document.languageId = "plaintext"; document.version = 2;
    host.rootFor = value => value.uri.toString() === anchorUri.toString() ? anchorUri : undefined;
    host.knownOwners = uri => uri.toString() === included.toString() ? [anchorUri, baselineUri] : [];
    let cancelled;
    host.pick = (items, _options, cancel) => {
      if (items[0].root) { const owner = items.find(item => item.root.toString() === baselineUri.toString()); if (operation === "owner cancelled") { cancelled = { token: cancel, reply: owner }; return pending.promise; } return owner; }
      return items.find(item => item.mode === "file") ?? items[0];
    };
    const proof = { revision: "proved owner", complete: true, related_files: [{ kind: "include", path: included.fsPath }] };
    host.modelInfo = (root, source, fresh, cancel) => { assert.equal(source.toString(), root.toString(), "plaintext membership uses root/root fresh facts"); assert.equal(fresh, true); return operation === "proof cancelled" ? (cancelled = { token: cancel, reply: proof }, pending.promise) : proof; };
    const selected = host.open({ resourceUri: included }); await flush();
    if (operation === "selected") {
      await selected; assert.equal(host.failures.length, 0, host.failures.join("\n")); assert.deepEqual(host.panels[0].document.resource.after, working(baselineUri)); assert.equal(document.languageId, "dynare");
      assert.deepEqual(host.owners.map(value => value.root.toString()), [baselineUri.toString()]); assert.ok(host.picks[0].cancel);
    } else {
      assert.ok(cancelled); host.pick = items => items.find(item => item.mode === "file") ?? items[0];
      await host.open({ resourceUri: anchorUri }); assert.equal(cancelled.token.isCancellationRequested, true);
      pending.resolve(cancelled.reply); await selected; await flush(); assert.equal(document.languageId, "plaintext"); assert.equal(host.owners.length, 0); assert.equal(host.captures.length, 1);
      assert.deepEqual(host.panels[0].document.resource.after, working());
    }
  }
});

test("an unowned or disproved plaintext SCM include cannot become a model through a selected filename", async t => {
  for (const known of [false, true]) {
    const { host } = setup(t), included = Uri.joinPath(rootUri, "unowned.data"), document = host.document(included); document.languageId = "plaintext";
    host.rootFor = () => undefined; host.knownOwners = () => known ? [anchorUri] : []; host.select = () => [anchorUri];
    host.modelInfo = () => ({ revision: "current root", complete: true, related_files: [{ kind: "include", path: Uri.joinPath(rootUri, "different.data").fsPath }] });
    await host.open({ resourceUri: included }); assert.equal(host.panels.length, 0); assert.equal(host.owners.length, 0); assert.equal(document.languageId, "plaintext"); assert.equal(host.notifications.length, 1); assert.match(host.notifications[0], /does not include this source/);
  }
});

test("the file command keeps the original anchor across picker focus changes and cancellation preserves an existing tab", async t => {
  const { host } = setup(t); host.select = () => { host.editor.document = host.document(Uri.joinPath(rootUri, "other.mod")); return [baselineUri]; };
  await host.file(); assert.deepEqual(host.captures[0].resource.after, working());
  const document = host.panels[0].document, count = host.panels.length;
  host.pick = () => undefined; await host.open(); assert.equal(host.panels.length, count); assert.equal(document.disposed, false); assert.equal(host.last().status, "ready");
});

test("superseded Git preparation cannot display an obsolete picker after a newer comparison is ready", async t => {
  for (const operation of ["history", "refs", "capture", "rename"]) {
    const { host, git } = createHost(); host.install(); t.after(() => host.registration.dispose());
    const pending = deferred(), original = git[operation]; let delayed = true;
    git[operation] = async (...args) => { const value = await original(...args); return delayed ? (delayed = false, pending.promise.then(() => value)) : value; };
    if (operation === "rename") { host.editor.document = host.document(Uri.joinPath(rootUri, "renamed.mod")); host.rename = { before: "main.mod", after: "renamed.mod" }; }
    host.pick = items => items.find(item => item.mode === (operation === "history" ? "revision" : "ref")) ?? items[0];
    const obsolete = host.open(); await flush(); const olderPicker = host.picks.at(-1);
    host.editor.document = host.document(anchorUri); host.pick = items => items.find(item => item.mode === "file") ?? items[0];
    await host.open(); assert.equal(host.last().status, "ready", operation); const pickCount = host.picks.length, panelCount = host.panels.length, captureCount = host.captures.length;
    if (olderPicker) assert.equal(olderPicker.cancel?.isCancellationRequested, true, `${operation} picker receives invocation cancellation`);
    pending.resolve(); await obsolete; await flush();
    assert.equal(host.picks.length, pickCount, `${operation} must not display a late picker`); assert.equal(host.panels.length, panelCount, operation); assert.equal(host.captures.length, captureCount, operation);
    assert.deepEqual(host.panels.at(-1).document.resource.after, working());
  }
});

test("superseded baseline and typed-revision pickers receive cancellation and cannot replace the newer anchor", async t => {
  for (const operation of ["baseline", "expression"]) {
    const { host } = createHost(); host.install(); t.after(() => host.registration.dispose()); const pending = deferred(); let older;
    if (operation === "baseline") host.pick = (items, _options, cancel) => { older = { cancel, value: items.find(item => item.mode === "revision") }; return pending.promise; };
    else { host.baselineValue = "HEAD~1"; host.pick = (items, _options, cancel) => { const value = items.find(item => item.mode === "expression"); if (value) older = { cancel, value }; return pending.promise; }; }
    const obsolete = host.open(); await flush(); assert.ok(older, operation);
    const selected = Uri.joinPath(rootUri, "new-anchor.mod"); host.editor.document = host.document(selected); host.baselineValue = undefined; host.pick = items => items.find(item => item.mode === "file") ?? items.find(item => item.mode === "revision");
    await host.open(); assert.equal(older.cancel.isCancellationRequested, true); const pickCount = host.picks.length;
    pending.resolve(older.value); await obsolete; await flush();
    assert.equal(host.picks.length, pickCount); assert.equal(host.captures.length, 1); assert.deepEqual(host.panels[0].document.resource.after, working(selected));
  }
});

test("baseline picker cancels pending discovery on hide or file choice and enables typed revisions after discovery", async t => {
  for (const closeMode of ["hide", "file"]) {
    const { host, git } = createHost(); host.install(); t.after(() => host.registration.dispose());
    const pendingRepository = deferred(); let discoverySignal;
    git.repositoryFor = (_uri, signal) => { discoverySignal = signal; return pendingRepository.promise; };
    const opening = host.open(); await flush();
    const picker = host.nativePickers.at(-1)?.picker;
    assert.ok(picker, "native baseline picker is visible while Git discovery is pending");
    assert.ok(discoverySignal && !discoverySignal.aborted);
    if (closeMode === "hide") picker.hide();
    else picker.accept(picker.items.find(item => item.mode === "file"));
    await flush();
    assert.equal(discoverySignal.aborted, true, `${closeMode} ends pending repository discovery`);
    pendingRepository.resolve({ rootUri }); await opening; await flush();
    if (closeMode === "file") assert.deepEqual(host.captures[0].resource.before, working(baselineUri));
    else assert.equal(host.captures.length, 0);
  }

  const { host, git } = createHost(); host.install(); t.after(() => host.registration.dispose());
  const pendingRepository = deferred(), pendingHistory = deferred(); let discoverySignal;
  git.repositoryFor = (_uri, signal) => { discoverySignal = signal; return pendingRepository.promise; };
  git.history = () => pendingHistory.promise;
  const opening = host.open(); await flush();
  const picker = host.nativePickers.at(-1)?.picker;
  assert.ok(picker, "native baseline picker is visible while Git discovery is pending");
  picker.value = "HEAD~1";
  assert.equal(picker.items.some(item => item.mode === "expression"), false);
  assert.equal(discoverySignal.aborted, false, "typing keeps repository discovery alive");
  pendingRepository.resolve({ rootUri });
  await flush();
  const expression = picker.items.find(item => item.mode === "expression");
  assert.ok(expression, "typed revision is available before history finishes");
  picker.accept(expression);
  pendingHistory.resolve({ commits: [] });
  await opening; await flush();
  assert.equal(discoverySignal.aborted, true, "discovery signal is cleaned up after repository resolution");
  assert.equal(host.captures.length, 1);
  assert.equal(host.captures[0].resource.before.commit, commits.opened, "HEAD~1 resolves to the fixture's opened commit");
});

test("superseded unknown-source recovery and historical owner choices cannot continue after newer explicit selection", async t => {
  for (const operation of ["source", "owner", "provenance"]) {
    const { host, git } = createHost(); host.install(); t.after(() => host.registration.dispose()); const pending = deferred(); let ownerChoice, provenanceChoice;
    if (operation === "owner") {
      const include = Uri.joinPath(rootUri, "written.data"); host.editor.document = host.document(Uri.from({ scheme: "git", path: `${include.path}.git`, query: JSON.stringify({ path: include.fsPath, ref: commits.opened }) })); host.knownOwners = () => [anchorUri];
      host.pick = (items, _options, cancel) => { ownerChoice = { value: items[0], cancel }; return pending.promise; };
    } else {
      host.editor.document = host.document(Uri.from({ scheme: "thirdparty", path: anchorUri.path }));
      if (operation === "source") { host.provenance = () => { throw new Error("Choose source revision"); }; host.select = () => pending.promise; }
      else git.provenance = (_document, signal) => { provenanceChoice = { signal }; return pending.promise; };
    }
    const obsolete = host.open(); await flush();
    host.knownOwners = undefined; host.select = undefined; host.pick = items => items.find(item => item.mode === "file") ?? items[0];
    await host.open({ resourceUri: anchorUri }); const picks = host.picks.length, inputs = host.inputs.length;
    if (ownerChoice) assert.equal(ownerChoice.cancel.isCancellationRequested, true);
    if (provenanceChoice) assert.equal(provenanceChoice.signal.aborted, true);
    pending.resolve(operation === "source" ? [anchorUri] : operation === "owner" ? ownerChoice.value : { repository: { rootUri }, commit: { hash: commits.opened, requested_ref: commits.opened }, file_key: "main.mod" });
    await obsolete; await flush(); assert.equal(host.picks.length, picks); assert.equal(host.inputs.length, inputs); assert.equal(host.captures.length, 1); assert.deepEqual(host.panels[0].document.resource.after, working());
  }
});

test("symbolic Git plaintext and third-party sources require an explicit revision whose source text matches", async t => {
  for (const source of ["symbolic Git", "third-party", "mismatched source"]) {
    const { host } = setup(t), uri = source === "symbolic Git" ? Uri.from({ scheme: "git", path: `${anchorUri.path}.git`, query: JSON.stringify({ path: anchorUri.fsPath, ref: "main" }) }) : Uri.from({ scheme: "thirdparty", path: anchorUri.path });
    host.editor.document = host.document(uri, source === "mismatched source" ? "unrelated displayed bytes" : '@#include computed_name\r\nvar y;\r\n');
    if (source === "symbolic Git") host.editor.document.languageId = "plaintext";
    host.provenance = () => { throw new Error("Source has no fixed provenance"); }; host.select = () => [anchorUri]; host.input = () => commits.opened;
    await host.open(); assert.equal(host.inputs.length, 1); assert.ok(host.inputs[0].cancel, "explicit source revision receives invocation cancellation");
    if (source === "mismatched source") { assert.equal(host.panels.length, 0); assert.equal(host.notifications.length, 1); assert.match(host.notifications[0], /does not match.*source revision/); }
    else { assert.equal(host.last().status, "ready"); assert.deepEqual(host.captures[0].resource.after, historical()); assert.deepEqual(host.captures[0].resource.anchor, historical()); }
  }
});

test("same ordered comparison reuses its custom document and split views share capture with independent filters", async t => {
  const { host } = setup(t); await host.openSaved(comparison()); await host.openSaved(comparison());
  assert.equal(host.custom.size, 1); assert.equal(host.panels.length, 1); assert.equal(host.captures.length, 1);
  const first = host.panels[0], second = await host.split(first.document), choices = { ...host.last(first).choices, search: "goods", layout: "stacked", expanded: { group: false } };
  host.message({ type: "choices", key: host.last(first).key, choices }, first);
  host.message({ type: "ready", key: host.last(second).key, choices: host.last(second).choices }, second);
  assert.equal(host.last(first).choices.search, "goods"); assert.equal(host.last(second).choices.search, ""); assert.equal(host.captures.length, 1);
  assert.equal(host.last(first).token, host.last(second).token);
  host.close(first); assert.equal(second.document.disposed, false); host.source("before", second); await flush(); assert.equal(host.shown.length, 1);
  host.invoke("refreshComparison", second); await flush(); assert.equal(host.captures.length, 2); assert.equal(host.last(second).status, "ready");
});

test("Show model changes refuses a selection after focus moves to another split", async t => {
  const { host } = setup(t); await host.openSaved(comparison());
  const first = host.panels[0], second = await host.split(first.document);
  host.pick = items => {
    host.activePanel = second;
    return items.find(item => item.mode === "file");
  };
  await host.open();
  assert.equal(host.calls.filter(call => call.id === "vscode.openWith").length, 1);
  assert.deepEqual(host.notifications, ["The active comparison changed. Open Show model changes again."]);
});

test("Swap opens a reversed resource while Change comparison restores baseline-to-anchor direction and retains filters", async t => {
  const { host } = setup(t), original = comparison(); await host.openSaved(original);
  const panel = host.panels[0], choices = { ...host.last().choices, search: "calibration", layout: "stacked", expanded: { "occurrence:1": true } };
  host.message({ type: "choices", key: host.last().key, choices }); host.invoke("swapComparisonSides"); await flush();
  const swapped = host.panels.at(-1), resource = swapped.document.resource;
  assert.deepEqual(resource.before, original.after); assert.deepEqual(resource.after, original.before); assert.deepEqual(resource.anchor, original.anchor);
  assert.equal(host.last(swapped).status, "ready");
  assert.equal(host.last(swapped).choices.search, "calibration"); assert.equal(Object.hasOwn(host.last(swapped).choices, "expanded"), false);
  host.pick = items => items.find(item => item.mode === "file"); host.invoke("openChanges", swapped); await flush();
  const changed = host.panels.at(-1).document.resource;
  assert.deepEqual(changed.after, original.anchor); assert.deepEqual(changed.before, working(baselineUri)); assert.equal(panel.disposed, false);
});

test("baseline picker loads bounded pages, accepts a typed expression without another input, and exposes branch/tag rows", async t => {
  const { host, git } = setup(t); let pages = 0;
  git.history = async (_repository, cursor) => { pages++; return cursor ? { commits: [{ hash: commits.old, requested_ref: commits.old, message: "old include-only commit", commitDate: new Date("2026-10-01") }] } : { commits: [{ hash: commits.opened, requested_ref: commits.opened, message: "recent include-only commit", commitDate: new Date("2026-10-08") }], next: { commits: [commits.head], offset: 1 } }; };
  let more = true; host.pick = items => {
    if (more && items.some(item => item.action === "more")) { more = false; return items.find(item => item.action === "more"); }
    return items.find(item => item.mode === "revision" && item.revision?.hash === commits.old);
  };
  await host.open(); assert.equal(pages, 2); assert.equal(host.captures[0].resource.before.commit, commits.old); assert.deepEqual(host.captures[0].resource.after, working());
  host.baselineValue = "HEAD~1"; host.pick = items => items.find(item => item.mode === "expression"); await host.open();
  assert.equal(host.inputs.length, 0, "typing a Git revision does not open a second input box");
  assert.equal(host.panels.at(-1).document.resource.before.requested_ref, "HEAD~1"); assert.equal(host.panels.at(-1).document.resource.before.commit, commits.opened);
  host.pick = items => items.find(item => item.mode === "ref" && item.label === "main"); await host.open();
  assert.equal(host.panels.at(-1).document.resource.before.requested_ref, "main");
  assert.deepEqual(host.panels.at(-1).document.resource.after, working());
});

test("a Git rename requires a choice and missing-root path recovery retains the fixed revision", async t => {
  const { host } = setup(t), oldPath = path.join("archived", "main.mod"), newPath = path.join("models", "renamed.mod");
  host.editor.document = host.document(Uri.joinPath(rootUri, "models", "renamed.mod"));
  host.rename = { before: "archived/main.mod", after: "models/renamed.mod" };
  host.pick = items => items.find(item => item.mode === "revision") ?? items[0]; await host.open();
  assert.equal(host.picks[1].items[0].label, `Use ${oldPath} → ${newPath}`);
  assert.ok(host.last().before.startsWith(`${path.join(rootUri.fsPath, oldPath)} · `));
  assert.equal(host.captures[0].resource.before.root_file, "archived/main.mod");
  assert.equal(host.captures[0].resource.after.root_uri.endsWith("models/renamed.mod"), true);
  const retained = host.panels[0]; host.pick = items => items.find(item => item.mode === "revision"); await host.open(); assert.equal(host.panels.length, 1); assert.equal(retained.disposed, false);
  host.capture = () => { throw new host.ComparisonFailure("MISSING_ROOT", "Before root is absent", "before", "renamed.mod"); };
  await host.openSaved(comparison(historical(commits.old, "renamed.mod"))); assert.equal(host.last().status, "failure");
  host.capture = undefined; host.pick = items => typeof items[0] === "string" ? "main.mod" : items[0]; host.message({ type: "choosePath" }); await flush();
  const restored = host.panels.at(-1).document.resource; assert.equal(restored.before.commit, commits.old); assert.equal(restored.before.root_file, "main.mod");
});

test("historical include ownership uses a candidate root only after a proof at the opened revision", async t => {
  for (const included of [true, false]) {
    const { host, service } = createHost(); host.install(); t.after(() => host.registration.dispose());
    const invoking = Uri.joinPath(rootUri, "written.data"); host.editor.document = host.document(Uri.from({ scheme: "git", path: `${invoking.path}.git`, query: JSON.stringify({ path: invoking.fsPath, ref: commits.opened }) }));
    host.knownOwners = () => [anchorUri]; host.pick = items => items.find(item => item.root_file === "main.mod") ?? items.find(item => item.mode === "revision") ?? items[0];
    host.capture = (resource, cancel, history) => { const result = captured(resource, history, host, service.currentInstance); if (!included) result.inputs.after.file_keys = ["main.mod"]; return result; };
    await host.open(); assert.equal(host.captures[0].resource.before.root_file, "main.mod"); assert.equal(host.captures[0].resource.after.commit, commits.opened);
    if (included) { assert.equal(host.panels.length, 1); assert.equal(host.panels[0].document.resource.after.root_file, "main.mod"); }
    else { assert.equal(host.panels.length, 0); assert.equal(host.notifications.length, 1); assert.match(host.notifications[0], /does not include.*written.data.*bbbbbbb/); }
  }
});

test("Refresh retains selected commits after a branch moves", async t => {
  const { host, git } = setup(t); await host.openSaved(comparison(historical(commits.old, "main.mod", "release")));
  const nativeResolve = git.resolve; git.resolve = (repository, ref) => ref === "release" ? Promise.resolve({ hash: commits.moved, requested_ref: "release", parents: [], message: "new release" }) : nativeResolve(repository, ref);
  host.invoke("refreshComparison"); await flush(); assert.equal(host.captures.at(-1).resource.before.commit, commits.old);
});

test("an added row opens the verified Before file even though the row is absent", async t => {
  const { host, service } = setup(t); let expected;
  host.capture = (resource, cancel, history) => {
    const result = captured(resource, history, host, service.currentInstance), row = result.snapshot.rows[0];
    row.kind = "added"; row.before = null; row.navigation.before = null;
    const beforeKey = [...result.sourceUris.before.keys()][1], afterKey = [...result.sourceUris.after.keys()][1];
    expected = result.sourceUris.before.get(beforeKey).toString();
    result.snapshot.sourceChanges = { files: [{ correspondence: "selected_roots", before: { file_key: beforeKey, exact_text_available: true }, after: { file_key: afterKey, exact_text_available: true } }] };
    return result;
  };
  await host.openSaved(comparison()); host.source("before"); await flush();
  assert.equal(host.shown.length, 1); assert.equal(host.shown[0].document.uri.toString(), expected);
  assert.equal(host.shown[0].document.languageId, "dynare");
  assert.equal(host.shown[0].options.selection.start.line, 0);
  host.panels[0].document.result.snapshot.sourceChanges.files[0].correspondence = "unpaired";
  host.source("before"); await flush(); assert.equal(host.shown.length, 1, "an unpaired source file cannot supply a missing-side link");
});

test("an old source load or validation cannot stale a newer ready comparison", async t => {
  for (const kind of ["load", "validation"]) {
    const { host } = createHost(); host.install(); t.after(() => host.registration.dispose()); await host.openSaved(comparison()); const pending = deferred();
    if (kind === "load") host.loadText = () => pending.promise; else host.validate = () => pending.promise;
    host.source("after"); await flush(); host.loadText = undefined; host.validate = undefined;
    host.invoke("refreshComparison"); await flush(); const token = host.last().token; pending.resolve(undefined); await flush();
    assert.equal(host.last().status, "ready"); assert.equal(host.last().token, token); assert.equal(host.shown.length, 0);
  }
});

test("several contributing sources use an exact native picker and unavailable row sides stay disabled", async t => {
  const { host, service } = setup(t); host.capture = (resource, cancel, history) => {
    const result = captured(resource, history, host, service.currentInstance), row = result.snapshot.rows[0];
    row.navigation.before.written_locations.push({ uri: result.sourceUris.before.get(result.inputs.before.root_file).toString(), range: { start: { line: 1, character: 0 }, end: { line: 1, character: 3 } } }); row.navigation.after = null; return result;
  };
  await host.openSaved(comparison(historical(commits.old), historical())); host.pick = items => items[1]; host.source(); await flush();
  assert.equal(host.shown.length, 1); assert.match(host.picks[0].items[1].description, /Before.*line 2/); assert.equal(host.shown[0].options.selection.start.line, 1);
  host.source("after"); await flush(); assert.equal(host.shown.length, 1);
});

test("reopening a saved custom document captures again, retains selectors and restores per-view display state", async t => {
  const { host } = setup(t), resource = comparison(historical(commits.old), historical()); await host.openSaved(resource);
  const choices = { ...host.last().choices, search: "saved", layout: "stacked", sections: [] }; host.message({ type: "choices", key: host.last().key, choices }); host.close(host.panels[0]);
  await host.openSaved(JSON.parse(resourceQuery(resource))); assert.equal(host.captures.length, 2); assert.equal(host.last().status, "ready"); assert.equal(host.last().choices.search, "saved"); assert.equal(Object.hasOwn(host.last().choices, "sections"), false);
  assert.deepEqual(host.panels.at(-1).document.resource, resource);
});

test("a fresh host restores search and category selection while ignoring retired section and scope filters", async t => {
  const { host } = setup(t), resource = comparison(historical(commits.old), historical());
  await host.openSaved(resource);
  const saved = { ...host.last().choices, search: "saved across reload", group: "symbols:Symbols", sections: [], scope: "firms", groupVisibility: { "symbols:Symbols": false } };
  host.message({ type: "ready", key: host.last().key, choices: saved });
  assert.equal(host.last().choices.search, saved.search); assert.equal(host.last().choices.group, saved.group);
  for (const key of ["sections", "scope", "groupVisibility"]) assert.equal(Object.hasOwn(host.last().choices, key), false);
  const token = host.last().token;
  host.settings.set(anchorUri.toString(), { "diff.sections": [] });
  host.configChanged.fire({ affectsConfiguration: key => key === "dynare.diff.sections" });
  assert.equal(host.last().token, token); assert.equal(host.last().choices.group, saved.group);
});

test("Open changes from a custom tab uses its recorded anchor while activeTextEditor points elsewhere", async t => {
  const { host } = setup(t), anchor = historical(); await host.openSaved(comparison(working(baselineUri), anchor, anchor));
  host.editor.document = host.document(Uri.joinPath(rootUri, "wrong-active.mod")); host.pick = items => items.find(item => item.mode === "file");
  await host.open(); const resource = host.panels.at(-1).document.resource;
  assert.deepEqual(resource.after, anchor); assert.deepEqual(resource.anchor, anchor);
});

test("superseded capture is cancelled and its late result cannot replace the current generation", async t => {
  const { host, service } = setup(t); await host.openSaved(comparison()); const pending = deferred(); let calls = 0;
  host.capture = (resource, cancel, history) => ++calls === 1 ? pending.promise : captured(resource, history, host, service.currentInstance, false);
  host.invoke("refreshComparison"); await flush(); const older = host.captures.at(-1);
  host.invoke("refreshComparison"); await flush(); assert.equal(older.cancel.isCancellationRequested, true); assert.equal(host.last().status, "ready", host.last().message); assert.deepEqual(host.last().rows, []);
  const current = host.last().token; pending.resolve(captured(older.resource, older.history, host)); await flush(); assert.equal(host.last().token, current); assert.deepEqual(host.last().rows, []);
});

test("user progress cancellation has an explicit recovery state and disposal cancels capture and all subscriptions", async t => {
  const { host } = setup(t); await host.openSaved(comparison()); const pending = deferred();
  host.capture = () => pending.promise; host.invoke("refreshComparison"); await flush(); const capture = host.captures.at(-1);
  host.progress.at(-1).source.cancel(); pending.reject(new Error("cancelled capture")); await flush();
  assert.equal(capture.cancel.isCancellationRequested, true); assert.equal(host.last().status, "failure"); assert.match(host.last().message, /cancel|Refresh/i);
  const later = deferred(); host.capture = () => later.promise; host.invoke("refreshComparison"); await flush(); const latest = host.captures.at(-1);
  host.registration.dispose(); assert.equal(latest.cancel.isCancellationRequested, true);
  assert.equal(host.changed.listeners.size, 0); assert.equal(host.configChanged.listeners.size, 0); assert.equal(host.panels[0].received.listeners.size, 0);
  assert.equal(host.panels[0].disposed, true); later.reject(new Error("disposed capture")); await flush();
});

test("Working dependency edits and missing-candidate creation stale only affected inputs; fixed histories ignore unrelated edits", async t => {
  const { host } = setup(t); await host.openSaved(comparison()); const ready = host.last();
  host.changed.fire({ reason: "file", uri: Uri.joinPath(rootUri, "unrelated.data").toString() }); assert.equal(host.last().status, "ready");
  const missing = host.captures[0].resource.after.root_uri.replace("main.mod", "missing.data");
  host.changed.fire({ reason: "file", uri: missing }); assert.equal(host.last().status, "stale"); assert.equal(host.last().rows.length, 1);
  host.source("before"); await flush(); assert.equal(host.shown.length, 0);
  await host.openSaved(comparison(historical(commits.old), historical())); const historyPanel = host.panels.at(-1), token = host.last().token;
  host.changed.fire({ reason: "file", uri: anchorUri.toString() }); assert.equal(host.last(historyPanel).status, "ready"); assert.equal(host.last(historyPanel).token, token);
  host.message({ type: "openSource", token: ready.token, rowId: "/semantic/rows/0", side: "after" }, host.panels[0]); await flush(); assert.equal(host.shown.length, 0);
});

test("exact candidate file watchers and include settings invalidate, while presentation settings keep source actions current", async t => {
  const { host } = setup(t); await host.openSaved(comparison());
  const candidates = host.watchers.filter(watcher => watcher.pattern.baseUri.toString() === rootUri.toString()); assert.ok(candidates.length); assert.ok(candidates.every(watcher => watcher.pattern.pattern === "*"));
  for (const watcher of candidates) watcher.create.fire(Uri.joinPath(rootUri, "missing.data")); assert.equal(host.last().status, "stale");
  host.invoke("refreshComparison"); await flush(); const token = host.last().token;
  host.settings.set(anchorUri.toString(), { "diff.sections": [] }); host.configChanged.fire({ affectsConfiguration: key => key === "dynare.diff.sections" });
  assert.equal(host.last().status, "ready"); assert.equal(host.last().token, token); assert.equal(Object.hasOwn(host.last().choices, "sections"), false);
  await host.openSaved(comparison(historical(commits.old), historical())); const fixed = host.panels.at(-1);
  host.configChanged.fire({ affectsConfiguration: key => key === "dynare.searchPaths" }); assert.equal(host.last(fixed).status, "stale");
});

test("literal candidate watchers accept bracket and brace names, ignore unrelated events and retain native path case rules", async t => {
  const { host, service } = setup(t), candidate = Uri.joinPath(rootUri, "missing[1]{final}.data");
  host.capture = (resource, cancel, history) => { const result = captured(resource, history, host, service.currentInstance); result.inputs.after.dependency_candidates.push(candidate.toString()); return result; };
  await host.openSaved(comparison()); const watchers = host.watchers.filter(watcher => watcher.pattern.baseUri.toString() === rootUri.toString()); assert.ok(watchers.length);
  assert.ok(watchers.every(watcher => watcher.pattern.pattern === "*"));
  for (const watcher of watchers) watcher.create.fire(Uri.joinPath(rootUri, "missing1final.data")); assert.equal(host.last().status, "ready", "glob-looking names must not match a different path");
  for (const watcher of watchers) watcher.change.fire(Uri.joinPath(rootUri, "unrelated.data")); assert.equal(host.last().status, "ready");
  for (const watcher of watchers) watcher.create.fire(candidate); assert.equal(host.last().status, "stale");
  host.invoke("refreshComparison"); await flush(); const current = host.watchers.filter(watcher => !watcher.disposed), varied = Uri.from({ scheme: candidate.scheme, path: candidate.path.toUpperCase() });
  for (const watcher of current) watcher.remove.fire(varied); assert.equal(host.last().status, process.platform === "win32" ? "stale" : "ready");
});

test("root notifications compare the model revision while diagnostic input tokens remain independent", async t => {
  const { host } = setup(t); await host.openSaved(comparison());
  const expected = host.panels[0].document.result.working[0].expected, token = host.last().token;
  host.changed.fire({ reason: "input", root: anchorUri.toString(), inputRevision: "different-diagnostic-token", modelRevision: expected });
  assert.equal(host.last().status, "ready"); assert.equal(host.last().token, token);
  host.changed.fire({ reason: "input", root: anchorUri.toString(), inputRevision: "different-diagnostic-token", modelRevision: "changed-model-view-token" });
  assert.equal(host.last().status, "stale"); assert.equal(host.last().rows.length, 1);
});

test("engine restart rejects fixed-history source actions and cancelled restart results cannot publish", async t => {
  const { host, service } = setup(t); await host.openSaved(comparison(historical(commits.old), historical()));
  service.currentInstance++; host.changed.fire({ reason: "restart" }); assert.equal(host.last().status, "stale"); host.source(); await flush(); assert.equal(host.shown.length, 0);
  host.invoke("refreshComparison"); await flush(); assert.equal(host.last().status, "ready"); assert.equal(host.panels[0].document.instance, service.currentInstance);
});

test("engine lifecycle invalidation stales fixed histories before a replacement can finish and cancels a loading result", async t => {
  const { host, service } = setup(t); await host.openSaved(comparison(historical(commits.old), historical())); const oldInstance = service.currentInstance;
  host.changed.fire({ reason: "lifecycle" }); assert.equal(service.currentInstance, oldInstance); assert.equal(host.last().status, "stale");
  host.source(); host.message({ type: "rootTextDiff" }); await flush(); assert.equal(host.shown.length, 0); assert.equal(host.calls.some(call => call.id === "vscode.diff"), false);
  const pending = deferred(); host.capture = () => pending.promise; host.invoke("refreshComparison"); await flush(); const obsolete = host.captures.at(-1);
  host.changed.fire({ reason: "lifecycle" }); assert.equal(obsolete.cancel.isCancellationRequested, true); assert.equal(host.last().status, "stale");
  pending.resolve(captured(obsolete.resource, obsolete.history, host, oldInstance)); await flush(); assert.equal(host.last().status, "stale");
});

test("source actions use retained side identity, exact bytes and UTF-16 ranges; root text diff uses the same resources", async t => {
  const { host } = setup(t); await host.openSaved(comparison(historical(commits.old), historical()));
  const initial = host.last(); host.source("before"); await flush(); host.source("after"); await flush();
  assert.equal(host.shown.length, 2); assert.notEqual(host.shown[0].document.uri.toString(), host.shown[1].document.uri.toString());
  assert.equal(host.shown[0].document.uri.scheme, historyScheme); assert.equal(host.shown[0].document.getText().slice(3, 5), "😀");
  assert.deepEqual(host.shown[0].options.selection.start, { line: 0, character: 3 }); assert.deepEqual(host.shown[0].options.selection.end, { line: 0, character: 5 });
  assert.equal(host.revalidations.length, 0);
  for (const message of [{ rowId: "missing" }, { side: "outside" }, { token: initial.token - 1 }]) host.source("before", host.panels[0], message);
  await flush(); assert.equal(host.shown.length, 2);
  await host.commands.get("dygnosis.comparisonTextDiff")(anchorUri);
  assert.equal(host.calls.some(call => call.id === "vscode.diff"), false);
  host.invoke("comparisonTextDiff"); await flush(); const call = host.calls.find(call => call.id === "vscode.diff");
  assert.equal(call.args[0].scheme, historyScheme); assert.equal(call.args[1].scheme, historyScheme); assert.equal(call.args[2], "main.mod (aaaaaaa) ↔ main.mod (bbbbbbb)");
});

test("Working source navigation revalidates before and after document load and refuses modified exact text", async t => {
  const { host } = setup(t); await host.openSaved(comparison()); const pending = deferred();
  host.loadText = () => pending.promise; host.source("after"); await flush(); host.validate = () => undefined; pending.resolve(); await flush();
  assert.equal(host.shown.length, 0); assert.equal(host.last().status, "stale");
  host.validate = undefined; host.loadText = undefined; host.invoke("refreshComparison"); await flush();
  const target = host.last().rows[0].navigation.after.written_locations[0], document = host.texts.get(target.uri); document.text += "modified";
  host.source("after"); await flush(); assert.equal(host.shown.length, 0); assert.equal(host.last().status, "stale");
  assert.equal(host.notifications.length, 2); assert.ok(host.notifications.every(message => /Comparison inputs changed/.test(message)));
});

// Guards explicit webview actions bypassing the shared command boundary.
test("reference, root text, captured text and Swap failures each show their cause once", async t => {
  for (const type of ["openReference", "comparisonTextDiff", "swapComparisonSides"]) {
    const { host, service, vscode } = createHost(); host.install(); t.after(() => host.registration.dispose());
    host.capture = (resource, cancel, history) => {
      const result = captured(resource, history, host, service.currentInstance), row = result.snapshot.rows[0];
      result.snapshot.references = [{ pointer: "/reference/0", side: "after", navigation: row.navigation }];
      result.snapshot.sourceChanges = { files: [{ pointer: "/file/0", change: "modified", correspondence: "selected_roots", before: { file_key: result.inputs.before.root_file, exact_text_available: true }, after: { file_key: result.inputs.after.root_file, exact_text_available: true } }] };
      return result;
    };
    await host.openSaved(comparison());
    if (type === "swapComparisonSides") vscode.commands.executeCommand = async () => { throw new Error("editor could not open comparison"); };
    else host.validate = () => { throw new Error("source check failed"); };
    if (type === "openReference") host.message({ type, token: host.last().token, pointer: "/reference/0", side: "after" });
    else await host.commands.get("dygnosis." + type)();
    await flush();
    assert.deepEqual(host.notifications, [type === "swapComparisonSides" ? "editor could not open comparison" : "source check failed"]);
    assert.deepEqual(host.failures, []);
  }
});

test("Text diff opens the sole exact captured file directly and keeps unavailable files in a multi-file picker", async t => {
  const { host } = setup(t);
  host.capture = (resource, _cancel, history) => {
    const result = captured(resource, history, host);
    const beforeKey = result.inputs.before.root_file, afterKey = result.inputs.after.root_file;
    const changedFile = (pointer, oldKey, newKey, available = true) => ({ pointer, change: "modified", correspondence: "selected_roots",
      before: { file_key: oldKey, exact_text_available: available }, after: { file_key: newKey, exact_text_available: available } });
    result.snapshot.sourceChanges = { files: [changedFile("/file/only", beforeKey, afterKey)] };
    return result;
  };
  await host.openSaved(comparison());
  const baselinePicks = host.picks.length;
  host.invoke("comparisonTextDiff"); await flush();
  assert.equal(host.picks.length, baselinePicks, "one total changed file with exact captured text needs no file-selection step");
  assert.equal(host.calls.filter(call => call.id === "vscode.diff").length, 1);
  assert.equal(host.revalidations.length, 1, "Text diff validates the Working source once before dispatch");

  host.capture = (resource, _cancel, history) => {
    const result = captured(resource, history, host);
    const beforeKey = result.inputs.before.root_file, afterKey = result.inputs.after.root_file;
    const changedFile = (pointer, oldKey, newKey, available = true) => ({ pointer, change: "modified", correspondence: "selected_roots",
      before: { file_key: oldKey, exact_text_available: available }, after: { file_key: newKey, exact_text_available: available } });
    result.snapshot.sourceChanges = { files: [
      changedFile("/file/available", beforeKey, afterKey),
      changedFile("/file/unavailable", "missing.data", "missing.data", false),
    ] };
    return result;
  };
  host.invoke("refreshComparison"); await flush();
  const priorDiffs = host.calls.filter(call => call.id === "vscode.diff").length;
  host.pick = items => items.find(item => item.available);
  host.invoke("comparisonTextDiff"); await flush();
  const files = host.picks.at(-1).items;
  assert.equal(files.length, 2, "the picker retains every changed file");
  assert.ok(files.some(item => /Text diff unavailable/.test(item.description)), "the unavailable row remains visible with its reason");
  assert.equal(host.calls.filter(call => call.id === "vscode.diff").length, priorDiffs + 1);
});

test("refreshing during the Text diff picker explains the rejected selection once", async t => {
  const { host } = setup(t);
  host.capture = (resource, _cancel, history) => {
    const result = captured(resource, history, host);
    result.snapshot.sourceChanges.files = [0, 1].map(index => ({
      pointer: "/source_changes/files/" + index, change: "changed", correspondence: index === 0 ? "selected_roots" : "proven_file_identity",
      before: { file_key: result.inputs.before.file_keys[index], exact_text_available: true },
      after: { file_key: result.inputs.after.file_keys[index], exact_text_available: true },
      hunks: [],
    }));
    return result;
  };
  await host.openSaved(comparison());
  const selection = deferred();
  host.pick = () => selection.promise;
  host.invoke("comparisonTextDiff"); await flush();
  const selected = host.picks.at(-1).items[0];
  await host.commands.get("dygnosis.refreshComparison")();
  selection.resolve(selected); await flush();
  assert.equal(host.calls.filter(call => call.id === "vscode.diff").length, 0);
  assert.deepEqual(host.notifications, ["This comparison changed while the action was open. Run the action again."]);
  assert.equal(host.last().status, "ready");
  const load = deferred();
  host.loadText = () => load.promise;
  host.source("after"); await flush();
  await host.commands.get("dygnosis.refreshComparison")();
  load.reject(new Error("Original capture file could not be opened")); await flush();
  assert.equal(host.shown.length, 0);
  assert.equal(host.last().status, "ready");
  assert.deepEqual(host.notifications, Array(2).fill("This comparison changed while the action was open. Run the action again."));
});

test("Text diff for matching Working roots opens immutable captured sides", async t => {
  const { host, vscode } = setup(t);
  const before = { ...working(), analysis: { defines: [{ name: "POLICY", expression: "0" }] } };
  const after = { ...working(), analysis: { defines: [{ name: "POLICY", expression: "1" }] } };
  host.capture = (resource, _cancel, history) => captured(resource, history, host, 1, false);
  await host.openSaved(comparison(before, after));
  const root = host.texts.get(anchorUri.toString()), original = root.getText();
  await host.commands.get("dygnosis.comparisonTextDiff")();
  const call = host.calls.find(item => item.id === "vscode.diff");
  assert.ok(call);
  const [originalUri, modifiedUri] = call.args;
  assert.equal(originalUri.scheme, "dygnosis-captured");
  assert.equal(modifiedUri.scheme, "dygnosis-captured");
  assert.notEqual(originalUri.toString(), modifiedUri.toString());
  root.text += "\n// Live edit";
  for (const uri of [originalUri, modifiedUri]) {
    assert.equal((await vscode.workspace.openTextDocument(uri)).getText(), original);
  }
});

test("Macro context projects include additions, removals and edits with verified source links", async t => {
  const { host } = setup(t);
  const beforeRoot = Uri.joinPath(rootUri, "Before Models", "model.mod"), afterRoot = Uri.joinPath(rootUri, "After Models", "model.mod");
  const removedPath = path.join(path.dirname(beforeRoot.fsPath), "baseline", "premium.inc");
  const addedPath = path.join(path.dirname(afterRoot.fsPath), "policy", "premium.inc");
  host.capture = (resource, _cancel, history) => {
    const result = captured(resource, history, host, 1, false);
    const [oldKey, newKey] = [result.inputs.before.file_keys[1], result.inputs.after.file_keys[1]];
    const extra = (side, filename) => {
      const uri = Uri.file(filename), file_key = filename.split(path.sep).join("/"), text = "// included\n";
      result.texts[side][file_key] = text;
      result.sourceUris[side].set(file_key, uri);
      host.document(uri, text);
      return { file_key, exact_text_available: true };
    };
    const removed = extra("before", removedPath), added = extra("after", addedPath);
    result.snapshot.sourceChanges.executed_includes = { before: [oldKey, removed.file_key], after: [newKey, added.file_key] };
    result.snapshot.sourceChanges.files = [{
      pointer: "/source_changes/files/0", change: "changed", correspondence: "proven_file_identity",
      before: { file_key: oldKey, exact_text_available: true }, after: { file_key: newKey, exact_text_available: true },
      hunks: [{ before_start: 1, after_start: 1, before_lines: 2, after_lines: 2, lines: [{ role: "unchanged", text: "// context" }, { role: "removed", text: "y = 1;" }, { role: "added", text: "y = 2;" }] }],
    }, { pointer: "/source_changes/files/1", change: "removed", correspondence: "unpaired", before: removed, after: null, hunks: [] },
    { pointer: "/source_changes/files/2", change: "added", correspondence: "unpaired", before: null, after: added, hunks: [] }];
    result.inputs.before.analysis = { configuration: { defines: [{ name: "POLICY", expression: "0" }] } };
    result.inputs.after.analysis = { configuration: { defines: [{ name: "POLICY", expression: "1" }] } };
    result.inputs.after.search_paths = ["shared/includes"];
    return result;
  };
  await host.openSaved(comparison(working(beforeRoot), working(afterRoot)));
  const view = host.last(), { rows } = view;
  assert.equal(view.status, "ready", view.message);
  assert.equal(view.before, `${beforeRoot.fsPath} · Working`);
  assert.equal(view.after, `${afterRoot.fsPath} · Working`);
  assert.deepEqual(view.inputNames, { before: path.join("Before Models", "model.mod"), after: path.join("After Models", "model.mod") });
  assert.deepEqual(view.executedIncludes, {
    before: [path.join(path.dirname(beforeRoot.fsPath), "model.data"), removedPath],
    after: [path.join(path.dirname(afterRoot.fsPath), "model.data"), addedPath],
  });
  assert.equal(view.sourcePaths[Uri.file(addedPath).toString()], addedPath);
  assert.deepEqual(view.analysisSummaries.after.search_paths, [path.join("shared", "includes")]);
  assert.ok(rows.every(row => row.section === "macroContext" && row.includeFile));
  assert.deepEqual(rows.map(row => row.kind), ["changed", "removed", "added"]);
  assert.match(rows[0].sourceLabels.before, /\.data:2$/);
  assert.match(rows[0].sourceLabels.after, /\.data:2$/);
  assert.deepEqual(rows.slice(1).map(row => row.sourceLabels), [{ before: path.join("baseline", "premium.inc"), after: null }, { before: null, after: path.join("policy", "premium.inc") }]);
  assert.deepEqual(view.configurationLabels, { before: "POLICY=0", after: "POLICY=1" });
  host.source("before", host.panels[0], { rowId: rows[0].id }); await flush();
  host.source("after", host.panels[0], { rowId: rows[2].id }); await flush();
  assert.deepEqual(host.shown.map(source => source.options.selection.start), [{ line: 1, character: 0 }, { line: 0, character: 0 }]);
  assert.equal(host.shown[0].document.uri.toString(), rows[0].navigation.before.written_locations[0].uri);
  assert.equal(host.shown[1].document.uri.toString(), rows[2].navigation.after.written_locations[0].uri);
});

test("historical source tabs retain captured bytes after the comparison closes and restore through a fresh provider", async t => {
  const { host } = setup(t); await host.openSaved(comparison(historical(commits.old), historical())); host.source(); await flush();
  const written = host.shown[0].document, provider = host.providers.get(historyScheme), text = written.getText(); host.close(host.panels[0]);
  assert.equal(await provider.provideTextDocumentContent(written.uri, new CancellationTokenSource().token), text);
  host.closeText(written); assert.equal(provider.owners(written.uri).length, 0);
  const saved = Uri.from({ scheme: historyScheme, path: written.uri.path, query: written.uri.query });
  assert.match(await provider.provideTextDocumentContent(saved, new CancellationTokenSource().token), /computed_name/);
});

test("failed or incomplete refresh clears authoritative rows and shows a distinct outcome", async t => {
  const { host } = setup(t); await host.openSaved(comparison());
  host.capture = () => { throw new host.ComparisonFailure("INCOMPLETE_INPUT", "Before model input is incomplete", "before"); };
  host.invoke("refreshComparison"); await flush(); assert.equal(host.last().status, "incomplete"); assert.deepEqual(host.last().rows, []);
  host.capture = () => { throw new Error("local object absent"); }; host.invoke("refreshComparison"); await flush(); assert.equal(host.last().status, "failure"); assert.deepEqual(host.last().rows, []);
});

test("incomplete refresh keeps read-only side summaries and removes source actions", async t => {
  const { host } = setup(t); await host.openSaved(comparison());
  const summaries = { before: { requested_analysis: { name: "Policy A", defines: [{ name: "ON", expression: "false" }] }, complete: true, counts: null, counts_cause: "Comparison stopped before counting." },
    after: { requested_analysis: { name: "Policy B", defines: [{ name: "ON", expression: "true" }] }, complete: false, counts: null, counts_cause: "The active include missing.inc is unavailable." } };
  host.capture = () => { throw new host.ComparisonFailure("INCOMPLETE_INPUT", "The active include missing.inc is unavailable.", "after", "missing.inc", summaries); };
  host.invoke("refreshComparison"); await flush();
  const shown = host.shown.length;
  assert.equal(host.last().status, "incomplete"); assert.deepEqual(host.last().rows, []);
  assert.deepEqual(host.last().analysisSummaries, summaries);
  assert.equal(host.panels[0].document.result, undefined);
  host.source("before"); host.source("after"); host.invoke("comparisonTextDiff"); await flush();
  assert.equal(host.shown.length, shown); assert.equal(host.calls.filter(call => call.id === "vscode.diff").length, 0);
});

test("comparison selectors survive reload without source bodies and invalid selectors fail explicitly", () => {
  const resource = comparison(historical(commits.old, "path/model.mod", "release"), historical());
  assert.deepEqual(resourceData(JSON.parse(resourceQuery(resource))), resource); assert.match(resourceName(resource), /aaaaaaa.*bbbbbbb.*dygnosis-changes$/);
  assert.equal(resourceQuery(resource).includes("source text"), false);
  for (const mutate of [value => value.schema_version = 2, value => value.before.commit = "HEAD", value => value.before.root_file = "../model.mod", value => value.after.repository_uri = "command:bad"]) {
    const value = JSON.parse(JSON.stringify(resource)); mutate(value); assert.throws(() => resourceData(value));
  }
  assert.equal(selector({ kind: "working", root_uri: "untitled:/draft.mod" }), true);
});

test("comparison tab names both different files", () => {
  const resource = comparison({ kind: "working", root_uri: "file:///models/alternative.mod" }, working());
  assert.match(resourceName(resource), /^alternative\.mod → main\.mod\.dygnosis-changes$/);
  const sameNames = comparison(working(Uri.file("/scenarios/shared/main.mod")), working(Uri.file("/calibration/shared/main.mod")));
  assert.match(resourceName(sameNames), /^main\.mod \(scenarios\) → main\.mod \(calibration\)\.dygnosis-changes$/);
});

test("a configuration name with path separators keeps the full comparison caption in one URI segment", async t => {
  const { host } = setup(t);
  const before = { ...working(baselineUri), analysis: { name: "Policy/A\\B" } };
  await host.openSaved(comparison(before, working()));
  const caption = host.panels[0].document.uri.path.split("/").at(-1);
  assert.match(caption, /^baseline\.mod · Policy∕A∖B → main\.mod/);
  assert.equal(host.panels[0].document.resource.before.analysis.name, before.analysis.name);
});

test("opening the same selectors reuses a restored tab with the old caption", async t => {
  const { host, vscode } = setup(t);
  const resource = comparison(working(baselineUri), working());
  const uri = Uri.from({ scheme: "dygnosis-changes", path: "/main.mod · Working → Working.dygnosis-changes", query: resourceQuery(resource) });
  await vscode.commands.executeCommand("vscode.openWith", uri, changesViewType);
  await host.file();
  assert.equal(host.panels.length, 1);
  assert.equal(host.calls.filter(call => call.id === "vscode.openWith").at(-1).args[0].toString(), uri.toString());
});

test("analysis selectors retain independent choices and paths across resource reload", () => {
  const left = { ...working(), analysis: { name: "Policy A", defines: [{ name: "N", expression: "1" }] }, search_paths: ["/models/a"] };
  const right = { ...working(), analysis: {}, search_paths: ["/models/b"] };
  const resource = comparison(left, right);
  assert.deepEqual(resourceData(JSON.parse(resourceQuery(resource))), resource);
  assert.match(resourceName(resource), /Policy A.*Source/);
  for (const analysis of [{ defines: [{ name: "N", expression: null }] }, { overrides: [{ kind: "unknown" }] }]) assert.equal(selector({ ...left, analysis }), false);
  assert.equal(selector({ ...left, search_paths: [null] }), false);
});

test("equation selection is part of saved comparison identity and its visible label", () => {
  const selection = { mode: "include", tag: "kind", values: ["core", "policy"] };
  const resource = comparison({ ...working(), analysis: { equation_selection: selection } }, { ...working(), analysis: { equation_selection: { ...selection, mode: "exclude" } } });
  assert.deepEqual(resourceData(JSON.parse(resourceQuery(resource))), resource);
  assert.match(resourceName(resource), /Include kind=core,policy.*Exclude kind=core,policy/);
  assert.equal(selector({ ...working(), analysis: { equation_selection: { mode: "include", values: [] } } }), false);
});

test("config comparison fixes the current unsaved configuration as After and chooses one saved Before", async t => {
  const { host, service } = setup(t);
  service.supportsAnalysisConfiguration = true;
  const proof = { schema_version: 1, root_uri: anchorUri.toString(), document_uri: anchorUri.toString(), document_version: null, revision: "current-source",
    analysis: { state: "selected", selection: { configuration_id: "live", name: "Unsaved policy", preview: true, invocation_scope: "explicit_macro_inputs" }, configuration: { defines: [{ name: "N", expression: "2" }] }, selection_generation: 3, include_paths: ["/active"], macro_complete: true, model_complete: true, overrides: [] }, sites: [], source_coverage: { complete: true } };
  service.analysisContext = async () => proof;
  let changes = 0; service.setAnalysisConfiguration = async () => { changes++; };
  host.savedConfigurations = [{ name: "Policy A", root: "main.mod", analysis: { defines: [{ name: "N", expression: "1" }] }, includePaths: ["chosen/a"], bindings: [] }];
  host.engine = (command, [request]) => {
    assert.equal(command, "dynare/analysisContext"); assert.equal(request.expected_revision, proof.revision);
    return { ...proof, prepared_analysis: request.prepare_analysis, prepared_include_paths: request.include_paths ?? ["/inherited"] };
  };
  host.pick = items => items.find(item => item.mode === "config") ?? items.find(item => item.label === "Policy A");
  await host.open();
  assert.equal(changes, 0);
  assert.equal(host.captures.length, 1);
  assert.deepEqual(host.captures[0].resource.before.analysis.defines, [{ name: "N", expression: "1" }]);
  assert.deepEqual(host.captures[0].resource.before.search_paths, [path.resolve(rootUri.fsPath, "chosen/a")]);
  assert.deepEqual(host.captures[0].resource.after.analysis.defines, [{ name: "N", expression: "2" }]);
  assert.deepEqual(host.captures[0].resource.after.search_paths, ["/active"]);
  assert.equal(host.last().status, "ready");
  const saved = resourceData(JSON.parse(host.panels[0].document.uri.query));
  assert.deepEqual(saved.before.analysis.defines, [{ name: "N", expression: "1" }]);
  assert.deepEqual(saved.after.analysis.defines, [{ name: "N", expression: "2" }]);
  assert.deepEqual(host.picks[0].items.filter(item => item.mode === "file" || item.mode === "config").map(item => item.label), ["Model file…", "Configuration…"]);
});

test("explicit comparison choices can complete while the live root is incomplete", async t => {
  const { host, service, vscode, git, token } = createHost(), { HistoricalSources } = load("history_sources", vscode), history = new HistoricalSources(async () => "unused"); t.after(() => history.dispose());
  const { captureComparison } = load("snapshot_compare", vscode);
  service.supportsAnalysisConfiguration = true;
  host.modelInfo = () => ({ revision: "stale-live-context", complete: false, message: "The live preview is stale." });
  service.validateComparisonInputs = async inputs => { assert.ok(inputs.before.guards.length && inputs.after.guards.length); return true; };
  const resource = comparison({ ...working(), analysis: { defines: [{ name: "N", expression: "1" }] }, search_paths: [] }, { ...working(), analysis: { defines: [{ name: "N", expression: "2" }] }, search_paths: [] });
  const result = await captureComparison(service, async () => git, history, resource, token());
  assert.equal(result.snapshot.rows.length, 1);
  assert.deepEqual(result.texts.before, result.texts.after, "semantic differences can have identical original source text");
  assert.equal(host.revalidations.length, 0, "captured guards do not reselect the live configuration");
  assert.equal(host.engineCalls[0].args[0].before.analysis.defines[0].expression, "1");
  assert.equal(host.engineCalls[0].args[0].after.analysis.defines[0].expression, "2");
  host.engine = (_command, [request]) => { const result = snapshotResponse(request); result.inputs.after.analysis.configuration.defines[0].expression = "999"; return result; };
  await assert.rejects(captureComparison(service, async () => git, history, resource, token()), /different analysis choices/);
});

test("capture validates both incomplete comparison summaries without retaining navigation", async t => {
  const { host, service, vscode, git, token } = createHost(), { HistoricalSources } = load("history_sources", vscode), history = new HistoricalSources(async () => "unused"); t.after(() => history.dispose());
  const { captureComparison, ComparisonFailure } = load("snapshot_compare", vscode);
  const resource = comparison({ ...working(), analysis: { name: "Policy A", defines: [{ name: "ON", expression: "false" }] } }, { ...working(), analysis: { name: "Policy B", defines: [{ name: "ON", expression: "true" }] } });
  const key = "parts/missing.inc", message = `Active include ${key} is absent or unreadable`;
  let malformed = false;
  host.engine = (_command, [request]) => {
    const result = snapshotResponse(request), before = result.inputs.before.analysis, after = result.inputs.after.analysis;
    after.model_complete = false;
    if (malformed) after.configuration.defines[0].expression = "false";
    return { state: "failure", code: "INCOMPLETE_INPUT", side: "after", message, file_key: key, analysis_summaries: {
      before: { analysis: before, complete: true, counts: null, counts_cause: "Comparison stopped before counting." },
      after: { analysis: after, complete: false, counts: null, counts_cause: message } } };
  };
  await assert.rejects(captureComparison(service, async () => git, history, resource, token()), error => {
    assert.ok(error instanceof ComparisonFailure); assert.equal(error.code, "INCOMPLETE_INPUT");
    assert.equal(error.summaries.after.counts_cause, `Active include ${path.join("parts", "missing.inc")} is absent or unreadable`);
    assert.equal(error.message, `After: ${error.summaries.after.counts_cause}`);
    assert.equal(error.summaries.before.analysis.configuration.name, "Policy A"); assert.equal(error.summaries.before.complete, true);
    assert.equal(error.summaries.after.analysis.configuration.name, "Policy B"); assert.equal(error.summaries.after.complete, false);
    assert.equal(error.summaries.before.counts, null); assert.equal(error.summaries.after.counts, null);
    assert.equal(error.summaries.after.navigation, undefined); return true;
  });
  malformed = true;
  await assert.rejects(captureComparison(service, async () => git, history, resource, token()), /different analysis choices/);
});

test("frozen comparison survives live selection change but invalidates for a B-only source change", async t => {
  const { host, service } = setup(t);
  let current = true; service.validateComparisonInputs = async () => current;
  host.capture = (resource, _token, history) => {
    const result = captured(resource, history, host, service.currentInstance);
    for (const side of ["before", "after"]) result.inputs[side].guards = [{ file: result.inputs[side].root_file }];
    return result;
  };
  await host.openSaved(comparison(working(baselineUri), working()));
  const panels = host.panels.length;
  host.changed.fire({ root: anchorUri.toString(), reason: "input", modelRevision: "different-live-choice" }); await flush();
  assert.equal(host.last().status, "ready");
  host.source("after"); await flush();
  assert.equal(host.shown.length, 1); assert.equal(host.panels.length, panels);
  const onlyAfter = [...host.panels[0].document.result.sourceUris.after.values()].at(-1);
  current = false; host.changed.fire({ uri: onlyAfter.toString(), reason: "file" }); await flush();
  assert.equal(host.last().status, "stale");
});

test("capture handshake pins IDs and Working revision while only engine-requested historical paths are loaded", async t => {
  const { host, service, vscode, git, token } = createHost(), { HistoricalSources } = load("history_sources", vscode), history = new HistoricalSources(async () => "unused"); t.after(() => history.dispose());
  const { captureComparison } = load("snapshot_compare", vscode); host.settings.set(rootUri.toString(), { searchPaths: ["common", "common"] }); let calls = 0;
  host.engine = (_command, [request]) => ++calls === 1 ? { state: "needs_sources", requests: [{ side: "before", input_id: request.before.input_id, file_keys: ["computed.data"] }] } : snapshotResponse(request);
  const result = await captureComparison(service, async () => git, history, comparison(), token());
  assert.deepEqual(host.loaded, ["computed.data"]); assert.equal(host.engineCalls.length, 2);
  assert.equal(host.engineCalls[0].args[0].before.input_id, host.engineCalls[1].args[0].before.input_id);
  assert.equal(host.engineCalls[0].args[0].after.expected_revision, host.engineCalls[1].args[0].after.expected_revision);
  assert.deepEqual(host.engineCalls[1].args[0].before.search_paths, ["common"]); assert.equal(Object.hasOwn(host.engineCalls[1].args[0].before.sources, "unused.data"), false);
  assert.equal(result.snapshot.rows[0].navigation.before.written_locations[0].uri.startsWith(`${historyScheme}:`), true); assert.equal(result.instance, 1);
});

test("capture refuses no-progress, wrong-side IDs, absent manifest keys and Working-source requests", async t => {
  for (const kind of ["no-progress", "wrong-id", "outside", "working"]) {
    const { host, service, vscode, git, token } = createHost(), { HistoricalSources } = load("history_sources", vscode), history = new HistoricalSources(async () => "unused"); t.after(() => history.dispose());
    const { captureComparison } = load("snapshot_compare", vscode);
    host.engine = (_command, [request]) => ({ state: "needs_sources", requests: [{ side: kind === "working" ? "after" : "before", input_id: kind === "wrong-id" ? request.after.input_id : request[kind === "working" ? "after" : "before"].input_id, file_keys: [kind === "outside" ? "not-in-tree.data" : kind === "no-progress" ? "main.mod" : "computed.data"] }] });
    await assert.rejects(captureComparison(service, async () => git, history, comparison(), token()), /progress|invalid historical|outside its captured tree/);
    assert.equal(host.engineCalls.length, 1);
  }
});

test("snapshot navigation rejects side-ID mismatches and unregistered file keys before source tabs can open", async t => {
  for (const wrong of ["input_id", "file_key"]) {
    const { host, service, vscode, git, token } = createHost(), { HistoricalSources } = load("history_sources", vscode), history = new HistoricalSources(async () => "unused"); t.after(() => history.dispose());
    const { captureComparison } = load("snapshot_compare", vscode);
    host.engine = (_command, [request]) => { const result = snapshotResponse(request); result.navigation.rows[0].before.written_locations[0][wrong] = wrong === "input_id" ? request.after.input_id : "unregistered.data"; return result; };
    await assert.rejects(captureComparison(service, async () => git, history, comparison(), token()), /unsupported comparison|outside its captured input/); assert.equal(host.shown.length, 0);
  }
});

test("snapshot results must retain the requested side, source identity and exact registered source map", async t => {
  const mutations = {
    "Git kind": result => result.inputs.before.kind = "working",
    "Git root": result => result.inputs.before.root_file = "another.mod",
    "Git repository": result => result.inputs.before.repository_uri = Uri.joinPath(rootUri, "other-repository").toString(),
    "Git commit": result => result.inputs.before.commit = commits.moved,
    "Git requested ref": result => result.inputs.before.requested_ref = "other-tag",
    "Git policy": result => result.inputs.before.source_policy = "editor_buffers_and_disk",
    "Working root": result => result.inputs.after.root_uri = baselineUri.toString(),
    "Working revision": result => result.inputs.after.expected_revision = "other-model-revision",
    "Working policy": result => result.inputs.after.source_policy = "git_tree",
    "duplicate file keys": result => result.inputs.before.file_keys.push(result.inputs.before.root_file),
    "missing root key": result => { result.inputs.before.file_keys = []; result.sources.before = {}; },
    "extra source body": result => result.sources.before["unregistered.data"] = "model; y=999; end;",
    "missing source body": result => delete result.sources.before[result.inputs.before.root_file],
    "substituted root body": result => result.sources.before[result.inputs.before.root_file] += "model; y=999; end;",
  };
  for (const [name, mutate] of Object.entries(mutations)) {
    const { host, service, vscode, git, token } = createHost(), { HistoricalSources } = load("history_sources", vscode), history = new HistoricalSources(async () => "unused"); t.after(() => history.dispose());
    const held = new Set(), retain = history.retain.bind(history), release = history.release.bind(history);
    history.retain = (holder, ...args) => { held.add(holder); return retain(holder, ...args); }; history.release = holder => { held.delete(holder); return release(holder); };
    const { captureComparison } = load("snapshot_compare", vscode);
    host.engine = (_command, [request]) => { const result = snapshotResponse(request); mutate(result); return result; };
    await assert.rejects(captureComparison(service, async () => git, history, comparison(), token()), /snapshot inputs|snapshot identity|source list|historical text/, name);
    assert.equal(held.size, 0, `${name} cannot retain navigable historical bytes`); assert.equal(host.shown.length, 0);
  }
});

test("historical requested includes must match acquired bytes and preserve the parser newline rule", async t => {
  for (const mutation of ["substituted include", "lone CR normalization", "CRLF replacement"]) {
    const { host, service, vscode, git, token } = createHost(), { HistoricalSources } = load("history_sources", vscode), history = new HistoricalSources(async () => "unused"); t.after(() => history.dispose());
    const originalCapture = git.capture; git.capture = async (...args) => { const capture = await originalCapture(...args); capture.sources["main.mod"].text += "// lone terminator\r"; return capture; };
    const { captureComparison } = load("snapshot_compare", vscode); let calls = 0;
    host.engine = (_command, [request]) => {
      if (++calls === 1) return { state: "needs_sources", requests: [{ side: "before", input_id: request.before.input_id, file_keys: ["computed.data"] }] };
      const result = snapshotResponse(request);
      if (mutation === "substituted include") result.sources.before["computed.data"] += "// substituted object\n";
      else result.sources.before["main.mod"] = mutation === "lone CR normalization" ? result.sources.before["main.mod"].replace(/\r(?!\n)/g, "\n") : result.sources.before["main.mod"].replace(/\r\n/g, "\n");
      return result;
    };
    const capture = captureComparison(service, async () => git, history, comparison(), token());
    if (mutation === "lone CR normalization") { const result = await capture; assert.match(result.texts.before["main.mod"], /computed_name\r\n/); assert.equal(result.texts.before["main.mod"].endsWith("\n"), true); }
    else await assert.rejects(capture, /historical text differs/, mutation);
    assert.deepEqual(host.loaded, ["computed.data"]);
  }
});

test("snapshot navigation must use the verified envelope and the exact historical commit", async t => {
  const mutations = {
    "navigation root": result => result.navigation.before.root_file = "other.mod",
    "navigation revision": result => result.navigation.before.revision = "other-revision",
    "navigation incomplete": result => result.navigation.before.complete = false,
    "historical target commit": result => result.navigation.rows[0].before.written_locations[0].commit = commits.moved,
    "missing historical target commit": result => delete result.navigation.rows[0].before.written_locations[0].commit,
    "Working target commit": result => result.navigation.rows[0].after.written_locations[0].commit = commits.old,
  };
  for (const [name, mutate] of Object.entries(mutations)) {
    const { host, service, vscode, git, token } = createHost(), { HistoricalSources } = load("history_sources", vscode), history = new HistoricalSources(async () => "unused"); t.after(() => history.dispose());
    const held = new Set(), retain = history.retain.bind(history), release = history.release.bind(history);
    history.retain = (holder, ...args) => { held.add(holder); return retain(holder, ...args); }; history.release = holder => { held.delete(holder); return release(holder); };
    const { captureComparison } = load("snapshot_compare", vscode);
    host.engine = (_command, [request]) => { const result = snapshotResponse(request); mutate(result); return result; };
    await assert.rejects(captureComparison(service, async () => git, history, comparison(), token()), /unsupported comparison/, name); assert.equal(held.size, 0); assert.equal(host.shown.length, 0);
  }
});

test("snapshot capture refuses Working changes, cancellation, engine restart and unavailable historical capabilities", async t => {
  for (const kind of ["changed", "cancel", "restart", "capability"]) {
    const { host, service, vscode, git } = createHost(), { HistoricalSources } = load("history_sources", vscode), history = new HistoricalSources(async () => "unused"); t.after(() => history.dispose());
    const { captureComparison } = load("snapshot_compare", vscode), cancel = new CancellationTokenSource();
    if (kind === "changed") host.validate = () => undefined;
    if (kind === "capability") service.client.initializeResult.capabilities.experimental = {};
    host.engine = (_command, [request]) => { if (kind === "cancel") cancel.cancel(); if (kind === "restart") service.currentInstance++; return snapshotResponse(request); };
    await assert.rejects(captureComparison(service, async () => git, history, comparison(), cancel.token), /changed|cancelled|bundled binary|does not support current model comparisons/);
  }
});

test("menu updates reuse known model eligibility without rediscovering owners or clearing a valid context", async t => {
  const env = createHost(), { host, service } = env;
  let discoveries = 0;
  host.rootFor = () => { ++discoveries; return anchorUri; };
  service.sourceMenuFacts = () => ({ hasModel: true, modelContext: true });
  const context = activateHost(env);
  t.after(() => context.subscriptions.forEach(item => item.dispose?.()));
  host.modelUpdated.fire();
  host.tabsChanged.fire();
  await flush();
  assert.equal(discoveries, 0);
  for (const name of ["dygnosis.modelContext", "dygnosis.changesContext"]) {
    const updates = host.calls.filter(call => call.id === "setContext" && call.args[0] === name);
    assert.ok(updates.length && updates.every(call => call.args[1] === true), name);
  }
});

test("extension activation registers Changes and updates context when its tab is focused", async () => {
  const env = createHost(), { host, vscode } = env, context = activateHost(env); assert.equal(host.registeredChanges, 1); await flush();
  host.activeTab = { input: new vscode.TabInputCustom(Uri.from({ scheme: "dygnosis-changes", path: "/saved.dygnosis-changes", query: resourceQuery(comparison()) }), changesViewType) };
  host.tabsChanged.fire(); await flush();
  const update = host.calls.filter(call => call.id === "setContext" && call.args[0] === "dygnosis.changesContext").at(-1); assert.equal(update.args[1], true);
  host.activeTab = undefined;
  host.editor.document = host.document(Uri.from({ scheme: "git", path: `${anchorUri.path}.git`, query: JSON.stringify({ path: anchorUri.fsPath, ref: commits.opened }) })); host.editor.document.languageId = "plaintext";
  host.editorChanged.fire(); await flush();
  const historicalContext = host.calls.filter(call => call.id === "setContext" && call.args[0] === "dygnosis.changesContext").at(-1); assert.equal(historicalContext.args[1], true, "a built-in fixed .mod.git source retains Open changes context even when inferred as plaintext");
  for (const item of context.subscriptions) item.dispose?.();
});

test("activation exposes unknown-source recovery and exact known include paths for arbitrary extensions", async t => {
  const env = createHost(), { host, service } = env, context = activateHost(env); t.after(() => context.subscriptions.forEach(item => item.dispose?.())); await flush();
  const readContext = name => host.calls.filter(call => call.id === "setContext" && call.args[0] === name).at(-1)?.args[1];
  for (const [uri, languageId] of [
    [Uri.from({ scheme: "git", path: `${anchorUri.path}.git`, query: JSON.stringify({ path: anchorUri.fsPath, ref: "main" }) }), "plaintext"],
    [Uri.from({ scheme: "thirdparty", path: anchorUri.path }), "dynare"],
  ]) {
    host.editor.document = host.document(uri); host.editor.document.languageId = languageId; host.editorChanged.fire(); await flush();
    assert.equal(readContext("dygnosis.changesContext"), true, `${uri.scheme} can choose fixed source provenance`); assert.equal(readContext("dygnosis.modelContext"), false);
  }
  const included = [Uri.joinPath(rootUri, "definitions.data").path, Uri.joinPath(rootUri, "definitions").path]; host.includedFiles = included;
  host.changed.fire({ reason: "input" }); await flush(); assert.deepEqual(readContext("dygnosis.knownIncludedPaths"), included);
  service.currentInstance++; host.includedFiles = []; host.changed.fire({ reason: "lifecycle" }); await flush(); assert.deepEqual(readContext("dygnosis.knownIncludedPaths"), []);
});

test("fresh owner facts enable plaintext historical include context without another editor or invalidation event", async t => {
  const env = createHost(), { host } = env, context = activateHost(env); t.after(() => context.subscriptions.forEach(item => item.dispose?.())); await flush();
  const readContext = name => host.calls.filter(call => call.id === "setContext" && call.args[0] === name).at(-1)?.args[1], known = new Set();
  host.knownOwners = uri => known.has(uri.toString()) ? [anchorUri] : [];
  for (const name of ["definitions.data", "definitions"]) {
    const written = Uri.joinPath(rootUri, name), historicalUri = Uri.from({ scheme: "git", path: `${written.path}.git`, query: JSON.stringify({ path: written.fsPath, ref: commits.opened }) });
    host.editor.document = host.document(historicalUri); host.editor.document.languageId = "plaintext"; host.editorChanged.fire(); await flush();
    assert.equal(readContext("dygnosis.changesContext"), false, `${name} has no current owner candidate`);
    known.add(written.toString()); host.includedFiles = [written.path]; host.modelUpdated.fire({ root: anchorUri }); await flush();
    assert.equal(readContext("dygnosis.changesContext"), true, `${name} gains the historical owner entrance after asynchronous facts arrive`);
    assert.equal(readContext("dygnosis.modelContext"), false); assert.deepEqual(readContext("dygnosis.knownIncludedPaths"), [written.path]); assert.equal(host.editor.document.uri.toString(), historicalUri.toString()); assert.equal(host.editor.document.languageId, "plaintext");
    known.clear(); host.includedFiles = []; host.modelUpdated.fire({ root: anchorUri }); await flush();
    assert.equal(readContext("dygnosis.changesContext"), false); assert.deepEqual(readContext("dygnosis.knownIncludedPaths"), []);
  }
  assert.equal(host.modelUpdated.listeners.size, 1); context.subscriptions.forEach(item => item.dispose?.()); assert.equal(host.modelUpdated.listeners.size, 0);
});

test("SCM contribution enables explicit resource selection independently of the active editor and includes proven paths", () => {
  const { contributes } = require("../package.json"), command = contributes.commands.find(item => item.command === "dygnosis.openChanges"), scm = contributes.menus["scm/resourceState/context"].find(item => item.command === command.command);
  assert.equal(command.enablement, undefined, "global command enablement cannot use the unrelated active editor context");
  assert.match(scm.when, /scmProvider == git/); assert.match(scm.when, /resourcePath in dygnosis\.knownIncludedPaths/);
  // The SCM menu must accept the same model extensions as the comparison handler.
  const [, pattern, flags] = scm.when.match(/resourceExtname =~ \/([^/]+)\/([a-z]*)/);
  const model = new RegExp(pattern, flags);
  for (const ext of [".mod", ".MOD", ".Dyn", ".DYN"]) assert.ok(model.test(ext), ext);
  for (const ext of [".inc", ".modx", ".txt"]) assert.ok(!model.test(ext), ext);
  assert.equal(scm.when.includes("dygnosis.changesContext"), false); assert.equal(scm.when.includes("inc"), false, "include eligibility comes from proven paths rather than an extension list");
});

test("source rounds omit only a confirmed Git tree and retry an evicted manifest without repinning", async t => {
  // The comparison must keep its acquired bodies and original Working
  // revision, including when another editor takes the server's tree slot.
  for (const mode of ["legacy", "declined", "reuse", "evicted"]) {
    const { host, service, vscode, git, token } = createHost();
    const { HistoricalSources } = load("history_sources", vscode);
    const history = new HistoricalSources(async () => "unused");
    t.after(() => history.dispose());
    const { captureComparison } = load("snapshot_compare", vscode);
    if (mode !== "legacy") service.client.initializeResult.capabilities.experimental.dygnosis.compareModelSnapshots.reuse_manifests = true;
    let calls = 0, first;
    host.engine = (_command, [request, options]) => {
      if (++calls === 1) {
        first = request;
        assert.ok(first.before.manifest["computed.data"]);
        assert.equal(options?.reuse_manifests, mode === "legacy" ? undefined : true);
        return { state: "needs_sources", manifest_id: mode === "declined" ? undefined : "lease",
          requests: [{ side: "before", input_id: request.before.input_id, file_keys: ["computed.data"] }] };
      }
      const reused = calls === 2 && (mode === "reuse" || mode === "evicted");
      assert.deepEqual(request.after, first.after);
      assert.deepEqual(request.before, {
        ...first.before, manifest: reused ? {} : first.before.manifest,
        sources: { ...first.before.sources, "computed.data": { kind: "text", text: "// 😀 computed.data\nmodel; y=1; end;\n" } },
      });
      if (reused) {
        assert.equal(options.reuse_manifests, "lease");
        if (mode === "evicted") return { state: "needs_manifests" };
      }
      return snapshotResponse(request);
    };
    const result = await captureComparison(service, async () => git, history, comparison(), token());
    assert.equal(calls, mode === "evicted" ? 3 : 2);
    assert.deepEqual(host.loaded, ["computed.data"]);
    assert.equal(result.snapshot.complete, true);
  }
});
