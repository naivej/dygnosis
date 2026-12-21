//! Read-only expression boundaries for separator proofs and rows that the
//! lexer must discard before the ordinary expression reader runs.

use crate::engine::language::lexer::{Token, TokenKind};

pub(crate) fn expression_end(tokens: &[Token], start: usize) -> Option<usize> {
    let mut walk = ExprWalk {
        tokens,
        i: start,
        refused_power: None,
    };
    walk.parse_bp(0).then_some(walk.i)
}

#[derive(Clone, Copy)]
pub(super) enum PowerRow {
    Assignment,
    Weight,
    Constraint,
    Trend,
    Shock,
}

impl PowerRow {
    /// The block scan normally drops an entire row on unexpected END.
    /// Only that discarded row needs a syntax proof of an earlier POWER.
    pub(super) fn earlier_power(self, tokens: &[Token], src: &str) -> Option<usize> {
        let i = match self {
            Self::Assignment => tokens.iter().position(|t| t.kind == TokenKind::Eq)? + 1,
            Self::Weight if tokens.get(1)?.kind == TokenKind::Comma => 3,
            Self::Weight => 1,
            Self::Constraint => 0,
            Self::Trend if tokens.get(1)?.kind == TokenKind::LParen => 2,
            Self::Shock if tokens.first()?.text(src).eq_ignore_ascii_case("stderr") => 1,
            _ => return None,
        };
        let mut walk = ExprWalk {
            tokens,
            i,
            refused_power: None,
        };
        walk.parse_bp(0);
        walk.refused_power
    }
}

struct ExprWalk<'a> {
    tokens: &'a [Token],
    i: usize,
    refused_power: Option<usize>,
}

impl<'a> ExprWalk<'a> {
    fn kind(&self) -> Option<TokenKind> {
        self.tokens.get(self.i).map(|token| token.kind)
    }

    /// One expression, using the parser's prefix, infix, call, and timing tokens.
    /// A missing operand, an open delimiter, or a trailing operator returns false.
    fn parse_bp(&mut self, min_bp: u8) -> bool {
        if !self.parse_prefix() {
            return false;
        }
        while let Some((left_bp, right_bp, op)) = self
            .kind()
            .and_then(|kind| super::infix_binding(kind, true))
        {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if left_bp < min_bp {
                break;
            }
            self.i += 1;
            if !self.parse_bp(right_bp) {
                return false;
            }
            if op == super::BinOp::Pow && self.kind() == Some(TokenKind::Caret) {
                self.refused_power = Some(self.i);
                return false;
            }
        }
        true
    }

    fn parse_prefix(&mut self) -> bool {
        let Some(kind) = self.kind() else {
            return false;
        };
        match kind {
            TokenKind::Plus | TokenKind::Minus => {
                self.i += 1;
                self.parse_bp(super::UNARY_BP)
            }
            TokenKind::LParen => self.parse_grouping(),
            TokenKind::Number | TokenKind::String => {
                self.i += 1;
                true
            }
            TokenKind::Ident => {
                self.i += 1;
                self.parse_postfix()
            }
            _ => false,
        }
    }

    fn parse_postfix(&mut self) -> bool {
        loop {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            match self.kind() {
                Some(TokenKind::LParen) => {
                    if !self.parse_call_args() {
                        return false;
                    }
                }
                Some(TokenKind::Dot) => {
                    self.i += 1;
                    if self.kind() != Some(TokenKind::Ident) {
                        return false;
                    }
                    self.i += 1;
                }
                _ => return true,
            }
        }
    }

    /// Bare `(...)` is one nonempty expression and its close. A comma is a call argument.
    fn parse_grouping(&mut self) -> bool {
        if self.kind() != Some(TokenKind::LParen) {
            return false;
        }
        self.i += 1;
        if !self.parse_bp(0) || self.kind() != Some(TokenKind::RParen) {
            return false;
        }
        self.i += 1;
        true
    }

    /// Arguments of a call or a timing suffix. Empty `()` and `a, b` are allowed.
    fn parse_call_args(&mut self) -> bool {
        if self.kind() != Some(TokenKind::LParen) {
            return false;
        }
        self.i += 1;
        if self.kind() == Some(TokenKind::RParen) {
            self.i += 1;
            return true;
        }
        loop {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if !self.parse_bp(0) {
                return false;
            }
            if self.kind() == Some(TokenKind::Comma) {
                self.i += 1;
                continue;
            }
            break;
        }
        if self.kind() != Some(TokenKind::RParen) {
            return false;
        }
        self.i += 1;
        true
    }
}
