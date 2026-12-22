//! What a panel's ICT test points get wrong for a fixture bed.
//!
//! Building an interposer finds every constraint the bed and the fixture
//! put on a board's test points: the footprint and role of each, the
//! pitch a spring pin needs, the face they are on, the bed's dowels and
//! screws, the panel's own tooling and fiducials, the lands the bed has
//! for each role, and the tooling holes the fixture locates the panel on.
//! Each one a panel breaks is a [`Finding`]. The generator prints them as
//! it builds; [`crate::check()`] builds nothing and returns them, for
//! whoever places test points, panelizes a board or reviews one.
//!
//! A finding the generator cannot build past is its error too
//! ([`Refused`]), so the two never say different things.

use std::fmt;

/// Which constraint a finding is about. The names are what other tools
/// match on: add to them, never rename one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Code {
    /// A test point with an `ict` role on another footprint than the
    /// TestPoint ICT variant.
    Footprint,
    /// An `ict` role no bed knows.
    Role,
    /// Test points the export lists as one BOM item, under one role.
    Merged,
    /// Two probed test points closer than a spring pin's pitch.
    Pitch,
    /// Test points on both faces of the board.
    Faces,
    /// A spring pin over one of the bed's dowels or screws.
    BedKeepout,
    /// A spring pin over a tooling hole or fiducial of the interposer, or
    /// off the bed: its board goes untested.
    Obstructed,
    /// A test point of a tested board with no land of its role left.
    NoLand,
    /// Boards one press of the fixture does not test.
    Untested,
    /// The fixture around the interposer: its locating pins and the room
    /// under the DUT.
    Fixture,
    /// Anything else the generator refuses to build.
    Unbuildable,
}

impl Code {
    pub const ALL: [Self; 11] = [
        Self::Footprint,
        Self::Role,
        Self::Merged,
        Self::Pitch,
        Self::Faces,
        Self::BedKeepout,
        Self::Obstructed,
        Self::NoLand,
        Self::Untested,
        Self::Fixture,
        Self::Unbuildable,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Footprint => "ict.footprint",
            Self::Role => "ict.role",
            Self::Merged => "ict.merged",
            Self::Pitch => "ict.pitch",
            Self::Faces => "ict.faces",
            Self::BedKeepout => "ict.bed_keepout",
            Self::Obstructed => "ict.obstructed",
            Self::NoLand => "ict.no_land",
            Self::Untested => "ict.untested",
            Self::Fixture => "fixture",
            Self::Unbuildable => "unbuildable",
        }
    }
}

impl std::str::FromStr for Code {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|code| code.as_str() == name)
            .ok_or_else(|| {
                let known: Vec<&str> = Self::ALL.iter().map(|code| code.as_str()).collect();
                format!("expected one of {}", known.join(", "))
            })
    }
}

/// Whether a finding fails the check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// It does: every finding, as the check makes them.
    Error,
    /// It is reported and does not: a finding somebody chose to pass
    /// ([`Report::demote`]).
    Warning,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
        }
    }
}

/// One constraint a panel breaks.
#[derive(Debug, Clone, PartialEq)]
pub struct Finding {
    pub code: Code,
    pub severity: Severity,
    pub message: String,
    /// The test points it names, by designator.
    pub refdes: Vec<String>,
    /// The board instance it is on, when it is on one.
    pub board: Option<u32>,
}

impl Finding {
    pub(crate) fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            code,
            severity: Severity::Error,
            message: message.into(),
            refdes: Vec::new(),
            board: None,
        }
    }

    pub(crate) fn on(mut self, refdes: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.refdes = refdes.into_iter().map(Into::into).collect();
        self
    }

    pub(crate) fn board(mut self, board: u32) -> Self {
        self.board = Some(board);
        self
    }
}

/// Findings the generator cannot build past, as its error: each
/// finding's message, under `summary` when several share one.
#[derive(Debug)]
pub(crate) struct Refused {
    pub summary: Option<String>,
    pub findings: Vec<Finding>,
}

impl Refused {
    pub(crate) fn one(finding: Finding) -> Self {
        Self {
            summary: None,
            findings: vec![finding],
        }
    }
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let messages = self.findings.iter().map(|finding| finding.message.as_str());
        match &self.summary {
            Some(summary) => {
                f.write_str(summary)?;
                messages.into_iter().try_for_each(|m| write!(f, "\n  {m}"))
            }
            None => f.write_str(&messages.collect::<Vec<_>>().join("\n")),
        }
    }
}

impl std::error::Error for Refused {}

/// What [`crate::check()`] found.
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub findings: Vec<Finding>,
    /// What the fixture would test, when a plan could be made at all.
    pub tested: Option<Tested>,
}

/// What one press of the fixture tests.
#[derive(Debug, Clone, PartialEq)]
pub struct Tested {
    /// The face of the boards the spring pins reach.
    pub probed_face: &'static str,
    pub boards_total: u32,
    /// The board instances tested, in the order the layout places them.
    pub boards: Vec<u32>,
    /// Spring pins on the interposer.
    pub contacts: usize,
}

impl Report {
    /// Whether no finding fails the check.
    pub fn passed(&self) -> bool {
        self.count(Severity::Error) == 0
    }

    /// How many findings are of `severity`.
    pub fn count(&self, severity: Severity) -> usize {
        let of = |finding: &&Finding| finding.severity == severity;
        self.findings.iter().filter(of).count()
    }

    /// Make every finding of `codes` a warning, which is reported and
    /// does not fail the check. The fixture is no better for it: what the
    /// finding says is still so, and a build still warns of it or stops
    /// at it.
    pub fn demote(&mut self, codes: &[Code]) {
        for finding in &mut self.findings {
            if codes.contains(&finding.code) {
                finding.severity = Severity::Warning;
            }
        }
    }

    pub fn to_json(&self) -> String {
        let findings: Vec<serde_json::Value> = self
            .findings
            .iter()
            .map(|finding| {
                serde_json::json!({
                    "code": finding.code.as_str(),
                    "severity": finding.severity.as_str(),
                    "message": finding.message,
                    "refdes": finding.refdes,
                    "board": finding.board,
                })
            })
            .collect();
        let tested = self.tested.as_ref().map(|tested| {
            serde_json::json!({
                "probed_face": tested.probed_face,
                "boards_total": tested.boards_total,
                "boards_tested": tested.boards,
                "contacts": tested.contacts,
            })
        });
        let report = serde_json::json!({
            "schema_version": 1,
            "verdict": if self.passed() { "pass" } else { "fail" },
            "tested": tested,
            "findings": findings,
        });
        serde_json::to_string_pretty(&report).expect("a report serializes") + "\n"
    }

    /// One line per finding, then what the fixture would test.
    pub fn to_text(&self) -> String {
        let mut text = String::new();
        for finding in &self.findings {
            text.push_str(&format!(
                "{}: {}: {}\n",
                finding.severity.as_str(),
                finding.code.as_str(),
                finding.message
            ));
        }
        if let Some(tested) = &self.tested {
            text.push_str(&format!(
                "{} of {} boards tested on the {} face, {} spring pins\n",
                tested.boards.len(),
                tested.boards_total,
                tested.probed_face,
                tested.contacts,
            ));
        }
        let counted = |n: usize, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
        text.push_str(
            &match (self.count(Severity::Error), self.count(Severity::Warning)) {
                (0, 0) => "no findings\n".to_string(),
                (errors, 0) => counted(errors, "error") + "\n",
                (errors, warnings) => {
                    format!(
                        "{}, {}\n",
                        counted(errors, "error"),
                        counted(warnings, "warning")
                    )
                }
            },
        );
        text
    }
}
