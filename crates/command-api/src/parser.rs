//! Slash-command parser over exact JavaScript UTF-16 source text.

use lingxi_core::types::utf16_json::Utf16JsonProjection;

/// A parsed slash-command invocation with exact source strings.
#[derive(Debug, Clone)]
pub struct ParsedSlashCommand {
    /// Exact command name (without the leading `/`).
    pub name: Utf16JsonProjection,
    /// Exact raw argument string after leading command whitespace.
    pub raw_args: Utf16JsonProjection,
    /// Exact argument tokens after quote-aware splitting.
    pub positional_args: Vec<Utf16JsonProjection>,
}

impl ParsedSlashCommand {
    /// Borrow text for command semantics that require a Unicode Rust string.
    /// This returns `None` for an exact source string containing an unpaired
    /// surrogate instead of silently replacing its code unit.
    #[must_use]
    pub fn raw_args_utf8(&self) -> Option<&str> {
        let text = self.raw_args.string_at("")?;
        self.raw_args
            .string_units("")?
            .iter()
            .copied()
            .eq(text.encode_utf16())
            .then_some(text)
    }

    /// Borrow a positional token only when it is valid Unicode text.
    #[must_use]
    pub fn positional_arg_utf8(&self, index: usize) -> Option<&str> {
        let value = self.positional_args.get(index)?;
        let text = value.string_at("")?;
        value
            .string_units("")?
            .iter()
            .copied()
            .eq(text.encode_utf16())
            .then_some(text)
    }
}

/// Parse one exact slash-command source string.
///
/// Trim JavaScript whitespace around the line and the argument tail. Split
/// the command name at the first JavaScript whitespace unit.
#[must_use]
pub fn parse_slash_command(input: &Utf16JsonProjection) -> Option<ParsedSlashCommand> {
    let input_value = input.at_pointer("")?;
    let units = trim_js_whitespace_units(input_value.code_units()?);
    if units.first().copied()? != b'/' as u16 {
        return None;
    }
    let tail = &units[1..];
    let separator = tail.iter().position(|unit| is_js_whitespace_unit(*unit));
    let (mut name, mut raw_args) = match separator {
        Some(index) => (
            tail[..index].to_vec(),
            trim_js_whitespace_units(&tail[index + 1..]).to_vec(),
        ),
        None => (tail.to_vec(), Vec::new()),
    };

    // Native treats a slash with no command name as a syntax failure,
    // including when whitespace follows the slash. This check precedes the
    // optional MCP marker handling in the source parser as well.
    if name.is_empty() {
        return None;
    }

    // Native recognizes the MCP disambiguator as part of the command name.
    // Its remaining argument string starts after the marker's whitespace.
    const MCP_MARKER: &[u16] = &[
        b'(' as u16,
        b'M' as u16,
        b'C' as u16,
        b'P' as u16,
        b')' as u16,
    ];
    if raw_args.starts_with(MCP_MARKER)
        && (raw_args.len() == MCP_MARKER.len() || is_js_whitespace_unit(raw_args[MCP_MARKER.len()]))
    {
        name.extend(" (MCP)".encode_utf16());
        raw_args = trim_js_whitespace_units(&raw_args[MCP_MARKER.len()..]).to_vec();
    }

    let positional_args = tokenize_args_source(&raw_args);
    Some(ParsedSlashCommand {
        name: projection_from_units(name),
        raw_args: projection_from_units(raw_args),
        positional_args,
    })
}

/// Trim ECMAScript `String.trim` whitespace from both ends without decoding
/// source UTF-16, so unpaired surrogates remain untouched.
pub(crate) fn trim_js_whitespace_units(input: &[u16]) -> &[u16] {
    let mut start = 0;
    let mut end = input.len();
    while start < end && is_js_whitespace_unit(input[start]) {
        start += 1;
    }
    while end > start && is_js_whitespace_unit(input[end - 1]) {
        end -= 1;
    }
    &input[start..end]
}

pub(crate) fn is_js_whitespace_unit(unit: u16) -> bool {
    char::from_u32(u32::from(unit)).is_some_and(lingxi_core::host::effort::javascript_whitespace)
}

fn projection_from_units(units: Vec<u16>) -> Utf16JsonProjection {
    let display = String::from_utf16_lossy(&units);
    Utf16JsonProjection::root_string(display, units)
        .expect("display projection is derived from the same UTF-16 units")
}

#[path = "argument_words.rs"]
pub(crate) mod argument_words;

#[must_use]
pub(crate) fn tokenize_args(s: &str) -> Vec<String> {
    argument_words::split(&s.encode_utf16().collect::<Vec<_>>())
        .into_iter()
        .map(|word| String::from_utf16(&word).expect("argument splitting preserves scalar pairs"))
        .collect()
}

pub(crate) fn tokenize_args_source(input: &[u16]) -> Vec<Utf16JsonProjection> {
    argument_words::split(input)
        .into_iter()
        .map(projection_from_units)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_parser_trims_the_complete_line_and_argument_tail() {
        let parsed = parse_slash_command(&Utf16JsonProjection::from(
            "\u{feff} \t/effort\u{2003}  low\u{00a0} ",
        ))
        .unwrap();
        assert_eq!(parsed.name.string_at(""), Some("effort"));
        assert_eq!(parsed.raw_args.string_at(""), Some("low"));
    }

    #[test]
    fn native_mcp_marker_becomes_a_command_name_suffix() {
        let parsed = parse_slash_command(&Utf16JsonProjection::from(
            "/github:review (MCP)\u{2003}owner",
        ))
        .unwrap();
        assert_eq!(parsed.name.string_at(""), Some("github:review (MCP)"));
        assert_eq!(parsed.raw_args.string_at(""), Some("owner"));

        let empty =
            parse_slash_command(&Utf16JsonProjection::from("/github:review (MCP)")).unwrap();
        assert_eq!(empty.raw_args.string_at(""), Some(""));
    }

    #[test]
    fn native_parser_rejects_empty_command_names() {
        for input in ["/", "/ ", "/\t", "/\u{2003}", "/ (MCP)"] {
            assert!(
                parse_slash_command(&Utf16JsonProjection::from(input)).is_none(),
                "expected empty command name to be a parse failure for {input:?}"
            );
        }
    }

    #[test]
    fn unicode_separators_use_ecmascript_whitespace_and_complete_utf8_characters() {
        for separator in ["\u{00a0}", "\u{2003}", "\u{feff}"] {
            let parsed =
                parse_slash_command(&Utf16JsonProjection::from(format!("/effort{separator}low")))
                    .unwrap();
            assert_eq!(parsed.name.string_at(""), Some("effort"));
            assert_eq!(parsed.raw_args.string_at(""), Some("low"));
        }
        let parsed =
            parse_slash_command(&Utf16JsonProjection::from("/effort \u{0085}low\u{0085}")).unwrap();
        assert_eq!(parsed.raw_args.string_at(""), Some("\u{0085}low\u{0085}"));
    }

    #[test]
    fn exact_source_name_and_argument_units_survive_tokenization() {
        let mut units = "/cmd".encode_utf16().collect::<Vec<_>>();
        units.push(0xd800);
        units.push(b' ' as u16);
        units.extend([
            b'a' as u16,
            0xdfff,
            b' ' as u16,
            b'"' as u16,
            b'b' as u16,
            0xd800,
            b'"' as u16,
        ]);
        let input =
            Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units).unwrap();
        let parsed = parse_slash_command(&input).unwrap();
        assert_eq!(
            parsed.name.string_units(""),
            Some(vec![b'c' as u16, b'm' as u16, b'd' as u16, 0xd800])
        );
        assert_eq!(
            parsed.raw_args.string_units(""),
            Some(vec![
                b'a' as u16,
                0xdfff,
                b' ' as u16,
                b'"' as u16,
                b'b' as u16,
                0xd800,
                b'"' as u16
            ])
        );
        assert_eq!(
            parsed.positional_args[0].string_units(""),
            Some(vec![b'a' as u16, 0xdfff])
        );
        assert_eq!(
            parsed.positional_args[1].string_units(""),
            Some(vec![b'b' as u16, 0xd800])
        );
    }

    #[test]
    fn parses_name_and_args() {
        let p = parse_slash_command(&Utf16JsonProjection::from("/memory add foo bar")).unwrap();
        assert_eq!(p.name.string_at(""), Some("memory"));
        assert_eq!(
            p.positional_args
                .iter()
                .map(|value| value.string_at(""))
                .collect::<Vec<_>>(),
            vec![Some("add"), Some("foo"), Some("bar")]
        );
        assert_eq!(p.raw_args.string_at(""), Some("add foo bar"));
    }

    #[test]
    fn handles_quoted_args() {
        let p =
            parse_slash_command(&Utf16JsonProjection::from("/skill run \"git commit\"")).unwrap();
        assert_eq!(
            p.positional_args
                .iter()
                .map(|value| value.string_at(""))
                .collect::<Vec<_>>(),
            vec![Some("run"), Some("git commit")]
        );
    }

    #[test]
    fn arguments_match_native_358_skill_expansion() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../docs/parity/slash-arguments-2.1.358.json"
        ))
        .unwrap();
        let cases = fixture["argumentCases"].as_array().unwrap();
        assert_eq!(cases.len(), 115);
        for case in cases {
            let input = case["input"].as_str().unwrap();
            assert_eq!(
                tokenize_args(input),
                case["parsed"].as_array().unwrap().as_slice(),
                "{input:?}"
            );
            let line = format!("/probe {input}");
            let parsed = parse_slash_command(&line.into()).unwrap();
            let expanded =
                crate::substitute_arguments(&fixture["template"].as_str().unwrap().into(), &parsed);
            let expected = format!(
                "PROBE {}",
                (0..10)
                    .map(|i| case["parsed"][i]
                        .as_str()
                        .map_or_else(|| format!("$ARGUMENTS[{i}]"), String::from))
                    .collect::<Vec<_>>()
                    .join("␟")
            );
            assert_eq!(expanded.string_at(""), Some(expected.as_str()), "{input:?}");
        }
    }
}
