# Follow equations and names

Navigation works across the active model and its `@#include` files.

## Definitions, references, and rename

- **Definition and declaration:** Hover a symbol for its summary, then right-click and choose **Go to Definition** or **Peek Definition**.
- **All uses:** Choose **Find All References** to list uses across the model and its includes.
- **Rename:** Place the cursor on a symbol and press `F2` (or choose **Rename symbol** from the editor context menu). Rename updates the model, its includes, and other known models that share those files, including symbol names inside equation `endogenous` and `mcp` tags. It leaves equation `name` tags, `long_name` labels, and MATLAB `.m` files unchanged.

## Dependencies, equations, and folding

- **Call Hierarchy:** Right-click a symbol or equation and choose **Show Call Hierarchy** (pick the target if prompted). Use **Show Incoming Calls** to see equations that use a symbol, or **Show Outgoing Calls** to see the declared symbols an equation uses. For an equation fragment, outgoing calls cover the displayed fragment.
- **Jump to equation:** Use [Jump to equation...](model-and-includes.md#equations) to search and open counted equations, including repeated macro copies.
- **Code folding:** Use the editor gutter arrows to fold Dynare blocks, `@#for` loops, `@#if` branches, and multiline declarations or commands.

## Outline

Open **Outline** in Explorer or use editor **breadcrumbs** to browse a file's structure:

- Run **Go to Symbol in Editor...** to search declarations, blocks, commands, or equations in the current file.
- Run **Go to Symbol in Workspace...** to search across analyzed models.
- Choose which sections appear in [Dynare › Outline: Sections](settings:dynare.outline.sections) and toggle equation numbers in [Dynare › Outline: Equation Numbers](settings:dynare.outline.equationNumbers).

Macro branches (`@#if`) and `@#for` loops follow the active analysis configuration. Use **Filter Outline by macro activity** in the Outline toolbar or Command Palette to switch between **Active**, **Inactive**, and **Both** for the open model. Set the default in [Dynare › Outline: Activity](settings:dynare.outline.activity).

## Inactive source

Declarations and equations inside inactive `@#if` branches or `@#for` loops can still appear in **Outline**, without active equation numbers.

To jump to a symbol declared only inside an inactive branch, place the cursor on its name and run **Dygnosis: Find declarations across macro branches…** from the Command Palette or editor context menu. To analyze a different branch, see [Choose the analysis configuration](effective-model.md#choose-the-analysis-configuration).

## Model-local variables

For a model-local variable (`#name = expression;`):

- **Go to Definition** opens the `#name` definition.
- **Go to Declaration** opens an explicit `model_local_variable` declaration when present.
- **Find All References** and **Rename symbol** stay scoped to the local variable's model or heterogeneity dimension.
