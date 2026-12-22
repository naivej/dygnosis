# Check workspace models

Workspace checks analyze saved `.mod` and `.dyn` root models across your VS Code workspace folders—including unopened models—while skipping Dynare's generated `+model` output directories. Background checking is enabled by default and can be toggled with [Dynare: Workspace Diagnostics](settings:dynare.workspaceDiagnostics).

Open **Dynare Workspace** in Explorer or run **Dygnosis: Show workspace checks**:

- Use **Show not fully checked models** to focus on incomplete or failed checks, and **Show all workspace files** to show every file again.
- Select the reason listed under an incomplete model to open its cause, such as the `@#include` directive for a missing file.

## Scope and exclusions

Exclude a folder with **Ignore this folder** on its row, or configure [Dynare: Workspace Exclude Paths](settings:dynare.workspaceExcludePaths). Exclusions skip unopened models in those folders while still checking open files and `@#include` files used by other models.

Each model root is checked using its selected [analysis configuration](effective-model.md#choose-the-analysis-configuration).
