# Write equations and commands

Dygnosis provides completion, hover, option hints, snippets, and formatting for Dynare files while updating [model checks](diagnostics.md) as you type.

## Completion, hover, and option hints

Completion and hover show each declared symbol's kind, timing class, evaluated parameter value, `long_name`, and TeX label (configured in [Read labels, hints and colors](appearance.md)). Inside command or block parentheses, option hints describe available options, while completion and hover explain fixed values such as `pac_model(kind=dl)`.

Run **Trigger Suggest** or **Trigger Parameter Hints** from the Command Palette to invoke suggestions or option hints manually. For full language rules, see the [Dynare manual](https://www.dynare.org/manual/).

## Quick fixes, refactorings, and snippets

Press `Ctrl+.` for **Quick Fix...** or open **Refactor...** on declarations and blocks to automate common setup:

| Task | Where to trigger | Action |
|---|---|---|
| Fill missing `long_name` labels ([I209](check:I209)) | `var`, `varexo`, `varexo_det`, or `parameters` | **Quick Fix...** → **Add long names** (adds missing or empty `(long_name='...')` labels, including in `@#include` files) |
| Tag unnamed equations ([I208](check:I208)) | `model` or `model_replace` | **Quick Fix...** → **Add equation tags** (adds `[name='eq1']`, `[name='eq2']`, … to untagged equations) |
| Generate a `shocks` block | `varexo` when no standard `shocks` block exists | **Refactor...** → **Insert stochastic shocks template** or **Insert deterministic shocks template** |
| Insert block scaffolding | Top level in the editor | Type `model`, `steady_state_model`, `initval`, `endval`, or `shocks` and choose the snippet |
| Complete macro directives | Start of a line | Type `@#` to complete `define`, `if`, `for`, `include`, and other directives ([Inspect macro expansion](effective-model.md)) |

### Model-local variables

Model-local variables (`#name = expression;`) support completion and hover within their model, along with [scoped navigation and rename](navigate-code.md#model-local-variables). Hovering a model-local name shows its written or macro-expanded expression.

## Formatting

- **Indentation and layout:** **Format Document** and **Format Selection** follow the indentation shown in the VS Code status bar. Click the indicator to change it for the current file, or set indentation for Dynare in VS Code Settings.
- **Optional formatting rules:** Enable [Dynare › Format: Split Statements](settings:dynare.format.splitStatements) or [Dynare › Format: Align Assignments](settings:dynare.format.alignAssignments) in Editing settings (both default to off).
- **Preserved text:** Formatting keeps existing line breaks inside expressions and leaves native MATLAB/Octave lines and `verbatim` blocks intact. It skips splitting statements when boundaries, the file's model owner, or the selection cannot be determined safely.
- **Format on save or paste:** Search VS Code Settings for `@lang:dynare`, then enable **Editor: Format On Save** or **Editor: Format On Paste**. If needed, select Dygnosis as **Editor: Default Formatter**.

## Other editing actions

- **Expand Selection:** Select an expression or statement, then run **Expand Selection** from the Command Palette to widen it to the enclosing statement or block.
- **Linked Editing:** Enable `editor.linkedEditing` to edit all occurrences of a symbol together within a single file. Use **Rename symbol** (`F2`) when a symbol is shared across `@#include` files.
- **Diagnostic repairs:** Use [Quick Fix](diagnostics.md#actions) (`Ctrl+.`) on underlined issues to fix missing declarations, typos, or missing semicolons.
