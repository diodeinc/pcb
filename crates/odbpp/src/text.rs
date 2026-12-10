//! The two ODB++ text file shapes: structured text (`KEY=value` and
//! `NAME { ... }` arrays) and line records (one record per line).

/// One meaningful line: not blank and not a `#` comment.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Line<'a> {
    /// 1-based.
    pub number: usize,
    pub text: &'a str,
}

/// The non-blank, non-comment lines of a file, trimmed. Attribute table
/// entries written `#@` and `#&`, which the specification keeps for backward
/// compatibility, are returned without their `#`.
pub(crate) fn lines(text: &str) -> impl Iterator<Item = Line<'_>> {
    text.lines().enumerate().filter_map(|(index, raw)| {
        let mut text = raw.trim();
        if text.starts_with("#@") || text.starts_with("#&") {
            text = &text[1..];
        }
        (!text.is_empty() && !text.starts_with('#')).then_some(Line {
            number: index + 1,
            text,
        })
    })
}

/// A decimal number as ODB++ writes them: optional sign, digits, at most one
/// period. Exponents, commas and other notations are not numbers.
pub(crate) fn number(token: &str) -> Option<f64> {
    const POW10: [f64; 16] = [
        1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15,
    ];
    let (neg, digits) = match token.as_bytes().first() {
        Some(b'-') => (true, &token[1..]),
        Some(b'+') => (false, &token[1..]),
        _ => (false, token),
    };
    let mut mantissa: u64 = 0;
    let mut digit_count: usize = 0;
    let mut frac: usize = 0;
    let mut seen_point = false;
    for b in digits.bytes() {
        match b {
            b'0'..=b'9' => {
                digit_count += 1;
                if digit_count <= 15 {
                    mantissa = mantissa * 10 + u64::from(b - b'0');
                }
                if seen_point {
                    frac += 1;
                }
            }
            b'.' if !seen_point => seen_point = true,
            _ => return None,
        }
    }
    if digit_count == 0 {
        return None;
    }
    if digit_count <= 15 && frac < POW10.len() {
        let val = if frac == 0 {
            mantissa as f64
        } else {
            mantissa as f64 / POW10[frac]
        };
        return Some(if neg { -val } else { val });
    }
    token.parse().ok()
}

/// A non-negative integer.
pub(crate) fn index(token: &str) -> Option<usize> {
    (!token.is_empty() && token.bytes().all(|b| b.is_ascii_digit()))
        .then(|| token.parse().ok())
        .flatten()
}

#[derive(Debug, Clone)]
pub(crate) struct Field {
    pub key: String,
    pub value: String,
    pub line: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct Array {
    pub name: String,
    pub line: usize,
    pub fields: Vec<Field>,
}

impl Array {
    pub fn get(&self, key: &str) -> Option<&Field> {
        self.fields.iter().find(|f| f.key.eq_ignore_ascii_case(key))
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Structured {
    pub fields: Vec<Field>,
    pub arrays: Vec<Array>,
    /// Lines that are neither a field nor part of an array, with the reason.
    pub problems: Vec<(usize, String)>,
}

impl Structured {
    pub fn get(&self, key: &str) -> Option<&Field> {
        self.fields.iter().find(|f| f.key.eq_ignore_ascii_case(key))
    }

    pub fn arrays<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Array> {
        self.arrays
            .iter()
            .filter(move |a| a.name.eq_ignore_ascii_case(name))
    }
}

/// Parse structured text. Array openers may put `{` on the next line.
pub(crate) fn structured(text: &str) -> Structured {
    let mut out = Structured::default();
    let mut open: Option<Array> = None;
    let mut pending_name: Option<(String, usize)> = None;
    for (index, raw) in text.lines().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let line = Line {
            number: index + 1,
            text: t,
        };
        if let Some((name, at)) = pending_name.take() {
            if t == "{" {
                open = Some(Array {
                    name,
                    line: at,
                    fields: Vec::new(),
                });
                continue;
            }
            out.problems
                .push((at, format!("`{name}` is not a field or an array opener")));
        }
        if t == "}" {
            match open.take() {
                Some(array) => out.arrays.push(array),
                None => out
                    .problems
                    .push((line.number, "`}` closes no array".into())),
            }
            continue;
        }
        if !t.contains('=')
            && let Some(name) = t.strip_suffix('{')
        {
            let name = name.trim().to_string();
            if open.is_some() {
                out.problems
                    .push((line.number, "array opened inside an array".into()));
            }
            open = Some(Array {
                name,
                line: line.number,
                fields: Vec::new(),
            });
            continue;
        }
        match t.split_once('=') {
            Some((key, value)) => {
                let field = Field {
                    key: key.trim().to_string(),
                    value: value.trim().to_string(),
                    line: line.number,
                };
                match open.as_mut() {
                    Some(array) => array.fields.push(field),
                    None => out.fields.push(field),
                }
            }
            None if !t.contains(char::is_whitespace) && open.is_none() => {
                pending_name = Some((t.to_string(), line.number));
            }
            None => out
                .problems
                .push((line.number, format!("`{t}` is not KEY=value"))),
        }
    }
    if let Some((name, at)) = pending_name {
        out.problems
            .push((at, format!("`{name}` is not a field or an array opener")));
    }
    if let Some(array) = open {
        out.problems.push((
            array.line,
            format!("array `{}` is never closed", array.name),
        ));
    }
    out
}

/// A line record split at its first `;` into the positional part and the
/// attribute part, whose `ID=` item is separated out.
pub(crate) struct Record<'a> {
    pub fields: Vec<&'a str>,
    /// Attribute assignments such as `0` or `3=2`.
    pub attributes: Vec<&'a str>,
    pub id: Option<&'a str>,
}

pub(crate) fn record(text: &str) -> Record<'_> {
    let quote = text.find('\'').and_then(|open| {
        let close = text.rfind('\'')?;
        (close > open).then_some(open..=close)
    });
    let split = match &quote {
        None => text.find(';'),
        Some(q) => text[..*q.start()]
            .find(';')
            .or_else(|| text[*q.end() + 1..].find(';').map(|i| *q.end() + 1 + i)),
    };
    let (positional, rest) = match split {
        Some(at) => (&text[..at], Some(&text[at + 1..])),
        None => (text, None),
    };
    let mut attributes = Vec::new();
    let mut id = None;
    if let Some(rest) = rest {
        for part in rest.split(';') {
            for item in part.split(',') {
                let item = item.trim();
                if item.is_empty() {
                    continue;
                }
                match item.strip_prefix("ID=") {
                    Some(value) => id = Some(value),
                    None => attributes.push(item),
                }
            }
        }
    }
    // Some writers put `ID=` in the positional part, as PIN records do.
    let mut fields: Vec<&str> = positional.split_ascii_whitespace().collect();
    let base = positional.as_ptr() as usize;
    if let Some(pos) = fields.iter().position(|f| {
        let at = f.as_ptr() as usize - base;
        f.starts_with("ID=") && quote.as_ref().is_none_or(|q| !q.contains(&at))
    }) {
        id = Some(&fields[pos][3..]);
        fields.remove(pos);
    }
    Record {
        fields,
        attributes,
        id,
    }
}

/// Split a line around its single-quoted string: the text before it, the
/// string, and the text after it.
pub(crate) fn quoted(text: &str) -> Option<(&str, &str, &str)> {
    let open = text.find('\'')?;
    let close = open + 1 + text[open + 1..].rfind('\'')?;
    Some((&text[..open], &text[open + 1..close], &text[close + 1..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_preserves_apostrophes_semicolons_and_id_inside_quotes() {
        let r = record("T 0 0 'Don't;cut ID=42' 1;0=1;ID=99");
        assert_eq!(r.id, Some("99"));
        assert_eq!(r.attributes, vec!["0=1"]);
        assert_eq!(r.fields, vec!["T", "0", "0", "'Don't;cut", "ID=42'", "1"]);

        let r2 = record("T 0 0 'BOARD ID=42' 1");
        assert_eq!(r2.id, None);
        assert_eq!(r2.fields, vec!["T", "0", "0", "'BOARD", "ID=42'", "1"]);
    }

    #[test]
    fn structured_handles_hash_comments_and_braces_in_values() {
        let s = structured("#@comment\n#&comment\nODB_SOURCE=Cadence {\nSTEP {\n    NAME=pcb\n}\n");
        assert!(s.problems.is_empty(), "{:?}", s.problems);
        assert_eq!(s.get("ODB_SOURCE").unwrap().value, "Cadence {");
        assert_eq!(s.arrays.len(), 1);
        assert_eq!(s.arrays[0].get("NAME").unwrap().value, "pcb");
    }
}
