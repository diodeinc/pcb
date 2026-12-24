use std::{collections::BTreeSet, fmt};

use sha2::{Digest, Sha256};

use super::embedded::decode_embedded_payload;
use crate::{Sexpr, Span, find_all_child_lists, find_child_list};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FootprintValidationIssue {
    pub message: String,
    pub span: Option<Span>,
}

impl FootprintValidationIssue {
    fn new(message: impl Into<String>, span: Option<Span>) -> Self {
        Self {
            message: message.into(),
            span,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FootprintValidationError {
    pub issues: Vec<FootprintValidationIssue>,
}

impl FootprintValidationError {
    fn new(issue: impl Into<String>, span: Option<Span>) -> Self {
        Self {
            issues: vec![FootprintValidationIssue::new(issue, span)],
        }
    }
}

impl fmt::Display for FootprintValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (idx, issue) in self.issues.iter().enumerate() {
            if idx > 0 {
                writeln!(f)?;
            }
            write!(f, "{}", issue.message)?;
        }
        Ok(())
    }
}

impl std::error::Error for FootprintValidationError {}

/// Validate a KiCad footprint source file.
///
/// In addition to basic S-expression shape checks, this verifies KiCad 10
/// embedded-file checksums. KiCad stores embedded payloads as base64-encoded
/// zstd data and records a KiCad-specific MMH3 hash of the decompressed original
/// bytes. Older files may use a SHA-256 hash.
pub fn validate_footprint_source(source: &str) -> Result<(), FootprintValidationError> {
    let parsed = crate::parse(source).map_err(|err| {
        FootprintValidationError::new(format!("Invalid footprint S-expression: {err}"), None)
    })?;
    let Some(root) = parsed.as_list() else {
        return Err(FootprintValidationError::new(
            "Invalid footprint S-expression: root must be a list",
            Some(parsed.span),
        ));
    };
    if !matches!(
        root.first().and_then(Sexpr::as_sym),
        Some("footprint" | "module")
    ) {
        return Err(FootprintValidationError::new(
            "Invalid footprint S-expression: root list must start with `footprint` or legacy `module`",
            Some(parsed.span),
        ));
    }

    let mut issues = Vec::new();
    for embedded_files in find_all_child_lists(root, "embedded_files") {
        for file in find_all_child_lists(embedded_files, "file") {
            validate_embedded_file(file, &mut issues);
        }
    }

    if issues.is_empty() {
        Ok(())
    } else {
        Err(FootprintValidationError { issues })
    }
}

/// What evaluation needs to know about a footprint file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FootprintSummary {
    /// Numbers of the pads, empty for a pad without one. A non-plated hole has
    /// no copper whatever its number.
    pub pad_numbers: BTreeSet<String>,
    /// Whether `(attr ...)` keeps the footprint out of the BOM.
    pub excluded_from_bom: bool,
    /// Whether `(attr ...)` keeps the footprint out of the pick-and-place file.
    pub excluded_from_pos_files: bool,
}

/// Reads a [`FootprintSummary`] from a footprint's source.
///
/// Scans the text instead of parsing it: embedded 3D models make footprints
/// megabytes of base64 around a handful of pads.
pub fn summarize(source: &str) -> FootprintSummary {
    let mut out = FootprintSummary::default();
    scan_children(source, |child| {
        if let Some((number, kind)) = pad_number_and_kind(child) {
            if kind != "np_thru_hole" && !out.pad_numbers.contains(number.as_ref()) {
                out.pad_numbers.insert(number.into_owned());
            }
        } else if let Some(attr) = child
            .strip_prefix("attr")
            .filter(|rest| rest.starts_with(|c: char| c.is_ascii_whitespace()))
        {
            for token in attr.split(')').next().unwrap_or(attr).split_whitespace() {
                // KiCad 5 wrote `virtual` for both.
                out.excluded_from_bom |= matches!(token, "exclude_from_bom" | "virtual");
                out.excluded_from_pos_files |=
                    matches!(token, "exclude_from_pos_files" | "virtual");
            }
        }
    });
    out
}

/// Numbers of every pad of a footprint, non-plated holes included, as a
/// board lists the pads of a placed footprint.
pub fn all_pad_numbers(source: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    scan_children(source, |child| {
        if let Some((number, _)) = pad_number_and_kind(child)
            && !out.contains(number.as_ref())
        {
            out.insert(number.into_owned());
        }
    });
    out
}

/// The number and kind of the pad that `child` is, if it is one.
fn pad_number_and_kind(
    child: &str,
) -> Option<(std::borrow::Cow<'_, str>, std::borrow::Cow<'_, str>)> {
    let pad = child
        .strip_prefix("pad")?
        .strip_prefix(|c: char| c.is_ascii_whitespace())?;
    let (number, rest) = first_atom(pad)?;
    let (kind, _) = first_atom(rest)?;
    Some((number, kind))
}

/// Calls `visit` with the text after the `(` of each direct child list of the
/// footprint.
fn scan_children(source: &str, mut visit: impl FnMut(&str)) {
    let bytes = source.as_bytes();
    let mut depth = 0usize;
    let mut pos = 0usize;
    while let Some(rel) = memchr::memchr3(b'(', b')', b'"', &bytes[pos..]) {
        let at = pos + rel;
        match bytes[at] {
            b'"' => {
                pos = at + 1;
                loop {
                    let Some(r) = memchr::memchr2(b'"', b'\\', &bytes[pos..]) else {
                        return;
                    };
                    pos += r;
                    if bytes[pos] == b'"' {
                        pos += 1;
                        break;
                    }
                    pos += 2;
                    if pos >= bytes.len() {
                        return;
                    }
                }
            }
            b')' => {
                depth = depth.saturating_sub(1);
                pos = at + 1;
            }
            _ => {
                depth += 1;
                pos = at + 1;
                if depth == 2 {
                    visit(source[pos..].trim_start());
                }
            }
        }
    }
}

/// The atom that `text` starts with, unquoted and unescaped, and what follows it.
fn first_atom(text: &str) -> Option<(std::borrow::Cow<'_, str>, &str)> {
    let text = text.trim_start();
    let Some(quoted) = text.strip_prefix('"') else {
        let end = text
            .find(|c: char| c.is_ascii_whitespace() || matches!(c, '(' | ')'))
            .unwrap_or(text.len());
        return Some((std::borrow::Cow::Borrowed(&text[..end]), &text[end..]));
    };
    let bytes = quoted.as_bytes();
    let first = memchr::memchr2(b'"', b'\\', bytes)?;
    if bytes[first] == b'"' {
        return Some((
            std::borrow::Cow::Borrowed(&quoted[..first]),
            &quoted[first + 1..],
        ));
    }
    let mut atom = String::from(&quoted[..first]);
    let mut chars = quoted[first..].chars();
    loop {
        match chars.next()? {
            '"' => return Some((std::borrow::Cow::Owned(atom), chars.as_str())),
            '\\' => atom.push(chars.next()?),
            c => atom.push(c),
        }
    }
}

fn validate_embedded_file(file: &[Sexpr], issues: &mut Vec<FootprintValidationIssue>) {
    let file_span = list_span(file);
    let name = find_child_list(file, "name")
        .and_then(|list| collect_child_atom_text(list, 1))
        .unwrap_or_else(|| "<unnamed>".to_string());

    let Some(data_list) = find_child_list(file, "data") else {
        return;
    };
    let Some(encoded) = collect_data_payload(data_list) else {
        issues.push(FootprintValidationIssue::new(
            format!("Embedded file `{name}` has an invalid data payload"),
            list_span(data_list),
        ));
        return;
    };
    if encoded.is_empty() {
        return;
    }

    let Some(checksum_list) = find_child_list(file, "checksum") else {
        issues.push(FootprintValidationIssue::new(
            format!("Embedded file `{name}` with data is missing checksum"),
            file_span,
        ));
        return;
    };
    let checksum_span = list_span(checksum_list);
    let data_span = list_span(data_list);
    let Some(stored_checksum) = checksum_list.get(1).and_then(Sexpr::atom_text) else {
        issues.push(FootprintValidationIssue::new(
            format!("Embedded file `{name}` has an invalid checksum field"),
            checksum_span,
        ));
        return;
    };

    let decompressed = match decode_embedded_payload(encoded.as_bytes()) {
        Ok(bytes) => bytes,
        Err(err) => {
            issues.push(FootprintValidationIssue::new(
                format!("Embedded file `{name}` has {err}"),
                data_span,
            ));
            return;
        }
    };
    // KiCad loads only zstd payloads; "KLUv/" is the base64 of zstd's magic.
    if !encoded.starts_with("KLUv/") {
        issues.push(FootprintValidationIssue::new(
            format!("Embedded file `{name}` has invalid zstd data: not a zstd frame"),
            data_span,
        ));
        return;
    }
    if !checksum_matches(&stored_checksum, &decompressed) {
        let mmh3 = embedded_file_checksum(&decompressed);
        let sha256 = sha256_hash(&decompressed);
        issues.push(FootprintValidationIssue::new(
            format!(
                "Embedded file `{name}` checksum mismatch: stored {stored_checksum}, expected {mmh3} or {sha256}",
            ),
            checksum_span,
        ));
    }
}

fn checksum_matches(stored: &str, data: &[u8]) -> bool {
    if stored.len() == 64 {
        stored.eq_ignore_ascii_case(&sha256_hash(data))
    } else {
        stored.eq_ignore_ascii_case(&embedded_file_checksum(data))
    }
}

fn sha256_hash(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// Return the checksum KiCad currently writes for embedded file payloads.
///
/// This intentionally mirrors KiCad's streaming `MMH3_HASH`, including its
/// 4-byte tail padding and padded length finalization. That makes 12-15 byte
/// tails hash like an empty padded tail; odd, but required for byte-for-byte
/// compatibility with KiCad's embedded-file writer/loader.
pub fn embedded_file_checksum(data: &[u8]) -> String {
    const SEED: u64 = 0xABBA_2345;
    let mut h1 = SEED;
    let mut h2 = SEED;
    let mut len = 0usize;
    let mut block = [0u8; 16];

    let (chunks, tail) = data.as_chunks::<16>();
    for chunk in chunks {
        hash_mmh3_block(&mut h1, &mut h2, chunk);
        len += 16;
    }

    if !tail.is_empty() {
        block[..tail.len()].copy_from_slice(tail);
        let padding = 4 - (tail.len() + 4) % 4;
        block[tail.len()..tail.len() + padding].fill(0);
        len += tail.len() + padding;
    }

    hash_mmh3_tail(&mut h1, &mut h2, &block, len & 15);
    finish_mmh3(h1, h2, len as u64)
}

fn hash_mmh3_block(h1: &mut u64, h2: &mut u64, block: &[u8; 16]) {
    const C1: u64 = 0x87c3_7b91_1142_53d5;
    const C2: u64 = 0x4cf5_ad43_2745_937f;

    let mut k1 = u64::from_le_bytes(block[0..8].try_into().unwrap());
    let mut k2 = u64::from_le_bytes(block[8..16].try_into().unwrap());

    k1 = k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
    *h1 ^= k1;
    *h1 = h1
        .rotate_left(27)
        .wrapping_add(*h2)
        .wrapping_mul(5)
        .wrapping_add(0x52dc_e729);

    k2 = k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
    *h2 ^= k2;
    *h2 = h2
        .rotate_left(31)
        .wrapping_add(*h1)
        .wrapping_mul(5)
        .wrapping_add(0x3849_5ab5);
}

fn hash_mmh3_tail(h1: &mut u64, h2: &mut u64, tail: &[u8; 16], len: usize) {
    const C1: u64 = 0x87c3_7b91_1142_53d5;
    const C2: u64 = 0x4cf5_ad43_2745_937f;

    let mut k1 = 0u64;
    let mut k2 = 0u64;

    for (idx, byte) in tail.iter().copied().take(len.min(8)).enumerate() {
        k1 ^= (byte as u64) << (idx * 8);
    }
    for (idx, byte) in tail
        .iter()
        .copied()
        .skip(8)
        .take(len.saturating_sub(8))
        .enumerate()
    {
        k2 ^= (byte as u64) << (idx * 8);
    }

    if len > 8 {
        *h2 ^= k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
    }
    if len > 0 {
        *h1 ^= k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
    }
}

fn finish_mmh3(mut h1: u64, mut h2: u64, len: u64) -> String {
    h1 ^= len;
    h2 ^= len;

    h1 = h1.wrapping_add(h2);
    h2 = h2.wrapping_add(h1);

    h1 = fmix64(h1);
    h2 = fmix64(h2);

    h1 = h1.wrapping_add(h2);
    h2 = h2.wrapping_add(h1);

    format!("{h1:016X}{h2:016X}")
}

fn fmix64(mut value: u64) -> u64 {
    value ^= value >> 33;
    value = value.wrapping_mul(0xff51_afd7_ed55_8ccd);
    value ^= value >> 33;
    value = value.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    value ^= value >> 33;
    value
}

fn list_span(list: &[Sexpr]) -> Option<Span> {
    let start = list.first()?.span.start;
    let end = list.last()?.span.end;
    Some(Span::new(start, end))
}

fn collect_data_payload(data_list: &[Sexpr]) -> Option<String> {
    // KiCad reads the payload as bare tokens between `|` delimiters and fails
    // on anything else, including a quoted string.
    let raw: String = data_list[1..]
        .iter()
        .map(Sexpr::as_sym)
        .collect::<Option<_>>()?;
    if raw.is_empty() {
        return Some(raw);
    }
    Some(raw.strip_prefix('|')?.strip_suffix('|')?.to_owned())
}

fn collect_child_atom_text(list: &[Sexpr], start: usize) -> Option<String> {
    let mut text = String::new();
    for node in list.get(start..)? {
        text.push_str(&node.atom_text()?);
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use base64::Engine;

    use super::*;

    fn embedded_payload(bytes: &[u8]) -> (String, String) {
        let compressed = zrip::compress(bytes, 1).unwrap();
        let encoded = base64::engine::general_purpose::STANDARD.encode(compressed);
        let checksum = hex::encode(Sha256::digest(bytes));
        (encoded, checksum)
    }

    #[test]
    fn pad_numbers_skip_non_plated_holes() {
        let source = r#"(footprint "F"
            (property "Note" "(pad \"9\" smd)")
            (pad "A1" smd rect (at 0 0)) (pad 2 smd rect) (pad "" smd rect)
            (pad "3" np_thru_hole circle)
            (group (pad "8" smd rect))
            (embedded_files (file (data |KLUv/SAAAQAA|))))"#;
        assert_eq!(
            summarize(source)
                .pad_numbers
                .into_iter()
                .collect::<Vec<_>>(),
            ["", "2", "A1"]
        );
        assert_eq!(
            all_pad_numbers(source).into_iter().collect::<Vec<_>>(),
            ["", "2", "3", "A1"]
        );
    }

    fn footprint_with_data(data: &str, checksum: &str) -> String {
        format!(
            "(footprint \"Test\"\n  (embedded_files\n    (file\n      (name model.step)\n      (type model)\n      (data |{}|)\n      (checksum \"{}\")\n    )\n  )\n)",
            data, checksum
        )
    }

    #[test]
    fn valid_embedded_file_passes() {
        let (data, checksum) = embedded_payload(b"step model bytes");
        validate_footprint_source(&footprint_with_data(&data, &checksum)).unwrap();
    }

    #[test]
    fn multiline_embedded_file_passes() {
        let (data, checksum) = embedded_payload(b"step model bytes");
        let split = data.len() / 2;
        let data = format!("{}\n        {}", &data[..split], &data[split..]);
        validate_footprint_source(&footprint_with_data(&data, &checksum)).unwrap();
    }

    #[test]
    fn checksum_mismatch_fails() {
        let (data, _) = embedded_payload(b"step model bytes");
        let err = validate_footprint_source(&footprint_with_data(&data, "00")).unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"));
        assert!(err.to_string().contains("stored 00"));
    }

    #[test]
    fn data_without_bare_delimiters_fails() {
        let (data, checksum) = embedded_payload(b"step model bytes");
        let valid = footprint_with_data(&data, &checksum);
        for source in [
            valid.replace("|)", ")"),
            valid.replace(&format!("|{data}|"), &format!("\"|{data}|\"")),
        ] {
            let err = validate_footprint_source(&source).unwrap_err();
            assert!(err.to_string().contains("invalid data payload"));
        }
    }

    #[test]
    fn invalid_base64_fails() {
        let err = validate_footprint_source(&footprint_with_data("not base64", "00")).unwrap_err();
        assert!(err.to_string().contains("invalid base64 data"));
    }

    #[test]
    fn invalid_zstd_fails() {
        let data = base64::engine::general_purpose::STANDARD.encode(b"not zstd");
        let err = validate_footprint_source(&footprint_with_data(&data, "00")).unwrap_err();
        assert!(err.to_string().contains("invalid zstd data"));
    }

    #[test]
    fn footprint_without_embedded_files_passes() {
        validate_footprint_source("(footprint \"Test\")").unwrap();
    }

    #[test]
    fn legacy_module_root_passes() {
        validate_footprint_source("(module \"Test\")").unwrap();
    }

    #[test]
    fn embedded_file_without_data_passes() {
        validate_footprint_source(
            "(footprint \"Test\" (embedded_files (file (name model.step) (type model))))",
        )
        .unwrap();
    }

    #[test]
    fn embedded_file_with_empty_data_passes() {
        validate_footprint_source(
            "(footprint \"Test\" (embedded_files (file (name model.step) (type model) (data))))",
        )
        .unwrap();
    }

    #[test]
    fn current_mmh3_checksum_passes() {
        let (data, _) = embedded_payload(b"step model bytes");
        let checksum = embedded_file_checksum(b"step model bytes");
        validate_footprint_source(&footprint_with_data(&data, &checksum)).unwrap();
    }

    #[test]
    fn checksum_matches_kicad_padded_tail_output() {
        assert_eq!(
            embedded_file_checksum(b"STEP DATA HERE"),
            "0FC02384A29118F69FFB8F37551022E3"
        );
        assert_eq!(
            embedded_file_checksum(b"NEW STEP DATA"),
            "0FC02384A29118F69FFB8F37551022E3"
        );
    }

    #[test]
    fn checksum_accepts_kicad_padded_tail_output() {
        let payload = b"abcdefghijkl";
        let checksum = embedded_file_checksum(payload);
        assert_eq!(checksum, "0FC02384A29118F69FFB8F37551022E3");

        let (data, _) = embedded_payload(payload);
        validate_footprint_source(&footprint_with_data(&data, &checksum)).unwrap();
    }

    #[test]
    fn data_without_checksum_fails() {
        let (data, _) = embedded_payload(b"step model bytes");
        let footprint = format!(
            "(footprint \"Test\" (embedded_files (file (name model.step) (type model) (data |{}|))))",
            data
        );
        let err = validate_footprint_source(&footprint).unwrap_err();
        assert!(err.to_string().contains("with data is missing checksum"));
    }

    #[test]
    fn exclusions_read_only_the_footprint_attr() {
        for (body, bom, pos) in [
            ("(attr smd\n\texclude_from_pos_files\n)", false, true),
            ("(attr virtual)", true, true),
            // The layout reader accepts these too.
            ("( attr exclude_from_pos_files)", false, true),
            (
                "(attr exclude_from_bom) (attr exclude_from_pos_files)",
                true,
                true,
            ),
            ("(attr smd exclude_from_bom)", true, false),
            (
                "(attr smd) (descr exclude_from_bom exclude_from_pos_files)",
                false,
                false,
            ),
            (
                r#"(descr "\"(attr virtual)") (model "m" (attr virtual)) (attr smd)"#,
                false,
                false,
            ),
            ("", false, false),
        ] {
            let source = format!("(footprint \"Test\" {body})");
            let found = summarize(&source);
            assert_eq!(
                (found.excluded_from_bom, found.excluded_from_pos_files),
                (bom, pos),
                "{body}"
            );
        }
    }

    #[test]
    fn non_footprint_root_fails() {
        let err = validate_footprint_source("(kicad_pcb)").unwrap_err();
        assert!(
            err.to_string()
                .contains("root list must start with `footprint` or legacy `module`")
        );
    }
}
