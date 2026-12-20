const { compiledModule, importedModule } = require("./helpers/extension_modules.cjs");
const assert = require("node:assert/strict");
const { MarkdownString, tooltipText } = require("./helpers/markdown.cjs");
const test = require("node:test");
const Module = require("node:module");
const { URL } = require("node:url");

class Disposable {
  constructor(dispose) { this.callback = dispose; }
  dispose() { this.callback?.(); this.callback = undefined; }
}
class Emitter {
  listeners = new Set();
  event = listener => { this.listeners.add(listener); return new Disposable(() => this.listeners.delete(listener)); };
  fire(value) { for (const listener of [...this.listeners]) listener(value); }
  dispose() { this.listeners.clear(); }
}
function uri(value) {
  const parsed = new URL(value);
  return { scheme: parsed.protocol.slice(0, -1), path: parsed.pathname, fsPath: decodeURIComponent(parsed.pathname), toString: () => value };
}
function document(value = "file:///workspace/main.mod", extra = {}) {
  return { uri: uri(value), languageId: "dynare", version: 1, isClosed: false, ...extra };
}
function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((done, fail) => { resolve = done; reject = fail; });
  return { promise, resolve, reject };
}
const flush = () => new Promise(resolve => setImmediate(resolve));
let host;
const vscode = {
  Disposable, MarkdownString, EventEmitter: Emitter, Uri: { parse: uri },
  StatusBarAlignment: { Left: 1 },
  window: {
    get activeTextEditor() { return host.editor; },
    createStatusBarItem: (id, alignment, priority) => {
      const item = { id, alignment, priority, visible: false, disposed: false, show() { this.visible = true; }, hide() { this.visible = false; }, dispose() { this.disposed = true; } };
      host.items.push(item);
      return item;
    },
    onDidChangeActiveTextEditor: listener => host.active.event(listener),
  },
  workspace: {
    asRelativePath: value => value.path,
    getConfiguration: (section, scope) => {
      host.scopes.push({ section, scope });
      const configuration = host.resourceSettings.get(scope.uri.toString()) ?? {};
      return { get: (key, fallback) => configuration[key] ?? host.settings[key] ?? fallback };
    },
    onDidChangeTextDocument: listener => host.edited.event(listener),
    onDidCloseTextDocument: listener => host.closed.event(listener),
    onDidChangeConfiguration: listener => host.configured.event(listener),
  },
};
const originalLoad = Module._load;
Module._load = function(id, ...args) {
  if (id === "vscode") return vscode;
  if (importedModule(id, args[0]) === "client" && args[0]?.filename.endsWith("status.js")) return {
    isAnalysisDocument: doc => doc.languageId === "dynare" && ["file", "untitled"].includes(doc.uri.scheme),
    isRootUri: value => ["file", "untitled"].includes(value.scheme) && /\.(mod|dyn)$/i.test(value.path),
  };
  return originalLoad.call(this, id, ...args);
};
const { modelStatus, registerStatus } = require(compiledModule("status"));
const { RequestActivity } = require(compiledModule("activity"));
Module._load = originalLoad;

function facts(doc = document(), overrides = {}) {
  return {
    schema_version: 1, root_uri: doc.uri.toString(), document_uri: doc.uri.toString(), document_version: doc.version,
    revision: "current", client_instance: 1, complete: true, owner_roots: [doc.uri.toString()],
    statements: [], declarations: [], equations: [], related_files: [], block_categories: [], first_model_anchor: null,
    n_endogenous: 4, n_exogenous: 2, n_parameters: 1, n_equations: 3,
    endogenous: ["a", "b", "c", "d"], exogenous: ["e", "f"], parameters: ["p"],
    static: ["a"], predetermined: ["b"], forward_looking: ["c"], mixed: ["d"],
    heterogeneity_dimensions: [{ dimension: "households", n_endogenous: 100, n_exogenous: 10, n_parameters: 20, n_equations: 90,
      endogenous: [], exogenous: [], parameters: [], static: ["h"], predetermined: [], forward_looking: [], mixed: [] }],
    ...overrides,
  };
}
function analysis(configuration = {}, extra = {}) {
  return { state: "selected", selection: { configuration_id: "choice", name: null, preview: false, invocation_scope: "explicit_macro_inputs" },
    configuration, selection_generation: 1, include_paths: null, macro_complete: true, model_complete: true, overrides: [], ...extra };
}
function setup(doc = document()) {
  host = { editor: doc ? { document: doc } : undefined, settings: {}, resourceSettings: new Map(), scopes: [], items: [],
    active: new Emitter(), edited: new Emitter(), closed: new Emitter(), configured: new Emitter() };
  const changed = new Emitter();
  const activityChanged = new Emitter();
  const service = {
    client: {}, currentInstance: 1, supportsModelInfo: true, logged: [], requests: [],
    log: message => service.logged.push(message), onDidChange: changed.event,
    onDidChangeActivity: activityChanged.event, modelActivity: () => undefined,
    rootForDocument: async current => service.root ?? current.uri,
    modelInfo: async (root, current) => {
      service.requests.push({ root, document: current });
      return facts(doc, { root_uri: root.toString(), document_uri: current.toString() });
    },
  };
  const configure = (key, value, resource) => {
    if (resource) {
      const settings = host.resourceSettings.get(resource) ?? {};
      settings[key] = value;
      host.resourceSettings.set(resource, settings);
    } else host.settings[key] = value;
    host.configured.fire({ affectsConfiguration: (section, target) => key.startsWith(section.replace(/^dynare\./, "")) && (!resource || target?.toString() === resource) });
  };
  return { host, service, changed, activityChanged, configure, doc };
}

function trackActivity(context, env) {
  context.mock.timers.enable({ apis: ["setTimeout"] });
  const activity = new RequestActivity();
  env.service.onDidChangeActivity = activity.onDidChange;
  env.service.modelActivity = (document, root) => activity.forDocument(document, root);
  context.after(() => activity.dispose());
  const middleware = activity.middleware({});
  return { activity, clock: context.mock.timers,
    request: (method, params, pending) => middleware.sendRequest(method, params, undefined, () => pending.promise) };
}

test("total icons and separate count blocks retain every class and dimension in hover and speech", () => {
  // Guards omitting dimension counts from the status bar or losing the separate hover facts.
  const value = modelStatus(facts(), ["endogenous", "exogenous", "equations"]);
  assert.equal(value.text, "Source: $(symbol-variable) 104  $(symbol-field) 12  $(symbol-operator) 93");
  const report = [
    "Aggregate model",
    "4 endogenous (1 static, 1 predetermined, 1 forward-looking, 1 mixed)",
    "2 exogenous", "3 equations", "Heterogeneous model: households",
    "100 endogenous (1 static, 0 predetermined, 0 forward-looking, 0 mixed)",
    "10 exogenous", "90 equations",
  ];
  assert.equal(tooltipText(value.tooltip), `[Current config](command:dygnosis.selectAnalysisConfiguration)\nSource\n${report.join("\n")}`);
  assert.match(value.tooltip.value, /\*\*Aggregate model\*\*/);
  assert.doesNotMatch(tooltipText(value.tooltip), /main\.mod|before transformation/);
  assert.equal(value.accessibilityLabel, `main.mod. Source. Total: 104 endogenous, 12 exogenous, 93 equations. ${report.join(". ")}. Click the status item to open Outline.`);
  assert.doesNotMatch(value.text, /warning|error/);
});

test("total counts include every dimension and fall back to aggregate when none are present", () => {
  // Guards summing only the first dimension or requiring a dimension for ordinary models.
  const info = facts();
  info.heterogeneity_dimensions.push({ ...info.heterogeneity_dimensions[0], dimension: "firms", n_endogenous: 3, n_exogenous: 1, n_equations: 2 });
  assert.equal(modelStatus(info, ["endogenous", "exogenous", "equations"]).text,
    "Source: $(symbol-variable) 107  $(symbol-field) 13  $(symbol-operator) 95");
  info.heterogeneity_dimensions = [];
  assert.equal(modelStatus(info, ["endogenous", "exogenous", "equations"]).text,
    "Source: $(symbol-variable) 4  $(symbol-field) 2  $(symbol-operator) 3");
});

test("status totals follow each dimension and selection with no residual counts", () => {
  // Changing the active equation filter used to leave a previous count in
  // status. A dimension should contribute once, independent of its position.
  for (const count of [0, 1, 4, 12]) {
    const dimensions = Array.from({ length: count }, (_, index) => ({
      ...facts().heterogeneity_dimensions[0], dimension: "d" + index,
      n_endogenous: index, n_exogenous: 2 * index, n_equations: index + 1,
    }));
    for (const current of [0, 17, 2, 0]) {
      for (const rows of [dimensions, [...dimensions].reverse()]) {
        const info = facts(document(), { n_equations: current, heterogeneity_dimensions: rows });
        const expected = [4 + count * (count - 1) / 2, 2 + count * (count - 1), current + count * (count + 1) / 2];
        const value = modelStatus(info, ["endogenous", "exogenous", "equations"]);
        assert.deepEqual(value.text.match(/\d+/g).map(Number), expected);
        assert.ok(value.accessibilityLabel.includes("Total: " + expected[0] + " endogenous, " + expected[1] +
          " exogenous, " + expected[2] + " equations"));
      }
    }
  }
});

test("configuration hover shows selected expressions and links to the shared selector", () => {
  // Guards showing only a preset name, or losing the selector when macro choices change.
  const metadata = analysis({ defines: [{ name: "N", expression: "2" }, { name: "M", expression: "N+1" }],
    equation_selection: { mode: "include", tag: "name", values: ["core", "policy"] } });
  const source = modelStatus(facts(document(), { analysis: analysis() }), ["equations"]);
  assert.equal(source.text, "Source: $(symbol-operator) 93");
  assert.match(source.tooltip.value, /^\[Current config\]\(command:dygnosis.selectAnalysisConfiguration\) {2}\nSource/);
  const configured = modelStatus(facts(document(), { analysis: metadata }), ["equations"]);
  assert.equal(configured.text, "Current config: $(symbol-operator) 93");
  // Guards the consumed hover layout: a heading and one hard-break row per input.
  assert.deepEqual(tooltipText(configured.tooltip).split("\n").slice(0, 5), [
    "[Current config](command:dygnosis.selectAnalysisConfiguration)",
    "Macro: N=2", "Macro: M=N+1", "Equation: name='core' (included)", "Equation: name='policy' (included)",
  ]);
  assert.match(configured.tooltip.value, /\) {2}\nMacro: N=2 {2}\nMacro: M=N\\\+1 {2}\nEquation:/);
  assert.deepEqual(configured.tooltip.isTrusted, { enabledCommands: ["dygnosis.selectAnalysisConfiguration"] });
  const selected = modelStatus(facts(document(), { analysis: analysis({ equation_selection: { mode: "include", tag: "name", values: ["core", "policy"] } }) }), ["equations"]);
  assert.equal(selected.text, "Current config: $(symbol-operator) 93");
  assert.match(tooltipText(selected.tooltip), /Equation: name='core' \(included\)\nEquation: name='policy' \(included\)/);
});

test("configuration hover omits generic names and retains the selected inputs", () => {
  // Guards generic macro/preview names appearing beside the actual input rows.
  const metadata = analysis({ defines: [{ name: "xx", expression: "1" }],
    equation_selection: { mode: "exclude", tag: "name", values: ["policy"] } }, {
    selection: { configuration_id: "selected", name: "Analysis preview", preview: true, invocation_scope: "explicit_macro_and_equation_inputs" },
  });
  for (const name of ["Analysis preview", "Analysis preview (modified)", "Macro inputs", "Macro inputs (modified)"]) {
    metadata.selection.name = name;
    const value = modelStatus(facts(document(), { analysis: metadata }), ["equations"]);
    const text = tooltipText(value.tooltip);
    assert.match(text, /Current config.*\nMacro: xx=1\nEquation: name='policy' \(excluded\)/);
    assert.doesNotMatch(text, /\(preview\)|Analysis preview|Macro inputs/);
  }
  metadata.selection.name = "Fixed interest rate";
  assert.match(tooltipText(modelStatus(facts(document(), { analysis: metadata }), ["equations"]).tooltip), /Fixed interest rate/);
});

test("branch hover identifies the selected directive and keeps its accepted text when stale", () => {
  // Guards replacing the selected branch with a generic preview label or another input's text.
  const definition = { kind: "definition", target: { file: null, site_id: "definition", source_revision: "source" }, expression: "1" };
  for (const label of ["@#if FLAG", "@#if FLAG → @#elseif OTHER", "@#if FLAG → @#else", "@#if FLAG → No branch", '@#if LABEL == "[link](command:untrusted)"']) {
    const operation = { kind: "branch", target: { file: null, site_id: "conditional", source_revision: "source" }, branch_id: label.endsWith("No branch") ? null : "selected-arm" };
    for (const state of ["selected", "stale"]) {
      const metadata = analysis({ overrides: [definition, operation] }, {
        state, selection: { configuration_id: "branch", name: "Analysis preview (modified)", preview: true, invocation_scope: "preview" },
        override_branch_labels: [null, label], override_names: ["FLAG", null],
        overrides: state === "stale" ? [] : [definition, operation].map(operation => ({ operation, name: operation.kind === "definition" ? "FLAG" : null,
          application: operation.kind === "branch" ? "not_reached" : "applied", known_execution_count: 0, execution_count: 0, cause: null })),
      });
      const value = modelStatus(facts(document(), { analysis: metadata }), ["equations"]);
      const text = tooltipText(value.tooltip);
      assert.ok(text.includes(`Macro: FLAG=1\nBranch: ${label}`), text);
      assert.doesNotMatch(text, /Forced branch preview|Analysis preview|\(preview\)/);
      if (state === "selected") assert.ok(text.includes(`Branch: ${label} (not reached)`), text);
      else assert.match(text, /\(stale\)/);
      if (label.includes("[link]")) assert.ok(value.tooltip.value.includes('\\[link\\]\\(command:untrusted\\)'));
    }
  }
});

test("preview outcomes stay next to their own configuration when several branches are selected", () => {
  // Guards an unreachable preview's status appearing after unrelated configuration rows.
  const operations = ["first", "second", "third"].map(site_id => ({ kind: "branch", target: { file: null, site_id, source_revision: "source" }, branch_id: "arm" }));
  const cause = "The written directive was not reached under this configuration; its requested body was not analyzed.";
  const unknown = "Macro expansion stopped before application could be established.";
  const metadata = analysis({ overrides: operations }, {
    override_branch_labels: ["@#if ela → @#else", "@#if ela1", "@#if other"],
    overrides: operations.map((operation, index) => ({ operation, application: ["applied", "not_reached", "unknown"][index],
      known_execution_count: index === 0 ? 1 : 0, execution_count: index === 2 ? null : index === 0 ? 1 : 0,
      cause: [null, cause, unknown][index] })),
  });
  const text = tooltipText(modelStatus(facts(document(), { analysis: metadata }), ["equations"]).tooltip);
  assert.deepEqual(text.split("\n").slice(1, 4), [
    "Branch: @#if ela → @#else", `Branch: @#if ela1 (not reached) — ${cause}`, `Branch: @#if other (unknown) — ${unknown}`,
  ]);
  assert.doesNotMatch(text, /Branch preview:/);
  assert.equal(text.split(cause).length - 1, 1);
});

test("definition names and values stay paired across preview edits and stale results", () => {
  // Losing the accepted operations must not erase, reorder or relabel the
  // captured replacements. Generic preset names must stay out of the tooltip.
  for (const names of [["A"], [null], ["outer", "N", "FLAG"], ["FLAG", "N", "outer"], [null, "N", null]]) {
    const operations = names.map((_, i) => ({
      kind: "definition", expression: String(i + 2) + "+1",
      target: { site_id: `site-${i}`, file: null, source_revision: "v1" },
    }));
    for (const state of ["selected", "stale"]) {
      for (const name of ["Macro inputs", "Analysis preview (modified)"]) {
        const metadata = analysis({ overrides: operations }, {
          state, selection: { configuration_id: "definition", name, preview: true, invocation_scope: "preview" },
          override_names: names,
          overrides: state === "stale" ? [] : operations.map((operation, i) => ({
            operation, name: names[i], application: "applied", known_execution_count: 1, execution_count: 1, cause: null,
          })),
        });
        const tooltip = modelStatus(facts(document(), { analysis: metadata }), ["equations"]).tooltip;
        const text = tooltipText(tooltip);
        assert.deepEqual(text.split("\n").filter(row => row.startsWith("Macro: ")),
          operations.map((operation, i) => "Macro: " + (names[i] ? names[i] + "=" : "") + operation.expression));
        assert.doesNotMatch(text, /Macro inputs|Analysis preview/);
        assert.equal(text.includes("(stale)"), state === "stale");
      }
    }
  }
});

test("repeated macro names retain each captured definition location", () => {
  // Guards indistinguishable skip choices when the same macro is defined twice.
  const operations = ["first", "second"].map(site_id => ({ kind: "skip_definition", target: {
    file: "file:///workspace/settings.inc", site_id, source_revision: "source" } }));
  const metadata = analysis({ overrides: operations }, {
    overrides: operations.map((operation, index) => ({ operation, name: "FLAG", source_line: [12, 40][index],
      application: "applied", known_execution_count: 1, execution_count: 1, cause: null })),
  });
  const text = tooltipText(modelStatus(facts(document(), { analysis: metadata }), ["equations"]).tooltip);
  assert.match(text, /Skip FLAG definition · settings\.inc:12\nSkip FLAG definition · settings\.inc:40/);
});

test("incomplete equation selection hover shows each cause once and keeps distinct reasons", () => {
  // Guards one selection failure repeated in metadata, coverage and fallback text.
  const message = "Equation selection was not applied: policy=1 was not found. Change the tag values or reset Analysis Configuration.";
  const other = "The selected model has no complete equation counts.";
  const metadata = analysis({ equation_selection: { mode: "include", tag: "policy", values: ["1"] } }, {
    selection: { configuration_id: "invalid", name: "Analysis preview", preview: true, invocation_scope: "explicit_macro_and_equation_inputs" },
    cause: { code: "ANALYSIS_EQUATION_SELECTION_UNAVAILABLE", message }, model_complete: false,
  });
  const info = facts(document(), { analysis: metadata, complete: false, message,
    incomplete_reasons: [{ message }, { message: ` ${message} ` }, { message: other }] });
  const text = tooltipText(modelStatus(info, ["equations"]).tooltip);
  assert.equal(text.split(message).length - 1, 1);
  assert.match(text, /Counts are unavailable/);
  assert.ok(text.includes(other));
});

test("preview values and stale or incomplete outcomes keep configuration access", () => {
  // Guards unavailable counts hiding the choices or cause needed to reset a preview.
  const target = { file: null, site_id: "definition", source_revision: "source" };
  const operation = { kind: "definition", target, expression: '"[link](command:untrusted)"' };
  const metadata = analysis({ overrides: [operation] }, {
    state: "stale", selection: { configuration_id: "preview", name: "Alternative", preview: true, invocation_scope: "preview" },
    cause: { code: "STALE", message: "The written definition changed. Reset the analysis configuration." },
    overrides: [], override_names: ["x"],
  });
  for (const complete of [false, true]) {
    const value = modelStatus(facts(document(), { analysis: metadata, complete, n_equations: undefined }), ["equations"]);
    assert.equal(value.text, complete ? "$(info) Current config: unavailable" : "$(info) Current config: source only");
    assert.match(value.tooltip.value, /^\[Current config\]\(command:dygnosis.selectAnalysisConfiguration\)/);
    assert.match(tooltipText(value.tooltip), /Macro: x="\[link\]\(command:untrusted\)"/);
    assert.ok(value.tooltip.value.includes('\\[link\\]\\(command:untrusted\\)'));
    assert.match(tooltipText(value.tooltip), /\(stale\)/);
    assert.doesNotMatch(tooltipText(value.tooltip), /\(preview\)/);
    assert.match(tooltipText(value.tooltip), /Reset the analysis configuration/);
  }
});

test("a total outside the safe integer range is unavailable", () => {
  // Guards displaying a rounded total even when each scope has a valid count.
  const info = facts(document(), { n_endogenous: Number.MAX_SAFE_INTEGER });
  assert.equal(modelStatus(info, ["endogenous"]).text, "$(info) Source: unavailable");
});
test("selected count order applies to each dimension and hiding endogenous hides every class", () => {
  // Guards against dimensions ignoring count selection or exposing hidden classes.
  const info = facts(document(), { heterogeneity_dimensions: [
    ...facts().heterogeneity_dimensions,
    { dimension: "firms", n_endogenous: 0, n_exogenous: 0, n_equations: 0 },
  ] });
  const value = modelStatus(info, ["equations", "exogenous"]);
  assert.equal(value.text, "Source: $(symbol-operator) 93  $(symbol-field) 12");
  assert.match(tooltipText(value.tooltip), /Aggregate model\n3 equations\n2 exogenous\nHeterogeneous model: households\n90 equations\n10 exogenous\nHeterogeneous model: firms\n0 equations\n0 exogenous/);
  for (const text of [tooltipText(value.tooltip), value.accessibilityLabel]) {
    assert.doesNotMatch(text, /endogenous|static|predetermined|forward-looking|mixed/);
    assert.ok(text.indexOf("households") < text.indexOf("firms"));
  }
});
test("missing class lists display all four zero classes for aggregate and dimensions", () => {
  // Guards compatibility with count facts that omit class lists.
  const info = facts(document(), { static: undefined, predetermined: undefined, forward_looking: undefined, mixed: undefined,
    heterogeneity_dimensions: [{ dimension: "households", n_endogenous: 0, n_exogenous: 0, n_equations: 0 }] });
  const value = modelStatus(info, ["endogenous"]);
  const classes = "(0 static, 0 predetermined, 0 forward-looking, 0 mixed)";
  for (const text of [tooltipText(value.tooltip), value.accessibilityLabel]) {
    assert.ok(text.includes(`4 endogenous ${classes}`));
    assert.ok(text.includes(`0 endogenous ${classes}`));
    assert.doesNotMatch(text, /exogenous|equations/);
  }
});
test("incomplete expansion withholds even supplied old numbers", () => {
  const value = modelStatus(facts(document(), { complete: false, message: "Model expansion is incomplete" }), ["endogenous", "equations"]);
  assert.equal(value.text, "$(info) Source: incomplete");
  assert.match(tooltipText(value.tooltip), /Counts are unavailable/);
  assert.match(tooltipText(value.tooltip), /Model expansion is incomplete/);
  assert.doesNotMatch(tooltipText(value.tooltip), /Endogenous:|households|Timing:/);
  assert.match(value.accessibilityLabel, /Click the status item to open Outline\./);
});
test("incomplete reasons appear in the hover without reading diagnostics", () => {
  const value = modelStatus(facts(document(), {
    complete: false,
    message: "Model expansion is incomplete",
    incomplete_reasons: [
      { code: "E063", message: "Unknown variable missing", location: null },
      { code: "I211", message: "Macro expression 'length([1])' could not be evaluated; some model checks were withheld.", location: null },
    ],
  }), ["endogenous", "equations"]);
  assert.equal(value.text, "$(info) Source: incomplete");
  assert.match(tooltipText(value.tooltip), /Unknown variable missing/);
  assert.match(tooltipText(value.tooltip), /Macro expression 'length\(\[1\]\)' could not be evaluated/);
  assert.doesNotMatch(tooltipText(value.tooltip), /Model expansion is incomplete/);
  assert.match(tooltipText(value.tooltip), /Counts are unavailable/);
});
test("older engines without incomplete_reasons keep the generic hover", () => {
  const value = modelStatus(facts(document(), { complete: false, message: "Model expansion is incomplete" }), ["endogenous"]);
  assert.match(tooltipText(value.tooltip), /Model expansion is incomplete/);
  assert.doesNotMatch(tooltipText(value.tooltip), /Unknown variable/);
});
test("incomplete accessibility keeps one bounded mapped cause and full hover detail", () => {
  // Guards long reason lists being spoken on each status update.
  const first = "Expansion stopped in the policy include. " + "detail ".repeat(200);
  const later = "A separate unavailable include also stopped analysis.";
  const value = modelStatus(facts(document(), { complete: false, incomplete_reasons: [
    { message: first, location: { uri: "file:///workspace/policy.inc", range: { start: { line: 16 } } } },
    { message: later },
  ] }), ["equations"]);
  assert.match(value.accessibilityLabel, /policy\.inc:17 — Expansion stopped/);
  assert.doesNotMatch(value.accessibilityLabel, /separate unavailable include/);
  assert.ok(value.accessibilityLabel.length < 700);
  const text = tooltipText(value.tooltip);
  assert.ok(text.includes(first.trim())); assert.ok(text.includes(later));
});
test("ignored diagnostic codes do not remove incomplete hover reasons", () => {
  // Hover reads model-info reasons only; Ignore filters painted diagnostics elsewhere.
  const value = modelStatus(facts(document(), {
    complete: false,
    incomplete_reasons: [{ code: "I211", message: "Macro expression '1 in 1:3' could not be evaluated; some model checks were withheld." }],
  }), ["equations"]);
  assert.match(tooltipText(value.tooltip), /Macro expression '1 in 1:3' could not be evaluated/);
});
test("default status opens Outline and retains the Current config hover link", async () => {
  const env = setup();
  const registration = registerStatus(env.service);
  await flush();
  const item = env.host.items[0];
  assert.equal(item.id, "dygnosis.modelCounts");
  assert.equal(item.command, "outline.focus");
  assert.equal(item.name, "Dynare model counts");
  assert.equal(item.visible, true);
  assert.match(item.accessibilityInformation.label, /Total: 104 endogenous/);
  assert.match(item.accessibilityInformation.label, /Click the status item to open Outline\./);
  assert.match(tooltipText(item.tooltip), /^\[Current config\]\(command:dygnosis\.selectAnalysisConfiguration\)/);
  assert.doesNotMatch(tooltipText(item.tooltip), /Click the status item to open Outline\./);
  assert.equal(item.backgroundColor, undefined);
  assert.equal(item.color, undefined);
  registration.dispose();
});
test("resource settings choose count order, hide on an empty list, and reset", async () => {
  const env = setup();
  env.configure("statusBar.counts", ["equations", "endogenous"], env.doc.uri.toString());
  const registration = registerStatus(env.service);
  await flush();
  const item = env.host.items[0];
  assert.equal(item.text, "Source: $(symbol-operator) 93  $(symbol-variable) 104");
  assert.ok(env.host.scopes.every(value => value.section === "dynare" && value.scope.languageId === "dynare" && value.scope.uri === env.doc.uri));
  env.configure("statusBar.counts", [], env.doc.uri.toString());
  assert.equal(item.visible, false);
  env.host.resourceSettings.delete(env.doc.uri.toString());
  env.configure("statusBar.counts", undefined);
  await flush();
  assert.equal(item.text, "Source: $(symbol-variable) 104  $(symbol-field) 12  $(symbol-operator) 93");
  registration.dispose();
});
test("invalid settings are safely filtered or fall back with an Output explanation", async () => {
  const env = setup();
  env.configure("statusBar.counts", ["equations", "equations", "invented", 1]);
  const registration = registerStatus(env.service);
  await flush();
  assert.equal(env.host.items[0].text, "Source: $(symbol-operator) 93");
  assert.ok(env.service.logged.some(message => message.includes("invalid or repeated entries ignored")));
  registration.dispose();
});
test("unregistered virtual previews, other languages and no editor do not request or show counts", async () => {
  const cases = [
    document("dygnosis-effective:/main.mod"),
    document("file:///workspace/main.mod", { languageId: "plaintext" }),
    undefined,
  ];
  for (const doc of cases) {
    const env = setup(doc);
    if (!doc) env.host.editor = undefined;
    const registration = registerStatus(env.service);
    await flush();
    assert.equal(env.host.items[0].visible, false);
    assert.equal(env.service.requests.length, 0);
    registration.dispose();
  }
});
test("dyn and untitled model roots are supported", async () => {
  for (const value of ["file:///workspace/model.DYN", "untitled:/scratch.mod"]) {
    const env = setup(document(value));
    const registration = registerStatus(env.service);
    await flush();
    assert.equal(env.host.items[0].visible, true);
    assert.match(env.host.items[0].text, /symbol-operator/);
    registration.dispose();
  }
});
test("a registered macro-expansion editor keeps the model-count Outline action", async () => {
  // Guards preview editors losing the status item or routing its click to configuration.
  const doc = document("dygnosis-effective:/main.mod");
  const env = setup(doc);
  const preview = { root: uri("file:///workspace/main.mod") };
  const registration = registerStatus(env.service, { get: () => preview });
  await flush();
  assert.equal(env.host.items[0].visible, true);
  assert.equal(env.host.items[0].command, "outline.focus");
  assert.match(env.host.items[0].accessibilityInformation.label, /Click the status item to open Outline\./);
  registration.dispose();
});
test("a mod opened as an include uses its chosen root while preferences use the displayed file", async () => {
  const env = setup(document("file:///other-folder/part.mod"));
  env.service.root = uri("file:///workspace/owner.mod");
  env.configure("statusBar.counts", ["equations"], env.doc.uri.toString());
  const registration = registerStatus(env.service);
  await flush();
  assert.equal(env.service.requests[0].root.toString(), "file:///workspace/owner.mod");
  assert.equal(env.service.requests[0].document.toString(), env.doc.uri.toString());
  assert.equal(env.host.items[0].text, "Source: $(symbol-operator) 93");
  assert.match(tooltipText(env.host.items[0].tooltip), /Aggregate model/);
  assert.match(tooltipText(env.host.items[0].tooltip), /Model: owner\.mod/);
  registration.dispose();
});
test("ambiguous background model counts explain the owner-selection action", async () => {
  const env = setup(document("file:///workspace/helper.mod"));
  env.service.rootForDocument = async () => undefined;
  const registration = registerStatus(env.service); await flush();
  assert.match(env.host.items[0].text, /model owner needed/);
  assert.equal(env.host.items[0].command, "outline.focus");
  assert.match(env.host.items[0].tooltip, /Dygnosis: Choose model owner/);
  assert.equal(env.service.requests.length, 0);
  registration.dispose();
});
test("edit invalidation removes numbers immediately and superseded versions cannot restore them", async () => {
  const env = setup();
  const registration = registerStatus(env.service);
  await flush();
  const first = deferred(), second = deferred();
  env.service.modelInfo = () => first.promise;
  ++env.doc.version;
  env.host.edited.fire({ document: env.doc });
  assert.equal(env.host.items[0].text, "$(sync~spin) Dynare: updating");
  assert.match(env.host.items[0].tooltip, /Model: main\.mod\nRefreshing model counts…/);
  assert.match(env.host.items[0].accessibilityInformation.label, /Click the status item to open Outline\./);
  await flush();
  env.service.modelInfo = () => second.promise;
  ++env.doc.version;
  env.host.edited.fire({ document: env.doc });
  await flush();
  second.resolve(facts(env.doc, { n_equations: 8 }));
  await flush();
  first.resolve(facts(env.doc, { document_version: 2, n_equations: 99 }));
  await flush();
  assert.match(env.host.items[0].text, /symbol-operator\) 98$/);
  assert.doesNotMatch(env.host.items[0].text, /189/);
  registration.dispose();
});
test("root changes and active-editor changes reject old replies", async () => {
  const env = setup();
  const old = deferred(), next = deferred();
  env.service.modelInfo = () => old.promise;
  const registration = registerStatus(env.service);
  await flush();
  env.service.root = uri("file:///workspace/new-owner.mod");
  env.service.modelInfo = () => next.promise;
  env.changed.fire();
  await flush();
  next.resolve(facts(env.doc, { root_uri: env.service.root.toString(), n_endogenous: 7 }));
  await flush();
  old.resolve(facts(env.doc, { n_endogenous: 99 }));
  await flush();
  assert.match(env.host.items[0].text, /symbol-variable\) 107/);
  const late = deferred();
  env.service.modelInfo = () => late.promise;
  env.changed.fire();
  await flush();
  env.host.editor = { document: document("file:///workspace/part.inc", { languageId: "plaintext" }) };
  env.host.active.fire(env.host.editor);
  late.resolve(facts(env.doc));
  await flush();
  assert.equal(env.host.items[0].visible, false);
  registration.dispose();
});
test("settings disabled during a request and disposal prevent late item updates", async () => {
  const env = setup();
  const pending = deferred();
  env.service.modelInfo = () => pending.promise;
  const registration = registerStatus(env.service);
  await flush();
  env.configure("statusBar.counts", []);
  pending.resolve(facts(env.doc));
  await flush();
  const item = env.host.items[0];
  assert.equal(item.visible, false);
  const afterDispose = deferred();
  env.service.modelInfo = () => afterDispose.promise;
  env.configure("statusBar.counts", ["equations"]);
  await flush();
  registration.dispose();
  afterDispose.resolve(facts(env.doc));
  await flush();
  assert.equal(item.visible, false);
  assert.equal(item.disposed, true);
  for (const emitter of [env.changed, env.activityChanged, env.host.active, env.host.edited, env.host.closed, env.host.configured]) assert.equal(emitter.listeners.size, 0);
});
test("client replacement and mismatched root, document or version cannot publish numbers", async () => {
  for (const mismatch of ["client", "root", "document", "version"]) {
    const env = setup();
    const pending = deferred();
    env.service.modelInfo = () => pending.promise;
    const registration = registerStatus(env.service);
    await flush();
    const override = mismatch === "root" ? { root_uri: "file:///wrong.mod" }
      : mismatch === "document" ? { document_uri: "file:///wrong.mod" }
        : mismatch === "version" ? { document_version: 0 } : {};
    if (mismatch === "client") env.service.client = {};
    pending.resolve(facts(env.doc, override));
    await flush();
    assert.doesNotMatch(env.host.items[0].text, /symbol-variable|symbol-operator/);
    registration.dispose();
  }
});
test("unavailable, incomplete and unsupported engines replace previous numbers", async () => {
  const env = setup();
  const registration = registerStatus(env.service);
  await flush();
  env.service.modelInfo = async () => facts(env.doc, { complete: false });
  env.changed.fire();
  await flush();
  assert.equal(env.host.items[0].text, "$(info) Source: incomplete");
  env.service.modelInfo = async () => undefined;
  env.changed.fire();
  await flush();
  assert.equal(env.host.items[0].text, "$(info) Dynare: unavailable");
  env.service.supportsModelInfo = false;
  env.changed.fire();
  await flush();
  assert.match(env.host.items[0].tooltip, /bundled binary/);
  assert.doesNotMatch(env.host.items[0].tooltip, /Click the status item to open Outline\./);
  assert.match(env.host.items[0].accessibilityInformation.label, /Click the status item to open Outline\./);
  registration.dispose();
});
test("a failed request remains quiet apart from Output and shows unavailable state", async () => {
  const env = setup();
  env.service.modelInfo = async () => { throw new Error("connection closed"); };
  const registration = registerStatus(env.service);
  await flush();
  assert.equal(env.host.items[0].text, "$(info) Dynare: unavailable");
  assert.deepEqual(env.service.logged, ["Error: connection closed"]);
  assert.match(env.host.items[0].tooltip, /main\.mod[\s\S]*connection closed/);
  assert.doesNotMatch(env.host.items[0].tooltip, /Choose a model root/);
  registration.dispose();
});

test("pending model actions reuse the count item and restore configuration counts without another request", async context => {
  // Guards configuration details leaking into the busy hover, lost action feedback, and a redundant modelInfo refresh on completion.
  const env = setup(), tracked = trackActivity(context, env);
  env.service.modelInfo = async () => {
    env.service.requests.push("modelInfo");
    return facts(env.doc, { analysis: analysis({ defines: [{ name: "N", expression: "2" }] }) });
  };
  const registration = registerStatus(env.service); await flush();
  const item = env.host.items[0], counts = item.text, tooltip = item.tooltip, requests = env.service.requests.length;
  const expansion = deferred(), hover = deferred();
  const first = tracked.request("workspace/executeCommand", { command: "dynare/showEffectiveModel", arguments: [env.doc.uri.toString()] }, expansion);
  const second = tracked.request("textDocument/hover", { textDocument: { uri: env.doc.uri.toString() } }, hover);
  tracked.clock.tick(249); assert.equal(item.text, counts);
  tracked.clock.tick(1); assert.match(item.text, /sync~spin.*Expanding macros/);
  assert.match(tooltipText(item.tooltip), /Loading hover/); assert.equal(env.host.items.length, 1);
  assert.doesNotMatch(tooltipText(item.tooltip), /Click the status item to open Outline\./);
  assert.match(tooltipText(item.tooltip), /Current config[\s\S]*Macro: N=2/);
  assert.equal(item.command, "outline.focus");
  assert.match(item.accessibilityInformation.label, /Click the status item to open Outline\./);
  expansion.resolve(); await first; assert.match(item.text, /Loading hover/);
  hover.resolve(); await second;
  assert.equal(item.text, counts); assert.match(item.text, /^Current config:/); assert.equal(item.tooltip, tooltip);
  assert.equal(env.service.requests.length, requests);
  registration.dispose();
});

test("activity before owner resolution keeps the latest incomplete result underneath the action", async context => {
  // Guards a root lookup or completed count refresh hiding unfinished expansion, then restoring stale counts.
  const env = setup(), tracked = trackActivity(context, env), owner = deferred(), model = deferred(), expansion = deferred();
  env.service.rootForDocument = () => owner.promise;
  env.service.modelInfo = () => model.promise;
  const pending = tracked.request("workspace/executeCommand", { command: "dynare/showEffectiveModel", arguments: [{ root_uri: env.doc.uri.toString() }] }, expansion);
  const registration = registerStatus(env.service);
  tracked.clock.tick(250); assert.match(env.host.items[0].text, /Expanding macros/);
  assert.doesNotMatch(tooltipText(env.host.items[0].tooltip), /Current config/);
  owner.resolve(env.doc.uri); await flush();
  model.resolve(facts(env.doc, { complete: false, incomplete_reasons: [{ message: "The selected branch cannot be expanded." }] }));
  await flush(); assert.match(env.host.items[0].text, /Expanding macros/);
  assert.match(tooltipText(env.host.items[0].tooltip), /Current config[\s\S]*selected branch cannot be expanded/);
  expansion.resolve(); await pending;
  assert.equal(env.host.items[0].text, "$(info) Source: incomplete");
  assert.match(tooltipText(env.host.items[0].tooltip), /selected branch cannot be expanded/);
  registration.dispose();
});

test("edits during activity cannot restore old numbers before the new guarded count result", async context => {
  // Guards action completion repainting counts from an older document version.
  const env = setup(), tracked = trackActivity(context, env);
  const registration = registerStatus(env.service); await flush();
  const expansion = deferred(), model = deferred();
  const pending = tracked.request("workspace/executeCommand", { command: "dynare/showEffectiveModel", arguments: [env.doc.uri.toString()] }, expansion);
  tracked.clock.tick(250);
  env.service.modelInfo = () => model.promise;
  ++env.doc.version; env.host.edited.fire({ document: env.doc }); await flush();
  assert.match(env.host.items[0].text, /Expanding macros/);
  expansion.resolve(); await pending;
  assert.equal(env.host.items[0].text, "$(sync~spin) Dynare: updating");
  model.resolve(facts(env.doc, { n_equations: 8, analysis: analysis({ defines: [{ name: "N", expression: "3" }] }) }));
  await flush();
  assert.equal(env.host.items[0].text, "Current config: $(symbol-variable) 104  $(symbol-field) 12  $(symbol-operator) 98");
  registration.dispose();
});

test("other model activity cannot replace the active item's counts after an editor switch", async context => {
  // Guards root A's unfinished action replacing root B's status or a non-Dynare editor's hidden item.
  const env = setup(), tracked = trackActivity(context, env);
  env.service.modelInfo = async (root, current) => facts(env.host.editor.document, { root_uri: root.toString(), document_uri: current.toString() });
  const registration = registerStatus(env.service); await flush();
  const expansion = deferred(), pending = tracked.request("workspace/executeCommand", {
    command: "dynare/showEffectiveModel", arguments: [{ root_uri: env.doc.uri.toString() }],
  }, expansion);
  tracked.clock.tick(250); assert.match(env.host.items[0].text, /Expanding macros/);
  env.host.editor = { document: document("file:///workspace/second.mod") };
  env.host.active.fire(env.host.editor); await flush();
  assert.match(env.host.items[0].text, /^Source:/); assert.doesNotMatch(env.host.items[0].text, /Expanding/);
  env.host.editor = { document: document("file:///workspace/notes.txt", { languageId: "plaintext" }) };
  env.host.active.fire(env.host.editor);
  expansion.resolve(); await pending; assert.equal(env.host.items[0].visible, false);
  registration.dispose();
});

test("empty count selection and disposal also hide pending model actions", async context => {
  // Guards the shared action display bypassing the status-bar setting or reviving a disposed item.
  const env = setup(), tracked = trackActivity(context, env), expansion = deferred();
  const registration = registerStatus(env.service); await flush();
  const pending = tracked.request("workspace/executeCommand", { command: "dynare/showEffectiveModel", arguments: [env.doc.uri.toString()] }, expansion);
  tracked.clock.tick(250); assert.match(env.host.items[0].text, /Expanding macros/);
  env.configure("statusBar.counts", []); assert.equal(env.host.items[0].visible, false);
  env.configure("statusBar.counts", ["equations"]); await flush();
  assert.match(env.host.items[0].text, /Expanding macros/);
  registration.dispose();
  expansion.resolve(); await pending;
  assert.equal(env.host.items[0].visible, false); assert.equal(env.host.items[0].disposed, true);
});
