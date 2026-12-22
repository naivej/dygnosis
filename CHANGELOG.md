# Changelog

## v0.13.3

### Improvements

- The editor context menu hides single-target actions when multiple cursors or selections are active, and hides commands that the selected engine cannot run.
- **Go to written source** appears in the editor context menu only when the macro expansion has a source location to jump to. It stays available in the Command Palette even on an unmapped line.

### Fixes

- In **Source Control**, **Show model changes** now recognizes `.mod` and `.dyn` files regardless of extension capitalization.

## v0.13.2

### Features

- Added **Dygnosis: Show in macro expansion** to the editor context menu so you can jump from a name to what it expands to. When a loop or repeated include produces several matches, choose which occurrence to reveal. In MCP, pass `written_position` to `dynare_expand` for matching excerpts and reusable ranges.
- Added **Dygnosis: Explain include resolution** for `@#include` directives, showing the evaluated filename, macro values, and paths tried for each call. In MCP, pass `include_position` to `dynare_model_info` for the same details.

### Improvements

- **Dygnosis: Find declarations across macro branches…** and `dynare_symbol_info` name searches with `view: "source"` now search included files as well, including alternatives in inactive macro branches.

### Changes

- Relative nested `@#include` directives now start from the model root folder, matching Dynare 7.2. **Upgrade:** if a model relied on the including file's folder, include that folder in the directive path or add it to **Dynare: Search Paths**.

## v0.13.1

### Improvements

- Dygnosis now flags the second `^` in ungrouped power chains (`a^b^c`) in more places, including `endval`, `histval`, shock standard deviations, and policy objectives. Add parentheses to specify evaluation order.

### Fixes

- In VS Code and MCP, missing `end;` messages now agree with the suggested edit.
- Missing semicolon hints now preserve the full left-hand side of an equation.
- Conflicting declarations no longer trigger advice that assumes a variable's disputed type.

## v0.13.0

### Performance

- Diagnostics and hover update faster in VS Code as you edit large models.
- **Dynare Workspace** can check up to three models at once, starting with the active model.
- MCP tools respond faster when inspecting the same model across several requests or paging through changes with `dynare_compare_models`.
- Reduced disk usage for the Windows x64 extension and standalone package.

## v0.12.8

### Performance

- **Dygnosis: Open Help** displays its first topic sooner when browsing and searching the bundled reference offline.
- MCP `dynare_compare_models` returns the next page sooner when comparing two supplied texts. Continue with the same inputs, both returned revisions, and the continuation from the previous page.

## v0.12.7

### Improvements

- **Dynare Workspace** now watches newly discovered dependencies as soon as each check reports them.

### Performance

- **Dynare Workspace** sends fewer progress updates while checking many models.
- In **Dygnosis Changes** (**Dygnosis: Show model changes**), filtering and clearing search results do less work on large comparisons.
- MCP `dynare_compare_models` builds optional detail only for the requested sections and page.

### Changes

- In MCP `dynare_compare_models`, a stale repository comparison now returns `INPUT_CHANGED` before building model changes.
- **Upgrade:** MCP clients that read `data.coverage` should read `coverage.comparison` in the result envelope instead.
- **Upgrade:** if you use a custom engine via `dynare.serverPath`, update it alongside the extension to get the new progress behavior.

## v0.12.6

### Features

- Added the **Get started with Dygnosis** walkthrough in **Getting Started**, covering opening a model, inspecting **Problems**, checking a folder in **Dynare Workspace**, and finding Help.

### Improvements

- **Dygnosis: Open Help** now opens beside a Dynare model, macro expansion, or comparison. Run the command again to resume reading in the same Help tab.
- Help search ranks title matches first and displays the total when more than 50 topics match.
- **Reference** links directly to its commands, shortcuts, diagnostic codes, and command options.

### Removed

- Removed the startup notification, replaced by the **Get started with Dygnosis** walkthrough.

## v0.12.5

### Improvements

- In **Dynare Workspace**, selecting the reason under an incomplete model opens its source in a regular tab in the current editor group. For a missing include, Dygnosis selects the exact `@#include` directive, even in a nested file.
- When a location is no longer available, the message states the cause and offers **Recheck workspace**.
- Read failures show their details without interrupting editing.

### Changes

- **Upgrade:** if you use a custom engine via `dynare.serverPath`, update it alongside the extension to keep workspace checks available.

## v0.12.4

### Features

- Added **Split Statements** (put statements on separate lines) and **Align Assignments** (align consecutive assignments) in Dygnosis Editing settings. Both are off by default. MCP `dynare_format` offers the same options via `splitStatements` and `alignAssignments`.

### Improvements

- **Format Document** and **Format Selection** format more Dynare syntax, including equation tags, model locals, and command options.
- **Dygnosis: Show model changes** displays equation excerpts and **Before** and **After** equations with more readable spacing.

### Changes

- Model checks now report `E001` for ungrouped power chains such as `a ^ b ^ c`. Add parentheses to specify the intended grouping.

## v0.12.3

### Features

- **Dygnosis: Show model changes** adds **Macro context** to group macro code edits and changes to `@#include` files, with links to their sources.
- Added **Swap sides**, **Refresh comparison**, and **Text diff** to the editor title bar and Command Palette.
- Press `Ctrl+F` (`Cmd+F` on macOS) in Changes to search the comparison, and use the kind filters for **Added**, **Removed**, and **Changed**.

### Improvements

- **Dygnosis: Show model changes** displays changed values and equation excerpts in the list and groups changes to each command into one **Before** and **After** card.
- MCP `dynare_compare_models` returns the same model changes and reports limits that affect the result.

### Changes

- **Upgrade:** MCP clients that selected `structural` must switch to `semantic` and its row pointers.
- **Upgrade:** if you use a custom engine via `dynare.serverPath`, update it alongside the extension.

## v0.12.2

### Features

- In Appearance settings, **Block Tint: Styles** sets shading per Dynare block, **MATLAB/Octave Tint** shades embedded code, and **Tint Palette** chooses the colors for both.
- Added **Status Bar: Counts** to choose which model counts appear and in what order. Clear the list to hide the status bar item.

### Improvements

- **Dygnosis: Open Settings** puts Editing, Appearance, and Workspace checks first.
- **Dynare Workspace** remembers its filter when you reopen the workspace.

### Changes

- **Upgrade:** re-enter custom per-block choices in **Block Tint: Styles**, and use **Off**, **Subtle**, or **Standard** for dimension overrides.
- **Upgrade:** **Format Document** and **Format Selection** now follow VS Code indentation instead of **Format Indent**. Set indentation for Dynare files directly in VS Code.

## v0.12.1

### Features

- **Dygnosis: Show model changes** compares the active Dynare model with another `.mod` or `.dyn` file, a local Git revision, or another analysis configuration.
- Added **Text diff** to the toolbar to open VS Code's file comparison.

### Improvements

- **Dygnosis Changes** lists model changes in compact rows, links back to model source, and stacks **Before** and **After** vertically when the view is narrow. Directly dependent parameter changes can appear under the edited parameter.
- Expand either side in the header to view its file path and configuration.
- The bundled `use-dynare` skill uses the current MCP tools and guides agents through OccBin simulations in Dynare 7.2.

### Removed

- Removed the standalone Dygnosis file icon theme. **Upgrade:** if you selected it, run **Preferences: File Icon Theme** and choose **Seti** (which can show the blue Dynare icon for `.mod`, `.inc`, and `.dyn` files) or another theme.

## v0.12.0

### Features

- **Dynare Workspace** shows why a model could not be checked; open the reason for check details.

### Improvements

- **Dygnosis: Show model changes** names both files or versions on the comparison tab.
- **Dygnosis: Select analysis configuration** focuses the current choice.
- **Filter Outline by macro activity...** applies to the open model and uses a default from Settings.
- In narrow Help views, **Topics** opens the topic list while the article stays visible.
- Shortened labels in Settings.

### Changes

- **Dygnosis: Set up MCP for this workspace** saves its entry directly in `.mcp.json`. If `.mcp.json` has unsaved edits, save them before running setup again.

## v0.11.50

### Features

- Added **Dygnosis: Choose model owner** and **Dygnosis: Filter analysis by equation…** to the editor context menu below navigation.
- Added **Select analysis configuration** and **Refresh macro expansion** to the editor title bar and Command Palette.
- Untitled Dynare editors are checked as standalone models and show model counts before saving.

### Improvements

- Workspace checks make known model owners available when an included file opens without its parents.
- Hover explains the `name` and `endogenous` equation-tag keys and shows variable details on active `endogenous` values.
- Help covers model owners, saved analysis configurations, and macro actions.
- `W011` uses expanded numeric macro values, including in dependent parameter assignments.
- **Rename symbol** keeps its usual menu position and `F2` shortcut.

### Fixes

- On Windows, **Rename symbol** can update shared files when their parent models are closed.

## v0.11.49

### Features

- In VS Code, Call Hierarchy follows the selected model, its includes, and macro expansion.

### Improvements

- Moved **Find possible declarations...** and analysis configuration actions into the **Dygnosis** editor context submenu. **Expand macros** and **Show model changes** remain in the editor title bar and Command Palette.
- Help describes VS Code navigation and editing actions.

### Changes

- Increased the default macro work limit to 20 million so more macro-heavy models can be analyzed with the default setting.

### Removed

- Removed the optional **Expand macros** and **Find references** CodeLens actions and their settings.

## v0.11.48

### Features

- Hover in the macro expansion preview shows information about names, commands, and options.
- Model-local definitions in the preview can link to their written source.

## v0.11.47

### Performance

- The Source preview opens and refreshes faster for large models with many macro-generated names.

### Changes

- Renamed the Explorer view and status bar item to **Dynare Workspace**.

## v0.11.46

### Performance

- Large models with includes open and update faster in the editor and MCP.
- **Expand macros** and **Refresh macro expansion** respond faster for models with macro loops or repeated includes.

## v0.11.45

### Improvements

- Hover and completion explain more Dynare values in context, including equation tags, calibration intervals, and nested optimizer and sampler settings.
- Hover explains PAC component kinds and inverse-gamma prior types, including in inactive macro branches.
- MCP `dynare_syntax` can look up these values by command and position.

## v0.11.44

### Improvements

- Hover and completion explain fixed option values in their command context, including in inactive macro branches.
- MCP `dynare_syntax` can look up available meanings and written forms by command and option.

## v0.11.43

### Improvements

- MCP equation pages include matches from repeated heterogeneity blocks.
- Configured batch results identify their job.
- Model comparisons page requested changes and references together.

## v0.11.42

### Improvements

- Hover labels long names and omits repeated names in active and inactive code.
- Outline and the Find All References picker label long-name details.

## v0.11.41

### Performance

- Symbol queries, equation inspection, and model counts respond faster on large models in the editor and MCP.
- **Dygnosis: Show model changes** compares large parameter calibrations faster, including added, removed, and retyped parameters.

## v0.11.40

### Improvements

- Hover on a name in an inactive macro branch can show its written declaration and labels, including from a literal `@#include` path.
- MCP `dynare_symbol_info` can inspect the same written declarations and supported model-local definitions.

## v0.11.39

### Features

- Added Command Palette actions to save or reset a configuration, filter Outline and workspace checks, and select another model file in **Dygnosis Changes**.

### Improvements

- **Dygnosis: Select analysis configuration** accepts simple hand-written configurations without extra source information.
- Open Help from the Command Palette or from the extension's menu in **Extensions**.

## v0.11.38

### Features

- VS Code dims inactive code for the selected analysis configuration, including branch previews. You can turn dimming off in Settings.

### Improvements

- Outline shows more named blocks and entries, including names in inactive macro branches.
- Hover describes recognized syntax in inactive macro branches.

## v0.11.37

### Performance

- Completed model analysis is reused by default for each MCP connection. Set `DYGNOSIS_MCP_REUSE=0` in the server environment to disable reuse.

### Changes

- **Upgrade:** launch the `dygnosis-mcp` companion directly without arguments, and update existing MCP launch configurations to use it.

## v0.11.36

### Features

- Added the **Dygnosis** file icon theme for colored icons on `.mod`, `.inc`, and `.dyn` files.
- Macro branches can be previewed from their conditional directives. **Clear branch previews** restores source conditions while keeping other analysis choices.

### Improvements

- Status, workspace checks, and action messages identify affected files and causes.
- MCP results explain affected override targets and omitted actions.

## v0.11.35

### Features

- **Dynare: Select Analysis Configuration** can filter equations by tag without editing the model. Choose **Include equations** or **Exclude equations** and enter a tag expression, then compare configurations with **Dygnosis: Show mod changes**. Rename and diagnostic fixes are unavailable during this preview.

### Removed

- Removed **Explain a check** and **Explain this check**. Open Dygnosis Help and search for the diagnostic code instead.

## v0.11.34

### Performance

- Changing the Outline activity filter updates its view without rechecking the model.
- Editing a file rechecks only the models that use it, leaving results for independent models available.
- Completion, hover, navigation, model counts, and parameter value hints respond faster on large models.

## v0.11.33

### Features

- Added analysis configurations to test macro inputs and branches, explore inactive source, and compare resulting models without changing the file. MCP accepts equivalent request-local choices.
- Status-bar model counts display **Source** or **Current config** and link to configuration choices.

### Removed

- Removed the **Jump to equation...** CodeLens and its setting. The Command Palette command remains available.

## v0.11.32

### Performance

- Hover, navigation, Outline, and parameter value hints respond faster in large models.
- Model checks, equation navigation, and counts update faster after edits.

## v0.11.31

### Improvements

- When the macro work limit stops analysis, `I211` explains whether the limit can be increased. The **Configure macro work limit** Quick Fix opens the VS Code setting when an increase is available.

### Fixes

- Fixed a freeze after rapid edits or settings changes that stopped model features from responding.

## v0.11.30

### Improvements

- Outline shows named VAR, trend-component, VAR-expectation, and PAC model commands on one row, including in macro expansion previews.
- **Dygnosis: Show mod changes** omits Dynare and MATLAB comments from change cards.

## v0.11.29

### Features

- **Go to written source** opens the original model or include file from macro expansion previews.
- Workspace checks can filter for models that were not fully checked.

### Improvements

- Outline shows declarations and loop copies in macro expansion previews.

### Changes

- Project checks now use workspace terminology in commands, settings, and Help. **Upgrade:** rename `dynare.projectDiagnostics` to `dynare.workspaceDiagnostics` and `dynare.projectExcludePaths` to `dynare.workspaceExcludePaths`.

## v0.11.28

### Changes

- Outline, breadcrumbs, and Go to Symbol now focus on Dynare declarations and structure.

### Removed

- Removed top-level MATLAB and parameter assignment rows from Outline, breadcrumbs, and Go to Symbol.
- Removed the MCP `legacy-v2` profile. **Upgrade:** callers must use the 12-tool contract and typed inputs advertised by `tools/list`.

## v0.11.27

### Improvements

- Completion, highlighting, and syntax help cover more Dynare commands, options, macro forms, and PAC/VAR model syntax.
- Navigation, references, Rename, and extraction cover more named structures, including VAR and PAC models.

### Changes

- MCP now advertises 12 focused tools with typed inputs. Clients can pass `dygnosis mcp --profile legacy-v2` during this release while migrating; the profile is scheduled for removal in v0.11.28.

## v0.11.26

### Features

- Added `dynare.macroWorkLimit` (VS Code) and `macro_work_limit` (MCP) to adjust the work available to macro-heavy models.

### Improvements

- Terminating recursive includes expand with written origins in the editor and MCP.
- Included `.mod` files automatically use a unique known model owner.

## v0.11.25

### Features

- Project checks in VS Code group `.mod` and `.dyn` models by folder and show saved `.inc` files for navigation.
- Added **Ignore this folder** on folder rows to exclude model roots from background checks, and a toolbar action that opens **Configure project exclusions**.

## v0.11.24

### Features

- The Help **Reference** page lists commands, check codes, and command options.

### Improvements

- References and Rename include the parameter used by `pac_model`'s `discount` option.

## v0.11.23

### Features

- MCP model tools accept supplied text, file maps, or saved files for inspection, formatting, and extraction.

### Changes

- Rename and other edits return guarded proposals that do not write files. Verify their input guards before applying them.

## v0.11.22

### Improvements

- Editor and MCP actions explain why an edit or source jump cannot be applied.
- Partial MCP results and macro expansion previews identify the cause of missing results or unavailable navigation.

## v0.11.21

### Features

- Added **Rename symbol** (`F2` or editor context menu) to rename a Dynare symbol across the selected model and its known source files. Rename withholds an edit when it cannot verify the complete result, the new name conflicts, or source ownership is ambiguous.

## v0.11.20

### Features

- Added **Jump to equation...** from the Command Palette or an equation CodeLens to search counted equations and open their written source.

### Removed

- Removed the **Dynare model** Explorer panel. Model counts remain in the status-bar hover.

## v0.11.19

### Features

- Added folding for Dynare blocks, multiline statements, macro loops, and individual conditional branches, keeping starting lines visible when collapsed.

## v0.11.18

### Improvements

- Expression value hints stay available after simple MATLAB helper assignments.
- Variable hover shows the timing class and the end-of-period convention for variables declared with `predetermined_variables`.

## v0.11.17

### Improvements

- **Dygnosis: Open Help** now follows the Dynare workflow from writing and checking a model to reviewing changes. Feature configuration appears alongside the relevant guidance, and the agent section gives an overview of MCP tools.

## v0.11.16

### Improvements

- In **Show mod changes**, a source link on the missing side of an added or removed item opens the corresponding declaration, command, or block when that context is verified.

## v0.11.15

### Improvements

- Formatting preserves native MATLAB command arguments, continuations, and verbatim text in document and selection edits.
- Model comparison shows changed expanded command values and keeps both sides of a model block when an option is added or removed.

## v0.11.14

### Features

- **Show mod changes** opens a redesigned model comparison with change groups, **Before** and **After** rows, filters, and links to written source.
- Added **Text diff…** to open VS Code's file comparison for a captured changed file.

### Changes

- Renamed the effective-model command labels to **Expand macros** and **Refresh macro expansion**.

## v0.11.13

### Fixes

- Block backgrounds stay visible while typing and while an updated model result is pending. The tint updates after a typing pause and clears when disabled.

## v0.11.12

### Features

- Added model-local variable support: completion, expression hover, definition navigation, references, and safe Rename in the editor.
- Syntax checks cover model-local definitions and uses.
- MCP model inspection and extraction include model-local facts.

## v0.11.11

### Features

- After a line-start `@#`, **Trigger Suggest** (and typing `#` after `@`) lists macro directives and inserts the selected name.

## v0.11.10

### Features

- **Open changes** compares the active model with another `.mod` file or a Git revision, branch, or tag. Historical comparisons use includes from the same revision.
- MCP `dynare_compare_models` accepts Git and saved working inputs.

## v0.11.9

### Improvements

- Macro expansion handles more Dynare expressions, includes, and repeated execution.
- **Show effective model** preserves source spacing and marks expanded text.
- **Go to written source** works on written text in the preview, including macro-generated names.

### Fixes

- MATLAB text after a native entry stays on that line.
- Quick Fix applies to the selected check.

### Changes

- Renamed the bundled agent skill to `use-dynare` and updated it to direct numerical runs to the MATLAB Agentic Toolkit.

### Removed

- Removed `I210` and `W070`.

## v0.11.8

### Features

- In the editor, **Add equation tags** and **Add long names** fill missing model metadata, including in included files.
- Completion offers equation tags and symbol long names.

### Improvements

- Macro interpolation expands inside quoted equation tags and long names.
- Variable timing and model summaries follow the end-of-period convention for valid `predetermined_variables` declarations.

### Fixes

- MCP withholds equation counts when required inputs are incomplete and waits for complete inputs before comparing models.

## v0.11.7

### Features

- **Dygnosis: Open Help** opens an offline reference in VS Code with search, examples, and feature guides, replacing the previous user guides.

### Removed

- Removed the `check` and `explain` CLI commands. **Upgrade:** use editor diagnostics or `dynare_workspace_diagnose` to check models, and Help or `dynare_explain` for check explanations.

## v0.11.6

### Performance

- The Windows x64 VSIX is about 5% smaller and the standalone archive about 6% smaller than in v0.11.5.

### Fixes

- `W011` parameter assignment warnings follow written source order.

## v0.11.5

### Improvements

- Model-expression diagnostics cover heterogeneous and replacement equations, policy expressions, OccBin constraints, and PAC/VAR expressions.
- External function calls in those expressions are checked for a prior declaration and the declared argument count.

## v0.11.4

### Improvements

- Model checks cover heterogeneous shock duplicates, steady-state assignments, and qualified external function calls.

### Fixes

- Includes in inactive macro branches and empty loops no longer produce missing-file or syntax errors.

## v0.11.3

### Features

- VS Code checks saved `.mod` files in the project even when closed, showing progress in the status bar. `dynare.projectDiagnostics` is enabled by default.
- Added **Dygnosis: Recheck project** and `dynare.projectExcludePaths` to re-run discovery or exclude roots from background checks.

## v0.11.2

### Features

- Added **Diff with…** to compare the active model with another model, with filters and links to written source.
- Added **Dygnosis: Set up MCP for this project** to write a project-local `.mcp.json` and install the bundled engine at a stable path for agents.

### Improvements

- The effective-model preview can jump to written equations and the macro directives that produced them.

## v0.11.1

### Features

- First Dygnosis VS Code extension, checking open `.mod`, `.dyn`, and `.inc` files and their includes.
- Added model counts, equation navigation, a Dynare model view, and a read-only **Show effective model** preview.
- Requires VS Code 1.102 or newer and bundles the engine for Windows, macOS, and Linux on x64 and ARM64.

## v0.11.0

### Improvements

- Editor and agent tools show more model information and written source locations.
- Hover and completion show long names and TeX names.
- Expression value hints show known values for eligible assignments.
- Duplicate and include-cycle diagnostics link to the earlier written location.

## v0.10.2

### Improvements

- Model checks, counts, and hover follow symbol types after `change_type`.
- Subsample definitions and uses follow macro execution order.
- Extraction keeps type changes needed by selected names.

## v0.10.1

### Features

- Macro functions, filtered loops, and tuple loops expand in diagnostics and model views with written origins.

### Improvements

- Diagnostics and references in included files point to the included source.
- When expansion is incomplete, model facts that depend on it are withheld.

## v0.10.0

### Features

- Added MCP tools `dynare_format`, `dynare_extract`, and `dynare_workspace_diagnose`.

### Improvements

- Model comparison includes named equations, heterogeneity dimensions, and symbol metadata.

### Removed

- Removed comment-based diagnostic silencing, parameter-value inlay hints, and the model-count CodeLens.

## v0.9.0

### Features

- Added Dynare 7.2 heterogeneity dimensions, declarations, equations, and shocks to model checks and inspection.
- `dynare_model_info` reports aggregate and per-dimension counts.
- Model comparison shows heterogeneous shock changes.

## v0.8.0

### Features

- Added syntax help and checks for VAR, trend-component, and PAC models (their written commands, equations, and options).
- Completion, hover, and `dynare_list_options` describe supported Dynare 7.2 forms.

## v0.7.0

### Improvements

- Model checks cover more written shocks, paths, and subsample settings.
- Model comparison shows changes to shock and simulation setup, including written values, timing, and source locations.

## v0.6.1

### Changes

- Language checks use Dynare 7.2. The `histval_file` options `nobs` and `last_simulation_period` are no longer offered and are reported as syntax errors. `initval_file` continues to accept them.

## v0.6.0

### Features

- Added model checks for method-of-moments settings, matched moments and IRFs, and IRF and moment calibration blocks.
- Completion and `dynare_list_options` include their supported options.

## v0.5.5

### Improvements

- Model checks report selected problems that Dynare finds when writing MATLAB output, including unsupported `load_params_and_steady_state` names, external functions inside `steady_state`, and repeated `shock_groups` labels.

## v0.5.4

### Features

- Added model checks for MS-SBVAR, Markov switching, conditional forecasts, and prior statements.
- Completion and option help include commands such as `sbvar` and `plot_conditional_forecast`.

## v0.5.3

### Improvements

- `model_remove` and `model_replace` change the inspected model before checks run. Equation lists and counts reflect the resulting model, and invalid tag selections are reported.

## v0.5.2

### Features

- Model checks cover more Dynare commands, declarations, blocks, and expressions, including `histval`, `external_function`, and `ramsey_constraints`.

## v0.5.1

### Improvements

- Dygnosis checks edited models directly without launching the Dynare preprocessor.
- Supported Dynare refusals and warnings include incompatible OccBin, shock, and simulation setup.

## v0.5.0

### Features

- Added OccBin model checks for `occbin_constraints`, equation tags, and complementarity conditions.
- `dynare_equations` includes the tags and any complementarity on each equation.

## v0.4.0

### Features

- The editor's effective-model view shows macro expansion and includes, with links from generated equations to written source.
- MCP `dynare_expand` returns the expanded text and equation origins.

## v0.3.0

### Features

- Navigate from a `.mod` file to related files such as steady-state functions, data files, or MATLAB helpers.
- MCP `dynare_related_files` lists includes and companion files.

### Improvements

- Missing named data files and helpers can produce `W160`.

## v0.2.0

### Features

- MCP `dynare_equations` returns structured model equations and timing.
- Editor Outline groups endogenous names by timing.
- `dygnosis check` can check a directory of `.mod` files.

### Fixes

- Option lists such as `method_of_moments(...)` no longer report false missing semicolon errors.

## v0.1.1

### Changes

- Shared diagnostic severities follow Dynare's errors and warnings.
- Additional Dygnosis guidance is identified separately.
- The MCP interface is simplified to nine tools.

## v0.1.0

### Features

- Initial release of Dygnosis for shared editor and agent diagnostics on Dynare models.
- Its Rust analysis core is based on [LLMacro-Dynare-LSP](https://github.com/pdwhoward/LLMacro-Dynare-LSP).
- Numerical model solving remains with Dynare and MATLAB or Octave.
