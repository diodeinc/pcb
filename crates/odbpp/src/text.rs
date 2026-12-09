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
    let digits = token.strip_prefix(['-', '+']).unwrap_or(token);
    let mut seen_digit = false;
    let mut seen_point = false;
    for c in digits.chars() {
        match c {
            '0'..='9' => seen_digit = true,
            '.' if !seen_point => seen_point = true,
            _ => return None,
        }
    }
    if !seen_digit {
        return None;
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
    for line in lines(text) {
        let t = line.text;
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
        if let Some(name) = t.strip_suffix('{') {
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
    let mut quoted = false;
    let split = text.char_indices().find_map(|(at, c)| {
        if c == '\'' {
            quoted = !quoted;
        }
        (c == ';' && !quoted).then_some(at)
    });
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
    let mut fields: Vec<&str> = positional.split_whitespace().collect();
    if let Some(pos) = fields.iter().position(|f| f.starts_with("ID=")) {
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
