// SPDX-License-Identifier: MPL-2.0
//! Arabic 6-form plural helper (CLDR Arabic rules) and bilingual status count formatters.

/// The six CLDR Arabic plural categories.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArabicPlural {
    /// Zero (`0`).
    Zero,
    /// Singular (`1`).
    One,
    /// Dual (`2`).
    Two,
    /// Few (`3..=10`, `103..=110`, …).
    Few,
    /// Many (`11..=99`, `111..=199`, …).
    Many,
    /// Other (`100..=102`, `200..=202`, `1000`, …).
    Other,
}

/// Returns the CLDR Arabic plural category for `n`.
pub const fn category(n: u64) -> ArabicPlural {
    match n {
        0 => ArabicPlural::Zero,
        1 => ArabicPlural::One,
        2 => ArabicPlural::Two,
        _ => match n % 100 {
            3..=10 => ArabicPlural::Few,
            11..=99 => ArabicPlural::Many,
            _ => ArabicPlural::Other,
        },
    }
}

/// Six Arabic templates for a counted phrase: zero, one, two, few (3–10),
/// many (11–99), and other (100+).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArabicForms<'a> {
    pub zero: &'a str,
    pub one: &'a str,
    pub two: &'a str,
    pub few: &'a str,
    pub many: &'a str,
    pub other: &'a str,
}

impl<'a> ArabicForms<'a> {
    /// Selects the template for `n`.
    pub const fn select(&self, n: u64) -> &'a str {
        match category(n) {
            ArabicPlural::Zero => self.zero,
            ArabicPlural::One => self.one,
            ArabicPlural::Two => self.two,
            ArabicPlural::Few => self.few,
            ArabicPlural::Many => self.many,
            ArabicPlural::Other => self.other,
        }
    }

    /// Formats `n` using the matching Arabic plural template with ASCII digits.
    pub fn format(&self, n: u64) -> String {
        let template = self.select(n);
        if template.contains("{n}") {
            template.replace("{n}", &n.to_string())
        } else {
            template.to_owned()
        }
    }
}

pub fn format_selected_pages(n: usize, rtl: bool) -> String {
    if !rtl {
        return match n {
            0 => "No pages selected".to_string(),
            1 => "Selected 1 page".to_string(),
            _ => format!("Selected {n} pages"),
        };
    }
    const FORMS: ArabicForms<'static> = ArabicForms {
        zero: "لم تُحدَّد أي صفحة",
        one: "حُدّدت صفحة واحدة",
        two: "حُدّدت صفحتان",
        few: "حُدّدت {n} صفحات",
        many: "حُدّدت {n} صفحة",
        other: "حُدّدت {n} صفحة",
    };
    FORMS.format(n as u64)
}

pub fn format_inserted_pages(n: usize, rtl: bool) -> String {
    if !rtl {
        return match n {
            0 => "No pages inserted".to_string(),
            1 => "Inserted 1 page".to_string(),
            _ => format!("Inserted {n} pages"),
        };
    }
    const FORMS: ArabicForms<'static> = ArabicForms {
        zero: "لم تُدرَج أي صفحة",
        one: "أُدرجت صفحة واحدة",
        two: "أُدرجت صفحتان",
        few: "أُدرجت {n} صفحات",
        many: "أُدرجت {n} صفحة",
        other: "أُدرجت {n} صفحة",
    };
    FORMS.format(n as u64)
}

pub fn format_merged_pages(n: usize, rtl: bool) -> String {
    if !rtl {
        return match n {
            0 => "No pages merged".to_string(),
            1 => "Merged 1 page".to_string(),
            _ => format!("Merged {n} pages"),
        };
    }
    const FORMS: ArabicForms<'static> = ArabicForms {
        zero: "لم تُدمَج أي صفحة",
        one: "دُمجت صفحة واحدة",
        two: "دُمجت صفحتان",
        few: "دُمجت {n} صفحات",
        many: "دُمجت {n} صفحة",
        other: "دُمجت {n} صفحة",
    };
    FORMS.format(n as u64)
}

pub fn format_exported_pages(n: usize, rtl: bool) -> String {
    if !rtl {
        return match n {
            0 => "No page images exported".to_string(),
            1 => "Exported 1 page image".to_string(),
            _ => format!("Exported {n} page images"),
        };
    }
    const FORMS: ArabicForms<'static> = ArabicForms {
        zero: "لم تُصدَّر أي صفحة كصور",
        one: "صُدّرت صفحة واحدة كصورة",
        two: "صُدّرت صفحتان كصورتين",
        few: "صُدّرت {n} صفحات كصور",
        many: "صُدّرت {n} صفحة كصور",
        other: "صُدّرت {n} صفحة كصور",
    };
    FORMS.format(n as u64)
}

pub fn format_blocked_actions(count: usize, rtl: bool) -> String {
    if !rtl {
        return match count {
            0 => "No active items blocked".to_string(),
            1 => "1 active item blocked".to_string(),
            _ => format!("{count} active items blocked"),
        };
    }
    const FORMS: ArabicForms<'static> = ArabicForms {
        zero: "لم يُحظَر أي إجراء نشط",
        one: "حُظر إجراء نشط واحد",
        two: "حُظر إجراءان نشطان",
        few: "حُظرت {n} إجراءات نشطة",
        many: "حُظر {n} إجراءً نشطًا",
        other: "حُظر {n} إجراء نشط",
    };
    FORMS.format(count as u64)
}

pub fn format_page_count(n: usize, rtl: bool) -> String {
    if !rtl {
        return if n == 1 {
            "1 page".to_string()
        } else {
            format!("{n} pages")
        };
    }
    const FORMS: ArabicForms<'static> = ArabicForms {
        zero: "0 صفحات",
        one: "صفحة واحدة",
        two: "صفحتان",
        few: "{n} صفحات",
        many: "{n} صفحة",
        other: "{n} صفحة",
    };
    FORMS.format(n as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_six_arabic_plural_forms_work_for_every_formatter() {
        let counts = [0usize, 1, 2, 3, 11, 100];
        let expected_selected = [
            "لم تُحدَّد أي صفحة",
            "حُدّدت صفحة واحدة",
            "حُدّدت صفحتان",
            "حُدّدت 3 صفحات",
            "حُدّدت 11 صفحة",
            "حُدّدت 100 صفحة",
        ];
        let expected_inserted = [
            "لم تُدرَج أي صفحة",
            "أُدرجت صفحة واحدة",
            "أُدرجت صفحتان",
            "أُدرجت 3 صفحات",
            "أُدرجت 11 صفحة",
            "أُدرجت 100 صفحة",
        ];
        let expected_merged = [
            "لم تُدمَج أي صفحة",
            "دُمجت صفحة واحدة",
            "دُمجت صفحتان",
            "دُمجت 3 صفحات",
            "دُمجت 11 صفحة",
            "دُمجت 100 صفحة",
        ];
        let expected_exported = [
            "لم تُصدَّر أي صفحة كصور",
            "صُدّرت صفحة واحدة كصورة",
            "صُدّرت صفحتان كصورتين",
            "صُدّرت 3 صفحات كصور",
            "صُدّرت 11 صفحة كصور",
            "صُدّرت 100 صفحة كصور",
        ];
        let expected_blocked = [
            "لم يُحظَر أي إجراء نشط",
            "حُظر إجراء نشط واحد",
            "حُظر إجراءان نشطان",
            "حُظرت 3 إجراءات نشطة",
            "حُظر 11 إجراءً نشطًا",
            "حُظر 100 إجراء نشط",
        ];
        let expected_pages = [
            "0 صفحات",
            "صفحة واحدة",
            "صفحتان",
            "3 صفحات",
            "11 صفحة",
            "100 صفحة",
        ];

        for (i, &n) in counts.iter().enumerate() {
            assert_eq!(
                format_selected_pages(n, true),
                expected_selected[i],
                "n={n}"
            );
            assert_eq!(
                format_inserted_pages(n, true),
                expected_inserted[i],
                "n={n}"
            );
            assert_eq!(format_merged_pages(n, true), expected_merged[i], "n={n}");
            assert_eq!(
                format_exported_pages(n, true),
                expected_exported[i],
                "n={n}"
            );
            assert_eq!(
                format_blocked_actions(n, true),
                expected_blocked[i],
                "n={n}"
            );
            assert_eq!(format_page_count(n, true), expected_pages[i], "n={n}");
        }

        // Boundaries above 100 must follow CLDR Arabic rules (101 is Other, not One).
        assert_eq!(category(101), ArabicPlural::Other);
        assert_eq!(format_blocked_actions(101, true), "حُظر 101 إجراء نشط");
        assert_eq!(format_blocked_actions(105, true), "حُظرت 105 إجراءات نشطة");
        assert_eq!(format_blocked_actions(111, true), "حُظر 111 إجراءً نشطًا");

        // Numeric placeholders match between English and Arabic for 3, 11, 100.
        for n in [3usize, 11, 100] {
            let s = n.to_string();
            assert!(format_selected_pages(n, false).contains(&s));
            assert!(format_selected_pages(n, true).contains(&s));
            assert!(format_inserted_pages(n, false).contains(&s));
            assert!(format_inserted_pages(n, true).contains(&s));
            assert!(format_merged_pages(n, false).contains(&s));
            assert!(format_merged_pages(n, true).contains(&s));
            assert!(format_exported_pages(n, false).contains(&s));
            assert!(format_exported_pages(n, true).contains(&s));
            assert!(format_blocked_actions(n, false).contains(&s));
            assert!(format_blocked_actions(n, true).contains(&s));
            assert!(format_page_count(n, false).contains(&s));
            assert!(format_page_count(n, true).contains(&s));
        }
    }
}
