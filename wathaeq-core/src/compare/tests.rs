// SPDX-License-Identifier: MPL-2.0
use super::*;

fn page(text: &str) -> PageText {
    PageText {
        text: text.into(),
        ..PageText::default()
    }
}

fn compare(old: &[&str], new: &[&str]) -> Comparison {
    let mut all = Comparer::new();
    old.iter().for_each(|t| all.add_old(&page(t)));
    new.iter().for_each(|t| all.add_new(&page(t)));
    let found = all.finish(&AtomicBool::new(false)).unwrap();
    for change in &found.changes {
        for (part, pages) in [(&change.old, old), (&change.new, new)] {
            assert!(part.byte <= pages.get(part.page).map_or(0, |t| t.len()));
            for spot in &part.spots {
                let words = &pages[spot.page][spot.range.clone()];
                assert_eq!(words, words.trim(), "whole words");
                assert!(!words.is_empty());
            }
        }
    }
    found
}

/// Kind, old words and new words of each change.
fn changes(old: &[&str], new: &[&str]) -> Vec<(ChangeKind, String, String)> {
    compare(old, new)
        .changes
        .into_iter()
        .map(|c| (c.kind(), c.old.text, c.new.text))
        .collect()
}

fn changed(old: &str, new: &str) -> (ChangeKind, String, String) {
    (ChangeKind::Changed, old.into(), new.into())
}

/// A page of words that are on no other page.
fn body(n: usize) -> String {
    (0..60)
        .map(|i| format!("w{n}x{i}{}", if i % 10 == 9 { "\n" } else { " " }))
        .collect()
}

#[test]
fn words_that_changed() {
    assert_eq!(
        changes(
            &["The rent is 1,250.00 per month, payable in 30 days."],
            &["The rent is 1,300.00 per month, payable in 45 days."],
        ),
        [changed("1,250.00", "1,300.00"), changed("30", "45")]
    );
    assert_eq!(changes(&["a b c"], &["a  b\nc"]), []);
    assert_eq!(
        changes(&["one two three"], &["one three"]),
        [(ChangeKind::Removed, "two".into(), String::new())]
    );
    assert_eq!(
        changes(&["one three."], &["one two three"]),
        [
            (ChangeKind::Added, String::new(), "two".into()),
            (ChangeKind::Removed, ".".into(), String::new())
        ]
    );
    assert_eq!(changes(&[], &[]), []);
    assert_eq!(changes(&["Not"], &["not"]), [changed("Not", "not")]);
}

#[test]
fn a_new_sentence_is_one_change() {
    let found = changes(
        &["Before that. The tenant pays the gas and all the water himself. After that."],
        &["Before that. The landlord covers the heating bill plus the cleaning costs. After that."],
    );
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].0, ChangeKind::Changed);

    // The full stop belongs to the sentence that it ends, not to the one before.
    let (short, long) = ("It is due. Bye.", "It is due. It is free. Bye.");
    let more = "It is free.".to_string();
    assert_eq!(
        changes(&[short], &[long]),
        [(ChangeKind::Added, String::new(), more.clone())]
    );
    assert_eq!(
        changes(&[long], &[short]),
        [(ChangeKind::Removed, more, String::new())]
    );
}

#[test]
fn arabic_words() {
    let old = "يدفع المستأجر الإيجار خلال ٣٠ يومًا من تاريخ العقد.";
    let new = "يدفع المستأجر الإيجار خلال ٤٥ يومًا من تاريخ العقد.";
    let found = compare(&[old], &[new]);
    assert_eq!(found.changes.len(), 1);
    let change = &found.changes[0];
    assert_eq!(
        (change.old.text.as_str(), change.new.text.as_str()),
        ("٣٠", "٤٥")
    );
    assert_eq!(&new[change.new.spots[0].range.clone()], "٤٥");
    // Longer strokes, joined letter forms and signs without a shape are no change.
    assert_eq!(
        changes(&["محمد سلام"], &["محـــمد \u{200F}\u{FEB3}\u{FEFC}\u{FEE1}"]),
        []
    );
    // Vowel marks are.
    assert_eq!(changes(&["كتب"], &["كُتب"]).len(), 1);
}

#[test]
fn a_page_more_changes_nothing_after_it() {
    let pages: Vec<String> = (0..9)
        .map(|n| format!("Contract\n{}Page {} of 9", body(n), n + 1))
        .collect();
    let mut more: Vec<String> = Vec::new();
    for (i, n) in [0, 1, 2, 77, 3, 4, 5, 6, 7, 8].into_iter().enumerate() {
        more.push(format!("Contract\n{}Page {} of 10", body(n), i + 1));
    }
    let (a, b): (Vec<&str>, Vec<&str>) = (
        pages.iter().map(|s| s.as_str()).collect(),
        more.iter().map(|s| s.as_str()).collect(),
    );
    let found = compare(&a, &b);
    assert_eq!(found.changes.len(), 1);
    let change = &found.changes[0];
    assert_eq!(change.kind(), ChangeKind::Added);
    assert_eq!(change.new.spots.len(), 1);
    assert_eq!((change.new.page, change.old.page), (3, 2));
    assert!(change.new.text.ends_with('…'));
    assert_eq!(found.pairs[2], (2, 2));
    assert_eq!(found.pairs[3], (3, 4));
    // The other way round.
    let found = compare(&b, &a);
    assert_eq!(found.changes.len(), 1);
    assert_eq!(found.changes[0].kind(), ChangeKind::Removed);
}

#[test]
fn text_that_moved_to_the_next_page_did_not_change() {
    let (a, b, c) = (body(1), body(2), body(3));
    let one = format!("{a}{b}\n1");
    let two = format!("{c}\n2");
    let first = format!("{a}\n1");
    let second = format!("{b}{c}\n2");
    assert_eq!(changes(&[&one, &two], &[&first, &second]), []);
}

#[test]
fn a_footer_that_changed_on_every_page_is_one_change() {
    let old: Vec<String> = (0..5)
        .map(|n| format!("{}Draft {}", body(n), n + 1))
        .collect();
    let new: Vec<String> = (0..5)
        .map(|n| format!("{}Final {}", body(n), n + 1))
        .collect();
    let a: Vec<&str> = old.iter().map(|s| s.as_str()).collect();
    let mut b: Vec<&str> = new.iter().map(|s| s.as_str()).collect();
    let found = compare(&a, &b);
    assert_eq!(found.changes.len(), 1);
    assert_eq!(found.changes[0].old.text, "Draft 1");
    assert_eq!(found.changes[0].new.spots.len(), 5);
    // It is missing on one page only.
    b.clone_from(&a);
    let bare = body(3);
    b[3] = &bare;
    let found = compare(&a, &b);
    assert_eq!(found.changes.len(), 1);
    assert_eq!(found.changes[0].kind(), ChangeKind::Removed);
    assert_eq!(found.changes[0].old.spots[0].page, 3);
}

#[test]
fn a_number_in_a_footer_that_is_no_page_number_counts() {
    let old: Vec<String> = (0..4).map(|n| format!("{}Total 500", body(n))).collect();
    let mut new = old.clone();
    new[2] = format!("{}Total 600", body(2));
    let a: Vec<&str> = old.iter().map(|s| s.as_str()).collect();
    let b: Vec<&str> = new.iter().map(|s| s.as_str()).collect();
    let found = compare(&a, &b);
    assert!(!found.changes.is_empty());
    assert!(found.changes.iter().any(|c| c.new.text.contains("600")));
}

#[test]
fn a_word_broken_at_the_end_of_a_line_is_the_same() {
    assert_eq!(
        changes(&["an impor-\ntant point"], &["an important point"]),
        []
    );
    assert_eq!(
        changes(&["a well-known point"], &["a well-\nknown point"]),
        []
    );
    assert_eq!(changes(&["it is now here"], &["it is nowhere"]).len(), 1);
}

#[test]
fn pages_without_words_are_left_for_their_pictures() {
    let (a, b) = (body(1), body(2));
    let mut found = compare(&["", &a, "", "", &b], &[&a, "", &b, ""]);
    assert_eq!(found.changes, []);
    let page = |old: &[usize], new: &[usize]| Wordless {
        old: old.to_vec(),
        new: new.to_vec(),
    };
    assert_eq!(
        found.wordless,
        [page(&[0], &[]), page(&[2, 3], &[1]), page(&[], &[3])]
    );

    let look = |a: usize, _: usize| if a == 3 { 0.9 } else { 0.2 };
    assert_eq!(
        by_look(&found.wordless[1], look),
        [(Some(2), None), (Some(3), Some(1))]
    );

    let area = Rect {
        x: 1.,
        y: 2.,
        w: 3.,
        h: 4.,
    };
    found.add_picture(Some((2, vec![area])), None);
    found.add_picture(None, Some((3, vec![area])));
    found.add_picture(Some((3, vec![])), Some((1, vec![])));
    assert_eq!(found.changes.len(), 2);
    assert_eq!(found.changes[0].kind(), ChangeKind::Removed);
    assert_eq!(
        (found.changes[0].old.page, found.changes[0].new.page),
        (2, 0)
    );
    assert_eq!(
        (found.changes[1].old.page, found.changes[1].new.page),
        (4, 3)
    );
}

#[test]
fn pictures_that_were_all_changed_stay_beside_each_other() {
    let pages = Wordless {
        old: vec![0, 1, 2],
        new: vec![0, 1, 2],
    };
    assert_eq!(
        by_look(&pages, |a, b| if a == b && a != 1 { 1.0 } else { 0.0 }),
        [(Some(0), Some(0)), (Some(1), Some(1)), (Some(2), Some(2))]
    );
    assert_eq!(by_look(&Wordless::default(), |_, _| 1.0), []);
    let stop = AtomicBool::new(true);
    assert_eq!(pair_by_look(&pages, &stop, |_, _| 1.0), None);
}

fn by_look(
    pages: &Wordless,
    alike: impl FnMut(usize, usize) -> f32,
) -> Vec<(Option<usize>, Option<usize>)> {
    pair_by_look(pages, &AtomicBool::new(false), alike).unwrap()
}

#[test]
fn many_pictures_are_paired_with_those_near_them() {
    // Three new pages before old page 700, and one gone further on.
    let old = 4000;
    let place = |a: usize| match a {
        0..700 => Some(a),
        700..2000 => Some(a + 3),
        2000 => None,
        _ => Some(a + 2),
    };
    let pages = Wordless {
        old: (0..old).collect(),
        new: (0..old + 2).collect(),
    };
    let mut looked = 0;
    let found = by_look(&pages, |a, b| {
        looked += 1;
        if place(a) == Some(b) {
            0.9
        } else {
            0.1
        }
    });
    assert!(looked < old * 110, "{looked}");
    for (a, b) in &found {
        if let Some(a) = a {
            assert_eq!(*b, place(*a), "{a}");
        }
    }
    let alone = found.iter().filter(|p| p.0.is_none());
    assert_eq!(
        alone.map(|p| p.1.unwrap()).collect::<Vec<_>>(),
        [700, 701, 702]
    );

    // Far more pages in one file than in the other.
    let pages = Wordless {
        old: (0..10).collect(),
        new: (0..3000).collect(),
    };
    let mut looked = 0;
    let found = by_look(&pages, |a, b| {
        looked += 1;
        if a * 300 == b {
            1.0
        } else {
            0.0
        }
    });
    assert!(looked < 10 * 510);
    assert_eq!(found.len(), 3000);
    assert_eq!(found.iter().filter(|p| p.0.is_some()).count(), 10);
}

#[test]
fn a_scan_with_a_typed_page_number_is_compared_as_a_picture() {
    let numbers = ["Page 1", "Page 2", "Page 3"];
    let mut found = compare(&numbers, &numbers[..2]);
    let all = Wordless {
        old: vec![0, 1, 2],
        new: vec![0, 1],
    };
    assert_eq!(found.wordless, [all]);
    found.pair_wordless(&[(0, 0), (1, 1)]);
    assert_eq!(found.changes, []);
    assert_eq!(found.running(0, 1).first(), Some(&(0..6)));
    assert!(found.running(1, 7).is_empty());

    // What the header says still counts, once for all pages.
    let old = ["Draft\n1", "Draft\n2", "Draft\n3"];
    let new = ["Final\n1", "Final\n2", "Final\n3"];
    let mut found = compare(&old, &new);
    assert_eq!(found.wordless.len(), 1);
    assert_eq!(found.changes, []);
    for _ in 0..2 {
        found.pair_wordless(&[]);
    }
    found.pair_wordless(&[(0, 0), (1, 1), (2, 2)]);
    assert_eq!(found.changes.len(), 1);
    assert_eq!(found.changes[0].old.text, "Draft");
    assert_eq!(found.changes[0].new.spots.len(), 3);
}

#[test]
fn numbers_of_bills_are_no_page_numbers() {
    let bill = |n: usize| format!("Invoice {n}\nOne night\nBreakfast\nTax\nTotal 90\nThank you");
    let bills = |from: usize| (from..from + 3).map(bill).collect::<Vec<_>>();
    let compared = |old: &[String], new: &[String]| {
        let strs = |v: &[String]| {
            v.iter()
                .map(|s| s.clone().leak() as &str)
                .collect::<Vec<_>>()
        };
        compare(&strs(old), &strs(new))
    };
    let found = compared(&bills(1041), &bills(1051));
    let texts = |found: &Comparison| -> Vec<(String, String)> {
        let changes = found.changes.iter();
        let texts = changes.map(|c| (c.old.text.clone(), c.new.text.clone()));
        texts.collect()
    };
    let other = [1041, 1042, 1043].map(|n: usize| (n.to_string(), (n + 10).to_string()));
    assert_eq!(texts(&found), other);
    assert!(!found.is_renumbered());

    // One more in between, and the later ones have another number.
    let bill = |n: usize, what: usize| format!("Invoice {n}\n{}", body(what));
    let old = [bill(1041, 1), bill(1042, 2), bill(1043, 3)];
    let new = [bill(1041, 1), bill(1042, 9), bill(1043, 2), bill(1044, 3)];
    let found = compared(&old, &new);
    let has = |n: &str| texts(&found).iter().any(|t| t.1.contains(n));
    assert!(has("1043") && has("1044") && !found.is_renumbered());

    // Written in another way.
    let numbered = |zeros: &str| -> Vec<String> {
        let pages = (1..=4).map(|n| format!("{}No. {zeros}{n}", body(n)));
        pages.collect()
    };
    let found = compared(&numbered("00"), &numbered(""));
    assert_eq!(found.changes.len(), 4);
    assert!(!found.is_renumbered());
    let found = compared(&bills(1041), &bills(1041));
    assert!(found.changes.is_empty() && !found.is_renumbered());

    // The same in Arabic digits.
    let digits = |s: &String| -> String {
        let arabic = |c: char| c.to_digit(10).and_then(|d| char::from_u32(0x660 + d));
        s.chars().map(|c| arabic(c).unwrap_or(c)).collect()
    };
    let arabic = |from: usize| bills(from).iter().map(digits).collect::<Vec<_>>();
    let found = compared(&arabic(1041), &arabic(1051));
    assert_eq!(found.changes.len(), 3);
    assert_eq!(found.changes[0].new.text, "١٠٥١");

    let numbered = |bodies: &[usize], all: usize| -> Vec<String> {
        let pages = bodies.iter().enumerate();
        pages
            .map(|(i, n)| format!("{}Page {} of {all}", body(*n), i + 1))
            .collect()
    };
    let old = numbered(&[1, 2, 3, 4], 4);
    // Another page inside: the new one is the only change.
    for new in [numbered(&[1, 9, 2, 3, 4], 5), {
        let pages = numbered(&[1, 9, 2, 3, 4], 5);
        pages.iter().map(digits).collect()
    }] {
        let old = if new[0].contains('١') {
            old.iter().map(digits).collect()
        } else {
            old.clone()
        };
        let found = compared(&old, &new);
        assert_eq!(found.changes.len(), 1);
        assert_eq!(found.changes[0].kind(), ChangeKind::Added);
        assert!(found.is_renumbered());
    }
    // A cover without a number: the numbers of the pages stay.
    let plain = |from: usize| -> Vec<String> {
        (0..4)
            .map(|i| format!("{}Page {}", body(i), i + from))
            .collect()
    };
    let mut new = plain(1);
    new.insert(0, "Our plans for the year".into());
    let found = compared(&plain(1), &new);
    assert_eq!(found.changes.len(), 1);
    assert_eq!(found.changes[0].new.page, 0);
    assert!(!found.is_renumbered());
    // The number of all pages is the only difference.
    let found = compared(&numbered(&[1, 2, 3, 4], 4), &{
        let mut more = numbered(&[1, 2, 3, 4], 5);
        more.push(String::new());
        more
    });
    assert_eq!(found.changes, []);
    assert!(found.is_renumbered());
}

/// The words that are taken for page numbers when a page is added before the others.
#[test]
fn page_numbers_are_known_by_their_place_or_their_words() {
    let pages = |line: &dyn Fn(usize) -> String, added: bool| -> Vec<String> {
        let first = usize::from(added);
        let mut pages: Vec<String> = (0..4)
            .map(|i| format!("{}{}", body(i), line(i + first)))
            .collect();
        if added {
            pages.insert(0, format!("{}{}", body(9), line(0)));
        }
        pages
    };
    let numbers = |line: &dyn Fn(usize) -> String| -> Option<Vec<String>> {
        let (old, new) = (pages(line, false), pages(line, true));
        let strs = |v: &[String]| {
            v.iter()
                .map(|s| s.clone().leak() as &str)
                .collect::<Vec<_>>()
        };
        let found = compare(&strs(&old), &strs(&new));
        let paged = found.paged((1, 2));
        let first = paged.first()?;
        assert!(found.is_renumbered() && found.changes.len() == 1);
        assert_eq!(first.numbers[0].len(), first.numbers[1].len());
        let words = first.numbers[1].iter().map(|r| new[2][r.clone()].into());
        Some(words.collect())
    };
    let is = |words: &[&str]| Some(words.iter().map(|w| w.to_string()).collect::<Vec<_>>());
    assert_eq!(numbers(&|i| format!("{}", i + 1)), is(&["3"]));
    assert_eq!(numbers(&|i| format!("Lease - {} -", i + 1)), is(&["3"]));
    // Far from the first page, but it says what it is.
    assert_eq!(numbers(&|i| format!("Page {}", i + 57)), is(&["59"]));
    assert_eq!(numbers(&|i| format!("Page No. {}", i + 57)), is(&["59"]));
    assert_eq!(numbers(&|i| format!("p. {}", i + 57)), is(&["59"]));
    assert_eq!(numbers(&|i| format!("صفحة {}", i + 57)), is(&["59"]));
    assert_eq!(numbers(&|i| format!("ص {} - عقد", i + 57)), is(&["59"]));
    assert_eq!(numbers(&|i| format!("{} من 65", i + 57)), is(&["59"]));
    assert_eq!(numbers(&|i| format!("{} / 65", i + 57)), is(&["59"]));
    // Bills, years, and numbers of something else.
    assert_eq!(numbers(&|i| format!("Bill {}", i + 1041)), None);
    assert_eq!(numbers(&|i| format!("{}", i + 1041)), None);
    assert_eq!(numbers(&|i| format!("{} / 2026", i + 1041)), None);
    assert_eq!(numbers(&|i| format!("Invoice {}", i + 1)), None);
    assert_eq!(numbers(&|i| format!("P-{}", i + 1041)), None);
    assert_eq!(numbers(&|i| format!("P-{}", i + 1)), None);
    assert_eq!(numbers(&|i| format!("Certificate No. {}", i + 1)), None);
    assert_eq!(numbers(&|i| format!("Contract {}", i + 1)), None);
    assert_eq!(numbers(&|i| format!("عرض سعر {}", i + 1)), None);
    assert_eq!(numbers(&|i| format!("شهادة رقم {}", i + 1)), None);
    assert_eq!(numbers(&|i| format!("فاتورة رقم {}", i + 1)), None);

    // The number of all pages goes with it, and another number beside it does not.
    let of = |all: usize| {
        let pages = (0..all).map(|i| format!("{}Page {} of {all}, {all} rooms", body(i), i + 1));
        pages.map(|s| s.leak() as &str).collect::<Vec<_>>()
    };
    let found = compare(&of(4), &of(5));
    assert!(found.changes.iter().any(|c| c.new.text.contains("5 rooms")));
}

#[test]
fn raised_and_circled_numbers_are_not_plain_ones() {
    for (a, b) in [("10²", "102"), ("H₂O", "H2O"), ("①", "1"), ("1½", "11⁄2")] {
        assert_eq!(changes(&[a], &[b]).len(), 1, "{a} {b}");
        assert_eq!(changes(&[a], &[a]), []);
    }
    // Joined letters are.
    assert_eq!(changes(&["ﬁne"], &["fine"]), []);
}

#[test]
fn cancelled() {
    let mut all = Comparer::new();
    all.add_old(&page("a"));
    all.add_new(&page("b"));
    assert!(all.finish(&AtomicBool::new(true)).is_none());
}
