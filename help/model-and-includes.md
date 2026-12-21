# Understand the model and files

## Model roots and includes

A **model root** is a top-level `.mod` or `.dyn` file. Included files (such as
`.inc` files or shared `.mod` fragments loaded via `@#include`) inherit macro
values and declarations from the parent model that includes them—their **model
owner**.

An untitled editor in Dynare language mode is analyzed as a standalone model.

- **Single parent model**: Dygnosis links the included file to its known owner
  automatically.
- **Shared across several models**: Run **Dygnosis: Choose model owner** from
  the Command Palette or editor context menu to pick which parent model
  provides context for diagnostics, **Outline**, navigation and macro expansion.
- **Standalone `.mod` or `.dyn` file**: When a `.mod` or `.dyn` file is also
  included by another model, run **Dygnosis: Treat this file as a model root**
  from the Command Palette or editor context menu to check it on its own. If
  several owners are known, use the Command Palette to choose standalone
  analysis directly. Use **Choose model owner** to return to a parent model.

Workspace checks find owners from saved models, so you can open an included
`.mod`, `.dyn` or Dynare `.inc` file without opening its parents. If workspace
checks are off or incomplete, open a parent model to connect the included file.

Hover over an `@#include` path or a recognized parameter, data or
external-function filename in the editor to open it through VS Code's document
link. Add lookup folders in [Dynare: Search Paths](settings:dynare.searchPaths)
(resolved relative to the workspace folder, or the model root's folder for an
outside file).

For a relative `@#include`, Dynare starts in the model root folder, even
inside another include. It then checks configured search paths and folders
added by earlier `@#includepath` directives. For example, if `parts/model.inc`
needs `parts/params.inc`, write `@#include "parts/params.inc"` there.

Right-click the directive and choose **Dygnosis: Explain include resolution**
to see which file each call selected, the macro values used in the filename
and the folders tried. See [Macro directives in the Dynare manual](https://www.dynare.org/manual/the-model-file.html#macro-directives).

## Model structure and counts

The status bar shows variable and equation counts across the aggregate model
and any heterogeneous dimensions. Click the status bar item to open **Outline**,
or hover to inspect per-dimension counts and the active
[analysis configuration](effective-model.md#choose-the-analysis-configuration)
(**Source** vs. **Current config**).

Choose which counts appear and their order in [Dynare › Status Bar:
Counts](settings:dynare.statusBar.counts). Clear the list to hide the item.

## Equations

Run **Dygnosis: Jump to equation...** from the Command Palette to filter and
jump to a counted equation by number, `[name]` tag, symbol or expression.

Equations are numbered before Dynare's internal lead/lag transformations
(excluding `#` model-local definitions, `[static]` replacement rows and removed
equations), so numbers can differ from MATLAB or Octave runtime output.

## Timing classes

| Class | Equation use |
|---|---|
| Static | Current period only (no lead or lag). |
| Predetermined | Lags only, no leads. |
| Forward-looking | Leads only, no lags. |
| Mixed | Both leads and lags. |

Variable hover shows each endogenous variable's timing class. When a stock
variable is declared with
[`predetermined_variables`](https://www.dynare.org/manual/the-model-file.html#predetermined-variables)
(for example `predetermined_variables k;`), Dynare shifts its timing to the
end-of-period convention: written `k(+1)` is current-period `k`, and written `k`
is lagged `k(-1)`. Hover indicates this with:

Timing: **predetermined**, end-of-period convention
