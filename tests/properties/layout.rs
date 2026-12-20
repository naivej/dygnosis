//! Generate source layouts without changing the Dynare statements.

pub struct Layout<'a> {
    pub text: String,
    original: &'a str,
    prefix: u32,
    crlf: bool,
}

impl Layout<'_> {
    /// Map an original UTF-8 byte boundary through the prefix and line endings.
    pub fn offset(&self, byte: u32) -> u32 {
        let before = &self.original[..byte as usize];
        let extra = if self.crlf {
            before.matches('\n').count() as u32
        } else {
            0
        };
        self.prefix + byte + extra
    }
}

/// Include the original case. Cross line endings with comments containing
/// non-ASCII text and misleading statement boundaries. Leave the last line
/// untouched, including an absent newline, for recovery tests at EOF.
pub fn layouts(source: &str) -> impl Iterator<Item = Layout<'_>> {
    ["\n", "\r\n"].into_iter().flat_map(move |newline| {
        [
            "",
            "// λ 😀 model; x = ; end;",
            "% var phantom;\n/* y^z^x */",
        ]
        .into_iter()
        .filter(move |comment| !comment.is_empty() || newline == "\n" || source.contains('\n'))
        .map(move |comment| {
            let mut text = comment.replace('\n', newline);
            if !text.is_empty() {
                text.push_str(newline);
            }
            let start = text.len() as u32;
            text.push_str(&source.replace('\n', newline));
            Layout {
                text,
                original: source,
                prefix: start,
                crlf: newline == "\r\n",
            }
        })
    })
}
