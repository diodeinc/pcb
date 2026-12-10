//! Product model metadata (`misc/metadata.xml`), user attribute
//! declarations (`misc/userattr`) and step impedance (`impedance.xml`).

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

/// One `impedance.xml` descriptor: the impedance the traces tagged
/// `.imp_constraint_id=id` on a layer must meet. Lengths are millimeters.
#[derive(Debug, Clone, PartialEq)]
pub struct Impedance {
    pub id: u32,
    pub layer: String,
    pub ohms: f64,
    pub tol_plus: Option<f64>,
    pub tol_minus: Option<f64>,
    /// The tolerances are percent of `ohms`, not ohms.
    pub tol_percent: bool,
    pub trace_width: Option<f64>,
    pub spacing: Option<f64>,
}

/// The step's `impedance.xml`, naming each layer by `layer_name`.
pub(super) fn impedance_xml(rows: &[Impedance], layer_name: impl Fn(&str) -> String) -> String {
    let max = rows.iter().map(|row| row.id).max().unwrap_or(0);
    let mut out = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Impedances Version=\"8.1\" MaxImpIdValUsed=\"{max}\">\n"
    );
    for row in rows {
        let _ = write!(
            out,
            "  <Descriptor Id=\"{}\" TraceLayerName=\"{}\">\n    <RequiredImpedance ValOhms=\"{}\"",
            row.id,
            xml_escape(&layer_name(&row.layer)),
            row.ohms
        );
        for (name, value) in [("PlusVal", row.tol_plus), ("MinusVal", row.tol_minus)] {
            if let Some(value) = value {
                let _ = write!(out, " {name}=\"{value}\"");
            }
        }
        let _ = writeln!(out, " ValPercent=\"{}\"/>", row.tol_percent);
        for (name, value) in [
            ("OriginalTraceWidth", row.trace_width),
            ("OriginalSpacing", row.spacing),
        ] {
            if let Some(value) = value {
                let _ = writeln!(
                    out,
                    "    <{name} Val=\"{}\" Units=\"MM\"/>",
                    super::mm(value)
                );
            }
        }
        out.push_str("  </Descriptor>\n");
    }
    out.push_str("</Impedances>\n");
    out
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
