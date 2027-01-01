/// The format of KiCad files from which an overbar is `~{...}`, not `~...~`.
pub const OVERBAR_VERSION: i64 = 20210606;

/// A text with its overbars as KiCad 6 and later write them, `~{...}`,
/// where an older KiCad wrote `~...~`.
pub fn overbar(old: &str) -> String {
    if old == "~" || old.contains("~{") {
        return old.to_string();
    }
    let chars: Vec<char> = old.chars().collect();
    let (mut new, mut over, mut index) = (String::new(), false, 0);
    while let Some(&c) = chars.get(index) {
        index += 1;
        match (c, chars.get(index)) {
            // Two tildes are one.
            ('~', Some('~')) => {
                new.push('~');
                index += 1;
            }
            ('~', _) => {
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
