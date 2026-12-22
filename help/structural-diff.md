# Review model changes

Run **Dygnosis: Show model changes** from the Command Palette, the editor title bar, or a model file's context menu in **Source Control** to compare your active model against:

- a local Git revision (commit, branch, or tag),
- another `.mod` or `.dyn` file, or
- another [analysis configuration](effective-model.md#choose-the-analysis-configuration) (**Configuration…**).

The selected baseline appears as **Before**, and the active model appears as **After**.

## Browse and filter changes

- **Groups:** Browse **Equations**, **Parameters**, and other sections. Changes to a parameter can group dependent parameter assignments underneath it, and multiple changed periods in `histval` or `filter_initial_state` share one row.
- **Macro context:** Counts edits to each macro name separately and groups them with added, removed, and edited `@#include` files.
- **Filters and search:** Toggle **Added**, **Removed**, or **Changed**, or press `Ctrl+F` (`Cmd+F` on macOS) for **Find changes**. Configure default filters in [Dynare › Diff: Default Change Kinds](settings:dynare.diff.defaultChangeKinds).
- **Details and source links:** Expand a row to view **Before**, **After**, and links back to the written source.
- **Text diff:** Open a standard VS Code file comparison for the captured files.

To pick a different baseline, run **Dygnosis: Show model changes** again.

## Comparison scope

Changes covers declarations, equations, calibration, shock setups, and other model instructions. Comparing with **Configuration…** highlights how macro overrides or `include_eqs`/`exclude_eqs` filters alter the effective model even when the written `.mod` file is unchanged. Text comparison covers each side's model root and the `@#include` files it runs.

Modified equations that cannot be paired appear as separate **Removed** and **Added** rows. Give an equation the same unique `[name='...']` tag in both models to pair it as **Changed**.

Git comparisons read local repository history directly and resolve relative `@#include` paths using your current [Dynare: Search Paths](settings:dynare.searchPaths).
