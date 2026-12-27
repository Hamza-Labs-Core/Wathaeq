// SPDX-License-Identifier: MPL-2.0
//! Strong directional clues that survive when a producer splits styled text.

use super::{classify_cluster, ClusterKind, RawCluster};
use std::ops::Range;
use ClusterKind::{Ltr, Num, Rtl};

/// Evidence of a right-to-left line even at the left margin.
pub(super) fn rtl_start(items: &[RawCluster]) -> bool {
    // A quoted Latin command can be isolated as one string. Its
    // trailing space then votes for LTR even in an Arabic sentence.
    if items
        .first()
        .is_some_and(|c| c.text == "\"" && !c.in_reversed_chars)
        && items
            .last()
            .is_some_and(|c| c.in_reversed_chars && classify_cluster(&c.text) == Rtl)
        && items[1..].windows(3).any(|w| {
            w[0].text == "\""
                && !w[0].in_reversed_chars
                && w[1].text == " "
                && w[2].in_reversed_chars
        })
    {
        return true;
    }
    // A visual list such as "Teams / 4 / ىنبم" starts at the Arabic edge.
    // A single slash can be part of a date or a Latin phrase.
    let visible = |c: &&RawCluster| !c.text.trim().is_empty();
    let mut words = items.iter().filter(visible);
    if !words
        .next()
        .is_some_and(|c| classify_cluster(&c.text) == Ltr)
        || !words
            .next_back()
            .is_some_and(|c| classify_cluster(&c.text) == Rtl)
    {
        return false;
    }
    let mut parts = items.split(|c| c.text == "/");
    let (Some(name), Some(value), Some(label), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    name.last().is_some_and(|c| c.text == " ")
        && label.first().is_some_and(|c| c.text == " ")
        && value.iter().any(|c| classify_cluster(&c.text) == Num)
        && value
            .iter()
            .filter(visible)
            .all(|c| classify_cluster(&c.text) == Num)
        && label
            .iter()
            .filter(visible)
            .all(|c| classify_cluster(&c.text) == Rtl)
}

/// A numeric cell in an Arabic table. A single Latin string such as
/// "SAR 250" is already in order. A separately drawn suffix is on the left,
/// and the sign on the right: "SAR 33.95-".
pub(super) fn table_quantity(items: &[RawCluster]) -> Option<Range<usize>> {
    let split = items.iter().position(|c| c.text == " ");
    let start = split.map_or(0, |i| i + 1);
    let last = items.last()?;
    let sign = matches!(last.text.as_str(), "+" | "-")
        && items.len() > 1
        && items[items.len() - 2].run_id != last.run_id;
    let end = items.len() - usize::from(sign);
    if start >= end || (!sign && split.is_none()) {
        return None;
    }
    if let Some(space) = split {
        if space == 0
            || space > 5
            || items[space - 1].run_id == items[space].run_id
            || items[space].run_id == items[start].run_id
        {
            return None;
        }
        let unit: String = items[..space].iter().map(|c| c.text.as_str()).collect();
        if !super::CURRENCY_CODES.contains(&unit.as_str())
            && !super::MEASURE_UNITS.contains(&unit.as_str())
            && !matches!(unit.as_str(), "m" | "g")
        {
            return None;
        }
    }
    (classify_cluster(&items[start].text) == Num
        && items[start..end].iter().all(|c| {
            classify_cluster(&c.text) == Num || super::is_common_numeric_separator(&c.text)
        }))
    .then_some(start..end)
}

/// After a Latin label, the "+ ," on the right of several groups of
/// digits belongs to an Arabic name. Word sometimes draws the given name
/// separately, immediately after the label and before that entire span.
pub(super) fn contact_phone(items: &[RawCluster]) -> Option<Range<usize>> {
    if !super::starts_with_latin_label(items) {
        return None;
    }
    let sign = items.windows(4).position(|w| {
        w[0].text == "+"
            && w[1].text == " "
            && w[2].text == ","
            && classify_cluster(&w[3].text) == Rtl
    })?;
    let number = items[..sign]
        .iter()
        .rposition(|c| c.text != " " && classify_cluster(&c.text) != Num)?
        + 1;
    let start = number + items[number..sign].iter().position(|c| c.text != " ")?;
    if start == number || !items[start..sign].iter().any(|c| c.text == " ") {
        return None;
    }
    let before = &items[number - 1];
    let name = &items[sign + 3];
    let word = classify_cluster(&before.text) == Rtl
        && before.stream_idx < name.stream_idx
        && name.stream_idx < items[start].stream_idx;
    let chrome = before.text == ":" && name.in_reversed_chars;
    (word || chrome).then_some(start..sign + 3)
}

/// For a visual string without direction marks, keep an ISO date intact
/// across font changes. Drawing order and marked runs still take priority.
fn dates(items: &[RawCluster], kinds: &mut [ClusterKind]) {
    let digit = |c: &RawCluster| c.text.len() == 1 && c.text.as_bytes()[0].is_ascii_digit();
    for (i, date) in items.windows(10).enumerate() {
        if date[2].text != "-" && date[4].text != "-" {
            continue;
        }
        if i.checked_sub(1).is_some_and(|j| digit(&items[j]))
            || items.get(i + 10).is_some_and(digit)
            || date.windows(2).any(|w| {
                w[1].stream_idx <= w[0].stream_idx
                    || w[1].rect.x - (w[0].rect.x + w[0].rect.w) > w[0].font_size * 0.2
            })
        {
            continue;
        }
        let form = |dashes: [usize; 2]| {
            date.iter().enumerate().all(|(j, c)| {
                if dashes.contains(&j) {
                    c.text == "-"
                } else {
                    digit(c)
                }
            })
        };
        if form([4, 7]) {
            kinds[i..i + 10].fill(Num);
        } else if form([2, 5]) && date[2].run_id != date[1].run_id {
            // Each part of the date is drawn separately, in reverse order.
            kinds[i..i + 10].fill(Num);
            kinds[i + 2] = Rtl;
            kinds[i + 5] = Rtl;
        }
    }
}

pub(super) fn resolve(items: &[RawCluster], kinds: &mut [ClusterKind], rtl: bool) {
    let marked = items.iter().any(|c| c.in_reversed_chars);
    if rtl && !marked {
        dates(items, kinds);
    }
    if !rtl {
        if let Some(phone) = contact_phone(items) {
            kinds[phone.start - 1] = Ltr;
            for i in phone.start..phone.end - 3 {
                kinds[i] = if items[i].text == " " {
                    ClusterKind::Space
                } else {
                    Num
                };
            }
            kinds[phone.end - 3..phone.end].fill(Rtl);
        }
    }
    // With marked Arabic, an unmarked symbol can belong to the adjacent
    // word even across a font change. A final # after a single letter is
    // part of the language name. Longer words can be Arabic hashtags.
    if !marked {
        return;
    }
    for (i, pair) in items.windows(2).enumerate() {
        let (a, b) = (&pair[0], &pair[1]);
        let gap = b.rect.x - (a.rect.x + a.rect.w);
        if gap > a.font_size.max(b.font_size) * 0.18 {
            continue;
        }
        if rtl
            && !a.in_reversed_chars
            && !b.in_reversed_chars
            && classify_cluster(&a.text) == Ltr
            && b.text == "#"
            && (i == 0 || items[i - 1].text.trim().is_empty())
        {
            kinds[i + 1] = Ltr;
        }
        // The colon between the Arabic and the number was drawn apart.
        // Keep the number on its Arabic side, excluding numeric signs.
        if !rtl
            && !a.in_reversed_chars
            && b.in_reversed_chars
            && classify_cluster(&b.text) == Rtl
            && matches!(a.text.as_str(), ":" | "," | "؛" | "،" | "!" | "؟")
        {
            kinds[i] = Rtl;
            if i >= 2 && items[i - 1].text == " " && classify_cluster(&items[i - 2].text) == Num {
                kinds[i - 1] = Rtl;
                for j in (0..i - 1)
                    .rev()
                    .take_while(|&j| classify_cluster(&items[j].text) == Num)
                {
                    kinds[j] = Num;
                }
            }
        }
    }
}
