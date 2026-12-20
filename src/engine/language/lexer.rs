//! Byte-oriented lexer. Comments and strings are tokens or skips — never decls.

use crate::engine::language::span::Span;

/// The pinned NumConstNode value uses strtod. A D exponent is one lexer
/// token, but strtod reads only its decimal mantissa; keep its written text.
pub(crate) fn parse_numeric_literal(text: &str) -> Option<f64> {
    #[cfg(test)]
    NUMERIC_CONVERSIONS.update(|n| n + 1);
    text.split(['d', 'D']).next()?.parse().ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Ident,
    Number,
    String,
    Latex,
    Eq,
    EqEq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
    Plus,
    Minus,
    Star,
    Slash,
    Caret,
    Comma,
    Semi,
    LParen,
    RParen,
    LBrack,
    RBrack,
    Hash,
    Perpendicular,
    MacroDir,
    MacroInterp,
    /// Private expansion metadata; no written character lexes as this kind.
    MacroReplay,
    /// Pinned fallback TEXT preceding a macro keyword; no direct lexer token.
    MacroPrefix,
    /// `.` that is not the start of a number (`.5` stays Number).
    Dot,
    Eof,
}

#[derive(Clone, Debug)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
    /// Position before macro output was mapped back to the written source.
    pub(crate) emitted: Option<crate::engine::language::native_line::EmittedToken>,
    /// Synthesized text after expansion; `None` means `src[span]`.
    pub lexeme: Option<String>,
    /// Lexical adjacency inside one interpolation, before its spans are mapped
    /// to the written source. `None` uses the ordinary source-span boundary.
    pub(crate) expanded_adjacent_next: Option<bool>,
    /// The emitted text had no space before this token. The preview joiner
    /// must not invent one. Ordinary model tokens stay spaced by kind.
    pub(crate) glue_left: bool,
    /// This token was recognized inside a block comment. Its side effects run,
    /// and its replacement text stays out of the model token stream.
    pub(crate) comment_context: bool,
    /// Bytes already charged to the root output budget by value rendering.
    pub(crate) output_prepaid: usize,
}

impl Token {
    pub fn new(kind: TokenKind, span: Span) -> Self {
        Self {
            kind,
            span,
            emitted: None,
            lexeme: None,
            expanded_adjacent_next: None,
            glue_left: false,
            comment_context: false,
            output_prepaid: 0,
        }
    }

    pub fn with_lexeme(kind: TokenKind, span: Span, lexeme: impl Into<String>) -> Self {
        Self {
            kind,
            span,
            emitted: None,
            lexeme: Some(lexeme.into()),
            expanded_adjacent_next: None,
            glue_left: false,
            comment_context: false,
            output_prepaid: 0,
        }
    }

    pub fn text<'a>(&'a self, src: &'a str) -> &'a str {
        match &self.lexeme {
            Some(text) => text.as_str(),
            None => &src[self.span.start as usize..self.span.end as usize],
        }
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static COMMENT_INDEX_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static NUMERIC_CONVERSIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static TOKENIZED_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Raw tokens store offsets and kinds. In a plain file, changing one digit
/// to another or a letter to another in the same lexer class preserves both.
/// Exponent markers form a separate class because 1x2 and 1e2 tokenize
/// differently. Keep punctuation, non-ASCII text and directive scans exact.
pub(super) fn same_plain_token_boundaries(old: &str, new: &str) -> bool {
    let exponent = |ch| matches!(ch, b'e' | b'E' | b'd' | b'D');
    old.len() == new.len()
        && old
            .as_bytes()
            .chunks(4096)
            .zip(new.as_bytes().chunks(4096))
            .all(|(a, b)| {
                !crate::engine::control::cancelled()
                    && !a.contains(&b'@')
                    && (a == b
                        || a.iter().zip(b).all(|(&x, &y)| {
                            x == y
                                || (x.is_ascii_digit() && y.is_ascii_digit())
                                || (x.is_ascii_alphabetic()
                                    && y.is_ascii_alphabetic()
                                    && exponent(x) == exponent(y))
                        }))
            })
}

pub fn tokenize(src: &str) -> Vec<Token> {
    tokenize_raw(src, false).0
}

/// A written reader can keep closed block-comment spans from this pass.
/// An unmasked macro token or a long list leaves folding to its fallback.
pub(super) fn tokenize_raw(src: &str, comments: bool) -> (Vec<Token>, Option<Vec<Span>>) {
    #[cfg(test)]
    TOKENIZED_BYTES.set(TOKENIZED_BYTES.get() + src.len());
    let mut lexer = Lexer {
        src,
        pos: 0,
        comment_start: None,
        block_comments: comments.then(Vec::new),
        comment_bol: false,
        comment_checkpoints: None,
        #[cfg(test)]
        comment_steps: 0,
    };
    let mut tokens = Vec::new();
    loop {
        let tok = lexer.next_token();
        let eof = tok.kind == TokenKind::Eof;
        tokens.push(tok);
        if eof {
            break;
        }
    }
    (tokens, lexer.block_comments)
}

/// Resume the source lexer at a raw-region boundary. The caller can stop once
/// the new stream agrees with its retained tokens, without scanning the tail.
pub(crate) fn tokenize_from<'a>(
    src: &'a str,
    start: usize,
    comment_checkpoints: Option<&'a [usize]>,
) -> impl Iterator<Item = Token> + 'a {
    let mut lexer = Lexer {
        src,
        pos: start,
        comment_start: None,
        block_comments: None,
        comment_bol: false,
        comment_checkpoints,
        #[cfg(test)]
        comment_steps: 0,
    };
    let mut finished = false;
    std::iter::from_fn(move || {
        if finished {
            return None;
        }
        let token = lexer.next_token();
        finished = token.kind == TokenKind::Eof;
        Some(token)
    })
}

/// Source positions that can end a comment or emit a macro token from one.
/// Resumed lexers share this index so an unclosed comment tail is not rescanned.
pub(crate) fn comment_checkpoints(src: &str) -> Vec<usize> {
    #[cfg(test)]
    COMMENT_INDEX_BUILDS.update(|count| count + 1);
    let bytes = src.as_bytes();
    let mut checkpoints = Vec::new();
    let mut line_head = true;
    for (index, byte) in bytes.iter().enumerate() {
        let tail = &bytes[index..];
        if tail.starts_with(b"*/")
            || tail.starts_with(b"@{")
            || line_head && tail.starts_with(b"@#")
        {
            checkpoints.push(index);
        }
        if *byte == b'\n' {
            line_head = true;
        } else if !matches!(byte, b' ' | b'\t' | b'\r') {
            line_head = false;
        }
    }
    checkpoints
}

struct Lexer<'a> {
    src: &'a str,
    pos: usize,
    comment_start: Option<usize>,
    block_comments: Option<Vec<Span>>,
    comment_bol: bool,
    comment_checkpoints: Option<&'a [usize]>,
    #[cfg(test)]
    comment_steps: usize,
}

impl Lexer<'_> {
    fn next_token(&mut self) -> Token {
        loop {
            if self.comment_start.is_some() {
                if let Some(token) = self.next_comment_token() {
                    return token;
                }
                continue;
            }
            self.skip_trivia();
            if self.comment_start.is_some() {
                continue;
            }

            let start = self.pos;
            let bytes = &self.src.as_bytes()[start..];
            let kind = match bytes {
                [] => TokenKind::Eof,
                [b'@', b'#', ..] if self.macro_line_start() => {
                    self.block_comments = None;
                    self.scan_macro_dir();
                    TokenKind::MacroDir
                }
                [b'@', b'{', ..] => {
                    self.block_comments = None;
                    self.scan_macro_interp();
                    TokenKind::MacroInterp
                }
                [b'\'' | b'"', ..] => {
                    self.scan_string(bytes[0] as char);
                    TokenKind::String
                }
                [b'$', ..] => {
                    self.scan_latex();
                    TokenKind::Latex
                }
                [b'0'..=b'9', ..] | [b'.', b'0'..=b'9', ..] => {
                    self.scan_number();
                    TokenKind::Number
                }
                [b'_', b'|', b'_', ..] => {
                    self.pos += 3;
                    TokenKind::Perpendicular
                }
                [b'A'..=b'Z' | b'a'..=b'z' | b'_', ..] => {
                    self.pos += 1;
                    self.scan_ident_tail();
                    TokenKind::Ident
                }
                [128..=255, ..] => {
                    // Advance by a whole scalar before checking the ASCII suffix.
                    // A BMP prefix can start a name, an emoji stays trivia.
                    let ch = self.peek();
                    self.pos += ch.len_utf8();
                    if ch == '⟂' {
                        TokenKind::Perpendicular
                    } else if (ch as u32) <= 0xFFFF
                        && self
                            .src
                            .as_bytes()
                            .get(self.pos)
                            .is_some_and(|&next| next.is_ascii_alphanumeric() || next == b'_')
                    {
                        self.scan_ident_tail();
                        TokenKind::Ident
                    } else {
                        continue;
                    }
                }
                [op @ (b'=' | b'!' | b'<' | b'>'), b'=', ..] => {
                    self.pos += 2;
                    match op {
                        b'=' => TokenKind::EqEq,
                        b'!' => TokenKind::Ne,
                        b'<' => TokenKind::Le,
                        _ => TokenKind::Ge,
                    }
                }
                [byte, ..] => {
                    self.pos += 1;
                    match byte {
                        b'=' => TokenKind::Eq,
                        b'<' => TokenKind::Lt,
                        b'>' => TokenKind::Gt,
                        b'+' => TokenKind::Plus,
                        b'-' => TokenKind::Minus,
                        b'*' => TokenKind::Star,
                        b'/' => TokenKind::Slash,
                        b'^' => TokenKind::Caret,
                        b',' => TokenKind::Comma,
                        b';' => TokenKind::Semi,
                        b'(' => TokenKind::LParen,
                        b')' => TokenKind::RParen,
                        b'[' => TokenKind::LBrack,
                        b']' => TokenKind::RBrack,
                        b'#' => TokenKind::Hash,
                        b'.' => TokenKind::Dot,
                        _ => continue,
                    }
                }
            };
            return Token::new(kind, Span::new(start, self.pos));
        }
    }

    fn next_comment_token(&mut self) -> Option<Token> {
        loop {
            #[cfg(test)]
            {
                self.comment_steps += 1;
            }
            if let Some(checkpoints) = self.comment_checkpoints {
                let next = checkpoints.partition_point(|&position| position < self.pos);
                self.pos = checkpoints.get(next).copied().unwrap_or(self.src.len());
                self.comment_bol = self.starts("@#");
            }
            if self.pos >= self.src.len() {
                self.comment_start = None;
                return None;
            }
            let ch = self.peek();
            if ch == '\n' {
                self.bump();
                self.comment_bol = true;
                continue;
            }
            if matches!(ch, ' ' | '\t' | '\r') {
                self.bump();
                continue;
            }
            if self.starts("*/") {
                self.pos += 2;
                if let Some(start) = self.comment_start.take()
                    && let Some(spans) = &mut self.block_comments
                {
                    // At most 4 KiB of offsets alongside a cached token stream.
                    if spans.len() < 512 {
                        spans.push(Span::new(start, self.pos));
                    } else {
                        self.block_comments = None;
                    }
                }
                self.comment_bol = false;
                return None;
            }
            if self.comment_bol && self.starts("@#") {
                let start = self.pos;
                self.block_comments = None;
                self.scan_macro_dir();
                self.comment_bol = false;
                return Some(self.comment_token(TokenKind::MacroDir, start));
            }
            if self.starts("@{") {
                let start = self.pos;
                self.block_comments = None;
                self.scan_macro_interp();
                self.comment_bol = false;
                return Some(self.comment_token(TokenKind::MacroInterp, start));
            }
            self.comment_bol = false;
            self.bump();
        }
    }

    fn comment_token(&self, kind: TokenKind, start: usize) -> Token {
        let mut token = Token::new(kind, Span::new(start, self.pos));
        token.comment_context = true;
        token
    }

    fn skip_trivia(&mut self) {
        let bytes = self.src.as_bytes();
        loop {
            match &bytes[self.pos..] {
                [b' ' | b'\t' | b'\n' | b'\r', ..] => self.pos += 1,
                [b'%', ..] | [b'/', b'/', ..] => {
                    self.pos += self.src[self.pos..]
                        .find('\n')
                        .unwrap_or(bytes.len() - self.pos);
                }
                [b'/', b'*', ..] => {
                    self.comment_start = Some(self.pos);
                    self.pos += 2;
                    self.comment_bol = false;
                    return;
                }
                _ => return,
            }
        }
    }

    fn scan_macro_dir(&mut self) {
        self.pos = crate::engine::language::macro_expand::scan_directive_end(self.src, self.pos);
    }

    fn macro_line_start(&self) -> bool {
        let start = self.src[..self.pos]
            .rfind('\n')
            .map(|offset| offset + 1)
            .unwrap_or(0);
        self.src[start..self.pos]
            .bytes()
            .all(|byte| matches!(byte, b' ' | b'\t'))
    }

    fn scan_macro_interp(&mut self) {
        self.pos = crate::engine::language::macro_expand::scan_interp_end(self.src, self.pos);
    }

    fn scan_string(&mut self, quote: char) {
        // A lone quote remains visible. The parser joins multiline quoted
        // strings only in active Dynare syntax; NATIVE quotes stop at newline.
        if quote == '\'' {
            let rest = &self.src[self.pos + 1..];
            let close = rest.find('\'');
            if close.is_none() {
                self.bump();
                return;
            }
            if !rest[..close.unwrap()].contains('\n') {
                self.pos += close.unwrap() + 2;
                return;
            }
        }
        self.bump();
        while self.pos < self.src.len() {
            let c = self.peek();
            if c == quote || c == '\n' {
                if c == quote {
                    self.bump();
                }
                return;
            }
            self.bump();
        }
    }

    fn scan_latex(&mut self) {
        self.bump();
        while self.pos < self.src.len() {
            let c = self.peek();
            if c == '$' {
                self.bump();
                return;
            }
            if c == '\n' {
                return;
            }
            self.bump();
        }
    }

    fn scan_number(&mut self) {
        let bytes = self.src.as_bytes();
        let mut cursor = self.pos;
        while bytes.get(cursor).is_some_and(u8::is_ascii_digit) {
            cursor += 1;
        }
        if bytes.get(cursor) == Some(&b'.') {
            cursor += 1;
            while bytes.get(cursor).is_some_and(u8::is_ascii_digit) {
                cursor += 1;
            }
        }
        if matches!(bytes.get(cursor), Some(b'e' | b'E' | b'd' | b'D')) {
            let mut exponent = cursor + 1;
            if matches!(bytes.get(exponent), Some(b'+' | b'-')) {
                exponent += 1;
            }
            // Keep an incomplete exponent for the next identifier token.
            while bytes.get(exponent).is_some_and(u8::is_ascii_digit) {
                exponent += 1;
                cursor = exponent;
            }
        }
        self.pos = cursor;
    }

    fn scan_ident_tail(&mut self) {
        let bytes = self.src.as_bytes();
        while bytes
            .get(self.pos)
            .is_some_and(|&b| b.is_ascii_alphanumeric() || b == b'_')
        {
            self.pos += 1;
        }
    }

    fn peek(&self) -> char {
        self.src[self.pos..].chars().next().unwrap_or('\0')
    }

    fn starts(&self, s: &str) -> bool {
        self.src[self.pos..].starts_with(s)
    }

    fn bump(&mut self) {
        if let Some(c) = self.src[self.pos..].chars().next() {
            self.pos += c.len_utf8();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interchangeable_spellings_have_the_same_cold_lexer_output_in_context() {
        // A new lexer distinction must not silently reuse offsets or kinds from
        // another spelling. In particular e/E and d/D can join a number.
        for template in [
            "1?2",
            "1?+2",
            ".5?-2",
            "x?1",
            "€?x",
            "😀?0",
            "_?|_",
            "a'?';",
            "\"?\"",
            "$x?y$",
            "/*?*/x",
            "//?\r\nx",
            "% ?\rvar x;",
            "1e?;",
            "a?;?b",
        ] {
            for old in ['1', 'A', 'z', 'e', 'D'] {
                let text = template.replace('?', &old.to_string());
                let original = tokenize(&text);
                for replacement in ' '..='~' {
                    let edited = template.replace('?', &replacement.to_string());
                    if !same_plain_token_boundaries(&text, &edited) {
                        continue;
                    }
                    let actual = tokenize(&edited);
                    let signature = |token: &Token| {
                        (
                            token.kind,
                            token.span,
                            token.comment_context,
                            token.lexeme.is_none(),
                        )
                    };
                    assert!(
                        original
                            .iter()
                            .map(signature)
                            .eq(actual.iter().map(signature)),
                        "{text:?} to {edited:?}"
                    );
                    assert!(
                        original
                            .iter()
                            .all(|token| token.lexeme.is_none() && token.emitted.is_none())
                    );
                }
            }
        }
    }

    #[test]
    fn skipped_runs_keep_the_next_unicode_prefix_and_exponent_boundaries() {
        // Skipping an unrecognized character used to recurse once per scalar.
        // Long editor pastes must not exhaust the stack or split a UTF-8 name.
        for padding in ["?", "😀", "λ", "!:", "\0"] {
            let prefix = padding.repeat(65_536);
            for (suffix, expected) in [
                ("€x=1.d-3;", &["€x", "=", "1.d-3", ";"][..]),
                ("⟂ a=.4E+;", &["⟂", "a", "=", ".4", "E", "+", ";"]),
                ("x1!=y2<=.2;", &["x1", "!=", "y2", "<=", ".2", ";"]),
            ] {
                let source = format!("{prefix} {suffix}");
                let tokens = tokenize(&source);
                assert_eq!(tokens[0].span.start as usize, prefix.len() + 1);
                assert_eq!(
                    tokens.last().unwrap().span,
                    Span::new(source.len(), source.len())
                );
                assert!(
                    tokens[..tokens.len() - 1]
                        .iter()
                        .map(|t| t.text(&source))
                        .eq(expected.iter().copied()),
                    "{padding:?} {suffix:?}"
                );
            }
        }
    }

    #[test]
    fn indexed_comment_recovery_matches_the_ordinary_lexer() {
        for source in [
            "verbatim;\n/*end;\nparameters p;\n",
            "/* text */ var y; /*\n  @#echo 1\n@{name}\n*/model;y=1;end;",
            "/* @#not_a_directive\n\t@#define z=1\n '*/' \"raw\" */ next",
        ] {
            let checkpoints = comment_checkpoints(source);
            for start in 0..source.len() {
                let ordinary: Vec<_> = tokenize_from(source, start, None)
                    .map(|token| (token.kind, token.span, token.comment_context))
                    .collect();
                let indexed: Vec<_> = tokenize_from(source, start, Some(&checkpoints))
                    .map(|token| (token.kind, token.span, token.comment_context))
                    .collect();
                assert_eq!(indexed, ordinary, "{source:?} from {start}");
            }
        }
    }

    #[test]
    fn repeated_raw_recovery_visits_a_bounded_number_of_comment_checkpoints() {
        let body = "verbatim;\n/* end;\n";
        let count = 3000;
        let source = body.repeat(count);
        let checkpoints = comment_checkpoints(&source);
        let mut steps = 0;
        for index in 0..count {
            let mut lexer = Lexer {
                src: &source,
                pos: index * body.len(),
                comment_start: None,
                block_comments: None,
                comment_bol: false,
                comment_checkpoints: Some(&checkpoints),
                comment_steps: 0,
            };
            while lexer.next_token().kind != TokenKind::Eof {}
            steps += lexer.comment_steps;
        }
        assert!(
            steps <= count,
            "{steps} comment visits for {count} resumptions"
        );
    }

    fn kinds(src: &str) -> Vec<TokenKind> {
        tokenize(src).into_iter().map(|t| t.kind).collect()
    }

    #[test]
    fn comparison_ops_are_tokens_not_eq() {
        let ks = kinds("a>=b==c");
        assert_eq!(
            ks,
            [
                TokenKind::Ident,
                TokenKind::Ge,
                TokenKind::Ident,
                TokenKind::EqEq,
                TokenKind::Ident,
                TokenKind::Eof,
            ]
        );
        assert!(!ks.contains(&TokenKind::Eq));
        assert_eq!(
            kinds("a!=b<=c>d<e=f"),
            [
                TokenKind::Ident,
                TokenKind::Ne,
                TokenKind::Ident,
                TokenKind::Le,
                TokenKind::Ident,
                TokenKind::Gt,
                TokenKind::Ident,
                TokenKind::Lt,
                TokenKind::Ident,
                TokenKind::Eq,
                TokenKind::Ident,
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn underscore_is_part_of_an_identifier() {
        let tokens = tokenize("_beta beta_1 _|_");
        assert_eq!(
            tokens.iter().map(|token| token.kind).collect::<Vec<_>>(),
            [
                TokenKind::Ident,
                TokenKind::Ident,
                TokenKind::Perpendicular,
                TokenKind::Eof,
            ]
        );
        assert_eq!(tokens[0].text("_beta beta_1 _|_"), "_beta");
        assert_eq!(tokens[1].text("_beta beta_1 _|_"), "beta_1");
    }

    #[test]
    fn ident_number_comment_string_unchanged() {
        let tokens = tokenize("foo 12.5 // c\n 's' \"t\" /* x */ bar");
        let ks: Vec<_> = tokens.iter().map(|t| t.kind).collect();
        assert_eq!(
            ks,
            [
                TokenKind::Ident,
                TokenKind::Number,
                TokenKind::String,
                TokenKind::String,
                TokenKind::Ident,
                TokenKind::Eof,
            ]
        );
        let src = "foo 12.5 // c\n 's' \"t\" /* x */ bar";
        assert_eq!(
            &src[tokens[0].span.start as usize..tokens[0].span.end as usize],
            "foo"
        );
        assert_eq!(
            &src[tokens[1].span.start as usize..tokens[1].span.end as usize],
            "12.5"
        );
        assert_eq!(
            &src[tokens[2].span.start as usize..tokens[2].span.end as usize],
            "'s'"
        );
        assert_eq!(
            &src[tokens[3].span.start as usize..tokens[3].span.end as usize],
            "\"t\""
        );
        assert_eq!(
            &src[tokens[4].span.start as usize..tokens[4].span.end as usize],
            "bar"
        );
    }

    #[test]
    fn dot_that_is_not_a_number_is_a_token() {
        let ks: Vec<_> = tokenize("self.y .5").iter().map(|t| t.kind).collect();
        assert_eq!(
            ks,
            [
                TokenKind::Ident,
                TokenKind::Dot,
                TokenKind::Ident,
                TokenKind::Number,
                TokenKind::Eof,
            ]
        );
    }
}
