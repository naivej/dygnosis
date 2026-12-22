# Read labels, hints and colors

## File icons

**Seti** can display Dynare icons for `.mod`, `.inc`, and `.dyn` files. Select it from **Preferences: File Icon Theme**.

## Name details

Hover, completion, and **Outline** can show a symbol's `long_name` and literal TeX label (such as `$\beta$`). Configure them with [Dynare › Name Details: Long Name](settings:dynare.nameDetails.longName) and [Dynare › Name Details: Tex](settings:dynare.nameDetails.tex).

## Background tints

- **Dynare blocks:** Toggle shading with [Dynare › Block Tint: Enabled](settings:dynare.blockTint.enabled), and customize individual blocks (such as `model`, `shocks`, or `initval`) in [Dynare › Block Tint: Styles](settings:dynare.blockTint.styles).
- **Heterogeneous models:** For [heterogeneous-agent models](https://www.dynare.org/manual/the-model-file.html#heterogeneity) (`heterogeneity=`), configure [Dynare › Block Tint: Heterogeneous Models](settings:dynare.blockTint.heterogeneousModels) at the User, Workspace, or Folder scope. Enter a `heterogeneity_dimension` name (such as `households`) and choose **Off**, **Subtle**, or **Standard**.
- **Embedded MATLAB/Octave:** [Dynare: MATLAB/Octave Tint](settings:dynare.MATLAB/OctaveTint) shades embedded MATLAB or Octave code, including `verbatim` blocks. It works even when Dynare block shading is off.
- **Palette:** [Dynare: Tint Palette](settings:dynare.tintPalette) sets the colors for both block and embedded-code tints.

## Inactive source

Source excluded by the selected analysis configuration (including branch previews) is dimmed. Toggle this in [Dynare › Inactive Code: Enabled](settings:dynare.inactiveCode.enabled).

## Expression value hints

Top-level parameter expressions such as `beta = 1 / 1.04;` display an inline evaluated value when Dygnosis can compute it statically. Toggle hints with [Dynare: Parameter Value Hints](settings:dynare.parameterValueHints) (also requires VS Code's `editor.inlayHints.enabled`).

## Custom colors

Semantic highlighting distinguishes Dynare symbol roles and follows your color theme and `editor.semanticHighlighting.enabled`. Native MATLAB lines and `verbatim` blocks keep their own highlighting.

Run **Preferences: Open User Settings (JSON)** to customize colors. When **Tint Palette** is set to **Theme Default**, override Subtle and Standard tints through `workbench.colorCustomizations`:

```json
{
  "workbench.colorCustomizations": {
    "dynare.blockTint.subtleBackground": "#569CD608",
    "dynare.blockTint.modelBackground": "#569CD61A"
  },
  "editor.semanticTokenColorCustomizations": {
    "rules": {
      "dynareParameter:dynare": "#D19A66"
    }
  }
}
```

- **Semantic token selectors** (`editor.semanticTokenColorCustomizations`): `dynareEndogenous:dynare`, `dynareExogenous:dynare`, `dynareParameter:dynare`, `dynareModelLocal:dynare`, `dynareEndogenous.forwardLooking:dynare`, and `dynareEndogenous.predetermined:dynare`.
- **Workbench color keys** (`workbench.colorCustomizations`): `dynare.blockTint.modelBackground`, `dynare.blockTint.subtleBackground`, `dynare.effectiveModel.macroBackground`, and `dynare.diff.changedForeground`.
