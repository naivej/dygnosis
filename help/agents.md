# Work with an agent

The `use-dynare` skill gives AI coding agents domain instructions for building, checking, and replicating Dynare models. Install it in your workspace by running:

```bash
npx skills add naivej/dygnosis
```

Dygnosis also provides an MCP server so agents can inspect, check, compare, and edit Dynare models directly. Editing tools return proposed changes for your agent to apply. For example, ask "Find the equations that use `k`" or "Compare this model with `HEAD~1`."

## Understand the model

| Tool | What it provides |
|---|---|
| [dynare_model_info](tool:dynare_model_info) | Model summary, counts, variable timing classes, declarations, parameter assignments, model locals, and included files. |
| [dynare_equations](tool:dynare_equations) | Equations, tags, used symbols, timing, and source locations. |
| [dynare_expand](tool:dynare_expand) | Macro- and include-expanded model text with links back to the written source lines. |
| [dynare_symbol_info](tool:dynare_symbol_info) | A symbol's declaration, metadata (`long_name`, TeX), timing, parameter assignments, and references. |

## Write and revise

| Tool | What it provides |
|---|---|
| [dynare_syntax](tool:dynare_syntax) | Reference for Dynare commands, blocks, options and their values, functions, operators, and macro directives. |
| [dynare_rename](tool:dynare_rename) | Proposed edits to rename a symbol safely across the model and its includes. |
| [dynare_actions](tool:dynare_actions) | Available source refactorings (such as shock templates or bulk naming) and diagnostic quick fixes. |
| [dynare_format](tool:dynare_format) | Indented, formatted model text for a file or selected line range. |
| [dynare_extract](tool:dynare_extract) | Selected equations with their required declarations and model locals; reports omitted setup needed to run the fragment. |

## Check and compare

| Tool | What it provides |
|---|---|
| [dynare_diagnose](tool:dynare_diagnose) | Diagnostics and check status for a model or a batch of model roots. |
| [dynare_diagnostic_info](tool:dynare_diagnostic_info) | Explanations and fix guidance for diagnostic codes, with `Shared`, `Added`, and `Skipped` labels (see [Reference](reference.md)). |
| [dynare_compare_models](tool:dynare_compare_models) | Structural and text differences between two models or between Git revisions and working files. |

## Connect MCP

- **VS Code agents (such as GitHub Copilot):** Run **MCP: List Servers** from the Command Palette and select **Dygnosis** to start, stop, or view server output. [Dynare: Server Path](settings:dynare.serverPath) selects a custom LSP executable; MCP uses `dygnosis-mcp` from the same folder.
- **External agents:** Open a trusted workspace folder and run **Dygnosis: Set up MCP for this workspace** from the Command Palette. This creates or updates `.mcp.json` in the folder's Git repository root (or the workspace folder itself).

For manual stdio configuration:

```json
{
  "mcpServers": {
    "dygnosis": {
      "type": "stdio",
      "command": "<absolute path to dygnosis-mcp executable>"
    }
  }
}
```
