//! Standard symbol names (ODB++Design 8.1, Appendix A).

use crate::text;

#[derive(Clone, Copy)]
enum Check {
    None,
    /// `p[1] < p[0]` (inner < outer diameter/size).
    InnerLtOuter,
    /// `2 * p[2] < min(p[0], p[1])` (rectangle/oval donut line width).
    LineWidth2,
    /// `2 * p[5] < min(p[0], p[1])` (rectangle/oval/oblong thermal line width).
    LineWidth5,
    /// `2 * p[2] <= min(p[0], p[1])` (octagon corner size).
    OctCorner,
    /// Index of the dimension shortened by the two hexagon corners.
    HexCorner(usize),
}

/// Standard symbol prefixes with minimum parameter count, per-slot format
/// codes, and geometric invariant. Longer prefixes come first so `donut_rc`
/// wins over `donut_r`, `oblong_ths` over `o_ths`, etc.
///
/// Slot codes: `p` >0, `n` >=0, `i` uint, `I` uint>=1, `a` angle [0,360),
/// `s` `r|s`, `S` `[r|s][rad]`, `h` `p|n|v`, `r` `r<rad>`, `c` `[r|c]<rad>`,
/// `k` ascending corner digits `1..4`, `A`/`O` optional `ra`/`ro` prefix.
const STANDARD: &[(&str, usize, &str, Check)] = &[
    ("oblong_ths", 7, "ppaInps", Check::LineWidth5),
    ("radhplate", 3, "ppnA", Check::None),
    ("donut_rc", 3, "ppprk", Check::LineWidth2),
    ("donut_sr", 2, "pn", Check::InnerLtOuter),
    ("dogbone", 6, "ppppnsA", Check::None),
    ("fhplate", 4, "ppnnAO", Check::None),
    ("rhplate", 3, "ppnAO", Check::None),
    ("donut_o", 3, "ppp", Check::LineWidth2),
    ("donut_r", 2, "pn", Check::InnerLtOuter),
    ("donut_s", 2, "pnrk", Check::InnerLtOuter),
    ("sr_ths", 5, "pnaIn", Check::InnerLtOuter),
    ("hplate", 3, "ppnAO", Check::None),
    ("dshape", 3, "ppnA", Check::None),
    ("oval_h", 2, "pp", Check::None),
    ("rc_ths", 6, "ppaInprk", Check::LineWidth5),
    ("rc_tho", 6, "ppaInp", Check::LineWidth5),
    ("s_ths", 5, "pnaInrk", Check::InnerLtOuter),
    ("s_tho", 5, "pnaIn", Check::InnerLtOuter),
    ("s_thr", 5, "pnaIn", Check::InnerLtOuter),
    ("o_ths", 6, "ppaInp", Check::LineWidth5),
    ("hex_l", 3, "ppn", Check::HexCorner(0)),
    ("hex_s", 3, "ppn", Check::HexCorner(1)),
    ("moire", 6, "pnInna", Check::None),
    ("cross", 7, "ppppnnSA", Check::None),
    ("dpack", 6, "ppnnIIA", Check::None),
    ("rect", 2, "ppck", Check::None),
    ("oval", 2, "pp", Check::None),
    ("hole", 4, "phnn", Check::None),
    ("null", 1, "i", Check::None),
    ("oct", 3, "ppn", Check::OctCorner),
    ("bfr", 1, "p", Check::None),
    ("bfs", 1, "p", Check::None),
    ("tri", 2, "pp", Check::None),
    ("thr", 5, "pnaIn", Check::InnerLtOuter),
    ("ths", 5, "pnaIn", Check::InnerLtOuter),
    ("di", 2, "pp", Check::None),
    ("el", 2, "pp", Check::None),
    ("r", 1, "n", Check::None),
    ("s", 1, "p", Check::None),
];

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SymbolName<'a> {
    /// A well-formed standard symbol.
    Standard { prefix: &'static str },
    /// A standard prefix followed by parameters that do not fit it.
    MalformedStandard {
        prefix: &'static str,
        reason: String,
    },
    /// Anything else: a user-defined symbol under `symbols/`.
    User(&'a str),
}

pub(crate) fn classify(name: &str) -> SymbolName<'_> {
    for &(prefix, min, slots, check) in STANDARD {
        let Some(params) = name.strip_prefix(prefix) else {
            continue;
        };
        // Standard parameters start with a number (or a negative sign before a
        // digit/dot, which is a malformed standard parameter); continuations
        // like `special0.3x0.4` name user symbols.
        let bytes = params.as_bytes();
        let starts_num = matches!(bytes.first(), Some(b'0'..=b'9' | b'.'))
            || (bytes.first() == Some(&b'-') && matches!(bytes.get(1), Some(b'0'..=b'9' | b'.')));
        if !starts_num {
            continue;
        }
        return match validate(params, min, slots.as_bytes(), check)
            .and_then(|()| thermal_layout(prefix, params))
        {
            Ok(()) => SymbolName::Standard { prefix },
            Err(reason) => SymbolName::MalformedStandard { prefix, reason },
        };
    }
    SymbolName::User(name)
}

fn validate(params: &str, min: usize, slots: &[u8], check: Check) -> Result<(), String> {
    let mut tokens = [""; 9];
    let mut len = 0;
    for tok in params.split('x') {
        if len < tokens.len() {
            tokens[len] = tok;
        }
        len += 1;
    }
    if len < min || len > slots.len() {
        return Err(if min == slots.len() {
            format!("takes {min} parameters, has {len}")
        } else {
            format!("takes {min} to {} parameters, has {len}", slots.len())
        });
    }
    let mut nums = [0.0f64; 8];
    let mut corner_rad: Option<f64> = None;
    let mut corner_mask: u8 = 0b1111;
    for (i, (&tok, &slot)) in tokens[..len].iter().zip(slots).enumerate() {
        match slot {
            b'p' => {
                let v = parse_non_neg(tok)?;
                if v <= 0.0 {
                    return Err(format!("parameter `{tok}` must be greater than zero"));
                }
                nums[i] = v;
            }
            b'n' => nums[i] = parse_non_neg(tok)?,
            b'A' | b'O' => {
                let prefix = if slot == b'A' { "ra" } else { "ro" };
                nums[i] = parse_non_neg(tok.strip_prefix(prefix).unwrap_or(tok))?;
            }
            b'i' => {
                text::index(tok)
                    .ok_or_else(|| format!("parameter `{tok}` is not a non-negative integer"))?;
            }
            b'I' => match text::index(tok) {
                Some(v) if v >= 1 => nums[i] = v as f64,
                _ => return Err(format!("parameter `{tok}` must be a positive integer")),
            },
            b'a' => match text::number(tok) {
                Some(v) if (0.0..360.0).contains(&v) => nums[i] = v,
                _ => return Err(format!("angle `{tok}` must be in [0, 360)")),
            },
            b's' if matches!(tok, "r" | "s") => {}
            b's' => return Err(format!("style `{tok}` must be `r` or `s`")),
            b'S' => {
                let Some(rest) = tok.strip_prefix(['r', 's']) else {
                    return Err(format!("style `{tok}` must be `r` or `s`"));
                };
                if !rest.is_empty() {
                    if len > i + 1 {
                        return Err(format!(
                            "unexpected radius `{tok}` before trailing parameter"
                        ));
                    }
                    parse_non_neg(rest)?;
                }
            }
            b'h' if matches!(tok, "p" | "n" | "v") => {}
            b'h' => return Err(format!("plating status `{tok}` must be `p`, `n`, or `v`")),
            b'r' | b'c' => {
                let rest = if slot == b'r' {
                    tok.strip_prefix('r')
                        .ok_or_else(|| format!("corner radius `{tok}` must start with `r`"))?
                } else {
                    tok.strip_prefix(['r', 'c']).ok_or_else(|| {
                        format!("corner radius `{tok}` must start with `r` or `c`")
                    })?
                };
                corner_rad = Some(parse_non_neg(rest)?);
            }
            b'k' => corner_mask = parse_corners(tok)?,
            _ => unreachable!(),
        }
    }
    match check {
        Check::None => {}
        Check::InnerLtOuter if nums[1] >= nums[0] => {
            return Err(format!(
                "inner size ({}) must be less than outer size ({})",
                nums[1], nums[0]
            ));
        }
        Check::LineWidth2 if 2.0 * nums[2] >= nums[0].min(nums[1]) => {
            return Err(format!(
                "line width ({}) must be less than half of width ({}) and height ({})",
                nums[2], nums[0], nums[1]
            ));
        }
        Check::LineWidth5 if 2.0 * nums[5] >= nums[0].min(nums[1]) => {
            return Err(format!(
                "line width ({}) must be less than half of width ({}) and height ({})",
                nums[5], nums[0], nums[1]
            ));
        }
        Check::HexCorner(axis) if 2.0 * nums[2] > nums[axis] => {
            return Err(format!("corner size {} exceeds half the hexagon", nums[2]));
        }
        Check::OctCorner if 2.0 * nums[2] > nums[0].min(nums[1]) + eps(nums[0].max(nums[1])) => {
            return Err(format!(
                "corner size ({}) exceeds half of width ({}) or height ({})",
                nums[2], nums[0], nums[1]
            ));
        }
        _ => {}
    }
    if let Some(rad) = corner_rad {
        let (w, h) = match check {
            Check::InnerLtOuter => (nums[0], nums[0]),
            _ => (nums[0], nums[1]),
        };
        let e = eps(w.max(h));
        let horiz_adj = (corner_mask & 0b0011) == 0b0011 || (corner_mask & 0b1100) == 0b1100;
        let vert_adj = (corner_mask & 0b0110) == 0b0110 || (corner_mask & 0b1001) == 0b1001;
        if rad > w.min(h) + e || (horiz_adj && 2.0 * rad > w + e) || (vert_adj && 2.0 * rad > h + e)
        {
            return Err(format!("corner radius ({rad}) does not fit in {w}x{h}"));
        }
    }
    Ok(())
}

/// Appendix A's fixed gap angles and spoke counts for thermals; `validate`
/// has already parsed the angle (third) and spoke count (fourth) parameters.
fn thermal_layout(prefix: &str, params: &str) -> Result<(), String> {
    let mut p = params.split('x').skip(2);
    let (Some(angle), Some(spokes)) = (
        p.next().and_then(text::number),
        p.next().and_then(text::index),
    ) else {
        return Ok(());
    };
    let by45 = angle % 45.0 == 0.0;
    let ok = match prefix {
        "s_thr" => angle == 45.0 && spokes == 4,
        "s_tho" => by45 && matches!(spokes, 1 | 2 | 4),
        "rc_ths" | "rc_tho" => by45,
        "oblong_ths" => match spokes {
            2 => angle == 0.0 || angle == 90.0,
            4 => angle == 0.0 || angle == 45.0 || angle == 90.0,
            _ => true,
        },
        _ => true,
    };
    if ok {
        Ok(())
    } else {
        Err(format!(
            "angle {angle} with {spokes} spokes is not a layout {prefix} allows"
        ))
    }
}

fn eps(scale: f64) -> f64 {
    1e-6 * scale.max(1.0)
}

fn parse_non_neg(token: &str) -> Result<f64, String> {
    match text::number(token) {
        Some(v) if v >= 0.0 => Ok(v),
        Some(_) => Err(format!("parameter `{token}` must not be negative")),
        None => Err(format!("parameter `{token}` is not a number")),
    }
}

fn parse_corners(s: &str) -> Result<u8, String> {
    if s.is_empty() || s.len() > 4 {
        return Err(format!("corners `{s}` must be 1 to 4 digits from 1 to 4"));
    }
    let mut prev = 0u8;
    let mut mask = 0u8;
    for b in s.bytes() {
        if !matches!(b, b'1'..=b'4') {
            return Err(format!(
                "corners `{s}` contains invalid digit `{}`",
                b as char
            ));
        }
        let d = b - b'0';
        if d <= prev {
            return Err(format!("corners `{s}` must be distinct and ascending"));
        }
        prev = d;
        mask |= 1 << (d - 1);
    }
    Ok(mask)
}
