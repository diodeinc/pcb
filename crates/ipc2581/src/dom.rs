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

    /// The pull parser reads the root, including its namespace declarations.
    /// Most exports then consist entirely of unprefixed elements and attributes.
    /// Scan that subset directly; leave other XML constructs to the pull parser.
    fn try_parse_fast(xml: &'a str, keep: Keep) -> Option<Self> {
        let bytes = xml.as_bytes();
        if bytes.is_empty() || u32::try_from(bytes.len()).ok().is_none_or(|n| n == NONE) {
            return None;
        }
        let mut parser = PullParser::new(xml);
        let (name, attributes, start, mut pos) = loop {
            match parser.next_event().ok()?? {
                PullEvent::StartElement {
                    name,
                    attributes,
                    byte_start,
                    byte_end,
                    ..
                } => break (name, attributes, byte_start, byte_end),
                // A DTD needs the full parser's entity context.
                PullEvent::Doctype(_) => return None,
                _ => {}
            }
        };
        if name.prefix.is_some() {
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
            root_namespace: name.namespace_uri,
            root_range: start..pos,
        };
        let mut open: Vec<(u32, u32, &[u8])> = Vec::with_capacity(32);
        let root_name = &bytes[start + 1..start + 1 + name.local_name.len()];
        let name = dom.keep(name.local_name);
        dom.keep_attributes(&xml[start..pos], attributes);
        dom.elements.push(Element {
            name,
            attributes: (0, dom.attributes.len() as u32),
            first_child: NONE,
            next_sibling: NONE,
        });
        if keep == Keep::SourceSpans {
            dom.spans.push(SourceSpan {
                start: start as u32,
                end_tag: start as u32,
                end: pos as u32,
            });
        }
        if !bytes[..pos].ends_with(b"/>") {
            open.push((0, NONE, root_name));
        }
        let is_ws = |b: u8| matches!(b, b' ' | b'\t' | b'\r' | b'\n');
        let is_start = |b: u8| b.is_ascii_alphabetic() || b == b'_';
        let is_name = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.');
        let txt = |s: usize, e: usize| Text {
            start: s as u32,
            len: (e - s) as u32,
        };

        while pos < bytes.len() {
            let Some(off) = memchr::memchr(b'<', &bytes[pos..]) else {
                return (bytes[pos..].iter().copied().all(is_ws) && open.is_empty()).then_some(dom);
            };
            let next_lt = pos + off;
            if !bytes[pos..next_lt].iter().copied().all(is_ws) {
                return None;
            }
            pos = next_lt;
            let tag_start = pos;
            match *bytes.get(pos + 1)? {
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
                        None => dom.root_range.end = pos,
                    }
                }
                first => {
                    if open.is_empty()
                        || open.len() >= uppsala::parser::DEFAULT_MAX_DEPTH as usize
                        || !is_start(first)
                    {
                        return None;
                    }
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
                    match *open.last()? {
                        (p, NONE, _) => dom.elements[p as usize].first_child = element,
                        (_, s, _) => dom.elements[s as usize].next_sibling = element,
                    }
                    let first_attr = u32::try_from(dom.attributes.len()).ok()?;
                    let self_closing = loop {
                        let ws0 = pos;
                        while pos < bytes.len() && is_ws(bytes[pos]) {
                            pos += 1;
                        }
                        match *bytes.get(pos)? {
                            b'>' => {
                                pos += 1;
                                break false;
                            }
                            b'/' => {
                                if bytes.get(pos + 1) != Some(&b'>') {
                                    return None;
                                }
                                pos += 2;
                                break true;
                            }
                            _ if pos == ws0 => return None,
                            _ => {}
                        }
                        let a_start = pos;
                        if !is_start(bytes[pos]) {
                            return None;
                        }
                        pos += 1;
                        while pos < bytes.len() && is_name(bytes[pos]) {
                            pos += 1;
                        }
                        let a_end = pos;
                        if &bytes[a_start..a_end] == b"xmlns" {
                            return None;
                        }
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
                        if bytes[v_start..v_end]
                            .iter()
                            .any(|&b| !(0x20..0x80).contains(&b) || matches!(b, b'&' | b'<'))
                        {
                            // Let the XML parser validate and normalize this tag's values.
                            // If it needs namespace or DTD context, retry the whole document.
                            let PullEvent::StartElement {
                                attributes,
                                byte_end,
                                ..
                            } = PullParser::new(&xml[tag_start..]).next_event().ok()??
                            else {
                                return None;
                            };
                            dom.attributes.truncate(first_attr as usize);
                            pos = tag_start + byte_end;
                            dom.keep_attributes(&xml[tag_start..pos], attributes);
                            break bytes[..pos].ends_with(b"/>");
                        }
                        let local_name = txt(a_start, a_end);
                        let local_slice = dom.text(local_name);
                        if dom.attributes[first_attr as usize..]
                            .iter()
                            .any(|(n, _)| dom.text(*n) == local_slice)
                        {
                            return None;
                        }
                        dom.attributes.push((local_name, txt(v_start, v_end)));
                    };
                    dom.elements.push(Element {
                        name: txt(ns, ns + name_bytes.len()),
                        attributes: (first_attr, dom.attributes.len() as u32 - first_attr),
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
                        open.last_mut()?.1 = element;
                    } else {
                        open.push((element, NONE, name_bytes));
                    }
                }
            }
        }
        open.is_empty().then_some(dom)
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
                    byte_end,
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
                    dom.keep_attributes(&xml[byte_start..byte_end], attributes);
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

    fn keep_attributes(&mut self, tag: &str, mut attributes: Vec<uppsala::Attribute<'a>>) {
        // Uppsala expands references but retains literal attribute whitespace. Normalize
        // the source, not the decoded value: `&#10;` must remain a newline.
        if attributes
            .iter()
            .any(|a| a.value.contains(['\r', '\n', '\t']))
            && tag.contains(['\r', '\n', '\t'])
        {
            let normalized = tag.replace("\r\n", " ").replace(['\r', '\n', '\t'], " ");
            // Names were already resolved in document scope. If a value needs a DTD
            // entity, keep the document parser's value rather than decoding it in isolation.
            if let Ok(Some(PullEvent::StartElement {
                attributes: decoded,
                ..
            })) = PullParser::with_namespace_aware(&normalized, false).next_event()
            {
                for (attr, decoded) in attributes.iter_mut().zip(decoded) {
                    attr.value = Cow::Owned(decoded.value.into_owned());
                }
            }
        }
        for attribute in attributes {
            let pair = (
                self.keep(attribute.name.local_name),
                self.keep(attribute.value),
            );
            self.attributes.push(pair);
        }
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

    pub(crate) fn ipc_root(&self) -> Result<Node> {
        if self.root_namespace.as_deref() != Some("http://webstds.ipc.org/2581") {
            return Err(Ipc2581Error::InvalidStructure(format!(
                "Expected IPC-2581 namespace, got {:?}",
                self.root_namespace
            )));
        }
        let root = self.root();
        if self.name(root) != "IPC-2581" {
            return Err(Ipc2581Error::InvalidStructure(format!(
                "Expected root element 'IPC-2581', found '{}'",
                self.name(root)
            )));
        }
        Ok(root)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_elements_and_attributes_and_drops_the_rest() {
        let xml = "<?xml version=\"1.0\"?>\r\n<!-- c --><r xmlns=\"urn:x\" a=\"1\">\r\n  text<x:b xmlns:x=\"urn:y\" x:k=\"a &amp; b\"/><![CDATA[<no/>]]>\r\n  <c><d/></c><?pi?>\r\n</r>\n";
        let dom = Dom::parse(xml, Keep::SourceSpans).unwrap();
        let root = dom.root();

        assert_eq!(dom.name(root), "r");
        assert_eq!(dom.root_namespace.as_deref(), Some("urn:x"));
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
    fn normalized_attributes_keep_their_neighbors_and_source_spans() {
        for tag in ["a", "p:a"] {
            let child = format!("<{tag} id='1' label='µ &amp; Ω\r\n&#x41;&#10;' last='3'/>");
            let xml = format!("<r xmlns:p='urn:x'>{child}<b/></r>");
            let dom = Dom::parse(&xml, Keep::SourceSpans).unwrap();
            let [a, b] = dom
                .children(dom.root())
                .collect::<Vec<_>>()
                .try_into()
                .unwrap();
            assert_eq!(
                dom.attrs(a).collect::<Vec<_>>(),
                [("id", "1"), ("label", "µ & Ω A\n"), ("last", "3")]
            );
            assert_eq!(&xml[dom.range(a)], child);
            assert_eq!(&xml[dom.range(b)], "<b/>");
        }
    }

    #[test]
    fn reports_malformed_xml() {
        for xml in [
            "",
            "<a><b></a>",
            "<a/><b/>",
            "<a/>trailing",
            r#"<a xmlns="urn:x" xmlns="urn:x"><b/></a>"#,
            r#"<a xmlns:p="urn:x" xmlns:p="urn:y"><b/></a>"#,
            r#"<a xmlns:xml="urn:x"><b/></a>"#,
            r#"<a><b xmlns:p="urn:x" xmlns:p="urn:y"/></a>"#,
            r#"<a><b value="&amp;" value="again"/></a>"#,
            r#"<a><b value="&#+65;"/></a>"#,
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
