# Understand the model and files

## Model roots and includes

A **model root** is a top-level `.mod` or `.dyn` file. Files loaded via `@#include` (such as `.inc` files or shared `.mod` fragments) inherit macro values and declarations from the parent model that includes them—their **model owner**. Untitled editors in Dynare language mode are analyzed as standalone models.

### Choosing a model owner

- **Single parent model:** Dygnosis links the included file to its known owner automatically.
- **Shared across several models:** Run **Dygnosis: Choose model owner** from the Command Palette or editor context menu to select which parent model provides context for diagnostics, **Outline**, navigation, and macro expansion.
- **Standalone `.mod` or `.dyn` file:** If another model includes a `.mod` or `.dyn` file you want to check on its own, run **Dygnosis: Treat this file as a model root** from the Command Palette or editor context menu. When several owners are known, run it from the Command Palette to switch directly to standalone analysis. Use **Choose model owner** to return to a parent model.

Workspace checks discover owners from saved models, so included files work even when their parent models are closed. If workspace checks are off or incomplete, open a parent model to link the included file.

### How `@#include` paths resolve

For a relative `@#include`, Dynare starts in the **model root** folder—even inside another included file—then checks configured search paths and folders added by earlier `@#includepath` directives. For example, if `parts/model.inc` needs `parts/params.inc`, write `@#include "parts/params.inc"`.

- **Open linked files:** Hover or follow VS Code's document link on an `@#include` path or a recognized parameter, data, or external-function filename.
- **Add search paths:** Configure [Dynare: Search Paths](settings:dynare.searchPaths). Relative entries resolve from the workspace folder (or from the model root's folder for files outside a workspace).
- **Inspect resolution:** Right-click an `@#include` directive and run **Dygnosis: Explain include resolution** to see the selected file, macro values used in the filename, and folders tried.

See [Macro directives in the Dynare manual](https://www.dynare.org/manual/the-model-file.html#macro-directives).

## Model structure and counts

The status bar shows variable and equation counts across the aggregate model and any heterogeneous dimensions. Click the item to open **Outline**, or hover to inspect per-dimension counts and the active [analysis configuration](effective-model.md#choose-the-analysis-configuration) (**Source** vs. **Current config**).

Use [Dynare › Status Bar: Counts](settings:dynare.statusBar.counts) to choose which counts appear and in what order, or clear the list to hide the status bar item.

## Equations

Run **Dygnosis: Jump to equation...** from the Command Palette to filter and open a counted equation by number, `[name]` tag, symbol, or expression.

Equations are numbered before Dynare's internal lead/lag transformations (excluding `#` model-local definitions, `[static]` replacement rows, and removed equations), so numbers can differ from MATLAB or Octave runtime output.

## Timing classes

| Class | Equation use |
|---|---|
| Static | Current period only (no leads or lags). |
| Predetermined | Lags only (no leads). |
| Forward-looking | Leads only (no lags). |
| Mixed | Both leads and lags. |

Variable hover shows each endogenous variable's timing class. When a stock variable is declared with [`predetermined_variables`](https://www.dynare.org/manual/the-model-file.html#predetermined-variables) (for example, `predetermined_variables k;`), Dynare shifts it to the end-of-period convention: written `k(+1)` is current-period `k`, and written `k` is lagged `k(-1)`. Hover marks this as:

> Timing: **predetermined**, end-of-period convention
