//! Byte offsets inside the library. Callers convert at the edge.
//!
//! [`LineIndex::position`] and [`LineIndex::offset`] count Unicode scalars.
//! Formatted diagnostic lines and MCP use those. The language server uses
//! [`LineIndex::position_utf16`] and [`LineIndex::offset_utf16`], which count
//! UTF-16 code units.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Span {
    pub start: u32,
    pub end: u32,
}

impl Span {
    pub fn new(start: usize, end: usize) -> Self {
        Self {
            start: start as u32,
            end: end as u32,
        }
    }

    pub fn is_empty(self) -> bool {
        self.start >= self.end
    }
}

/// Containment across source ranges with repeated or nested macro spans.
/// At each start keep the furthest end seen so far. Joining adjacent
/// ranges would wrongly treat a statement crossing both as one command.
#[derive(Clone, Debug)]
pub(crate) struct SpanCoverage(Vec<Span>);

impl SpanCoverage {
    pub(crate) fn new(mut ranges: Vec<Span>) -> Self {
        ranges.sort_unstable_by_key(|range| range.start);
        let mut furthest = None;
        ranges.retain(|range| {
            if furthest.is_some_and(|end| range.end <= end) {
                return false;
            }
            furthest = Some(range.end);
            true
        });
        // Repeated macro execution can reduce many commands to one span.
        if ranges.capacity() > 32 && ranges.len() < ranges.capacity() / 2 {
            ranges.shrink_to_fit();
        }
        Self(ranges)
    }

    fn end_at(&self, start: u32) -> Option<u32> {
        let count = self.0.partition_point(|range| range.start <= start);
        count.checked_sub(1).map(|index| self.0[index].end)
    }

    pub(crate) fn contains(&self, byte: u32) -> bool {
        self.end_at(byte).is_some_and(|end| byte < end)
    }

    /// Declaration checks require strict overlap at both ends.
    pub(crate) fn overlaps(&self, span: Span) -> bool {
        span.end
            .checked_sub(1)
            .and_then(|byte| self.end_at(byte))
            .is_some_and(|end| span.start < end)
    }

    /// Recovery suppresses duplicates even if only the endpoints touch.
    pub(crate) fn touches(&self, span: Span) -> bool {
        self.end_at(span.end).is_some_and(|end| span.start <= end)
    }

    pub(crate) fn covers(&self, span: Span) -> bool {
        self.end_at(span.start).is_some_and(|end| span.end <= end)
    }
}

#[test]
fn interval_search_keeps_one_owner_for_each_candidate() {
    // Duplicate starts, copies out of order and a longer outer statement
    // must give exactly the same answer as searching all spans.
    for n in [1, 2, 7, 29] {
        let ranges = (0..n)
            .flat_map(|i| {
                let left = (i * 17) % n;
                [
                    Span::new(left, left + 1),
                    Span::new(left / 2, left + 3),
                    Span::new(left + 4, left),
                ]
            })
            .collect::<Vec<_>>();
        let index = SpanCoverage::new(ranges.clone());
        for start in 0..n as u32 + 7 {
            assert_eq!(
                index.contains(start),
                ranges.iter().any(|r| r.start <= start && start < r.end)
            );
            for end in 0..n as u32 + 7 {
                assert_eq!(
                    index.overlaps(Span { start, end }),
                    ranges.iter().any(|r| r.start < end && start < r.end)
                );
                assert_eq!(
                    index.touches(Span { start, end }),
                    ranges.iter().any(|r| r.start <= end && start <= r.end)
                );
                assert_eq!(
                    index.covers(Span { start, end }),
                    ranges.iter().any(|r| r.start <= start && end <= r.end)
                );
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Position {
    pub line: u32,
    pub character: u32,
}

/// One lazy index for the written document and its offset-preserving
/// LF-normalized parser input. Each document revision gets a fresh owner.
pub(crate) type SourceLines = std::sync::Arc<std::sync::OnceLock<std::sync::Arc<LineIndex>>>;

#[derive(Clone, Debug)]
pub struct LineIndex {
    /// Byte offset of the first character of each line.
    starts: Vec<u32>,
    columns: Vec<Column>,
    has_non_ascii: bool,
}

// A long declaration can produce thousands of ranges on one line. Retain
// both column counts at UTF-8 boundaries in the existing newline pass.
const STRIDE: usize = 256;

#[derive(Clone, Copy, Debug)]
struct Column {
    byte: u32,
    scalar: u32,
    utf16: u32,
}

impl Column {
    fn count(self, utf16: bool) -> u32 {
        if utf16 { self.utf16 } else { self.scalar }
    }
}

#[cfg(test)]
thread_local! { pub(crate) static INDEXED_BYTES: std::cell::Cell<usize> = const {std::cell::Cell::new(0)}; }

impl LineIndex {
    pub fn new(src: &str) -> Self {
        Self::build(src, false)
    }

    /// Written coordinates use the parser's newline rules without copying
    /// or replacing source bytes. Legacy LF-only origins still use new().
    pub(crate) fn written(src: &str) -> Self {
        Self::build(src, true)
    }

    fn build(src: &str, written: bool) -> Self {
        #[cfg(test)]
        INDEXED_BYTES.update(|n| n + src.len());
        let mut starts = vec![0];
        let mut columns = Vec::new();
        let mut next = STRIDE;
        let mut line_start = 0;
        let mut continuations = 0;
        let mut supplementary = 0;
        let mut has_non_ascii = false;
        for (i, b) in src.bytes().enumerate() {
            if b == b'\n' || (written && b == b'\r' && src.as_bytes().get(i + 1) != Some(&b'\n')) {
                line_start = i + 1;
                starts.push(line_start as u32);
                next = line_start + STRIDE;
                continuations = 0;
                supplementary = 0;
            } else if b & 0xc0 == 0x80 {
                has_non_ascii = true;
                continuations += 1;
            } else {
                if i >= next {
                    let scalar = (i - line_start) as u32 - continuations;
                    columns.push(Column {
                        byte: i as u32,
                        scalar,
                        utf16: scalar + supplementary,
                    });
                    next = i + STRIDE;
                }
                // A four-byte scalar contributes a second UTF-16 code unit.
                supplementary += u32::from(b >= 0xf0);
            }
        }
        Self {
            starts,
            columns,
            has_non_ascii,
        }
    }

    pub(crate) fn has_non_ascii(&self) -> bool {
        self.has_non_ascii
    }

    pub(crate) fn allocation_bytes(&self) -> usize {
        self.starts.capacity() * size_of::<u32>() + self.columns.capacity() * size_of::<Column>()
    }
    pub(crate) fn has_line(&self, line: u32) -> bool {
        (line as usize) < self.starts.len()
    }

    pub(crate) fn line_start(&self, line: u32) -> Option<usize> {
        self.starts.get(line as usize).map(|&byte| byte as usize)
    }

    /// Line-only checks should not count the characters before every token.
    pub(crate) fn line(&self, byte: u32) -> u32 {
        self.starts
            .partition_point(|&start| start <= byte)
            .saturating_sub(1) as u32
    }

    pub fn position(&self, src: &str, byte: u32) -> Position {
        self.position_in(src, byte, false)
    }

    fn position_in(&self, src: &str, byte: u32, utf16: bool) -> Position {
        let line = self.line(byte);
        let start = self.starts[line as usize];
        let byte = byte.min(src.len() as u32);
        let checkpoint = if byte.saturating_sub(start) >= STRIDE as u32 {
            let end = self.columns.partition_point(|point| point.byte <= byte);
            self.columns[..end]
                .last()
                .filter(|point| point.byte >= start)
        } else {
            None
        };
        let from = checkpoint.map_or(start, |point| point.byte);
        let character = src.get(from as usize..byte as usize).map_or(0, |tail| {
            let units = if tail.is_ascii() {
                tail.len()
            } else if utf16 {
                tail.encode_utf16().count()
            } else {
                tail.chars().count()
            };
            checkpoint.map_or(0, |point| point.count(utf16)) + units as u32
        });
        Position { line, character }
    }

    /// Inverse of [`Self::position`]: line / Unicode-scalar character → byte.
    pub fn offset(&self, src: &str, pos: Position) -> u32 {
        self.offset_in(src, pos, false)
    }
    /// Byte → line / UTF-16 code unit. A supplementary character such as
    /// U+1F600 counts as 2. A BMP character, including Chinese, counts as 1.
    pub fn position_utf16(&self, src: &str, byte: u32) -> Position {
        self.position_in(src, byte, true)
    }
    /// Inverse of [`Self::position_utf16`]. The offset stays within the
    /// line text and excludes the line terminator.
    ///
    /// An offset that falls between the two code units of one character maps
    /// to that character's first byte. There is no byte between those units.
    pub fn offset_utf16(&self, src: &str, pos: Position) -> u32 {
        self.offset_in(src, pos, true)
    }

    fn offset_in(&self, src: &str, pos: Position, utf16: bool) -> u32 {
        let line = pos.line as usize;
        let Some(&start) = self.starts.get(line) else {
            return src.len() as u32;
        };
        let start = start as usize;
        let next = self
            .starts
            .get(line + 1)
            .map(|&s| s as usize)
            .unwrap_or(src.len());
        let line_bytes = src.get(start..next).unwrap_or("");
        let line_text = line_bytes.strip_suffix('\n').unwrap_or(line_bytes);
        let line_text = line_text.strip_suffix('\r').unwrap_or(line_text);
        let checkpoint = if line_text.len() >= STRIDE {
            let end = self.columns.partition_point(|point| {
                let at = point.byte as usize;
                at < start || (at < start + line_text.len() && point.count(utf16) <= pos.character)
            });
            self.columns[..end].last().filter(|point| {
                point.byte as usize >= start && src.is_char_boundary(point.byte as usize)
            })
        } else {
            None
        };
        let from = checkpoint.map_or(start, |point| point.byte as usize);
        let tail = &line_text[from - start..];
        let mut units = checkpoint.map_or(0, |point| point.count(utf16));
        for (i, ch) in tail.char_indices() {
            let width = if utf16 { ch.len_utf16() as u32 } else { 1 };
            if pos.character < units + width {
                return (from + i) as u32;
            }
            units += width;
        }
        (start + line_text.len()) as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalar_and_utf16_coordinates_round_trip_at_every_text_boundary() {
        // A column mix-up sent editor selections to the wrong character.
        // Exercise both coordinate systems through empty lines and EOF.
        for newline in ["\n", "\r\n", "\r"] {
            for first in ["", "a", "π😀", "e\u{301}🧮", "中\tA"] {
                for last in ["", "🚀", "βx"] {
                    let text = [first, "", last].join(newline);
                    let index = LineIndex::written(&text);
                    for (byte, _) in text.char_indices().chain([(text.len(), '\0')]) {
                        let before = &text[..byte];
                        let line = before.matches(newline).count() as u32;
                        let tail = before.rsplit(newline).next().unwrap();
                        let at = byte as u32;
                        let scalar = index.position(&text, at);
                        let utf16 = index.position_utf16(&text, at);
                        assert_eq!(index.line(at), line);
                        assert_eq!(
                            (scalar.line, scalar.character),
                            (line, tail.chars().count() as u32)
                        );
                        assert_eq!(
                            (utf16.line, utf16.character),
                            (line, tail.encode_utf16().count() as u32)
                        );
                        // Both readers clamp the interior of CRLF to the line end.
                        let visible = at - u32::from(tail.ends_with('\r'));
                        assert_eq!(index.offset(&text, scalar), visible);
                        assert_eq!(index.offset_utf16(&text, utf16), visible);
                    }
                }
            }
        }
    }

    #[test]
    fn long_line_coordinates_match_both_encodings_across_multibyte_boundaries() {
        // Repeated declarations on one line must not make Outline and MCP
        // count the entire line prefix per range. Never split a surrogate.
        for offset in [0, 1, 2, 3, 127, 254, 255, 256, 258] {
            let line = format!(
                "{}{}{}",
                "q".repeat(offset),
                "λ中😀a".repeat(65),
                "a".repeat(520)
            );
            let text = format!("{line}\r\n\n{line}\n");
            let index = LineIndex::new(&text);
            for (row, start) in [(0, 0), (2, line.len() + 3)] {
                let mut utf16 = 0;
                for (scalar, (byte, ch)) in
                    line.char_indices().chain([(line.len(), '\0')]).enumerate()
                {
                    let point = (start + byte) as u32;
                    let scalar = Position {
                        line: row,
                        character: scalar as u32,
                    };
                    let units = Position {
                        line: row,
                        character: utf16,
                    };
                    assert_eq!(index.position(&text, point), scalar);
                    assert_eq!(index.position_utf16(&text, point), units);
                    assert_eq!(index.offset(&text, scalar), point);
                    for delta in 0..ch.len_utf16() as u32 {
                        assert_eq!(
                            index.offset_utf16(
                                &text,
                                Position {
                                    line: row,
                                    character: utf16 + delta
                                }
                            ),
                            point
                        );
                    }
                    utf16 += ch.len_utf16() as u32;
                }
            }
        }
    }

    #[test]
    fn chinese_comment_does_not_shift_code_column() {
        let src = "// 产出\nvar y;\n";
        let index = LineIndex::new(src);
        let y = src.find("y").unwrap() as u32;
        let pos = index.position(src, y);
        assert_eq!(pos.line, 1);
        assert_eq!(pos.character, 4);
        assert_eq!(index.offset(src, pos), y);
    }

    #[test]
    fn utf16_emoji_column_differs_from_scalar_and_bmp_still_matches() {
        // `var 😀😀y`: scalar index of `y` is 6 (MCP column 7); UTF-16 is 8.
        let src = "var \u{1F600}\u{1F600}y";
        let index = LineIndex::new(src);
        let y = src.find('y').unwrap() as u32;
        let scalar = index.position(src, y);
        let utf16 = index.position_utf16(src, y);
        assert_eq!(scalar.line, 0);
        assert_eq!(scalar.character, 6);
        assert_eq!(scalar.character + 1, 7);
        assert_eq!(utf16.character, 8);
        assert_eq!(index.offset(src, scalar), y);
        assert_eq!(index.offset_utf16(src, utf16), y);
        // Second code unit of the first emoji has no byte of its own.
        let emoji = src.find('\u{1F600}').unwrap() as u32;
        assert_eq!(
            index.offset_utf16(
                src,
                Position {
                    line: 0,
                    character: 5
                }
            ),
            emoji
        );

        let chinese = "// 产出\nvar y;\n";
        let index = LineIndex::new(chinese);
        let y = chinese.find('y').unwrap() as u32;
        let scalar = index.position(chinese, y);
        let utf16 = index.position_utf16(chinese, y);
        assert_eq!(scalar, utf16);
        assert_eq!(
            utf16,
            Position {
                line: 1,
                character: 4
            }
        );
        assert_eq!(index.offset_utf16(chinese, utf16), y);
        let chan = chinese.find('产').unwrap() as u32;
        assert_eq!(
            index.position(chinese, chan),
            index.position_utf16(chinese, chan)
        );
    }

    #[test]
    fn utf16_round_trip_crlf_and_eof() {
        let crlf = "var y;\r\nx;\r\n";
        let index = LineIndex::new(crlf);
        let y = crlf.find('y').unwrap() as u32;
        let pos = index.position_utf16(crlf, y);
        assert_eq!(
            pos,
            Position {
                line: 0,
                character: 4
            }
        );
        assert_eq!(index.offset_utf16(crlf, pos), y);
        let end_of_line = Position {
            line: 0,
            character: 6,
        };
        let at_cr = index.offset_utf16(crlf, end_of_line);
        assert_eq!(crlf.as_bytes()[at_cr as usize], b'\r');
        assert_eq!(index.position_utf16(crlf, at_cr), end_of_line);
        assert_eq!(
            index.offset_utf16(
                crlf,
                Position {
                    line: 0,
                    character: 80,
                }
            ),
            at_cr
        );

        let no_nl = "var y;";
        let index = LineIndex::new(no_nl);
        let eof = Position {
            line: 0,
            character: 6,
        };
        assert_eq!(index.offset_utf16(no_nl, eof), no_nl.len() as u32);
        assert_eq!(index.position_utf16(no_nl, no_nl.len() as u32), eof);
        assert_eq!(
            index.offset_utf16(
                no_nl,
                Position {
                    line: 3,
                    character: 1,
                }
            ),
            no_nl.len() as u32
        );

        let with_nl = "var y;\n";
        let index = LineIndex::new(with_nl);
        let empty_last = Position {
            line: 1,
            character: 0,
        };
        assert_eq!(
            index.offset_utf16(with_nl, empty_last),
            with_nl.len() as u32
        );
        assert_eq!(
            index.position_utf16(with_nl, with_nl.len() as u32),
            empty_last
        );
        assert_eq!(
            index.offset_utf16(
                with_nl,
                Position {
                    line: 0,
                    character: 6,
                }
            ),
            with_nl.find('\n').unwrap() as u32
        );
    }
}
