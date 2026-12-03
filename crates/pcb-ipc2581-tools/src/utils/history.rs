use std::borrow::Cow;

use anyhow::{Result, bail};
use ipc2581::XmlWriter;
use ipc2581::edit::{Doc, Edit, Node};

/// PCB tool version from Cargo.toml
const PCB_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Namespace prefix on an element's opening tag, or `""` when unprefixed.
pub(crate) fn tag_prefix(source: &str) -> &str {
    let name = source.strip_prefix('<').unwrap_or("");
    let name = &name[..name
        .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
        .unwrap_or(name.len())];
    name.split_once(':').map_or("", |(p, _)| p)
}

pub(crate) fn prefixed<'a>(prefix: &str, local: &'a str) -> Cow<'a, str> {
    if prefix.is_empty() {
        Cow::Borrowed(local)
    } else {
        Cow::Owned(format!("{prefix}:{local}"))
    }
}

/// Append a schema-valid history entry to HistoryRecord per IPC-2581C spec.
///
/// Per IPC-2581C Section 6.1 & 6.2:
/// - HistoryRecord number must be incremented on every modification
/// - lastChange must be updated to current timestamp
/// - HistoryRecord contains one FileRevision followed by ChangeRec entries
/// - ChangeRec entries preserve the audit trail for subsequent modifications
///
/// This function:
/// - Increments HistoryRecord/@number
/// - Updates HistoryRecord/@lastChange to current timestamp
/// - Updates HistoryRecord/@software to "pcb"
/// - Preserves HistoryRecord/@origination
/// - Creates a HistoryRecord if the file does not already have one
/// - Creates the initial FileRevision when the record is empty
/// - Migrates legacy extra FileRevision elements to ChangeRec entries
/// - Appends a ChangeRec when the record already contains its FileRevision
pub fn append_file_revision(original_xml: &str, comment: &str) -> Result<String> {
    let doc = Doc::parse(original_xml)?;
    let edits = file_revision_edits(&doc, comment)?;
    Ok(doc.apply(edits)?)
}

/// The edits behind [`append_file_revision`], for composing with other edits
/// against the same parsed document in a single splice pass.
pub fn file_revision_edits(doc: &Doc, comment: &str) -> Result<Vec<Edit>> {
    let (person_ref, edits) = ensure_history_person(doc, doc.root()?)?;
    revision_edits(doc, comment, &person_ref, false, &[], edits)
}

/// [`file_revision_edits`] attributed to the existing Person `person_ref`,
/// also setting the HistoryRecord attributes `attrs`. A history this creates
/// records the change as a ChangeRec too, so it keeps its author.
pub fn file_revision_edits_by(
    doc: &Doc,
    comment: &str,
    person_ref: &str,
    attrs: &[(&str, &str)],
) -> Result<Vec<Edit>> {
    revision_edits(doc, comment, person_ref, true, attrs, Vec::new())
}

/// Low-level variant for hydrate, where the caller already resolved `person_ref`
/// (and queued any `LogisticHeader` edits in its shared registry).
pub(crate) fn revision_edits_with(
    doc: &Doc,
    comment: &str,
    person_ref: &str,
    attribute_new_history: bool,
    attrs: &[(&str, &str)],
) -> Result<Vec<Edit>> {
    revision_edits(
        doc,
        comment,
        person_ref,
        attribute_new_history,
        attrs,
        Vec::new(),
    )
}

fn revision_edits(
    doc: &Doc,
    comment: &str,
    person_ref: &str,
    attribute_new_history: bool,
    attrs: &[(&str, &str)],
    mut edits: Vec<Edit>,
) -> Result<Vec<Edit>> {
    let author = attribute_new_history.then_some(person_ref);
    let now = jiff::Timestamp::now().to_string();
    let root = doc.root()?;

    let edits = match doc.child(root, "HistoryRecord") {
        // A childless record is expanded in place, keeping its attributes and prefix.
        Some(record) if doc.source(record).ends_with("/>") => {
            let prefix = tag_prefix(doc.source(record));
            let mut updates: Vec<(&str, String)> = vec![("number", "1".into())];
            if doc.attr(record, "lastChange").is_some() {
                updates.push(("lastChange", now.clone()));
            }
            if doc.attr(record, "software").is_some() {
                updates.push(("software", "pcb".into()));
            }
            merge_attr_updates(&mut updates, attrs);
            for (k, v) in &updates {
                edits.push(doc.set_attr(record, k, v));
            }
            let mut children = XmlWriter::new();
            write_file_revision(&mut children, prefix, 1, comment);
            if let Some(author) = author {
                write_change_record(&mut children, prefix, &now, author, "pcb", comment);
            }
            edits.push(doc.append_inside(record, children.into_string()));
            edits
        }
        Some(record) => {
            let file_revisions = doc
                .children(record)
                .into_iter()
                .filter(|&child| doc.name(child) == "FileRevision")
                .collect::<Vec<_>>();
            if file_revisions.is_empty() {
                bail!("HistoryRecord has no FileRevision");
            }

            let prefix = tag_prefix(doc.source(record));
            let mut updates: Vec<(&str, String)> = Vec::new();
            if let Some(num) = doc.attr(record, "number") {
                updates.push(("number", next_history_number(num)?));
            }
            if doc.attr(record, "lastChange").is_some() {
                updates.push(("lastChange", now.clone()));
            }
            if doc.attr(record, "software").is_some() {
                updates.push(("software", "pcb".into()));
            }
            merge_attr_updates(&mut updates, attrs);
            for (k, v) in &updates {
                edits.push(doc.set_attr(record, k, v));
            }

            let mut changes = XmlWriter::new();
            let legacy_datetime = doc.attr(record, "lastChange").unwrap_or(&now);
            for revision in file_revisions.iter().skip(1) {
                let package = doc.child(*revision, "SoftwarePackage");
                let application = package
                    .and_then(|package| doc.attr(package, "name"))
                    .unwrap_or("pcb");
                let change = legacy_revision_change(doc, *revision, package);
                write_change_record(
                    &mut changes,
                    prefix,
                    legacy_datetime,
                    person_ref,
                    application,
                    &change,
                );
            }
            write_change_record(&mut changes, prefix, &now, person_ref, "pcb", comment);

            for revision in file_revisions.iter().skip(1) {
                edits.push(doc.delete(*revision));
            }
            edits.push(doc.append_inside(record, changes.into_string()));
            edits
        }
        None => {
            let prefix = tag_prefix(doc.source(root));
            let mut writer = XmlWriter::new();
            write_history_record_with_prefix(&mut writer, prefix, &now, comment, author, attrs);
            // Per the schema, HistoryRecord follows Content and LogisticHeader.
            let anchor = doc
                .children(root)
                .into_iter()
                .find(|&child| !matches!(doc.name(child), "Content" | "LogisticHeader"));
            match anchor {
                Some(node) => edits.push(doc.insert_before(node, writer.into_string())),
                None => edits.push(doc.append_inside(root, writer.into_string())),
            }
            edits
        }
    };

    Ok(edits)
}

/// The first HistoryRecord of a document pcb originates at `now`, its one
/// FileRevision recording `comment`, with the extra attributes `attrs`. With
/// an `author`, a ChangeRec attributes the change to that Person.
pub fn write_history_record(
    writer: &mut XmlWriter,
    now: &str,
    comment: &str,
    author: Option<&str>,
    attrs: &[(&str, &str)],
) {
    write_history_record_with_prefix(writer, "", now, comment, author, attrs);
}

fn write_history_record_with_prefix(
    writer: &mut XmlWriter,
    prefix: &str,
    now: &str,
    comment: &str,
    author: Option<&str>,
    attrs: &[(&str, &str)],
) {
    let mut all: Vec<(&str, String)> = [
        ("number", "1"),
        ("origination", now),
        ("software", "pcb"),
        ("lastChange", now),
    ]
    .into_iter()
    .map(|(k, v)| (k, v.into()))
    .collect();
    merge_attr_updates(&mut all, attrs);
    let tag = prefixed(prefix, "HistoryRecord");
    writer.start_element_with(&tag, all.iter().map(|(k, v)| (*k, v.as_str())));
    write_file_revision(writer, prefix, 1, comment);
    if let Some(author) = author {
        write_change_record(writer, prefix, now, author, "pcb", comment);
    }
    writer.end_element(&tag);
}

fn merge_attr_updates<'a>(base: &mut Vec<(&'a str, String)>, attrs: &[(&'a str, &str)]) {
    for &(key, value) in attrs {
        match base.iter_mut().find(|(name, _)| *name == key) {
            Some(existing) => existing.1 = value.to_string(),
            None => base.push((key, value.to_string())),
        }
    }
}

/// The schema's history number is a dotted revision (`2`, `1.0`, `1.0.3`);
/// the next one counts its last component up.
fn next_history_number(number: &str) -> Result<String> {
    let (prefix, last) = match number.rsplit_once('.') {
        Some((head, last)) => (&number[..=head.len()], last),
        None => ("", number),
    };
    let dotted_digits = number
        .split('.')
        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    match last.parse::<u64>().ok().and_then(|n| n.checked_add(1)) {
        Some(next) if dotted_digits => Ok(format!("{prefix}{next}")),
        _ => bail!("HistoryRecord number '{number}' is not a dotted revision number"),
    }
}

fn write_file_revision(writer: &mut XmlWriter, prefix: &str, revision_id: u32, comment: &str) {
    let rev_tag = prefixed(prefix, "FileRevision");
    let pkg_tag = prefixed(prefix, "SoftwarePackage");
    writer.start_element(
        &rev_tag,
        &[
            ("fileRevisionId", revision_id.to_string().as_str()),
            ("comment", comment),
            ("label", ""),
        ],
    );
    writer.start_element(
        &pkg_tag,
        &[
            ("name", "pcb"),
            ("revision", PCB_VERSION),
            ("vendor", "Diode"),
        ],
    );
    writer.empty_element(
        &prefixed(prefix, "Certification"),
        &[("certificationStatus", "SELFTEST")],
    );
    writer.end_element(&pkg_tag);
    writer.end_element(&rev_tag);
}

fn write_change_record(
    writer: &mut XmlWriter,
    prefix: &str,
    datetime: &str,
    person_ref: &str,
    application: &str,
    comment: &str,
) {
    writer.empty_element(
        &prefixed(prefix, "ChangeRec"),
        &[
            ("datetime", datetime),
            ("personRef", person_ref),
            ("application", application),
            ("change", comment),
        ],
    );
}

fn legacy_revision_change(doc: &Doc, revision: Node, package: Option<Node>) -> String {
    if let Some(comment) = doc.attr(revision, "comment") {
        return comment.to_string();
    }

    let id = doc.attr(revision, "fileRevisionId").unwrap_or("unknown");
    let package_details = package
        .map(|package| {
            let name = doc.attr(package, "name").unwrap_or("unknown");
            let revision = doc.attr(package, "revision").unwrap_or("unknown");
            format!("{name} revision {revision}")
        })
        .unwrap_or_else(|| "unknown application".to_string());
    format!("Legacy FileRevision {id} ({package_details})")
}

fn ensure_history_person(doc: &Doc, root: Node) -> Result<(String, Vec<Edit>)> {
    const PERSON_NAME: &str = "pcb";

    if let Some(header) = doc.child(root, "LogisticHeader") {
        if let Some(person) = doc
            .children(header)
            .into_iter()
            .find(|&child| doc.name(child) == "Person")
            && let Some(name) = doc.attr(person, "name")
        {
            return Ok((name.to_string(), Vec::new()));
        }

        let role_ref = doc
            .children(header)
            .into_iter()
            .find(|&child| doc.name(child) == "Role")
            .and_then(|role| doc.attr(role, "id"))
            .ok_or_else(|| anyhow::anyhow!("LogisticHeader has no Role for history Person"))?;
        let enterprise_ref = doc
            .children(header)
            .into_iter()
            .find(|&child| doc.name(child) == "Enterprise")
            .and_then(|enterprise| doc.attr(enterprise, "id"))
            .ok_or_else(|| {
                anyhow::anyhow!("LogisticHeader has no Enterprise for history Person")
            })?;

        let prefix = tag_prefix(doc.source(header));
        let mut writer = XmlWriter::new();
        writer.empty_element(
            &prefixed(prefix, "Person"),
            &[
                ("name", PERSON_NAME),
                ("enterpriseRef", enterprise_ref),
                ("roleRef", role_ref),
            ],
        );
        return Ok((
            PERSON_NAME.to_string(),
            vec![doc.append_inside(header, writer.into_string())],
        ));
    }

    let prefix = tag_prefix(doc.source(root));
    let header_tag = prefixed(prefix, "LogisticHeader");
    let mut writer = XmlWriter::new();
    writer.start_element(&header_tag, &[]);
    writer.empty_element(
        &prefixed(prefix, "Role"),
        &[("id", PERSON_NAME), ("roleFunction", "SENDER")],
    );
    writer.empty_element(
        &prefixed(prefix, "Enterprise"),
        &[("id", PERSON_NAME), ("code", "NONE")],
    );
    writer.empty_element(
        &prefixed(prefix, "Person"),
        &[
            ("name", PERSON_NAME),
            ("enterpriseRef", PERSON_NAME),
            ("roleRef", PERSON_NAME),
        ],
    );
    writer.end_element(&header_tag);

    let anchor = doc
        .children(root)
        .into_iter()
        .find(|&child| doc.name(child) != "Content");
    let edit = match anchor {
        Some(node) => doc.insert_before(node, writer.into_string()),
        None => doc.append_inside(root, writer.into_string()),
    };
    Ok((PERSON_NAME.to_string(), vec![edit]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_append_file_revision() {
        let original = r#"<?xml version="1.0"?>
<IPC-2581>
  <HistoryRecord number="1" origination="2025-10-23T16:30:12" software="KiCad EDA" lastChange="2025-10-23T16:30:12">
    <FileRevision fileRevisionId="1" comment="Initial export" label="">
      <SoftwarePackage name="KiCad" revision="9.0.5" vendor="KiCad EDA">
        <Certification certificationStatus="SELFTEST"/>
      </SoftwarePackage>
    </FileRevision>
  </HistoryRecord>
</IPC-2581>"#;

        let result = append_file_revision(original, "BOM alternatives added").unwrap();

        // HistoryRecord number incremented
        assert!(result.contains("number=\"2\""));
        // Software updated
        assert!(result.contains("software=\"pcb\""));
        // Origination preserved
        assert!(result.contains("origination=\"2025-10-23T16:30:12\""));

        // Original FileRevision preserved
        assert!(result.contains("fileRevisionId=\"1\""));
        assert!(result.contains("Initial export"));
        assert!(result.contains("KiCad"));

        // A subsequent edit is recorded as ChangeRec; HistoryRecord allows
        // only one FileRevision.
        assert_eq!(result.matches("<FileRevision").count(), 1);
        assert!(result.contains("<ChangeRec"));
        assert!(result.contains("application=\"pcb\""));
        assert!(result.contains("change=\"BOM alternatives added\""));
    }

    #[test]
    fn history_number_counts_up_its_last_component() {
        for (number, next) in [
            ("1", "2"),
            ("9", "10"),
            ("1.0", "1.1"),
            ("1.09", "1.10"),
            ("1.0.3", "1.0.4"),
        ] {
            assert_eq!(next_history_number(number).unwrap(), next);
        }
        for number in ["", "1.", ".5", "1e3", "v2", "-1"] {
            assert!(next_history_number(number).is_err(), "{number}");
        }

        // A dotted number stays one the typed parser reads back.
        let original = r#"<?xml version="1.0"?>
<IPC-2581>
  <HistoryRecord number="1.0" origination="2025-10-23T16:30:12" software="KiCad EDA" lastChange="2025-10-23T16:30:12">
    <FileRevision fileRevisionId="1" comment="Initial export" label=""/>
  </HistoryRecord>
</IPC-2581>"#;
        let result = append_file_revision(original, "edit").unwrap();
        assert!(
            result.contains(r#"<HistoryRecord number="1.1""#),
            "{result}"
        );
    }

    #[test]
    fn test_existing_change_records_preserved() {
        let original = r#"<?xml version="1.0"?>
<IPC-2581>
  <HistoryRecord number="3" origination="2025-10-23T16:30:12" software="pcb" lastChange="2025-11-17T20:00:00">
    <FileRevision fileRevisionId="1" comment="Initial" label="">
      <SoftwarePackage name="KiCad" revision="9.0.5" vendor="KiCad EDA"/>
    </FileRevision>
    <ChangeRec datetime="2025-11-01T20:00:00Z" personRef="pcb" application="pcb" change="First edit"/>
    <ChangeRec datetime="2025-11-10T20:00:00Z" personRef="pcb" application="pcb" change="Second edit"/>
  </HistoryRecord>
</IPC-2581>"#;

        let result = append_file_revision(original, "Third edit").unwrap();

        // Number incremented from 3 to 4
        assert!(result.contains("number=\"4\""));

        // The original revision and both existing changes are preserved.
        assert_eq!(result.matches("<FileRevision").count(), 1);
        assert!(result.contains("fileRevisionId=\"1\""));
        assert!(result.contains("Initial"));
        assert!(result.contains("First edit"));
        assert!(result.contains("Second edit"));

        // New edit appended as a third ChangeRec.
        assert_eq!(result.matches("<ChangeRec").count(), 3);
        assert!(result.contains("change=\"Third edit\""));
    }

    #[test]
    fn test_migrates_legacy_file_revisions() {
        let original = r#"<?xml version="1.0"?>
<IPC-2581>
  <Content roleRef="Owner"/>
  <HistoryRecord number="3" origination="2025-10-23T16:30:12Z" software="pcb" lastChange="2025-11-17T20:00:00Z">
    <FileRevision fileRevisionId="1" comment="Initial" label="">
      <SoftwarePackage name="KiCad" revision="9.0.5" vendor="KiCad EDA"/>
    </FileRevision>
    <FileRevision fileRevisionId="2" comment="First edit" label="">
      <SoftwarePackage name="pcb" revision="0.2.25" vendor="Diode"/>
    </FileRevision>
    <FileRevision fileRevisionId="3" comment="Second edit" label="">
      <SoftwarePackage name="pcb" revision="0.2.26" vendor="Diode"/>
    </FileRevision>
  </HistoryRecord>
  <Ecad/>
</IPC-2581>"#;

        let result = append_file_revision(original, "Third edit").unwrap();

        assert_eq!(result.matches("<FileRevision").count(), 1);
        assert_eq!(result.matches("<ChangeRec").count(), 3);
        assert!(!result.contains("fileRevisionId=\"2\""));
        assert!(!result.contains("fileRevisionId=\"3\""));
        assert!(result.contains("datetime=\"2025-11-17T20:00:00Z\""));
        assert!(result.contains("application=\"pcb\" change=\"First edit\""));
        assert!(result.contains("application=\"pcb\" change=\"Second edit\""));
        assert!(result.contains("change=\"Third edit\""));
        assert!(result.contains("<Person name=\"pcb\""));
    }

    #[test]
    fn test_creates_history_record_when_missing() {
        let original = r#"<?xml version="1.0"?>
<IPC-2581>
  <Content/>
  <Ecad/>
</IPC-2581>"#;

        let result = append_file_revision(original, "Created board array").unwrap();

        assert!(result.contains("<HistoryRecord number=\"1\""));
        assert!(result.contains("software=\"pcb\""));
        assert!(result.contains("fileRevisionId=\"1\""));
        assert!(result.contains("Created board array"));
        assert!(result.contains("vendor=\"Diode\""));

        let content_idx = result.find("<Content").unwrap();
        let history_idx = result.find("<HistoryRecord").unwrap();
        let ecad_idx = result.find("<Ecad").unwrap();
        assert!(content_idx < history_idx);
        assert!(history_idx < ecad_idx);
    }

    #[test]
    fn test_expands_empty_history_record() {
        let original = r#"<?xml version="1.0"?>
<IPC-2581>
  <Content/>
  <HistoryRecord number="1" origination="2025-10-23T16:30:12" software="KiCad EDA" lastChange="2025-10-23T16:30:12"/>
  <Ecad/>
</IPC-2581>"#;

        let result = append_file_revision(original, "Created board array").unwrap();

        assert!(result.contains("<HistoryRecord number=\"1\""));
        assert!(result.contains("fileRevisionId=\"1\""));
        assert!(result.contains("Created board array"));
    }

    #[test]
    fn untouched_sections_stay_byte_identical() {
        let original = r#"<?xml version="1.0"?>
<IPC-2581>
  <Content roleRef="Owner">
    <FunctionMode  mode="FABRICATION" />
  </Content>
  <HistoryRecord number="1" origination="2025-10-23T16:30:12">
    <FileRevision fileRevisionId="1" comment="Initial" label=""/>
  </HistoryRecord>
  <Ecad  units="MILLIMETER"/>
</IPC-2581>"#;

        let result = append_file_revision(original, "edit").unwrap();

        // Quirky-but-valid formatting outside the HistoryRecord is preserved.
        assert!(result.contains("<FunctionMode  mode=\"FABRICATION\" />"));
        assert!(result.contains("<Ecad  units=\"MILLIMETER\"/>"));
        assert!(
            result.contains("<FileRevision fileRevisionId=\"1\" comment=\"Initial\" label=\"\"/>")
        );
        assert!(result.contains("number=\"2\""));
    }
}
