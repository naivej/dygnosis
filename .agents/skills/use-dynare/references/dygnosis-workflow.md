# Dygnosis workflow

Read this for MCP tool choice, source inputs, result coverage and proposed edits.
If the tools are unavailable, use `dygnosis-setup.md` first. Runtime tool schemas
own exact arguments. The server uses tool contract 3.

## Choose the task

| Need | Tool |
|---|---|
| Check one model, several roots or saved folders | `dynare_diagnose` |
| Understand a model, includes and companion files | `dynare_model_info` |
| Inspect one name and its accepted uses | `dynare_symbol_info` |
| Find equations, timing and source locations | `dynare_equations` |
| Read expanded text and written origins | `dynare_expand` |
| Look up commands, blocks, options, functions, operators or macros | `dynare_syntax` |
| Find a diagnostic code or read its correction guidance | `dynare_diagnostic_info` |
| Discover source actions or propose proven diagnostic fixes | `dynare_actions` |
| Rename one binding | `dynare_rename` |
| Format source | `dynare_format` |
| Produce an equation fragment with required context | `dynare_extract` |
| Compare model versions and captured source | `dynare_compare_models` |

A known unique name selects Symbol Info, Equations or Rename directly. Use
Symbol Info first when the task needs its definition or uses. Ambiguous names
return binding candidates; use their typed selector and original revision.

## Look up syntax and diagnostics

Use `context` for where a form can be written. Use `parent` for the command
or construct that owns it.

```jsonl
{"name":"pac_model"}
{"name":"diff","context":"model_expression"}
{"name":"irf","kind":"option","parent":"stoch_simul"}
{"parent":"estimation","option":"mode_compute","name":"4"}
{"parent":"estimation","slot":"optim.NumgradAlgorithm","name":"2"}
```

Use `parent` and `kind: "option"` to list option names. For value lookups,
use `option` for a command option or `slot` for a position such as a nested
setting or equation tag. Use the exact case for a slot path. Omit `name` to
list choices, or give the value as a string to select one. Check the returned
applicability conditions, open rules and coverage gaps. A nested query can
return rules in `slot_domains` even when `forms` is empty.

Diagnostic Info accepts an exact `code` for its explanation or search filters
for summaries. Its `shared`, `added` and `skipped` classifications describe
relation to official Dynare, not problems fired on a model.

## Supply the model

Single-model requests use one explicit `source`:

- Text: `{"kind":"text","text":"..."}`. Unnamed text has no file identity.
- Map: `{"kind":"map","root":"main.mod","files":{"main.mod":"...","parts.inc":"..."}}`.
  The root and optional `owner_roots` must be exact supplied keys. `root_text`
  overlays the existing root, including with empty text. `include_dirs` adds
  virtual search folders.
- Disk: `{"kind":"disk","root":"C:/models/main.mod"}`. The root, owners and
  include folders are absolute paths on the MCP server host. It reads saved
  files and required dependencies; editor buffers are not inputs.

Maps read only supplied keys. Lookup normalizes slash direction and dot
segments and rejects colliding keys. Relative includes start in the root
model's folder at every depth, then use explicit include folders followed
by paths from earlier executed `@#includepath` directives. Supply all
required executed source. Unrelated `.mod` keys are not inferred as owners.

Model Info defaults to scalar counts and model kind. Select `sources` for
includes and companions, `structure` for timing lists and block flags, or
`declarations`, `assignments`, `model_locals`, `statements`, `blocks`, `includes`
or `scope` for detail. Relationships need map or disk identity. A listed MATLAB
companion is a location, not evidence that its code is correct.

For several roots, Diagnose takes `batch` instead of `source`:

```jsonl
{"batch":{"kind":"map","files":{"main.mod":"..."},"roots":["main.mod"]}}
{"batch":{"kind":"paths","paths":["C:/models/project"],"exclude_paths":["C:/models/project/archive"]}}
{"batch":{"kind":"sources","sources":[{"kind":"text","text":"..."},{"kind":"disk","root":"C:/models/other.mod"}]}}
```

Map roots are exact keys; a missing root remains a failed report. Saved path
discovery skips generated `+<model>` folders. Single and batch Diagnose share
`data.summary`, `data.roots`, `data.revision` and `data.root_revisions`. Read each
root's `ok`, `partial`, `failed` or `unfinished` status. Unnamed text has the
input identity `input:1`; it does not acquire an invented file path.

## Inspect source and configurations

Use this path for inactive code, macro inputs or alternative branches.

1. Query Model Info with `sections: ["analysis", "source_structure"]`. Add
   `file` to inspect a particular supplied or saved source. Read source coverage
   and the returned guarded directive targets before choosing an override.
2. Find written equations with Equations `view: "source"` or names with Symbol
   Info `view: "source"`. These are templates and source candidates. Their
   availability can be active, inactive, mixed or unknown; their source IDs
   cannot select effective expansion, extraction or Rename. A target on an
   inactive name use can find its written declaration through literal includes.
3. For explicit macro inputs, pass `analysis` on each model request, for example
   `{"defines":[{"name":"POLICY","expression":"1"}]}`. Inputs are ordered;
   later source definitions can replace them. Omit an absent input: false and
   zero are still defined for `@#ifdef`.
4. For a hypothetical definition or branch, use the returned target and source
   revision in an override. Runtime schemas give the supported operations.
   Requery after `ANALYSIS_TARGET_STALE`; select a current site instead of
   moving an old target to a similar line.
5. Run Diagnose and inspect effective Equations or Expand with the same choices.
   Read `inputs[].analysis`, completeness and override receipts. A not-reached
   override can leave a complete model while the requested preview is partial.

MCP choices belong to one request. They do not change the editor's selection;
omission selects Source. A name labels the choices and does not load a saved
preset. An override makes an **analysis preview**. It describes hypothetical
source and does not establish an equivalent official Dynare invocation.
Rename and diagnostic fixes are unavailable in a preview; inspect the stated
cause and use verified written edits when the task requires a source change.

To check several configurations, use Diagnose
`batch: {kind: "configured_sources", jobs: [{source, analysis}, ...]}`.
Repeated roots remain separate `job:1`, `job:2`, and later jobs. Read each
job's result and retain `root_revisions` by job identity for continuation.
Each job uses the finite job allowance. Other batch forms use Source and
reject shared `analysis`.

For a name query in source view, Symbol Info searches compatible written
declarations across the model's include routes, including inactive branches.
For example, use `{"view":"source","symbol":{"kind":"name","name":"rho"}}`.
Read each candidate's file, activity and coverage before editing. A written
target restricts candidates to compatible branches at that location.

## Select names and equations

Symbol Info, Equations and Rename share one typed `symbol` selector:

```jsonl
{"symbol":{"kind":"name","name":"rho"}}
{"symbol":{"kind":"target","file":"parts.inc","line":12,"column":3}}
{"symbol":{"kind":"binding","binding_id":"<returned identity>"},"expected_revision":"<original revision>"}
```

Default Symbol Info includes `data.binding` and bounded `data.references`.
Select `definition`, `metadata`, `assignments` or `references`; references-only
works directly. `include_declaration` defaults to true; `occurrences` adds
expanded uses. Effective references exclude comments, unrelated strings,
native MATLAB and inactive source.

Equation name, tags, scope/dimension and symbol filters combine with AND.
Extraction combines names with OR and tags with AND. A typed `equation`
selects a returned identity or zero-based scoped row:

```jsonl
{"equation":{"kind":"id","equation_id":"<returned identity>"},"expected_revision":"<original revision>"}
{"equation":{"kind":"index","scope":"aggregate","index":0}}
{"equation":{"kind":"index","scope":"dimension","dimension":"households","index":0}}
```

Use `dynare_expand` to find a generated name. Then call `dynare_symbol_info`
with the same `source` and `analysis` and the generated spelling, for example
`symbol: {"kind":"name","name":"GDP_US"}`.

To limit expansion, select an equation identity or text range. Inclusive
`line_range` and exclusive-end `expanded_range` refer to expanded text. Use
verified written locations from Expand for edits in their file and macro context.
To find where written text generated output, pass
`written_position: {"file":"parts.inc","line":12,"column":3}` to
`dynare_expand`. Omit file for the root. This selector cannot be combined with
equation, line_range or expanded_range. Read the paged matches and their
verified expanded ranges; repeated occurrences can have identical text.
Pass a returned range and the original revision to inspect that occurrence.
To explain a written include, pass the same position shape as
`include_position` to `dynare_model_info`. Read the ordered executions,
search attempts and coverage to see which file was selected and why.

## Read and continue results

Each result has `schema_version: 3`, `outcome`, `inputs`, `coverage`,
`selection`, `data`, `proposal` and `limits`. Structured clients read
`structuredContent`; text clients parse the single JSON item. MCP editions
before 2025-06-18 use the same contract through JSON text only.

Read outcome causes and coverage before relying on facts. `changed` means
proposed source differs; no file has been saved. Partial and refused results
state available and omitted work. A complete page remains `ok`; paging and
incomplete analysis have different meanings.

Collections default to 25 rows shared across the response. `page_size` can be
1–1000. `selection.collections` gives returned, available and total matches,
with `total_matches: null` when complete totals are unavailable. Continue only
when the task needs more rows and `selection.continuation` is non-null. Keep
source, analysis choices, view, selectors, sections, filters and page size, with the original guard:

- Single-model requests: `expected_revision` from `inputs[0].revision`.
- Single-source Diagnose: `expected_revision` from its `data.root_revisions`.
- Batch Diagnose: `expected_revisions` keyed by returned root identity.
- Compare: `expected_revision_a` and `expected_revision_b` from its two inputs.

`INPUT_CHANGED` requires a new selection from current source. Pages,
identities and proposals belong to their original snapshot. Proposals are
returned completely and are never paged.

Dygnosis checks static `.mod` source against Dynare 7.2. An empty diagnostic
list does not establish a steady state, determinacy, the economics or a
successful experiment. Run official Dynare under MATLAB for those claims
(`debugging.md`, “Run-and-fix loop”).

Effective counts describe the selected model before transformations and are authoritative
only with complete coverage. Model locals stay outside equation counts and
retain execution and dimension scope. Per-use `timing` is the written offset;
`dynare_timing` and timing classes apply the `predetermined_variables`
convention. Static replacement rows do not contribute dynamic timing.
Source-template totals describe written inventory and have separate source
coverage. An unavailable total is null; a returned page length is not a total.

MCP positions are one-based Unicode-scalar columns with exclusive ends.
Missing origins are unavailable targets. Obtain current locations after edits.
Source limits are 1,000,000 UTF-8 bytes per file, 8 MiB combined source, 256
files or lookup candidates and 64 root jobs, including repeated configured jobs. Expansion and output have
separate 8 MiB limits; `macro_work_limit` selects finite analysis work.

## Propose and apply changes

Actions has two selections:

- Omit `fixes` for bounded action summaries. Select an `action_id` with its
  original `expected_revision` for that alternative's complete proposal.
- Set `fixes: true` for compatible proven diagnostic fixes, optionally by
  `code`, written `target` or returned `diagnostic_ids`. A known code or target
  works directly. Reused diagnostic identities require `expected_revision`.

Alternatives remain separate. Bulk fixes preserve verification, staged repair
and conflicts, and report skipped and remaining work. Rename and Format have
their own direct tools. Unsafe Rename inputs withhold its complete proposal.
For Format, set `splitStatements` to put verified statements on separate
lines or `alignAssignments` to align consecutive assignments. Both default to
false; `formatIndent` selects tabs or one to eight spaces.

Before applying, verify the proposal revision, source policy, checked owners,
include folders, selected analysis, macro work limit, every input guard and every edit's
`expected_text`. Guards cover unchanged dependencies and missing candidates,
with identity, hashes and length. For saved disk input, repeat the proposal
request with its original `expected_revision` first. Apply the complete edit
set with external file tools, refresh source and run Diagnose. A revision
check does not reserve files against later changes.

Extraction returns a fragment. Supply setup in its omitted context before
presenting it as a runnable experiment.

## Compare versions

Compare takes one typed `comparison`:

```jsonl
{"comparison":{"kind":"sources","before":{"kind":"text","text":"..."},"after":{"kind":"text","text":"..."}}}
{"comparison":{"kind":"repository","repository_path":"C:/models/project","before":{"kind":"git","root_file":"main.mod","ref":"HEAD"},"after":{"kind":"working","root_file":"main.mod"},"search_paths":["common"]}}
```

Each explicit source retains its text/map/disk policy and include folders.
Before is the baseline. Git refs resolve once before source reads; report the
returned commits. Roots are exact repository-relative paths. Working reads
saved host files. Relative search folders resolve against the repository.
Historical dependencies come only from the selected commit; outside sources,
symlinks and gitlinks fail explicitly. No Git fetch occurs.

Use `analysis_a` and `analysis_b` for independent Before and After choices.
For a configuration comparison, supply the same source on both sides and
change these choices. Omission selects Source, including historical sides;
guarded overrides must match that side's actual text. A failed comparison
retains `data.analysis_summaries` with available metadata and causes. Null
counts mean unavailable work, not a zero-equation model. It provides no diff
or source navigation until both sides can be compared.

Start by selecting `sections: ["summary"]`. Report the known or retained model-change count,
`root_text`, and changes in `executed_includes` when they affect the review.
Check `summary.issues` for omissions or unproved pairing. A null total means
membership is incomplete. Read the scope and family coverage in
`coverage.comparison`. The model changes are in `semantic.rows`. Select
`source` or `references` when the workflow needs file hunks or direct uses.
Written macro definition changes count once per macro name in each paired file.
Read `written_directives` for the range of edits on each side. A source
location is available on a side with a verified edited definition.
Follow navigation with its side, input identity, captured source and commit.
Use `snapshot_pointer` to identify the same owner across pages. Follow ordinary
JSON pointers within the current page. With two supplied texts, the server
can reuse an expensive comparison on the same connection. Use the returned
continuation and both revisions as usual, including after reconnecting.
If a page returns `INPUT_CHANGED`, start a fresh comparison from the current
inputs without `continuation`,
`expected_revision_a`, or `expected_revision_b`.
When a parameter's evaluated value changes and its assigned expression stays
the same, the optional `dependent_on` field can name the edited parameter
whose displayed assignment it reads directly on both sides. That parameter
can appear on another page. Group rows only when the field proves the link.
For example, group `tayp1`, `tayp2` and `tayp3` under `tayp0` when each row
names it. Preserve each row and the reported counts.
Comparison reports retained source/fact changes, not algebraic or numerical
equivalence. Coverage can remain partial for retained-history limits even when
both source captures are complete.

## Report

Name the tools used, roots and includes, selected choices, codes, coverage and omitted work.
Keep static findings separate from numerical results. If tools were
unavailable, say that the Dygnosis checks were not run.
