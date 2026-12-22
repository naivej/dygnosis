# Inspect macro expansion

The macro expansion preview is a read-only view of your model with `@#include` files, `@#for` loops, `@#if` branches, and `@{...}` substitutions expanded—before Dynare's internal equation transformations.

To open it from a model or included file, run **Dygnosis: Show in macro expansion** from the Command Palette or the editor context menu. When the cursor is on a name or line that expands multiple times, choose which occurrence to reveal. If expansion is incomplete or has no mapped source location, the preview opens at the top with an explanation.

| Action | Shortcut | Result |
|---|---|---|
| **Dygnosis: Go to written source** | `Ctrl+Alt+G` (`Cmd+Alt+G` on macOS) | Jumps from the preview to the written line that produced it (for example, `beta_1` → `beta_@{j}`). |
| **Dygnosis: Refresh macro expansion** | `Ctrl+Alt+R` (`Cmd+Alt+R` on macOS) | Updates the preview after you edit the model or an include. |

`@#echo` and `@#echomacrovars` write to the **Dygnosis** channel in [Output](action:output). `@#echomacrovars(save)` inserts assignments into the preview.

Related settings:

- [Dynare › Effective Model: Macro Tint](settings:dynare.effectiveModel.macroTint): shades macro-expanded text in the preview.
- [Dynare: Macro Work Limit](settings:dynare.macroWorkLimit): raises the work allowance for unusually large macro programs.
- [Dynare: Editor Actions](settings:dynare.editorActions): controls toolbar and context-menu action visibility.

## Choose the analysis configuration

Run **Dygnosis: Select analysis configuration** from the Command Palette or the gear icon in the editor title bar to test macro values or equation subsets without editing your `.mod` file. Each model root keeps one active selection shared by its source files and macro preview, starting from **Source**.

### Macro inputs and branch previews

Choose **Add macro input…** to supply a top-level macro value such as `FLAG=true`, matching Dynare's [`-D` command-line option](https://www.dynare.org/manual/running-dynare.html#-DMACRO_VARIABLE%5B=MACRO_EXPRESSION%5D).

An in-file `@#define` (such as `@#define FLAG = false`) overrides a `-D` input when reached. To adjust an in-file directive without editing it, place the cursor on it and run one of these actions from the Command Palette or editor context menu:

- **Dygnosis: Override macro definition for analysis** — substitute a different value (such as `true`) at that `@#define`.
- **Dygnosis: Skip macro definition for analysis** — ignore that `@#define`.
- **Dygnosis: Preview macro branch** — force an `@#if`, `@#elseif`, or `@#else` branch to be active.

See [Macro directives in the Dynare manual](https://www.dynare.org/manual/the-model-file.html#macro-directives).

### Include or exclude equations

Choose **Include equations…** or **Exclude equations…** to filter model equations using Dynare's [`include_eqs` and `exclude_eqs` tag rules](https://www.dynare.org/manual/running-dynare.html#exclude-eqs). Enter a single-quoted tag expression, such as `name='policy'`, `endogenous='z'`, or `name=('policy','demand')`.

To filter by a single aggregate equation that has a `[name='...']` tag (and no `[static]` tag), place the cursor on it and run **Dygnosis: Filter analysis by equation…**, then choose Include or Exclude and confirm its `name` expression. If the tag does not uniquely identify one equation, use **Select analysis configuration** to enter a tag expression directly.

```dynare
var y z;
model;
  [name='demand'] y = z;
  [name='policy', endogenous='z'] z = 0;
end;
```

In this example, excluding `name='policy'` removes the `policy` equation and converts its matched variable `z` to exogenous (since `demand` still uses `z`; if no remaining equation used `z`, it would be removed). Dynare matches the endogenous variable from the equation's `[endogenous='...']` tag, or from its left-hand side when the LHS is a single endogenous variable.

Equation filtering updates model counts, variable types, and diagnostics. The macro expansion preview continues to show the full expanded text before equation filtering.

### Save, reset, and compare

- **Save:** Choose **Save current configuration** in **Select analysis configuration** (or run **Dygnosis: Save analysis configuration**) to store the preset for the workspace folder in [Dynare: Analysis Configurations](settings:dynare.analysisConfigurations). Select saved configurations again after an engine restart.
- **Reset:** Choose **Source** in the picker, or run **Dygnosis: Reset analysis configuration**.
- **Compare:** Run **Dygnosis: Show model changes** and choose **Configuration…** to compare two configurations ([Review model changes](structural-diff.md)). For browsing inactive macro branches, see [Inactive source](navigate-code.md#inactive-source).

## Explain include resolution

Place the cursor inside an `@#include` directive and run **Dygnosis: Explain include resolution** from the editor context menu or Command Palette. The read-only report lists the active model and configuration, the evaluated filename, and every path checked in order (including repeated calls). Links jump to the selected file, written macro definitions, or configured search paths when available.

Relative includes start from the model root folder, then configured search paths and folders added by `@#includepath`. See [Macro directives in the Dynare manual](https://www.dynare.org/manual/the-model-file.html#macro-directives).
