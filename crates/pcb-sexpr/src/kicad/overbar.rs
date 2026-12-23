/// The format of KiCad files from which an overbar is `~{...}`, not `~...~`.
pub const OVERBAR_VERSION: i64 = 20210606;

/// A text with its overbars as KiCad 6 and later write them, `~{...}`,
/// where an older KiCad wrote `~...~`.
pub fn overbar(old: &str) -> String {
    if old == "~" {
        return old.to_string();
    }
    let chars: Vec<char> = old.chars().collect();
    let (mut new, mut over, mut index) = (String::new(), false, 0);
    while let Some(&c) = chars.get(index) {
        index += 1;
        match (c, chars.get(index), chars.get(index + 1)) {
            // Left as it is for the brace not to start an overbar.
            ('~', Some('~'), Some('{')) => new.push_str("~~{}"),
            // Two tildes are one.
            ('~', Some('~'), _) => {
                new.push('~');
                index += 1;
            }
            // The text is in the new notation already.
            ('~', Some('{'), _) => return old.to_string(),
            ('~', ..) => {
                new.push_str(if over { "}" } else { "~{" });
                over = !over;
            }
            _ => {
                // A space ended an overbar as well.
                if over && matches!(c, ' ' | '}' | ')') {
                    new.push('}');
                    over = false;
                }
                new.push(c);
            }
        }
    }
    if over {
        new.push('}');
    }
    new
}
