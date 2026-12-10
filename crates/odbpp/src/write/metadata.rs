//! Product model metadata (`misc/metadata.xml`) and user attribute
//! declarations (`misc/userattr`).

use std::fmt::Write as _;

/// One `<node>` in `misc/metadata.xml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataNode {
    pub name: &'static str,
    pub display: &'static str,
    pub value: String,
    /// Unit name such as `"MM"` for float distance nodes.
    pub units: Option<&'static str>,
}

/// Per-step metadata sections in `misc/metadata.xml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StepMetadata {
    pub step: String,
    pub header: Vec<MetadataNode>,
    pub manufacturing: Vec<MetadataNode>,
    pub assembly: Vec<MetadataNode>,
}

impl StepMetadata {
    pub fn is_empty(&self) -> bool {
        self.header.is_empty() && self.manufacturing.is_empty() && self.assembly.is_empty()
    }
}

/// Board- and step-level fabrication metadata for `misc/metadata.xml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Metadata {
    pub header: Vec<MetadataNode>,
    pub requirements: Vec<MetadataNode>,
    pub steps: Vec<StepMetadata>,
}

impl Metadata {
    pub fn is_empty(&self) -> bool {
        self.header.is_empty()
            && self.requirements.is_empty()
            && self.steps.iter().all(StepMetadata::is_empty)
    }

    /// The XML, naming each step by `step_name` as the matrix does.
    pub(super) fn to_xml(&self, step_name: impl Fn(&str) -> String) -> String {
        let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<metadata>\n");
        write_section(
            &mut out,
            "  ",
            "Header",
            "General Information",
            &self.header,
        );
        write_section(
            &mut out,
            "  ",
            "Requirements",
            "Board Requirements",
            &self.requirements,
        );
        let non_empty_steps: Vec<_> = self.steps.iter().filter(|s| !s.is_empty()).collect();
        if !non_empty_steps.is_empty() {
            out.push_str("  <Steps description=\"Steps\">\n");
            for step in non_empty_steps {
                let _ = writeln!(
                    out,
                    "    <Step name=\"{}\">",
                    xml_escape(&step_name(&step.step))
                );
                write_section(
                    &mut out,
                    "      ",
                    "Header",
                    "General Information",
                    &step.header,
                );
                write_section(
                    &mut out,
                    "      ",
                    "Manufacturing",
                    "Manufacturing Process",
                    &step.manufacturing,
                );
                write_section(&mut out, "      ", "Assembly", "Assembly", &step.assembly);
                out.push_str("    </Step>\n");
            }
            out.push_str("  </Steps>\n");
        }
        out.push_str("</metadata>\n");
        out
    }
}

fn write_section(
    out: &mut String,
    indent: &str,
    tag: &str,
    description: &str,
    nodes: &[MetadataNode],
) {
    if nodes.is_empty() {
        return;
    }
    let _ = writeln!(out, "{indent}<{tag} description=\"{description}\">");
    for node in nodes {
        let _ = write!(
            out,
            "{indent}  <node name=\"{}\" display=\"{}\" value=\"{}\"",
            xml_escape(node.name),
            xml_escape(node.display),
            xml_escape(&node.value)
        );
        if let Some(units) = node.units {
            let _ = write!(out, " units=\"{}\"", xml_escape(units));
        }
        out.push_str("/>\n");
    }
    let _ = writeln!(out, "{indent}</{tag}>");
}

fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// A BOOLEAN user-defined attribute declaration in `misc/userattr`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserAttr {
    pub name: String,
    pub entity: &'static str,
    pub prompt: String,
}

pub(super) fn userattr_text(attrs: &[UserAttr]) -> String {
    let mut out = String::from("UNITS=MM\n");
    for attr in attrs {
        let _ = write!(
            out,
            "BOOLEAN {{\nNAME={}\nENTITY={}\nDEF=NO\nPROMPT={}\nGROUP=Fabrication\n}}\n",
            attr.name, attr.entity, attr.prompt
        );
    }
    out
}
