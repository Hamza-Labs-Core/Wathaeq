// SPDX-License-Identifier: MPL-2.0
//! Which words of two long lists belong together. Words are numbers here, equal when alike.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

/// Two stretches up to this many pairs of words are compared word by word.
const SMALL: usize = 4_000_000;

/// A run of words that is in both lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Run {
    pub(super) old: usize,
    pub(super) new: usize,
    pub(super) len: usize,
}

/// The runs in order, or `None` when cancelled. Takes no longer than a little more than the length
/// of the lists, also when they have nothing in common.
pub(super) fn runs(old: &[u32], new: &[u32], cancel: &AtomicBool) -> Option<Vec<Run>> {
    let mut found = Vec::new();
    let mut open = vec![(0..old.len(), 0..new.len())];
    while let Some((mut a, mut b)) = open.pop() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let same = old[a.clone()]
            .iter()
            .zip(&new[b.clone()])
            .take_while(|(x, y)| x == y)
            .count();
        push(&mut found, a.start, b.start, same);
        a.start += same;
        b.start += same;
        let same = old[a.clone()]
            .iter()
            .rev()
            .zip(new[b.clone()].iter().rev())
            .take_while(|(x, y)| x == y)
            .count();
        a.end -= same;
        b.end -= same;
        push(&mut found, a.end, b.end, same);
        if a.is_empty() || b.is_empty() {
            continue;
        }
        if a.len().saturating_mul(b.len()) <= SMALL {
            small(old, new, a, b, cancel, &mut found)?;
            continue;
        }
        let anchors = [1, 8]
            .into_iter()
            .map(|size| anchors(old, new, &a, &b, size))
            .find(|found| !found.is_empty());
        let Some(anchors) = anchors else {
            // Nothing in here is there only once. Compare the halves with each other.
            let (i, j) = (a.start + a.len() / 2, b.start + b.len() / 2);
            // Each is shorter than before, since both are longer than one word here or empty.
            open.push((a.start..i, b.start..j));
            open.push((i..a.end, j..b.end));
            continue;
        };
        let (mut i, mut j) = (a.start, b.start);
        for (x, y) in anchors {
            open.push((i..x, j..y));
            push(&mut found, x, y, 1);
            (i, j) = (x + 1, y + 1);
        }
        open.push((i..a.end, j..b.end));
    }
    found.sort_unstable_by_key(|r| (r.old, r.new));
    let mut joined: Vec<Run> = Vec::with_capacity(found.len());
    for run in found {
        match joined.last_mut() {
            Some(last) if last.old + last.len == run.old && last.new + last.len == run.new => {
                last.len += run.len;
            }
            _ => joined.push(run),
        }
    }
    Some(joined)
}

fn push(found: &mut Vec<Run>, old: usize, new: usize, len: usize) {
    if len > 0 {
        found.push(Run { old, new, len });
    }
}

/// The longest list of words in both, in order.
fn small(
    old: &[u32],
    new: &[u32],
    a: Range<usize>,
    b: Range<usize>,
    cancel: &AtomicBool,
    found: &mut Vec<Run>,
) -> Option<()> {
    let (x, y) = (&old[a.clone()], &new[b.clone()]);
    let wide = y.len() + 1;
    // `best[i * wide + j]`: how many words the rests from `i` and `j` on share. The shorter one has
    // at most 2000 words, so the numbers fit.
    let mut best = vec![0u16; (x.len() + 1) * wide];
    for i in (0..x.len()).rev() {
        if i % 64 == 0 && cancel.load(Ordering::Relaxed) {
            return None;
        }
        for j in (0..y.len()).rev() {
            best[i * wide + j] = if x[i] == y[j] {
                best[(i + 1) * wide + j + 1] + 1
            } else {
                best[(i + 1) * wide + j].max(best[i * wide + j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < x.len() && j < y.len() {
        if x[i] == y[j] {
            push(found, a.start + i, b.start + j, 1);
            i += 1;
            j += 1;
        } else if best[(i + 1) * wide + j] >= best[i * wide + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    Some(())
}

/// Where groups of `size` words begin that are once in both stretches, as many as follow each other
/// in the same order.
fn anchors(
    old: &[u32],
    new: &[u32],
    a: &Range<usize>,
    b: &Range<usize>,
    size: usize,
) -> Vec<(usize, usize)> {
    if a.len() < size || b.len() < size {
        return Vec::new();
    }
    // How often in the old and in the new list, and where last.
    let mut seen: HashMap<&[u32], [(u8, usize); 2]> = HashMap::new();
    for (side, words, range) in [(0, old, a), (1, new, b)] {
        for (at, group) in words[range.clone()].windows(size).enumerate() {
            // A group only in the new list is of no use.
            if side == 1 && !seen.contains_key(group) {
                continue;
            }
            let entry = &mut seen.entry(group).or_default()[side];
            *entry = (entry.0.saturating_add(1), range.start + at);
        }
    }
    let mut pairs: Vec<(usize, usize)> = seen
        .into_values()
        .filter(|[x, y]| x.0 == 1 && y.0 == 1)
        .map(|[x, y]| (x.1, y.1))
        .collect();
    pairs.sort_unstable();
    in_order(&pairs)
}

/// The longest part of `pairs`, sorted by the first, whose second numbers rise too.
pub(super) fn in_order(pairs: &[(usize, usize)]) -> Vec<(usize, usize)> {
    // `ends[n]` is the pair with the smallest second number that ends a row of `n + 1`.
    let mut ends: Vec<usize> = Vec::new();
    let mut before = vec![usize::MAX; pairs.len()];
    for (at, pair) in pairs.iter().enumerate() {
        let n = ends.partition_point(|&e| pairs[e].1 < pair.1);
        if n > 0 {
            before[at] = ends[n - 1];
        }
        if n == ends.len() {
            ends.push(at);
        } else {
            ends[n] = at;
        }
    }
    let mut row = Vec::with_capacity(ends.len());
    let mut at = ends.last().copied();
    while let Some(i) = at {
        row.push(pairs[i]);
        at = (before[i] != usize::MAX).then(|| before[i]);
    }
    row.reverse();
    row
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(old: &[u32], new: &[u32]) -> Vec<Run> {
        let found = runs(old, new, &AtomicBool::new(false)).unwrap();
        let (mut i, mut j) = (0, 0);
        for r in &found {
            assert!(r.old >= i && r.new >= j, "in order and not twice");
            assert_eq!(old[r.old..r.old + r.len], new[r.new..r.new + r.len]);
            (i, j) = (r.old + r.len, r.new + r.len);
        }
        found
    }

    fn kept(old: &[u32], new: &[u32]) -> usize {
        all(old, new).iter().map(|r| r.len).sum()
    }

    /// Numbers that look random and are the same every time.
    fn noise(seed: u32, len: usize, most: u32) -> Vec<u32> {
        let mut x = seed;
        (0..len)
            .map(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (x >> 8) % most
            })
            .collect()
    }

    #[test]
    fn small_lists() {
        assert_eq!(kept(&[], &[]), 0);
        assert_eq!(kept(&[1, 2], &[]), 0);
        assert_eq!(kept(&[1, 2, 3], &[1, 2, 3]), 3);
        assert_eq!(kept(&[1, 2, 3], &[1, 9, 3]), 2);
        assert_eq!(kept(&[1, 1, 1], &[1, 1]), 2);
        assert_eq!(kept(&[1, 2, 3, 4], &[3, 4, 1, 2]), 2);
    }

    #[test]
    fn a_long_list_keeps_what_is_the_same() {
        let old = noise(7, 60_000, 5_000);
        let mut new = old.clone();
        new.splice(30_000..30_000, noise(9, 900, 5_000));
        new.drain(10_000..10_020);
        new[50_000] = 1_000_000;
        assert!(kept(&old, &new) >= 60_000 - 21);
    }

    #[test]
    fn lists_of_few_words_and_lists_with_nothing_in_common_end() {
        kept(&noise(1, 20_000, 2), &noise(2, 21_000, 2));
        let far: Vec<u32> = noise(2, 50_000, 9).iter().map(|x| x + 100).collect();
        assert_eq!(kept(&noise(1, 50_000, 9), &far), 0);
        assert_eq!(kept(&[4; 10_000], &[4; 9_000]), 9_000);
        assert_eq!(kept(&noise(1, 1, 9), &vec![77; 5_000_000]), 0);
    }

    #[test]
    fn cancelled() {
        assert!(runs(&[1], &[2], &AtomicBool::new(true)).is_none());
    }
}
