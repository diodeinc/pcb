use anyhow::{Result, anyhow};
use uppsala::{PullEvent, PullParser};

/// Reformat XML with proper 2-space indentation.
///
/// Regenerates only the whitespace between tags: every tag keeps its exact
/// source bytes (attribute order, escaping, quoting), whitespace-only text is
/// dropped, and other text content stays inline within its element. An
/// element mixing text and markup is kept verbatim. A leading byte-order mark
/// is dropped.
///
/// Streams the document in one pass, so memory beyond the output stays small
/// on documents of any size.
pub fn reformat_xml(xml: &str) -> Result<String> {
    let xml = xml.strip_prefix('\u{feff}').unwrap_or(xml);
    if let Some(formatted) = try_reformat_fast(xml) {
        return Ok(formatted);
    }
    reformat_xml_uppsala(xml)
}

/// Fast byte-level reformatter for well-formed IPC-2581 XML. Skips attribute
/// allocation via `memchr` and falls back to `reformat_xml_uppsala` on any
/// uncommon construct or syntax error.
fn try_reformat_fast(xml: &str) -> Option<String> {
    let bytes = xml.as_bytes();
    if bytes.is_empty() {
        return None;
    }

    let mut out = String::with_capacity(xml.len());
    let mut open: Vec<OpenElement<'_>> = Vec::with_capacity(32);
    let mut root_done = false;
    let mut pos = 0;

    if let Some(decl) = [
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>",
        "<?xml version=\"1.0\"?>",
    ]
    .into_iter()
    .find(|d| xml.starts_with(d))
    {
        out.push_str(decl);
        pos = decl.len();
    }

    while pos < bytes.len() {
        let Some(off) = memchr::memchr(b'<', &bytes[pos..]) else {
            return (bytes[pos..].iter().all(|&b| is_ws(b)) && open.is_empty() && root_done)
                .then_some(out);
        };
        let next_lt = pos + off;
        let text = &bytes[pos..next_lt];
        if text.iter().any(|&b| !is_ws(b)) {
            if memchr::memchr2(b'&', b']', text).is_some() || !text.is_ascii() {
                return None;
            }
            open.last_mut()?.text = true;
            out.push_str(xml[pos..next_lt].trim());
        }
        pos = next_lt;
        let tag_start = pos;
        match *bytes.get(pos + 1)? {
            b'!' if bytes[pos..].starts_with(b"<!--") => {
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
                write_markup(&mut out, &mut open, &xml[tag_start..pos]);
            }
            b'/' => {
                let end = scan_qname(bytes, pos + 2)?;
                let name = &bytes[pos + 2..end];
                pos = skip_ws(bytes, end);
                if bytes.get(pos) != Some(&b'>') {
                    return None;
                }
                pos += 1;
                let element = open.pop()?;
                if element.name != name {
                    return None;
                }
                close_element(&mut out, &open, element, xml, tag_start, pos);
                root_done |= open.is_empty();
            }
            _ => {
                if root_done {
                    return None;
                }
                let end = scan_qname(bytes, pos + 1)?;
                let name = &bytes[pos + 1..end];
                pos = end;
                let self_closing = loop {
                    let ws0 = pos;
                    pos = skip_ws(bytes, pos);
                    match *bytes.get(pos)? {
                        b'>' => {
                            pos += 1;
                            break false;
                        }
                        b'/' if bytes.get(pos + 1) == Some(&b'>') => {
                            pos += 2;
                            break true;
                        }
                        b'/' => return None,
                        _ if pos == ws0 => return None,
                        _ => {}
                    }
                    pos = skip_ws(bytes, scan_qname(bytes, pos)?);
                    if bytes.get(pos) != Some(&b'=') {
                        return None;
                    }
                    pos = skip_ws(bytes, pos + 1);
                    let quote = *bytes.get(pos)?;
                    if !matches!(quote, b'"' | b'\'') {
                        return None;
                    }
                    pos += 1;
                    let v_end = pos + memchr::memchr(quote, &bytes[pos..])?;
                    if !is_valid_attr_value(&bytes[pos..v_end]) {
                        return None;
                    }
                    pos = v_end + 1;
                };
                write_markup(&mut out, &mut open, &xml[tag_start..pos]);
                if self_closing {
                    root_done |= open.is_empty();
                } else {
                    open.push(OpenElement {
                        name,
                        start: tag_start,
                        content: pos,
                        written: out.len(),
                        text: false,
                        markup: false,
                    });
                }
            }
        }
    }
    (open.is_empty() && root_done).then_some(out)
}

const fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

fn skip_ws(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && is_ws(bytes[pos]) {
        pos += 1;
    }
    pos
}

fn scan_qname(bytes: &[u8], mut pos: usize) -> Option<usize> {
    let is_start = |b: u8| b.is_ascii_alphabetic() || b == b'_';
    let is_name = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.');
    if !bytes.get(pos).copied().is_some_and(is_start) {
        return None;
    }
    pos += 1;
    let mut colon = false;
    while let Some(&b) = bytes.get(pos) {
        if is_name(b) {
            pos += 1;
        } else if b == b':' && !colon && bytes.get(pos + 1).copied().is_some_and(is_start) {
            colon = true;
            pos += 2;
        } else {
            break;
        }
    }
    Some(pos)
}

fn is_valid_attr_value(raw: &[u8]) -> bool {
    let mut i = 0;
    while let Some(off) = memchr::memchr2(b'<', b'&', &raw[i..]) {
        let at = i + off;
        if raw[at] == b'<' {
            return false;
        }
        let Some(semi) = memchr::memchr(b';', &raw[at + 1..]) else {
            return false;
        };
        if !matches!(
            &raw[at + 1..at + 1 + semi],
            b"amp" | b"lt" | b"gt" | b"quot" | b"apos"
        ) {
            return false;
        }
        i = at + semi + 2;
    }
    true
}

fn close_element(
    out: &mut String,
    open: &[OpenElement<'_>],
    element: OpenElement<'_>,
    xml: &str,
    tag_start: usize,
    tag_end: usize,
) {
    match (element.text, element.markup) {
        // Whitespace is significant in mixed content.
        (true, true) => {
            out.truncate(element.written);
            out.push_str(&xml[element.content..tag_end]);
        }
        (false, true) => {
            line_start(out, open.len());
            out.push_str(&xml[tag_start..tag_end]);
        }
        (_, false) => out.push_str(&xml[tag_start..tag_end]),
    }
}

fn reformat_xml_uppsala(xml: &str) -> Result<String> {
    let mut out = String::with_capacity(xml.len());
    let mut open: Vec<OpenElement<'_>> = Vec::new();
    let mut parser = PullParser::new(xml);
    while let Some(event) = parser
        .next_event()
        .map_err(|err| anyhow!("XML parse error: {err}"))?
    {
        match event {
            PullEvent::XmlDeclaration(declaration) => {
                out.push_str(&format!("<?xml version=\"{}\"", declaration.version));
                if let Some(encoding) = &declaration.encoding {
                    out.push_str(&format!(" encoding=\"{encoding}\""));
                }
                if let Some(standalone) = declaration.standalone {
                    let standalone = if standalone { "yes" } else { "no" };
                    out.push_str(&format!(" standalone=\"{standalone}\""));
                }
                out.push_str("?>");
            }
            PullEvent::Doctype(doctype) => write_markup(&mut out, &mut open, &doctype),
            PullEvent::StartElement {
                byte_start,
                byte_end,
                ..
            } => {
                write_markup(&mut out, &mut open, &xml[byte_start..byte_end]);
                open.push(OpenElement {
                    name: b"",
                    start: byte_start,
                    content: byte_end,
                    written: out.len(),
                    text: false,
                    markup: false,
                });
            }
            PullEvent::EndElement {
                byte_start,
                byte_end,
                ..
            } => {
                let element = open.pop().expect("the pull parser balances tags");
                // `/>`: the start tag was the whole element.
                if byte_start != element.start {
                    close_element(&mut out, &open, element, xml, byte_start, byte_end);
                }
            }
            PullEvent::Text {
                byte_start,
                byte_end,
                ..
            } => {
                let text = xml[byte_start..byte_end].trim();
                if let Some(element) = open.last_mut().filter(|_| !text.is_empty()) {
                    element.text = true;
                    out.push_str(text);
                }
            }
            PullEvent::CData {
                byte_start,
                byte_end,
                ..
            }
            | PullEvent::Comment {
                byte_start,
                byte_end,
                ..
            }
            | PullEvent::ProcessingInstruction {
                byte_start,
                byte_end,
                ..
            } => write_markup(&mut out, &mut open, &xml[byte_start..byte_end]),
            PullEvent::StartNamespace { .. } | PullEvent::EndNamespace => {}
        }
    }
    Ok(out)
}

/// An element whose end tag is still to come.
struct OpenElement<'a> {
    /// Tag name bytes (used by the fast scanner to balance tags).
    name: &'a [u8],
    /// Source offset of its start tag.
    start: usize,
    /// Source offset of its content, just past the start tag.
    content: usize,
    /// Output length once its start tag was written.
    written: usize,
    text: bool,
    markup: bool,
}

/// Write markup on its own line inside the innermost open element.
fn write_markup(out: &mut String, open: &mut [OpenElement<'_>], source: &str) {
    if let Some(parent) = open.last_mut() {
        parent.markup = true;
    }
    line_start(out, open.len());
    out.push_str(source);
}

fn line_start(out: &mut String, depth: usize) {
    if !out.is_empty() {
        out.push('\n');
    }
    for _ in 0..depth {
        out.push_str("  ");
    }
}

/// Format a numeric value with up to six decimals, trimming trailing zeros.
pub use ipc2581::write::fmt_num;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reindents_and_preserves_tag_bytes() {
        let xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Root revision=\"C\" xmlns=\"urn:x\"><A>\n\n   <B  attr=\"a &gt; b\" />\n</A><Empty></Empty><Text> padded </Text></Root>";

        let out = reformat_xml(xml).unwrap();

        let expected = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Root revision=\"C\" xmlns=\"urn:x\">\n  <A>\n    <B  attr=\"a &gt; b\" />\n  </A>\n  <Empty></Empty>\n  <Text>padded</Text>\n</Root>";
        assert_eq!(out, expected);
    }

    #[test]
    fn keeps_markup_and_mixed_content() {
        let xml = "<?xml version='1.0' encoding='utf-8' standalone='yes'?><!DOCTYPE r [<!ENTITY e \"x>y\">]><!-- top --><r a=\"1>2\"><!-- c --><a>  t &amp; u  </a><m>x<b/> y</m><?pi d?><![CDATA[<z>]]><g>\n\n</g></r>\n<!-- tail -->";

        let out = reformat_xml(xml).unwrap();

        let expected = "<?xml version=\"1.0\" encoding=\"utf-8\" standalone=\"yes\"?>\n<!DOCTYPE r [<!ENTITY e \"x>y\">]>\n<!-- top -->\n<r a=\"1>2\">\n  <!-- c -->\n  <a>t &amp; u</a>\n  <m>x<b/> y</m>\n  <?pi d?>\n  <![CDATA[<z>]]>\n  <g></g>\n</r>\n<!-- tail -->";
        assert_eq!(out, expected);
    }

    #[test]
    fn elements_after_mixed_content_keep_their_text() {
        let xml = "<r><m>x<b><c/></b>y</m><t> text </t><e><f/></e></r>";

        let out = reformat_xml(xml).unwrap();

        let expected = "<r>\n  <m>x<b><c/></b>y</m>\n  <t>text</t>\n  <e>\n    <f/>\n  </e>\n</r>";
        assert_eq!(out, expected);
    }

    #[test]
    fn drops_a_byte_order_mark() {
        let out = reformat_xml("\u{feff}<?xml version = '1.0'?>\r\n<r>\r\n<a/></r>").unwrap();

        assert_eq!(out, "<?xml version=\"1.0\"?>\n<r>\n  <a/>\n</r>");
    }

    #[test]
    fn rejects_malformed_documents() {
        for xml in [
            "<r><a></b></r>",
            "<r><a>",
            "<r/><s/>",
            "<r/>junk",
            "<r a=\"1\"",
            "<!-- only -->",
        ] {
            assert!(reformat_xml(xml).is_err(), "{xml}");
        }
    }

    #[test]
    fn fast_reformatter_matches_uppsala() {
        let xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<IPC-2581 revision=\"C\" xmlns=\"http://webstds.ipc.org/2581\">\n  <!-- note -->\n  <Step name=\"b\"><NonstandardAttribute name=\"k\" type=\"STRING\" value=\"a &amp; b\"/>\n  <Empty></Empty><Text> hi </Text></Step>\n</IPC-2581>\n";
        let fast = try_reformat_fast(xml).expect("fast path should handle standard IPC XML");
        let slow = reformat_xml_uppsala(xml).unwrap();
        assert_eq!(fast, slow);
    }
}
