# Inspect macro expansion

Run **Dygnosis: Show in macro expansion** with a model or included file active. The
source context menu opens the preview at the written position. Choose an
occurrence when the position expands several times. Unmapped or incomplete
expansion opens at the start with an explanation. The read-only preview expands `@#include` files, `@#for` loops, `@#if` branches
and `@{...}` substitutions before Dynare's internal equation transformations.

| Action | Shortcut | Result |
|---|---|---|
| **Dygnosis: Go to written source** | `Ctrl+Alt+G` (`Cmd+Alt+G` on macOS) | Jumps from the preview to the written line that produced it (for example `beta_1` → `beta_@{j}`). |
| **Dygnosis: Refresh macro expansion** | `Ctrl+Alt+R` (`Cmd+Alt+R` on macOS) | Updates the preview after you edit the model or an include. |

`@#echo` and `@#echomacrovars` write to the **Dygnosis** channel in
[Output](action:output). `@#echomacrovars(save)` inserts assignments in
the preview. Related settings include [Dynare › Effective Model: Macro
Tint](settings:dynare.effectiveModel.macroTint), [Dynare: Editor
Actions](settings:dynare.editorActions), and [Dynare: Macro Work
Limit](settings:dynare.macroWorkLimit).

## Choose the analysis configuration

Run **Dygnosis: Select analysis configuration** from the editor title gear or
Command Palette to test different macro values or equation selections without
modifying your `.mod` file. Each model root has one current selection shared
by its source files and macro preview. The session starts with **Source**.

### Macro inputs and previews

In **Select analysis configuration**, choose **Add macro input…** to supply a
top-level macro value such as `FLAG=true`, matching Dynare's [`-D` command-line
option](https://www.dynare.org/manual/running-dynare.html#-DMACRO_VARIABLE%5B=MACRO_EXPRESSION%5D).

Because an in-file `@#define` replaces a `-D` input when reached:

```dynare
@#define FLAG = false
```

you can also place the cursor directly on a macro directive in the editor and
run these actions from the Command Palette or editor context menu:

- **Dygnosis: Override macro definition for analysis** to substitute a different
  value (such as `true`) at that definition.
- **Dygnosis: Skip macro definition for analysis** to ignore that `@#define`.
- **Dygnosis: Preview macro branch** on an `@#if`, `@#elseif` or `@#else` arm to
  preview that branch.

See the [Dynare manual on macro
directives](https://www.dynare.org/manual/the-model-file.html#macro-directives).

### Include or exclude equations

Choose **Include equations…** or **Exclude equations…** to filter model
equations using Dynare's [`include_eqs` and `exclude_eqs` tag
rules](https://www.dynare.org/manual/running-dynare.html#exclude-eqs). Enter a
tag expression with single-quoted values, such as `name='policy'`,
`endogenous='z'` or `name=('policy','demand')`.

To select one named aggregate model equation without a `[static]` tag, place
the cursor on it and run **Dygnosis: Filter analysis by equation…** from the
editor context menu or Command Palette. Choose Include or Exclude and confirm
its `name` expression. If the name does not identify one equation, use
**Select analysis configuration** to enter a tag expression.

```dynare
var y z;
model;
  [name='demand'] y = z;
  [name='policy', endogenous='z'] z = 0;
end;
```

Excluding `name='policy'` removes that equation and converts its matched
variable `z` into an exogenous variable (since `demand` still uses `z`; if no
remaining equation uses `z`, it is removed too). Dynare identifies the matched
endogenous variable from the removed equation's `[endogenous='...']` tag, or
from its left-hand side when the LHS contains a single endogenous variable.

Equation selection updates model counts, variable types and diagnostics. The
macro expansion preview still displays the full expanded text before equation
filtering.

### Save, reset and compare

- In **Select analysis configuration**, choose **Save current configuration**
  to save your choices for the model's workspace folder in [Dynare: Analysis
  Configurations](settings:dynare.analysisConfigurations), or **Source** to
  reset them. Select a saved configuration again after the engine restarts.
  You can also run **Dygnosis: Save analysis configuration** or **Dygnosis:
  Reset analysis configuration** from the Command Palette.
- **Compare configurations**: Run **Dygnosis: Show model changes** and choose
  **Configuration…** to diff two configurations ([Review model
  changes](structural-diff.md)). For navigating inactive macro branches, see
  [Inactive source](navigate-code.md#inactive-source).

## Explain include resolution

Place the cursor inside an `@#include` directive and run **Dygnosis: Explain
include resolution** from the editor context menu or Command Palette. The
read-only report shows the selected model and configuration, evaluated filename,
search attempts and their origins. Repeated calls appear in execution order.
Follow links to the selected file or written definitions and search paths when
available. The report explains inactive directives and incomplete evidence.

Relative includes are searched from the model root folder, then configured
search paths and paths added by `@#includepath`. See the [Dynare macro
manual](https://www.dynare.org/manual/the-model-file.html#macro-directives).
