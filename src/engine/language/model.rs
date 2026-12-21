//! Parsed `.mod` model. This is the seam diagnostic families and transports share.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::engine::language::expr::{ExprArena, ExprId, IdentRef};
use crate::engine::language::intern::{Interner, Name};
use crate::engine::language::span::Span;

#[derive(Clone, Debug)]
pub struct Decl {
    /// Position in the expanded token stream; original source spans may repeat.
    pub parse_order: usize,
    /// Length of type history when this name slot was parsed, before later
    /// macro iterations or directives could change its type.
    pub symbol_type_context: SymbolContext,
    pub name: Name,
    pub span: Span,
    pub long_name: Option<String>,
    /// Text inside a written `$…$` after this name. Absent when none was written.
    pub tex_name: Option<String>,
    pub log_transform: bool,
    /// `heterogeneity=<symbol>` on the declaration: the dimension name and the
    /// value identifier's span.
    pub heterogeneity: Option<(Name, Span)>,
}

/// Presentation records of existing parser surfaces. Order is execution order,
/// never a sort by written spans (which macro copies can share).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatementKind {
    Declaration,
    Dimension,
    Assignment,
    Command,
    Block,
}

impl StatementKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Declaration => "declaration",
            Self::Dimension => "dimension",
            Self::Assignment => "assignment",
            Self::Command => "command",
            Self::Block => "block",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssignmentIndex {
    Parameter(usize),
    Helper(usize),
}

#[derive(Clone, Debug)]
pub struct Statement {
    pub id: usize,
    pub kind: StatementKind,
    pub name: String,
    pub token_range: Range<usize>,
    pub opener_range: Range<usize>,
    /// First parsed token, retained separately from the full construct span.
    /// Synthesized macro text still needs a written-source mapping proof.
    pub keyword_span: Span,
    pub span: Span,
    pub complete: bool,
    pub category: Option<String>,
    pub subtype: Option<String>,
    pub dimension: Option<String>,
    pub assignment: Option<AssignmentIndex>,
    /// A retained scalar MATLAB helper assignment, not a Dynare command.
    pub native: bool,
}

/// Opaque native text is an execution barrier, not a Dynare command.
#[derive(Clone, Debug)]
pub enum ExecutionStep {
    Statement(usize),
    Opaque(Span),
}

#[derive(Clone, Debug)]
pub struct WrittenDeclaration {
    pub statement_id: usize,
    pub written_kind: String,
    pub declaration: Decl,
    pub token_range: Range<usize>,
}

/// Includes rows later removed/replaced, for file-local written structure.
#[derive(Clone, Debug)]
pub struct WrittenEquation {
    pub statement_id: usize,
    pub equation: Equation,
    pub token_range: Range<usize>,
    pub dimension: Option<Name>,
}

/// An already parsed declaration/assignment target, kept by execution token
/// position so macro copies cannot be recovered by matching written spans.
#[derive(Clone, Debug)]
pub struct WrittenWrite {
    pub name: Name,
    pub token_range: Range<usize>,
}

/// Direct existing-reader proof for one selected setting, never a span match.
#[derive(Clone, Debug)]
pub(crate) struct SettingReceipt {
    pub tokens: Range<usize>,
    pub option_list: Option<Range<usize>>,
}

/// A private receipt recorded at an existing named producer's push site.
#[derive(Clone, Debug)]
pub(crate) struct RetainedFactReceipt {
    pub parse_order: usize,
    pub claims: Vec<Range<usize>>,
}

/// One name of a `heterogeneity_dimension` statement, file order (one record
/// per name, each carrying the whole statement's span).
#[derive(Clone, Debug)]
pub struct HeterogeneityDimension {
    pub parse_order: usize,
    pub name: Name,
    pub name_span: Span,
    /// Statement keyword through `;`.
    pub span: Span,
}

/// One `model(heterogeneity=d); … end;` block. The written equations live
/// here; `Model::equations` stays the aggregate-written list.
#[derive(Clone, Debug)]
pub struct HeterogeneousModelBlock {
    /// The dimension name and its identifier span in the opener.
    pub dimension: Name,
    pub dimension_span: Span,
    /// Opener through `end;`.
    pub span: Span,
    /// The body's written equations, in file order, tags and `#` locals included.
    pub equations: Vec<Equation>,
}

/// Which `heterogeneity_*` command a record is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeterogeneityCommandKind {
    LoadSteadyState,
    ComputeSteadyState,
    Solve,
    Simulate,
}

/// One `heterogeneity_load_steady_state` / `heterogeneity_compute_steady_state` /
/// `heterogeneity_solve` / `heterogeneity_simulate` statement.
#[derive(Clone, Debug)]
pub struct HeterogeneityCommand {
    pub kind: HeterogeneityCommandKind,
    /// Command spelling as written.
    pub command: String,
    /// Command keyword through the terminating `;`.
    pub span: Span,
    /// Written options with their name/value spans.
    pub options: Vec<HeterogeneityOption>,
    /// `heterogeneity_simulate`'s trailing symbol list, source order.
    pub simulate_names: Vec<(Name, Span)>,
}

/// One written option of a `heterogeneity_*` command.
#[derive(Clone, Debug)]
pub struct HeterogeneityOption {
    /// Option name as written, including its case.
    pub name: String,
    pub name_span: Span,
    /// `name=value`: the raw value text and its span. `None` for a bare flag.
    pub value: Option<(String, Span)>,
}

#[derive(Clone, Debug)]
pub struct SteadyStateTarget {
    pub name: Name,
    pub span: Span,
    /// Type table after the RHS and before registering this output name.
    pub symbol_type_context: SymbolContext,
    /// The RHS and delimiter completed before this output's driver action.
    pub(crate) action_attempted: bool,
}

#[derive(Clone, Debug)]
pub struct Equation {
    /// Expanded token position, retained through removal and replacement.
    pub parse_order: usize,
    pub text: String,
    pub name: String,
    pub span: Span,
    pub lhs: String,
    pub rhs: String,
    pub lhs_expr: Option<ExprId>,
    pub rhs_expr: Option<ExprId>,
    /// Scalar or bracketed outputs of a steady-state assignment, in written order.
    /// Other equation domains leave this empty. Multiple outputs have no scalar LHS.
    pub steady_state_targets: Vec<SteadyStateTarget>,
    /// `#name = expr` model-local (parser bumped `Hash`).
    pub is_local: bool,
    /// Same Hash-token flag; duplicate-`#` E030 walks this field.
    pub model_local: bool,
    /// Leading `[...]` contained a bare `static` token.
    pub static_tag: bool,
    /// Leading `[...]` contained a bare `dynamic` token.
    pub dynamic_tag: bool,
    /// Lowercased `static` / `dynamic` from leading `[…]` tags (E050 tag class).
    pub tags: Vec<String>,
    /// Every `[key]` / `[key=value]` on this equation. Flag tags store `""`.
    pub tag_map: BTreeMap<String, String>,
    /// Tag keys that appeared twice on this equation (`[name='a', name='b']`).
    pub tag_twice: Vec<(String, Span)>,
    pub complementarity: Option<Complementarity>,
    /// Expanded-token indexes of this equation execution, excluding the eaten
    /// semicolon. Empty means the execution was not recorded. A raw written
    /// span is not a substitute: it can cover a discarded macro branch.
    pub active_tokens: Range<usize>,
}

/// The four top-level semi-structural model commands. Their option sets differ
/// in Dynare's grammar, so a command keeps its kind as well as its written rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SemiStructuralKind {
    VarModel,
    TrendComponentModel,
    VarExpectationModel,
    PacModel,
}

impl SemiStructuralKind {
    pub(crate) fn source_kind(self) -> &'static str {
        match self {
            Self::VarModel => "var_model",
            Self::TrendComponentModel => "trend_component_model",
            Self::VarExpectationModel => "var_expectation_model",
            Self::PacModel => "pac_model",
        }
    }
    pub(crate) fn option_can_repeat(self, name: &str) -> bool {
        let name = name.to_ascii_lowercase();
        match self {
            Self::VarExpectationModel => matches!(name.as_str(), "expression" | "discount"),
            Self::PacModel => matches!(name.as_str(), "growth" | "auxname" | "kind"),
            _ => false,
        }
    }
}

/// A grammar-completed name candidate. Typed owners select the successful
/// driver callback before analysis publishes its accepted binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum NamedSlotKind {
    Dimension,
    Database,
    Model(SemiStructuralKind),
    AuxiliaryModel(SemiStructuralKind),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NamedSlotOwner {
    DimensionDeclaration,
    DatabaseDeclaration,
    DimensionLookup,
    DatabaseReference,
    HeterogeneousShock(usize),
    ModelCommand(usize),
    ModelOperator(usize),
    PacTargetInfo,
}

#[derive(Clone, Debug)]
pub(crate) struct NamedSlot {
    pub kind: NamedSlotKind,
    pub name: Name,
    pub span: Span,
    pub order: usize,
    pub declaration: bool,
    pub owner: NamedSlotOwner,
    pub callback_order: usize,
}

/// A named subsample operand, captured with its accepted head and token order.
#[derive(Clone, Debug)]
pub(crate) struct SubsampleUse {
    pub statement: usize,
    pub head: DottedHead,
    pub name: Name,
    pub span: Span,
    pub order: usize,
    /// Body forms look up a subsample; prior/options copies do not.
    pub checked: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct FunctionCall {
    pub expr: ExprId,
    pub callback_order: usize,
    pub span: Span,
    pub order: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct SteadyStateAction {
    pub order: usize,
    pub span: Span,
    pub exogenous: Vec<Name>,
}

#[derive(Clone, Debug)]
pub struct SemiStructuralCommand {
    pub(crate) callback_completed: bool,
    pub(crate) parse_order: usize,
    pub(crate) active_tokens: Range<usize>,
    pub symbol_type_context: SymbolContext,
    pub kind: SemiStructuralKind,
    pub span: Span,
    pub options: Vec<SemiStructuralOption>,
}

#[derive(Clone, Debug)]
pub struct SemiStructuralOption {
    pub(crate) callback_order: usize,
    /// Option word as written, including its case.
    pub name: String,
    pub span: Span,
    pub value: SemiStructuralValue,
}

#[derive(Clone, Debug)]
pub enum SemiStructuralValue {
    Flag,
    Symbol {
        name: Name,
        span: Span,
    },
    /// `eqtags` and `targets` are lists of quoted equation-tag strings.
    Tags(Vec<(String, Span)>),
    Expression(WrittenExpression),
    Integer {
        text: String,
        span: Span,
    },
    Horizon {
        first: String,
        last: String,
        span: Span,
    },
    Kind {
        text: String,
        span: Span,
    },
}

#[derive(Clone, Debug)]
pub struct WrittenExpression {
    pub symbol_type_context: SymbolContext,
    pub text: String,
    pub span: Span,
    pub expr: Option<ExprId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamedModelOperatorKind {
    VarExpectation,
    PacExpectation,
    PacTargetNonstationary,
}

#[derive(Clone, Debug)]
pub struct NamedModelOperator {
    pub(crate) keyword_order: usize,
    pub(crate) callback_order: usize,
    pub(crate) scope: crate::engine::language::constructor::DataTreeScope,
    pub kind: NamedModelOperatorKind,
    pub name: Name,
    pub operator_span: Span,
    pub name_span: Span,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct PacTargetInfoBlock {
    pub(crate) parse_order: usize,
    pub(crate) active_tokens: Range<usize>,
    pub(crate) target_tokens: Vec<Range<usize>>,
    pub name: Name,
    pub name_span: Span,
    pub span: Span,
    pub rows: Vec<PacTargetInfoRow>,
}

#[derive(Clone, Debug)]
pub enum PacTargetInfoRow {
    Target(WrittenExpression),
    AuxnameTargetNonstationary { name: Name, span: Span },
    Component(PacTargetComponent),
}

#[derive(Clone, Debug)]
pub struct PacTargetComponent {
    pub(crate) active_tokens: Range<usize>,
    pub(crate) expression_tokens: Range<usize>,
    /// Retained `component` token; the full span remains the analysis range.
    pub keyword_span: Span,
    pub component: WrittenExpression,
    pub rows: Vec<PacTargetComponentRow>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum PacTargetComponentRow {
    Growth(WrittenExpression),
    Auxname { name: Name, span: Span },
    Kind { text: String, span: Span },
}

#[derive(Clone, Debug)]
pub struct DeterministicTrendsBlock {
    pub(crate) parse_order: usize,
    pub(crate) active_tokens: Range<usize>,
    pub span: Span,
    pub rows: Vec<DeterministicTrendRow>,
}

#[derive(Clone, Debug)]
pub struct DeterministicTrendRow {
    pub(crate) callback_order: usize,
    pub name: Name,
    pub name_span: Span,
    pub expression: WrittenExpression,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct ObservationTrendRow {
    pub name: Name,
    pub name_span: Span,
    pub expression: WrittenExpression,
    pub span: Span,
}

/// One `model_remove` / `model_replace` statement and what it matched.
#[derive(Clone, Debug)]
pub struct EquationSurgery {
    /// Direct accepted opener receipt; source spans do not identify execution.
    pub(crate) parse_order: usize,
    pub(crate) opener_tokens: std::ops::Range<usize>,
    /// Keyword span of the statement.
    pub span: Span,
    /// `true` for a `model_replace` block.
    pub replace: bool,
    /// The tag sets the statement listed; a set matches when every pair matches.
    pub tag_sets: Vec<Vec<(String, String)>>,
    /// Tag sets that matched no equation.
    pub unmatched: Vec<Vec<(String, String)>>,
    /// Keys listed twice inside one bracketed set.
    pub tag_twice: Vec<(String, Span)>,
    /// The equations it removed, in file order.
    pub removed: Vec<RemovedEquation>,
}

/// An equation a surgery statement removed.
#[derive(Clone, Debug)]
pub struct RemovedEquation {
    /// The equation as parsed, with its tags and spans.
    pub equation: Equation,
    /// 1-based position in the equation list before the statement ran.
    pub number: usize,
    /// The endogenous the equation names: its `endogenous` tag value, or the
    /// single endogenous symbol on its left side. `None` when it names none.
    pub endogenous: Option<String>,
}

/// One name a `model_remove` took out of the model, with that statement's position and
/// which way it left.
#[derive(Clone, Copy, Debug)]
pub struct SurgeryExit {
    pub name: Name,
    /// Span of the removal statement.
    pub statement: Span,
    pub kind: SurgeryKind,
}

/// An initval/endval assignment that model_remove pruned after excluding its name.
#[derive(Clone, Copy, Debug)]
pub struct PrunedInitialization {
    pub name: Name,
    pub span: Span,
    pub block: &'static str,
    pub removal_kind: &'static str,
    /// Index of the type change in parser execution order. Source spans can
    /// repeat when a macro loop expands one written line more than once.
    pub removal_event: usize,
}

/// A symbol's type in Dynare's parser history. Written keyword spellings are
/// converted once on entry; compatibility queries keep their canonical spellings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SymbolKind {
    Var,
    Varexo,
    VarexoDet,
    Parameters,
    Epilogue,
    TrendVar,
    LogTrendVar,
    ExternalFunction,
    ModFileLocal,
    DatabaseVariable,
    ModelLocalVariable,
    Excluded,
}

impl SymbolKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Var => "var",
            Self::Varexo => "varexo",
            Self::VarexoDet => "varexo_det",
            Self::Parameters => "parameters",
            Self::Epilogue => "epilogue",
            Self::TrendVar => "trend_var",
            Self::LogTrendVar => "log_trend_var",
            Self::ExternalFunction => "external_function",
            Self::ModFileLocal => "mod_file_local",
            Self::DatabaseVariable => "database_variable",
            Self::ModelLocalVariable => "model_local_variable",
            Self::Excluded => "excluded",
        }
    }

    pub(crate) fn declaration_keyword(keyword: &str) -> Self {
        match keyword {
            "var" => Self::Var,
            "varexo" => Self::Varexo,
            "varexo_det" => Self::VarexoDet,
            "parameters" => Self::Parameters,
            "model_local_variable" => Self::ModelLocalVariable,
            _ => unreachable!("not a declaration keyword: {keyword}"),
        }
    }
}

/// A position in symbol history, captured during parser execution. This is
/// distinct from a written byte offset, which macro copies can share.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SymbolContext(usize);

/// Parse-time facts for a single constructor read. The parser records
/// these together, in allocation order, before any later type changes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ConstructorReceipt {
    pub scope: crate::engine::language::constructor::DataTreeScope,
    pub symbols: SymbolContext,
    pub order: usize,
}

/// An identifier read by the MODEL_EXPRESSION grammar, with the symbol table
/// at that read. Later declarations and repeated macro spans cannot change it.
#[derive(Clone, Copy, Debug)]
pub struct ModelExpressionUse {
    /// Identifier token position in expanded parser execution order.
    pub parse_order: usize,
    /// Effective statement execution owning this read; macro spans can repeat.
    pub(crate) statement_id: usize,
    pub name: Name,
    pub span: Span,
    pub full_span: Span,
    pub timing: i32,
    pub context: SymbolContext,
    pub command: &'static str,
    pub(crate) scope: crate::engine::language::constructor::DataTreeScope,
}

/// An executed ordinary-expression constructor. Recovery may remove the
/// accepted use, but cannot remove this earlier diagnostic action.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OutsideExpressionCallback {
    pub name: Name,
    pub span: Span,
    pub context: SymbolContext,
    pub order: usize,
}

impl SymbolContext {
    pub(crate) fn index(self) -> usize {
        self.0
    }
}

/// One declaration or type change in expanded parser execution order.
#[derive(Clone, Copy, Debug)]
pub struct SymbolTypeEvent {
    pub name: Name,
    pub span: Span,
    pub kind: SymbolKind,
    pub changed: bool,
}

/// Original execution positions of parser tokens. Source spans cannot
/// distinguish repeated executions of a macro body. Only joins, splits
/// and removed tokens require a stored mapping.
#[derive(Clone, Debug)]
pub(crate) enum TokenOrigins {
    Identity(usize),
    Rewritten(Vec<Range<usize>>),
}

impl Default for TokenOrigins {
    fn default() -> Self {
        Self::Identity(0)
    }
}

impl TokenOrigins {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Identity(n) => *n,
            Self::Rewritten(ranges) => ranges.len(),
        }
    }

    pub(crate) fn get(&self, index: usize) -> Option<Range<usize>> {
        match self {
            Self::Identity(n) => (index < *n).then(|| index..index + 1),
            Self::Rewritten(ranges) => ranges.get(index).cloned(),
        }
    }

    pub(super) fn range(&self, index: usize) -> Range<usize> {
        self.get(index).expect("parser token has an origin")
    }

    pub(super) fn order(&self, index: usize) -> usize {
        self.range(index).start
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        (0..self.len()).map(|i| self.range(i))
    }

    pub(crate) fn parser_index(&self, order: usize) -> Option<usize> {
        match self {
            Self::Identity(n) => (order < *n).then_some(order),
            // Splitting a token can leave multiple overlapping ranges.
            Self::Rewritten(ranges) => ranges.iter().position(|range| range.contains(&order)),
        }
    }

    pub(super) fn splice(
        &mut self,
        range: Range<usize>,
        origins: impl IntoIterator<Item = Range<usize>>,
    ) {
        if let Self::Identity(n) = *self {
            *self = Self::Rewritten((0..n).map(|i| i..i + 1).collect());
        }
        if let Self::Rewritten(ranges) = self {
            ranges.splice(range, origins);
        }
    }
}

/// The parser and immutable snapshots can rely on execution order. Owned
/// parse results and clones allow in-place edits so they drop these facts.
#[derive(Debug, Default)]
pub(crate) struct ParseHistory {
    /// Direct literals changed since the previous parse, in source order.
    pub(crate) literal_edits: smallvec::SmallVec<[Span; 1]>,
    /// One-based links. Zero marks the end of a name's event history.
    latest: Vec<usize>,
    previous: Vec<usize>,
    /// A declaration followed an earlier type event of the same name.
    repeated_declaration: bool,
    /// First executed dimensioned declaration. Absent on editable models.
    pub(crate) dimensions: Option<HashMap<Name, SymbolContext>>,
    /// Statement ID to execution step, including opaque native barriers.
    statement_steps: Vec<usize>,
    /// Names surviving construction in a complete, immutable aggregate model.
    pub(crate) model_names: Option<HashSet<Name>>,
    /// These ranges belong to the final executed token stream. Editable
    /// models and copies must inspect their current tokens.
    pub(crate) assignment_context: Option<crate::engine::language::command_skip::AssignmentContext>,
    /// Indices in model_expression_uses whose symbol was local at the
    /// moment of the read. Clones rebuild from their current event history.
    pub(crate) local_reads: Option<Vec<usize>>,
    /// Names read by a complete, clean equation visibility check. Unlike
    /// model_names this includes written terms eliminated by construction.
    pub(crate) checked_reads: std::sync::OnceLock<Box<[bool]>>,
    /// Clean equation checks do not depend on the value of a direct
    /// calibration. A new parse or an editable clone starts unverified.
    pub(crate) unique_equations: std::sync::OnceLock<()>,
    pub(crate) checked_operators: std::sync::OnceLock<()>,
    pub(crate) checked_parameter_timing: std::sync::OnceLock<()>,
    /// Written run boundaries for a plain document. Independent of the
    /// value of a literal, but not of the spelling of command words.
    pub(crate) run_commands: std::sync::OnceLock<std::sync::Arc<[Span]>>,
    /// Accepted declaration and reference positions with no file or
    /// revision identity. The semantic view decides eligibility.
    pub(crate) ordinary:
        std::sync::OnceLock<std::sync::Arc<crate::engine::analysis::symbols::OrdinaryFacts>>,
}

impl Clone for ParseHistory {
    fn clone(&self) -> Self {
        Self::default()
    }
}

/// Which way a `model_remove` moved an endogenous out of the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurgeryKind {
    /// Still used somewhere: 7.1's exogenous.
    Exogenous,
    /// Nowhere else: 7.1's `excludedVariable`.
    Dropped,
}

#[derive(Clone, Debug)]
pub struct OccbinExpr {
    /// Binary constructor shape; `None` is not a BinaryOpNode.
    pub(crate) constructed_binary: Option<bool>,
    pub text: String,
    pub span: Span,
    pub expr: Option<ExprId>,
    /// Existing clause reader's expanded keyword/value/delimiter range.
    pub(crate) active_tokens: Range<usize>,
}

#[derive(Clone, Debug)]
pub struct OccbinConstraint {
    pub(crate) parse_order: usize,
    pub(crate) name_tokens: Range<usize>,
    pub(crate) callback_order: usize,
    pub(crate) symbol_type_context: SymbolContext,
    /// Every executed clause, including an overwritten duplicate.
    pub(crate) clauses: Vec<(&'static str, OccbinExpr)>,
    pub name: String,
    pub name_span: Span,
    pub bind: Option<OccbinExpr>,
    pub relax: Option<OccbinExpr>,
    pub error_bind: Option<OccbinExpr>,
    pub error_relax: Option<OccbinExpr>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Complementarity {
    pub text: String,
    pub span: Span,
    pub matched: Option<ComplementarityTriple>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComplementarityTriple {
    pub variable: String,
    pub lower_bound: Option<String>,
    pub upper_bound: Option<String>,
}

/// A name listed in `varobs`, with the identifier's span.
#[derive(Clone, Copy, Debug)]
pub struct ObservedVar {
    /// Type history when this row was parsed, including previous macro iterations.
    pub symbol_type_context: SymbolContext,
    pub name: Name,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EstimatedParamKind {
    Param,
    Stderr,
    Corr,
    Skew,
}

/// Symbol role seen when an estimated-parameter removal row is parsed.
/// Source spans can repeat under macro expansion, so this is captured in parse order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EstimatedNameRole {
    Unknown,
    Endogenous,
    Exogenous,
    Parameter,
    Other,
}

/// File-level optimal-policy command (`ramsey_model` / `ramsey_policy` /
/// `discretionary_policy` / `osr`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyCommand {
    RamseyModel,
    RamseyPolicy,
    DiscretionaryPolicy,
    Osr,
}

/// One `ramsey_model` / `ramsey_policy` / … statement, file order.
#[derive(Clone, Debug)]
pub struct PolicyCommandStatement {
    pub(crate) parse_order: usize,
    pub(crate) option_tokens: Option<Range<usize>>,
    pub(crate) owned_option_words: Vec<Range<usize>>,
    pub command: PolicyCommand,
    /// Command identifier through the statement `;`.
    pub span: Span,
    /// `planner_discount=` on this statement (`ramsey_model` / `ramsey_policy` only).
    pub planner_discount: Option<Span>,
    /// The discretionary command can initialize its discount parameter.
    pub discount_parameter_valid: bool,
    /// Whether the discount symbol already existed after reading these options.
    pub discount_symbol_existed: bool,
}

/// An instrument occurrence with the type it had when its command was parsed.
#[derive(Clone, Copy, Debug)]
pub struct PolicyInstrumentUse {
    pub(crate) parse_order: usize,
    pub name: Name,
    pub span: Span,
    pub command_span: Span,
    pub kind: Option<&'static str>,
    /// Statement identity in parser order; written spans may repeat in macros.
    pub command_index: usize,
}

/// Target type of a `change_type(…)` statement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeTypeKind {
    Parameters,
    Var,
    Varexo,
    VarexoDet,
}

/// One `change_type(type) name_list;` statement.
#[derive(Clone, Debug)]
pub struct ChangeTypeStmt {
    pub parse_order: usize,
    /// Names already declared in effective parser order, including generated names.
    pub known_names: Vec<Name>,
    /// Names already used before this type-change statement.
    pub used_names: Vec<Name>,
    pub new_type: ChangeTypeKind,
    /// Listed names with their identifier spans, source order.
    pub names: Vec<(Name, Span)>,
    /// Statement keyword through `;`.
    pub span: Span,
}

/// One `trend_var` / `log_trend_var` name.
#[derive(Clone, Debug)]
pub struct TrendVar {
    pub parse_order: usize,
    pub name: Name,
    pub span: Span,
    pub log_trend: bool,
    pub growth: Option<ExprId>,
}

/// One `var(deflator=…)` / `var(log_deflator=…)` / `var(log, deflator=…)` statement.
#[derive(Clone, Debug)]
pub struct NonstationaryVar {
    pub name: Name,
    pub span: Span,
    pub log_deflator: bool,
    pub log_option: bool,
    pub deflator: Option<ExprId>,
}

/// One `optim_weights` row: `symbol expr;` or `symbol, symbol expr;`.
#[derive(Clone, Debug)]
pub struct OptimWeight {
    pub(crate) active_tokens: Range<usize>,
    pub first: Name,
    pub first_span: Span,
    pub second: Option<Name>,
    pub second_span: Option<Span>,
    /// Types captured after the row's expression, in effective parser order.
    pub first_kind: Option<&'static str>,
    pub second_kind: Option<&'static str>,
    pub expr: Option<ExprId>,
    /// Whole row through `;`.
    pub span: Span,
}

/// One `ramsey_constraints` entry (one expression through `;`).
#[derive(Clone, Debug)]
pub struct RamseyConstraint {
    pub(crate) active_tokens: Range<usize>,
    pub(crate) callback_order: Option<usize>,
    pub(crate) parse_match: Option<crate::engine::language::constructor::ComplementarityMatch>,
    pub expr: Option<ExprId>,
    pub span: Span,
}

/// `first_deriv_provided` / `second_deriv_provided` value on `external_function`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DerivSpec {
    /// Bare option: the derivative is provided by the top-level function.
    Bare(Span),
    /// `=<name>`: another external function provides it.
    Named(Name, Span),
}

/// One `external_function(…)` statement.
#[derive(Clone, Debug)]
pub struct ExternalFunctionStmt {
    pub parse_order: usize,
    /// `name=` value and its span.
    pub name: Option<(Name, Span)>,
    /// `nargs=` value.
    pub nargs: Option<i32>,
    pub first_deriv: Option<DerivSpec>,
    pub second_deriv: Option<DerivSpec>,
    /// Statement keyword through `;`.
    pub span: Span,
}

/// One `symbol symbol;` row of an `init2shocks` block.
#[derive(Clone, Debug)]
pub struct Init2ShocksRow {
    /// Type history when this row was parsed, including previous macro iterations.
    pub symbol_type_context: SymbolContext,
    pub endo: Name,
    pub endo_span: Span,
    pub exo: Name,
    pub exo_span: Span,
    pub span: Span,
}

/// One `init2shocks(name=group);` … `end;` block.
#[derive(Clone, Debug)]
pub struct Init2ShocksBlock {
    pub group: String,
    pub group_span: Option<Span>,
    pub rows: Vec<Init2ShocksRow>,
    pub span: Span,
}

/// One `name, expr, expr;` row of a `homotopy_setup` block.
#[derive(Clone, Debug)]
pub struct HomotopyRow {
    /// Type history when this row was parsed, including previous macro iterations.
    pub symbol_type_context: SymbolContext,
    pub name: Name,
    pub span: Span,
}

/// One `'group' = name_list;` row of a `shock_groups` block.
#[derive(Clone, Debug)]
pub struct ShockGroup {
    /// Type history when this row was parsed, including previous macro iterations.
    pub symbol_type_context: SymbolContext,
    /// The row's label, quotes stripped (`'g1'` and `g1` are the same label).
    pub label: String,
    /// The label token's span, including quotes for a quoted label.
    pub label_span: Span,
    pub members: Vec<(Name, Span)>,
    pub span: Span,
}

/// One named or default `shock_groups` block over the existing flat row list.
#[derive(Clone, Debug)]
pub struct ShockGroupBlock {
    pub group: String,
    pub group_span: Option<Span>,
    pub row_start: usize,
    pub row_end: usize,
    pub span: Span,
}

/// Deprecated command / model option recorded from an option-list identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeprecatedOption {
    AimSolver,
    Bytecode,
}

impl PolicyCommand {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RamseyModel => "ramsey_model",
            Self::RamseyPolicy => "ramsey_policy",
            Self::DiscretionaryPolicy => "discretionary_policy",
            Self::Osr => "osr",
        }
    }

    pub fn is_planner(self) -> bool {
        matches!(
            self,
            Self::RamseyModel | Self::RamseyPolicy | Self::DiscretionaryPolicy
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub struct EstimatedParam {
    /// Type history when this row was parsed, including previous macro iterations.
    pub symbol_type_context: SymbolContext,
    pub name: Name,
    pub name_span: Span,
    pub name_role_at_remove: EstimatedNameRole,
    pub kind: EstimatedParamKind,
    pub corr_with: Option<Name>,
    pub corr_with_span: Option<Span>,
    pub corr_role_at_remove: EstimatedNameRole,
    pub init: Option<f64>,
    pub lower: Option<f64>,
    pub upper: Option<f64>,
    pub init_expr: Option<ExprId>,
    pub lower_expr: Option<ExprId>,
    pub upper_expr: Option<ExprId>,
    pub mean_expr: Option<ExprId>,
    pub std_expr: Option<ExprId>,
    pub prior_beta: bool,
    /// Display retention is separate from the compact diagnostic inputs above.
    pub retained: EstimatedParamRetention,
    pub span: Span,
}

/// Original accepted positions in one estimated-parameter row. Empty slots have
/// equal token endpoints; absent slots are None. Existing expression IDs are
/// attached only when the original reader consumed exactly that written slot.
#[derive(Clone, Copy, Debug)]
pub struct EstimatedParamRetention {
    pub statement_id: usize,
    pub parse_order: usize,
    pub token_start: usize,
    pub token_end: usize,
    pub distribution: Option<Name>,
    /// Initial value, optimizer lower/upper, prior mean/std, prior support 3/4,
    /// and proposal scale, in that order. These are written settings, not defaults.
    pub slots: [Option<EstimatedParamSlot>; 8],
    /// The existing reader's retained token shape has an audited positional form.
    pub positions_complete: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct EstimatedParamSlot {
    pub token_start: usize,
    pub token_end: usize,
    pub expr: Option<ExprId>,
    pub known_value: Option<f64>,
}

/// Opener facts for each accepted estimated-parameter block, including empty
/// use_calibration blocks. The parent statement owns completion and token proof.
#[derive(Clone, Copy, Debug)]
pub struct EstimatedParamBlock {
    pub statement_id: usize,
    pub kind: EstimatedParamBlockKind,
    pub overwrite: bool,
    pub use_calibration: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EstimatedParamBlockKind {
    Parameters,
    Initialization,
    Bounds,
    Removal,
}

/// One `var` / `corr` / `stderr` / `skew` statement inside a `shocks` block.
#[derive(Clone, Debug)]
pub struct ShockStmt {
    pub symbol_type_context: SymbolContext,
    pub(crate) parse_order: usize,
    pub kind: ShockKind,
    /// Folded RHS (`var name = expr` / `corr a, b = expr`). `None` if missing or unevaluable.
    pub rhs: Option<f64>,
    /// Parsed RHS expression (`var`/`corr`/`stderr`/`skew`), including unevaluable names.
    pub rhs_expr: Option<ExprId>,
    /// From `var`/`corr`/`skew` through the statement `;` (includes a following `stderr`).
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum ShockKind {
    /// `var name = expr` (variance).
    Var(Name),
    /// `var name; stderr expr`.
    Stderr(Name),
    /// `var n1, n2, … = covariance` (two or more names, source order).
    Cov(Vec<Name>),
    /// `corr a, b = expr`.
    Corr { a: Name, b: Name },
    /// `skew a = expr` or `skew a, b, c = expr`.
    Skew(Vec<Name>),
}

/// A written date expression, including a possible `+ INTEGER` offset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DateExpr {
    pub text: String,
    pub span: Span,
    /// DATE and offset token spellings after macro expansion.
    pub(crate) constructor_text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeriodPoint {
    Integer(i32),
    Date(DateExpr),
    End,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeriodRange {
    pub first: PeriodPoint,
    /// `None` for one period; `End` is legal only in exogenous `shock_paths`.
    pub last: Option<PeriodPoint>,
    pub span: Span,
}

/// The written value and expression tree of a shock or path instruction.
#[derive(Clone, Debug)]
pub struct WrittenValue {
    pub text: String,
    pub span: Span,
    pub expr: Option<ExprId>,
    /// The complete expression and required separator reached their action.
    pub(crate) completed: bool,
    /// Names and qualified references in a `shock_paths` value. Empty on
    /// ordinary shock values. The raw text above remains authoritative.
    pub path_refs: Vec<PathReference>,
}

#[derive(Clone, Debug)]
pub struct PathReference {
    pub symbol_type_context: SymbolContext,
    pub namespace: Option<String>,
    pub name: Name,
    pub span: Span,
    pub ident_span: Span,
    pub lag_span: Option<Span>,
    pub(crate) constructed_lag: Option<i32>,
    pub lag: Option<String>,
    /// Whether a parenthesized lag was written, including an empty `()`.
    pub lag_call: bool,
    pub learnt_in: Option<PeriodPoint>,
    pub call: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShockOperation {
    Values,
    Add,
    Multiply,
    Scales,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShockBlockKind {
    Regular,
    Surprise,
    LearntIn,
    Multiplicative,
    Heteroskedastic,
    /// Parsed and kept apart from ordinary stochastic checks; diagnostics for
    /// this 7.2 form belong to 0.9.
    Heterogeneous,
}

#[derive(Clone, Debug, Default)]
pub struct ShockOptions {
    pub overwrite: bool,
    pub learnt_in: Option<PeriodPoint>,
    pub learnt_in_span: Option<Span>,
    pub relative_to_initval: bool,
    pub heterogeneity: Option<(Name, Span)>,
    /// Option names and spans in written order, including repeated options.
    pub written: Vec<(String, Span)>,
}

#[derive(Clone, Debug)]
pub struct ScheduledShock {
    pub symbol_type_context: SymbolContext,
    pub name: Name,
    pub name_span: Span,
    pub periods: Vec<PeriodRange>,
    pub values: Vec<WrittenValue>,
    pub operation: ShockOperation,
    pub span: Span,
}

/// One written shocks-family block, including its otherwise empty body.
#[derive(Clone, Debug)]
pub struct ShockBlock {
    pub kind: ShockBlockKind,
    pub options: ShockOptions,
    pub stochastic: Vec<ShockStmt>,
    pub scheduled: Vec<ScheduledShock>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum PathTarget {
    Exogenous {
        name: Name,
        span: Span,
    },
    Controlled {
        exogenize: Name,
        exogenize_span: Span,
        endogenize: Name,
        endogenize_span: Span,
    },
}

#[derive(Clone, Debug)]
pub struct PathStanza {
    pub symbol_type_context: SymbolContext,
    pub target: PathTarget,
    pub periods: Vec<PeriodRange>,
    pub values: Vec<WrittenValue>,
    pub(crate) callback_completed: bool,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct PathBlock {
    pub options: ShockOptions,
    pub stanzas: Vec<PathStanza>,
    pub(crate) completed: bool,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct EndvalEntry {
    pub symbol_type_context: SymbolContext,
    pub name: Name,
    pub name_span: Span,
    pub value: WrittenValue,
    pub operation: ShockOperation,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct EndvalInstruction {
    pub learnt_in: Option<PeriodPoint>,
    pub learnt_in_span: Option<Span>,
    pub entries: Vec<EndvalEntry>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct DatabaseDeclaration {
    pub names: Vec<(Name, Span)>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct SetTimeStatement {
    pub value: DateExpr,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubsampleHead {
    Symbol(Name, Span),
    Std(Name, Span),
    Corr(Name, Span, Name, Span),
}

#[derive(Clone, Debug)]
pub struct SubsampleRange {
    pub(crate) name_order: usize,
    pub name: Name,
    pub name_span: Span,
    pub first: DateExpr,
    pub last: DateExpr,
    pub span: Span,
}

/// One name whose type `var_remove` changed while the file was parsed.
#[derive(Clone, Debug)]
pub struct VarRemovedName {
    pub symbol_type_context: SymbolContext,
    pub(crate) parse_order: usize,
    pub name: Name,
    pub name_span: Span,
    pub statement: Span,
}

#[derive(Clone, Debug)]
pub enum SubsampleInstruction {
    Declare {
        symbol_type_context: SymbolContext,
        head: SubsampleHead,
        ranges: Vec<SubsampleRange>,
        span: Span,
    },
    Copy {
        symbol_type_context: SymbolContext,
        target: SubsampleHead,
        source: SubsampleHead,
        span: Span,
    },
}

#[derive(Clone, Debug)]
pub struct DateOption {
    pub command: String,
    pub name: String,
    pub value: DateExpr,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct StochSimulRequest {
    pub(crate) parse_order: usize,
    pub(crate) option_tokens: Option<Range<usize>>,
    pub(crate) irf_tokens: Option<Range<usize>>,
    pub(crate) irf_shocks_tokens: Option<Range<usize>>,
    pub span: Span,
    /// Explicit `irf=INTEGER`, including zero. `None` means no explicit value.
    pub irf: Option<(i32, Span)>,
    /// An explicit `irf_shocks=(...)` list; empty is different from absent.
    pub irf_shocks: Option<Vec<(Name, Span)>>,
}

/// The `irf_shocks` option uses the same name/type rule on `stoch_simul` and
/// `estimation`. Names retain their written spans and command order.
#[derive(Clone, Debug)]
pub struct IrfShocksOption {
    pub(crate) parse_order: usize,
    pub(crate) active_tokens: Range<usize>,
    pub(crate) option_tokens: Range<usize>,
    pub symbol_type_context: SymbolContext,
    pub command: String,
    pub span: Span,
    pub names: Vec<(Name, Span)>,
}

#[derive(Clone, Debug)]
pub struct Assignment {
    pub symbol_type_context: SymbolContext,
    pub name: Name,
    pub expression: String,
    pub span: Span,
    /// P-expr tree of the RHS. `None` when the statement was recovered
    /// from a joined string (endval) rather than `parse_expr`.
    pub expr: Option<ExprId>,
    /// Retained native MATLAB text, whose RHS declares no Dynare symbols.
    pub native: bool,
    /// Expanded-token indexes of this assignment execution. Empty means the
    /// execution was not recorded. A raw written span is not a substitute.
    pub active_tokens: Range<usize>,
}

/// Proof for the new assignment trace; legacy numeric readers ignore it.
#[derive(Clone, Debug)]
pub struct AssignmentSyntax {
    pub full_rhs: bool,
    pub written_plain_number: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Model {
    pub(crate) history: ParseHistory,
    pub(crate) direct_declarations: crate::engine::analysis::SnapshotCache<bool>,
    pub(crate) callbacks:
        crate::engine::analysis::SnapshotCache<crate::engine::analysis::named_callbacks::Accepted>,
    pub(crate) parse_diagnostics:
        crate::engine::analysis::SnapshotCache<Vec<crate::engine::diagnostics::Diagnostic>>,
    /// Analysis positions only, before file checks and projection into a
    /// particular revision. Enabled on plain overlays by the document owner.
    pub(crate) local_diagnostics:
        crate::engine::analysis::SnapshotCache<Vec<crate::engine::diagnostics::Diagnostic>>,
    pub(crate) timing_analysis:
        crate::engine::analysis::SnapshotCache<crate::engine::analysis::timing::TimingAnalysis>,
    pub(crate) companion_sites:
        crate::engine::analysis::SnapshotCache<crate::engine::workspace::companion::CompanionSites>,
    pub(crate) invocation_analysis:
        Option<crate::engine::analysis::equation_selection::InvocationAnalysis>,
    pub(crate) analysis_context:
        Option<std::sync::Arc<crate::engine::analysis_configuration::MacroExecutionInputs>>,
    pub(crate) macro_source:
        Option<std::sync::Arc<crate::engine::language::macro_source::MacroSource>>,
    pub(crate) macro_discarded: Option<std::sync::Arc<[Span]>>,
    pub(crate) named_slots: Vec<NamedSlot>,
    pub(crate) subsample_uses: Vec<SubsampleUse>,
    /// Complete written callees, including qualified external function names.
    pub(crate) function_calls: Vec<FunctionCall>,
    pub source: String,
    /// Resolved analysis context for auxiliary macro checks and edit proofs.
    pub(crate) macro_work_limit: crate::engine::macro_work::MacroWorkLimit,
    pub(crate) setting_receipts: HashMap<&'static str, SettingReceipt>,
    pub(crate) fact_receipts: HashMap<&'static str, Vec<RetainedFactReceipt>>,
    /// Tokens after macro expansion. Equation and assignment `active_tokens`
    /// index this vector. Empty when the model was not produced by the parser.
    pub expanded_tokens: Vec<crate::engine::language::lexer::Token>,
    /// Confirmed native ranges in parser input, before projecting written origins.
    pub(crate) native_tint_spans: Vec<Span>,
    pub intern: Interner,
    /// Accepted statement and block-body token ranges, including their separator.
    pub(crate) format_rows: Vec<Range<usize>>,
    /// Catalogued command option ranges for horizontal spacing only.
    pub(crate) format_options: Vec<Range<usize>>,
    /// Accepted block opener and closer token ranges, including semicolons.
    pub(crate) format_blocks: Vec<(Range<usize>, Range<usize>)>,
    pub statements: Vec<Statement>,
    pub execution_steps: Vec<ExecutionStep>,
    pub assignment_syntax: HashMap<ExprId, AssignmentSyntax>,
    pub numeric_literals: HashMap<ExprId, f64>,
    /// Constructed VAR/trend-component LHS facts for named equations.
    pub(crate) var_lhs: HashMap<ExprId, crate::engine::language::constructor::VarLhs>,
    /// Exact Parse constant spelling, including macro-produced numeric tokens.
    pub(crate) numeric_literal_texts: HashMap<ExprId, std::sync::Arc<str>>,
    pub opaque_tokens: HashMap<usize, Vec<crate::engine::language::lexer::Token>>,
    pub written_declarations: Vec<WrittenDeclaration>,
    pub written_equations: Vec<WrittenEquation>,
    pub type_event_occurrences: Vec<(usize, Range<usize>)>,
    pub(crate) type_event_callback_orders: HashMap<usize, usize>,
    pub(crate) early_type_event_actions: std::collections::HashSet<usize>,
    pub(crate) endogenous_tag_actions: std::collections::HashSet<usize>,
    pub write_targets: Vec<WrittenWrite>,
    pub endogenous: Vec<Decl>,
    pub exogenous: Vec<Decl>,
    pub deterministic_exogenous: Vec<Decl>,
    /// Written parameter declarations. For types use final_parameters or a captured parser context.
    pub parameters: Vec<Decl>,
    pub predetermined: Vec<Decl>,
    pub param_assignments: Vec<Assignment>,
    /// An edit in this prefix can change a later folded value or the
    /// constructor order of a general expression.
    pub(crate) parameter_input_count: usize,
    /// Parse-time execution-barrier epoch for each recorded parameter assignment.
    pub(crate) parameter_assignment_epochs: Vec<usize>,
    pub(crate) comparison_barrier_epoch: usize,
    pub helper_assignments: Vec<Assignment>,
    pub equations: Vec<Equation>,
    /// SUM argument role when the call was parsed; later removal cannot invalidate that earlier role check.
    pub(crate) sum_arguments: HashMap<ExprId, Option<(Name, i32, bool)>>,
    pub semi_structural_commands: Vec<SemiStructuralCommand>,
    pub named_model_operators: Vec<NamedModelOperator>,
    /// Direct receipt from the named-operator reader to its existing leaf call.
    /// Arena IDs are internal lookup keys, never comparison values.
    pub(crate) named_model_operator_exprs: HashMap<ExprId, usize>,
    pub pac_target_info: Vec<PacTargetInfoBlock>,
    pub deterministic_trends: Vec<DeterministicTrendsBlock>,
    /// A repeated leading name within one independent `deterministic_trends` block.
    pub deterministic_trends_dups: Vec<(Name, Span)>,
    /// `model_remove` / `model_replace` statements, file order, with what each removed.
    pub equation_surgery: Vec<EquationSurgery>,
    /// Endogenous a `model_remove` dropped from the model (7.1's `excludedVariable`
    /// type). The symbol is no longer in `endogenous`, but its declaration and
    /// type history remain available to source-position checks.
    pub excluded_endogenous: Vec<Decl>,
    /// `var_remove` changes these names to the excluded type. Command lists
    /// read the final type, whereas expressions are checked in source order.
    pub var_removed: Vec<VarRemovedName>,
    /// Names declared with `model_local_variable`, separate from `#` rows.
    pub model_local_variables: Vec<Decl>,
    /// Uses captured while the name is excluded in a model-expression context.
    pub var_removed_model_uses: Vec<(Name, Span, usize)>,
    /// Every name a `model_remove` took out of the model, file order. A check that reads
    /// a name's type reads it as of the statement it is looking at: 7.1 validated that
    /// statement while the name was still endogenous.
    pub surgery_exits: Vec<SurgeryExit>,
    /// Source-order type history, including repeated macro-origin spans.
    pub symbol_type_events: Vec<SymbolTypeEvent>,
    /// Preserve the written assignment even though the live model drops it.
    pub pruned_initializations: Vec<PrunedInitialization>,
    pub steady_state_equations: Vec<Equation>,
    /// Bare RHS uses with their Parse-time symbol history. Macro copies may
    /// share written spans, and later type changes must not alter these roles.
    pub steady_state_rhs_uses: Vec<(Name, Span, SymbolContext)>,
    /// Ordinary expression uses in effective Parse order, excluding native text.
    pub outside_expression_uses: Vec<(Name, Span, SymbolContext)>,
    pub(crate) outside_expression_callbacks: Vec<OutsideExpressionCallback>,
    pub(crate) constructor_receipts: crate::engine::language::expr::ExprTable<ConstructorReceipt>,
    pub(crate) steady_state_actions: Vec<SteadyStateAction>,
    /// Facts collected from completed shock-path constructor roots. Written
    /// references remain separate for comparison and source ownership.
    pub(crate) path_value_facts:
        HashMap<ExprId, crate::engine::language::constructor::PathValueFacts>,
    /// Constructor failure before the owning reader can flush deferred names.
    pub(crate) constructor_refused_statements: HashSet<usize>,
    /// Pound callbacks not reached because the written RHS was refused.
    pub(crate) unattempted_model_local_targets: HashSet<ExprId>,
    /// Symbol history after the RHS, before a pound callback checks its target.
    pub(crate) model_local_target_contexts: HashMap<ExprId, SymbolContext>,
    /// Completed pound callbacks accepted by the target type and model scope.
    pub(crate) valid_model_local_targets: HashSet<ExprId>,
    pub model_expression_uses: Vec<ModelExpressionUse>,
    pub initval: Vec<Assignment>,
    pub endval: Vec<Assignment>,
    pub is_linear: bool,
    /// `model(differentiate_forward_vars)` was written. A comment that mentions
    /// the name is not this option. The count check withholds E188 when it is set,
    /// because the rewrite may add helper variables.
    pub differentiate_forward_vars: bool,
    /// Identifier span of `block` inside an aggregate `model(…)` option list.
    pub model_block_option: Option<Span>,
    pub model_block: Option<Span>,
    pub ss_block: Option<Span>,
    pub initval_block: Option<Span>,
    pub endval_block: Option<Span>,
    pub shocks_block: Option<Span>,
    /// Unique interned names from `var` / `corr` lists in `shocks` / `mshocks`.
    pub shocks_vars: Vec<Name>,
    /// `var` / `corr` statements from `shocks` blocks only (not `mshocks`).
    pub shock_stmts: Vec<ShockStmt>,
    /// Flat-vector index where each parsed `shocks` block begins, including empty blocks.
    pub shock_stmt_block_starts: Vec<usize>,
    /// Written 7.2 shock blocks in file order. `shock_stmts` above remains the
    /// flat stochastic view used by diagnostics shipped before 0.7.
    pub shock_blocks: Vec<ShockBlock>,
    pub shock_paths: Vec<PathBlock>,
    pub controlled_paths: Vec<PathBlock>,
    pub endval_instructions: Vec<EndvalInstruction>,
    pub databases: Vec<DatabaseDeclaration>,
    pub subsamples: Vec<SubsampleInstruction>,
    pub set_time: Vec<SetTimeStatement>,
    pub date_options: Vec<DateOption>,
    pub stoch_simul_requests: Vec<StochSimulRequest>,
    /// A written partial_information option on a command that sets the model flag.
    pub partial_information: bool,
    pub irf_shocks_options: Vec<IrfShocksOption>,
    /// `varobs` names in declaration order, including repeats.
    pub varobs: Vec<ObservedVar>,
    /// First `varobs …;` statement.
    pub varobs_span: Option<Span>,
    pub estimated_params: Vec<EstimatedParam>,
    pub estimated_param_blocks: Vec<EstimatedParamBlock>,
    /// Flat-vector index where each `estimated_params` block begins.
    pub estimated_params_block_starts: Vec<usize>,
    pub estimated_params_span: Option<Span>,
    /// First occurrence of each leading name within each `observation_trends` block.
    pub observation_trends: Vec<(Name, Span)>,
    /// Complete accepted rows, including their written expressions.
    pub observation_trend_rows: Vec<ObservationTrendRow>,
    pub observation_trends_span: Option<Span>,
    /// `ramsey_model` / `ramsey_policy` / `discretionary_policy` / `osr` in file order.
    pub policy_commands: Vec<PolicyCommand>,
    /// Identifier span of the first policy command (not the `(options)`).
    pub policy_command_span: Option<Span>,
    /// Whole `planner_objective …;` statement if present (first).
    pub planner_objective_span: Option<Span>,
    /// Every `planner_objective …;` statement, file order.
    pub planner_objective_spans: Vec<Span>,
    /// Unique, first-seen, from `instruments=(…)` on any policy command.
    pub instruments: Vec<Name>,
    /// Every instrument occurrence in effective parser order, before later retypes.
    pub instrument_uses: Vec<PolicyInstrumentUse>,
    /// First `planner_discount` option that folds; later options do not overwrite.
    pub planner_discount: Option<f64>,
    /// First `planner_discount` expression (first-wins; beside the folded float).
    pub planner_discount_expr: Option<ExprId>,
    /// Names from `osr_params …;`.
    pub osr_params: Vec<Name>,
    /// True iff an `optim_weights;` … `end;` block is present.
    pub has_optim_weights: bool,
    /// Keyword span of the first `optim_weights` block.
    pub optim_weights_span: Option<Span>,
    /// Identifier span of each top-level `simul` command (not `stoch_simul`).
    pub simul_spans: Vec<Span>,
    /// Identifier span of the first `ramsey_policy`.
    pub ramsey_policy_span: Option<Span>,
    /// Identifier span of the first `discretionary_policy`.
    pub discretionary_policy_span: Option<Span>,
    /// `aim_solver` / `bytecode` identifier spans in `model(…)` and command `(…)` option lists.
    pub deprecated_option_spans: Vec<(DeprecatedOption, Span)>,
    pub exprs: ExprArena,
    /// Recovery notes from the parser (byte spans). Messages are formatted in
    /// `check_parse` via `LineIndex`.
    pub parse_issues: Vec<ParseIssue>,
    /// Proven positions of parser refusals in the original expanded stream.
    /// Written spans can repeat or run backwards through a macro loop.
    pub(crate) parse_issue_orders: Vec<(Span, usize)>,
    /// Exact refusing executions; unlike spans these distinguish macro copies.
    pub(crate) parse_issue_callbacks: Vec<(ParseIssue, usize)>,
    pub(crate) expanded_token_origins: TokenOrigins,
    /// All core parser passes finished without cancellation. A recovered
    /// model can otherwise contain partial facts without a macro stop reason.
    pub(crate) parse_completed: bool,
    /// Reserved-symbol expression uses captured while reading Dynare blocks.
    pub reserved_block_symbol_uses: Vec<Span>,
    /// Names that were still trend variables when an ordinary expression used them.
    pub trend_outside_uses: Vec<(Name, Span)>,
    /// Unknown function calls read inside epilogue before later declarations.
    pub epilogue_undeclared_calls: Vec<(Name, Span)>,
    /// Literal `@#include` directives (quoted or bare path). Identifier-only
    /// arguments (`@#include FOO`) are not recorded.
    pub includes: Vec<IncludeDirective>,
    /// `@#includepath` directives (raw argument; workspace resolves one path).
    pub includepaths: Vec<IncludePathDirective>,
    /// Pre-expand `@#` directives other than `@#include` (file-text order).
    pub macro_directives: Vec<MacroDirective>,
    /// Pre-expand `@{…}` interpolations (file-text order).
    pub macro_interps: Vec<MacroInterp>,
    /// `occbin_constraints` regimes in source order (every block concatenated).
    pub occbin_constraints: Vec<OccbinConstraint>,
    /// One span per `occbin_constraints;` … `end;`.
    pub occbin_constraints_blocks: Vec<Span>,
    /// Sticky: true if any `shocks(…surprise…)` opener was seen.
    pub shocks_surprise: bool,
    /// First `surprise` option identifier on `shocks(…)`.
    pub shocks_surprise_span: Option<Span>,
    /// First `shock_paths` opener.
    pub shock_paths_span: Option<Span>,
    /// First `perfect_foresight_controlled_paths` opener.
    pub perfect_foresight_controlled_paths_span: Option<Span>,
    /// First `identification` command identifier.
    pub identification_span: Option<Span>,
    /// First `perfect_foresight_solver` identifier.
    pub perfect_foresight_solver_span: Option<Span>,
    /// First `perfect_foresight_with_expectation_errors_solver` identifier.
    pub pfee_solver_span: Option<Span>,
    /// First `extended_path` identifier.
    pub extended_path_span: Option<Span>,
    /// First `method_of_moments` identifier.
    pub method_of_moments_span: Option<Span>,
    /// First `sensitivity` command identifier.
    pub sensitivity_span: Option<Span>,
    /// `use_dll` identifier in `model(…)`.
    pub use_dll_span: Option<Span>,
    /// `no_static` identifier in `model(…)`.
    pub no_static_span: Option<Span>,
    /// First `check` command identifier.
    pub check_span: Option<Span>,
    /// First `steady` command identifier.
    pub steady_span: Option<Span>,
    /// First `stoch_simul` command identifier.
    pub stoch_simul_span: Option<Span>,
    /// First `estimation` command identifier.
    pub estimation_span: Option<Span>,
    /// First `calib_smoother` command identifier.
    pub calib_smoother_span: Option<Span>,
    /// First `perfect_foresight_setup` identifier.
    pub perfect_foresight_setup_span: Option<Span>,
    /// First `perfect_foresight_with_expectation_errors_setup` identifier.
    pub pfee_setup_span: Option<Span>,
    /// First `write_latex_steady_state_model` identifier.
    pub write_latex_steady_state_model_span: Option<Span>,
    /// `periods` appears in the first `extended_path(…)` option list.
    pub extended_path_has_periods: bool,
    /// First `ramsey_constraints` opener.
    pub ramsey_constraints_span: Option<Span>,
    /// `initval(all_values_required)`.
    pub initval_all_values_required: bool,
    /// `endval(all_values_required)`.
    pub endval_all_values_required: bool,
    /// First `initval` opener that follows an `endval` block.
    pub initval_after_endval_span: Option<Span>,
    /// `instruments=` was present on a `discretionary_policy` (list may be empty).
    pub discretionary_has_instruments_option: bool,
    /// Every parsed MS-SBVAR family statement, file order.
    pub ms_statements: Vec<MsStatement>,
    /// Statement spans the parser recognised as a family shape but deliberately did
    /// not interpret: a dotted head the pin's lexer would send to native MATLAB, and
    /// a family keyword in a shape 7.1's grammar has no production for. 7.1 makes no
    /// language claim on those lines, so neither may we.
    pub ms_unparsed_spans: Vec<Span>,
    /// Every parsed dotted `prior` / `options` / `subsamples` statement, file order.
    pub dotted_statements: Vec<DottedStatement>,
    /// One row per statement whose shape 7.1's grammar has no production for, in
    /// file order: a family command with a malformed option list or block body, a
    /// pin keyword used in a shape the grammar does not take, or a dotted head the
    /// grammar cannot put a body on. 7.1 refuses each with a parse-stage
    /// `syntax error, unexpected …`, so the row carries the token to report and the
    /// command or head to name.
    pub shape_refuses: Vec<ShapeRefuse>,
    /// Every parsed `data` statement, file order (the estimation / MS-SBVAR one).
    pub data_statements: Vec<DataStatement>,
    /// `svar_identification;` … `end;` bodies, file order.
    pub svar_identifications: Vec<SvarIdentification>,
    /// `conditional_forecast_paths;` … `end;` bodies, file order.
    pub conditional_forecast_paths: Vec<ConditionalForecastPaths>,
    /// First `prior_function` command identifier.
    pub prior_function_span: Option<Span>,
    /// First `posterior_function` command identifier.
    pub posterior_function_span: Option<Span>,
    /// `function=` seen on `prior_function` / `posterior_function` (sticky OR).
    pub prior_function_has_function: bool,
    /// `(…)` seen on `prior_function` / `posterior_function` (sticky OR).
    pub prior_function_has_parens: bool,
    /// `use_calibration` on `estimated_params_init`.
    pub estimated_params_init_use_calibration: Option<Span>,
    /// First bare `dsge_var` on `estimation`.
    pub dsge_var_estimated: Option<Span>,
    /// First `dsge_var=` on `estimation`.
    pub dsge_var_calibrated: Option<Span>,
    /// Per `estimation` statement that listed a `dsge_var` form.
    pub estimation_dsge_var_stmts: Vec<EstimationDsgeVarStmt>,
    /// First `dsge_varlag` on `estimation`.
    pub dsge_varlag_span: Option<Span>,
    /// First `bayesian_irf` on `estimation`.
    pub bayesian_irf_span: Option<Span>,
    /// First `datafile=` on `estimation`.
    pub estimation_datafile_span: Option<Span>,
    /// Every `estimation` statement, file order: its identifier span and whether
    /// that statement carried `datafile=`. The **E227** gate reads the order
    /// against `data_statements`, because 7.1's flag is per statement and set in
    /// file order.
    pub estimation_statements: Vec<EstimationStatement>,
    /// First `dataseries=` on `estimation` (recorded; not an E227 gate).
    pub estimation_dataseries_span: Option<Span>,
    /// First `mode_file=` on `estimation`.
    pub estimation_mode_file_span: Option<Span>,
    /// First `mh_tune_jscale` on `estimation` (bare or `=`).
    pub mh_tune_jscale_span: Option<Span>,
    /// First `mh_jscale=` on `estimation`.
    pub mh_jscale_span: Option<Span>,
    /// First `mh_tune_guess=` on `estimation`.
    pub mh_tune_guess_span: Option<Span>,
    /// First `filter_algorithm=gmf` on `estimation`.
    pub filter_algorithm_gmf_span: Option<Span>,
    /// First `proposal_approximation=montecarlo` on `estimation`.
    pub proposal_approximation_montecarlo_span: Option<Span>,
    /// First `distribution_approximation=montecarlo` on `estimation`.
    pub distribution_approximation_montecarlo_span: Option<Span>,
    /// `sensitivity(identification=1)` option span (does not set `identification_span`).
    pub sensitivity_identification_eq_1: Option<Span>,
    /// `identification(order=N)` number and its span.
    pub identification_order: Option<(i32, Span)>,
    /// `identification(max_dim_cova_group=N)` number and its span.
    pub max_dim_cova_group: Option<(i32, Span)>,
    /// All IdentificationStatement constructor options and their exact tokens.
    pub(crate) identification_max_dimensions: Vec<(i32, Span, usize)>,
    pub(crate) equation_tag_duplicates: Vec<(String, Span, usize)>,
    /// `discretionary_policy(order=N)` number and its span.
    pub discretionary_order: Option<(i32, Span)>,
    /// First `hp_filter` on `stoch_simul`.
    pub stoch_simul_hp_filter: Option<Span>,
    /// First `one_sided_hp_filter` on `stoch_simul`.
    pub stoch_simul_one_sided_hp_filter: Option<Span>,
    /// First `bandpass_filter` on `stoch_simul`.
    pub stoch_simul_bandpass_filter: Option<Span>,
    /// First `restriction_fname` option identifier.
    pub restriction_fname_span: Option<Span>,
    /// Trailing / `osr_params` symbol-list names.
    pub command_symbols: Vec<CommandSymbol>,
    /// `histval;` … `end;` (first block).
    pub histval_block: Option<Span>,
    /// `histval(all_values_required)`.
    pub histval_all_values_required: bool,
    pub histval: Vec<HistvalEntry>,
    /// Flat-vector index where each `histval` block begins.
    pub histval_block_starts: Vec<usize>,
    /// Parsed `estimated_params_init` entries (not `estimated_params`).
    pub estimated_params_init: Vec<EstimatedParam>,
    pub estimated_params_init_block_starts: Vec<usize>,
    pub estimated_params_init_span: Option<Span>,
    /// Parsed `estimated_params_bounds` entries.
    pub estimated_params_bounds: Vec<EstimatedParam>,
    pub estimated_params_bounds_block_starts: Vec<usize>,
    pub estimated_params_bounds_span: Option<Span>,
    /// Parsed `estimated_params_remove` rows, checked at the same parse surface.
    pub estimated_params_remove: Vec<EstimatedParam>,
    pub estimated_params_remove_block_starts: Vec<usize>,
    pub estimated_params_remove_span: Option<Span>,
    pub osr_params_bounds: Vec<OsrBound>,
    /// Opener span of the first `osr_params_bounds` block.
    pub osr_params_bounds_span: Option<Span>,
    /// First `osr_params` statement (whole statement).
    pub osr_params_span: Option<Span>,
    pub osr_params_second_span: Option<Span>,
    pub osr_params_statement_count: u32,
    /// First `planner_objective` expression (first-wins).
    pub planner_objective_expr: Option<ExprId>,
    /// The RHS range captured when the existing first-wins reader stores it.
    pub(crate) planner_objective_tokens: Option<Range<usize>>,
    pub varexobs: Vec<ObservedVar>,
    pub varexobs_span: Option<Span>,
    pub varexobs_statement_count: u32,
    pub varexobs_second_span: Option<Span>,
    pub varobs_statement_count: u32,
    pub varobs_second_span: Option<Span>,
    /// Later leading names that repeat an earlier one in the same block.
    pub observation_trends_dups: Vec<(Name, Span)>,
    pub generate_irfs: Vec<GenerateIrfsElement>,
    pub generate_irfs_block_starts: Vec<usize>,
    pub generate_irfs_span: Option<Span>,
    /// Second occurrence of an option ident in one `(…)` list.
    pub option_twice: Vec<(String, Span)>,
    /// `ident.ident` in a parsed expression (`"self.y"`).
    pub namespace_qualified: Vec<(String, Span)>,
    /// Refused bare namespace expression nodes. Identity distinguishes macro
    /// occurrences that have the same written span.
    pub namespace_qualified_exprs: HashSet<ExprId>,
    /// Interned-0 fold errors while building (span, code, 7.1 message).
    pub const_fold_errors: Vec<(Span, &'static str, String)>,
    /// Completed shock_paths Parse actions, in parser execution order.
    pub(crate) path_parse_errors: Vec<(Span, &'static str, String)>,
    /// `external_function(name=…)` identifiers (command body otherwise skipped).
    pub external_function_names: Vec<Name>,
    /// Auto-declared names from non-model expressions.
    pub mod_file_locals: Vec<Name>,
    /// Macro type errors from expansion (`@#if` not bool, `@#for` tuple, `+` mismatch).
    pub macro_type_errors: Vec<(Span, &'static str, String)>,
    /// First unsupported macro directive/interpolation in the written file.
    /// Present when valid macro text remains unexpanded and parsed rows are incomplete.
    pub macro_incomplete_span: Option<Span>,
    /// Named incomplete-expansion failures (I211), source order, deduplicated.
    pub incomplete_reasons: Vec<crate::engine::language::macro_expand::IncompleteReason>,
    /// `epilogue;` … `end;` (first block).
    pub epilogue_block: Option<Span>,
    /// `epilogue` assignments `name = expr;`, source order.
    pub epilogue: Vec<Assignment>,
    /// First `with_epilogue` option on `shock_decomposition` /
    /// `realtime_shock_decomposition` / `initial_condition_decomposition`.
    pub with_epilogue_span: Option<Span>,
    /// Every `ramsey_model` / `ramsey_policy` / `discretionary_policy` / `osr`
    /// statement with its span, file order.
    pub policy_command_statements: Vec<PolicyCommandStatement>,
    /// Every `change_type(…)` statement, file order.
    pub change_type_statements: Vec<ChangeTypeStmt>,
    /// `dsge_prior_weight` inside a `parameters` declaration.
    pub dsge_prior_weight_param: Option<Span>,
    /// `load_params_and_steady_state(…)` filename (quotes stripped) and statement span.
    pub load_params_file: Option<(String, Span)>,
    /// Every `trend_var` / `log_trend_var` entry, file order.
    pub trend_vars: Vec<TrendVar>,
    /// Declaration records for non-ordinary symbols successfully changed to an
    /// ordinary type. Original source lists remain intact; the historical field
    /// name is retained for the Rust interface.
    pub retyped_trend_decls: Vec<Decl>,
    /// Every `var(deflator=…)` / `var(log_deflator=…)` name, file order.
    pub nonstationary_vars: Vec<NonstationaryVar>,
    pub(crate) deflator_variables: HashMap<ExprId, Vec<Name>>,
    /// `filter_initial_state;` … `end;` (first block).
    pub filter_initial_state_block: Option<Span>,
    /// Parsed `filter_initial_state` entries (own vec; not `histval`).
    pub filter_initial_state: Vec<HistvalEntry>,
    pub filter_initial_state_block_starts: Vec<usize>,
    /// Parsed `optim_weights` rows (every block concatenated).
    pub optim_weights: Vec<OptimWeight>,
    pub optim_weights_block_starts: Vec<usize>,
    /// Parsed `ramsey_constraints` expressions (every block concatenated).
    pub ramsey_constraints: Vec<RamseyConstraint>,
    /// Every `external_function(…)` statement, file order.
    pub external_functions: Vec<ExternalFunctionStmt>,
    /// Every `init2shocks` block, file order.
    pub init2shocks_blocks: Vec<Init2ShocksBlock>,
    /// Every `homotopy_setup` row, file order.
    pub homotopy_rows: Vec<HomotopyRow>,
    /// Members of every `shock_groups` block, file order.
    pub shock_groups: Vec<ShockGroup>,
    /// Named/default block identities and spans for compare. Diagnostics keep
    /// using `shock_group_block_starts` and the flat rows above.
    pub shock_group_blocks: Vec<ShockGroupBlock>,
    /// Flat-vec index where each `shock_groups` block's rows begin. Their reuse
    /// warning compares labels within one block only (each block is its own
    /// statement; probed on 7.1), so the check needs the boundaries.
    pub shock_group_block_starts: Vec<usize>,
    /// True iff a Sims `bvar_density` / `bvar_forecast` / `bvar_irf` statement is present.
    pub bvar_present: bool,
    /// Every `method_of_moments` statement, file order.
    pub mom_statements: Vec<MomStatement>,
    /// Every `matched_moments` row, every block concatenated in source order.
    pub matched_moments: Vec<MatchedMoment>,
    /// One span per `matched_moments;` … `end;`.
    pub matched_moments_blocks: Vec<Span>,
    pub(crate) moment_block_callbacks: Vec<MomentBlockCallback>,
    pub(crate) moment_name_callbacks: Vec<MomentNameCallback>,
    /// Every `matched_irfs` block, file order.
    pub matched_irfs: Vec<MatchedIrfsBlock>,
    /// Every `matched_irfs_weights` block, file order.
    pub matched_irfs_weights: Vec<MatchedIrfsWeightsBlock>,
    /// Every `matched_irfs_weights` row, every block concatenated in source order.
    pub matched_irfs_weight_rows: Vec<MatchedIrfsWeight>,
    /// Every `moment_calibration` block, file order.
    pub moment_calibration: Vec<MomentCalibrationBlock>,
    /// Every `irf_calibration` block, file order.
    pub irf_calibration: Vec<IrfCalibrationBlock>,
    /// A token on one of the five moment blocks that 7.1 refuses while reading
    /// the file, with the sentence it prints. Syntax errors, and the two
    /// sentences no code owns.
    pub mom_syntax: Vec<MomSyntax>,
    /// Every `heterogeneity_dimension` name, file order (one record per name).
    pub heterogeneity_dimensions: Vec<HeterogeneityDimension>,
    /// `model(heterogeneity=d); … end;` blocks, file order. `equations` above
    /// stays written-aggregate so `n_model_equations` is unchanged.
    pub heterogeneous_models: Vec<HeterogeneousModelBlock>,
    /// Every `heterogeneity_*` command statement, file order.
    pub heterogeneity_commands: Vec<HeterogeneityCommand>,
}

/// One parse-stage sentence on a moment or calibration block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MomSyntax {
    pub(crate) parse_order: usize,
    pub span: Span,
    /// The sentence 7.1 prints for this token.
    pub message: String,
}

/// `DATE` as 7.1's lexer reads it: an optional sign, digits, and one unit suffix
/// (`y`, `a`, `m1`–`m12`, `q1`–`q4`, `s1`/`s2`, `h1`/`h2`), case-insensitive.
pub(crate) fn dynare_date(text: &str) -> bool {
    let body = text.strip_prefix('-').unwrap_or(text);
    let digits = body.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 || digits == body.len() {
        return false;
    }
    let suffix = body.split_at(digits).1.to_ascii_lowercase();
    if suffix == "y" || suffix == "a" {
        return true;
    }
    let (unit, number) = suffix.split_at(1);
    let Ok(number) = number.parse::<u32>() else {
        return false;
    };
    match unit {
        "m" => (1..=12).contains(&number),
        "q" => (1..=4).contains(&number),
        "s" | "h" => (1..=2).contains(&number),
        _ => false,
    }
}

/// `histval` assignment `name(lag) = expr`.
#[derive(Clone, Debug)]
pub struct HistvalEntry {
    pub symbol_type_context: SymbolContext,
    pub name: Name,
    pub lag: i32,
    pub span: Span,
    pub expr: Option<ExprId>,
    /// Exact consumed execution, including its delimiter. Written spans can
    /// repeat in macros; this retained range supplies the owning statement.
    pub(crate) active_tokens: Range<usize>,
    /// The existing reader completed the pinned target/lag/equal/RHS/delimiter
    /// shape. Comparison does not promote recovered rows to assignments.
    pub(crate) accepted_assignment: bool,
}

/// One `NAME, lower, upper;` in `osr_params_bounds`.
#[derive(Clone, Debug)]
pub struct OsrBound {
    pub(crate) active_tokens: Range<usize>,
    pub name: Name,
    pub span: Span,
    pub lower: Option<ExprId>,
    pub upper: Option<ExprId>,
}

/// One `NAME, exo = number, …;` in `generate_irfs`.
#[derive(Clone, Debug)]
pub struct GenerateIrfsElement {
    pub name: Name,
    pub span: Span,
    pub exos: Vec<(Name, Span)>,
}

/// One name in a trailing command list or `osr_params`.
#[derive(Clone, Debug)]
pub struct CommandSymbol {
    pub command: String,
    pub name: Name,
    pub span: Span,
    /// Expanded token index captured by the existing trailing-list reader.
    pub(crate) parse_order: usize,
    /// Statement this name was listed on. Duplicate detection is per statement:
    /// Dynare calls `removeDuplicates` on one statement's list, so the same name
    /// on two `stoch_simul` statements is not a duplicate.
    pub list_id: u32,
}

/// One parsed MS-SBVAR family statement (`ms_*`, `sbvar`, `svar`, `markov_switching`,
/// `conditional_forecast`, `svar_global_identification_check`).
#[derive(Clone, Debug)]
pub struct MsStatement {
    /// Type history when this row was parsed, including previous macro iterations.
    pub symbol_type_context: SymbolContext,
    pub(crate) parse_order: usize,
    /// Command name as written.
    pub command: String,
    /// Whole statement: opener through the terminating `;`.
    pub span: Span,
    /// Parsed option rows; a bare command with no `(…)` has none.
    pub options: Vec<FamilyOption>,
}

/// One parsed `data(file=…)` statement (the estimation / MS-SBVAR data statement).
#[derive(Clone, Debug)]
pub struct DataStatement {
    /// Opener through the terminating `;`.
    pub span: Span,
    pub options: Vec<FamilyOption>,
}

impl DataStatement {
    /// The `file` or `series` option the estimation gate looks for.
    pub fn has_file_or_series(&self) -> bool {
        self.options.iter().any(|opt| {
            opt.has_value
                && (opt.name.eq_ignore_ascii_case("file")
                    || opt.name.eq_ignore_ascii_case("series"))
        })
    }
}

/// One statement the pin's grammar has no production for, recorded where the
/// parser meets it. The pinned preprocessor refuses these at parse with
/// `syntax error, unexpected …`. E001 uses that text when `official_message`
/// is set, and otherwise names `subject` with our generic shape wording.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShapeRefuse {
    /// Proven position of this execution in the original expanded token stream.
    pub(crate) parse_order: Option<usize>,
    /// Executed statement bounds when a producer token is not independently
    /// identifiable. Earlier statements still precede this definite refusal.
    pub(crate) parse_execution: Option<Range<usize>>,
    /// The token the pinned preprocessor stops on.
    pub span: Span,
    /// The command, keyword or head the message names, as written.
    pub subject: String,
    /// What the grammar takes there for a generic hint. Empty when the whole
    /// statement has no form or `official_message` supplies the exact text.
    pub expected: &'static str,
    /// Exact official parser text for a known refusal, when available.
    pub official_message: Option<Cow<'static, str>>,
}

impl ShapeRefuse {
    pub(crate) fn with_parse_order(mut self, order: usize) -> Self {
        self.parse_order = Some(order);
        self
    }

    pub fn new(span: Span, subject: impl Into<String>, expected: &'static str) -> Self {
        Self {
            parse_order: None,
            parse_execution: None,
            span,
            subject: subject.into(),
            expected,
            official_message: None,
        }
    }

    pub fn official(
        span: Span,
        subject: impl Into<String>,
        message: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self {
            parse_order: None,
            parse_execution: None,
            span,
            subject: subject.into(),
            expected: "",
            official_message: Some(message.into()),
        }
    }
}

/// Our wording for a shape with generic bison text: short, one
/// problem, naming the command or the option. The hint names what the grammar
/// takes there. Shared by the MS-SBVAR family (**E001** from a recorded
/// `ShapeRefuse`) and the moment family (whose handed-over shapes are not).
pub fn shape_refuse_wording(subject: &str, expected: &str) -> String {
    format!("Unexpected token in '{subject}'. The grammar takes {expected} here.")
}

/// **E280**: an `external_function` name used as a bare variable inside a model
/// expression. One wording, so the several surfaces that can meet it agree.
pub fn external_function_in_model_message(name: &str) -> String {
    format!(
        "Symbol {name} is a function name external to Dynare. It cannot be used like a variable without input argument inside model."
    )
}

/// **E281**: a name first written outside `model` (or in another statement's
/// expression) used inside a model expression.
pub fn mod_file_local_in_model_message(name: &str) -> String {
    format!(
        "Variable {name} not allowed inside model declaration. Its scope is only outside model."
    )
}

/// The dotted `….prior(…)` / `….options(…)` / `….subsamples(…)` statement family.
#[derive(Clone, Debug)]
pub struct DottedStatement {
    pub(crate) active_tokens: Range<usize>,
    pub(crate) callback_completed: bool,
    pub symbol_type_context: SymbolContext,
    /// Completion position of this execution in the original expanded token stream.
    pub(crate) parse_order: usize,
    pub kind: DottedKind,
    /// Retained `prior`, `options`, or `subsamples` token after the head.
    pub keyword_span: Span,
    /// The head the statement is keyed on.
    pub head: DottedHead,
    /// Head through the terminating `;`.
    pub span: Span,
    /// A parenthesized body, as opposed to a `prior` / `options` copy.
    pub has_body: bool,
    /// Source head of a `prior` / `options` copy. Copy forms check name types
    /// but do not look up named subsample declarations.
    pub copy_source: Option<DottedHead>,
    /// Parsed option rows for `prior` and `options` bodies. Empty for
    /// `subsamples` declarations and dotted copy forms.
    pub options: Vec<FamilyOption>,
}

/// Which dotted statement this is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DottedKind {
    Prior,
    Options,
    Subsamples,
}

/// The head of a dotted statement. 7.1 keys the statement on a declared symbol,
/// so each name here was declared before the statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DottedHead {
    /// `alpha.prior(…)`, or `alpha.beta.prior(…)`.
    Param { first: Name, second: Option<Name> },
    /// `std(e).prior(…)`, or `std(e).beta.prior(…)`.
    Std {
        first: Name,
        first_span: Span,
        second: Option<Name>,
    },
    /// `corr(y, c).prior(…)`, or `corr(y, c).beta.prior(…)`.
    Corr {
        first: Name,
        first_span: Span,
        second: Name,
        second_span: Span,
        third: Option<Name>,
    },
    /// `[alpha, beta].prior(…)`.
    Vec { names: Vec<(Name, Span)> },
}

/// One option row of a parsed family statement.
#[derive(Clone, Debug)]
pub struct FamilyOption {
    pub(crate) active_tokens: Range<usize>,
    /// Producer positions in the original expanded token stream. Several
    /// emitted tokens can share one interpolation's written span.
    pub(crate) parse_order: usize,
    pub(crate) value_parse_order: usize,
    /// Option name as written.
    pub name: String,
    /// Option-name span.
    pub span: Span,
    /// `true` when the option was written `name=value`.
    pub has_value: bool,
    pub value_kind: FamilyValueKind,
    /// Value span; the option-name span when there is no value.
    pub value_span: Span,
    /// Value text with whitespace collapsed.
    pub value_text: String,
    /// Names for a name list; the declaration order as written.
    pub names: Vec<(Name, Span)>,
}

/// The shape of one option's value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FamilyValueKind {
    /// A bare flag: `coefficients`, `filtered_probabilities`.
    Flag,
    /// One number, bare name, or quoted string.
    Scalar,
    /// `[a, b, c]` of names.
    NameList,
    /// `[1 2 3]`, `[1, 2]`.
    Vector,
    /// `[[1, 2, 0.5], [1, 2, 0.3]]`.
    Matrix,
    /// A date such as `1959Q1` or `1959M4`.
    Date,
    /// A cell range such as `A1:B10`; 7.1 reads its two halves as one value.
    Range,
}

/// One parsed `svar_identification;` … `end;` block.
#[derive(Clone, Debug)]
pub struct SvarIdentification {
    /// Completed element actions in executed token order, parallel to `elements`.
    pub(crate) element_parse_orders: Vec<Option<usize>>,
    /// Opener through `end;`.
    pub span: Span,
    pub elements: Vec<SvarIdentificationElement>,
    /// Rows the grammar has no production for, in file order: an `equation` row
    /// written before any `exclusion lag`, and a lag whose `equation` list never
    /// came. A body with none of these is one 7.1 parses.
    pub shape_refuses: Vec<ShapeRefuse>,
}

/// One element of an `svar_identification` body.
#[derive(Clone, Debug)]
pub enum SvarIdentificationElement {
    /// `exclusion lag N;` and the `equation` rows that follow it.
    ExclusionLag {
        lag: Option<i32>,
        span: Span,
        equations: Vec<SvarEquation>,
    },
    /// `exclusion constants;`
    ExclusionConstants {
        span: Span,
    },
    UpperCholesky {
        span: Span,
    },
    LowerCholesky {
        span: Span,
    },
    /// `restriction equation N, EXPR = EXPR;`
    Restriction {
        number: Option<i32>,
        span: Span,
        /// The restriction expression's span.
        expr_span: Span,
    },
}

/// One `equation N, name…;` row under an `exclusion lag` row.
#[derive(Clone, Debug)]
pub struct SvarEquation {
    pub(crate) parse_order: Option<usize>,
    pub number: Option<i32>,
    pub names: Vec<(Name, Span)>,
    pub span: Span,
}

/// One parsed `conditional_forecast_paths;` … `end;` block.
#[derive(Clone, Debug)]
pub struct ConditionalForecastPaths {
    /// Parser execution order of the completed block callback.
    pub(crate) parse_order: Option<usize>,
    /// Opener through `end;`.
    pub span: Span,
    pub rows: Vec<ConditionalForecastPath>,
    /// Rows the grammar has no production for, in file order: `exogenize` /
    /// `endogenize` instead of `var`, a row that stops before its `values`, and an
    /// empty `periods` / `values` row.
    pub shape_refuses: Vec<ShapeRefuse>,
}

/// One `var name; periods …; values …;` row.
#[derive(Clone, Debug)]
pub struct ConditionalForecastPath {
    pub(crate) parse_order: Option<usize>,
    pub(crate) shape_parse_order: usize,
    pub name: Name,
    pub name_span: Span,
    /// One entry per `periods` element; `1:4` counts as one entry.
    pub periods: Vec<Span>,
    /// DATE periods parse as list entries, but the block callback refuses them.
    pub(crate) has_date_period: bool,
    pub periods_span: Span,
    /// One entry per `values` element.
    pub values: Vec<Span>,
    /// Accepted value expressions, before constructor simplification.
    pub value_expressions: Vec<WrittenValue>,
    pub values_span: Span,
    /// The `var` row span.
    pub span: Span,
    /// The row carried a `periods` keyword at all.
    pub has_periods: bool,
    /// The row carried a `values` keyword at all.
    pub has_values: bool,
}

/// One `method_of_moments` statement: its keyword through `;`, and its option rows.
#[derive(Clone, Debug)]
pub struct MomStatement {
    /// Keyword through `;`.
    pub span: Span,
    /// The statement wrote `(…)` at all. `method_of_moments()` is a syntax refuse
    /// while a bare `method_of_moments;` reaches the missing-method sentence, and
    /// both store an empty option list.
    pub has_option_list: bool,
    /// Empty when the statement has no `(…)`.
    pub options: Vec<FamilyOption>,
}

/// One `matched_moments` row: a model expression through `;`.
#[derive(Clone, Debug)]
pub struct MatchedMoment {
    pub(crate) active_tokens: Range<usize>,
    /// `join_lexemes` of the expression.
    pub text: String,
    pub span: Span,
    /// `parse_expr`; `None` when the row was empty.
    pub expr: Option<ExprId>,
    /// MODEL_EXPRESSION uses allocated for this row in parser execution order.
    pub(crate) expression_uses: Range<usize>,
    /// The moment walk reads symbol types when its block reaches `end;`.
    pub(crate) walk_context: SymbolContext,
}

#[derive(Clone, Debug)]
pub(crate) struct MomentBlockCallback {
    pub rows: Range<usize>,
    pub order: Option<usize>,
}

#[derive(Clone, Debug)]
pub(crate) struct MomentNameCallback {
    pub order: usize,
    pub context: SymbolContext,
    pub block: &'static str,
    pub endogenous: Vec<(Name, Span)>,
    pub exogenous: Option<(Name, Span)>,
}

/// One `matched_irfs` block.
#[derive(Clone, Debug)]
pub struct MatchedIrfsBlock {
    pub(crate) parse_order: usize,
    pub(crate) opener_tokens: std::ops::Range<usize>,
    /// Opener through `end;`.
    pub span: Span,
    /// The block wrote `(overwrite)`.
    pub overwrite: bool,
    pub rows: Vec<MatchedIrfsRow>,
}

/// One `matched_irfs_weights` block.
#[derive(Clone, Debug)]
pub struct MatchedIrfsWeightsBlock {
    pub(crate) parse_order: usize,
    pub(crate) opener_tokens: Range<usize>,
    /// Opener through `end;`.
    pub span: Span,
    /// The block wrote `(overwrite)`.
    pub overwrite: bool,
    pub rows: Vec<MatchedIrfsWeight>,
}

/// One `var ENDO; varexo EXO; periods …; values …; weights …;` row.
#[derive(Clone, Debug)]
pub struct MatchedIrfsRow {
    pub(crate) active_tokens: Range<usize>,
    /// Direct accepted item ranges preserve order through macro expansion.
    pub(crate) period_tokens: Vec<IrfPeriodTokens>,
    pub(crate) value_tokens: Vec<std::ops::Range<usize>>,
    pub(crate) weight_tokens: Vec<std::ops::Range<usize>>,
    pub(crate) represented_tokens: Vec<std::ops::Range<usize>>,
    pub endogenous: Name,
    pub endogenous_span: Span,
    pub exogenous: Name,
    pub exogenous_span: Span,
    /// One entry per `period_list` item; `1:4` is one.
    pub periods: Vec<Span>,
    /// One entry per value; `(xx)` is one.
    pub values: Vec<Span>,
    /// Expressions inside `values` parentheses. A bare number has no expression.
    pub value_exprs: Vec<ExprId>,
    /// Empty when the row has no `weights` keyword.
    pub weights: Vec<Span>,
    /// Expressions inside `weights` parentheses.
    pub weight_exprs: Vec<ExprId>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub(crate) struct IrfPeriodTokens {
    pub first: std::ops::Range<usize>,
    pub last: Option<std::ops::Range<usize>>,
}

/// One `name(periods), exo, name(periods), exo, expression;` row.
#[derive(Clone, Debug)]
pub struct MatchedIrfsWeight {
    pub(crate) active_tokens: Range<usize>,
    pub left_endo: Name,
    pub left_endo_span: Span,
    /// `1` or `1:2`, as written.
    pub left_periods: String,
    pub left_periods_span: Span,
    pub left_exo: Name,
    pub left_exo_span: Span,
    pub right_endo: Name,
    pub right_endo_span: Span,
    pub right_periods: String,
    pub right_periods_span: Span,
    pub right_exo: Name,
    pub right_exo_span: Span,
    pub weight_text: String,
    pub weight_span: Span,
    /// The weight expression, when one was read.
    pub weight_expr: Option<ExprId>,
    pub span: Span,
}

/// One `moment_calibration;` … `end;` block.
#[derive(Clone, Debug)]
pub struct MomentCalibrationBlock {
    pub(crate) parse_order: usize,
    pub(crate) opener_tokens: Range<usize>,
    pub span: Span,
    pub rows: Vec<MomentCalibrationRow>,
}

/// One `name, name(lags), range;` row.
#[derive(Clone, Debug)]
pub struct MomentCalibrationRow {
    pub(crate) active_tokens: Range<usize>,
    pub first: Name,
    pub first_span: Span,
    pub second: Name,
    pub second_span: Span,
    /// `None` when there is no `(…)`; 7.1 defaults this to `0`.
    pub lags: Option<String>,
    pub lags_span: Option<Span>,
    pub range: CalibrationRange,
    pub span: Span,
}

/// One `irf_calibration;` … `end;` block.
#[derive(Clone, Debug)]
pub struct IrfCalibrationBlock {
    pub(crate) parse_order: usize,
    pub(crate) opener_tokens: Range<usize>,
    pub span: Span,
    /// The block wrote `(relative_irf)`.
    pub relative_irf: bool,
    pub rows: Vec<IrfCalibrationRow>,
}

/// One `name(periods), exo, range;` row.
#[derive(Clone, Debug)]
pub struct IrfCalibrationRow {
    pub(crate) active_tokens: Range<usize>,
    pub endogenous: Name,
    pub endogenous_span: Span,
    /// `None` when there is no `(…)`; 7.1 defaults this to `1`.
    pub periods: Option<String>,
    pub periods_span: Option<Span>,
    pub exogenous: Name,
    pub exogenous_span: Span,
    pub range: CalibrationRange,
    pub span: Span,
}

/// The third column of a `moment_calibration` / `irf_calibration` row.
#[derive(Clone, Debug)]
pub enum CalibrationRange {
    /// `[0.5, 1.2]`, `[0, Inf]`.
    Bracket {
        lower: String,
        upper: String,
        span: Span,
    },
    /// `+`
    Plus { span: Span },
    /// `-`
    Minus { span: Span },
}

/// `dsge_var` forms on one `estimation` statement.
#[derive(Clone, Copy, Debug, Default)]
pub struct EstimationDsgeVarStmt {
    pub estimated: Option<Span>,
    pub calibrated: Option<Span>,
}

/// One `estimation` statement, in file order.
#[derive(Clone, Debug)]
pub struct EstimationStatement {
    /// The command identifier's span. The **E227** row points here.
    pub span: Span,
    /// This statement carried `datafile=`.
    pub has_datafile: bool,
    /// Only the written options that locate heteroskedastic observations.
    pub data_options: Vec<FamilyOption>,
}

/// A literal `@#include` filename plus the directive's byte span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncludeDirective {
    pub filename: String,
    pub span: Span,
}

/// An `@#includepath` argument plus the directive's byte span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncludePathDirective {
    pub argument: String,
    pub span: Span,
}

/// A pre-expand `@#` directive other than `@#include`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacroDirective {
    /// Directive name, lowercased (`if`, `for`, `error`, …).
    pub kind: String,
    /// Rest of the directive after the name (quotes kept). `None` if empty.
    pub argument: Option<String>,
    pub span: Span,
}

/// A pre-expand `@{…}` interpolation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacroInterp {
    /// Text between `@{` and `}`.
    pub inner: String,
    pub span: Span,
}

/// Parser recovery recorded on `Model`. Not a formatted diagnostic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseIssue {
    pub kind: ParseIssueKind,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseIssueKind {
    /// Pinned Bison syntax sentence while reading a new surface.
    BisonSyntax(String),
    /// A complete command lacks its final `;`. The refusing token still owns
    /// the official message and range; active tokens prove the edit separately.
    BisonMissingSemi {
        message: String,
        active_tokens: std::ops::Range<usize>,
    },
    MissingEnd {
        keyword: String,
        last_stmt_semi: Option<u32>,
        next_block_label: Option<String>,
        insert_offset: u32,
    },
    MissingDeclSemi {
        keyword: String,
        next_is_assign: bool,
        /// `None` when the declaration runs to EOF with no following `;`.
        next_span: Option<Span>,
    },
    MissingAssignSemi {
        name: String,
    },
    MissingFinalSemi {
        keyword: String,
        body_code_end: u32,
    },
    /// `model_remove;` / `model_remove();` / `model_remove([]);`
    MissingSurgeryTag {
        keyword: String,
    },
    /// A double-quoted string. 7.1's lexer accepts only single quotes in the grammar,
    /// so this is lexer junk wherever it appears (verbatim blocks pass raw text through).
    DoubleQuotedString,
    /// `model_remove([name=e1]);` — 7.1 wants the value in single quotes.
    SurgeryTagUnquoted {
        keyword: String,
    },
    /// `model_replace('tag'); end;` — the grammar wants an equation list.
    EmptyReplaceBody,
    KeywordTypo {
        found: String,
        correct: String,
    },
    /// At statement head an `<INITIAL>` keyword followed by `=` is that keyword,
    /// not an assignment. 7.1: `syntax error, unexpected EQUAL, expecting ';' or '('`.
    UnexpectedEqual,
    /// `end = 0;` inside an assignment block. `end` is the closer, so this is
    /// not a name. 7.1: `syntax error, unexpected IDENTIFIER, expecting ';'`.
    UnexpectedEndAssign,
    /// `end` used as a name inside an equation. The block rule returns `END`.
    /// 7.1: `syntax error, unexpected END`.
    UnexpectedEnd,
    MissingShocksSemi {
        family: ShocksSemiFamily,
        /// Next keyword, `var` name, or `stderr`/`corr` depending on `family`.
        label: String,
        fix_start: u32,
        fix_end: u32,
    },
}

/// Message/fix family for a missing `;` inside `shocks`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShocksSemiFamily {
    BeforeKeyword,
    AfterVar,
    EndOfStmt,
}

/// Final event facts for one immutable analysis. Callers share this index within
/// their existing pass; mutable public Model fields do not retain stale caches.
#[derive(Debug)]
pub(crate) struct FinalSymbolTypes {
    kinds: HashMap<Name, SymbolKind>,
    changed: HashSet<Name>,
}

#[cfg(test)]
thread_local! {
    pub(crate) static PARAMETER_VIEWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static FINAL_TYPE_EVENT_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static DIMENSION_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static HISTORY_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod symbol_history_tests {
    use super::*;
    use crate::engine::language::parser::parse_with_lines;

    #[test]
    fn each_expression_read_resolves_its_current_symbol_once() {
        // The callback, role check and constructor see the same symbol
        // event. Repeating a term should add only one history read.
        for (before, after) in [
            ("model; y=", "; end;"),
            ("steady_state_model; y=", "; end;"),
            ("p=", "; model; y=p; end;"),
        ] {
            let read = |n| {
                let terms = std::iter::repeat_n("q", n).collect::<Vec<_>>().join("+");
                let text = format!("var y; parameters p q; q=1; {before}{terms}{after}");
                HISTORY_VISITS.set(0);
                let model = parse_with_lines(&text, &[]);
                let visits = HISTORY_VISITS.get();
                assert!(model.parse_issues.is_empty(), "{text}");
                let q = model.intern.lookup("q").unwrap();
                let model_reads = model
                    .model_expression_uses
                    .iter()
                    .filter(|r| r.name == q)
                    .count();
                let other_reads = model
                    .outside_expression_uses
                    .iter()
                    .filter(|r| r.0 == q)
                    .count();
                assert_eq!(model_reads + other_reads, n, "{before}");
                visits
            };
            let initial = read(1);
            for n in [7, 61, 135] {
                let visits = read(n);
                assert!(
                    visits < initial + n,
                    "{before} had {visits} visits for {n} terms, from {initial} for one"
                );
            }
        }
    }

    #[test]
    fn dimension_checks_avoid_scanning_unrelated_declarations_at_each_read() {
        // Calibration and steady-state reads used to search the whole
        // declaration list per name. Only a prior change can clear the
        // dimension at the captured event, even at a repeated macro span.
        for width in [1, 17, 311] {
            let names = (0..width)
                .map(|i| format!("p{i}"))
                .collect::<Vec<_>>()
                .join(" ");
            for dimension in ["", "(heterogeneity=hh)"] {
                let source = format!(
                    "heterogeneity_dimension hh; var y; parameters{dimension} {names}; model; y=p0; end;"
                );
                let model = parse_with_lines(&source, &[]);
                assert_eq!(model.parameters.len(), width);
                DIMENSION_VISITS.set(0);
                for decl in &model.parameters {
                    assert_eq!(
                        model.heterogeneous_in_context(decl.name, decl.symbol_type_context),
                        !dimension.is_empty()
                    );
                    assert!(!model.heterogeneous_in_context(decl.name, SymbolContext(0)));
                }
                assert!(
                    DIMENSION_VISITS.get() <= width,
                    "{} declaration visits for {width} parameters",
                    DIMENSION_VISITS.get()
                );

                let mut copy = model.clone();
                let first = &mut copy.parameters[0];
                let name = first.name;
                first.heterogeneity = if dimension.is_empty() {
                    Some((name, first.span))
                } else {
                    None
                };
                assert_eq!(
                    copy.heterogeneous_in_context(name, copy.symbol_context()),
                    dimension.is_empty()
                );
            }
        }
        for tail in [
            "",
            "change_type(parameters) x;",
            "change_type(varexo_det) x; change_type(var) x;",
            "model; [endogenous='x'] x=0; end;",
            "var x; var(heterogeneity=hh) x;",
            "model; [name='x'] x=0; end; model_remove('x');",
        ] {
            let source = format!(
                "heterogeneity_dimension hh;\n@#for i in 1:3\nvar(heterogeneity=hh) v@{{i}};\n@#endfor\nvar(heterogeneity=hh) x; {tail}"
            );
            let model = parse_with_lines(&source, &[]);
            let fallback = model.clone();
            for event in &model.symbol_type_events {
                for end in 0..=model.symbol_type_events.len() {
                    assert_eq!(
                        model.heterogeneous_in_context(event.name, SymbolContext(end)),
                        fallback.heterogeneous_in_context(event.name, SymbolContext(end)),
                        "{source} at {end}"
                    );
                }
            }
        }
    }

    #[test]
    fn unchanged_declarations_are_proved_once_and_mutable_copies_reselect() {
        // Repeated type filtering used to visit every symbol for every
        // diagnostic. A moved or duplicate name must keep the first preferred
        // declaration, even if a snapshot has already served a different view.
        for count in [1, 16, 128] {
            for suffix in [
                "",
                "varexo_det news;",
                "change_type(var) p1;",
                "parameters p1;",
                "change_type(parameters) y;",
            ] {
                let source = format!(
                    "var y; varexo e eps;\n@#for i in 1:{count}\nparameters p@{{i}};\n@#endfor\n{suffix}"
                );
                let parsed = parse_with_lines(&source, &[]);
                let mut editable = parsed.clone();
                let snapshot = crate::engine::analysis::snapshot(parsed);
                let declarations = |model: &Model| {
                    [
                        &["var"][..],
                        &["parameters"],
                        &["varexo", "varexo_det"],
                        &["var", "parameters", "varexo"],
                    ]
                    .map(|kinds| {
                        model
                            .final_decls(kinds)
                            .into_iter()
                            .map(|d| (d.name, d.parse_order))
                            .collect::<Vec<_>>()
                    })
                };
                let expected = declarations(&editable);
                HISTORY_VISITS.set(0);
                for _ in 0..3 {
                    assert_eq!(declarations(&snapshot), expected, "{source}");
                }
                if suffix.is_empty() {
                    assert!(
                        HISTORY_VISITS.get() <= count + 3,
                        "{} type visits for {count} parameters",
                        HISTORY_VISITS.get()
                    );
                }
                editable.parameters.clear();
                let mut copy = snapshot.as_ref().clone();
                copy.parameters.clear();
                assert_eq!(declarations(&copy), declarations(&editable));
                assert_eq!(declarations(&snapshot), expected);
            }
        }
    }

    #[test]
    fn immutable_final_views_reuse_history_and_match_the_editable_fallback() {
        // Rescanning every type event per view used to repeat the same work
        // across diagnostics, inventory and completion on a single snapshot.
        for count in [2, 32, 256] {
            let text = format!(
                "var y;\n@#for i in 1:{count}\nparameters p@{{i}};\n@#if i>1\nchange_type(varexo) p@{{i}};\n@#endif\n@#endfor\nmodel; y=p1; end;"
            );
            let indexed = parse_with_lines(&text, &[]);
            let editable = indexed.clone();
            let names = |model: &Model, kinds: &[&str]| {
                model
                    .final_decls(kinds)
                    .into_iter()
                    .map(|d| (d.name, d.parse_order))
                    .collect::<Vec<_>>()
            };
            for kinds in [
                &["var"][..],
                &["parameters"],
                &["varexo", "varexo_det"],
                &["var", "parameters", "varexo"],
            ] {
                let expected = names(&editable, kinds);
                FINAL_TYPE_EVENT_VISITS.set(0);
                assert_eq!(names(&indexed, kinds), expected);
                assert_eq!(FINAL_TYPE_EVENT_VISITS.get(), 0, "{kinds:?} {count}");
            }
        }
    }

    #[test]
    fn snapshots_skip_other_names_and_keep_event_order_separate_from_source_order() {
        for n in [2, 17, 64] {
            let mut text = String::from("var x;\n");
            for i in 0..n {
                text.push_str(&format!("parameters p{i};\n"));
            }
            text.push_str(
                "@#for i in 1:2\nchange_type(parameters) x;\nchange_type(var) x;\n@#endfor\n",
            );
            let model = parse_with_lines(&text, &[]);
            let events = &model.symbol_type_events;
            let x = model.intern.lookup("x").unwrap();
            assert_eq!(events.iter().filter(|e| e.name == x).count(), 5);
            HISTORY_VISITS.set(0);
            for decl in &model.parameters {
                assert_eq!(model.final_symbol_kind(decl.name), Some("parameters"));
            }
            assert!(
                HISTORY_VISITS.get() <= n,
                "{} visits for {n} names",
                HISTORY_VISITS.get()
            );
            for e in events {
                for end in 0..=events.len() {
                    let expected = events[..end].iter().rev().find(|v| v.name == e.name);
                    assert_eq!(
                        model.symbol_kind_in_context(e.name, SymbolContext(end)),
                        expected.map(|v| v.kind.as_str())
                    );
                }
                for byte in events.iter().flat_map(|v| [v.span.start, v.span.end]) {
                    let expected = events
                        .iter()
                        .rev()
                        .find(|v| v.name == e.name && v.span.start < byte);
                    assert_eq!(
                        model.symbol_kind_before(e.name, byte),
                        expected.map(|v| v.kind.as_str())
                    );
                }
            }
            for mut owned in [model.clone(), crate::parse(&text)] {
                let p = owned.intern.lookup("p0").unwrap();
                owned.symbol_type_events.last_mut().unwrap().name = p;
                assert_eq!(owned.final_symbol_kind(p), Some("var"));
                assert_eq!(owned.final_symbol_kind(x), Some("parameters"));
            }
        }
    }
}

impl FinalSymbolTypes {
    pub(crate) fn collect(model: &Model) -> Self {
        let mut result = Self {
            kinds: HashMap::new(),
            changed: HashSet::new(),
        };
        for event in &model.symbol_type_events {
            if crate::engine::control::cancelled() {
                break;
            }
            #[cfg(test)]
            FINAL_TYPE_EVENT_VISITS.with(|count| count.set(count.get() + 1));
            result.kinds.insert(event.name, event.kind);
            if event.changed {
                result.changed.insert(event.name);
            }
        }
        result
    }

    pub(crate) fn heterogeneity(&self, decl: &Decl) -> Option<Name> {
        decl.heterogeneity
            .filter(|_| !self.changed.contains(&decl.name))
            .map(|(name, _)| name)
    }

    pub(crate) fn kind(&self, name: Name) -> Option<&'static str> {
        self.kinds.get(&name).copied().map(SymbolKind::as_str)
    }

    pub(crate) fn declarations<'a>(&self, model: &'a Model, kinds: &[&str]) -> Vec<&'a Decl> {
        Self::select(model, kinds, |name| self.kind(name))
    }

    fn select<'a>(
        model: &'a Model,
        kinds: &[&str],
        kind_of: impl Fn(Name) -> Option<&'static str>,
    ) -> Vec<&'a Decl> {
        let lists = model.declaration_lists();
        let mut seen = HashSet::new();
        // Prefer a declaration written with the requested kind even when
        // change_type later moved another declaration to the same kind.
        lists
            .into_iter()
            .filter(|(_, kind)| kinds.contains(kind))
            .chain(lists.into_iter().filter(|(_, kind)| !kinds.contains(kind)))
            .flat_map(|(list, kind)| list.iter().map(move |decl| (decl, kind)))
            .chain(
                model
                    .retyped_trend_decls
                    .iter()
                    .map(|decl| (decl, "trend_var")),
            )
            .take_while(|_| !crate::engine::control::cancelled())
            .filter(|(decl, written)| kinds.contains(&kind_of(decl.name).unwrap_or(written)))
            .map(|(decl, _)| decl)
            .filter(|decl| seen.insert(decl.name))
            .collect()
    }
}

impl Model {
    /// The written lexer includes inactive text and excludes generated
    /// tokens. The immutable source owner checks the actual bytes, even
    /// after a caller replaces the public model's source.
    pub(crate) fn written_tokens(&self) -> std::sync::Arc<Vec<super::lexer::Token>> {
        match &self.macro_source {
            Some(source) => source.raw_tokens(&self.source),
            None => std::sync::Arc::new(super::lexer::tokenize(&self.source)),
        }
    }

    /// Only immutable source bytes determine line and column positions.
    /// A public model can be edited, even without changing the byte count.
    pub(crate) fn line_index(&self) -> std::sync::Arc<super::span::LineIndex> {
        match &self.macro_source {
            Some(raw) if *raw.normalized == self.source => raw.line_index(),
            _ => std::sync::Arc::new(super::span::LineIndex::new(&self.source)),
        }
    }

    fn has_indexed_history(&self) -> bool {
        self.history.previous.len() == self.symbol_type_events.len()
    }

    /// The duplicate checker still handles re-declarations in execution
    /// order. A public copy has no index and can have different events.
    pub(crate) fn declarations_are_unique(&self) -> bool {
        self.has_indexed_history() && !self.history.repeated_declaration
    }

    /// A second immutable parse with identical token positions can keep
    /// the indices that the public editable Clone intentionally drops.
    #[cfg(feature = "mcp-reuse")]
    pub(crate) fn fork_for_literal(&self) -> Self {
        let h = &self.history;
        Self {
            history: ParseHistory {
                literal_edits: Default::default(),
                latest: h.latest.clone(),
                previous: h.previous.clone(),
                repeated_declaration: h.repeated_declaration,
                dimensions: h.dimensions.clone(),
                statement_steps: h.statement_steps.clone(),
                model_names: h.model_names.clone(),
                assignment_context: h.assignment_context.clone(),
                local_reads: h.local_reads.clone(),
                checked_reads: h.checked_reads.clone(),
                unique_equations: h.unique_equations.clone(),
                checked_operators: h.checked_operators.clone(),
                checked_parameter_timing: h.checked_parameter_timing.clone(),
                run_commands: h.run_commands.clone(),
                ordinary: h.ordinary.clone(),
            },
            direct_declarations: self.direct_declarations.completed().unwrap_or_default(),
            timing_analysis: self.timing_analysis.completed().unwrap_or_default(),
            companion_sites: self.companion_sites.completed().unwrap_or_default(),
            parse_diagnostics: self.parse_diagnostics.completed().unwrap_or_default(),
            ..self.clone()
        }
    }

    pub(crate) fn into_editable(mut self) -> Self {
        self.history = ParseHistory::default();
        self
    }

    pub(crate) fn push_statement(&mut self, statement: Statement) {
        let id = statement.id;
        // Retain the index only while every parent is unique in expanded
        // token coordinates. Repeated written spans are normal in macro loops.
        if id == self.statements.len()
            && self.history.statement_steps.len() == id
            && self
                .statements
                .last()
                .is_none_or(|s| s.token_range.end <= statement.token_range.start)
        {
            self.history
                .statement_steps
                .push(self.execution_steps.len());
        }
        self.statements.push(statement);
        self.execution_steps.push(ExecutionStep::Statement(id));
    }

    pub(crate) fn ordered_statement_steps(&self) -> Option<&[usize]> {
        let steps = &self.history.statement_steps;
        (steps.len() == self.statements.len()).then_some(steps)
    }

    /// Narrow a search for the statement containing an expanded token.
    /// Editable or overlapping statements still need the caller's full
    /// containment and ambiguity checks.
    pub(crate) fn statement_candidates_at(&self, order: usize) -> &[Statement] {
        if self.ordered_statement_steps().is_none() {
            return &self.statements;
        }
        let index = self
            .statements
            .partition_point(|s| s.token_range.end <= order);
        match self.statements.get(index) {
            Some(statement) if statement.token_range.start <= order => {
                std::slice::from_ref(statement)
            }
            _ => &[],
        }
    }

    pub(crate) fn push_symbol_event(&mut self, event: SymbolTypeEvent) {
        let history = &mut self.history;
        let count = self.symbol_type_events.len();
        if history.previous.len() == count {
            let slot = event.name.index();
            if slot >= history.latest.len() {
                history.latest.resize(slot + 1, 0);
            }
            let prior = history.latest[slot];
            history.repeated_declaration |= prior != 0 && !event.changed;
            history.previous.push(prior);
            history.latest[slot] = count + 1;
        }
        self.symbol_type_events.push(event);
    }

    /// Expression reads can only introduce previously unknown local names
    /// and external calls. Undo those events without rebuilding earlier links.
    pub(crate) fn discard_implicit_declarations(&mut self, from: usize) {
        while self.symbol_type_events.len() > from {
            let event = self.symbol_type_events.pop().unwrap();
            debug_assert!(matches!(
                event.kind,
                SymbolKind::ModFileLocal | SymbolKind::ExternalFunction
            ));
            let prior = self.history.previous.pop().unwrap();
            debug_assert_eq!(prior, 0);
            self.history.latest[event.name.index()] = prior;
        }
        while self
            .type_event_occurrences
            .last()
            .is_some_and(|(event, _)| *event >= from)
        {
            self.type_event_occurrences.pop();
        }
    }

    /// Newest first, retaining event numbers even when source spans repeat.
    pub(crate) fn symbol_events_rev(
        &self,
        name: Name,
    ) -> impl Iterator<Item = (usize, &SymbolTypeEvent)> {
        let events = &self.symbol_type_events;
        let history = &self.history;
        let indexed = self.has_indexed_history();
        let mut next = if indexed {
            history
                .latest
                .get(name.index())
                .copied()
                .unwrap_or_default()
        } else {
            events.len()
        };
        std::iter::from_fn(move || {
            while let Some(index) = next.checked_sub(1) {
                #[cfg(test)]
                HISTORY_VISITS.update(|v| v + 1);
                next = if indexed {
                    history.previous[index]
                } else {
                    index
                };
                if events[index].name == name {
                    return Some((index, &events[index]));
                }
            }
            None
        })
    }

    /// Written ranges discarded by this model's selected macro execution.
    pub fn inactive_macro_spans(&self) -> &[Span] {
        self.macro_discarded.as_deref().unwrap_or(&[])
    }

    pub fn analysis_configuration(
        &self,
    ) -> &crate::engine::analysis_configuration::AnalysisConfiguration {
        static SOURCE: std::sync::OnceLock<
            crate::engine::analysis_configuration::AnalysisConfiguration,
        > = std::sync::OnceLock::new();
        self.analysis_context
            .as_ref()
            .map(|context| &context.analysis.choices)
            .unwrap_or_else(|| SOURCE.get_or_init(Default::default))
    }

    pub fn analysis_selection(&self) -> &crate::engine::analysis_configuration::AnalysisSelection {
        static SOURCE: std::sync::OnceLock<
            crate::engine::analysis_configuration::AnalysisSelection,
        > = std::sync::OnceLock::new();
        self.analysis_context
            .as_ref()
            .map(|context| &context.analysis.selection)
            .unwrap_or_else(|| {
                SOURCE.get_or_init(
                    || crate::engine::analysis_configuration::AnalysisSelection {
                        configuration_id:
                            crate::engine::analysis_configuration::AnalysisConfiguration::default()
                                .configuration_id(),
                        name: None,
                        preview: false,
                        invocation_scope: "explicit_macro_inputs",
                    },
                )
            })
    }

    pub fn is_analysis_preview(&self) -> bool {
        self.analysis_context
            .as_ref()
            .is_some_and(|context| context.analysis.choices.is_preview())
    }
    pub(crate) fn model_local_action_attempted(&self, equation: &Equation) -> bool {
        !equation
            .lhs_expr
            .is_some_and(|target| self.unattempted_model_local_targets.contains(&target))
    }

    /// Roles that ParsingDriver allows in an ordinary expression outside model.
    pub(crate) fn outside_expression_symbol_is_valid(
        &self,
        name: Name,
        context: SymbolContext,
    ) -> bool {
        self.outside_expression_kind_is_valid(
            name,
            context,
            self.symbol_kind_in_context(name, context),
        )
    }

    pub(crate) fn outside_expression_kind_is_valid(
        &self,
        name: Name,
        context: SymbolContext,
        kind: Option<&str>,
    ) -> bool {
        !self.heterogeneous_in_context(name, context)
            && !matches!(
                kind,
                Some(
                    "model_local_variable"
                        | "external_function"
                        | "epilogue"
                        | "trend_var"
                        | "log_trend_var"
                        | "excluded"
                )
            )
    }

    /// ParsingDriver validates steady-state outputs after reading their RHS.
    pub(crate) fn steady_state_target_is_valid(&self, target: &SteadyStateTarget) -> bool {
        matches!(
            self.symbol_kind_in_context(target.name, target.symbol_type_context),
            None | Some("var" | "parameters" | "mod_file_local")
        ) && !self.heterogeneous_in_context(target.name, target.symbol_type_context)
    }

    /// A rejected model row makes uses and counts from that body incomplete.
    pub(crate) fn model_rows_rejected(&self) -> bool {
        self.invocation_analysis
            .as_ref()
            .is_some_and(|analysis| analysis.failure.is_some())
            || self.parse_issues.iter().any(|issue| {
                self.model_block
                    .into_iter()
                    .chain(self.heterogeneous_models.iter().map(|block| block.span))
                    .any(|block| block.start <= issue.span.start && issue.span.start <= block.end)
            })
    }

    pub fn name(&self, name: Name) -> &str {
        self.intern.get(name)
    }

    /// The spans of every statement this parser read on purpose, so the text-level
    /// passes (invalid identifiers, missing semicolons) can leave their contents
    /// alone. Every parsed surface must be listed here, or the passes will read its
    /// option values as declarations or as parameter assignments.
    pub fn statement_spans(&self) -> Vec<Span> {
        let mut spans: Vec<Span> = self
            .semi_structural_commands
            .iter()
            .map(|command| command.span)
            .chain(self.pac_target_info.iter().map(|block| block.span))
            .chain(self.deterministic_trends.iter().map(|block| block.span))
            .chain(self.shock_blocks.iter().map(|block| block.span))
            .chain(self.shock_paths.iter().map(|block| block.span))
            .chain(self.controlled_paths.iter().map(|block| block.span))
            .chain(self.databases.iter().map(|decl| decl.span))
            .chain(self.subsamples.iter().map(|item| match item {
                SubsampleInstruction::Declare { span, .. }
                | SubsampleInstruction::Copy { span, .. } => *span,
            }))
            .chain(self.set_time.iter().map(|stmt| stmt.span))
            .chain(self.ms_statements.iter().map(|stmt| stmt.span))
            .chain(self.data_statements.iter().map(|stmt| stmt.span))
            .chain(self.dotted_statements.iter().map(|stmt| stmt.span))
            .chain(self.ms_unparsed_spans.iter().copied())
            .chain(self.svar_identifications.iter().map(|block| block.span))
            .chain(
                self.conditional_forecast_paths
                    .iter()
                    .map(|block| block.span),
            )
            .chain(self.mom_statements.iter().map(|stmt| stmt.span))
            .chain(self.matched_moments_blocks.iter().copied())
            .chain(self.matched_irfs.iter().map(|block| block.span))
            .chain(self.matched_irfs_weights.iter().map(|block| block.span))
            .chain(self.moment_calibration.iter().map(|block| block.span))
            .chain(self.irf_calibration.iter().map(|block| block.span))
            .chain(self.heterogeneity_dimensions.iter().map(|dim| dim.span))
            .chain(self.heterogeneous_models.iter().map(|block| block.span))
            .chain(self.heterogeneity_commands.iter().map(|stmt| stmt.span))
            .collect();
        spans.sort_by_key(|span| (span.start, span.end));
        spans
    }

    pub fn macro_incomplete(&self) -> bool {
        self.macro_incomplete_span.is_some()
    }

    /// Last type recorded for `name`, in parser execution order.
    ///
    /// `var_remove` leaves the declaration on its original list and appends an
    /// `excluded` event. A later `change_type` appends the restored type. Callers
    /// that care about the symbol's final type read this, not the raw removal log.
    pub fn final_symbol_kind(&self, name: Name) -> Option<&'static str> {
        self.symbol_events_rev(name)
            .next()
            .map(|(_, event)| event.kind.as_str())
    }

    /// Capture the current parser position; never derive this from a source span.
    pub(crate) fn symbol_context(&self) -> SymbolContext {
        SymbolContext(self.symbol_type_events.len())
    }

    /// Compatibility name for the excluded-name fallback. Internal readers use
    /// the explicit name so that they cannot mistake it for the final table type.
    pub fn final_kind(&self, name: Name) -> Option<&'static str> {
        self.final_kind_or_written_if_excluded(name)
    }

    /// Type at a captured parser position, independent of written source order.
    pub(crate) fn symbol_kind_in_context(
        &self,
        name: Name,
        context: SymbolContext,
    ) -> Option<&'static str> {
        self.symbol_events_rev(name)
            .find(|(index, _)| *index < context.index())
            .map(|(_, event)| event.kind.as_str())
    }

    pub(crate) fn parameter_in_context(&self, name: Name, context: SymbolContext) -> bool {
        self.symbol_kind_in_context(name, context) == Some("parameters")
    }

    /// Whether a name still has its declared dimension at a parser position.
    /// A successful type change makes it ordinary, even if the keyword stays
    /// `var` or `parameters`. Macro copies can share spans, so use event order.
    pub(crate) fn heterogeneous_in_context(&self, name: Name, context: SymbolContext) -> bool {
        let mut known = false;
        if self.has_indexed_history()
            && let Some(dimensions) = &self.history.dimensions
        {
            if dimensions
                .get(&name)
                .is_none_or(|first| first.index() > context.index())
            {
                return false;
            }
            known = true;
        }
        for (index, event) in self.symbol_events_rev(name) {
            if event.changed {
                if index < context.index() {
                    return false;
                }
                // A later endogenous tag or removal may also have moved
                // or cleared the written declaration in the final lists.
                known = false;
            }
        }
        known
            || self
                .endogenous
                .iter()
                .chain(&self.exogenous)
                .chain(&self.parameters)
                .any(|decl| {
                    #[cfg(test)]
                    DIMENSION_VISITS.update(|n| n + 1);
                    decl.name == name
                        && decl.symbol_type_context.index() <= context.index()
                        && decl.heterogeneity.is_some()
                })
    }

    /// An ordinary declaration view at a recorded symbol's first written site.
    /// Implicit locals have a type-event occurrence rather than a declaration
    /// keyword. Preserve its execution order and context without inventing one.
    pub(crate) fn retyped_declaration(&self, name: Name) -> Option<Decl> {
        if let Some(written) = self
            .written_declarations
            .iter()
            .find(|row| row.declaration.name == name)
        {
            return Some(written.declaration.clone());
        }
        let (event_index, event) = self
            .symbol_type_events
            .iter()
            .enumerate()
            .find(|(_, event)| event.name == name && !event.changed)?;
        let (_, occurrence) = self
            .type_event_occurrences
            .iter()
            .find(|(index, _)| *index == event_index)?;
        Some(Decl {
            parse_order: occurrence.end,
            symbol_type_context: SymbolContext(event_index + 1),
            name,
            span: event.span,
            long_name: None,
            tex_name: None,
            log_transform: false,
            heterogeneity: None,
        })
    }

    /// Final type of `name` for a check that asks what the name is.
    ///
    /// This is [`Self::final_symbol_kind`], except an `excluded` name uses the
    /// list it was written on. Removal checks already read that list.
    pub fn final_kind_or_written_if_excluded(&self, name: Name) -> Option<&'static str> {
        match self.final_symbol_kind(name) {
            Some("excluded") | None => self.written_type(name),
            Some(kind) => Some(kind),
        }
    }

    fn written_type(&self, name: Name) -> Option<&'static str> {
        if self.endogenous.iter().any(|decl| decl.name == name) {
            Some("var")
        } else if self
            .deterministic_exogenous
            .iter()
            .any(|decl| decl.name == name)
        {
            Some("varexo_det")
        } else if self.exogenous.iter().any(|decl| decl.name == name) {
            Some("varexo")
        } else if self.parameters.iter().any(|decl| decl.name == name) {
            Some("parameters")
        } else {
            None
        }
    }

    /// Type `name` has at byte `at`: the last declaration or type change written
    /// before it. This source-position reader does not recover macro execution
    /// order; internal parse-time checks use their captured parser context.
    pub fn symbol_kind_before(&self, name: Name, at: u32) -> Option<&'static str> {
        self.symbol_events_rev(name)
            .find(|(_, event)| event.span.start < at)
            .map(|(_, event)| event.kind.as_str())
    }

    /// Aggregate endogenous declarations by final type, first declaration per
    /// name. Declarations stay on their written list, so a `change_type(var)`
    /// parameter or exogenous name is endogenous here and a retyped `var` is not.
    pub fn final_endogenous(&self) -> Vec<&Decl> {
        if self.has_indexed_history() {
            let mut declarations = self.final_decls(&["var"]);
            declarations.retain(|decl| self.final_heterogeneity(decl).is_none());
            return declarations;
        }
        let types = FinalSymbolTypes::collect(self);
        types
            .declarations(self, &["var"])
            .into_iter()
            .filter(|decl| types.heterogeneity(decl).is_none())
            .collect()
    }

    /// A successful type change makes a heterogeneous declaration ordinary.
    /// Keep the written dimension on `Decl` for source-oriented reads.
    pub(crate) fn final_heterogeneity(&self, decl: &Decl) -> Option<Name> {
        let (dimension, _) = decl.heterogeneity?;
        let changed = self.symbol_events_rev(decl.name).any(|(_, event)| {
            #[cfg(test)]
            FINAL_TYPE_EVENT_VISITS.with(|count| count.set(count.get() + 1));
            event.changed
        });
        if changed { None } else { Some(dimension) }
    }

    /// Parameter declarations by final type, first declaration per name, the
    /// same way `final_endogenous` reads endogenous ones.
    pub fn final_parameters(&self) -> Vec<&Decl> {
        #[cfg(test)]
        PARAMETER_VIEWS.update(|n| n + 1);
        self.final_decls(&["parameters"])
    }

    /// Heterogeneous endogenous among the types recorded so far. Parsing SUM
    /// captures this answer before later directives can change the symbol.
    pub(crate) fn is_heterogeneous_endogenous(&self, name: Name) -> bool {
        self.final_kind_or_written_if_excluded(name) == Some("var")
            && self
                .endogenous
                .iter()
                .any(|decl| decl.name == name && self.final_heterogeneity(decl).is_some())
    }

    /// First declaration per name whose final type is one of `kinds`.
    fn declaration_lists(&self) -> [(&[Decl], &'static str); 4] {
        [
            (&self.endogenous, "var"),
            (&self.exogenous, "varexo"),
            (&self.deterministic_exogenous, "varexo_det"),
            (&self.parameters, "parameters"),
        ]
    }

    /// For ordinary immutable models the written lists can serve every
    /// final-type view directly. Repeated names, dimensions and retyping
    /// keep the full preference and deduplication rules in select().
    /// This includes varexo_det, also stored on the combined exogenous list.
    pub(crate) fn has_direct_declarations(&self) -> bool {
        self.direct_declarations.is_enabled()
            && self.has_indexed_history()
            && *self.direct_declarations.get_or_compute(|| {
                if !self.retyped_trend_decls.is_empty() || !self.deterministic_exogenous.is_empty()
                {
                    return false;
                }
                let mut seen = vec![false; self.intern.len()];
                for (list, written) in self.declaration_lists() {
                    for decl in list {
                        if crate::engine::control::cancelled()
                            || decl.heterogeneity.is_some()
                            || seen
                                .get_mut(decl.name.index())
                                .is_none_or(|slot| std::mem::replace(slot, true))
                            || self
                                .final_symbol_kind(decl.name)
                                .is_some_and(|kind| kind != written)
                        {
                            return false;
                        }
                    }
                }
                true
            })
    }

    pub(crate) fn final_decls(&self, kinds: &[&str]) -> Vec<&Decl> {
        if self.has_direct_declarations() {
            return self
                .declaration_lists()
                .into_iter()
                .filter(|(_, kind)| kinds.contains(kind))
                .flat_map(|(list, _)| list)
                .take_while(|_| !crate::engine::control::cancelled())
                .collect();
        }
        if self.has_indexed_history() {
            FinalSymbolTypes::select(self, kinds, |name| self.final_symbol_kind(name))
        } else {
            // Public models and clones may have edited event lists. Build
            // one current index for the pass instead of scanning per name.
            FinalSymbolTypes::collect(self).declarations(self, kinds)
        }
    }

    /// Final type is `varexo` or `varexo_det`, falling back to the written lists.
    pub fn final_exogenous(&self, name: Name) -> bool {
        match self.final_symbol_kind(name) {
            Some(kind) => matches!(kind, "varexo" | "varexo_det"),
            None => self.exogenous.iter().any(|decl| decl.name == name),
        }
    }

    /// True when a `model_remove` took `name` out of the model **after** byte `at`: the
    /// statement at `at` was written while the name was still endogenous.
    pub fn surgery_exit_after(&self, name: Name, at: u32) -> bool {
        self.surgery_exits
            .iter()
            .any(|exit| exit.name == name && exit.statement.start > at)
    }

    /// True when a `model_remove` **dropped** `name` (excluded, not exogenous) after `at`.
    pub fn dropped_by_surgery_after(&self, name: Name, at: u32) -> bool {
        self.surgery_exits.iter().any(|exit| {
            exit.name == name && exit.statement.start > at && exit.kind == SurgeryKind::Dropped
        })
    }

    /// `ModFileStructure::isStochasticContext`, plus `ramsey_policy` (sets `stoch_simul_present`).
    pub fn is_stochastic_context(&self) -> bool {
        self.stoch_simul_span.is_some()
            || self.estimation_span.is_some()
            || self.policy_commands.contains(&PolicyCommand::Osr)
            || self
                .policy_commands
                .contains(&PolicyCommand::DiscretionaryPolicy)
            || self.calib_smoother_span.is_some()
            || self.identification_span.is_some()
            || self.method_of_moments_span.is_some()
            || self.sensitivity_span.is_some()
            || self.extended_path_span.is_some()
            || self.ramsey_policy_span.is_some()
    }

    /// PF/PFEE **solver** context (`simul` counts). Setup alone does not.
    pub fn is_pf_solver_context(&self) -> bool {
        self.perfect_foresight_solver_span.is_some()
            || self.pfee_solver_span.is_some()
            || !self.simul_spans.is_empty()
    }

    pub(crate) fn usage_roots(&self) -> impl Iterator<Item = ExprId> + '_ {
        self.equations
            .iter()
            .chain(
                self.heterogeneous_models
                    .iter()
                    .flat_map(|block| &block.equations),
            )
            .filter(|eq| !eq.is_local)
            .flat_map(|eq| [eq.lhs_expr, eq.rhs_expr].into_iter().flatten())
    }

    /// Non-`#` model equations, including `[static]`.
    pub fn non_local_equation_count(&self) -> usize {
        self.equations.iter().filter(|eq| !eq.is_local).count()
    }

    /// Identifier refs in `eq`, walking `lhs_expr` then `rhs_expr`.
    pub fn ident_refs(&self, eq: &Equation) -> Vec<IdentRef> {
        let mut out = Vec::new();
        self.visit_ident_refs(eq, &mut |reference| out.push(reference));
        out
    }

    /// Feed one consumer directly, in the same order as `ident_refs`.
    pub(crate) fn visit_ident_refs(&self, eq: &Equation, visit: &mut dyn FnMut(IdentRef)) {
        if !eq.steady_state_targets.is_empty() {
            for target in &eq.steady_state_targets {
                if crate::engine::control::cancelled() {
                    return;
                }
                visit(IdentRef {
                    name: target.name,
                    span: target.span,
                    timing: 0,
                    timing_span: None,
                });
            }
        } else if let Some(id) = eq.lhs_expr {
            self.exprs.visit_idents(id, visit);
        }
        if let Some(id) = eq.rhs_expr {
            self.exprs.visit_idents(id, visit);
        }
    }

    pub fn summary(&self) -> ParseSummary {
        ParseSummary {
            endogenous: self
                .endogenous
                .iter()
                .map(|d| self.name(d.name).to_string())
                .collect(),
            exogenous: self
                .exogenous
                .iter()
                .map(|d| self.name(d.name).to_string())
                .collect(),
            parameters: self
                .parameters
                .iter()
                .map(|d| self.name(d.name).to_string())
                .collect(),
            n_model_equations: self.equations.len(),
            n_steady_state_equations: self.steady_state_equations.len(),
            n_initval_entries: self.initval.len(),
            is_linear: self.is_linear,
            has_model_block: self.model_block.is_some(),
            has_steady_state_model_block: self.ss_block.is_some(),
            has_initval_block: self.initval_block.is_some(),
            has_shocks_block: self.shocks_block.is_some(),
        }
    }
}

#[cfg(all(test, feature = "mcp-reuse"))]
#[test]
fn identifier_reads_share_one_buffer_across_both_sides_of_an_equation() {
    // Diagnostics, timing and equation projections used to collect the
    // whole RHS in a second vector, then copy every read into the result.
    use crate::retained_memory::{Owner, Scope};
    for count in [3, 13, 59] {
        for separator in [" + ", "\r\n + "] {
            let terms = (1..=count).map(|i| format!("x(-{i})")).collect::<Vec<_>>();
            let text = format!("var x; model; x = {}; end;", terms.join(separator));
            let model = crate::parse(&text);
            let owner = Owner::new();
            let reads = {
                let _scope = Scope::enter(std::sync::Arc::clone(&owner));
                model.ident_refs(&model.equations[0])
            };
            assert_eq!(reads.len(), count + 1);
            for (i, read) in reads.iter().enumerate() {
                assert_eq!(model.name(read.name), "x");
                assert_eq!(read.timing, -(i as i32));
                assert_eq!(
                    &model.source[read.span.start as usize..read.span.end as usize],
                    "x"
                );
            }
            assert_eq!(
                owner.peak_bytes(),
                owner.bytes(),
                "copied reads for {count} terms"
            );
        }
    }
}

/// Library `ParseSummary` snapshot (names, counts, and block flags).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParseSummary {
    pub endogenous: Vec<String>,
    pub exogenous: Vec<String>,
    pub parameters: Vec<String>,
    pub n_model_equations: usize,
    pub n_steady_state_equations: usize,
    pub n_initval_entries: usize,
    pub is_linear: bool,
    pub has_model_block: bool,
    pub has_steady_state_model_block: bool,
    pub has_initval_block: bool,
    pub has_shocks_block: bool,
}
