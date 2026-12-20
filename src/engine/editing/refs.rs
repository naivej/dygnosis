//! Lexer-based identifier occurrences. Shared by LSP and MCP.

use crate::engine::diagnostics::check_parse::reserved_reason;
use crate::engine::language::lexer::{Token, TokenKind, tokenize};
use crate::engine::language::span::Span;

/// Dynare NAME token: letter or underscore, then letters, digits, underscores.
pub fn is_legal_ident(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return false;
    }
    reserved_reason(name).is_none()
}

/// Ident token whose span contains `byte_offset` (`start <= offset < end`).
pub fn ident_at(src: &str, byte_offset: u32) -> Option<(String, Span)> {
    let span = ident_span_at(&tokenize(src), byte_offset)?;
    Some((src[span.start as usize..span.end as usize].to_owned(), span))
}

/// Query an existing written lexer inventory without tokenizing it again.
pub(crate) fn ident_span_at(tokens: &[Token], byte_offset: u32) -> Option<Span> {
    let at = tokens.partition_point(|token| token.span.end <= byte_offset);
    let token = tokens.get(at)?;
    (token.kind == TokenKind::Ident
        && token.span.start <= byte_offset
        && byte_offset < token.span.end)
        .then_some(token.span)
}

/// Ident tokens whose text equals `name`. Comments and strings are trivia / not Ident.
pub fn occurrences(src: &str, name: &str) -> Vec<Span> {
    if name.is_empty() {
        return Vec::new();
    }
    tokenize(src)
        .into_iter()
        .filter(|tok| tok.kind == TokenKind::Ident && tok.text(src) == name)
        .map(|tok| tok.span)
        .collect()
}

/// Rewrite Ident occurrences of `old` to `new`. Illegal / reserved / no hits → original.
pub fn rename_in_text(src: &str, old: &str, new: &str) -> String {
    if old.is_empty() || old == new || !is_legal_ident(new) {
        return src.to_string();
    }
    let mut spans = occurrences(src, old);
    if spans.is_empty() {
        return src.to_string();
    }
    spans.sort_by_key(|s| s.start);
    spans.reverse();
    let mut out = src.to_string();
    for span in spans {
        let start = span.start as usize;
        let end = span.end as usize;
        if end > out.len() || start > end {
            continue;
        }
        out.replace_range(start..end, new);
    }
    out
}

/// The same raw lexer result and cursor can answer all lexical requests for
/// one source position. Never mix written tokens with expanded positions.
#[derive(Clone, Copy)]
pub(crate) struct SourceCursor<'a> {
    pub text: &'a str,
    pub byte: u32,
    pub tokens: &'a [Token],
}

impl<'a> SourceCursor<'a> {
    pub(crate) fn ident(self) -> Option<(String, Span)> {
        let span = ident_span_at(self.tokens, self.byte)?;
        Some((
            self.text
                .get(span.start as usize..span.end as usize)?
                .into(),
            span,
        ))
    }

    /// The nearest unmatched '(' wins. A semicolon clears even unclosed
    /// outer groups, so no preceding statement needs to be visited.
    pub(crate) fn enclosing_open(self) -> Option<usize> {
        let end = self
            .tokens
            .partition_point(|tok| tok.span.start < self.byte);
        let mut depth = 0usize;
        for (i, token) in self.tokens[..end].iter().enumerate().rev() {
            match token.kind {
                TokenKind::Semi => return None,
                TokenKind::RParen => depth += 1,
                TokenKind::LParen if depth == 0 => return Some(i),
                TokenKind::LParen => depth -= 1,
                _ => {}
            }
        }
        None
    }

    pub(crate) fn option_owner(self) -> Option<&'a str> {
        let token = self.tokens.get(self.enclosing_open()?.checked_sub(1)?)?;
        (token.kind == TokenKind::Ident).then(|| token.text(self.text))
    }

    pub(crate) fn option_command(self) -> Option<String> {
        let owner = self.option_owner()?;
        crate::engine::catalog::is_known_command(owner).then(|| owner.to_ascii_lowercase())
    }
}

/// Identifier immediately before the parenthesis that contains `byte_offset`.
pub fn option_owner_at(src: &str, byte_offset: u32) -> Option<String> {
    SourceCursor {
        text: src,
        byte: byte_offset,
        tokens: &tokenize(src),
    }
    .option_owner()
    .map(str::to_owned)
}
/// True when `name` appears in the parenthesis group that contains `byte_offset`.
/// The innermost group wins. A `;` closes any open groups before it.
pub fn enclosing_paren_has_ident(src: &str, byte_offset: u32, name: &str) -> bool {
    let tokens = tokenize(src);
    let mut open_at: Vec<usize> = Vec::new();
    let mut containing: Option<(usize, usize)> = None;
    for (i, tok) in tokens.iter().enumerate() {
        if tok.kind == TokenKind::Eof {
            break;
        }
        match tok.kind {
            TokenKind::Semi => open_at.clear(),
            TokenKind::LParen => open_at.push(i),
            TokenKind::RParen => {
                if let Some(start) = open_at.pop() {
                    let inside =
                        tokens[start].span.end <= byte_offset && byte_offset < tok.span.start;
                    if inside && containing.is_none() {
                        containing = Some((start, i));
                    }
                }
            }
            _ => {}
        }
    }
    let Some((start, end)) = containing else {
        return false;
    };
    tokens[start + 1..end]
        .iter()
        .any(|tok| tok.kind == TokenKind::Ident && tok.text(src).eq_ignore_ascii_case(name))
}

/// Command name if `byte_offset` sits inside a known command's parenthesised option list.
pub fn option_command_at(src: &str, byte_offset: u32) -> Option<String> {
    SourceCursor {
        text: src,
        byte: byte_offset,
        tokens: &tokenize(src),
    }
    .option_command()
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ident_at_skips_comment_and_string() {
        let src = "parameters betta;\n// betta\nfoo = \"betta\";\n";
        let real = src.find("betta").unwrap() as u32;
        let (name, span) = ident_at(src, real).expect("decl");
        assert_eq!(name, "betta");
        assert_eq!(&src[span.start as usize..span.end as usize], "betta");
        let comment = src.find("// betta").unwrap() as u32 + 3;
        assert!(ident_at(src, comment).is_none());
        let in_string = src.find("\"betta\"").unwrap() as u32 + 1;
        assert!(ident_at(src, in_string).is_none());
    }

    #[test]
    fn occurrences_skip_comment_empty_name() {
        let src = "parameters betta;\n// betta\nbetta = 0.99;\n";
        let hits = occurrences(src, "betta");
        assert_eq!(hits.len(), 2);
        assert!(occurrences(src, "").is_empty());
    }

    #[test]
    fn option_owners_match_the_forward_stack_for_unfinished_and_nested_groups() {
        // Reverse lookup must preserve the innermost owner at every cursor,
        // including unmatched closers, statement resets and quoted delimiters.
        for head in ["", "outer(", "x();outer(inner(", "bad))(", "outer(a;"] {
            for body in [
                "",
                "light",
                "foo(')')",
                "child(α",
                "x, (",
                "/* ( */ child(",
                "x;new(",
            ] {
                for tail in ["", ")", "));", "(", ";tail("] {
                    let text = format!("{head}{body}{tail}");
                    let tokens = tokenize(&text);
                    let mut groups = Vec::new();
                    let mut previous = None;
                    let mut next = tokens.iter().peekable();
                    for byte in 0..=text.len() as u32 {
                        while let Some(token) = next.next_if(|token| token.span.start < byte) {
                            match token.kind {
                                TokenKind::LParen => groups.push(previous),
                                TokenKind::RParen => {
                                    groups.pop();
                                }
                                TokenKind::Semi => groups.clear(),
                                _ => {}
                            }
                            previous = (token.kind == TokenKind::Ident).then(|| token.text(&text));
                        }
                        let cursor = SourceCursor {
                            text: &text,
                            tokens: &tokens,
                            byte,
                        };
                        assert_eq!(
                            cursor.option_owner(),
                            groups.last().copied().flatten(),
                            "{text:?} at {byte}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn enclosing_paren_sees_heterogeneity_on_either_side_of_overwrite() {
        let before = "shocks(heterogeneity=d, overwrite);";
        let on_overwrite = before.find("overwrite").unwrap() as u32;
        assert!(enclosing_paren_has_ident(
            before,
            on_overwrite,
            "heterogeneity"
        ));
        let after = "shocks(overwrite, heterogeneity=d);";
        let on_overwrite = after.find("overwrite").unwrap() as u32;
        assert!(enclosing_paren_has_ident(
            after,
            on_overwrite,
            "heterogeneity"
        ));
        let regular = "shocks(overwrite);";
        let on_overwrite = regular.find("overwrite").unwrap() as u32;
        assert!(!enclosing_paren_has_ident(
            regular,
            on_overwrite,
            "heterogeneity"
        ));
    }

    #[cfg(feature = "mcp-reuse")]
    #[test]
    fn rename_checks_the_whole_spelling_without_copying_long_candidates() {
        // Classification used to allocate a lowercase copy for each proposed
        // name. Prefixes can be reserved without reserving the whole name.
        use crate::retained_memory::{Owner, Scope};
        let owner = Owner::new();
        let before = owner.peak_bytes();
        for word in [
            "exp",
            "Log10",
            "fLoOr",
            "NaN",
            "Expectation",
            "steady_state",
            "PAC_Target_Nonstationary",
            "VAR_Expectation",
            "Identification",
            "varobs",
        ] {
            for name in [
                word.to_owned(),
                word.to_ascii_uppercase(),
                word.to_ascii_lowercase(),
            ] {
                let longer = format!("{name}_{}", "x".repeat(2048));
                let _scope = Scope::enter(owner.clone());
                assert!(!is_legal_ident(&name), "{name}");
                assert!(is_legal_ident(&longer), "{longer}");
            }
        }
        assert_eq!(owner.peak_bytes(), before);
    }

    #[test]
    fn rename_rejects_illegal_and_reserved() {
        let src = "parameters betta;\nbetta = 0.99;\n";
        assert_eq!(rename_in_text(src, "betta", "1bad"), src);
        assert_eq!(rename_in_text(src, "betta", "log"), src);
        assert_eq!(rename_in_text(src, "betta", "stoch_simul"), src);
        assert_eq!(rename_in_text(src, "betta", "var"), src);
        let steady = rename_in_text(src, "betta", "steady");
        assert!(steady.contains("steady"));
        assert!(!steady.contains("betta"));
        let out = rename_in_text(src, "betta", "beta_disc");
        assert!(out.contains("beta_disc"));
        assert!(!out.contains("betta"));
    }
}
