# Macro processor (macro processing language)

Read this when the task involves multi-country or multi-sector models, switching between model variants,
equations generated in loops, splitting a model into files, or endogenizing parameters. It covers macro
variable types and operators, every `@#` directive, comprehensions, the typical uses, and the
model-editing commands that go with them.

The macro processor is a **separate** component of the Dynare preprocessor. It runs before the parser:
it expands a `.mod` file with macros into a `.mod` file without macros, then passes that to the parser.
**It only does text substitution** (like the C preprocessor or PHP) and knows nothing about model
variables or MATLAB variables (manual, "Macro processing language").

Uses: modular files, loops that copy blocks of equations, conditional inclusion, indexed sums or
products, endogenizing parameters (variable flipping).

See the expanded text:

- Official Dynare: `dynare FILENAME savemacro` writes `FILENAME_macroexp.mod` (`savemacro=NAME` sets
  the name); `onlymacro` stops after the macro processor; `linemacro` keeps `@#line` markers in the
  output (manual, "Running Dynare").
- Dygnosis: `dynare_expand` returns the text after include and macro expansion, before Dynare's
  transformations, with a `complete` flag; when expansion is incomplete it withholds the counts.
  `dynare_model_info` with `sections: ["sources"]` on a map or disk source lists the include targets
  and companion files and whether each one resolved.
  See `references/dygnosis-workflow.md`.

Language (R1): macro directives and macro expressions are ASCII keywords. Identifiers that macros
generate (`GDP_@{co}`) are English ASCII like any other identifier; text in the user's language goes
only in comments, labels and descriptions. Comment rules: a `@#` directive after `//` is **not**
interpreted. `@{…}` **is** evaluated inside `//` and `%` comments, and inside quotes. A `@#`
directive at the start of a line inside a `/* */` block comment **is** interpreted (historical
behavior; the manual says not to rely on it). A substitution is ordinary model text after that:
`var y@{""}z` is the name `yz`, and a substituted `/*` or `*/` opens or closes a comment. Generated
`@#` and `@{` are not executed again.

## Where macro expressions go

- **Inside a macro directive**, directly (the expression of `@#if`, `@#define`).
- **In the body of the `.mod` file** as `@{expression}`: the macro processor substitutes the value.
  Example: with `country="US"`, `var GDP_@{country};` expands to `var GDP_US;`.

Directives start with `@#` and usually take exactly one line; two backslashes `\\` at the end of a line
continue the directive on the next line. A `//` comment after those backslashes is not part of the
expression. One backslash does not continue the line.

## Macro variable types and operators

The macro processor keeps its own variable table, separate from model variables. Types: **boolean,
real, string, tuple, function, array**.

- **Boolean**: comparison `== !=`; logical `&& || !`.
- **Real**: arithmetic `+ - * / ^`; comparison `< > <= >= == !=`; logical `&& || !`.
  - Ranges with step 1: `1:4` = `[1,2,3,4]`; `[1:4]` is a nested array `[[1,2,3,4]]`. Custom step:
    `6:-2.1:-1` = `[6,3.9,1.8,-0.3]`.
  - Functions: `max min mod exp log ln log10 sin cos tan asin acos atan sqrt cbrt sign floor ceil
    trunc erf erfc gamma lgamma round normpdf normcdf` (`ln` is an alias for `log`).
- **String**: double quotes `"name"`; comparison `< > <= >= == !=`; concatenation `+`; substring
  `s[3]`, `s[4:6]`; function `length`.
- **Tuple**: parentheses `(a,b,c)`; comparison `== !=`; function `length`. `isempty` tests arrays and tuples. `empty` is not a macro function.
- **Array**: brackets `[1,[2,3],4]`, `["US","FR"]`.
  - Comparison `== !=`; element `v[2]`; concatenation `+`; union `|`; intersection `&`; difference `-`; Cartesian product
    `*`; Cartesian power `^N`; subarray `v[4:6]`; membership `"b" in ["a","b","c"]` (returns 1);
    functions `isempty sum length`.

### Comprehensions (build an array from an array)

```
[ i in 1:5 when mod(i,2) == 0 ]        // filter -> [2, 4]
[ i^2 for i in 1:5 ]                    // map -> [1, 4, 9, 16, 25]
[ i^2 for i in 1:5 when mod(i,2) == 0] // filter + map -> [4, 16]
[ (j, i+1) for (i,j) in (1:2)^2 ]      // -> [(1,2),(2,2),(1,3),(2,3)]
```

### Type checks and casts

- Checks: `isboolean isreal isstring istuple isarray` (`isreal("str")` -> false).
- Casts: `(bool) -1.1` -> true, `(real) "2.2"` -> 2.2, `(array) 4.4` -> `[4.4]`, `(real) [5.5]` -> 5.5;
  `(real) [6.6,7.7]` -> error. Casts work inside expressions: `(string) (3+4)` -> `"7"`,
  `(array) 5 + (array) 6` -> `[5,6]`.

## Directives

### `@#include` / `@#includepath`: file inclusion (modular files)

```
@#includepath "/path/to/modfiles"   // add a search path
@#include "modelcomponent.mod"      // insert the file's text here (same as copy and paste)
```

Includes can be nested. The file is looked up in the current directory first, then in the paths given
with `-I` on the command line, then in the `@#includepath` paths.

Dygnosis: a target that cannot be found is E061 (Dynare refuses with `Could not open F`) and stops
that root, so later echoes, includes, and equations are not produced. An include expression can
name a different file on each loop pass; each executed file is part of the model, and a file in a
branch that does not run is not read. Recursive includes can re-enter a file
while macro values change; execution remains bounded. For a helper used by
several models, pass the intended model root to MCP. In VS Code, use
**Dygnosis: Choose model owner** to select its editor context. When an include target is generated by a script (for example `model_params.inc`), generate it
before you run Dygnosis or Dynare.

### `@#define`: define a macro variable or macro function

```
@#define flag                     // = true
@#define x = 5                    // real
@#define y = "US"                 // string
@#define v = [1, 2, 4]            // real array
@#define w = ["US", "EA"]         // string array
@#define z = 3 + v[2]             // = 5
@#define t = ("US" in w)          // = true
@#define f(x) = " " + x + y       // function f: returns ' ' + x + 'US'
```

A macro function is evaluated when it is called, not when it is defined. In the file body, get a value
with `@{...}`: `A = @{y[i] + f("D")};`.

### `@#if` / `@#ifdef` / `@#ifndef` / `@#elseif` / `@#else` / `@#endif`: conditional inclusion

Only the branch whose condition is true is output. `@#if` takes zero or more `@#elseif` and an optional
`@#else`.

```
@#define linear_mon_pol = false    // 0 is the same as false
...
model;
@#if linear_mon_pol
   i = w*i(-1) + (1-w)*i_ss + w2*(pie - piestar);
@#else
   i = i(-1)^w * i_ss^(1-w) * (pie/piestar)^w2;
@#endif
...
end;
```

- `@#ifdef X` is true when `X` is defined, whatever its value; `@#ifndef X` is true when `X` is not yet
  defined.
- In `@#elseif`, test definition with `defined(X)`: `@#elseif !defined(X)`.
- **Real as boolean**: a real result counts as false when 0 and true otherwise.
- **Compare floating-point values with a tolerance**: `exp(log(5)) == 5` is false; write
  `exp(log(5)) > 5-1e-14 && exp(log(5)) < 5+1e-14`.

### `@#for ... @#endfor`: loops

A loop can enclose variable and parameter declarations and computing tasks, **but not a whole model
declaration**. Put the loop inside the `model` block around equations.

```
model;
@#for country in ["home", "foreign"]
   GDP_@{country} = A * K_@{country}^a * L_@{country}^(1-a);
@#endfor
end;
// expands to GDP_home = ...; and GDP_foreign = ...;
```

With a `when` filter, tuples and a Cartesian product:

```
@#define countries = ["US", "FR", "JA"]
@#define nth_co = "US"
model;
@#for co in countries when co != nth_co
   (1+i_@{co}) = (1+i_@{nth_co}) * E_@{co}(+1) / E_@{co};   // UIP
@#endfor
   E_@{nth_co} = 1;
end;

@#for (i, j) in ["GDP"] * ["home", "foreign"]
   @{i}_@{j} = A * K_@{j}^a * L_@{j}^(1-a);
@#endfor
```

### `@#echo` / `@#error` / `@#echomacrovars`: debugging

```
@#echo "some message"          // print the expression; a string prints without quotes
@#error "abort message"        // print and stop
@#echomacrovars A C D          // print the current values of these macro variables / functions
@#echomacrovars(save) A        // save them in options_.macrovars_line_<line number>
```

### Macro errors in Dygnosis

- E062: an `@#if` or `@#for` without its closing directive, an empty loop body, or an incomplete
  macro function definition.
- E063: `Unknown variable NAME` or `Unknown function NAME` in a macro expression.
- E064: an active `@#error` directive was reached.
- E285: a macro operator received incompatible operand types.
- I211: expansion is incomplete. Read the returned cause and typed limit, when
  present. Counts and edits that need complete expansion are withheld.
  Supported math, ranges, casts, collections, comprehensions, include expressions
  and terminating recursive includes expand.

MCP model-analysis requests accept `macro_work_limit`. Omission uses the engine
default. If the actual stop is `iteration work`, rerun with a larger finite
whole-number value accepted by the tool schema. The VS Code setting is
`dynare.macroWorkLimit`, resolved for the selected model root. Output, source,
depth and individual-value bounds remain separate; a larger work allowance
does not raise them. Use the official preprocessor's `savemacro` when the needed
expansion exceeds those bounds.

`@#echomacrovars` takes nothing, a name list, `(save)`, or `(save)` plus a name
list. `@#line` takes a quoted file name and a line number and does not change
later diagnostic file names.

## Typical uses

### Modular files (`@#include`)

Split the model into `modeldesc.mod` (variable declarations, model equations, shock declarations),
`simul.mod` (includes `modeldesc.mod`, calibrates the parameters, runs `stoch_simul`) and `estim.mod`
(includes `modeldesc.mod`, declares priors, runs `estimation`). Run Dynare on `simul.mod` or
`estim.mod`; the model is written once.

### Indexed sums and products (moving average)

```
@#define window = 2
var x MA_x;
model;
MA_x = @{1/(2*window+1)}*(
@#for i in -window:window
   +x(@{i})
@#endfor
   );
end;
// expands to MA_x = 0.2*( +x(-2) +x(-1) +x(0) +x(1) +x(2) );
```

### Multi-country models

```
@#define countries = ["US", "EA", "AS", "JP", "RC"]
@#define nth_co = "US"
@#for co in countries
   var Y_@{co} K_@{co} L_@{co} i_@{co} E_@{co};
   parameters a_@{co};
@#endfor
model;
@#for co in countries
   Y_@{co} = K_@{co}^a_@{co} * L_@{co}^(1-a_@{co});
@#if co != nth_co
   (1+i_@{co}) = (1+i_@{nth_co}) * E_@{co}(+1) / E_@{co};   // UIP
@#else
   E_@{co} = 1;
@#endif
@#endfor
end;
```

See `<dynare-root>/examples/macroprocessor/bkk_1992.mod` (multi-country RBC that shows the macro
processor).

### Endogenizing parameters (variable flipping, a calibration technique)

To pin down a share parameter `alpha` from a steady-state target such as the labor share `lab_rat`:
during the steady-state computation, make `alpha` endogenous and `lab_rat` a parameter with an
economically sensible value; the solver then finds the implied `alpha` (manual, "Endogeneizing
parameters"). Switch the declarations with a macro flag `@#if steady`:

```
// in the model declaration file modeqs.mod:
@#if steady
   var alpha;
   parameters lab_rat;
@#else
   parameters alpha;
   var lab_rat;
@#endif
```

- `steadystate.mod` starts with `@#define steady = 1` and `@#include "modeqs.mod"`, sets the parameters
  (including `lab_rat`, not `alpha`), computes the steady state with guess values (including `alpha`),
  and saves parameters and steady state with `save_params_and_steady_state`.
- `simulate.mod` starts with `@#define steady = 0` and `@#include "modeqs.mod"`, loads them with
  `load_params_and_steady_state`, and runs the simulations.
- `change_type` (below) is the alternative that changes types inside one file.

See `references/steady-state.md` for the steady-state side.

### MATLAB loops versus macro loops

To run the same computation for several parameter values, a MATLAB/Octave loop with
`set_param_value` keeps the loop in MATLAB and suits many iterations. A macro loop unrolls the
iterations in the expanded file. Check `info(1)==0` after each computation so you do not reuse stale
results (manual, "MATLAB/Octave loops versus macro processor loops").

## Course examples (Pfeifer Dynare course, run locally, first reference)

Chapters 2 (preprocessor) and 3 (macro processor) of the course teach with inline slide snippets and
have no standalone `.mod` files. The two most useful macro patterns have **complete, runnable** examples
in other chapters; read them to see how switches and includes work in practice:

| Use | Course example (local path) | What it shows |
| --- | --------------------------- | ------------- |
| `@#if` / `@#else`: **several variants in one file** | `Dynare_Course/Chapter_13_optimal_policy/Ramsey_Example_macroexp.mod` (expanded copy; original `<dynare-root>/examples/optimal_policy/nk_ramsey_osr.mod`) | macro switches `Optimal_policy`, `Ramsey`, `Efficent_steady_state`, `Estimation_under_Ramsey` select a fixed Taylor rule, OSR or Ramsey for one model. The course file is `savemacro` output and holds only the OSR branch, with no `@#` left; read the original for the switches |
| `@#include`: **shared equations** | `Dynare_Course/Chapter_11_perfect_foresight/rbc_det1..5.mod` + `rbc_model_eq.inc` | model equations in one `.inc`; several experiment files `@#include` it, so an equation change happens in one place |
| `@#include`: **shared settings** | `Dynare_Course/Chapter_09_Method_of_Moments/RBC_MoM_*.mod` + `RBC_MoM_common.inc` | the GMM and SMM files share `RBC_MoM_common.inc`; only the main file changes the method |

These are the standard ways to remove duplication with the macro processor. For model variants (Calvo
versus Rotemberg pricing, several countries, several policy regimes), use `@#if` switches and shared
`@#include` equations; do not copy the whole `.mod` file.

## Known issue: workspace struct fields in the `.mod` file (`pp.x`, E275)

Dynare refuses a namespace-qualified symbol such as `alppha = pp.alppha;` in a parameter assignment or
`var eps_z = pp.sig_z^2;` in a `shocks` block (`Namespace-qualified symbol pp.alppha not allowed in this
context`; Dygnosis E275). Workaround: the driver script writes every value as a numeric assignment to an
include file, and the `.mod` file pulls it in with `@#include`:

```dynare
parameters alppha betta ... sig_z ...;   // declare first
@#include "model_params.inc"             // numeric literals, one assignment per line
...
shocks; var eps_z = sig_z^2; end;        // use the declared parameter, not pp.sig_z
```

The driver code and a worked example are in `references/known-issues.md`, entry "Parameter
initialization: `Namespace-qualified symbol pp.x not allowed in this context`".

## Related model-editing commands

These are ordinary Dynare commands, not macro directives, but they serve the same purpose: model
variants from one source (manual, "Variable declarations" and "Model declaration").

### `change_type` and `var_remove`

```dynare
change_type(var) alpha beta;        // parameters alpha, beta become endogenous
change_type(parameters) y w;        // endogenous y, w become parameters
```

The effect is **global**: the type change applies after and also before the command. With a macro flag
`@#if steady` in a separate calibration file, it is the usual way to flip variables for steady-state
calibration (pin down a structural parameter such as `alpha` from a target such as the labor share).
`var_remove X;` removes a variable or parameter; removing a name already used in an equation or
elsewhere is an error.

### On-the-fly declarations (no declaration at the top)

- Declare an endogenous variable in an equation tag: `[endogenous='c']`.
- Or add a suffix in an equation: `c|e` (endogenous), `eps|x` (exogenous), `alppha|p` (parameter). Only
  on contemporaneous variables; the suffix need not be on the first occurrence.

```dynare
model;
[endogenous='k',name='law of motion of capital']
k(+1) = invest|e + (1-delta|p)*k;
y|e = k^alppha|p;
end;
delta = 0.025;  alppha = 0.36;
```

(The manual's version of this example uses `i` and `alpha`; renamed here for R5. The `k(+1)` timing is
the manual's; follow the timing convention of R2 in your own model.)

### Remove or replace equations by tag (for variants)

- `model_remove('eq:name', tag = 'val', [ name = 'x', bar = 'baz' ]);` removes the equations with those
  tags. A plain quoted string matches the `name` tag; tag values are quoted. Each removed equation needs
  an `endogenous` tag or a single endogenous variable on its left-hand side. That variable becomes
  exogenous if it is still used in the model, otherwise it is removed.
- `model_replace('dummy'); ...new equations... end;` removes the tagged equations and adds the new ones;
  no variable is removed or changes type.
- `model_options(...)` takes the options of `model` and applies them to the whole model when there are
  several `model` blocks.

These complement the command-line options `exclude_eqs` / `include_eqs` (`references/debugging.md`).

## Command-line macro definitions and include paths

Nested includes use the model root's directory as the invocation directory.
Relative filenames are searched there, then in configured search paths, then
in paths added by executed `@#includepath` directives. Relative paths added
by a nested directive also use the invocation directory. A child file's
directory is not searched automatically.

Use `dynare_model_info` with `include_position: {"file":"parts/block.inc","line":4,"column":1}`
to inspect the resolution of a written directive. Keep the same source and
analysis choices as the model request. Read the ordered attempts and execution
coverage when a directive runs more than once or its target is unavailable.
Use `dynare_expand` with `written_position` to find generated occurrences of
written text. A loop can produce several matches. For declarations in inactive
includes or branches, use `dynare_symbol_info` with `view: "source"` and a
name selector. See [the Dygnosis workflow](dygnosis-workflow.md).

`-DA=true`, `'-DB="a string"'`, `-DC=[1,2,3]` define macro variables; `-I<path>` adds an `@#include`
search path that is searched before the `@#includepath` paths. `savemacro` shows the expanded result
(manual, "Running Dynare").
