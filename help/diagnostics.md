# Check the model

Dygnosis underlines issues in open `.mod`, `.dyn`, and `.inc` files and lists them in VS Code's **Problems** panel (**View > Problems**). [Workspace checks](workspace-checks.md) add issues from unopened saved models in your workspace.

## Find a problem

Press `Alt+F8` to step through problems in the active file with details expanded, or `F8` to move across files.

| Severity | Meaning |
|---|---|
| Error | A source problem that causes the official Dynare preprocessor to refuse the model. |
| Warning | A likely modeling mistake or inconsistency that Dynare accepts with a warning or without stopping. |
| Information | A style or completeness note, such as missing equation `name` tags ([I208](check:I208)), missing `long_name` labels ([I209](check:I209)), or incomplete macro expansion ([I211](check:I211)). |

Search Help for a code such as `W031`, or browse the [diagnostic code list](reference.md). Ignored checks and unchecked models can still contain problems, and steady states and solver conditions must be verified in Dynare.

## Follow a related location

When a diagnostic points to another line—such as a duplicate declaration ([W031](check:W031))—expand the item in **Problems** (or press `Alt+F8`) and click the linked location to jump to the earlier line:

```dynare
var y;
var y;
```

## Actions

Press `Ctrl+.` on underlined text to open **Quick Fix...**.

| Action | Result |
|---|---|
| Repair action | Applies an available source fix for the selected diagnostic. |
| **Ignore this check** | Hides all diagnostics with that code in the current window. Toggle whether this action appears with [Dynare › Diagnostic Actions: Ignore](settings:dynare.diagnosticActions.ignore). |
| **Dygnosis: Show a hidden check** / **Dygnosis: Show all hidden checks** | Restores one or all hidden check codes from the Command Palette. |

You can also click the **`hidden check`** count in the status bar to restore hidden checks.
