//! Immutable written macro scan shared by execution and source intelligence.

use std::sync::{Arc, Mutex};

use crate::engine::analysis_configuration::{DirectiveSite, source_revision};
use crate::engine::language::lexer::{Token, tokenize_raw};
use crate::engine::language::macro_expand::{
    MacroEvalError, scan_macro_source, source_syntax_sites,
};
use crate::engine::language::macro_expr::MacroBudget;
use crate::engine::language::span::{LineIndex, SourceLines, Span};

#[test]
fn dense_plain_files_share_comment_spans_and_tokens_under_the_raw_budget() {
    // At about 64k tokens a single comment used to tip a whole stream
    // over 4 MiB. Both readers then lexed the same immutable file again.
    for (rows, fits) in [(8_000, true), (16_000, true), (32_000, false)] {
        let text = Arc::new(format!("/* model */\n{}", "x=1;\n".repeat(rows)));
        let source = MacroSource::build(text.clone(), &mut MacroBudget::new()).unwrap();
        let first = source.raw_lexed(&text);
        let second = source.raw_lexed(&text);
        assert_eq!(first.tokens.len(), rows * 4 + 1);
        assert_eq!(
            first.block_comments.as_deref().unwrap(),
            &[Span::new(0, 11)]
        );
        assert_eq!(Arc::ptr_eq(&first.tokens, &second.tokens), fits, "{rows}");
        assert_eq!(
            Arc::ptr_eq(
                first.block_comments.as_ref().unwrap(),
                second.block_comments.as_ref().unwrap(),
            ),
            fits
        );
    }
}

#[test]
fn normalized_sources_share_unchanged_bytes_and_keep_offsets_and_guards() {
    // An extra CR in a mixed file must not move later UTF-8 byte positions,
    // corrupt the original guard or force a copy in ordinary LF/CRLF files.
    for first in ["\n", "\r\n", "\r"] {
        for second in ["\n", "\r\n", "\r"] {
            let text = Arc::new(format!("// λ 😀{first}var a;{second}a=1;"));
            let source = MacroSource::build(Arc::clone(&text), &mut MacroBudget::new()).unwrap();
            let expected = |ending: &str| if ending == "\r\n" { "\r\n" } else { "\n" };
            assert_eq!(
                *source.normalized,
                format!("// λ 😀{}var a;{}a=1;", expected(first), expected(second))
            );
            assert_eq!(source.normalized.find("a=1"), text.find("a=1"));
            assert_eq!(source.source_revision, source_revision(&text));
            assert_eq!(
                Arc::ptr_eq(&source.normalized, &text),
                first != "\r" && second != "\r"
            );
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct MacroSyntaxRefusal {
    pub span: Span,
    pub code: &'static str,
    pub message: String,
}

#[derive(Clone, Debug)]
pub(crate) struct LexedSource {
    pub tokens: Arc<Vec<Token>>,
    pub block_comments: Option<Arc<[Span]>>,
}

impl LexedSource {
    fn new(text: &str) -> Self {
        let (tokens, comments) = tokenize_raw(text, true);
        Self {
            tokens: Arc::new(tokens),
            block_comments: comments.map(|spans| {
                if spans.is_empty() {
                    Arc::default()
                } else {
                    spans.into()
                }
            }),
        }
    }

    fn bytes(&self) -> usize {
        self.tokens.capacity() * size_of::<Token>()
            + self
                .block_comments
                .as_deref()
                .map_or(0, std::mem::size_of_val)
    }
}

#[derive(Clone, Debug, Default)]
struct RawTokens {
    original: Option<LexedSource>,
    normalized: Option<LexedSource>,
}

impl RawTokens {
    fn bytes(&self) -> usize {
        self.original
            .iter()
            .chain(&self.normalized)
            .map(LexedSource::bytes)
            .sum()
    }
}

#[derive(Debug)]
pub(crate) struct MacroSource {
    pub(crate) lines: SourceLines,
    pub original: Arc<String>,
    pub normalized: Arc<String>,
    pub source_revision: String,
    pub tokens: Arc<[Token]>,
    raw_tokens: Mutex<RawTokens>,
    pub sites: Arc<[DirectiveSite]>,
    pub has_include: bool,
    pub has_definition: bool,
    pub has_branch: bool,
    pub syntax_refusal: Option<MacroSyntaxRefusal>,
    pub work_used: usize,
}

fn normalized_text(original: &Arc<String>) -> Arc<String> {
    match crate::engine::language::parser::normalized_source(original) {
        std::borrow::Cow::Borrowed(_) => Arc::clone(original),
        std::borrow::Cow::Owned(text) => Arc::new(text),
    }
}

impl MacroSource {
    pub(crate) fn is_plain(&self) -> bool {
        use crate::engine::language::lexer::TokenKind;
        matches!(&*self.tokens, [body, end]
            if body.kind == TokenKind::Ident && body.span == Span::new(0, self.normalized.len())
                && end.kind == TokenKind::Eof)
    }

    /// Macro directives can alter token boundaries in the inert parse. Keep
    /// one exact lexer result for readers of these immutable source bytes.
    /// Bare CR normalization preserves offsets but changes those bytes.
    pub(crate) fn raw_tokens(&self, text: &str) -> Arc<Vec<Token>> {
        self.raw_lexed(text).tokens
    }

    pub(crate) fn raw_lexed(&self, text: &str) -> LexedSource {
        let original = self.original.as_str() == text;
        if !original
            && (Arc::ptr_eq(&self.original, &self.normalized) || self.normalized.as_str() != text)
        {
            return LexedSource::new(text);
        }
        let mut cache = self
            .raw_tokens
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let bytes = cache.bytes();
        let slot = if original {
            &mut cache.original
        } else {
            &mut cache.normalized
        };
        if let Some(tokens) = slot.as_ref() {
            return tokens.clone();
        }
        let tokens = LexedSource::new(text);
        // Spellings borrow from the text. Both the token buffer and the
        // optional comment spans count against the same raw-source cap.
        if bytes.saturating_add(tokens.bytes()) <= 4 * 1024 * 1024
            && !crate::engine::control::cancelled()
        {
            *slot = Some(tokens.clone());
        }
        tokens
    }

    /// The new bytes have already passed the ordinary macro scan and budget.
    /// Share only raw offsets. Both normalized and original readers use the
    /// new spelling, and parsing, evaluation and diagnostics run afresh.
    pub(crate) fn reuse_plain_boundaries(&mut self, previous: &Self) {
        if !self.is_plain()
            || !previous.is_plain()
            || self.original.len() != previous.original.len()
        {
            return;
        }
        let Ok(tokens) = previous.raw_tokens.try_lock().map(|tokens| tokens.clone()) else {
            return;
        };
        if tokens.original.is_none() && tokens.normalized.is_none() {
            return;
        }
        if crate::engine::language::lexer::same_plain_token_boundaries(
            &previous.original,
            &self.original,
        ) {
            *self.raw_tokens.get_mut().unwrap_or_else(|e| e.into_inner()) = tokens;
        }
    }

    /// Check a prior written projection without starting or waiting for a lex.
    pub(crate) fn shares_normalized_tokens(&self, tokens: &Arc<Vec<Token>>) -> bool {
        let Ok(cache) = self.raw_tokens.try_lock() else {
            return false;
        };
        let current = if Arc::ptr_eq(&self.normalized, &self.original) {
            &cache.original
        } else {
            &cache.normalized
        };
        current
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(&current.tokens, tokens))
    }

    /// Called only after the parser proves a plain, complete body through
    /// the last semicolon and line comments or whitespace on both tails.
    /// Move an exclusive allocation. A concurrent reader keeps its tokens.
    pub(super) fn move_plain_tokens(&mut self, previous: &mut Self, last: Span) {
        use crate::engine::language::lexer::TokenKind;
        if !Arc::ptr_eq(&self.normalized, &self.original)
            || !Arc::ptr_eq(&previous.normalized, &previous.original)
        {
            return;
        }
        let Some(mut tokens) = previous
            .raw_tokens
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .original
            .take()
        else {
            return;
        };
        let Some(tokens_mut) = Arc::get_mut(&mut tokens.tokens) else {
            return;
        };
        let [.., semi, eof] = tokens_mut.as_mut_slice() else {
            return;
        };
        if semi.kind != TokenKind::Semi || semi.span != last || eof.kind != TokenKind::Eof {
            return;
        }
        eof.span = Span::new(self.original.len(), self.original.len());
        self.raw_tokens
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .original = Some(tokens);
    }

    pub(crate) fn line_index(&self) -> Arc<LineIndex> {
        Arc::clone(
            self.lines
                .get_or_init(|| Arc::new(LineIndex::new(&self.normalized))),
        )
    }

    pub(crate) fn cached_bytes(&self) -> usize {
        self.raw_tokens
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .bytes()
            .saturating_add(self.lines.get().map_or(0, |i| i.allocation_bytes()))
    }

    /// Only Workspace's completed original-file walk and trusted splicer use
    /// this constructor. Joined text has no file-local revision or target sites:
    /// those facts remain on the acquired original documents. Its macro syntax
    /// is proved by the completed walk, including every original file, and the
    /// splicer preserves that structure while copying or unrolling bodies.
    pub(crate) fn from_completed_splice(
        original: Arc<String>,
        budget: &mut MacroBudget,
    ) -> Result<Arc<Self>, MacroEvalError> {
        let before = budget.remaining_work();
        budget.spend_work(original.len().saturating_mul(2).max(1))?;
        let normalized = normalized_text(&original);
        let (tokens, has_include) = scan_macro_source(&normalized);
        budget.spend_work(1)?;
        Ok(Arc::new(Self {
            original,
            normalized,
            lines: SourceLines::default(),
            source_revision: String::new(),
            tokens: tokens.into(),
            raw_tokens: Mutex::default(),
            sites: Arc::from([]),
            has_include,
            has_definition: false,
            has_branch: false,
            syntax_refusal: None,
            work_used: before - budget.remaining_work(),
        }))
    }

    pub(crate) fn build(
        original: Arc<String>,
        budget: &mut MacroBudget,
    ) -> Result<Arc<Self>, MacroEvalError> {
        Self::build_with_lines(original, budget, SourceLines::default())
    }

    pub(crate) fn build_with_lines(
        original: Arc<String>,
        budget: &mut MacroBudget,
        lines: SourceLines,
    ) -> Result<Arc<Self>, MacroEvalError> {
        let before = budget.remaining_work();
        budget.spend_work(original.len().saturating_mul(3).max(1))?;
        let revision = source_revision(&original);
        let normalized = normalized_text(&original);
        let (tokens, has_include) = scan_macro_source(&normalized);
        let (mut sites, syntax_refusal) =
            source_syntax_sites(&normalized, &revision, &tokens, budget)?;
        let mut has_definition = false;
        let mut has_branch = false;
        for site in &mut sites {
            has_definition |=
                site.kind == crate::engine::analysis_configuration::DirectiveKind::Definition;
            has_branch |=
                site.kind == crate::engine::analysis_configuration::DirectiveKind::Conditional;
            // Newline normalization preserves offsets. Guards and displayed
            // directive text still describe the exact original bytes.
            let raw =
                &original[site.directive_span.start as usize..site.directive_span.end as usize];
            if site.expected_text != raw {
                budget.spend_work(raw.len().max(1))?;
                site.expected_text = raw.to_owned();
            }
            for branch in &mut site.branches {
                let raw = &original
                    [branch.directive_span.start as usize..branch.directive_span.end as usize];
                if branch.expected_text != raw {
                    budget.spend_work(raw.len().max(1))?;
                    branch.expected_text = raw.to_owned();
                }
            }
        }
        budget.spend_work(1)?;
        Ok(Arc::new(Self {
            original,
            normalized,
            lines,
            source_revision: revision,
            tokens: tokens.into(),
            raw_tokens: Mutex::default(),
            sites: sites.into(),
            has_include,
            has_definition,
            has_branch,
            syntax_refusal,
            work_used: before - budget.remaining_work(),
        }))
    }
}
