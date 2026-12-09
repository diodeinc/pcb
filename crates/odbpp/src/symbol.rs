//! Standard symbol names (ODB++Design 8.1, Appendix A).

/// Standard symbol prefixes with their parameter count range. Optional
/// trailing parameters, such as corner radii and corner lists, widen the
/// range. Longer prefixes come first so `donut_rc` wins over `donut_r`.
const STANDARD: &[(&str, usize, usize)] = &[
    ("oblong_ths", 8, 8),
    ("radhplate", 3, 4),
    ("donut_rc", 3, 5),
    ("donut_sr", 2, 2),
    ("dogbone", 7, 8),
    ("fhplate", 4, 6),
    ("rhplate", 3, 5),
    ("donut_o", 3, 3),
    ("donut_r", 2, 2),
    ("donut_s", 2, 4),
    ("sr_ths", 5, 5),
    ("hplate", 3, 5),
    ("dshape", 3, 4),
    ("oval_h", 2, 2),
    ("rc_ths", 6, 9),
    ("rc_tho", 6, 9),
    ("s_ths", 5, 7),
    ("s_tho", 5, 7),
    ("s_thr", 5, 5),
    ("o_ths", 6, 7),
    ("hex_l", 3, 3),
    ("hex_s", 3, 3),
    ("moire", 6, 6),
    ("cross", 7, 8),
    ("dpack", 6, 7),
    ("rect", 2, 4),
    ("oval", 2, 2),
    ("hole", 4, 4),
    ("oct", 3, 3),
    ("bfr", 1, 1),
    ("bfs", 1, 1),
    ("tri", 2, 2),
    ("thr", 5, 5),
    ("ths", 5, 5),
    ("di", 2, 2),
    ("el", 2, 2),
    ("r", 1, 1),
    ("s", 1, 1),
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
    for &(prefix, min, max) in STANDARD {
        let Some(params) = name.strip_prefix(prefix) else {
            continue;
        };
        // A standard symbol's parameters start with a number; any other
        // continuation, such as `special0.3x0.4`, names a user symbol.
        if !params.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
            continue;
        }
        let tokens: Vec<&str> = params.split('x').collect();
        let bad = tokens.iter().find(|token| !parameter(token));
        let reason = match bad {
            Some(token) => Some(format!("parameter `{token}` is not a number")),
            None if tokens.len() < min || tokens.len() > max => Some(if min == max {
                format!("takes {min} parameters, has {}", tokens.len())
            } else {
                format!("takes {min} to {max} parameters, has {}", tokens.len())
            }),
            None => None,
        };
        return match reason {
            Some(reason) => SymbolName::MalformedStandard { prefix, reason },
            None => SymbolName::Standard { prefix },
        };
    }
    SymbolName::User(name)
}

/// A parameter: a number, a number tagged `r` or `c` (corner radius or
/// chamfer), or a bare `r`/`s` style flag.
fn parameter(token: &str) -> bool {
    let number = token.strip_prefix(['r', 'c']).unwrap_or(token);
    matches!(token, "r" | "s") || crate::text::number(number).is_some_and(|v| v >= 0.0)
}

/// Round symbols are the only ones that may draw arcs.
pub(crate) fn is_round(name: &str) -> bool {
    matches!(classify(name), SymbolName::Standard { prefix: "r" })
}

/// Symmetric symbols are the ones lines should be drawn with.
pub(crate) fn is_symmetric(name: &str) -> bool {
    matches!(classify(name), SymbolName::Standard { prefix: "r" | "s" })
}
