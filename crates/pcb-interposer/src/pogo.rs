//! The pogo-pin footprint, stamped from a vendored `.kicad_mod` template.
//!
//! The pogo pin is a real, purchasable part — Mill-Max
//! 806-22-001-30-0xx191 — so its footprint comes from the part's KiCad
//! footprint file rather than this crate's generated primitives: the
//! recommended Ø2.08 mm land, the Ø3 mm courtyard that doubles as the
//! minimum ICT test-point pitch (the pick-and-place cap is Ø2.79), and
//! the embedded STEP model. Changing the part is a file replacement.
//!
//! Stamping keeps the template text verbatim — embedded binary blocks
//! round-trip untouched — and rewrites only the instance fields: library
//! id, position, reference, the pad nets, and deterministic UUIDs.

use anyhow::{Context, Result, bail};

/// The vendored template, compiled in.
pub(crate) const TEMPLATE: &str = include_str!("../footprints/806-22-001-30-0xx191.kicad_mod");
const LIB_NICKNAME: &str = "Interposer";
/// The vendored footprint's courtyard radius: the cap is wider than the
/// solder land, so the courtyard governs interference.
pub const COURTYARD_RADIUS_MM: f64 = 1.5;
/// The part's solder land.
pub const LAND_DIA_MM: f64 = 2.08;
/// The plunger tip's free height above the board, and its full stroke
/// (Mill-Max 806-22-001-30-012191 data sheet).
pub const FREE_HEIGHT_MM: f64 = 6.48;
pub const STROKE_MM: f64 = 1.40;

/// A parsed-and-validated stamping template.
pub struct PogoTemplate {
    /// Text after the file-only header lines, starting at `(layer`.
    body: String,
    /// In-board footprint header, `(footprint "Interposer:Name"`.
    header: String,
}

impl PogoTemplate {
    /// Load and validate the vendored template.
    pub fn load() -> Result<Self> {
        Self::from_source(TEMPLATE)
    }

    fn from_source(source: &str) -> Result<Self> {
        let mut lines = source.lines();
        let first = lines.next().context("empty footprint template")?;
        let name = first
            .strip_prefix("(footprint \"")
            .and_then(|rest| rest.strip_suffix('"'))
            .with_context(|| format!("template must open with (footprint \"name\"): {first}"))?;
        // Drop the standalone-file header (version/generator*) — a board
        // instance carries the document's header instead.
        let body: String = source
            .lines()
            .skip(1)
            .filter(|line| {
                let t = line.trim_start();
                !(t.starts_with("(version ") || t.starts_with("(generator"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        for anchor in ["(property \"Reference\" \"REF**\"", "(pad "] {
            if !body.contains(anchor) {
                bail!("footprint template is missing the {anchor:?} anchor");
            }
        }
        // Every pad must carry a layers list — that is where stamping
        // injects the net, whatever the layer set is.
        for (index, pad) in body.split("(pad ").skip(1).enumerate() {
            if !pad.contains("(layers ") {
                bail!("footprint template pad {index} has no (layers …) list");
            }
        }
        // An assembly BOM keys a line on the value, so the instance's
        // value is the exact part number when the template names one,
        // not the footprint's family name.
        let property = |body: &str, key: &str| -> Option<(usize, usize, String)> {
            let open = format!("(property \"{key}\" \"");
            let start = body.find(&open)? + open.len();
            let len = body[start..].find('"')?;
            Some((start, len, body[start..start + len].to_string()))
        };
        let mut body = body;
        if let (Some((start, len, _)), Some((_, _, mpn))) =
            (property(&body, "Value"), property(&body, "Mpn"))
            && !mpn.is_empty()
        {
            body.replace_range(start..start + len, &mpn);
        }
        Ok(Self {
            body,
            header: format!("(footprint \"{LIB_NICKNAME}:{name}\""),
        })
    }

    /// Stamp one board instance: position, reference, every pad bound to
    /// `net`, and fresh deterministic UUIDs drawn from `uuids`.
    pub fn stamp(
        &self,
        at: [f64; 2],
        reference: &str,
        net: (u32, String),
        uuids: &mut pcb_ir::dialects::kicad::UuidGen,
    ) -> String {
        let mut out = String::with_capacity(self.body.len() + 256);
        out.push_str(&self.header);
        out.push('\n');
        out.push_str(&format!("\t(uuid \"{}\")\n", uuids.next_uuid()));
        out.push_str(&format!("\t(at {} {})\n", fmt(at[0]), fmt(at[1])));
        let body = self.body.replace(
            "(property \"Reference\" \"REF**\"",
            &format!("(property \"Reference\" \"{reference}\""),
        );
        // Bind every pad, whatever its layer set: KiCad wants the net
        // right after the layers list.
        let mut bound = String::with_capacity(body.len() + 64);
        let mut pieces = body.split("(pad ");
        bound.push_str(pieces.next().unwrap_or_default());
        for piece in pieces {
            bound.push_str("(pad ");
            let layers = piece
                .find("(layers ")
                .expect("validated: every pad has layers");
            let close = layers + piece[layers..].find(')').expect("layers list closes");
            bound.push_str(&piece[..=close]);
            bound.push_str(&format!(
                "\n\t\t(net {})",
                pcb_ir::dialects::kicad::quote(&net.1)
            ));
            bound.push_str(&piece[close + 1..]);
        }
        let body = bound;
        // Fresh instance UUIDs.
        for (index, piece) in body.split("(uuid \"").enumerate() {
            if index == 0 {
                out.push_str(piece);
                continue;
            }
            let rest = piece.split_once('"').map(|(_, rest)| rest).unwrap_or("");
            out.push_str("(uuid \"");
            out.push_str(&uuids.next_uuid());
            out.push('"');
            out.push_str(rest);
        }
        out
    }
}

fn fmt(value: f64) -> String {
    let formatted = format!("{value:.4}");
    formatted
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pcb_ir::dialects::kicad::UuidGen;

    #[test]
    fn stamps_a_bound_instance() {
        let template = PogoTemplate::load().expect("vendored template is valid");
        let mut uuids = UuidGen::new();
        let text = template.stamp([12.5, 30.0], "P7", (3, "B0.TP_X.TP".into()), &mut uuids);

        assert!(text.starts_with("(footprint \"Interposer:806-22-001-30-0xx191\"\n"));
        assert!(text.contains("(at 12.5 30)"));
        assert!(text.contains("(property \"Reference\" \"P7\""));
        assert!(text.contains("(property \"Value\" \"806-22-001-30-012191\""));
        assert!(text.contains("(net \"B0.TP_X.TP\")"));
        // File-only header lines are stripped; the embedded STEP model
        // rides along verbatim.
        assert!(!text.contains("(version"));
        assert!(!text.contains("(generator"));
        assert!(text.contains("kicad-embed://806-22-001-30-0xx191.step"));
        assert!(text.contains("(checksum \"4F7DDC79DE4608C2E5D4EC110543877B\")"));

        // A template with a different pad layer set still binds its nets.
        let alt = PogoTemplate::from_source(
            "(footprint \"Alt\"\n\t(layer \"F.Cu\")\n\t(property \"Reference\" \"REF**\"\n\t\t(at 0 0 0)\n\t\t(layer \"F.SilkS\")\n\t\t(uuid \"x\")\n\t\t(effects (font (size 1 1) (thickness 0.15)))\n\t)\n\t(pad \"1\" thru_hole circle\n\t\t(at 0 0)\n\t\t(size 1.5 1.5)\n\t\t(drill 0.9)\n\t\t(layers \"*.Cu\" \"*.Mask\" \"F.Paste\")\n\t\t(uuid \"y\")\n\t)\n)",
        )
        .expect("alt template validates");
        let alt_text = alt.stamp([0.0, 0.0], "P1", (5, "N".into()), &mut UuidGen::new());
        assert!(alt_text.contains("(layers \"*.Cu\" \"*.Mask\" \"F.Paste\")\n\t\t(net \"N\")"));

        // A pad without a layers list is rejected at load.
        assert!(
            PogoTemplate::from_source(
                "(footprint \"Bad\"\n\t(property \"Reference\" \"REF**\"\n\t)\n\t(pad \"1\" smd circle\n\t\t(at 0 0)\n\t)\n)"
            )
            .is_err()
        );

        // Deterministic given the same generator state.
        let again = template.stamp(
            [12.5, 30.0],
            "P7",
            (3, "B0.TP_X.TP".into()),
            &mut UuidGen::new(),
        );
        let first = template.stamp(
            [12.5, 30.0],
            "P7",
            (3, "B0.TP_X.TP".into()),
            &mut UuidGen::new(),
        );
        assert_eq!(again, first);
    }
}
