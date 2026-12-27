// SPDX-License-Identifier: MPL-2.0
//! A small numeric language. Nothing here dispatches PDF actions or runs JavaScript.
use super::{western, Entries, FieldKind, FieldValue, RawField, FILE, PASSWORD};
use std::collections::{HashMap, VecDeque};

enum Token {
    Number(f64),
    Field(String),
    Op(char),
}

pub(super) struct Formula(Vec<Token>);

struct Parser<'a> {
    rest: &'a str,
    code: Vec<Token>,
}

impl<'a> Parser<'a> {
    fn take(&mut self, text: &str) -> bool {
        self.rest = self.rest.trim_start();
        if let Some(rest) = self.rest.strip_prefix(text) {
            self.rest = rest;
            true
        } else {
            false
        }
    }

    fn need(&mut self, text: &str) -> Option<()> {
        self.take(text).then_some(())
    }

    fn quoted(&mut self) -> Option<&'a str> {
        let quote = if self.take("\"") {
            '"'
        } else {
            self.need("'")?;
            '\''
        };
        let (name, rest) = self.rest.split_once(quote)?;
        self.rest = rest;
        (!name.contains('\\')).then_some(name)
    }

    fn aggregate(&mut self) -> Option<()> {
        self.need("(")?;
        let name = self.quoted()?;
        let op = match name {
            "SUM" | "AVG" => '+',
            "PRD" => '*',
            "MIN" => '<',
            "MAX" => '>',
            _ => return None,
        };
        self.need(",")?;
        let end = if self.take("[") {
            "]"
        } else {
            self.need("new")?;
            self.need("Array")?;
            self.need("(")?;
            ")"
        };
        let mut count = 0;
        loop {
            let field = self.quoted()?;
            self.code.push(Token::Field(field.into()));
            if count > 0 {
                self.code.push(Token::Op(op));
            }
            count += 1;
            if !self.take(",") {
                break;
            }
        }
        self.need(end)?;
        self.need(")")?;
        if name == "AVG" {
            self.code.push(Token::Number(f64::from(count)));
            self.code.push(Token::Op('/'));
        }
        Some(())
    }

    fn expression(&mut self, depth: usize, precedence: u8) -> Option<()> {
        if depth > 32 {
            return None;
        }
        if self.take("-") {
            self.code.push(Token::Number(0.0));
            self.expression(depth + 1, 3)?;
            self.code.push(Token::Op('-'));
        } else if self.take("+") {
            self.expression(depth + 1, 3)?;
        } else if self.take("(") || self.take("AFMakeNumber(") || self.take("Number(") {
            self.expression(depth + 1, 0)?;
            self.need(")")?;
        } else if self.take("this.getField(") || self.take("getField(") {
            let field = self.quoted()?;
            self.need(")")?;
            self.need(".value")?;
            self.code.push(Token::Field(field.into()));
        } else {
            let n = self
                .rest
                .find(|c: char| !c.is_alphanumeric() && !"_.$".contains(c))
                .unwrap_or(self.rest.len());
            let (word, rest) = self.rest.split_at(n);
            self.rest = rest;
            if word.is_empty() {
                return None;
            }
            let token = if word.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
                Token::Number(word.parse().ok()?)
            } else {
                Token::Field(word.into())
            };
            self.code.push(token);
        }
        loop {
            self.rest = self.rest.trim_start();
            let Some(op) = self.rest.chars().next() else {
                break;
            };
            let rank = match op {
                '+' | '-' => 1,
                '*' | '/' => 2,
                _ => break,
            };
            if rank < precedence {
                break;
            }
            self.rest = &self.rest[1..];
            self.expression(depth + 1, rank + 1)?;
            self.code.push(Token::Op(op));
        }
        Some(())
    }
}

pub(super) fn parse(js: &str) -> Option<Formula> {
    if js.len() > 8192 {
        return None;
    }
    let mut p = Parser {
        rest: js.trim(),
        code: Vec::new(),
    };
    if p.take("AFSimple_Calculate") {
        p.aggregate()?;
    } else {
        if p.take("event.value") {
            p.need("=")?;
        }
        p.expression(0, 0)?;
    }
    p.take(";");
    p.rest.trim().is_empty().then_some(Formula(p.code))
}

impl Formula {
    fn evaluate(&self, lookup: impl Fn(&str) -> Option<f64>) -> Option<f64> {
        let mut stack = Vec::new();
        for token in &self.0 {
            let value: f64 = match token {
                Token::Number(n) => *n,
                Token::Field(name) => lookup(name)?,
                Token::Op(op) => {
                    let b: f64 = stack.pop()?;
                    let a: f64 = stack.pop()?;
                    match op {
                        '+' => a + b,
                        '-' => a - b,
                        '*' => a * b,
                        '/' => a / b,
                        '<' => a.min(b),
                        '>' => a.max(b),
                        _ => return None,
                    }
                }
            };
            if !value.is_finite() {
                return None;
            }
            stack.push(value);
        }
        stack.pop()
    }
}

fn number(value: &FieldValue) -> Option<f64> {
    let FieldValue::Text(text) = value else {
        return None;
    };
    let text = text.trim();
    if text.is_empty() {
        return Some(0.0);
    }
    text.chars().map(western).collect::<String>().parse().ok()
}

/// Resolve each edge once. Cycles, absent inputs and invalid numbers stay unresolved,
/// including downstream totals that would otherwise consume a stale value.
pub(super) fn totals(fields: &[RawField], entries: &Entries, source: usize) -> Vec<Option<f64>> {
    let mut values = vec![None; fields.len()];
    if !fields.iter().any(|f| f.formula.is_some()) {
        return values;
    }
    let mut names = HashMap::new();
    for (i, f) in fields.iter().enumerate() {
        names.insert(f.name.as_str(), i);
        if !f.calculated
            && matches!(f.kind, FieldKind::Text | FieldKind::Combo)
            && f.flags & (PASSWORD | FILE) == 0
        {
            values[i] = number(entries.values.get(&(source, i)).unwrap_or(&f.value));
        }
    }
    let mut waiting = vec![0usize; fields.len()];
    let mut users = vec![Vec::new(); fields.len()];
    let mut ready = VecDeque::new();
    for (i, f) in fields.iter().enumerate() {
        let Some(formula) = &f.formula else { continue };
        for token in &formula.0 {
            if let Token::Field(name) = token {
                if let Some(&j) = names.get(name.as_str()) {
                    if fields[j].calculated {
                        users[j].push(i);
                        waiting[i] += 1;
                    }
                }
            }
        }
        if waiting[i] == 0 {
            ready.push_back(i);
        }
    }
    while let Some(i) = ready.pop_front() {
        let Some(formula) = &fields[i].formula else {
            continue;
        };
        values[i] = formula.evaluate(|name| values[*names.get(name)?]);
        for &j in &users[i] {
            waiting[j] -= 1;
            if waiting[j] == 0 {
                ready.push_back(j);
            }
        }
    }
    values
}

pub(super) fn update(fields: &[RawField], entries: &mut Entries, source: usize) {
    for (i, result) in totals(fields, entries, source).into_iter().enumerate() {
        if fields[i].calculated {
            if let Some(value) = result {
                let text = FieldValue::Text(value.to_string());
                if entries.values.get(&(source, i)).unwrap_or(&fields[i].value) != &text {
                    entries.values.insert((source, i), text);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_numeric_expressions_are_accepted() {
        for (op, expected) in [
            ("SUM", 6.),
            ("PRD", 8.),
            ("AVG", 3.),
            ("MIN", 2.),
            ("MAX", 4.),
        ] {
            let js = format!("AFSimple_Calculate('{op}', new Array('a', 'b'));");
            assert_eq!(
                parse(&js)
                    .unwrap()
                    .evaluate(|n| Some(if n == "a" { 2. } else { 4. })),
                Some(expected)
            );
        }
        assert!(parse("event.value = a * 2; app.alert(1)").is_none());
        assert!(parse("event.value = eval('x')").is_none());
        assert!(parse("1 / 0").unwrap().evaluate(|_| None).is_none());
        assert!(parse(&"-".repeat(500)).is_none());
    }
}
