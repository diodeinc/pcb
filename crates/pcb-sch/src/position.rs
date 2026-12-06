use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::natural_string::NaturalString;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MirrorAxis {
    X,
    Y,
}

impl MirrorAxis {
    pub fn as_comment_value(self) -> &'static str {
        match self {
            MirrorAxis::X => "x",
            MirrorAxis::Y => "y",
        }
    }

    pub fn from_comment_value(value: &str) -> Option<Self> {
        match value {
            "x" => Some(MirrorAxis::X),
            "y" => Some(MirrorAxis::Y),
            _ => None,
        }
    }
}

impl std::fmt::Display for MirrorAxis {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_comment_value())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Position {
    pub x: f64,
    pub y: f64,
    #[serde(default)]
    pub rotation: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror: Option<MirrorAxis>,
}

fn parse_position_comment(trimmed: &str) -> Option<(String, Position)> {
    let remainder = trimmed.strip_prefix("# pcb:sch ")?;
    let mut parts = remainder.split_whitespace();

    let element_id = parts.next()?.to_string();
    let x = parts.next()?.strip_prefix("x=")?.parse::<f64>().ok()?;
    let y = parts.next()?.strip_prefix("y=")?.parse::<f64>().ok()?;
    let rotation = parts.next()?.strip_prefix("rot=")?.parse::<f64>().ok()?;

    let mirror = match parts.next() {
        Some(token) => {
            let value = token.strip_prefix("mirror=")?;
            Some(MirrorAxis::from_comment_value(value)?)
        }
        None => None,
    };

    // No trailing tokens allowed.
    if parts.next().is_some() {
        return None;
    }

    Some((
        element_id,
        Position {
            x,
            y,
            rotation,
            mirror,
        },
    ))
}

pub fn parse_position_comments(content: &str) -> BTreeMap<NaturalString, Position> {
    let mut positions = BTreeMap::new();

    for line in content.rsplit_terminator('\n') {
        match line.trim() {
            "" => {}
            trimmed if trimmed.starts_with("# pcb:sch ") => {
                if let Some((element_id, position)) = parse_position_comment(trimmed) {
                    positions.insert(NaturalString::from(element_id), position);
                } else {
                    log::warn!("Malformed pcb:sch comment: {}", line.trim());
                }
            }
            _ => break,
        }
    }

    positions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_position_comments() {
        let content = r#"
load("@stdlib/interfaces.zen", "Power")

# pcb:sch AD7171 x=241.3000 y=203.2000 rot=0
# pcb:sch C_BULK.C x=558.8000 y=88.9000 rot=0
# pcb:sch R_PULLUP.R x=723.9000 y=88.9000 rot=180
"#;

        let positions = parse_position_comments(content);

        assert_eq!(positions.len(), 3);
        assert_eq!(positions["AD7171"].x, 241.3000);
        assert_eq!(positions["AD7171"].y, 203.2000);
        assert_eq!(positions["AD7171"].rotation, 0.0);

        assert_eq!(positions["R_PULLUP.R"].rotation, 180.0);
    }

    #[test]
    fn test_parse_element_ids_with_spaces_ignored() {
        let content = r#"
# pcb:sch CAN_TERM_SW.Can Termination Switch.JS202011SCQN.JS202011SCQN x=123.4 y=567.8 rot=90
# pcb:sch NORMAL_ELEMENT x=100.0 y=200.0 rot=0
# pcb:sch Another Element With Spaces x=300.0 y=400.0 rot=180
"#;

        let positions = parse_position_comments(content);

        assert_eq!(positions.len(), 1);
        assert_eq!(positions["NORMAL_ELEMENT"].x, 100.0);
        assert!(
            !positions.contains_key("CAN_TERM_SW.Can Termination Switch.JS202011SCQN.JS202011SCQN")
        );
        assert!(!positions.contains_key("Another Element With Spaces"));
    }

    #[test]
    fn test_parse_element_ids_with_unit_suffix() {
        let content = r#"
# pcb:sch J15.2309413-1@U1 x=558.8000 y=1358.9000 rot=0
# pcb:sch J15.2309413-1@U2 x=2768.6000 y=381.0000 rot=0
"#;

        let positions = parse_position_comments(content);

        assert_eq!(positions.len(), 2);
        assert_eq!(positions["J15.2309413-1@U1"].x, 558.8);
        assert_eq!(positions["J15.2309413-1@U2"].y, 381.0);
    }

    #[test]
    fn test_malformed_lines_ignored() {
        let content = r#"load("@stdlib/interfaces.zen", "Power")

# Malformed position comments at end
# pcb:sch CAN_TERM_SW.Can Termination Switch.JS202011SCQN x=123.0 y=456.0 rot=90
# pcb:sch MISSING_ROTATION x=300.0 y=400.0
# pcb:sch INVALID_NUMBER x=not_a_number y=500.0 rot=0"#;

        assert!(parse_position_comments(content).is_empty());
    }

    #[test]
    fn test_backward_parsing_stops_at_non_position() {
        let content = r#"load("@stdlib/interfaces.zen", "Power")

# This is a regular comment
# pcb:sch VALID_B x=300.0 y=400.0 rot=0
# pcb:sch VALID_C x=500.0 y=600.0 rot=0"#;

        let positions = parse_position_comments(content);

        assert_eq!(positions.len(), 2);
        assert!(positions.contains_key("VALID_B"));
        assert!(positions.contains_key("VALID_C"));
    }

    #[test]
    fn test_interleaved_pcb_sch_comments() {
        let content = r#"load("@stdlib/interfaces.zen", "Power")

# Early position comment (should be ignored by backward parsing)
# pcb:sch EARLY_ELEMENT x=100.0 y=200.0 rot=0

Resistor = Module("@stdlib/generics/Resistor.zen")

# Position comment in the middle (should be ignored)
# pcb:sch MIDDLE_ELEMENT x=300.0 y=400.0 rot=90

Resistor("R1", "10kOhm", "0603", P1=vcc.NET, P2=gnd.NET)

# Final position block (only these should be parsed)
# pcb:sch FINAL_A x=500.0 y=600.0 rot=180
# pcb:sch FINAL_B x=700.0 y=800.0 rot=270"#;

        let positions = parse_position_comments(content);

        assert_eq!(positions.len(), 2);
        assert!(!positions.contains_key("EARLY_ELEMENT"));
        assert!(!positions.contains_key("MIDDLE_ELEMENT"));
        assert!(positions.contains_key("FINAL_A"));
        assert!(positions.contains_key("FINAL_B"));
    }

    #[test]
    fn test_file_with_only_positions() {
        let content = r#"# pcb:sch A x=100.0 y=200.0 rot=0
# pcb:sch B x=300.0 y=400.0 rot=90"#;

        let positions = parse_position_comments(content);

        assert_eq!(positions.len(), 2);
        assert!(positions.contains_key("A"));
        assert!(positions.contains_key("B"));
    }

    #[test]
    fn test_file_with_no_positions() {
        let content = r#"load("@stdlib/interfaces.zen", "Power")

Resistor = Module("@stdlib/generics/Resistor.zen")"#;

        assert!(parse_position_comments(content).is_empty());
    }

    #[test]
    fn test_negative_and_decimal_coordinates() {
        let content = r#"# pcb:sch NEG_COORDS x=-123.4567 y=-987.6543 rot=0
# pcb:sch DECIMAL_ROT x=100.0 y=200.0 rot=45.5"#;

        let positions = parse_position_comments(content);

        assert_eq!(positions.len(), 2);
        assert_eq!(positions["NEG_COORDS"].x, -123.4567);
        assert_eq!(positions["NEG_COORDS"].y, -987.6543);
        assert_eq!(positions["DECIMAL_ROT"].rotation, 45.5);
    }

    #[test]
    fn test_parse_with_mirror() {
        let content = r#"# pcb:sch MIRROR_X x=100.0 y=200.0 rot=90 mirror=x
# pcb:sch MIRROR_Y x=300.0 y=400.0 rot=180 mirror=y
# pcb:sch NO_MIRROR x=500.0 y=600.0 rot=270"#;

        let positions = parse_position_comments(content);

        assert_eq!(positions.len(), 3);
        assert_eq!(positions["MIRROR_X"].mirror, Some(MirrorAxis::X));
        assert_eq!(positions["MIRROR_Y"].mirror, Some(MirrorAxis::Y));
        assert_eq!(positions["NO_MIRROR"].mirror, None);
    }

    #[test]
    fn test_malformed_mirror_ignored() {
        let content = r#"# pcb:sch BAD_MIRROR x=10.0 y=20.0 rot=0 mirror=z"#;
        assert!(parse_position_comments(content).is_empty());
    }

    #[test]
    fn test_whitespace_variations() {
        let content = r#"   # pcb:sch INDENTED x=100.0 y=200.0 rot=0   
		# pcb:sch TABS x=300.0 y=400.0 rot=90
#pcb:sch NO_SPACE x=500.0 y=600.0 rot=180"#;

        // Backward parsing stops early due to malformed final line without space after '#'
        assert!(parse_position_comments(content).is_empty());
    }

    #[test]
    fn test_only_whitespace_at_end() {
        let content = r#"load("@stdlib/interfaces.zen", "Power")

# pcb:sch ELEMENT x=100.0 y=200.0 rot=0



"#;

        let positions = parse_position_comments(content);

        assert_eq!(positions.len(), 1);
        assert!(positions.contains_key("ELEMENT"));
    }

    #[test]
    fn test_multiple_blank_lines_and_mixed_whitespace() {
        let content = "load(\"test\")\n\n\n# pcb:sch A x=1.0 y=2.0 rot=0\n\n# pcb:sch B x=3.0 y=4.0 rot=90\n\n\n";

        let positions = parse_position_comments(content);

        assert_eq!(positions.len(), 2);
        assert!(positions.contains_key("A"));
        assert!(positions.contains_key("B"));
    }
}
