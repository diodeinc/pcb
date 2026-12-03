//! The element tree the typed parser and [`crate::edit`] read, in flat arenas.
//!
//! IPC-2581 carries all of its data in attributes, so text, comments and
//! processing instructions are not kept. A general DOM spends about 200 bytes
//! per node and makes a node of every whitespace run between elements, which
//! is a gigabyte for a 60 MB file. Names and values are nearly always slices
//! of the source, so this keeps 24 bytes per element and 16 per attribute, and
//! 12 more per element for the source offsets an editor asks for.
//! Well-formedness, namespaces, entities and the depth and expansion limits
//! are the pull parser's, exactly as for `uppsala::parse`.

use std::borrow::Cow;
use std::ops::Range;

use uppsala::{PullEvent, PullParser};

use crate::{Ipc2581Error, Result};

const NONE: u32 = u32::MAX;

/// Handle to an element of a [`Dom`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Node(u32);

/// Which tables [`Dom::parse`] fills beyond the element tree.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Keep {
    Tree,
    /// Also where each element lies in the source.
    SourceSpans,
}

/// Byte offsets of an element: its `<`, the `<` of its end tag (its own `<`
/// when self-closing) and the end of that tag.
#[derive(Clone, Copy)]
struct SourceSpan {
    start: u32,
    end_tag: u32,
    end: u32,
}

/// A name or value: `len` bytes of the source from `start`, or entry `start`
/// of `Dom::rewritten` when `len` is [`REWRITTEN`].
#[derive(Clone, Copy)]
struct Text {
    start: u32,
    len: u32,
}

const REWRITTEN: u32 = u32::MAX;

struct Element {
    name: Text,
    /// Start and length of the element's run in `Dom::attributes`.
    attributes: (u32, u32),
    first_child: u32,
    next_sibling: u32,
}

pub(crate) struct Dom<'a> {
    xml: &'a str,
    /// In document order; the root element is first.
    elements: Vec<Element>,
    /// Local name and value, grouped by element.
    attributes: Vec<(Text, Text)>,
    /// Values the parser could not borrow: entities and line ends in them
    /// are replaced.
    rewritten: Vec<String>,
    /// Parallel to `elements` under [`Keep::SourceSpans`], else empty.
    spans: Vec<SourceSpan>,
    root_namespace: Option<Cow<'a, str>>,
    root_range: Range<usize>,
}

impl<'a> Dom<'a> {
    pub(crate) fn parse(xml: &'a str, keep: Keep) -> Result<Self> {
        if let Some(dom) = Self::try_parse_fast(xml, keep) {
            return Ok(dom);
        }
        Self::parse_uppsala(xml, keep)
    }

    /// Zero-allocation byte-level XML scanner for the common well-formed
    /// subset used by IPC-2581 exports. Falls back to `parse_uppsala` on any
    /// uncommon XML construct or syntax error.
    fn try_parse_fast(xml: &'a str, keep: Keep) -> Option<Self> {
        let bytes = xml.as_bytes();
        if bytes.is_empty() || u32::try_from(bytes.len()).ok().is_none_or(|n| n == NONE) {
            return None;
        }
        let est = (bytes.len() / 56).max(16);
        let mut dom = Self {
            xml,
            elements: Vec::with_capacity(est),
            attributes: Vec::with_capacity((bytes.len() / 24).max(32)),
            rewritten: Vec::new(),
            spans: if keep == Keep::SourceSpans {
                Vec::with_capacity(est)
            } else {
                Vec::new()
            },
            root_namespace: None,
            root_range: 0..0,
        };
        let mut open: Vec<(u32, u32, &[u8])> = Vec::with_capacity(32);
        let mut root_done = false;
        let mut root_prefixes: Vec<&[u8]> = Vec::new();
        let start = if bytes.starts_with(b"\xEF\xBB\xBF") {
            3
        } else {
            0
        };
        let mut pos = start;
        let is_ws = |b: u8| matches!(b, b' ' | b'\t' | b'\r' | b'\n');
        let is_start = |b: u8| b.is_ascii_alphabetic() || b == b'_';
        let is_name = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.');
        let txt = |s: usize, e: usize| Text {
            start: s as u32,
            len: (e - s) as u32,
        };

        while pos < bytes.len() {
            let Some(off) = memchr::memchr(b'<', &bytes[pos..]) else {
                return (!bytes[pos..].iter().any(|&b| !is_ws(b))
                    && open.is_empty()
                    && !dom.elements.is_empty())
                .then_some(dom);
            };
            let next_lt = pos + off;
            if next_lt > pos {
                let text = &bytes[pos..next_lt];
                if open.is_empty() {
                    if text.iter().any(|&b| !is_ws(b)) {
                        return None;
                    }
                } else if memchr::memchr2(b'&', b']', text).is_some() {
                    let mut k = 0;
                    while k < text.len() {
                        if text[k..].starts_with(b"]]>") {
                            return None;
                        }
                        if text[k] == b'&' {
                            let semi = memchr::memchr(b';', &text[k + 1..])?;
                            decode_entity(&text[k + 1..k + 1 + semi])?;
                            k += semi + 2;
                        } else {
                            k += 1;
                        }
                    }
                }
            }
            pos = next_lt;
            let tag_start = pos;
            match *bytes.get(pos + 1)? {
                b'?' => {
                    if pos != start || !bytes[pos..].starts_with(b"<?xml") {
                        return None;
                    }
                    let q = pos + 5 + memchr::memchr(b'?', &bytes[pos + 5..])?;
                    if bytes.get(q + 1) != Some(&b'>') || !is_valid_xml_decl(&bytes[pos + 5..q]) {
                        return None;
                    }
                    pos = q + 2;
                }
                b'!' => {
                    if !bytes[pos..].starts_with(b"<!--") {
                        return None;
                    }
                    pos += 4;
                    loop {
                        let d = pos + memchr::memchr(b'-', &bytes[pos..])?;
                        if bytes.get(d + 1) == Some(&b'-') {
                            if bytes.get(d + 2) != Some(&b'>') {
                                return None;
                            }
                            pos = d + 3;
                            break;
                        }
                        pos = d + 1;
                    }
                }
                b'/' => {
                    pos += 2;
                    let ns = pos;
                    while pos < bytes.len() && is_name(bytes[pos]) {
                        pos += 1;
                    }
                    let name = &bytes[ns..pos];
                    while pos < bytes.len() && is_ws(bytes[pos]) {
                        pos += 1;
                    }
                    if bytes.get(pos) != Some(&b'>') {
                        return None;
                    }
                    pos += 1;
                    let (element, _, open_name) = open.pop()?;
                    if open_name != name {
                        return None;
                    }
                    if let Some(span) = dom.spans.get_mut(element as usize) {
                        span.end_tag = tag_start as u32;
                        span.end = pos as u32;
                    }
                    match open.last_mut() {
                        Some((_, last, _)) => *last = element,
                        None => {
                            dom.root_range.end = pos;
                            root_done = true;
                        }
                    }
                }
                first => {
                    if root_done || !is_start(first) {
                        return None;
                    }
                    let is_root = open.is_empty();
                    pos += 1;
                    let ns = pos;
                    pos += 1;
                    while pos < bytes.len() && is_name(bytes[pos]) {
                        pos += 1;
                    }
                    let name_bytes = &bytes[ns..pos];
                    let element = u32::try_from(dom.elements.len())
                        .ok()
                        .filter(|&e| e != NONE)?;
                    match open.last() {
                        Some(&(p, NONE, _)) => dom.elements[p as usize].first_child = element,
                        Some(&(_, s, _)) => dom.elements[s as usize].next_sibling = element,
                        None => dom.root_range.start = tag_start,
                    }
                    let first_attr = u32::try_from(dom.attributes.len()).ok()?;
                    let (mut attr_count, mut self_closing) = (0u32, false);
                    loop {
                        let ws0 = pos;
                        while pos < bytes.len() && is_ws(bytes[pos]) {
                            pos += 1;
                        }
                        match *bytes.get(pos)? {
                            b'>' => {
                                pos += 1;
                                break;
                            }
                            b'/' => {
                                if bytes.get(pos + 1) != Some(&b'>') {
                                    return None;
                                }
                                pos += 2;
                                self_closing = true;
                                break;
                            }
                            _ if pos == ws0 => return None,
                            _ => {}
                        }
                        let a_start = pos;
                        if !is_start(bytes[pos]) {
                            return None;
                        }
                        pos += 1;
                        let mut colon = None;
                        while pos < bytes.len() {
                            if is_name(bytes[pos]) {
                                pos += 1;
                            } else if bytes[pos] == b':' && colon.is_none() {
                                colon = Some(pos);
                                pos += 1;
                            } else {
                                break;
                            }
                        }
                        let a_end = pos;
                        while pos < bytes.len() && is_ws(bytes[pos]) {
                            pos += 1;
                        }
                        if bytes.get(pos) != Some(&b'=') {
                            return None;
                        }
                        pos += 1;
                        while pos < bytes.len() && is_ws(bytes[pos]) {
                            pos += 1;
                        }
                        let quote = *bytes.get(pos)?;
                        if quote != b'"' && quote != b'\'' {
                            return None;
                        }
                        pos += 1;
                        let v_start = pos;
                        let v_end = pos + memchr::memchr(quote, &bytes[pos..])?;
                        pos = v_end + 1;
                        let raw_val = &bytes[v_start..v_end];
                        let val_text = if memchr::memchr3(b'&', b'<', b'\r', raw_val).is_some()
                            || memchr::memchr2(b'\n', b'\t', raw_val).is_some()
                        {
                            let idx = u32::try_from(dom.rewritten.len())
                                .ok()
                                .filter(|&i| i != NONE)?;
                            dom.rewritten.push(decode_attr_value(raw_val)?);
                            Text {
                                start: idx,
                                len: REWRITTEN,
                            }
                        } else {
                            txt(v_start, v_end)
                        };
                        let attr_bytes = &bytes[a_start..a_end];
                        if attr_bytes == b"xmlns" {
                            if !is_root {
                                return None;
                            }
                            dom.root_namespace = Some(match val_text.len {
                                REWRITTEN => {
                                    Cow::Owned(dom.rewritten[val_text.start as usize].clone())
                                }
                                len => Cow::Borrowed(
                                    &xml[val_text.start as usize..(val_text.start + len) as usize],
                                ),
                            });
                            continue;
                        }
                        let local_name = if let Some(c) = colon {
                            let (prefix, local) = (&bytes[a_start..c], &bytes[c + 1..a_end]);
                            if local.is_empty() || !is_start(local[0]) {
                                return None;
                            }
                            if prefix == b"xmlns" {
                                if !is_root {
                                    return None;
                                }
                                root_prefixes.push(local);
                                continue;
                            }
                            if prefix != b"xml" && !(is_root && root_prefixes.contains(&prefix)) {
                                return None;
                            }
                            txt(c + 1, a_end)
                        } else {
                            txt(a_start, a_end)
                        };
                        let local_slice = dom.text(local_name);
                        if dom.attributes[first_attr as usize..]
                            .iter()
                            .any(|(n, _)| dom.text(*n) == local_slice)
                        {
                            return None;
                        }
                        dom.attributes.push((local_name, val_text));
                        attr_count += 1;
                    }
                    dom.elements.push(Element {
                        name: txt(ns, ns + name_bytes.len()),
                        attributes: (first_attr, attr_count),
                        first_child: NONE,
                        next_sibling: NONE,
                    });
                    if keep == Keep::SourceSpans {
                        let start = tag_start as u32;
                        dom.spans.push(SourceSpan {
                            start,
                            end_tag: start,
                            end: if self_closing { pos as u32 } else { start },
                        });
                    }
                    if self_closing {
                        match open.last_mut() {
                            Some((_, last, _)) => *last = element,
                            None => {
                                dom.root_range.end = pos;
                                root_done = true;
                            }
                        }
                    } else {
                        open.push((element, NONE, name_bytes));
                    }
                }
            }
        }
        (open.is_empty() && !dom.elements.is_empty()).then_some(dom)
    }

    fn parse_uppsala(xml: &'a str, keep: Keep) -> Result<Self> {
        let invalid = |err: uppsala::XmlError| Ipc2581Error::XmlParse(err.to_string());
        let index = |len: usize| {
            u32::try_from(len)
                .ok()
                .filter(|index| *index != NONE)
                .ok_or_else(|| Ipc2581Error::XmlParse("document is too large".to_string()))
        };

        // Counting tag and attribute openers sizes the arenas once; growing
        // them by doubling would hold up to three copies at the peak.
        let pairs = |first: char, second: fn(u8) -> bool| {
            xml.match_indices(first)
                .filter(|(index, _)| {
                    xml.as_bytes()
                        .get(index + 1)
                        .is_some_and(|&next| second(next))
                })
                .count()
        };
        // Offsets are kept in 32 bits.
        index(xml.len())?;
        let elements = pairs('<', |next| !matches!(next, b'/' | b'!' | b'?'));
        let spans = match keep {
            Keep::Tree => 0,
            Keep::SourceSpans => elements,
        };
        let mut dom = Self {
            xml,
            elements: Vec::with_capacity(elements),
            attributes: Vec::with_capacity(pairs('=', |next| matches!(next, b'"' | b'\''))),
            rewritten: Vec::new(),
            spans: Vec::with_capacity(spans),
            root_namespace: None,
            root_range: 0..0,
        };
        // Open elements, each with its most recently closed child.
        let mut open: Vec<(u32, u32)> = Vec::new();
        let mut parser = PullParser::new(xml);
        while let Some(event) = parser.next_event().map_err(invalid)? {
            match event {
                PullEvent::StartElement {
                    name,
                    attributes,
                    byte_start,
                    ..
                } => {
                    let element = index(dom.elements.len())?;
                    match open.last() {
                        Some(&(parent, NONE)) => {
                            dom.elements[parent as usize].first_child = element
                        }
                        Some(&(_, sibling)) => {
                            dom.elements[sibling as usize].next_sibling = element
                        }
                        None => {
                            dom.root_namespace = name.namespace_uri;
                            dom.root_range.start = byte_start;
                        }
                    }
                    let first_attribute = index(dom.attributes.len())?;
                    let count = index(attributes.len())?;
                    for attribute in attributes {
                        let pair = (
                            dom.keep(attribute.name.local_name),
                            dom.keep(attribute.value),
                        );
                        dom.attributes.push(pair);
                    }
                    let name = dom.keep(name.local_name);
                    dom.elements.push(Element {
                        name,
                        attributes: (first_attribute, count),
                        first_child: NONE,
                        next_sibling: NONE,
                    });
                    if keep == Keep::SourceSpans {
                        let start = byte_start as u32;
                        dom.spans.push(SourceSpan {
                            start,
                            end_tag: start,
                            end: start,
                        });
                    }
                    open.push((element, NONE));
                }
                PullEvent::EndElement {
                    byte_start,
                    byte_end,
                    ..
                } => {
                    let (element, _) = open.pop().expect("the pull parser balances tags");
                    if let Some(span) = dom.spans.get_mut(element as usize) {
                        span.end_tag = byte_start as u32;
                        span.end = byte_end as u32;
                    }
                    match open.last_mut() {
                        Some((_, last_child)) => *last_child = element,
                        None => dom.root_range.end = byte_end,
                    }
                }
                _ => {}
            }
        }
        if !open.is_empty() || dom.elements.is_empty() {
            return Err(Ipc2581Error::XmlParse(
                "document must have one complete root element".to_string(),
            ));
        }
        Ok(dom)
    }

    fn keep(&mut self, text: Cow<'a, str>) -> Text {
        match text {
            // A borrowed string is a slice of the source; its address says where.
            Cow::Borrowed(text) if self.xml.as_bytes().as_ptr_range().contains(&text.as_ptr()) => {
                Text {
                    start: (text.as_ptr() as usize - self.xml.as_ptr() as usize) as u32,
                    len: text.len() as u32,
                }
            }
            text => {
                self.rewritten.push(text.into_owned());
                Text {
                    start: (self.rewritten.len() - 1) as u32,
                    len: REWRITTEN,
                }
            }
        }
    }

    fn text(&self, text: Text) -> &str {
        match text.len {
            REWRITTEN => &self.rewritten[text.start as usize],
            len => &self.xml[text.start as usize..(text.start + len) as usize],
        }
    }

    pub(crate) fn root(&self) -> Node {
        Node(0)
    }

    pub(crate) fn root_namespace(&self) -> Option<&str> {
        self.root_namespace.as_deref()
    }

    /// Source bytes of the root element, tags included.
    pub(crate) fn root_range(&self) -> Range<usize> {
        self.root_range.clone()
    }

    /// Local name of an element.
    pub(crate) fn name(&self, node: Node) -> &str {
        self.text(self.elements[node.0 as usize].name)
    }

    /// Attribute value by local name.
    pub(crate) fn attr(&self, node: Node, name: &str) -> Option<&str> {
        self.attribute_run(node)
            .iter()
            .find(|(candidate, _)| self.text(*candidate) == name)
            .map(|(_, value)| self.text(*value))
    }

    pub(crate) fn attr_pair(&self, node: Node, a: &str, b: &str) -> (Option<&str>, Option<&str>) {
        let run = self.attribute_run(node);
        if run.len() >= 2 && self.text(run[0].0) == a && self.text(run[1].0) == b {
            return (Some(self.text(run[0].1)), Some(self.text(run[1].1)));
        }
        let (mut va, mut vb) = (None, None);
        for &(k, v) in run {
            let name = self.text(k);
            if name == a && va.is_none() {
                va = Some(self.text(v));
            } else if name == b && vb.is_none() {
                vb = Some(self.text(v));
            }
            if va.is_some() && vb.is_some() {
                break;
            }
        }
        (va, vb)
    }

    /// Attributes of an element as (local name, value) pairs, in source order.
    pub(crate) fn attrs(&self, node: Node) -> impl Iterator<Item = (&str, &str)> {
        self.attribute_run(node)
            .iter()
            .map(|(name, value)| (self.text(*name), self.text(*value)))
    }

    fn attribute_run(&self, node: Node) -> &[(Text, Text)] {
        let (start, count) = self.elements[node.0 as usize].attributes;
        &self.attributes[start as usize..][..count as usize]
    }

    /// Every element, in document order.
    pub(crate) fn elements(&self) -> impl Iterator<Item = Node> {
        (0..self.elements.len() as u32).map(Node)
    }

    /// Source bytes of an element, tags included. Needs [`Keep::SourceSpans`].
    pub(crate) fn range(&self, node: Node) -> Range<usize> {
        let span = self.spans[node.0 as usize];
        span.start as usize..span.end as usize
    }

    /// Source offset of an element's end tag, which for a self-closing
    /// element is its own start. Needs [`Keep::SourceSpans`].
    pub(crate) fn end_tag(&self, node: Node) -> usize {
        self.spans[node.0 as usize].end_tag as usize
    }

    /// Child elements in document order.
    pub(crate) fn children(&self, node: Node) -> impl Iterator<Item = Node> + '_ {
        let link = |index: u32| (index != NONE).then_some(Node(index));
        std::iter::successors(
            link(self.elements[node.0 as usize].first_child),
            move |child| link(self.elements[child.0 as usize].next_sibling),
        )
    }
}

fn is_valid_xml_decl(body: &[u8]) -> bool {
    fn is_ws(b: u8) -> bool {
        matches!(b, b' ' | b'\t' | b'\r' | b'\n')
    }
    fn parse_attr<'a>(rest: &'a [u8], name: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
        let mut i = 0;
        while i < rest.len() && is_ws(rest[i]) {
            i += 1;
        }
        if i == 0 {
            return None;
        }
        let rest = rest[i..].strip_prefix(name)?;
        let mut i = 0;
        while i < rest.len() && is_ws(rest[i]) {
            i += 1;
        }
        let rest = rest[i..].strip_prefix(b"=")?;
        let mut i = 0;
        while i < rest.len() && is_ws(rest[i]) {
            i += 1;
        }
        let &q = rest.get(i)?;
        if q != b'"' && q != b'\'' {
            return None;
        }
        let rest = &rest[i + 1..];
        let end = memchr::memchr(q, rest)?;
        Some((&rest[..end], &rest[end + 1..]))
    }

    let Some((ver, mut rest)) = parse_attr(body, b"version") else {
        return false;
    };
    if !ver
        .strip_prefix(b"1.")
        .is_some_and(|m| !m.is_empty() && m.iter().all(u8::is_ascii_digit))
    {
        return false;
    }
    if let Some((enc, next)) = parse_attr(rest, b"encoding") {
        if !enc.first().is_some_and(u8::is_ascii_alphabetic)
            || !enc[1..]
                .iter()
                .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return false;
        }
        rest = next;
    }
    if let Some((sd, next)) = parse_attr(rest, b"standalone") {
        if sd != b"yes" && sd != b"no" {
            return false;
        }
        rest = next;
    }
    rest.iter().all(|&b| is_ws(b))
}

fn decode_entity(ent: &[u8]) -> Option<char> {
    match ent {
        b"amp" => Some('&'),
        b"lt" => Some('<'),
        b"gt" => Some('>'),
        b"quot" => Some('"'),
        b"apos" => Some('\''),
        _ => {
            let (radix, rest) = if let Some(r) = ent.strip_prefix(b"#x") {
                (16, r)
            } else {
                (10, ent.strip_prefix(b"#")?)
            };
            let code = u32::from_str_radix(std::str::from_utf8(rest).ok()?, radix).ok()?;
            char::from_u32(code).filter(|&c| {
                matches!(c as u32, 0x9 | 0xA | 0xD | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF)
            })
        }
    }
}

fn decode_attr_value(raw: &[u8]) -> Option<String> {
    let s = std::str::from_utf8(raw).ok()?;
    let bytes = s.as_bytes();
    let (mut out, mut i) = (String::with_capacity(bytes.len()), 0);
    while i < bytes.len() {
        match bytes[i] {
            b'<' => return None,
            b'\r' | b'\n' | b'\t' => {
                if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                    i += 1;
                }
                out.push(' ');
                i += 1;
            }
            b'&' => {
                let semi = memchr::memchr(b';', &bytes[i + 1..])?;
                out.push(decode_entity(&bytes[i + 1..i + 1 + semi])?);
                i += semi + 2;
            }
            _ => {
                let start = i;
                while i < bytes.len() && !matches!(bytes[i], b'&' | b'<' | b'\r' | b'\n' | b'\t') {
                    i += 1;
                }
                out.push_str(&s[start..i]);
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_elements_and_attributes_and_drops_the_rest() {
        let xml = "<?xml version=\"1.0\"?>\r\n<!-- c --><r xmlns=\"urn:x\" a=\"1\">\r\n  text<x:b xmlns:x=\"urn:y\" x:k=\"a &amp; b\"/><![CDATA[<no/>]]>\r\n  <c><d/></c><?pi?>\r\n</r>\n";
        let dom = Dom::parse(xml, Keep::SourceSpans).unwrap();
        let root = dom.root();

        assert_eq!(dom.name(root), "r");
        assert_eq!(dom.root_namespace(), Some("urn:x"));
        assert_eq!(
            &xml[dom.root_range()],
            xml.trim_end().split_once("-->").unwrap().1
        );
        assert_eq!(
            (dom.attr(root, "a"), dom.attr(root, "xmlns")),
            (Some("1"), None)
        );
        let children = dom.children(root).collect::<Vec<_>>();
        let names = children
            .iter()
            .map(|child| dom.name(*child))
            .collect::<Vec<_>>();
        assert_eq!(names, ["b", "c"]);
        assert_eq!(dom.attr(children[0], "k"), Some("a & b"));
        // Only the value with an entity is a copy.
        assert_eq!(dom.rewritten, ["a & b"]);
        assert_eq!(dom.children(children[0]).count(), 0);
        let grandchildren = dom.children(children[1]).map(|node| dom.name(node));
        assert_eq!(grandchildren.collect::<Vec<_>>(), ["d"]);

        let names = dom.elements().map(|node| dom.name(node));
        assert_eq!(names.collect::<Vec<_>>(), ["r", "b", "c", "d"]);
        assert_eq!(dom.range(root), dom.root_range());
        assert_eq!(&xml[dom.range(children[1])], "<c><d/></c>");
        assert_eq!(&xml[dom.end_tag(children[1])..], "</c><?pi?>\r\n</r>\n");
        assert_eq!(dom.end_tag(children[0]), dom.range(children[0]).start);
        assert!(Dom::parse(xml, Keep::Tree).unwrap().spans.is_empty());
    }

    #[test]
    fn reports_malformed_xml() {
        for xml in [
            "",
            "<a><b></a>",
            "<a/><b/>",
            "<a/>trailing",
            "<?xml version=\"1.0\"?><?xml version=\"1.0\"?><a/>",
            " <?xml version=\"1.0\"?><a/>",
            "<a><?xml version=\"1.0\"?></a>",
            "<?xml version=\"2.0\"?><a/>",
        ] {
            assert!(
                matches!(Dom::parse(xml, Keep::Tree), Err(Ipc2581Error::XmlParse(_))),
                "{xml}"
            );
        }
    }
}
