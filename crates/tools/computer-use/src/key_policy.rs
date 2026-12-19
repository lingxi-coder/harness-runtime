//! Key capabilities. The 347 oracle checks shortcut literals and separately
//! replays the last available source helpers against the historical key corpus.
fn parse(chord: &str) -> (Vec<String>, Vec<String>, Vec<(String, bool)>) {
    let mut ordered = Vec::new();
    for part in chord.to_lowercase().split('+') {
        // Match ECMAScript trim, which excludes Unicode NEXT LINE (U+0085).
        let mut token =
            part.trim_matches(|c: char| c.is_whitespace() && c != '\u{85}' || c == '\u{feff}');
        if token.is_empty() {
            if part.encode_utf16().count() == 1 {
                token = part;
            } else {
                continue;
            }
        }
        let modifier = match token {
            "meta" | "super" | "command" | "cmd" | "windows" | "win" => Some("meta"),
            "ctrl" | "control" | "lctrl" | "lcontrol" | "rctrl" | "rcontrol" => Some("ctrl"),
            "shift" | "lshift" | "rshift" => Some("shift"),
            "alt" | "option" | "opt" => Some("alt"),
            _ => None,
        };
        let name = modifier.unwrap_or(match token {
            "esc" | "\u{1b}" => "escape",
            "del" | "\u{7f}" => "delete",
            " " => "space",
            "\t" => "tab",
            "\r" => "enter",
            "\u{8}" => "backspace",
            _ => token,
        });
        ordered.push((name.to_owned(), modifier.is_some()));
    }
    let mods = sort_mods(
        ordered
            .iter()
            .filter(|(_, is_mod)| *is_mod)
            .map(|(name, _)| name.clone())
            .collect(),
    );
    let keys = ordered
        .iter()
        .filter(|(_, is_mod)| !is_mod)
        .map(|(name, _)| name.clone())
        .collect();
    (mods, keys, ordered)
}
fn sort_mods(mut mods: Vec<String>) -> Vec<String> {
    mods.sort_by_key(|name| {
        ["ctrl", "alt", "shift", "meta"]
            .iter()
            .position(|item| item == name)
            .unwrap_or(4)
    });
    mods.dedup();
    mods
}
pub fn clipboard_flags(chord: &str) -> (bool, bool) {
    let (mods, keys, _) = parse(chord);
    let command = mods.iter().any(|m| m == "ctrl" || m == "meta");
    let shift = mods.iter().any(|m| m == "shift");
    let ctrl = mods.iter().any(|m| m == "ctrl");
    (
        keys.iter()
            .any(|key| command && key == "v" || shift && key == "insert"),
        keys.iter().any(|key| {
            command && matches!(key.as_str(), "c" | "x")
                || ctrl && key == "insert"
                || shift && key == "delete"
        }),
    )
}

pub(super) fn app_key_invalid(chord: &str) -> bool {
    parse(chord).1.iter().filter(|k| k.as_str() != "fn").count() != 1
}

pub(super) fn canonical_chord(chord: &str) -> String {
    let (mods, keys, _) = parse(chord);
    mods.iter()
        .map(|m| if m == "meta" { "cmd" } else { m.as_str() })
        .chain(keys.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join("+")
}

pub(super) fn chord_error(chord: &str, action: &str) -> Option<String> {
    let (mods, keys, ordered) = parse(chord);
    let count = ordered.len();
    if count > 8 {
        let advice = match action {
            "click" => "Press each key with its own `key` action, then click.",
            "hold_key" => "Hold one key (with its modifiers) per call.",
            _ => "Send one key (with its modifiers) per call.",
        };
        return Some(format!(
            "A chord may name at most 8 keys, counting modifiers and repeated names; this one names {count}. {advice}"
        ));
    }
    if keys.len() <= 1 {
        return None;
    }
    if action == "click" {
        return Some(format!(
            "A click may hold modifier keys and at most one other key; \"{chord}\" has {} other keys. Press each with its own `key` action, then click.",
            keys.len()
        ));
    }
    if mods.iter().all(|m| m == "shift")
        && keys.iter().all(|key| {
            matches!(
                key.as_str(),
                "up" | "down"
                    | "left"
                    | "right"
                    | "home"
                    | "end"
                    | "pageup"
                    | "pagedown"
                    | "page_up"
                    | "page_down"
            )
        })
    {
        return None;
    }
    let advice = if action == "hold_key" {
        "Hold one key (with its modifiers) per call."
    } else {
        "Send one key (with its modifiers) per call, each checked on its own; use `repeat` for repeated presses and `type` for text."
    };
    Some(format!(
        "\"{chord}\" presses more than one key in a single action, which is not allowed. {advice}"
    ))
}

fn named_windows_key(key: &str) -> bool {
    matches!(
        key,
        "space"
            | "tab"
            | "return"
            | "enter"
            | "backspace"
            | "delete"
            | "escape"
            | "up"
            | "down"
            | "left"
            | "right"
            | "home"
            | "end"
            | "pageup"
            | "pagedown"
            | "f1"
            | "f2"
            | "f3"
            | "f4"
            | "f5"
            | "f6"
            | "f7"
            | "f8"
            | "f9"
            | "f10"
            | "f11"
            | "f12"
    ) || key.len() == 1 && key.as_bytes()[0].is_ascii_alphanumeric()
}

// Check the normalized chord and every modifier prefix active when a key
// would be delivered. A later modifier cannot reclassify an earlier press.
fn matches_chord(
    mods: &[String],
    keys: &[String],
    ordered: Vec<(String, bool)>,
    matches: impl Fn(&[String], &str) -> bool,
) -> bool {
    if !mods.is_empty()
        && keys
            .iter()
            .any(|key| !key.bytes().all(|b| b.is_ascii_graphic()))
    {
        return true;
    }
    if keys.iter().any(|key| matches(mods, key)) {
        return true;
    }
    let mut prefix = Vec::new();
    for (name, is_mod) in ordered {
        if is_mod {
            prefix.push(name);
        } else if matches(&sort_mods(prefix.clone()), &name) {
            return true;
        }
    }
    false
}

fn windows_microphone_shortcut(chord: &str) -> bool {
    let (mods, keys, ordered) = parse(chord);
    mods.iter().any(|m| m == "meta")
        && matches_chord(&mods, &keys, ordered, |prefix, key| {
            matches!(
                (prefix.join("+").as_str(), key),
                ("meta" | "alt+meta", "h") | ("ctrl+meta", "s" | "l") | ("alt+meta", "m")
            )
        })
}

pub(super) fn microphone_shortcut(chord: &str) -> bool {
    cfg!(target_os = "windows") && windows_microphone_shortcut(chord)
}

pub fn system_shortcut(chord: &str, darwin: bool) -> bool {
    let mac = [
        "meta+q",
        "shift+meta+q",
        "alt+shift+meta+q",
        "alt+meta+escape",
        "meta+tab",
        "shift+meta+tab",
        "meta+space",
        "alt+meta+space",
        "ctrl+meta+q",
        "alt+meta+h",
        "ctrl+f1",
        "ctrl+f2",
        "ctrl+f3",
        "ctrl+f7",
        "ctrl+f8",
        "ctrl+up",
        "ctrl+down",
        "meta+f5",
        "alt+meta+f5",
        "shift+meta+space",
        "alt+f11",
        "alt+f8",
    ];
    let win = [
        "ctrl+alt+delete",
        "alt+f4",
        "alt+tab",
        "alt+shift+tab",
        "ctrl+alt+tab",
        "ctrl+alt+shift+tab",
        "meta+l",
        "meta+d",
        "meta+r",
        "meta+e",
        "meta+s",
        "meta+q",
        "ctrl+escape",
        "meta+i",
        "meta+u",
        "meta+x",
        "alt+f11",
        "alt+f8",
    ];
    let patterns: &[&str] = if darwin { &mac } else { &win };
    let (mods, keys, ordered) = parse(chord);
    if !darwin && mods.iter().any(|m| m == "meta") && keys.iter().any(|key| !named_windows_key(key))
    {
        return true;
    }
    matches_chord(&mods, &keys, ordered, |mods, key| {
        let prefix = mods.join("+");
        if darwin
            && matches!(prefix.as_str(), "shift+meta" | "ctrl+shift+meta")
            && matches!(
                key,
                "3" | "4"
                    | "5"
                    | "6"
                    | "#"
                    | "$"
                    | "%"
                    | "^"
                    | "&"
                    | "\""
                    | "'"
                    | "("
                    | "-"
                    | "apostrophe"
                    | "quote"
                    | "minus"
            )
        {
            return true;
        }
        if !darwin
            && mods.iter().any(|m| m == "meta")
            && (key == "tab" || key.len() == 1 && key.as_bytes()[0].is_ascii_digit())
        {
            return true;
        }
        patterns.contains(&format!("{prefix}+{key}").as_str())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reference_key_cases() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/claude-code-2.1.325.json")).unwrap();
        let current: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/permissions-2.1.347.json")).unwrap();
        let changes = &current["supporting337KeyChanges"];
        assert_eq!(fixture["version"], "2.1.325");
        for case in fixture["keys"].as_array().unwrap() {
            let key = case["input"].as_str().unwrap();
            let flags = case["output"]["clipboard"].as_array().unwrap();
            assert_eq!(
                clipboard_flags(key),
                (
                    flags.iter().any(|v| v == "clipboardRead"),
                    flags.iter().any(|v| v == "clipboardWrite")
                ),
                "{case}"
            );
            assert_eq!(
                system_shortcut(key, true),
                case["output"]["darwinSystem"].as_bool().unwrap()
                    || changes["darwinSystem"]
                        .as_array()
                        .unwrap()
                        .contains(&case["input"]),
                "{case}"
            );
            assert_eq!(
                system_shortcut(key, false),
                case["output"]["win32System"].as_bool().unwrap()
                    || changes["win32System"]
                        .as_array()
                        .unwrap()
                        .contains(&case["input"]),
                "{case}"
            );
        }
        for row in current["chordCases"].as_array().unwrap() {
            assert_eq!(
                chord_error(row[1].as_str().unwrap(), row[0].as_str().unwrap()).as_deref(),
                row[2].as_str(),
                "{row}"
            );
        }
    }
    #[test]
    fn system_chords_cover_display_shortcuts_and_nonnative_key_names() {
        for key in [
            "shift+cmd+3",
            "ctrl+cmd+shift+6",
            "option+command+h",
            "opt+cmd+space",
            "cmd+f5",
            "ctrl+f7",
            "alt+f11",
            "cmd+é",
        ] {
            assert!(system_shortcut(key, true), "{key}");
        }
        assert!(!system_shortcut("shift+cmd+2", true));
        assert!(system_shortcut("shift+win+9", false));
        assert!(system_shortcut("win+page_up", false));
        assert!(!system_shortcut("win+pageup", false));
        assert!(!app_key_invalid("cmd+shift+f"));
        assert!(!app_key_invalid("fn+left"));
        assert!(app_key_invalid("cmd+fn"));
        assert!(app_key_invalid("shift+ctrl"));
        assert!(app_key_invalid("left+right"));
        assert!(chord_error("a+b", "click").is_some());
        assert!(chord_error("left+right", "key").is_none());
    }
    #[test]
    fn microphone_shortcut_refusals_are_windows_only() {
        for key in [
            "win+h",
            "alt+meta+h",
            "ctrl+win+s",
            "cmd+ctrl+l",
            "alt+win+m",
        ] {
            assert!(windows_microphone_shortcut(key), "{key}");
            assert_eq!(microphone_shortcut(key), cfg!(target_os = "windows"));
        }
        assert!(!windows_microphone_shortcut("alt+h"));
        assert!(!windows_microphone_shortcut("win+f"));
        assert_eq!(
            canonical_chord("Command+shift+CTRL+esc"),
            "ctrl+shift+cmd+escape"
        );
    }
}
