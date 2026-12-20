const { compiledModule } = require("./helpers/extension_modules.cjs");
/* global structuredClone */
const assert = require("node:assert/strict");
const test = require("node:test");
const fs = require("node:fs");
const path = require("node:path");
const { URL } = require("node:url");
const vm = require("node:vm");
const { parseSemantic, validateSemanticCapability, semanticFamilies } = require(compiledModule("semantic_view"));
const { parseSnapshotDiff, normalizeChoices, allDiffSections, changeKinds } = require(compiledModule("diff_view"));
const { createHost, captured, deferred, flush, load, working, comparison, anchorUri, baselineUri } = require("./helpers/changes_host.cjs");
const { currentSnapshot, parseCurrentSnapshot, summaryFor } = require("./helpers/current_snapshot.cjs");
const roots = { before: "file:///before/main.mod", after: "file:///after/main.mod" };
const scope = { domain: "global", dimension: null, block: null };
const side = name => ({ name, scope, occurrence: 2, equation_index: null, context: { kind: "command", name: "estimated_params", execution_order: 3, scope, pointer: null } });
const value = value => ({ state: "present", value: { kind: "text", value } });
const registry = { before: { [roots.before]: "var y;\n// old\n" }, after: { [roots.after]: "var y;\n// new\n" } };
function fixture() {
  const result = {
    comparison_versions: { semantic: 3, source_changes: 2, coverage: 1 },
    semantic: { schema_version: 3, availability: "partial", budgets: { token_alignment_cells: 250000, source_alignment_cells: 1000000, references_per_side: 2000, source_hunks: 2000, serialized_output_bytes: 8388608 },
      rows: [{ pointer: "/semantic/rows/0", family: "priors", change: "changed", name: "rho", count_unit: "accepted_occurrence", statement_group: null, facets: ["prior", "expression"], before: side("rho"), after: side("rho"),
        fields: [{ name: "mean", label: "Prior mean", before: value("0.8"), after: value("0.9"), changed: true, comparison_availability: "complete", numeric_difference: null }],
        expressions: [{ field: "mean", before: { text: "0.8", runs: [{ text: "0.8", role: "removed" }] }, after: { text: "0.9", runs: [{ text: "0.9", role: "added" }] }, highlight_basis: "paired_expression", availability: "complete", reason: null }],
        timing: [], references: ["/semantic/references/0"], limits: [{ code: "prior_limit", reason: "Effective inherited prior is not established.", omitted: null, owner: "priors" }] }],
      references: [{ pointer: "/semantic/references/0", symbol: "rho", side: "after", equation_pointer: "/semantic/references/0", equation_index: 1, label: "Unchanged production", scope: { domain: "aggregate", dimension: null, block: null }, occurrence: 0, timing: { name: "rho", class: "parameter", written_offset: 0, converted_offset: 0, occurrence: 0 } }], limits: [] },
    source_changes: { schema_version: 2, root_text: "changed", executed_includes: { before: [], after: [] }, availability: "complete", files: [{ pointer: "/source_changes/files/0", change: "changed", correspondence: "selected_roots", before: { input_id: null, file_key: roots.before, exact_text_available: true }, after: { input_id: null, file_key: roots.after, exact_text_available: true }, availability: "complete", omitted_hunks: null, limits: [], hunks: [{ before_start: 2, before_lines: 1, after_start: 2, after_lines: 1, lines: [{ text: "// old", role: "removed" }, { text: "// new", role: "added" }] }] }], limits: [] },
    coverage: { schema_version: 1, availability: "partial", source_boundary: "captured_roots_and_executed_includes", families: [{ family: "priors", availability: "partial", fields: ["mean"], limits: [{ code: "prior_limit", reason: "Effective inherited prior is not established.", omitted: null, owner: "priors" }] }], limits: [] },
  };
  result.summary = summaryFor(result);
  return result;
}
function response() {
  const result = fixture();
  for (const category of ["endogenous", "exogenous", "parameters"]) for (const change of ["added", "removed", "common"]) result[change + "_" + category] = [];
  for (const list of ["symbols_changed", "changed_parameter_values", "added_equations", "removed_equations", "changed_equations", "unmatched_same_name", "heterogeneous_equations", "shock_setup_changes"]) result[list] = [];
  const target = side => ({ occurrence_id: side + ":2", domain: "aggregate", dimension: null, written_locations: [{ uri: roots[side], range: { start: { line: 0, character: 0 }, end: { line: 0, character: 4 } } }] });
  const navigationRows = [
    { id: "/semantic/rows/0", kind: "semantic", family: "priors", name: "rho", before: target("before"), after: target("after") },
    { id: "/semantic/references/0", kind: "reference", name: "rho", equation_pointer: "/semantic/references/0", before: null, after: target("after") },
  ];
  return currentSnapshot({ beforeRoot: roots.before, afterRoot: roots.after, diff: result, sources: registry, navigationRows, revisions: { before: "old", after: "new" } });
}
const parseCurrent = snapshot => {
  snapshot.diff.summary = summaryFor(snapshot.diff);
  for (const row of snapshot.diff.semantic.rows) row.statement_group ??= null;
  return parseCurrentSnapshot(parseSnapshotDiff, snapshot);
};
const defaults = { sections: [...allDiffSections], changeKinds: [...changeKinds] };

// Current snapshots keep duplicate-name equation appearances as separate
// Removed and Added rows with semantic owners for each appearance.
function uncertainEquations(dimension = null) {
  const r = response(), equationScope = { domain: dimension === null ? "aggregate" : "heterogeneous", dimension, block: null };
  r.diff.semantic.rows = []; r.diff.semantic.references = []; r.navigation.rows = [];
  for (const [kind, activeSide, text, index] of [["removed", "before", "k = y", 0], ["removed", "before", "x = 1", 1], ["added", "after", "k = y+1", 0], ["added", "after", "z = 2", 1]]) {
    const pointer = "/semantic/rows/" + r.diff.semantic.rows.length, target = { occurrence_id: activeSide + ":" + index, domain: equationScope.domain, dimension, written_locations: [{ input_id: activeSide, file_key: roots[activeSide], range: { start: { line: 0, character: 0 }, end: { line: 0, character: 4 } } }] };
    const own = { name: "Ambiguous", scope: equationScope, occurrence: 48 + index, equation_index: index + 1, context: { kind: "block", name: "model", execution_order: 4, scope: equationScope, pointer: null } };
    r.diff.semantic.rows.push({ pointer, family: "equations", change: kind, name: "Ambiguous", count_unit: "accepted_occurrence", facets: ["expression"], before: activeSide === "before" ? own : null, after: activeSide === "after" ? own : null,
      fields: [{ name: "expression", label: "Expression", before: activeSide === "before" ? value(text) : { state: "absent", value: null }, after: activeSide === "after" ? value(text) : { state: "absent", value: null }, changed: true, comparison_availability: "complete", numeric_difference: null }],
      expressions: [{ field: "expression", before: activeSide === "before" ? { text, runs: [{ text, role: "unchanged" }] } : null, after: activeSide === "after" ? { text, runs: [{ text, role: "unchanged" }] } : null, highlight_basis: "unpaired_text_only", availability: "complete", reason: null }],
      timing: [], references: [], limits: [{ code: "equation_correspondence_unpaired", reason: "Text-only highlights do not establish equation, reference or timing correspondence.", owner: "semantic_equations", omitted: null }] });
    r.navigation.rows.push({ id: pointer, kind: "semantic", family: "equations", name: "Ambiguous", before: activeSide === "before" ? target : null, after: activeSide === "after" ? target : null });
  }
  return r;
}

test("uncertain equations keep separate Removed and Added owners and appearances", () => {
  for (const dimension of [null, "households"]) {
    const r = uncertainEquations(dimension);
    const parsed = parseCurrent(r);
    assert.equal(parsed.rows.length, 4); assert.ok(parsed.rows.every(row => row.kind === (row.before ? "removed" : "added") && row.section === "equations" && row.group === "Equations"));
    assert.equal(parsed.rows.filter(row => row.semantic).length, 4);
    for (const row of parsed.rows) assert.notEqual(row.before === null, row.after === null);
  }
});

test("typed equation detail cannot replace another family, change domain or reverse an owner side", () => {
  for (const mutate of [r => r.diff.semantic.rows[0].family = "symbols", r => { r.diff.semantic.rows[0].after = r.diff.semantic.rows[0].before; r.diff.semantic.rows[0].before = null; }, r => r.diff.semantic.rows[0].change = "added"]) {
    const r = uncertainEquations(); mutate(r);
    assert.throws(() => parseCurrent(r), /unsupported comparison/);
  }
  for (const dimension of [null, "households"]) {
    const r = uncertainEquations(dimension);
    r.diff.semantic.rows[0].before.scope = { domain: dimension === null ? "heterogeneous" : "aggregate", dimension: dimension === null ? "firms" : null, block: null };
    assert.throws(() => parseCurrent(r), /unsupported comparison/);
  }
});

test("v2 retains typed values, exact runs, field limits and source registry identities", () => {
  const parsed = parseSemantic(fixture(), { before: null, after: null }, registry);
  assert.equal(parsed.semantic.rows[0].fields[0].after.value.value, "0.9");
  assert.equal(parsed.sourceChanges.files[0].after.file_key, roots.after);
  const projection = parseCurrent(response());
  assert.equal(projection.rows.length, 1); assert.equal(projection.rows[0].section, "priors");
  assert.equal(projection.references.length, 1); assert.equal(projection.rows[0].scopes[0], "global");
});
test("closed schemas reject malformed advertised versions, values, runs and cross-side identity", () => {
  const mutations = [
    r => r.semantic.schema_version = 1, r => r.comparison_versions.coverage = 9,
    r => r.semantic.extra = "unsafe", r => r.semantic.rows[0].family = "invented",
    r => r.semantic.rows[0].fields[0].before.value.kind = "json",
    r => r.semantic.rows[0].fields[0].numeric_difference = Infinity,
    r => r.semantic.rows[0].fields[0].before.state = "absent",
    r => r.semantic.rows[0].expressions[0].before.runs[0].text = "wrong",
    r => r.semantic.rows[0].expressions[0].after.runs[0].role = "removed",
    r => r.semantic.rows[0].references[0] = "/semantic/references/4",
    r => r.source_changes.files[0].after.input_id = "before",
    r => r.source_changes.files[0].after.file_key = roots.before,
    r => r.source_changes.files[0].hunks[0].after_lines = 9,
    r => r.semantic.rows.push(structuredClone(r.semantic.rows[0])),
  ];
  for (const mutate of mutations) { const r = fixture(); mutate(r); assert.throws(() => parseSemantic(r, { before: null, after: null }, registry), /unsupported comparison/); }
  assert.throws(() => parseSemantic({}, { before: null, after: null }, registry), /unsupported/);
});
test("current semantic advertisement is required and partial or unsupported advertisements fail", () => {
  assert.throws(() => validateSemanticCapability({ schema_version: 1 }), /unsupported/);
  assert.doesNotThrow(() => validateSemanticCapability({ semantic_schema_version: 3, source_changes_schema_version: 2, coverage_schema_version: 1 }));
  assert.throws(() => validateSemanticCapability({ semantic_schema_version: 1 }), /unsupported/);
  assert.throws(() => validateSemanticCapability({ semantic_schema_version: 3, source_changes_schema_version: 1, coverage_schema_version: 1 }), /unsupported/);
});
test("wrong navigation kind, identity and reference side fail before rendering", () => {
  for (const mutate of [r => r.navigation.rows[0].family = "commands", r => r.navigation.rows[0].after.dimension = "firms", r => r.navigation.rows[1].before = r.navigation.rows[1].after, r => r.navigation.rows[1].equation_pointer = "/bad"]) {
    const r = response(); mutate(r); assert.throws(() => parseCurrent(r), /unsupported comparison/);
  }
});
test("new semantic rows require real owners and unavailable highlights stay plain", () => {
  for (const pointer of ["/missing/row", "/changed_parameter_values/999", "/semantic/rows/9"]) {
    const r = response(); r.diff.semantic.rows[0].pointer = pointer; r.navigation.rows[0].id = pointer;
    assert.throws(() => parseCurrent(r), /unsupported comparison/);
  }
  const missing = response(), ref = missing.diff.semantic.references[0];
  ref.equation_pointer = "/missing/equation"; missing.navigation.rows[1].equation_pointer = ref.equation_pointer;
  missing.navigation.rows.push({ id: ref.equation_pointer, kind: "equation", before: null, after: missing.navigation.rows[1].after });
  assert.throws(() => parseCurrent(missing), /unsupported comparison/);
  const r = fixture(), expression = r.semantic.rows[0].expressions[0];
  expression.availability = "limit_exceeded"; expression.reason = "Alignment budget exceeded.";
  assert.throws(() => parseSemantic(r, { before: null, after: null }, registry), /unsupported comparison/);
  expression.highlight_basis = "none";
  assert.throws(() => parseSemantic(r, { before: null, after: null }, registry), /unsupported comparison/);
  for (const side of [expression.before, expression.after]) side.runs = [{ text: side.text, role: "unchanged" }];
  assert.equal(parseSemantic(r, { before: null, after: null }, registry).semantic.rows[0].expressions[0].highlight_basis, "none");
});
test("all retained families have a frontend section and preserve their count unit", () => {
  for (const family of semanticFamilies) {
    const r = response(); r.diff.semantic.rows[0].family = family; r.navigation.rows[0].family = family;
    const row = parseCurrent(r).rows[0];
    assert.ok(allDiffSections.includes(row.section)); assert.equal(row.semantic.count_unit, "accepted_occurrence");
  }
});

// Guards forecast instructions being filed under their backend collection family.
test("forecast commands and paths have a Forecast category", () => {
  for (const [family, command] of [["commands", "forecast"], ["commands", "bvar_forecast"], ["ms_sbvar", "conditional_forecast"], ["ms_sbvar", "conditional_forecast_paths"], ["ms_sbvar", "plot_conditional_forecast"]]) {
    const r = response(), detail = r.diff.semantic.rows[0];
    detail.family = r.navigation.rows[0].family = family;
    detail.before.context.name = detail.after.context.name = command;
    const row = parseCurrent(r).rows[0];
    assert.equal(row.section, "forecast"); assert.equal(row.group, "Forecast");
  }
});

// Guards one accepted instruction being spread across its retained family and Commands.
test("retained facts and residual instruction context share one category", () => {
  for (const [name, family, section, group] of [
    ["steady_state_model", "steady_state", "steadyState", "State"],
    ["endval", "shocks", "steadyState", "State"],
    ["varobs", "observables", "data", "Data"],
    ["varexobs", "observables", "data", "Data"],
    ["estimation", "data", "commands", "Commands"],
    ["matched_moments", "moments", "moments", "Method of moments"],
  ]) {
    const r = response(), retained = r.diff.semantic.rows[0], residual = structuredClone(retained);
    retained.family = r.navigation.rows[0].family = family;
    retained.before.context.name = retained.after.context.name = name;
    residual.pointer = "/semantic/rows/1"; residual.family = "commands";
    residual.before.context.name = residual.after.context.name = name;
    r.diff.semantic.rows.push(residual);
    r.navigation.rows.push({ ...r.navigation.rows[0], id: residual.pointer, family: "commands" });
    const rows = parseCurrent(r).rows;
    assert.deepEqual(rows.map(row => [row.section, row.group]), [[section, group], [section, group]], name);
    assert.deepEqual(rows.map(row => row.id), [retained.pointer, residual.pointer]);
  }
});

// Guards endval facts keeping their Shock setup display group.
test("endval shock facts use the State category", () => {
  const r = response(), retained = r.diff.semantic.rows[0], nav = r.navigation.rows[0];
  retained.family = nav.family = "shocks";
  retained.name = nav.name = retained.before.name = retained.after.name = "demand";
  retained.before.context = retained.after.context = null;
  retained.before.scope = retained.after.scope = { ...scope, block: "endval" };
  retained.fields.push({ ...retained.fields[0], name: "form", label: "Form", before: value("endval"), after: value("endval"), changed: false });
  const row = parseCurrent(r).rows[0];
  assert.equal(row.section, "steadyState"); assert.equal(row.group, "State");
});

test("observable declarations have one command card in Data with an exact count of member changes", () => {
  for (const [keyword, names, capturedKind] of [["varobs", ["y", "c"], "var"], ["varexobs", ["e", "u"], "varexo"]]) for (const [change, activeSide] of [["added", "after"], ["removed", "before"]]) {
    const r = response(); r.diff.semantic.rows = []; r.diff.semantic.references = []; r.navigation.rows = [];
    for (const [index, name] of names.entries()) {
      const own = side(name); own.context.name = keyword;
      const text = `${keyword} ${names.join(" ")};`;
      const pointer = `/semantic/rows/${index}`;
      const present = { text, runs: [{ text, role: change }] }, absent = { state: "absent", value: null };
      r.diff.semantic.rows.push({ pointer, family: "observables", change, name, count_unit: "accepted_occurrence", statement_group: activeSide === "before" ? "3:" : ":3", facets: ["target"], before: activeSide === "before" ? own : null, after: activeSide === "after" ? own : null,
        fields: [["role", keyword], ["target", name], ["captured_kind", capturedKind]].map(([name, text]) => ({ name, label: name, before: activeSide === "before" ? value(text) : absent, after: activeSide === "after" ? value(text) : absent, changed: true, comparison_availability: "complete", numeric_difference: null })),
        expressions: [{ field: "statement_text", before: activeSide === "before" ? present : null, after: activeSide === "after" ? present : null, availability: "complete", highlight_basis: "paired_expression", reason: null }], timing: [], references: [], limits: [] });
      const target = { occurrence_id: `${activeSide}:${index}`, domain: "aggregate", dimension: null, written_locations: [] };
      r.navigation.rows.push({ id: pointer, kind: "semantic", family: "observables", name, before: activeSide === "before" ? target : null, after: activeSide === "after" ? target : null });
    }
    const snapshot = parseCurrent(r), env = webview(); env.renderDetail(snapshot);
    assert.ok(snapshot.rows.every(row => row.section === "data" && row.group === "Data"));
    const cards = env.elements.results.querySelectorAll(".change-item"), text = keyword + " " + names.join(" ") + ";";
    assert.equal(cards.length, 1);
    assert.equal(env.elements.counts.textContent, "2 changes");
    assert.equal(cards[0].querySelectorAll(".row-label")[0].textContent, keyword);
    assert.equal(cards[0].querySelectorAll(".row-summary").length, 0);
    assert.deepEqual(cards[0].querySelectorAll(".expression").map(node => node.textContent), [text]);
    const highlighted = descendants(cards[0]).filter(node => node.className === "token " + change);
    assert.equal(highlighted.map(node => node.textContent).join(""), text);
    assert.equal(cards[0].querySelectorAll(".field").length, 0);
  }
});

// Guards the renderer using engine keyword runs for an added name inside an
// existing observable declaration, instead of coloring the shared keyword.
test("a new observable shows both sides of the accepted declaration and highlights the new name", () => {
  const r = response(), row = r.diff.semantic.rows[0];
  row.family = "observables"; row.name = "c"; row.change = "added";
  row.before = null; row.after = side("c"); row.after.context.name = "varobs";
  row.statement_group = "3:3";
  row.references = []; r.diff.semantic.references = [];
  row.fields = [["role", "varobs"], ["target", "c"], ["captured_kind", "var"]].map(([name, text]) => ({ name, label: name, before: { state: "absent", value: null }, after: value(text), changed: true, comparison_availability: "complete", numeric_difference: null }));
  row.expressions = [{ field: "statement_text", before: { text: "varobs y;", runs: [{ text: "varobs y;", role: "unchanged" }] },
    after: { text: "varobs y c;", runs: [{ text: "varobs y ", role: "unchanged" }, { text: "c", role: "added" }, { text: ";", role: "unchanged" }] }, highlight_basis: "paired_expression", availability: "complete", reason: null }];
  r.navigation.rows = [{ ...r.navigation.rows[0], family: "observables", name: "c", before: null }];
  const env = webview(); env.renderDetail(parseCurrent(r));
  assert.deepEqual(descendants(env.elements.results).filter(node => node.className === "expression").map(node => node.textContent), ["varobs y;", "varobs y c;"]);
  assert.deepEqual(descendants(env.elements.results).filter(node => node.className === "token added").map(node => node.textContent), ["c"]);
  assert.equal(env.elements.results.querySelectorAll(".row-label")[0].textContent, "varobs");
  assert.doesNotMatch(env.elements.results.textContent, /Not present/);
});

test("Unpaired is rejected as a semantic change type", () => {
  const r = response(), row = r.diff.semantic.rows[0];
  row.change = "unpaired";
  for (const expression of row.expressions) expression.highlight_basis = "unpaired_text_only";
  assert.throws(() => parseSemantic(r, { before: null, after: null }, registry), /unsupported comparison/);
});

// Guards uncertain moment occurrences staying separate while using Added/Removed filters.
test("uncertain moment occurrences retain engine removal and addition types", () => {
  const r = uncertainEquations();
  r.diff.added_equations = []; r.diff.removed_equations = []; r.diff.unmatched_same_name = [];
  r.navigation.rows = r.navigation.rows.filter(row => !row.id.includes("unmatched_same_name"));
  for (const [index, row] of r.diff.semantic.rows.entries()) {
    const nav = r.navigation.rows[index]; row.pointer = nav.id = `/semantic/rows/${index}`;
    row.family = nav.family = "moments"; row.name = nav.name = "matched moment";
    nav.kind = "semantic";
    for (const side of ["before", "after"]) if (row[side]) row[side].context.name = "matched_moments";
  }
  const snapshot = parseCurrent(r);
  assert.deepEqual(snapshot.rows.map(row => row.kind), ["removed", "removed", "added", "added"]);
  assert.ok(snapshot.rows.every(row => row.semantic.change === row.kind));
  const env = webview();
  for (const [kind, side] of [["removed", "before"], ["added", "after"]]) {
    env.renderDetail({ ...snapshot, choices: normalizeChoices({ changeKinds: [kind] }, defaults) });
    const cards = descendants(env.elements.results).filter(node => node.attributes["data-row-id"]);
    assert.deepEqual(cards.map(card => card.attributes["data-row-id"]), snapshot.rows.filter(row => row[side]).map(row => row.id));
  }
  assert.doesNotMatch(env.elements.kinds.textContent, /Unpaired/);
});

test("unknown change filters are discarded and stored groups keep their value", () => {
  const choices = normalizeChoices({ changeKinds: ["changed", "unpaired"], customChangeKinds: ["unpaired"], group: "moments:Moments and IRFs" }, defaults);
  assert.deepEqual(choices.changeKinds, ["changed"]);
  assert.deepEqual(choices.customChangeKinds, []);
  assert.equal(choices.group, "moments:Moments and IRFs");
});
test("typed parameter details project one owner under Parameters", () => {
  const r = response(), row = r.diff.semantic.rows[0];
  row.family = "parameters";
  r.navigation.rows[0].family = "parameters";
  const parsed = parseCurrent(r);
  assert.equal(parsed.rows.length, 1); assert.equal(parsed.rows[0].id, row.pointer); assert.equal(parsed.rows[0].group, "Parameters");
});
test("unavailable comparisons remain plain and unknown, empty, absent and zero stay distinct", () => {
  const r = fixture(), field = r.semantic.rows[0].fields[0];
  field.before = { state: "empty", value: { kind: "text", value: "" } }; field.after = { state: "unknown", value: null };
  field.changed = false; field.comparison_availability = "limit_exceeded";
  assert.equal(parseSemantic(r, { before: null, after: null }, registry).semantic.rows[0].fields[0].changed, false);
  field.changed = true; assert.throws(() => parseSemantic(r, { before: null, after: null }, registry), /unsupported/);
});
test("empty captured files are valid registry entries and opaque keys are not rewritten", () => {
  const r = fixture(), key = "folder/../empty.data";
  r.source_changes.files[0].before.file_key = key;
  const source = { before: { [key]: "" }, after: registry.after };
  assert.equal(parseSemantic(r, { before: null, after: null }, source).sourceChanges.files[0].before.file_key, key);
});
test("retired presentation, layout and selection state are ignored while current filters survive", () => {
  const { host, vscode } = createHost(), { diffPreferences } = load("diff", vscode);
  host.settings.set(anchorUri.toString(), { "diff.presentation": "changeList", "diff.layout": "stacked" });
  assert.equal(Object.hasOwn(diffPreferences(anchorUri, () => {}), "layout"), false);
  const restored = normalizeChoices({ presentation: "changeList", tab: "coverage", presentations: { focusedReview: { search: "older" } }, search: "retained", layout: "stacked", selected: "/old", capture: "old", limitsOpen: true }, defaults);
  assert.equal(restored.search, "retained");
  for (const key of ["layout", "selected", "capture", "limitsOpen"]) assert.equal(Object.hasOwn(restored, key), false);
  assert.equal(Object.hasOwn(restored, "presentation"), false); assert.equal(Object.hasOwn(restored, "tab"), false);
  host.settings.delete(anchorUri.toString());
});

test("engines without the current snapshot capability fail before any comparison request", async t => {
  const { host, service, vscode, git, token } = createHost();
  const { HistoricalSources } = load("history_sources", vscode), history = new HistoricalSources(async () => "unused");
  t.after(() => history.dispose());
  service.client.initializeResult.capabilities.experimental.dygnosis = { compareModels: { command: "dynare/compareModels", navigation_schema_version: 1 } };
  const { captureComparison } = load("snapshot_compare", vscode);
  await assert.rejects(captureComparison(service, async () => git, history, comparison(working(baselineUri), working(anchorUri)), token()), /does not support current model comparisons/);
  assert.deepEqual(host.engineCalls ?? [], []);
});
class Element {
  constructor(tag) { this.tag = tag; this.children = []; this.listeners = {}; this.attributes = {}; this._text = ""; }
  set textContent(value) { this._text = value; this.children = []; }
  get textContent() { return this._text + this.children.map(child => child.textContent).join(""); }
  append(...children) { this.children.push(...children); }
  replaceChildren(...children) { this.children = children; this._text = ""; }
  addEventListener(name, listener) { this.listeners[name] = listener; }
  setAttribute(name, value) { this.attributes[name] = value; }
  querySelectorAll(selector) { return descendants(this).filter(element => element.className?.split(" ").includes(selector.slice(1))); }
  getAttribute(name) { return this.attributes[name]; }
  focus() { this.focused = true; }
  click() { this.fire("click"); }
  fire(name, event = {}) { this.listeners[name]?.(event); }
}
const descendants = element => [element, ...element.children.flatMap(descendants)];
test("model-local rows keep their source identity and label only declaration metadata", () => {
  const r = response(), row = r.diff.semantic.rows[0];
  row.family = "symbols"; row.name = "helper"; row.references = [];
  row.fields.push({ name: "role", label: "Role", before: value("model_local_definition"), after: value("model_local_definition"), changed: false, comparison_availability: "complete", numeric_difference: null });
  Object.assign(r.navigation.rows[0], { family: "symbols", name: "helper" }); r.diff.semantic.references = []; r.navigation.rows.pop();
  const field = row.fields[0];
  Object.assign(field, { name: "expression", label: "Expression", before: value("y - pi"), after: value("y - 2*pi") });
  const snapshot = parseCurrent(r), parsed = snapshot.rows[0];
  assert.equal(parsed.section, "equations");
  assert.equal(parsed.group, "Model-local variables");
  assert.equal(parsed.id, row.pointer);
  const env = webview(); env.render(snapshot);
  const summary = () => env.elements.results.querySelectorAll(".row-summary")[0].textContent;
  assert.equal(summary(), "y - pi → y - 2*pi");

  Object.assign(field, { name: "tex_name", label: "TeX label", before: value("H"), after: value("H_t") });
  row.fields[1].before = row.fields[1].after = value("model_local_declaration");
  row.expressions = [];
  env.render(parseCurrent(r));
  assert.equal(summary(), "TeX label H → H_t");
});

test("unassigned parameter declarations keep their Symbols category and old section filters cannot hide them", () => {
  const r = response(), detail = r.diff.semantic.rows[0], source = r.navigation.rows[0];
  Object.assign(detail, { family: "symbols", change: "added", name: "cdxx", before: null, after: side("cdxx"), expressions: [], references: [], limits: [] });
  detail.fields = [{ name: "kind", label: "Symbol kind", before: { state: "absent", value: null }, after: value("parameters"), changed: true, comparison_availability: "complete", numeric_difference: null }];
  Object.assign(source, { family: "symbols", name: "cdxx", before: null });
  r.diff.semantic.references = []; r.navigation.rows.pop();
  const snapshot = parseCurrent(r), env = webview();
  assert.equal(snapshot.rows[0].section, "symbols");
  env.renderDetail({ ...snapshot, choices: normalizeChoices({ sections: [], groupVisibility: { "symbols:Symbols": false } }, defaults) });
  assert.match(env.elements.results.textContent, /cdxx/);
  assert.equal(descendants(env.elements.results).some(element => element.tag === "input"), false);
});

test("added symbol cards show one declaration and omit repeated or empty metadata", () => {
  const env = webview(), snapshot = parseCurrent(response()), row = snapshot.rows[0], detail = row.semantic;
  Object.assign(row, { kind: "added", before: null, label: "xxx", after: "xxx", scopes: ["households"], sideScopes: { before: null, after: "households" } });
  Object.assign(detail, { family: "symbols", change: "added", name: "xxx", before: null, after: { ...side("xxx"), scope: { domain: "heterogeneous", dimension: "households", block: null } }, expressions: [], references: [], limits: [] });
  detail.fields = [["kind", "Symbol kind", "var"], ["written_kind", "Written declaration kind", "var"], ["long_name", "Long name", null], ["log_transform", "Log transformed", false], ["dimension", "Dimension", "households"], ["written_dimension", "Written declaration dimension", "households"]].map(([name, label, item]) => ({ name, label, before: { state: "absent", value: null }, after: item === null ? { state: "absent", value: null } : { state: "present", value: { kind: typeof item === "boolean" ? "boolean" : "text", value: item } }, changed: true, comparison_availability: "complete", numeric_difference: null }));
  row.navigation.before = null; env.renderDetail(snapshot);
  assert.match(env.elements.results.textContent, /var xxx;/);
  assert.doesNotMatch(env.elements.results.textContent, /Symbol kind|Written declaration kind|Long name|false/);
  assert.match(env.elements.results.textContent, /Not present/);
  assert.deepEqual(descendants(env.elements.results).filter(element => element.className === "token added").map(element => element.textContent), ["xxx"]);
  assert.deepEqual(descendants(env.elements.results).filter(element => element.className === "scope-label").map(element => element.textContent), ["Dimension: households"]);
  assert.equal(descendants(env.elements.results).some(element => ["dimension", "written_dimension"].includes(element.attributes["data-field"])), false);
  assert.doesNotMatch(env.elements.counts.textContent, /· \d+ in /);
  detail.fields[0].after = value("parameters"); env.renderDetail(snapshot);
  assert.match(env.elements.results.textContent, /Symbol kind/); assert.match(env.elements.results.textContent, /parameters/);
});
// Guards repeated uses of a name becoming repeated links to the same equation.
test("direct references list each scoped equation once per card side", () => {
  for (const copies of [1, 2, 5]) for (const sides of [["before", "after"], ["after", "before"]]) {
    const r = response(), template = r.diff.semantic.references[0], navigation = r.navigation.rows.pop();
    r.diff.semantic.references = []; r.diff.semantic.rows[0].references = [];
    const repeated = Array.from({ length: copies }, (_, index) => [3, "Capital accumulation", -index, null]);
    for (const side of sides) {
      for (const [index, label, offset, dimension] of [[1, "Production", -1, null], ...repeated, [4, "Capital accumulation", 0, null], [3, "Capital accumulation", 0, "firms"]]) {
        const occurrence = r.diff.semantic.references.length, pointer = `/semantic/references/${occurrence}`;
        const ref = { ...template, pointer, side, equation_pointer: pointer, equation_index: index, label, scope: { domain: dimension ? "heterogeneous" : "aggregate", dimension, block: null }, occurrence, timing: { ...template.timing, written_offset: offset, converted_offset: offset, occurrence } };
        r.diff.semantic.references.push(ref); r.diff.semantic.rows[0].references.push(pointer);
        const target = { ...navigation.after, occurrence_id: side + ":" + index, domain: ref.scope.domain, dimension, written_locations: [{ ...navigation.after.written_locations[0], input_id: side, file_key: roots[side] }] };
        r.navigation.rows.push({ ...navigation, id: pointer, equation_pointer: pointer, before: side === "before" ? target : null, after: side === "after" ? target : null });
      }
    }
    const env = webview(); env.renderDetail(parseCurrent(r));
    const panels = descendants(env.elements.results).filter(element => ["side before", "side after"].includes(element.className));
    for (const [index, side] of ["before", "after"].entries()) {
      const links = descendants(panels[index]).filter(element => element.attributes["aria-label"]?.startsWith(`Open ${index ? "After" : "Before"} reference:`));
      assert.deepEqual(links.map(link => link.textContent), ["Production", "Capital accumulation", "Capital accumulation", "Capital accumulation"]);
      for (const [i, occurrence] of [0, 1, 1 + copies, 2 + copies].entries()) {
        links[i].fire("click"); assert.equal(env.posted.at(-1).pointer, `/semantic/references/${sides.indexOf(side) * (3 + copies) + occurrence}`); assert.equal(env.posted.at(-1).side, side);
      }
    }
  }
});

// Guards the written offset note returning beside a direct equation link.
test("direct references omit written timing notes", () => {
  const env = webview(), snapshot = parseCurrent(response());
  for (const offset of [-1, 1]) {
    snapshot.references[0].timing.written_offset = snapshot.references[0].timing.converted_offset = offset;
    env.renderDetail(snapshot);
    const refs = descendants(env.elements.results).find(element => element.className === "refs");
    assert.match(refs.textContent, /Unchanged production/); assert.doesNotMatch(refs.textContent, /written [+-]?\d/);
  }
});

test("direct references belong to their card side and retain exact actions", () => {
  const env = webview(); env.renderDetail();
  const panels = descendants(env.elements.results).filter(element => ["side before", "side after"].includes(element.className));
  assert.doesNotMatch(panels[0].textContent, /Direct equation references/);
  assert.match(panels[1].textContent, /1 equation reference.*Unchanged production/);
  const button = descendants(panels[1]).find(element => element.attributes["aria-label"]?.startsWith("Open After reference:"));
  button.fire("click"); assert.equal(env.posted.at(-1).pointer, "/semantic/references/0"); assert.equal(env.posted.at(-1).side, "after");
  const snapshot = parseCurrent(response()), row = snapshot.rows[0];
  row.semantic.after.scope = { domain: "heterogeneous", dimension: "households", block: null };
  row.sideScopes.after = "households"; row.scopes.push("households"); snapshot.references[0].scope.dimension = "households";
  env.renderDetail(snapshot);
  const after = descendants(env.elements.results).find(element => element.className === "side after");
  assert.match(after.children[0].textContent, /Dimension: households/);
  assert.doesNotMatch(descendants(after).find(element => element.className === "refs").textContent, /Dimension:/);
  snapshot.references[0].scope.dimension = "firms"; env.renderDetail(snapshot);
  assert.match(descendants(env.elements.results).find(element => element.className === "refs").textContent, /Dimension: firms/);
  row.semantic.family = "symbols"; snapshot.references[0].timing.converted_offset = -1;
  env.renderDetail(snapshot); assert.doesNotMatch(env.elements.results.textContent, /after convention/);
  row.semantic.fields.push({ name: "predetermined", label: "Predetermined convention", before: { state: "absent", value: null }, after: { state: "present", value: { kind: "boolean", value: true } }, changed: true, comparison_availability: "complete", numeric_difference: null });
  env.renderDetail(snapshot); assert.match(env.elements.results.textContent, /Predetermined convention.*true/); assert.doesNotMatch(env.elements.results.textContent, /after convention -1/);
  assert.deepEqual(descendants(env.elements.results).filter(element => element.attributes["data-field"] === "predetermined").map(element => element.children[1].textContent), ["", "true"]);
});
function webview() {
  const elements = Object.fromEntries(["models", "status", "limitsStatus", "search", "scope", "kinds", "kindToggles", "sections", "sectionsSummary", "counts", "results", "refresh", "help", "rootTextDiff", "capturedTextDiff", "filterTools", "kindFilter", "sectionFilter", "scopeFilter", "choosePath"].map(id => [id, new Element(id)]));
  const events = {}, posted = [], states = [], snapshot = parseCurrent(response());
  const sandbox = { document: { getElementById: id => elements[id] ?? descendants(elements.results).find(element => element.id === id), createElement: tag => new Element(tag), querySelectorAll: () => descendants(elements.results).filter(element => element.attributes["data-group"]) }, window: { addEventListener: (name, callback) => events[name] = callback }, acquireVsCodeApi: () => ({ getState: () => undefined, setState: value => states.push(structuredClone(value)), postMessage: value => posted.push(value) }) };
  vm.runInNewContext(fs.readFileSync(path.join(__dirname, "../media/diff_view.js"), "utf8"), sandbox);
  const render = (extra = {}) => events.message({ data: { ...snapshot, type: "render", key: "view", capture: "capture1", token: 3, status: "ready", message: "Current comparison", executedIncludes: (extra.sourceChanges ?? snapshot.sourceChanges).executed_includes, choices: normalizeChoices({}, defaults), defaults, ...extra, before: typeof extra.before === "string" ? extra.before : roots.before, after: typeof extra.after === "string" ? extra.after : roots.after } });
  const openDetail = (index = 0) => {
    const row = elements.results.querySelectorAll(".change-row")[index];
    if (row && row.attributes["aria-expanded"] !== "true") row.fire("click");
    for (const toggle of descendants(elements.results).filter(element => element.className === "reference-toggle" && element.attributes["aria-expanded"] !== "true")) toggle.fire("click");
  };
  const renderDetail = extra => { render(extra); openDetail(); };
  return { elements, posted, states, render, renderDetail, openDetail };
}
test("grouped rows preserve filters and the selected group through reload", () => {
  const env = webview(); env.renderDetail();
  assert.match(env.elements.results.textContent, /Prior mean/); assert.match(env.elements.results.textContent, /0.8/);
  env.elements.search.value = "rho"; env.elements.search.fire("input");
  env.renderDetail({ choices: normalizeChoices(env.states.at(-1).choices, defaults) });
  assert.equal(env.elements.search.value, "rho");
  assert.equal(descendants(env.elements.results).find(element => element.attributes["data-group"]).attributes["aria-pressed"], "true");
});

test("filtering a scrolled group list reveals the first matching group at zero", () => {
  const env = webview(), snapshot = parseCurrent(response()), first = snapshot.rows[0];
  const second = { ...first, id: "/semantic/rows/1", group: "Other priors", label: "Other prior" };
  first.label = "First prior";
  snapshot.rows.push(second);
  env.render({ ...snapshot, captureId: "group-scroll" });
  const list = env.elements.results.querySelectorAll(".group-list")[0];
  const [firstGroup, secondGroup] = list.children;
  Object.assign(list, { clientWidth: 70, clientHeight: 40, scrollLeft: 0, scrollTop: 0 });
  Object.assign(firstGroup, { offsetLeft: 0, offsetTop: 0, offsetWidth: 55, offsetHeight: 30 });
  Object.assign(secondGroup, { offsetLeft: 90, offsetTop: 150, offsetWidth: 55, offsetHeight: 30 });
  secondGroup.click();
  assert.equal(secondGroup.getAttribute("aria-pressed"), "true");
  assert.ok(list.scrollLeft > 0 && list.scrollTop > 0);
  env.elements.search.value = "First prior"; env.elements.search.fire("input");
  assert.equal(firstGroup.getAttribute("aria-pressed"), "true");
  assert.equal(list.scrollLeft, 0);
  assert.equal(list.scrollTop, 0);
});

test("expanded changes keep independent details and reference disclosures through filtering", () => {
  const env = webview(), snapshot = parseCurrent(response()), first = snapshot.rows[0];
  const second = structuredClone(first);
  second.id = second.semantic.pointer = second.navigation.id = "/semantic/rows/1";
  second.label = "Second prior";
  snapshot.rows.push(second);
  env.render({ ...snapshot, captureId: "retained" });
  const cards = () => env.elements.results.querySelectorAll(".change-item");
  const groupButton = env.elements.results.querySelectorAll(".group-button")[0];
  const detail = card => card.querySelectorAll(".detail")[0];
  const reference = card => card.querySelectorAll(".reference-toggle")[0];
  const open = card => card.querySelectorAll(".change-row")[0].fire("click");
  open(cards()[0]);
  const firstDetail = detail(cards()[0]);
  reference(cards()[0]).fire("click");
  open(cards()[1]);
  assert.equal(detail(cards()[0]), firstDetail, "opening another row keeps the first detail in place");
  assert.equal(reference(cards()[0]).getAttribute("aria-expanded"), "true");
  assert.equal(reference(cards()[1]).getAttribute("aria-expanded"), "false");
  reference(cards()[1]).fire("click");
  const links = env.elements.results.querySelectorAll(".reference").map(line => line.children[0]);
  assert.equal(links.length, 2);
  assert.notEqual(links[0].id, links[1].id, "two rows can link to the same reference with separate focus targets");
  env.elements.search.value = "Second prior"; env.elements.search.fire("input");
  assert.equal(cards().length, 1);
  assert.equal(env.elements.results.querySelectorAll(".group-button")[0], groupButton, "the filter updates the existing group control");
  assert.equal(reference(cards()[0]).getAttribute("aria-expanded"), "true");
  env.elements.search.value = ""; env.elements.search.fire("input");
  assert.equal(cards().length, 2);
  assert.ok(cards().every(card => reference(card).getAttribute("aria-expanded") === "true"));

  const [oldCard, keptCard] = cards(), oldButton = oldCard.querySelectorAll(".change-row")[0];
  const target = oldCard.querySelectorAll(".reference")[0].children[0];
  target.closest = selector => selector === ".detail" ? { parentElement: oldCard } : null;
  let prevented = false;
  env.elements.results.fire("keydown", { key: "Escape", target, preventDefault() { prevented = true; } });
  assert.equal(prevented, true);
  assert.equal(oldButton.focused, true);
  assert.equal(oldButton.getAttribute("aria-expanded"), "false");
  assert.equal(reference(keptCard).getAttribute("aria-expanded"), "true");
});

test("input disclosures keep a short name in the summary and the full path in details", () => {
  const env = webview(); env.renderDetail({ before: "C:/models/root.mod · Working", after: "tree/root.mod @ main · aaaaaaa" });
  const card = env.elements.models.children[0];
  assert.equal(card.tag, "details"); assert.match(card.children[0].textContent, /root.mod/);
  assert.doesNotMatch(card.children[0].textContent, /C:\/models/); assert.match(card.children[1].textContent, /C:\/models\/root.mod/);
});

test("compact typed pairs preserve exact values and distinguish missing from empty", () => {
  const env = webview(), row = parseCurrent(response()).rows[0];
  const mean = row.semantic.fields[0];
  mean.before = value("0.8000000000000002"); mean.after = value("0.8000000000000003");
  env.render({ rows: [row] });
  const pair = () => descendants(env.elements.results).find(node => node.className === "row-summary value-pair");
  assert.equal(pair().textContent, "Prior mean 0.8000000000000002 → 0.8000000000000003");
  mean.before = { state: "absent", value: null }; mean.after = { state: "empty", value: { kind: "text", value: "" } };
  env.render({ rows: [row] });
  assert.equal(pair().textContent, "Prior mean Not set → Empty");
});

test("macro code and included file changes share one searchable card", () => {
  const r = response(), base = r.diff.semantic.rows[0], target = r.navigation.rows[0];
  r.diff.semantic.references = []; r.diff.semantic.rows = []; r.navigation.rows = [];
  const directive = (name, value) => ({ state: "present", value: { kind: "list", value: [{ kind: "text", value: `@#define ${name} = ${value}` }] } });
  for (const [name, old, updated, line] of [["POLICY", 0, 1, 2], ["FEEDBACK_SCALE", 1, 2, 4]]) {
    const pointer = `/semantic/rows/${r.diff.semantic.rows.length}`;
    const row = { ...base, name, pointer, family: "macro_context", before: { ...base.before, context: null }, after: { ...base.after, context: null }, references: [], expressions: [], limits: [],
      fields: [{ name: "written_directives", label: "Macro code", before: directive(name, old), after: directive(name, updated), changed: true, comparison_availability: "complete", numeric_difference: null }] };
    const nav = { ...structuredClone(target), id: pointer, name, family: "macro_context" };
    for (const side of ["before", "after"]) nav[side].written_locations[0].range = { start: { line, character: 0 }, end: { line, character: 10 } };
    r.diff.semantic.rows.push(row); r.navigation.rows.push(nav);
  }
  const snapshot = parseCurrent(r), macro = snapshot.rows[0], sourcePaths = {};
  for (const [side, directory, kind] of [["before", "baseline", "removed"], ["after", "policy", "added"]]) {
    const file = path.join(directory, "premium.inc"), id = "/source_changes/files/" + snapshot.rows.length;
    const uri = new URL(`${directory}/premium.inc`, roots[side]).href;
    const location = { ...macro.navigation[side].written_locations[0], uri };
    sourcePaths[uri] = path.resolve(file);
    snapshot.rows.push({ ...macro, id, kind, label: file, semantic: undefined, includeFile: true,
      before: side === "before" ? file : null, after: side === "after" ? file : null,
      sourceLabels: { [side]: file }, navigation: { before: null, after: null, [side]: { ...macro.navigation[side], written_locations: [location] } } });
  }
  const env = webview(); env.renderDetail({ ...snapshot, sourcePaths });
  const results = env.elements.results;
  assert.deepEqual(results.querySelectorAll(".row-label").map(label => label.textContent), ["Macro and include changes"]);
  assert.equal(results.querySelectorAll(".row-summary").length, 0);
  assert.equal(env.elements.status.hidden, true);
  assert.equal(env.elements.counts.textContent, "4 changes");
  assert.equal(results.querySelectorAll(".group-count")[0].textContent, "4");
  assert.deepEqual(results.querySelectorAll(".expression").map(expression => expression.textContent), ["@#define POLICY = 0", "@#define POLICY = 1", "@#define FEEDBACK_SCALE = 1", "@#define FEEDBACK_SCALE = 2"]);
  const links = results.querySelectorAll(".source-link");
  const beforeFile = path.join("baseline", "premium.inc"), afterFile = path.join("policy", "premium.inc");
  assert.deepEqual(links.map(link => link.textContent), ["main.mod:3", "main.mod:3", "main.mod:5", "main.mod:5", beforeFile, afterFile]);
  assert.equal(links.at(-1).title, path.resolve(afterFile));
  assert.equal(new Set(links.map(link => link.id)).size, links.length);
  links.at(-1).fire("click");
  assert.equal(env.posted.at(-1).rowId, snapshot.rows[3].id);
  env.elements.search.value = afterFile; env.elements.search.fire("input");
  assert.equal(results.querySelectorAll(".macro-entry").length, 1);
  assert.deepEqual(results.querySelectorAll(".source-link").map(link => link.textContent), [afterFile]);
});

test("an unpaired equation uses the expression start even when a changed run appears late", () => {
  const r = uncertainEquations();
  const expression = r.diff.semantic.rows[2].expressions[0];
  const start = "z = regionalDemand + " + "foreignOutput + ".repeat(10);
  expression.after = { text: start + "99", runs: [{ text: start, role: "unchanged" }, { text: "99", role: "added" }] };
  const env = webview(); env.render(parseCurrent(r));
  const summaries = descendants(env.elements.results).filter(node => node.className === "row-summary").map(node => node.textContent);
  assert.ok(summaries.some(summary => /^z = regionalDemand \+ foreignOutput/.test(summary)));
  assert.ok(summaries.every(summary => !summary.includes("99")));
});

test("all categories stay in the left panel when Find changes filters out their rows", () => {
  const env = webview(), row = parseCurrent(response()).rows[0];
  const rows = [{ ...row, id: "equation", section: "equations", group: "Equations", label: "Output" }, { ...row, id: "local", section: "equations", group: "Model-local variables", label: "helper" }];
  env.renderDetail({ rows }); env.elements.search.value = "helper"; env.elements.search.fire("input");
  const groups = descendants(env.elements.results).filter(element => element.attributes["data-group"]);
  assert.deepEqual(groups.map(group => group.attributes["data-group"]), ["equations:Equations", "equations:Model-local variables"]);
  assert.equal(groups[0].disabled, true); assert.equal(groups[1].disabled, false);
  assert.equal(descendants(env.elements.results).find(element => element.tag === "article").attributes["data-row-id"], "local");
  env.elements.search.value = ""; env.elements.search.fire("input");
  assert.equal(descendants(env.elements.results).filter(element => element.attributes["data-group"]).every(group => !group.disabled), true);
});

test("a loading refresh retains the selected category until captured rows return", () => {
  const env = webview(), row = parseCurrent(response()).rows[0];
  const rows = [{ ...row, id: "symbol", section: "symbols", group: "Symbols" }, row];
  env.renderDetail({ rows, choices: normalizeChoices({ group: "priors:Priors" }, defaults) });
  env.renderDetail({ rows: [], status: "loading", choices: normalizeChoices(env.states.at(-1).choices, defaults) });
  env.renderDetail({ rows, choices: normalizeChoices(env.states.at(-1).choices, defaults) });
  assert.equal(env.states.at(-1).choices.group, "priors:Priors");
  assert.equal(descendants(env.elements.results).find(element => element.tag === "article").attributes["data-row-id"], row.id);
});
test("card source links show decoded file labels and send exact row and side identities", () => {
  const env = webview(), snapshot = parseCurrent(response()), row = snapshot.rows[0];
  row.navigation.before.written_locations[0].uri = "dygnosis-history:/model%20old.mod%20%C2%B7%20a95df59?%7B%22file_key%22%3A%22private%2Fpath%22%7D";
  row.navigation.before.written_locations[0].range.start.line = 75;
  row.navigation.after.written_locations[0].uri = "file:///models/include%20new.mod";
  row.navigation.after.written_locations[0].range.start.line = 18;
  env.renderDetail(snapshot);
  const headings = descendants(env.elements.results).filter(element => element.className === "side-title");
  const [before, after] = headings.map(heading => heading.children.find(element => element.className === "source-link"));
  assert.equal(before.textContent, "model old.mod · a95df59:76"); assert.equal(after.textContent, "include new.mod:19");
  assert.doesNotMatch(env.elements.results.textContent, /file_key|private|%7B/);
  assert.equal(before.title, row.navigation.before.written_locations[0].uri);
  before.fire("click"); assert.equal(env.posted.at(-1).type, "openSource"); assert.equal(env.posted.at(-1).rowId, row.id); assert.equal(env.posted.at(-1).side, "before");
  after.fire("click"); assert.equal(env.posted.at(-1).rowId, row.id); assert.equal(env.posted.at(-1).side, "after");
});
// Guards a missing child losing its verified opener during projection, display,
// or the actual host source action, which previously selected line zero.
test("missing-side block opener survives projection and labels the source link", () => {
  for (const missing of ["before", "after"]) {
    const r = response(), nav = r.navigation.rows[0], row = r.diff.semantic.rows[0];
    row.change = missing === "before" ? "added" : "removed"; row[missing] = null;
    row.references = []; r.diff.semantic.references = []; r.navigation.rows.pop();
    for (const field of row.fields) field[missing] = { state: "absent", value: null };
    for (const expression of row.expressions) expression[missing] = null;
    nav.block_openers = { before: null, after: null, [missing]: structuredClone(nav[missing]) };
    nav.block_openers[missing].written_locations[0].range = { start: { line: 3, character: 2 }, end: { line: 3, character: 10 } };
    nav[missing] = null;
    const snapshot = parseCurrent(r), env = webview(); env.renderDetail(snapshot);
    const card = descendants(env.elements.results).find(element => element.className === "side " + missing);
    const button = descendants(card).find(element => element.className === "source-link");
    assert.equal(button.textContent, "main.mod:4"); assert.equal(button.disabled, false);
    button.fire("click"); assert.equal(env.posted.at(-1).side, missing);
    assert.equal(snapshot.rows[0].navigation[missing], null);
    const bad = structuredClone(r); bad.navigation.rows[0].block_openers[missing].written_locations[0].file_key = "file:///unregistered.mod";
    assert.throws(() => parseCurrent(bad), /unsupported/);
  }
});

test("missing-side source actions select the retained block opener in Working and historical files", async t => {
  for (const missing of ["before", "after"]) {
    const { host, service } = createHost(); host.install(); t.after(() => host.registration.dispose());
    host.capture = (resource, cancel, history) => {
      const result = captured(resource, history, host, service.currentInstance), row = result.snapshot.rows[0];
      row.kind = missing === "before" ? "added" : "removed"; row[missing] = null;
      row.navigation.block_openers = { before: null, after: null, [missing]: structuredClone(row.navigation[missing]) };
      row.navigation.block_openers[missing].written_locations[0].range = { start: { line: 3, character: 2 }, end: { line: 3, character: 10 } };
      row.navigation[missing] = null;
      return result;
    };
    await host.open(); host.source(missing); await flush();
    assert.equal(host.shown.length, 1);
    assert.equal(host.shown[0].options.selection.start.line, 3);
    assert.equal(host.shown[0].options.selection.start.character, 2);
    host.changed.fire({ reason: "lifecycle" }); host.source(missing); await flush();
    assert.equal(host.shown.length, 1, "stale opener actions stay disabled");
  }
});

test("expression cards omit duplicate values and property prefixes but retain changed facts and regime tags", () => {
  const env = webview(), snapshot = parseCurrent(response()), row = snapshot.rows[0];
  row.label = "Equation"; row.semantic.before.equation_index = 4; row.semantic.after.equation_index = 4;
  row.semantic.expressions[0].field = row.semantic.fields[0].name = "expression";
  row.semantic.fields[0].label = "Expression";
  row.semantic.fields.push({ name: "tags", label: "Tags", before: { state: "present", value: { kind: "record", value: {} } }, after: { state: "present", value: { kind: "record", value: {} } }, changed: false, comparison_availability: "complete", numeric_difference: null });
  env.renderDetail(snapshot);
  const detail = descendants(env.elements.results).find(element => element.className === "detail");
  assert.match(env.elements.results.textContent, /Equation 5/);
  assert.equal(detail.textContent.match(/0.8/g).length, 1); assert.equal(detail.textContent.match(/0.9/g).length, 1);
  assert.doesNotMatch(detail.textContent, /Changed fields|Count unit|occurrence|expanded text|Tags|Expression/);
  assert.equal(descendants(detail).some(element => element.tag === "details"), false);
  const field = structuredClone(row.semantic.fields[0]); field.name = "tag_role"; field.label = "Regime"; field.before = value("bind"); field.after = value("relax"); row.semantic.fields.push(field);
  const tags = row.semantic.fields[1]; tags.before.value.value.bind = { kind: "text", value: "constraint" }; tags.after = structuredClone(tags.before);
  env.renderDetail(snapshot);
  assert.match(env.elements.results.textContent, /Regime/); assert.match(env.elements.results.textContent, /bind/); assert.match(env.elements.results.textContent, /relax/); assert.match(env.elements.results.textContent, /Tags/);
  assert.deepEqual(descendants(env.elements.results).filter(element => element.attributes["data-field"] === "tag_role").map(element => element.children[1].textContent), ["bind", "relax"]);
  const assignment = row.semantic.fields[0], expression = row.semantic.expressions[0];
  const evaluated = { name: "evaluated_value", label: "Evaluated value", comparison_availability: "complete" };
  row.section = row.semantic.family = "parameters"; row.group = "Parameters"; row.label = "rho";
  row.semantic.before.equation_index = row.semantic.after.equation_index = null;
  row.semantic.fields = [assignment, evaluated]; assignment.label = "Assigned expression";
  for (const [before, after, oldValue, newValue, shown] of [
    ["0.8", "0.9", 0.8, 0.9, false],
    ["-0.8", "+8D-1", -0.8, 0.8, false],
    ["8e-1", ".9", 0.8, 0.9, false],
    ["0.4+0.4", "0.9", 0.8, 0.9, true],
    ["0.8", "0.3*3", 0.8, 0.9, true],
    ["1/2", "0.5", 0.5, 0.5, true],
    ["0.5", "1/2", 0.5, 0.5, true],
  ]) {
    assignment.before = value(before); assignment.after = value(after);
    expression.before = { text: before, runs: [{ text: before, role: "removed" }] };
    expression.after = { text: after, runs: [{ text: after, role: "added" }] };
    evaluated.before = { state: "present", value: { kind: "number", value: oldValue } };
    evaluated.after = { state: "present", value: { kind: "number", value: newValue } };
    evaluated.changed = oldValue !== newValue; evaluated.numeric_difference = newValue - oldValue;
    env.renderDetail(snapshot);
    const fields = descendants(env.elements.results).filter(element => element.attributes["data-field"] === "evaluated_value");
    assert.deepEqual(fields.map(element => element.children[1].textContent), shown ? [String(oldValue), String(newValue)] : []);
    assert.doesNotMatch(env.elements.results.textContent, /After − Before:/);
    if (shown && evaluated.changed) assert.deepEqual(fields.map(element => element.children[1].children[0].className), ["token removed", "token added"]);
  }
});
test("equation cards omit timing and convention prose already owned by symbol facts", () => {
  const env = webview(), snapshot = parseCurrent(response()), detail = snapshot.rows[0].semantic;
  const before = { name: "rho", class: "endogenous", written_offset: 0, converted_offset: 0, occurrence: 0 };
  detail.timing = [{ before, after: { ...before, written_offset: -1, converted_offset: -1 } }, { before: { ...before, name: "unchanged" }, after: { ...before, name: "unchanged" } }];
  env.renderDetail(snapshot); assert.doesNotMatch(env.elements.results.textContent, /rho · after convention|unchanged · after convention|Timing changed/);
  detail.timing[0].after.converted_offset = -2; env.renderDetail(snapshot);
  assert.doesNotMatch(env.elements.results.textContent, /after convention/);
  assert.doesNotMatch(env.elements.results.textContent, /unchanged · after convention/);
});
test("Type of changes allows multiple checks and preserves them through reload, refresh and split views", () => {
  const env = webview(), other = webview(), initial = normalizeChoices({ sections: [], changeKinds: ["changed"] }, defaults);
  env.renderDetail({ choices: initial }); other.render();
  const option = (view, kind) => descendants(view.elements.kinds).find(element => element.attributes["data-change-type"] === kind);
  const tick = (kind, checked) => { const input = option(env, kind); input.checked = checked; input.fire("change"); };
  assert.equal(env.elements.kinds.children[0].textContent, "Changed");
  assert.equal(option(env, "all").indeterminate, true);
  assert.equal(option(env, "changed").checked, true); assert.equal(option(env, "unpaired"), undefined);
  tick("changed", false); assert.match(env.elements.results.textContent, /No changes match/);
  tick("changed", true); tick("added", true); assert.match(env.elements.results.textContent, /Prior mean/);
  env.renderDetail({ choices: normalizeChoices(env.states.at(-1).choices, defaults), capture: "capture2" });
  assert.deepEqual(env.states.at(-1).choices.changeKinds, ["added", "changed"]);
  assert.equal(Object.hasOwn(env.states.at(-1).choices, "sections"), false);
  assert.equal(option(other, "all").checked, true);
  tick("all", true); assert.ok(changeKinds.every(kind => option(env, kind).checked));
  tick("removed", false); assert.equal(option(env, "all").indeterminate, true);
  tick("all", false); assert.ok(changeKinds.every(kind => !option(env, kind).checked));
  assert.match(env.elements.counts.textContent, /0 of 1 changes/);
  assert.match(env.elements.kinds.textContent, /Changed 1/);
  assert.equal(env.elements.kindToggles.children.find(button => button.id === "kind-toggle-changed").attributes["aria-pressed"], "false");
});

test("grouped model rows show distinguishing dimensions and keep change kinds accessible", () => {
  for (const dimension of [null, "households"]) {
    const env = webview(), snapshot = parseCurrent(uncertainEquations(dimension), roots.before, roots.after, true);
    env.renderDetail({ ...snapshot, choices: normalizeChoices({ expansion: "none" }, defaults) });
    const rows = descendants(env.elements.results).filter(element => element.attributes["data-row-id"]);
    assert.deepEqual(rows.map(row => row.attributes["data-row-id"]), snapshot.rows.map(row => row.id));
    const expectedScope = dimension === null ? "Aggregate" : "Dimension: households";
    for (const row of rows) {
      const owner = snapshot.rows.find(item => item.id === row.attributes["data-row-id"]);
      if (dimension !== null) assert.match(row.textContent, new RegExp(expectedScope));
      else assert.doesNotMatch(row.textContent, /Aggregate/);
      const button = row.querySelectorAll(".change-row")[0];
      assert.match(button.textContent, new RegExp((owner.kind === "added" ? "Added " : "Removed ") + owner.label));
    }
  }
});

test("empty filters have a route to All and field rows retain both cards", () => {
  const env = webview(); env.renderDetail({ choices: normalizeChoices({ sections: [], changeKinds: [] }, defaults) });
  const all = descendants(env.elements.kinds).find(element => element.attributes["data-change-type"] === "all");
  assert.equal(all.checked, false); assert.equal(all.indeterminate, false);
  all.checked = true; all.fire("change"); env.openDetail();
  assert.match(env.elements.results.textContent, /Prior mean/);
  const snapshot = parseCurrent(response()); snapshot.rows[0].semantic.expressions = [];
  env.renderDetail(snapshot); assert.equal(descendants(env.elements.results).filter(element => element.className?.startsWith("side ")).length, 2);
  env.renderDetail(); assert.doesNotMatch(env.elements.results.textContent, /Saved selection/); assert.doesNotMatch(env.elements.kinds.textContent, /Saved selection/);
});

test("absent and explicit empty card values stay blank while zero and unknown remain visible", () => {
  const env = webview(), snapshot = parseCurrent(response());
  const field = snapshot.rows[0].semantic.fields[0];
  for (const state of ["absent", "empty"]) {
    field.before = { state, value: state === "empty" ? { kind: "text", value: "" } : null };
    field.after = { state: "present", value: { kind: "number", value: 0 } };
    env.renderDetail(snapshot);
    const values = descendants(env.elements.results).filter(element => element.className === "field-content");
    assert.equal(values[0].textContent, "");
    assert.match(values[1].textContent, /0/);
  }
  field.before = { state: "unknown", value: null }; env.renderDetail(snapshot);
  assert.match(env.elements.results.textContent, /Unknown/);
});
test("path recovery appears only for a failed comparison with a selectable path", () => {
  const env = webview(); env.renderDetail();
  assert.equal(env.elements.choosePath.hidden, true);
  env.renderDetail({ status: "failure", message: "Before model path is absent", canChoosePath: true });
  assert.equal(env.elements.choosePath.hidden, false);
  env.renderDetail({ status: "failure", message: "Unsupported comparison detail" });
  assert.equal(env.elements.choosePath.hidden, true);
});
test("long retained values remain readable without an expander", () => {
  const env = webview(), snapshot = parseCurrent(response()), field = snapshot.rows[0].semantic.fields[0];
  field.before = { state: "present", value: { kind: "list", value: Array.from({ length: 8 }, () => ({ kind: "record", value: { name: { kind: "text", value: "retained_expression_node_with_a_long_name" } } })) } };
  env.renderDetail(snapshot);
  const detail = descendants(env.elements.results).find(element => element.className?.startsWith("field-value ")); assert.ok(detail); assert.equal(detail.tag, "pre");
  assert.match(detail.textContent, /retained_expression_node/);
  assert.match(env.elements.results.textContent, /0.9/);
});
test("retired comparison explainer contents do not leak into results", () => {
  const env = webview(), snapshot = parseCurrent(response());
  env.renderDetail({ ...snapshot, rows: [] });
  assert.doesNotMatch(env.elements.results.textContent, /Partial comparison|not captured/);
  assert.doesNotMatch(env.elements.results.textContent, /Effective inherited prior/);
  snapshot.coverage.limits = [...snapshot.coverage.families[0].limits]; env.renderDetail(snapshot);
  assert.equal(env.elements.results.textContent.match(/Some details could not be compared/g).length, 1, "only the affected row's own limit remains");
  snapshot.sourceChanges.files[0].limits = [{ code: "source_alignment_limit", reason: "Source alignment budget exceeded.", omitted: null }]; env.renderDetail(snapshot);
  assert.doesNotMatch(env.elements.results.textContent, /Source alignment budget exceeded/);
});

test("input details list their includes and the comparison reports unavailable file text", () => {
  const env = webview(), snapshot = parseCurrent(response());
  env.render({ ...snapshot, executedIncludes: { before: ["policy/premium.inc"], after: ["baseline/premium.inc"] } });
  assert.deepEqual(env.elements.models.querySelectorAll(".executed-includes").map(list => list.textContent), ["policy/premium.inc", "baseline/premium.inc"]);
  assert.equal(env.elements.limitsStatus.hidden, true);
  snapshot.summary.issues = [{ effect: "captured_text", code: "captured_sources_required", reason: "Source changes require captured roots and executed includes." }];
  env.render(snapshot);
  assert.equal(env.elements.limitsStatus.hidden, false);
  assert.equal(env.elements.limitsStatus.textContent, "File text is unavailable.");
});

// A normal source boundary is not an output limit; omitted rows make counts partial.
test("comparison output limits identify omitted detail and qualify the count", () => {
  const env = webview(), snapshot = parseCurrent(response());
  env.render(snapshot);
  assert.equal(env.elements.limitsStatus.hidden, true);
  snapshot.summary.semantic_rows = null;
  snapshot.summary.issues = [{ effect: "model_rows", code: "serialized_output_limit", omitted: 3 }, { effect: "references", code: "reference_limit", omitted: 2 }];
  env.render(snapshot);
  assert.equal(env.elements.counts.textContent, "1 change shown");
  assert.match(env.elements.limitsStatus.textContent, /3 changes omitted.*equation references were omitted/);
  env.render({ ...snapshot, rows: [] });
  assert.match(env.elements.status.textContent, /No model changes shown/);
});

// Guards unknown omitted-hunk counts hiding a source detail limit.
test("hunk omissions do not hide exact captured text outcomes or model counts", () => {
  for (const code of ["source_materialization_limit", "source_alignment_limit"]) {
    const r = response(), file = r.diff.source_changes.files[0];
    file.availability = "limit_exceeded"; file.hunks = []; file.omitted_hunks = null;
    file.limits = [{ code, reason: "File difference detail exceeded its work limit.", omitted: null, owner: "source_changes" }];
    r.diff.source_changes.availability = "partial";
    const env = webview(); env.render(parseCurrent(r));
    assert.equal(env.elements.counts.textContent, "1 change");
    assert.equal(env.elements.limitsStatus.hidden, true);
    assert.equal(env.elements.status.hidden, true);
  }
});

// A known hunk count and an unknown alignment limit can occur in separate files.
test("source limits report both known and unknown omissions", () => {
  const r = response(), file = r.diff.source_changes.files[0];
  file.availability = "limit_exceeded"; file.hunks = []; file.omitted_hunks = null;
  file.limits = [{ code: "source_alignment_limit", reason: "Alignment limit reached.", omitted: null, owner: "source_changes" }];
  const include = { pointer: "/source_changes/files/1", change: "added", correspondence: "unpaired", before: null,
    after: { input_id: "after", file_key: "file:///after/extra.inc", exact_text_available: true },
    availability: "partial", hunks: [], omitted_hunks: 2, limits: [] };
  r.sources.after[include.after.file_key] = "// extra include\n";
  r.diff.source_changes.files.push(include);
  const env = webview(); env.render(parseCurrent(r));
  const files = parseCurrent(r).sourceChanges.files;
  assert.equal(files[0].omitted_hunks, null);
  assert.equal(files[1].omitted_hunks, 2);
  assert.equal(env.elements.limitsStatus.hidden, true);
  assert.equal(env.elements.counts.textContent, "1 change");
});

// A family can reach its work limit before the engine emits any change rows.
test("family work limits prevent a complete-looking empty result", () => {
  const env = webview(), snapshot = parseCurrent(response());
  const family = { family: "policy", availability: "partial", fields: [], limits: [{
    code: "planner_objective_tree_materialization_limit", reason: "Expression work limit reached.", omitted: null, owner: "semantic_policy",
  }] };
  snapshot.coverage.families.push(family);
  snapshot.summary.semantic_rows = null;
  snapshot.summary.issues = [{ ...family.limits[0], effect: "model_rows", family: "policy" }];
  env.render(snapshot);
  assert.equal(env.elements.counts.textContent, "1 change shown");
  env.render({ ...snapshot, rows: [] });
  assert.match(env.elements.status.textContent, /^No model changes shown\./);
  assert.match(env.elements.limitsStatus.textContent, /Policy comparison is incomplete/);
  family.limits[0].code = "external_function_body_not_captured";
  snapshot.summary.semantic_rows = 0;
  snapshot.summary.issues = [];
  env.render({ ...snapshot, rows: [] });
  assert.match(env.elements.status.textContent, /^No model changes found\./);
  assert.equal(env.elements.limitsStatus.hidden, true);
});

test("pairing explanations appear only inside the affected change cards", () => {
  const env = webview(), snapshot = parseCurrent(uncertainEquations());
  const pairing = snapshot.rows[0].semantic.limits[0];
  const identifier = { ...pairing, code: "identifier_correspondence_unpaired", reason: "Some identifier uses have no proven correspondence." };
  const timing = { ...pairing, code: "timing_correspondence_limit", reason: "Timing correspondence exceeded the work budget." };
  const issues = [{ ...pairing, effect: "pairing" }, { ...identifier, effect: "detail" }, { ...timing, effect: "detail" }];
  snapshot.summary.issues = issues;
  snapshot.summary.semantic_rows = null;
  const unrelated = parseCurrent(response()).rows[0];
  unrelated.id = "prior"; unrelated.semantic.limits = [];
  env.renderDetail({ ...snapshot, rows: [...snapshot.rows, unrelated], choices: normalizeChoices({ group: "priors:Priors" }, defaults) });
  assert.equal(env.elements.limitsStatus.hidden, true);
  assert.equal(env.elements.counts.textContent, "5 changes shown");
  assert.equal(env.elements.results.querySelectorAll(".group-notes").length, 0);
  env.elements.results.querySelectorAll(".group-button").find(button => button.attributes["data-group"] === "equations:Equations").fire("click");
  env.openDetail();
  const notes = () => env.elements.results.querySelectorAll(".group-notes").map(note => note.textContent);
  assert.deepEqual(notes(), ["This equation could not be matched between Before and After."]);
  assert.equal(env.elements.limitsStatus.hidden, true);

  const paired = parseCurrent(response()).rows[0];
  paired.section = "equations"; paired.group = "Equations"; paired.semantic.family = "equations";
  paired.semantic.limits = [identifier];
  env.renderDetail({ ...snapshot, rows: [paired] });
  assert.deepEqual(notes(), ["Some symbol uses in this equation could not be matched between Before and After."]);
  paired.semantic.limits.push(timing);
  env.renderDetail({ ...snapshot, rows: [paired] });
  assert.deepEqual(notes(), ["This equation exceeded the limit for comparing leads and lags."]);
});

// Guards internal notes returning for details that the view does not display.
test("diff notes omit routine text comparison explanations", () => {
  const env = webview(), snapshot = parseCurrent(response());
  snapshot.rows[0].semantic.limits = ["statement_options_text_only", "matched_irf_expression_positions", "policy_options_context", "is_linear_retained_history"].map(code => ({ code, reason: "Internal correspondence and retained token mechanism.", omitted: null, owner: "semantic" }));
  snapshot.rows[0].semantic.expressions.push({ field: "statement_text", before: { text: "old;", runs: [{ text: "old;", role: "removed" }] }, after: { text: "new;", runs: [{ text: "new;", role: "added" }] }, availability: "complete", highlight_basis: "paired_expression", reason: null });
  env.renderDetail(snapshot);
  assert.equal(descendants(env.elements.results).some(element => element.className === "group-notes"), false);
  assert.match(env.elements.results.textContent, /new;/);
  snapshot.rows[0].semantic.expressions.pop(); env.renderDetail(snapshot);
  assert.equal(descendants(env.elements.results).find(element => element.className === "group-notes").textContent, "Some command options are not shown here. Use Text diff to review them.");
});

// Guards hidden expression limits warning about highlights that are visible and complete.
test("diff highlight notes follow visible expressions and combine repeated causes", () => {
  const env = webview(), snapshot = parseCurrent(response()), detail = snapshot.rows[0].semantic;
  detail.limits = [{ code: "occurrence_token_alignment_limit", reason: "Shared token alignment budget exceeded.", omitted: null, owner: "semantic" }];
  const expression = detail.expressions[0]; expression.availability = "limit_exceeded"; expression.highlight_basis = "none"; expression.reason = "Serialized detail budget exceeded.";
  for (const side of ["before", "after"]) expression[side].runs = [{ text: expression[side].text, role: "unchanged" }];
  detail.expressions.push({ field: "statement_text", before: { text: "old;", runs: [{ text: "old;", role: "removed" }] }, after: { text: "new;", runs: [{ text: "new;", role: "added" }] }, availability: "complete", highlight_basis: "paired_expression", reason: null });
  env.renderDetail(snapshot); assert.equal(descendants(env.elements.results).some(element => element.className === "group-notes"), false);
  detail.expressions.pop(); env.renderDetail(snapshot);
  const notes = descendants(env.elements.results).find(element => element.className === "group-notes");
  assert.equal(notes.textContent, "Mean: highlighting is partial.");
  assert.doesNotMatch(notes.textContent, /budget|token|Serialized/);
});

// Guards per-use omission counts being presented as missing equations, and raw future reasons leaking into the view.
test("diff calculation notes require a missing calculated value", () => {
  const env = webview(), snapshot = parseCurrent(response()), detail = snapshot.rows[0].semantic;
  detail.limits = [{ code: "prior_mean_evaluation_unavailable", reason: "The reader retains no expression tree for this slot.", omitted: null, owner: "semantic_priors" }];
  const field = { name: "prior.mean.value", label: "Prior mean: known value", before: { state: "present", value: { kind: "number", value: 0.8 } }, after: { state: "present", value: { kind: "number", value: 0.9 } }, changed: true, comparison_availability: "complete", numeric_difference: null };
  detail.fields.push(field); env.renderDetail(snapshot);
  assert.equal(descendants(env.elements.results).some(element => element.className === "group-notes"), false);
  field.before = { state: "unknown", value: null }; env.renderDetail(snapshot);
  assert.equal(descendants(env.elements.results).find(element => element.className === "group-notes").textContent, "Prior mean: Before value unavailable; expression retained.");
});

// Guards per-use omission counts being presented as missing equations, and raw future reasons leaking into the view.
test("diff notes keep useful missing-detail warnings and a plain fallback", () => {
  for (const omitted of [1, 12, 2_495]) {
    const env = webview(), snapshot = parseCurrent(response()), row = snapshot.rows[0];
    row.semantic.limits = [{ code: "references_partial", reason: "Direct local references were omitted by the comparison-wide reference limit.", omitted, owner: "semantic_equations" }];
    env.renderDetail(snapshot);
    assert.equal(descendants(env.elements.results).find(element => element.className === "group-notes").textContent, `Some equation references were omitted to limit the comparison size. ${omitted} omitted.`);
    row.semantic.limits.push({ code: "future_limit", reason: "Unknown retained producer correspondence.", omitted: 5, owner: "future" }); env.renderDetail(snapshot);
    assert.match(env.elements.results.textContent, /Some details could not be compared\. Use Text diff to review the files\./);
    assert.doesNotMatch(env.elements.results.textContent, /producer|correspondence/);
    env.elements.search.value = "not a matching name"; env.elements.search.fire("input");
    assert.equal(descendants(env.elements.results).some(element => element.className === "group-notes"), false);
  }
});

test("row limitations stay with each affected change", () => {
  const env = webview(), snapshot = parseCurrent(response()), original = snapshot.rows[0];
  const reason = "The written copy source is retained; inherited prior or optimizer values are not resolved.", message = "Copied prior and optimizer values are not compared.";
  original.semantic.limits = [{ code: "prior_copy_effective_unavailable", reason, owner: "semantic_priors", omitted: null }];
  const next = structuredClone(original); next.id = next.semantic.pointer = next.navigation.id = "/semantic/rows/1"; next.label = "other"; snapshot.rows.push(next);
  env.renderDetail(snapshot);
  const articles = descendants(env.elements.results).filter(element => element.tag === "article");
  assert.equal(articles.length, 2); assert.ok(articles.every(article => !article.textContent.includes(reason)));
  for (const index of [0, 1]) {
    env.openDetail(index);
    const current = descendants(env.elements.results).filter(element => element.tag === "article");
    assert.match(current[index].textContent, new RegExp(message.replace(/\./g, "\\.")));
    if (index === 0) assert.doesNotMatch(current[1].textContent, /Copied prior/);
    assert.doesNotMatch(current[index].textContent, /retained|inherited/);
  }
  next.semantic.limits = []; env.renderDetail(snapshot);
  assert.match(env.elements.results.textContent, /Copied prior/);
  env.openDetail(1);
  const current = descendants(env.elements.results).filter(element => element.tag === "article");
  assert.match(current[0].textContent, /Copied prior/);
  assert.doesNotMatch(current[1].textContent, /Copied prior/);
});

test("shock cards use captured statement text and omit its duplicate named attributes", () => {
  const env = webview(), snapshot = parseCurrent(response()), row = snapshot.rows[0];
  row.section = "shockSetup"; row.group = "Shock setup"; row.label = row.semantic.name = "e"; row.semantic.family = "shocks"; row.semantic.references = [];
  const before = "shocks;\nvar e; stderr 1;\nend;", after = "shocks(overwrite);\nvar e; stderr 2;\nend;";
  row.semantic.expressions = [{ field: "statement_text", before: { text: before, runs: [{ text: "shocks;\nvar e; stderr ", role: "unchanged" }, { text: "1", role: "removed" }, { text: ";\nend;", role: "unchanged" }] }, after: { text: after, runs: [{ text: "shocks", role: "unchanged" }, { text: "(overwrite)", role: "added" }, { text: ";\nvar e; stderr ", role: "unchanged" }, { text: "2", role: "added" }, { text: ";\nend;", role: "unchanged" }] }, highlight_basis: "paired_expression", availability: "complete", reason: null }];
  row.semantic.fields = ["form", "role", "target", "overwrite", "values"].map(name => ({ name, label: name, before: value("old " + name), after: value("new " + name), changed: true, comparison_availability: "complete", numeric_difference: null }));
  row.semantic.fields.push({ name: "status", label: "Status", before: value("active"), after: value("active"), changed: false, comparison_availability: "complete", numeric_difference: null });
  env.renderDetail(snapshot);
  const cards = descendants(env.elements.results).filter(element => element.className?.startsWith("side "));
  assert.match(cards[0].textContent, /var e; stderr 1;/); assert.match(cards[1].textContent, /shocks\(overwrite\);/);
  assert.equal(descendants(env.elements.results).filter(element => element.attributes["data-field"]).length, 0);
  assert.equal(descendants(cards[0]).find(element => element.className === "token removed").textContent, "1");
  assert.equal(descendants(cards[1]).filter(element => element.className === "token added").at(-1).textContent, "2");
  row.kind = row.semantic.change = "added"; row.before = row.semantic.before = null;
  row.semantic.expressions[0].before = null;
  row.semantic.expressions[0].after.runs = [{ text: after, role: "added" }]; env.renderDetail(snapshot);
  const highlights = descendants(env.elements.results).filter(element => element.className === "token added").map(element => element.textContent).join("");
  assert.equal(highlights, after, "a new shock block retains its boundary highlights");
  row.kind = row.semantic.change = "changed"; row.before = row.semantic.before = side("e");
  row.semantic.expressions[0].before = { text: before, runs: [{ text: before, role: "unchanged" }] };
  row.semantic.expressions[0].after = structuredClone(row.semantic.expressions[0].before); env.renderDetail(snapshot);
  assert.match(env.elements.results.textContent, /new values/, "equal written text cannot hide independently changed facts");
  row.semantic.expressions = []; env.renderDetail(snapshot);
  assert.match(env.elements.results.textContent, /old values/); assert.match(env.elements.results.textContent, /new values/);
});

test("removed commands show the statement without a redundant role or token heading", () => {
  const env = webview(), snapshot = parseCurrent(response()), row = snapshot.rows[0];
  row.section = "commands"; row.group = "Commands"; row.label = row.semantic.name = "steady"; row.kind = row.semantic.change = "removed";
  row.after = row.semantic.after = null; row.semantic.family = "commands"; row.semantic.references = [];
  row.semantic.expressions = [{ field: "statement_text", before: { text: "steady;", runs: [{ text: "steady;", role: "removed" }] }, after: null, highlight_basis: "paired_expression", availability: "complete", reason: null }];
  row.semantic.fields = [{ name: "role", label: "Role", before: value("command"), after: { state: "absent", value: null }, changed: true, comparison_availability: "complete", numeric_difference: null }];
  env.renderDetail(snapshot);
  assert.equal(descendants(env.elements.results).find(element => element.className === "expression").textContent, "steady;");
  assert.equal(descendants(env.elements.results).some(element => element.attributes["data-field"] === "role"), false);
  assert.equal(descendants(env.elements.results).some(element => element.className === "field-label"), false);
});

test("each command occurrence has one card with source links and no row summary", () => {
  const r = response(), base = r.diff.semantic.rows[0], target = r.navigation.rows[0];
  r.diff.semantic.references = []; r.diff.semantic.rows = []; r.navigation.rows = [];
  const integer = value => ({ state: "present", value: { kind: "integer", value } });
  const expressionSide = (prefix, changed, suffix, role) => ({ text: prefix + changed + suffix, runs: [{ text: prefix, role: "unchanged" }, { text: changed, role }, { text: suffix, role: "unchanged" }] });
  for (const [statement, change, field, before, after] of [["3:3", "changed", "irf", 12, 24], ["3:3", "changed", "symbols", "pi", "rate"], ["4:4", "changed", "irf", 8, 16], [":5", "added", "symbols", null, "y"], [":5", "added", "irf", null, 10]]) {
    const pointer = `/semantic/rows/${r.diff.semantic.rows.length}`, name = field === "irf" ? "stoch_simul IRF request" : "stoch_simul";
    const own = side(name); own.context.name = "stoch_simul";
    const family = field === "irf" ? "shocks" : "commands";
    const old = before === null ? { state: "absent", value: null } : field === "irf" ? integer(before) : value(before);
    const row = { ...base, pointer, name, family, change, statement_group: statement, before: before === null ? null : own, after: own, references: [], limits: [],
      fields: [{ name: field, label: field === "irf" ? "Irf" : "Symbols", before: old, after: field === "irf" ? integer(after) : value(after), changed: true, comparison_availability: "complete", numeric_difference: null }], expressions: [] };
    if (field === "symbols" && change === "changed") row.expressions.push({ field: "statement_text",
      before: expressionSide("stoch_simul(", "irf=12) y pi", ";", "removed"), after: expressionSide("stoch_simul(", "irf=24) y rate", ";", "added"),
      availability: "complete", highlight_basis: "paired_expression", reason: null });
    r.diff.semantic.rows.push(row);
    const nav = { ...structuredClone(target), id: pointer, name, family, before: before === null ? null : structuredClone(target.before) };
    for (const source of [nav.before, nav.after]) if (source) source.written_locations[0].range = { start: { line: 72, character: 0 }, end: { line: 72, character: 11 } };
    r.navigation.rows.push(nav);
  }
  const env = webview(); env.renderDetail(parseCurrent(r));
  const elements = selector => env.elements.results.querySelectorAll(selector);
  assert.deepEqual(elements(".row-label").map(row => row.textContent), ["stoch_simul", "stoch_simul", "stoch_simul"]);
  assert.equal(elements(".row-summary").length, 0);
  assert.match(env.elements.counts.textContent, /5 changes/);
  assert.deepEqual(elements(".expression").map(node => node.textContent), ["stoch_simul(irf=12) y pi;", "stoch_simul(irf=24) y rate;"]);
  assert.equal(elements(".field").length, 0);
  const links = elements(".source-link");
  assert.deepEqual(links.map(link => link.textContent), ["main.mod:73", "main.mod:73"]);
  links[1].fire("click"); assert.equal(env.posted.at(-1).rowId, r.diff.semantic.rows[1].pointer);

  const written = r.diff.semantic.rows[1].expressions[0];
  written.before = expressionSide("stoch_simul(irf=@{H}) y ", "pi", ";", "removed");
  written.after = expressionSide("stoch_simul(irf=@{H}) y ", "rate", ";", "added");
  env.renderDetail(parseCurrent(r));
  const irf = descendants(env.elements.results).filter(node => node.attributes["data-field"] === "irf");
  assert.deepEqual(irf.map(node => node.textContent), ["Irf12", "Irf24"], "an output-list edit must not hide the changed macro-driven IRF length");

  env.elements.search.value = "irf request"; env.elements.search.fire("input");
  assert.equal(elements(".change-item").length, 3);
  assert.equal(elements(".change-row")[0].attributes["aria-expanded"], "true");
  assert.equal(elements(".expression").length, 2);
  env.openDetail(1); env.openDetail(2);
  assert.match(elements(".change-item")[1].textContent, /Irf8.*Irf16/);
  assert.match(elements(".change-item")[2].textContent, /Not present/);
  assert.deepEqual(elements(".change-item")[2].querySelectorAll(".field").map(node => node.textContent), ["Symbolsy", "Irf10"]);
});

// Guards macro-driven values disappearing behind unchanged written context.
// The fallback also has to work when no complete written range was captured.
test("instruction cards retain changed facts behind identical or unavailable written text", () => {
  for (const family of ["commands", "operations", "ms_sbvar"]) for (const captured of [true, false]) {
    const r = response(), row = r.diff.semantic.rows[0];
    row.family = r.navigation.rows[0].family = family; row.references = []; r.diff.semantic.references = []; r.navigation.rows.pop();
    const written = "stoch_simul(order=@{n});", before = "stoch_simul(order = 1) ;", after = "stoch_simul(order = 2) ;";
    row.fields = [{ name: "statement_tokens", label: "Statement", before: value(before), after: value(after), changed: true, comparison_availability: "complete", numeric_difference: null }];
    row.expressions = [{ field: "statement_tokens", before: { text: before, runs: [{ text: before, role: "removed" }] }, after: { text: after, runs: [{ text: after, role: "added" }] }, highlight_basis: "paired_expression", availability: "complete", reason: null }];
    if (captured) row.expressions.push({ field: "statement_text", before: { text: written, runs: [{ text: written, role: "unchanged" }] }, after: { text: written, runs: [{ text: written, role: "unchanged" }] }, highlight_basis: "none", availability: "complete", reason: null });
    const env = webview(); env.renderDetail(parseCurrent(r));
    const cards = descendants(env.elements.results).filter(element => element.className?.startsWith("side "));
    assert.match(cards[0].textContent, /order = 1/); assert.match(cards[1].textContent, /order = 2/);
    assert.equal(cards[0].textContent.split(before).length - 1, 1);
    assert.equal(cards[1].textContent.split(after).length - 1, 1);
    if (captured) assert.ok(cards.every(card => card.textContent.includes(written)));
    assert.ok(descendants(cards[0]).some(element => element.className === "token removed"));
    assert.ok(descendants(cards[1]).some(element => element.className === "token added"));
  }
});

// Guards lost block-boundary highlights when the complete block is added or removed.
test("new and removed blocks retain the engine's opener and closer highlights", () => {
  for (const [block, body, family] of [
    ["estimated_params", "a, beta_pdf, 0.6, 0.1;", "priors"],
    ["steady_state_model", "y = 0;", "steady_state"],
    ["shocks", "var e; stderr 0.02;", "shocks"],
    ["matched_irfs", "var y; varexo e; periods 1; values 0.02;", "moments"],
    ["matched_irfs_weights", "y(1), e, c(2), e, 0.75;", "moments"],
  ]) for (const [kind, activeSide] of [["added", "after"], ["removed", "before"]]) {
    const env = webview(), snapshot = parseCurrent(response()), row = snapshot.rows[0];
    const text = block + ";\n" + body + "\nend;";
    row.kind = row.semantic.change = kind; row.semantic.references = []; row.semantic.fields = [];
    row.semantic.family = family;
    row.before = row.semantic.before = null; row.after = row.semantic.after = null;
    row[activeSide] = row.semantic[activeSide] = side("a");
    row.semantic[activeSide].context = { ...row.semantic[activeSide].context, kind: "block", name: block };
    row.semantic.expressions = [{ field: "statement_text", before: null, after: null, [activeSide]: { text, runs: [{ text, role: kind }] }, highlight_basis: "paired_expression", availability: "complete", reason: null }];
    env.renderDetail(snapshot);
    const highlights = descendants(env.elements.results).filter(element => element.className === "token " + kind).map(element => element.textContent).join("");
    assert.equal(highlights, text);
  }
});

// Guards an added child with no Before card or other changed rows in its shared parent.
test("an added prior in an existing block retains plain engine boundary runs", () => {
  const env = webview(), snapshot = parseCurrent(response()), row = snapshot.rows[0];
  const header = "estimated_params;\n", body = "a, beta_pdf, 0.6, 0.1;", footer = "\nend;";
  row.kind = row.semantic.change = "added"; row.semantic.references = []; row.semantic.fields = [];
  row.before = row.semantic.before = null;
  row.semantic.expressions = [{ field: "statement_text", before: null, after: { text: header + body + footer, runs: [{ text: header, role: "unchanged" }, { text: body, role: "added" }, { text: footer, role: "unchanged" }] }, highlight_basis: "paired_expression", availability: "complete", reason: null }];
  env.renderDetail(snapshot);
  assert.equal(descendants(env.elements.results).filter(element => element.className === "token added").map(element => element.textContent).join(""), body);
});

test("change cards omit comments across runs and retain code highlights and source actions", () => {
  // Guards the PAC screenshot regression: plain comments must also disappear from displayed code.
  const env = webview(), snapshot = parseCurrent(response()), row = snapshot.rows[0];
  const prefix = "pac_target_info(pm);\n\n  target zstar; // hidden target note\n  auxname_target_nonstationary ";
  const suffix = "; /* hidden auxiliary note */\n\n  // hidden component description\n  component y; // hidden inline note\n  kind ll;\nend;";
  row.semantic.family = "semi_structural"; row.semantic.fields = []; row.semantic.references = [];
  row.semantic.expressions = [{ field: "statement_text", before: { text: prefix + "vns" + suffix, runs: [{ text: prefix.slice(0, prefix.indexOf("//") + 1), role: "unchanged" }, { text: prefix.slice(prefix.indexOf("//") + 1), role: "unchanged" }, { text: "vns", role: "removed" }, { text: suffix, role: "unchanged" }] }, after: { text: prefix + "zstar_trend" + suffix, runs: [{ text: prefix, role: "unchanged" }, { text: "zstar_trend", role: "added" }, { text: suffix, role: "unchanged" }] }, highlight_basis: "paired_expression", availability: "complete", reason: null }];
  const original = structuredClone(row.semantic.expressions);
  env.renderDetail({ ...snapshot, rows: [row] });
  const code = descendants(env.elements.results).filter(element => element.className === "expression");
  assert.equal(code.length, 2);
  for (const block of code) {
    assert.doesNotMatch(block.textContent, /hidden|\/\/|\/\*/);
    assert.match(block.textContent, /target zstar;/);
    assert.match(block.textContent, /component y;/);
    assert.ok(descendants(block).filter(element => element.className === "code-line").every(line => line.textContent.trim()));
  }
  assert.equal(descendants(code[0]).filter(element => element.className === "token removed").map(element => element.textContent).join(""), "vns");
  assert.equal(descendants(code[1]).filter(element => element.className === "token added").map(element => element.textContent).join(""), "zstar_trend");
  const button = descendants(env.elements.results).find(element => element.attributes["aria-label"] === "Open After source");
  button.fire("click"); assert.equal(env.posted.at(-1).rowId, row.id); assert.equal(env.posted.at(-1).side, "after");
  assert.ok(button.textContent.endsWith(":" + (row.navigation.after.written_locations[0].range.start.line + 1)));
  assert.deepEqual(row.semantic.expressions, original);
});

test("comment boundaries and transpose survive every split of a highlighted statement", () => {
  // A comment marker split across token runs used to leak into Changes.
  // Preserve literal markers, transpose and the exact changed text.
  const env = webview(), snapshot = parseCurrent(response()), row = snapshot.rows[0];
  row.semantic.family = "commands"; row.semantic.fields = []; row.semantic.references = [];
  for (const value of ["'https://example/%file'", '"/*value*/"', "old'"]) {
    for (const comment of ["% hidden", "// hidden", "/* hidden */"]) {
      const prefix = "a=" + value + "; " + comment + "\n";
      const text = prefix + "b=2;";
      for (let split = 1; split < prefix.length; split++) {
        const runs = [prefix.slice(0, split), prefix.slice(split)].map(text => ({ text, role: "unchanged" }));
        runs.push({ text: "b=2;", role: "added" });
        row.semantic.expressions = [{ field: "statement_text", before: null, after: { text, runs },
          highlight_basis: "paired_expression", availability: "complete", reason: null }];
        env.renderDetail({ ...snapshot, rows: [row] });
        const code = descendants(env.elements.results).find(element => element.className === "expression");
        assert.equal(code.textContent, "a=" + value + ";\nb=2;", text + " split at " + split);
        assert.equal(descendants(code).filter(element => element.className === "token added").map(t => t.textContent).join(""), "b=2;");
      }
    }
  }
});

test("displayed code removes MATLAB comments but keeps strings, transpose and separated names", () => {
  // Guards deleting quoted comment markers or joining identifiers while removing a comment.
  for (const [text, expected] of [
    ["helper='https://literal/%value'; % hidden\nnext=1;", "helper='https://literal/%value';\nnext=1;"],
    ["helper=\"/*literal*/ // literal\"; /* hidden */\nnext=1;", "helper=\"/*literal*/ // literal\";\nnext=1;"],
    ["value=old'; % hidden\nnext=2;", "value=old';\nnext=2;"],
    ["%{\n% hidden\n%{\n% hidden nested\n%}\n%}\nnext=2;", "next=2;"],
    ["next=1 ... hidden\n+2;", "next=1 ...\n+2;"],
    ["var left/* hidden */right;", "var left right;"],
    ["var y(long_name='a\n%literal // literal'); // hidden", "var y(long_name='a\n%literal // literal');"],
    ["@#define s=\"a\r\n//literal\" // hidden", "@#define s=\"a\r\n//literal\""],
    ["var y(long_name='a  \n\n%literal'); /* hidden */", "var y(long_name='a  \n\n%literal');"],
    ["model_replace('law');\n%{\ny=2;\n%}\nend;", "model_replace('law');\ny=2;\nend;"],
  ]) {
    const env = webview(), snapshot = parseCurrent(response()), row = snapshot.rows[0];
    row.semantic.family = "commands"; row.semantic.fields = []; row.semantic.references = [];
    row.semantic.expressions = [{ field: "statement_text", before: null, after: { text, runs: [{ text, role: "added" }] }, highlight_basis: "paired_expression", availability: "complete", reason: null }];
    env.renderDetail({ ...snapshot, rows: [row] });
    assert.equal(descendants(env.elements.results).find(element => element.className === "expression").textContent, expected);
  }
});

test("operation cards prefer captured instructions and retain fallback values", () => {
  const r = response(), row = r.diff.semantic.rows[0], source = "model_replace( 'Consumption' );\n  [name='Consumption'] c = 0.8*y;\nend;";
  Object.assign(row, { family: "operations", change: "added", name: "model_replace", before: null, after: side("model_replace"), references: [], limits: [] });
  row.fields = [
    { name: "role", label: "Role", before: { state: "absent", value: null }, after: value("equation_surgery"), changed: true, comparison_availability: "complete", numeric_difference: null },
    { name: "removed_equations", label: "Removed equations", before: { state: "absent", value: null }, after: { state: "present", value: { kind: "list", value: [{ kind: "record", value: { expression: { kind: "text", value: "c = y" }, dynamic_tag: { kind: "boolean", value: false } } }] } }, changed: true, comparison_availability: "complete", numeric_difference: null },
  ];
  row.expressions = [{ field: "statement_text", before: null, after: { text: source, runs: [{ text: source, role: "added" }] }, highlight_basis: "paired_expression", availability: "complete", reason: null }];
  Object.assign(r.navigation.rows[0], { family: "operations", name: row.name, before: null }); r.navigation.rows.pop(); r.diff.semantic.references = [];
  r.sources.after[roots.after] = source;
  const snapshot = parseCurrent(r), env = webview(); env.renderDetail(snapshot);
  assert.equal(descendants(env.elements.results).find(element => element.className === "expression").textContent, source);
  assert.doesNotMatch(env.elements.results.textContent, /Removed equations|Dynamic tag|equation_surgery/);
  snapshot.rows[0].semantic.expressions = []; env.renderDetail(snapshot);
  assert.match(env.elements.results.textContent, /The file text for this instruction is unavailable.*Text diff/);
  assert.match(env.elements.results.textContent, /Removed equations/);
  assert.match(env.elements.results.textContent, /c = y/);
  assert.doesNotMatch(env.elements.results.textContent, /equation_surgery/);
});

test("MS-SBVAR cards render written path context with only replaced numbers highlighted", () => {
  const r = response(), row = r.diff.semantic.rows[0], prefix = "conditional_forecast_paths;\nvar y;\nperiods 1 2 3;\nvalues ", suffix = " 0.25 0.1;\nend;";
  row.family = r.navigation.rows[0].family = "ms_sbvar";
  row.references = []; r.diff.semantic.references = []; r.navigation.rows.pop();
  row.expressions = [{ field: "statement_text", before: { text: prefix + "0.1" + suffix, runs: [{ text: prefix, role: "unchanged" }, { text: "0.1", role: "removed" }, { text: suffix, role: "unchanged" }] }, after: { text: prefix + "0.2" + suffix, runs: [{ text: prefix, role: "unchanged" }, { text: "0.2", role: "added" }, { text: suffix, role: "unchanged" }] }, highlight_basis: "paired_expression", availability: "complete", reason: null }];
  const env = webview(); env.renderDetail(parseCurrent(r));
  assert.deepEqual(descendants(env.elements.results).filter(element => element.className === "token added").map(element => element.textContent), ["0.2"]);
  assert.deepEqual(descendants(env.elements.results).filter(element => element.className === "expression").map(element => element.textContent), [prefix + "0.1" + suffix, prefix + "0.2" + suffix]);
  assert.equal(descendants(env.elements.results).some(element => element.attributes["data-field"]), false);
});

// Guards duplicate RHS/record rendering and whole-assignment highlights in state cards.
test("state cards show paired written assignments with only changed tokens", () => {
  const r = response(), row = r.diff.semantic.rows[0], prefix = "histval;\ny(0) = ", suffix = ";\nend;";
  row.family = r.navigation.rows[0].family = "steady_state"; row.references = []; r.diff.semantic.references = []; r.navigation.rows.pop();
  row.expressions.push({ field: "statement_text", before: { text: prefix + "0.1" + suffix, runs: [{ text: prefix, role: "unchanged" }, { text: "0.1", role: "removed" }, { text: suffix, role: "unchanged" }] }, after: { text: prefix + "0.2" + suffix, runs: [{ text: prefix, role: "unchanged" }, { text: "0.2", role: "added" }, { text: suffix, role: "unchanged" }] }, highlight_basis: "paired_expression", availability: "complete", reason: null });
  const env = webview(); env.renderDetail(parseCurrent(r));
  assert.deepEqual(descendants(env.elements.results).filter(element => element.className === "expression").map(element => element.textContent), [prefix + "0.1" + suffix, prefix + "0.2" + suffix]);
  assert.deepEqual(descendants(env.elements.results).filter(element => element.className === "token added").map(element => element.textContent), ["0.2"]);
  assert.equal(descendants(env.elements.results).some(element => element.attributes["data-field"]), false);
});

// Guards fragmented history cards and loss of per-period filters when combining written context.
test("grouped history periods link each side to the first visible assignment", () => {
  const snapshot = parseCurrent(response()), base = snapshot.rows[0];
  snapshot.rows = [[0, "0.1", "0.2"], [-1, "0.05", "-0.05"]].map(([lag, before, after], index) => {
    const row = structuredClone(base), prefix = `histval;\ny(${lag}) = `, suffix = ";\nend;";
    row.id = row.navigation.id = "/semantic/rows/" + index;
    row.section = "steadyState"; row.group = "State"; row.label = row.semantic.name = `y(${lag})`;
    row.semantic.family = "steady_state"; row.semantic.references = [];
    for (const side of ["before", "after"]) {
      row.semantic[side].context.name = "histval";
      row.navigation[side].written_locations[0].range.start.line = index + 2;
      row.navigation[side].written_locations[0].range.end.line = index + 2;
    }
    const period = { state: "present", value: { kind: "integer", value: lag } };
    row.semantic.fields = [
      { name: "target", label: "Historical target", before: value("y"), after: value("y"), changed: false, comparison_availability: "complete", numeric_difference: null },
      { name: "lag", label: "Written history period", before: period, after: period, changed: false, comparison_availability: "complete", numeric_difference: null },
    ];
    row.semantic.expressions = [{ field: "statement_text", before: { text: prefix + before + suffix, runs: [{ text: prefix, role: "unchanged" }, { text: before, role: "removed" }, { text: suffix, role: "unchanged" }] }, after: { text: prefix + after + suffix, runs: [{ text: prefix, role: "unchanged" }, { text: after, role: "added" }, { text: suffix, role: "unchanged" }] }, highlight_basis: "paired_expression", availability: "complete", reason: null }];
    return row;
  });
  const env = webview(); env.renderDetail(snapshot);
  assert.equal(descendants(env.elements.results).filter(element => element.tag === "article").length, 1);
  assert.deepEqual(descendants(env.elements.results).filter(element => element.className === "expression").map(element => element.textContent), ["histval;\ny(0) = 0.1;\ny(-1) = 0.05;\nend;", "histval;\ny(0) = 0.2;\ny(-1) = -0.05;\nend;"]);
  assert.match(env.elements.counts.textContent, /2 changes/);
  const assertSourceLinks = (row, label) => {
    const links = env.elements.results.querySelectorAll(".source-link");
    assert.deepEqual(links.map(link => link.textContent), [label, label]);
    for (const [index, side] of ["before", "after"].entries()) {
      links[index].fire("click");
      const { type, rowId, side: openedSide } = env.posted.at(-1);
      assert.deepEqual({ type, rowId, side: openedSide }, { type: "openSource", rowId: row.id, side });
    }
  };
  assertSourceLinks(snapshot.rows[0], "main.mod:3");
  env.elements.search.value = "y(-1)"; env.elements.search.fire("input");
  assert.doesNotMatch(env.elements.results.textContent, /y\(0\)/);
  assert.match(env.elements.counts.textContent, /1 of 2 changes/);
  env.openDetail();
  assertSourceLinks(snapshot.rows[1], "main.mod:4");
  const separate = structuredClone(snapshot);
  for (const side of ["before", "after"]) separate.rows[1].semantic[side].context.execution_order++;
  const separateEnv = webview(); separateEnv.render(separate);
  assert.equal(descendants(separateEnv.elements.results).filter(element => element.tag === "article").length, 2, "different accepted blocks must remain separate");
});

test("unchanged named shock-group headings stay plain across added and removed members", () => {
  const snapshot = parseCurrent(response()), base = snapshot.rows[0];
  const header = "shock_groups(name=drivers);\n", footer = "\nend;";
  snapshot.rows = [["removed", "before", "demand = eps_demand;"], ["added", "after", "joint = eps_demand eps_supply;"]].map(([kind, side, body], index) => {
    const row = structuredClone(base); row.id += index; row.kind = kind; row.before = side === "before" ? "demand" : null; row.after = side === "after" ? "joint" : null;
    row.semantic.family = "shocks"; row.semantic.change = kind; row.semantic[side === "before" ? "after" : "before"] = null; row.semantic.fields = []; row.semantic.references = [];
    const text = header + body + footer;
    row.semantic.expressions = [{ field: "statement_text", before: null, after: null, [side]: { text, runs: [{ text: header, role: "unchanged" }, { text: body, role: kind }, { text: footer, role: "unchanged" }] }, highlight_basis: "paired_expression", availability: "complete", reason: null }];
    return row;
  });
  const env = webview(); env.renderDetail(snapshot);
  const highlighted = descendants(env.elements.results).filter(element => ["token added", "token removed"].includes(element.className)).map(element => element.textContent).join("");
  assert.doesNotMatch(highlighted, /shock_groups|name=drivers/);
  assert.match(highlighted, /demand = eps_demand/);
  env.openDetail(1);
  const added = descendants(env.elements.results).filter(element => element.className === "token added").map(element => element.textContent).join("");
  assert.doesNotMatch(added, /shock_groups|name=drivers/); assert.match(added, /joint = eps_demand eps_supply/);
});

test("an added local definition highlights its whole instruction", () => {
  const env = webview(), snapshot = parseCurrent(response()), row = snapshot.rows[0];
  row.section = "equations"; row.group = "Model-local variables"; row.kind = row.semantic.change = "added";
  row.before = row.semantic.before = null; row.after = "xdddd"; row.semantic.after = side("xdddd"); row.semantic.family = "symbols"; row.semantic.references = [];
  row.semantic.fields = [{ name: "role", label: "Role", before: { state: "absent", value: null }, after: value("model_local_definition"), changed: true, comparison_availability: "complete", numeric_difference: null }];
  row.semantic.expressions = [{ field: "expression", before: null, after: { text: "yf", runs: [{ text: "yf", role: "added" }] }, highlight_basis: "paired_expression", availability: "complete", reason: null }];
  env.renderDetail(snapshot);
  assert.equal(descendants(env.elements.results).filter(element => element.className === "token added").map(element => element.textContent).join(""), "# xdddd = yf;");
});

test("filters can hide all rows, retired selection cannot hide rows and stale actions remain disabled", () => {
  const env = webview(); env.renderDetail(); env.elements.search.value = "nothing"; env.elements.search.fire("input");
  assert.match(env.elements.results.textContent, /No changes match/);
  env.renderDetail({ status: "stale" });
  const actions = descendants(env.elements.results).filter(element => element.tag === "button" && element.attributes["aria-label"]?.startsWith("Open"));
  assert.ok(actions.length); assert.ok(actions.every(button => button.disabled));
  env.renderDetail({ capture: "capture2", choices: normalizeChoices({ capture: "capture1", selected: "/old", presentation: "focusedReview" }, defaults) });
  assert.equal(descendants(env.elements.results).filter(element => element.tag === "article").length, 1);
  assert.equal(Object.hasOwn(env.states.at(-1).choices, "selected"), false);
});
test("source-only changes lead to native text diff, text cannot inject DOM or source actions", () => {
  const env = webview(), snapshot = parseCurrent(response());
  env.render({ rows: [], rootText: "matching" });
  assert.equal(env.elements.status.textContent, "No model changes found.");
  env.render({ rows: [], rootText: "changed" });
  assert.equal(env.elements.status.textContent, "No model changes found. Open Text diff to review file edits.");
  snapshot.rows[0].label = "<img src=x onerror=bad()>"; snapshot.rows[0].semantic.fields[0].after.value.value = "command:bad";
  env.renderDetail(snapshot); assert.match(env.elements.results.textContent, /<img/);
  assert.equal(descendants(env.elements.results).some(e => e.tag === "img" || e.tag === "a"), false);
});
test("field limits do not mark budget-unavailable values as added or removed", () => {
  const env = webview(), snapshot = parseCurrent(response());
  const field = snapshot.rows[0].semantic.fields[0]; field.changed = false; field.comparison_availability = "limit_exceeded";
  snapshot.rows[0].semantic.expressions = [];
  env.renderDetail(snapshot); assert.match(env.elements.results.textContent, /This value could not be compared/);
  assert.equal(descendants(env.elements.results).some(e => e.className === "token added" || e.className === "token removed"), false);
});
test("reference actions and single-file captured diffs use exact retained text and stale guards", async t => {
  const { host, service, vscode } = createHost(); host.install(); t.after(() => host.registration.dispose());
  host.baselineValue = "HEAD";
  host.capture = (resource, cancel, history) => {
    const result = captured(resource, history, host, service.currentInstance), row = result.snapshot.rows[0];
    result.snapshot.references = [{ pointer: "/semantic/references/0", side: "after", navigation: { ...row.navigation, id: "/semantic/references/0" } }];
    const before = result.inputs.before.root_file, after = result.inputs.after.root_file;
    result.snapshot.sourceChanges = { files: [{ pointer: "/source_changes/files/0", change: "changed", correspondence: "selected_roots", before: { input_id: "before", file_key: before, exact_text_available: true }, after: { input_id: "after", file_key: after, exact_text_available: true } }] };
    return result;
  };
  await host.open();
  const initialPickCount = host.picks.length;
  host.message({ type: "openReference", token: host.last().token, pointer: "/semantic/references/0", side: "after" }); await flush();
  assert.equal(host.shown.length, 1);
  host.invoke("comparisonTextDiff"); await flush();
  const diff = host.calls.findLast(call => call.id === "vscode.diff"); assert.ok(diff);
  assert.equal(diff.args[2], "main.mod (Working Tree)");
  assert.equal(host.picks.length, initialPickCount, "one exact changed file opens without an additional picker");
  assert.equal(diff.args[0].scheme, "dygnosis-history"); assert.equal(diff.args[1].scheme, "dygnosis-captured");
  assert.equal((await vscode.workspace.openTextDocument(diff.args[1])).getText(), host.panels[0].document.result.texts.after[host.panels[0].document.result.inputs.after.root_file]);
  assert.equal(host.calls.filter(call => call.id === "vscode.diff").length, 1);
  const count = host.calls.filter(call => call.id === "vscode.diff").length;
  host.changed.fire({ reason: "lifecycle" }); host.invoke("comparisonTextDiff"); await flush();
  assert.equal(host.calls.filter(call => call.id === "vscode.diff").length, count);
});

test("a captured-file picker cannot open an old capture after refresh or engine restart", async t => {
  for (const invalidation of ["lifecycle", "refresh"]) {
    const { host, service } = createHost(); host.install(); t.after(() => host.registration.dispose());
    host.capture = (resource, cancel, history) => {
      const result = captured(resource, history, host, service.currentInstance);
      result.snapshot.sourceChanges = { files: [result.inputs.after.file_keys[0], result.inputs.after.file_keys[1]].map((file_key, index) => ({ pointer: `/source_changes/files/${index}`, change: "added", correspondence: "unpaired", after: { input_id: "after", file_key, exact_text_available: true } })) };
      return result;
    };
    await host.open(); const pending = deferred(); let selected;
    host.pick = items => { selected = items[0]; return pending.promise; };
    host.invoke("comparisonTextDiff"); await flush(); assert.ok(selected);
    if (invalidation === "refresh") host.invoke("refreshComparison"); else host.changed.fire({ reason: "lifecycle" });
    await flush(); pending.resolve(selected); await flush();
    assert.equal(host.calls.some(call => call.id === "vscode.diff"), false, invalidation);
  }
});

test("captured-file revalidation marks changed Working inputs stale before showing a picker", async t => {
  const { host, service } = createHost(); host.install(); t.after(() => host.registration.dispose());
  host.capture = (resource, cancel, history) => {
    const result = captured(resource, history, host, service.currentInstance);
    result.snapshot.sourceChanges = { files: [{ pointer: "/source_changes/files/0", change: "added", after: { file_key: result.inputs.after.root_file, exact_text_available: true } }] };
    return result;
  };
  await host.open(); const picks = host.picks.length; host.validate = () => undefined;
  host.invoke("comparisonTextDiff"); await flush();
  assert.equal(host.last().status, "stale"); assert.equal(host.picks.length, picks);
  assert.equal(host.calls.some(call => call.id === "vscode.diff"), false);
});

test("unavailable captured text has a picker reason and cannot open a partial text diff", async t => {
  const { host, service } = createHost(); host.install(); t.after(() => host.registration.dispose());
  host.capture = (resource, cancel, history) => {
    const result = captured(resource, history, host, service.currentInstance);
    result.snapshot.sourceChanges = { files: [{ pointer: "/source_changes/files/0", change: "added", after: { file_key: result.inputs.after.root_file, exact_text_available: false } }] };
    return result;
  };
  await host.open(); host.invoke("comparisonTextDiff"); await flush();
  assert.match(host.picks.at(-1).items[0].description, /unavailable.*complete captured text/i);
  assert.match(host.logs.at(-1), /complete captured text is unavailable/);
  assert.equal(host.calls.some(call => call.id === "vscode.diff"), false);
});

// Display runs are accepted independently from exact runs; wrong-side roles fail.
test("readable equation runs retain exact text and reject wrong-side roles", () => {
  const r = fixture(), expression = r.semantic.rows[0].expressions[0];
  expression.after.display_runs = [{ text: " = ", role: "unchanged" }, { text: "0.9", role: "added" }];
  const parsed = parseSemantic(r, { before: null, after: null }, registry);
  assert.equal(parsed.semantic.rows[0].expressions[0].after.text, "0.9");
  assert.equal(parsed.semantic.rows[0].expressions[0].after.display_runs[0].text, " = ");
  expression.after.display_runs[1].role = "removed";
  assert.throws(() => parseSemantic(r, { before: null, after: null }, registry), /unsupported comparison/);
});

// Equation cards use readable runs while exact source text remains intact.
test("equation excerpts and panels use display runs", () => {
  const r = uncertainEquations(), side = r.diff.semantic.rows[2].expressions[0].after;
  side.text = "k=y+1"; side.runs = [{ text: "k=y+", role: "unchanged" }, { text: "1", role: "added" }];
  side.display_runs = [{ text: "k = y + ", role: "unchanged" }, { text: "1", role: "added" }];
  const parsed = parseCurrent(r), env = webview(); env.render(parsed);
  assert.ok(descendants(env.elements.results).some(node => node.className === "row-summary" && node.textContent.includes("k = y + 1")));
  env.elements.results.querySelectorAll(".change-row")[2].fire("click");
  assert.ok(descendants(env.elements.results).some(node => node.className?.includes("expression") && node.textContent.includes("k = y + 1")));
  assert.equal(parsed.rows[2].semantic.expressions[0].after.text, "k=y+1");
});
