//! Surgical editing of IPC-2581 source text.
//!
//! Instead of parsing and re-serializing the whole document (which reformats
//! every byte and loses the original text), edits are expressed as byte-range
//! splices against the original source. A [`Doc`] indexes the source with the
//! same flat element tree [`crate::Ipc2581::parse`] reads, each element
//! carrying its exact byte range; navigation locates the elements to change
//! and the `Edit` constructors turn them into splices. [`Doc::apply`] then
//! rebuilds the document in a single pass, leaving everything outside the
//! edited ranges byte-for-byte intact.

use std::borrow::Cow;
use std::ops::Range;

use crate::dom::{self, Dom};
use crate::{Ipc2581Error, Result};

/// A parsed view over IPC-2581 source text that maps elements back to their
/// byte ranges in the source.
pub struct Doc<'a> {
    source: &'a str,
    dom: Dom<'a>,
}

/// Handle to an element in a [`Doc`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Node(dom::Node);

/// A single splice: delete `delete` bytes at `at`, then insert `insert` there.
#[derive(Debug, Clone)]
pub struct Edit {
    at: usize,
    delete: usize,
    insert: String,
    /// Set when the splice replaces the `/>` of a self-closing element:
    /// the end tag owed after everything appended inside it.
    end_tag: Option<String>,
}

impl Edit {
    fn splice(at: usize, delete: usize, insert: String) -> Self {
        Self {
            at,
            delete,
            insert,
            end_tag: None,
        }
    }
}

impl<'a> Doc<'a> {
    pub fn parse(source: &'a str) -> Result<Self> {
        let dom = crate::checksum::parse_document(source, dom::Keep::SourceSpans)?;
        Ok(Self { source, dom })
    }

    /// The document (root) element.
    pub fn root(&self) -> Result<Node> {
        Ok(Node(self.dom.root()))
    }

    /// The document element, requiring the IPC-2581 name and namespace.
    /// Use [`Doc::root`] instead for arbitrary XML fragments.
    pub fn ipc_root(&self) -> Result<Node> {
        self.dom.ipc_root().map(Node)
    }

    /// Local name of an element.
    pub fn name(&self, node: Node) -> &str {
        self.dom.name(node.0)
    }

    /// Attribute value by local name.
    pub fn attr(&self, node: Node, name: &str) -> Option<&str> {
        self.dom.attr(node.0, name)
    }

    /// All attributes of an element as (name, value) pairs, in source order.
    pub fn attrs(&self, node: Node) -> impl Iterator<Item = (&str, &str)> {
        self.dom.attrs(node.0)
    }

    /// Child elements, in source order.
    pub fn children(&self, node: Node) -> Vec<Node> {
        self.dom.children(node.0).map(Node).collect()
    }

    /// First child element with the given local name.
    pub fn child(&self, node: Node, name: &str) -> Option<Node> {
        self.dom
            .children(node.0)
            .find(|&child| self.dom.name(child) == name)
            .map(Node)
    }

    /// Raw source text of an element, including its tags.
    pub fn source(&self, node: Node) -> &'a str {
        &self.source[self.span(node)]
    }

    /// Namespace declarations (`xmlns` / `xmlns:*`) present directly on `node`'s
    /// start tag, in source order, with XML references decoded.
    pub fn xmlns_decls(&self, node: Node) -> Vec<(&'a str, Cow<'a, str>)> {
        let src = self.source(node);
        let tag = &src[..start_tag_len(src)];
        start_tag_attrs(tag)
            .filter(|(qname, _)| *qname == "xmlns" || qname.starts_with("xmlns:"))
            .map(|(qname, range)| {
                let raw = &tag[range.clone()];
                let val = if raw.contains(['&', '\t', '\n', '\r']) {
                    let q = tag.as_bytes()[range.start - 1] as char;
                    let wrapped = format!("<_ v={q}{raw}{q}/>");
                    Doc::parse(&wrapped)
                        .ok()
                        .and_then(|d| Some(d.attr(d.root().ok()?, "v")?.to_owned()))
                        .map_or(Cow::Borrowed(raw), Cow::Owned)
                } else {
                    Cow::Borrowed(raw)
                };
                (qname, val)
            })
            .collect()
    }

    /// Insert `xml` immediately before an element's opening tag.
    pub fn insert_before(&self, node: Node, xml: impl Into<String>) -> Edit {
        Edit::splice(self.span(node).start, 0, xml.into())
    }

    /// Insert `xml` immediately after an element's closing tag.
    pub fn insert_after(&self, node: Node, xml: impl Into<String>) -> Edit {
        Edit::splice(self.span(node).end, 0, xml.into())
    }

    /// Insert `xml` as the last content of an element, just before its closing
    /// tag. A self-closing element is expanded to an open/close pair, once for
    /// all the edits that append inside it.
    pub fn append_inside(&self, node: Node, xml: impl Into<String>) -> Edit {
        let span = self.span(node);
        let slice = self.source(node);
        let Some(start_tag) = slice.strip_suffix("/>") else {
            return Edit::splice(self.dom.end_tag(node.0), 0, xml.into());
        };
        // The name as written, so a prefixed element closes with its prefix.
        let name = &slice[1..];
        let name = &name[..name
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(name.len())];
        let at = span.start + start_tag.trim_end().len();
        Edit {
            at,
            delete: span.end - at,
            insert: xml.into(),
            end_tag: Some(format!("</{name}>")),
        }
    }

    /// Delete an element (tags and content).
    pub fn delete(&self, node: Node) -> Edit {
        let span = self.span(node);
        Edit::splice(span.start, span.len(), String::new())
    }

    /// Replace an element (tags and content) with `xml`.
    pub fn replace(&self, node: Node, xml: impl Into<String>) -> Edit {
        let span = self.span(node);
        Edit::splice(span.start, span.len(), xml.into())
    }

    /// Replace just an element's opening tag (or the whole element when
    /// self-closing) with `xml`. Use to rewrite attributes in place.
    pub fn replace_start_tag(&self, node: Node, xml: impl Into<String>) -> Edit {
        let start_tag = start_tag_len(self.source(node));
        Edit::splice(self.span(node).start, start_tag, xml.into())
    }

    /// Set one attribute in place, matched by local name like [`Doc::attr`].
    /// An existing value is replaced within its quotes; a missing attribute is
    /// appended to the start tag. The rest of the tag (its prefix, namespace
    /// declarations, quoting, and other attributes) is left as written.
    pub fn set_attr(&self, node: Node, name: &str, value: &str) -> Edit {
        let start = self.span(node).start;
        let element = self.source(node);
        let tag = &element[..start_tag_len(element)];
        let value = escape_attr(value);
        match attr_value_range(tag, name) {
            Some(range) => Edit::splice(start + range.start, range.len(), value),
            None => {
                let open = tag.strip_suffix('>').unwrap_or(tag);
                let open = open.strip_suffix('/').unwrap_or(open).trim_end();
                Edit::splice(start + open.len(), 0, format!(" {name}=\"{value}\""))
            }
        }
    }

    /// in document order.
    pub fn find_all(&self, name: &str) -> Vec<Node> {
        self.dom
            .elements()
            .filter(|&node| self.dom.name(node) == name)
            .map(Node)
            .collect()
    }

    /// Byte range of an element in the source, including its tags.
    pub fn span(&self, node: Node) -> Range<usize> {
        self.dom.range(node.0)
    }

    /// The original source text passed to [`Doc::parse`].
    pub fn full_source(&self) -> &'a str {
        self.source
    }

    /// Parse only the `<Avl>` section of this document, skipping `<Ecad>`.
    pub fn parse_avl(&self) -> Result<Option<(crate::types::Avl, crate::Interner)>> {
        crate::parse::parse_avl(&self.dom)
    }

    /// Apply a set of non-overlapping edits to the source in one pass.
    ///
    /// Edits are ordered by position; insertions at the same position keep the
    /// order in which they were created and land before any deletion starting
    /// there (so inserting at an element and replacing it compose). Appends
    /// into the same self-closing element share its expansion. A checksum
    /// trailer is dropped because it describes the unedited text.
    pub fn apply(&self, edits: Vec<Edit>) -> Result<String> {
        let (source, _) = crate::checksum::split_trailer(self.source);
        self.splice(0..source.len(), edits)
    }

    /// The source of `node` with `edits` applied as [`Doc::apply`] applies
    /// them. Every edit must lie within the node.
    pub fn edited(&self, node: Node, edits: Vec<Edit>) -> Result<String> {
        self.splice(self.span(node), edits)
    }

    fn splice(&self, range: Range<usize>, mut edits: Vec<Edit>) -> Result<String> {
        let source = self.source;
        edits.sort_by_key(|edit| (edit.at, edit.delete > 0));

        let grows: usize = edits
            .iter()
            .map(|edit| edit.insert.len() + edit.end_tag.as_ref().map_or(0, |tag| tag.len() + 1))
            .sum();
        let mut out = String::with_capacity(range.len() + grows);
        let mut cursor = range.start;
        // The self-closing element being appended into, and the end tag it is owed.
        let mut expanded: Option<(usize, &str)> = None;
        for edit in &edits {
            let same_element =
                edit.end_tag.is_some() && expanded.is_some_and(|(at, _)| at == edit.at);
            if !same_element {
                if let Some((_, end_tag)) = expanded.take() {
                    out.push_str(end_tag);
                }
                if edit.at < cursor || edit.at + edit.delete > range.end {
                    return Err(Ipc2581Error::InvalidStructure(format!(
                        "overlapping or out-of-range edits at byte {}",
                        edit.at
                    )));
                }
                out.push_str(&source[cursor..edit.at]);
                cursor = edit.at + edit.delete;
                if let Some(end_tag) = &edit.end_tag {
                    out.push('>');
                    expanded = Some((edit.at, end_tag));
                }
            }
            out.push_str(&edit.insert);
        }
        if let Some((_, end_tag)) = expanded {
            out.push_str(end_tag);
        }
        out.push_str(&source[cursor..range.end]);
        Ok(out)
    }
}

/// Length of the opening tag: everything through the first `>` that is not
/// inside a quoted attribute value.
pub fn start_tag_len(element_source: &str) -> usize {
    let mut quote = 0u8;
    for (index, byte) in element_source.bytes().enumerate() {
        match (quote, byte) {
            (0, b'"') | (0, b'\'') => quote = byte,
            (0, b'>') => return index + 1,
            (q, b) if q == b => quote = 0,
            _ => {}
        }
    }
    element_source.len()
}

/// Iterate `(qname, value_range)` over every attribute (including `xmlns`
/// declarations) in a start tag, respecting quotes and whitespace around `=`.
fn start_tag_attrs(tag: &str) -> impl Iterator<Item = (&str, Range<usize>)> {
    let bytes = tag.as_bytes();
    let mut at = tag
        .get(1..)
        .and_then(|s| s.find(|c: char| c.is_whitespace() || c == '/' || c == '>'))
        .map_or(bytes.len(), |i| i + 1);
    std::iter::from_fn(move || {
        let is_space = |i: usize| bytes.get(i).is_some_and(u8::is_ascii_whitespace);
        while is_space(at) {
            at += 1;
        }
        let qname_start = at;
        while bytes
            .get(at)
            .is_some_and(|&b| !b.is_ascii_whitespace() && !matches!(b, b'=' | b'/' | b'>'))
        {
            at += 1;
        }
        if at == qname_start {
            return None;
        }
        let qname = &tag[qname_start..at];
        while is_space(at) {
            at += 1;
        }
        if bytes.get(at) != Some(&b'=') {
            return None;
        }
        at += 1;
        while is_space(at) {
            at += 1;
        }
        let quote = *bytes.get(at)? as char;
        if quote != '"' && quote != '\'' {
            return None;
        }
        let value_start = at + 1;
        let value_end = value_start + tag[value_start..].find(quote)?;
        at = value_end + 1;
        Some((qname, value_start..value_end))
    })
}

/// Byte range of the value (inside its quotes) of the attribute with local
/// name `name` in a start tag. Namespace declarations never match.
fn attr_value_range(tag: &str, name: &str) -> Option<Range<usize>> {
    start_tag_attrs(tag).find_map(|(qname, range)| {
        let is_declaration = qname == "xmlns" || qname.starts_with("xmlns:");
        (!is_declaration && qname.rsplit(':').next() == Some(name)).then_some(range)
    })
}

fn escape_attr(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            '\t' => escaped.push_str("&#x9;"),
            '\n' => escaped.push_str("&#xA;"),
            '\r' => escaped.push_str("&#xD;"),
            c => escaped.push(c),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = r#"<?xml version="1.0"?>
<IPC-2581 revision="C">
  <Content roleRef="Owner">
    <FunctionMode mode="FABRICATION"/>
    <StepRef name="board"/>
    <LayerRef name="TOP"/>
  </Content>
  <Ecad>
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="TOP" layerFunction="SIGNAL"/>
      <Step name="board"><Datum x="0" y="0"/></Step>
    </CadData>
  </Ecad>
</IPC-2581>"#;

    #[test]
    fn edits_splice_without_touching_surroundings() {
        let doc = Doc::parse(XML).unwrap();
        let root = doc.root().unwrap();
        let content = doc.child(root, "Content").unwrap();
        let function_mode = doc.child(content, "FunctionMode").unwrap();
        let step_ref = doc.child(content, "StepRef").unwrap();

        let edits = vec![
            doc.insert_after(function_mode, "<BomRef name=\"bom\"/>"),
            doc.delete(step_ref),
        ];
        let out = doc.apply(edits).unwrap();

        assert!(out.contains("<FunctionMode mode=\"FABRICATION\"/><BomRef name=\"bom\"/>"));
        assert!(!out.contains("StepRef"));
        // untouched regions are byte-identical
        assert!(out.contains("<Layer name=\"TOP\" layerFunction=\"SIGNAL\"/>"));
        assert!(out.starts_with("<?xml version=\"1.0\"?>"));
    }

    #[test]
    fn appends_into_one_self_closing_element_compose() {
        let xml = r#"<ipc:IPC-2581 xmlns:ipc="urn:x"><ipc:Step name="a" /><Characteristics/><Tail/></ipc:IPC-2581>"#;
        let doc = Doc::parse(xml).unwrap();
        let root = doc.root().unwrap();
        let step = doc.child(root, "Step").unwrap();
        let characteristics = doc.child(root, "Characteristics").unwrap();
        let tail = doc.child(root, "Tail").unwrap();

        let edits = vec![
            doc.append_inside(characteristics, "<Textual name=\"distributor\"/>"),
            doc.insert_after(characteristics, "<After/>"),
            doc.append_inside(step, "<Datum/>"),
            doc.append_inside(characteristics, "<Textual name=\"alias\"/>"),
            doc.delete(tail),
        ];
        let out = doc.apply(edits).unwrap();

        assert_eq!(
            out,
            r#"<ipc:IPC-2581 xmlns:ipc="urn:x"><ipc:Step name="a"><Datum/></ipc:Step><Characteristics><Textual name="distributor"/><Textual name="alias"/></Characteristics><After/></ipc:IPC-2581>"#
        );
        assert!(Doc::parse(&out).is_ok());
        // Replacing the element still conflicts with appending inside it.
        let conflict = vec![
            doc.append_inside(step, "<Datum/>"),
            doc.replace(step, "<Step/>"),
        ];
        assert!(doc.apply(conflict).is_err());
    }

    #[test]
    fn find_all_walks_nested_elements_in_document_order() {
        let xml = r#"<R><Set id="1"><Set id="2"/><Pad/></Set><!-- c --><Other><Set id="3"/></Other>text<Set id="4"/></R>"#;
        let doc = Doc::parse(xml).unwrap();

        let ids: Vec<_> = doc
            .find_all("Set")
            .into_iter()
            .map(|node| doc.attr(node, "id").unwrap())
            .collect();

        assert_eq!(ids, ["1", "2", "3", "4"]);
        assert_eq!(doc.find_all("R").len(), 1);
        assert!(doc.find_all("Missing").is_empty());
    }

    #[test]
    fn set_attr_edits_only_the_attribute() {
        let xml = concat!(
            r#"<R xmlns:p="urn:p">"#,
            r#"<p:A xmlns:populate="urn:x" name='a>b' p:populate = 'false'><B/></p:A>"#,
            r#"<A name="c" />"#,
            r#"<A name="d"/>"#,
            "</R>"
        );
        let doc = Doc::parse(xml).unwrap();
        let [a, c, d] = doc.find_all("A").try_into().unwrap();

        let edits = vec![
            doc.set_attr(a, "populate", "true"),
            doc.set_attr(c, "populate", "true"),
            doc.set_attr(d, "note", "<\"&'>"),
        ];
        let out = doc.apply(edits).unwrap();

        assert_eq!(
            out,
            concat!(
                r#"<R xmlns:p="urn:p">"#,
                r#"<p:A xmlns:populate="urn:x" name='a>b' p:populate = 'true'><B/></p:A>"#,
                r#"<A name="c" populate="true" />"#,
                r#"<A name="d" note="&lt;&quot;&amp;&apos;>"/>"#,
                "</R>"
            )
        );
        let doc = Doc::parse(&out).unwrap();
        let [_, _, d] = doc.find_all("A").try_into().unwrap();
        assert_eq!(doc.attr(d, "note"), Some("<\"&'>"));
    }

    #[test]
    fn append_inside_lands_before_the_closing_tag() {
        let doc = Doc::parse(XML).unwrap();
        let root = doc.root().unwrap();
        let ecad = doc.child(root, "Ecad").unwrap();
        let cad_data = doc.child(ecad, "CadData").unwrap();

        let edit = doc.append_inside(cad_data, "<Step name=\"panel\"/>");
        let out = doc.apply(vec![edit]).unwrap();

        assert!(out.contains("</Step>\n    <Step name=\"panel\"/></CadData>"));

        // Text, comments and an empty element end at their end tag too.
        let xml = "<R><A><B/>text<!-- c --></A><E></E></R>";
        let doc = Doc::parse(xml).unwrap();
        let root = doc.root().unwrap();
        let edits = ["A", "E"]
            .map(|name| doc.append_inside(doc.child(root, name).unwrap(), "<N/>"))
            .to_vec();
        assert_eq!(
            doc.apply(edits).unwrap(),
            "<R><A><B/>text<!-- c --><N/></A><E><N/></E></R>"
        );
    }

    #[test]
    fn overlapping_edits_are_rejected() {
        let doc = Doc::parse(XML).unwrap();
        let root = doc.root().unwrap();
        let content = doc.child(root, "Content").unwrap();

        let edits = vec![
            doc.delete(content),
            doc.delete(doc.child(content, "StepRef").unwrap()),
        ];
        assert!(doc.apply(edits).is_err());
    }

    #[test]
    fn checksum_trailer_is_accepted_and_dropped() {
        use base64::Engine as _;
        use md5::Digest as _;

        let root = &XML[XML.find("<IPC-2581").unwrap()..];
        let digest = base64::engine::general_purpose::STANDARD.encode(md5::Md5::digest(root));
        let source = format!("{XML}\n{digest}\n");
        let doc = Doc::parse(&source).unwrap();
        let content = doc.child(doc.root().unwrap(), "Content").unwrap();

        let out = doc.apply(vec![doc.delete(content)]).unwrap();

        assert!(out.ends_with("</Ecad>\n</IPC-2581>"));
        assert!(matches!(
            Doc::parse(&format!("{XML}\nAAAAAAAAAAAAAAAAAAAAAA==\n")),
            Err(Ipc2581Error::ChecksumMismatch { .. })
        ));
    }

    #[test]
    fn replace_start_tag_rewrites_attributes_only() {
        let xml = r#"<IPC-2581><HistoryRecord number="1" note="a &gt; b"><FileRevision fileRevisionId="1"/></HistoryRecord></IPC-2581>"#;
        let doc = Doc::parse(xml).unwrap();
        let root = doc.root().unwrap();
        let record = doc.child(root, "HistoryRecord").unwrap();
        assert_eq!(doc.attr(record, "note"), Some("a > b"));

        let edit = doc.replace_start_tag(record, "<HistoryRecord number=\"2\">");
        let out = doc.apply(vec![edit]).unwrap();

        assert!(out.contains("<HistoryRecord number=\"2\"><FileRevision fileRevisionId=\"1\"/>"));
    }
}
