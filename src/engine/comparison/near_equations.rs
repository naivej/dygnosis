//! Greedy matching of the equations left after name, role and exact matches.
//! The rank is (edit ratio, old source position, new source position).

use super::{EQ_CHANGE_RATIO, PairingRow, names_compatible};

#[derive(Clone, Copy)]
struct Body<'a> {
    text: &'a str,
    length: usize,
    letters: u64,
}

impl<'a> Body<'a> {
    fn new(text: &'a str) -> Self {
        // Colliding letters only weaken the lower bound. No hash match can
        // decide a pairing without measuring the actual edit distance.
        let mut letters = 0;
        let mut length = 0;
        for ch in text.chars() {
            length += 1;
            letters |= 1u64 << (ch as u32 % 64);
        }
        Self {
            text,
            length,
            letters,
        }
    }

    fn distance_bound(self, other: Self) -> usize {
        // Each missing letter requires a deletion or substitution. Growing
        // the string also needs at least the length difference in insertions.
        let losses = (self.letters & !other.letters).count_ones() as usize;
        let gains = (other.letters & !self.letters).count_ones() as usize;
        (losses + other.length.saturating_sub(self.length))
            .max(gains + self.length.saturating_sub(other.length))
    }

    fn ratio(self, other: Self, limit: f64) -> Option<f64> {
        // The public threshold uses original UTF-8 byte widths, while edits
        // count Unicode scalars. Never round a distance cutoff to an integer.
        let width = self.text.len().max(other.text.len()) as f64;
        if width == 0.0 || self.distance_bound(other) as f64 / width > limit {
            return None;
        }
        let cost = distance(self.text, other.text)? as f64 / width;
        (cost < EQ_CHANGE_RATIO && cost <= limit).then_some(cost)
    }
}

// One forward or reverse edge per side. The cap bounds the shared distance
// calculation even if a model repeats a very long expression verbatim.
fn common_edge(rows: &[&PairingRow<'_>], suffix: bool) -> Vec<char> {
    let mut edge: Vec<_> = if suffix {
        rows[0].body.chars().rev().take(64).collect()
    } else {
        rows[0].body.chars().take(64).collect()
    };
    for row in &rows[1..] {
        if crate::engine::control::cancelled() {
            return Vec::new();
        }
        let mut other = row.body.chars();
        let size = edge
            .iter()
            .take_while(|&&c| {
                let next = if suffix {
                    other.next_back()
                } else {
                    other.next()
                };
                next == Some(c)
            })
            .count();
        edge.truncate(size);
        if size == 0 {
            break;
        }
    }
    edge
}

fn sorted_remainders<'a>(
    rows: &[&'a PairingRow<'_>],
    edge: &[char],
    suffix: bool,
) -> Vec<(&'a str, usize)> {
    let bytes: usize = edge.iter().map(|c| c.len_utf8()).sum();
    let mut keys: Vec<_> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let body = &row.body;
            (
                if suffix {
                    &body[..body.len() - bytes]
                } else {
                    &body[bytes..]
                },
                i,
            )
        })
        .collect();
    keys.sort_unstable();
    keys
}

// A common edit, e.g. a new coefficient on a shock, may affect an entire
// block in a different order. Every alignment has to leave the shared part
// at one of the last row or column of the edit matrix. If the corner alone
// minimizes that boundary, attaining its cost requires identical remainders.
fn common_edit(
    removed: &[&PairingRow<'_>],
    added: &[&PairingRow<'_>],
    suffix: bool,
) -> Option<Vec<(usize, usize)>> {
    let left = common_edge(removed, suffix);
    let right = common_edge(added, suffix);
    if left.is_empty() || right.is_empty() || left == right {
        return None;
    }
    let mut row: Vec<_> = (0..=right.len()).collect();
    let mut elsewhere = usize::MAX;
    for &c in &left {
        elsewhere = elsewhere.min(row[right.len()]);
        advance(&mut row, c, &right)?;
    }
    let cost = row.pop()?;
    if cost >= elsewhere || row.iter().any(|&other| other <= cost) {
        return None;
    }
    // A cross-pair's width is at most the larger of the two aligned widths.
    // Its strictly higher cost loses to that aligned pair. Duplicate keys
    // take the same source-order ties as the full greedy scan.
    let mut result = Vec::with_capacity(removed.len());
    for ((a, i), (b, j)) in sorted_remainders(removed, &left, suffix)
        .into_iter()
        .zip(sorted_remainders(added, &right, suffix))
    {
        if crate::engine::control::cancelled() {
            return Some(Vec::new());
        }
        if a != b || !names_compatible(removed[i].row, added[j].row) {
            return None;
        }
        let width = removed[i].body.len().max(added[j].body.len()) as f64;
        if cost as f64 / width < EQ_CHANGE_RATIO {
            result.push((i, j));
        }
    }
    Some(result)
}

pub(super) fn matches(
    removed: &[&PairingRow<'_>],
    added: &[&PairingRow<'_>],
) -> Vec<(usize, usize)> {
    if removed.len() == added.len()
        && removed.len() >= 16
        && let Some(pairs) =
            common_edit(removed, added, true).or_else(|| common_edit(removed, added, false))
    {
        return pairs;
    }
    let old: Vec<_> = removed.iter().map(|r| Body::new(r.body)).collect();
    let new: Vec<_> = added.iter().map(|r| Body::new(r.body)).collect();
    let mut used_old = vec![false; old.len()];
    let mut used_new = vec![false; new.len()];
    let mut pairs = Vec::new();

    // Follow each row's best remaining edge. Under the strict global ordering
    // (cost, old index, new index) each step improves on the preceding edge
    // or points back to it. A mutual first choice is forced in the greedy
    // result. Pop those two endpoints and only their predecessor needs to
    // choose again. Even when every edge ties we store just one chain.
    let mut chain = Vec::new();
    let mut start = 0;
    while pairs.len() < new.len() {
        if crate::engine::control::cancelled() {
            return Vec::new();
        }
        if chain.is_empty() {
            while start < old.len() && used_old[start] {
                start += 1;
            }
            if start == old.len() {
                break;
            }
            chain.push(start);
        }
        let i = *chain.last().unwrap();
        let forward = chain.len() % 2 == 1;
        let (left, right, row, others, used) = if forward {
            (old[i], &new, removed[i].row, added, &used_new)
        } else {
            (new[i], &old, added[i].row, removed, &used_old)
        };
        let mut best = (EQ_CHANGE_RATIO, usize::MAX);
        // A same-position edit often gives a useful initial upper bound.
        for j in (i < right.len())
            .then_some(i)
            .into_iter()
            .chain((0..right.len()).filter(|&j| j != i))
        {
            if j % 256 == 0 && crate::engine::control::cancelled() {
                return Vec::new();
            }
            if !used[j]
                && names_compatible(row, others[j].row)
                && let Some(cost) = left.ratio(right[j], best.0)
                && (cost, j) < best
            {
                best = (cost, j);
            }
        }
        if crate::engine::control::cancelled() {
            return Vec::new();
        }
        let j = best.1;
        if j == usize::MAX {
            // Only a starting row can lack a partner. Every other endpoint
            // still has the edge that brought us to it.
            debug_assert_eq!(chain.len(), 1);
            used_old[i] = true;
            chain.clear();
        } else if chain.len() >= 2 && chain[chain.len() - 2] == j {
            let (before, after) = if forward { (i, j) } else { (j, i) };
            used_old[before] = true;
            used_new[after] = true;
            pairs.push((before, after));
            chain.truncate(chain.len() - 2);
        } else {
            chain.push(j);
        }
    }
    pairs
}

fn distance(a: &str, b: &str) -> Option<usize> {
    let prefix: usize = a
        .chars()
        .zip(b.chars())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum();
    let (a, b) = (&a[prefix..], &b[prefix..]);
    let suffix: usize = a
        .chars()
        .rev()
        .zip(b.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum();
    let (a, b) = (&a[..a.len() - suffix], &b[..b.len() - suffix]);
    let (a, b) = if a.len() < b.len() { (b, a) } else { (a, b) };
    if b.is_empty() {
        return Some(a.chars().count());
    }
    if a.len() == 1 {
        return Some(1);
    }
    let chars: Vec<_> = b.chars().collect();
    let mut row: Vec<_> = (0..=chars.len()).collect();
    for ca in a.chars() {
        advance(&mut row, ca, &chars)?;
    }
    Some(row[chars.len()])
}

fn advance(row: &mut [usize], ca: char, chars: &[char]) -> Option<()> {
    let mut diagonal = row[0];
    row[0] += 1;
    let mut left = row[0];
    for (cells, chunk) in row[1..].chunks_mut(1024).zip(chars.chunks(1024)) {
        if crate::engine::control::cancelled() {
            return None;
        }
        for (above, &cb) in cells.iter_mut().zip(chunk) {
            left = (diagonal + usize::from(ca != cb)).min(left.min(*above) + 1);
            diagonal = *above;
            *above = left;
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelling_one_long_unpaired_equation_stops_inside_the_distance_calculation() {
        // A single candidate can take much longer than a whole page of short
        // equations. A stop must be observed even before the next pair.
        use crate::engine::control;
        use std::sync::{Arc, atomic::AtomicBool};
        let a = "x+z+".repeat(160);
        let b = "y-w-".repeat(160);
        let (left, right) = (Body::new(&a), Body::new(&b));
        let flag = Arc::new(AtomicBool::new(false));
        control::cancel_after(&flag, 5);
        assert!(control::run(Some(flag), || left.ratio(right, EQ_CHANGE_RATIO)).is_err());
        assert_eq!(left.ratio(right, EQ_CHANGE_RATIO), None);
    }

    #[cfg(feature = "mcp-reuse")]
    #[test]
    fn contested_pairs_only_need_space_for_the_two_lists() {
        // All pairs tie. Saving every edge used to quadruple the working
        // allocation when the number of source rows only doubled.
        use crate::retained_memory::{Owner, Scope};
        let equations = crate::equations(&crate::parse("var y; model; y=y(-1)+1; end;"));
        let old = PairingRow {
            row: &equations[0],
            body: "y=y(-1)+1",
        };
        let new = PairingRow {
            row: &equations[0],
            body: "y=y(-1)+2",
        };
        let peak = |count: usize| {
            let removed = vec![&old; count];
            let added = vec![&new; count + 1];
            let owner = Owner::new();
            let mut pairs = {
                let _scope = Scope::enter(owner.clone());
                matches(&removed, &added)
            };
            pairs.sort_unstable();
            assert!(pairs.into_iter().eq((0..count).map(|i| (i, i))));
            owner.peak_bytes()
        };
        let small = peak(48);
        let large = peak(192);
        assert!(
            large <= 6 * small,
            "4x the input took {small} -> {large} bytes"
        );
    }
}
