//! Argument substitution for markdown-defined slash commands.
//!
//! Scan the original UTF-16 template once. Argument values are literal data,
//! including when a value contains another placeholder. This also keeps lone
//! surrogates intact without encoding private-use markers into the template.

use crate::parser::{argument_words, tokenize_args, ParsedSlashCommand};
use lingxi_core::types::utf16_json::Utf16JsonProjection;

/// Kept for callers of the fallible substitution API. Native 2.1.358 treats
/// argument names as literal strings, so regex metacharacters are valid.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SubstitutionError {
    /// A legacy argument-name matcher could not compile the name.
    #[error("invalid argument name `{name}`: forms an invalid regular expression ({reason})")]
    InvalidArgumentName {
        /// The offending frontmatter argument name.
        name: String,
        /// Why the name was rejected.
        reason: String,
    },
}

/// Frontmatter `arguments` field: either a space-separated string or an array
/// of names. Mirrors the TS `string | string[] | undefined` union.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrontmatterArgs {
    /// Space-separated names in a single string (e.g. `"foo bar baz"`).
    Str(String),
    /// Pre-split list of names (e.g. `["foo", "bar", "baz"]`).
    List(Vec<String>),
}

/// Split argument text using the same quote rules as positional placeholders.
#[must_use]
pub fn parse_arguments(args: &str) -> Vec<String> {
    tokenize_args(args)
}

/// Parse argument names from the frontmatter `arguments` field.
///
/// Faithful to TS `parseArgumentNames`: filters out empty/whitespace-only names
/// and numeric-only names (which would collide with the `$0`/`$1` shorthand).
#[must_use]
pub fn parse_argument_names(argument_names: Option<&FrontmatterArgs>) -> Vec<String> {
    fn is_valid_name(name: &str) -> bool {
        let trimmed = name.trim_matches(lingxi_core::host::effort::javascript_whitespace);
        !trimmed.is_empty() && !is_all_ascii_digits(name)
    }

    match argument_names {
        None => Vec::new(),
        Some(FrontmatterArgs::List(list)) => {
            list.iter().filter(|n| is_valid_name(n)).cloned().collect()
        }
        Some(FrontmatterArgs::Str(s)) => s
            .split(lingxi_core::host::effort::javascript_whitespace)
            .filter(|n| is_valid_name(n))
            .map(str::to_string)
            .collect(),
    }
}

/// Generate the progressive argument hint showing the remaining unfilled
/// argument names (e.g. `"[arg2] [arg3]"`), or `None` once all are filled.
///
/// Faithful to TS `generateProgressiveArgumentHint`
/// (`utils/argumentSubstitution.ts:76-83`): returns the names after the ones
/// already typed, each wrapped in `[...]` and space-joined. TS `Array.slice`
/// clamps when `typed_args.len() > arg_names.len()`, so the `.min()` here
/// reproduces that clamp without panicking on the slice index.
#[must_use]
pub fn generate_progressive_argument_hint(
    arg_names: &[String],
    typed_args: &[String],
) -> Option<String> {
    let consumed = typed_args.len().min(arg_names.len());
    let remaining = &arg_names[consumed..];
    if remaining.is_empty() {
        return None;
    }
    Some(
        remaining
            .iter()
            .map(|name| format!("[{name}]"))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// `true` when `s` is non-empty and every byte is an ASCII digit — the Rust
/// equivalent of the TS `/^\d+$/` test used for the numeric-only name filter.
fn is_all_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

const DOLLAR: u16 = b'$' as u16;
const BACKSLASH: u16 = b'\\' as u16;
const OPEN: u16 = b'[' as u16;
const CLOSE: u16 = b']' as u16;
const ARGUMENTS: &[u16] = &[
    b'A' as u16,
    b'R' as u16,
    b'G' as u16,
    b'U' as u16,
    b'M' as u16,
    b'E' as u16,
    b'N' as u16,
    b'T' as u16,
    b'S' as u16,
];

fn digit(unit: u16) -> bool {
    (b'0' as u16..=b'9' as u16).contains(&unit)
}

/// A single-digit shorthand must not consume a word, a decimal price or a
/// thousands separator. Longer indices require the explicit bracket form.
fn shorthand_allowed(tail: &[u16]) -> bool {
    match tail {
        [unit, ..] if argument_words::is_word(*unit) => false,
        [46, next, ..] if digit(*next) => false,
        [44, a, b, c, rest @ ..] if digit(*a) && digit(*b) && digit(*c) => {
            rest.first().is_some_and(|unit| digit(*unit))
        }
        _ => true,
    }
}

fn bracket_index(tail: &[u16]) -> Option<(usize, usize)> {
    let [OPEN, first, ..] = tail else { return None };
    if !digit(*first) {
        return None;
    }
    let mut index = 0usize;
    let mut cursor = 1;
    while let Some(&unit) = tail.get(cursor).filter(|&&unit| digit(unit)) {
        index = index
            .saturating_mul(10)
            .saturating_add(usize::from(unit - b'0' as u16));
        cursor += 1;
    }
    (tail.get(cursor) == Some(&CLOSE)).then_some((index, cursor + 1))
}

fn named_argument<'a>(
    tail: &[u16],
    names: &'a [(usize, Vec<u16>)],
) -> Option<&'a (usize, Vec<u16>)> {
    names.iter().find(|(_, name)| {
        tail.starts_with(name)
            && !tail
                .get(name.len())
                .is_some_and(|&next| next == OPEN || argument_words::is_word(next))
    })
}

/// Expand named, indexed, shorthand and raw arguments. Keep missing numeric
/// slots verbatim, but replace missing named values with empty text.
pub fn substitute_arguments_source(
    template: &Utf16JsonProjection,
    args: &Utf16JsonProjection,
    append_if_no_placeholder: bool,
    argument_names: &[Utf16JsonProjection],
) -> Result<Utf16JsonProjection, SubstitutionError> {
    let source = template
        .string_units("")
        .expect("prompt template is a root string");
    let raw = args
        .string_units("")
        .expect("slash-command arguments are a root string");
    let mut names = argument_names
        .iter()
        .enumerate()
        .filter_map(|(index, name)| {
            let units = name
                .string_units("")
                .expect("argument names are root strings");
            (!units.is_empty()).then_some((index, units))
        })
        .collect::<Vec<_>>();
    // A declared `target-path` wins over `target`, and ties use declaration order.
    names.sort_by_key(|(_, name)| std::cmp::Reverse(name.len()));

    let words = std::cell::OnceCell::new();
    let positional = |index: usize| {
        words
            .get_or_init(|| argument_words::split(&raw))
            .get(index)
            .map(Vec::as_slice)
    };
    let mut output = Vec::with_capacity(source.len());
    let mut substituted = false;
    let mut cursor = 0;
    while cursor < source.len() {
        if source[cursor] != DOLLAR {
            output.push(source[cursor]);
            cursor += 1;
            continue;
        }
        let tail = &source[cursor + 1..];
        let named = named_argument(tail, &names);
        let full = tail.starts_with(ARGUMENTS);
        let numeric = tail.first().is_some_and(|&unit| digit(unit));
        let slashes = source[..cursor]
            .iter()
            .rev()
            .take_while(|&&unit| unit == BACKSLASH)
            .count();
        if slashes % 2 == 1 && (full || numeric || named.is_some()) {
            // A single backslash escapes a placeholder. Longer runs keep the
            // literal backslashes, and an odd run protects the dollar.
            if slashes == 1 {
                output.pop();
            }
            output.push(DOLLAR);
            cursor += 1;
            continue;
        }

        let (length, value) = if let Some((index, name)) = named {
            (name.len(), Some(positional(*index).unwrap_or_default()))
        } else if full {
            if let Some((index, consumed)) = bracket_index(&tail[ARGUMENTS.len()..]) {
                (ARGUMENTS.len() + consumed, positional(index))
            } else {
                (ARGUMENTS.len(), Some(raw.as_slice()))
            }
        } else if numeric && shorthand_allowed(&tail[1..]) {
            (1, positional(usize::from(tail[0] - b'0' as u16)))
        } else {
            (0, None)
        };
        if let Some(value) = value {
            output.extend_from_slice(value);
            substituted = true;
        } else {
            output.extend_from_slice(&source[cursor..=cursor + length]);
        }
        cursor += 1 + length;
    }
    if append_if_no_placeholder && !substituted && !raw.is_empty() {
        output.extend("\n\nARGUMENTS: ".encode_utf16());
        output.extend_from_slice(&raw);
    }
    // The two reserved noncharacters appear as replacement characters in
    // 2.1.358 prompt content, including the appended raw tail.
    for unit in &mut output {
        if matches!(*unit, 0xfffe | 0xffff) {
            *unit = 0xfffd;
        }
    }
    let display = String::from_utf16_lossy(&output);
    Ok(Utf16JsonProjection::root_string(display, output)
        .expect("display projection is derived from the same UTF-16 units"))
}

/// Substitute a parsed slash command's source template with its exact raw
/// argument source, appending arguments when no placeholder was present.
#[must_use]
pub fn substitute_arguments(
    template: &Utf16JsonProjection,
    args: &ParsedSlashCommand,
) -> Utf16JsonProjection {
    substitute_arguments_source(template, &args.raw_args, true, &[])
        .expect("substitute_arguments passes no argument names, so it cannot fail")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    fn sub(content: &str, args: &str, append: bool, names: &[String]) -> String {
        let names = names
            .iter()
            .map(|name| Utf16JsonProjection::from(name.as_str()))
            .collect::<Vec<_>>();
        let result =
            substitute_arguments_source(&content.into(), &args.into(), append, &names).unwrap();
        result.string_at("").unwrap().to_owned()
    }

    #[test]
    fn parse_arguments_basic_and_quoted() {
        assert_eq!(parse_arguments("foo bar baz"), vec!["foo", "bar", "baz"]);
        assert_eq!(
            parse_arguments("foo \"hello world\" baz"),
            vec!["foo", "hello world", "baz"]
        );
        assert_eq!(
            parse_arguments("foo 'hello world' baz"),
            vec!["foo", "hello world", "baz"]
        );
    }

    #[test]
    fn parse_arguments_empty_and_whitespace() {
        assert!(parse_arguments("").is_empty());
        assert!(parse_arguments("   ").is_empty());
        assert!(parse_arguments("\u{feff} \u{00a0} \u{3000}").is_empty());
        assert_eq!(parse_arguments("\u{0085}"), vec!["\u{0085}"]);
    }

    #[test]
    fn parse_arguments_preserves_dollar_key() {
        // No variable expansion: $KEY stays literal.
        assert_eq!(parse_arguments("$HOME path"), vec!["$HOME", "path"]);
    }

    #[test]
    fn parse_arguments_keeps_shell_punctuation_literal() {
        assert_eq!(
            parse_arguments("*.ts foo #123"),
            vec!["*.ts", "foo", "#123"]
        );
        assert_eq!(
            parse_arguments("report > out.txt"),
            vec!["report", ">", "out.txt"]
        );
        assert_eq!(parse_arguments("a | b; c"), vec!["a", "|", "b;", "c"]);
        assert_eq!(parse_arguments("foo\"bar\"baz"), vec!["foobarbaz"]);
    }

    // ----- parse_argument_names -----

    #[test]
    fn parse_argument_names_string_and_list() {
        assert_eq!(
            parse_argument_names(Some(&FrontmatterArgs::Str("foo bar baz".into()))),
            vec!["foo", "bar", "baz"]
        );
        assert_eq!(
            parse_argument_names(Some(&FrontmatterArgs::List(names(&["foo", "bar"])))),
            vec!["foo", "bar"]
        );
        assert!(parse_argument_names(None).is_empty());
    }

    #[test]
    fn parse_argument_names_filters_empty_and_numeric() {
        assert_eq!(
            parse_argument_names(Some(&FrontmatterArgs::Str("foo  123 bar 7".into()))),
            vec!["foo", "bar"]
        );
        assert_eq!(
            parse_argument_names(Some(&FrontmatterArgs::List(names(&["", "  ", "42", "ok"])))),
            vec!["ok"]
        );
    }

    // ----- progressive argument hint -----

    #[test]
    fn progressive_hint_matches_ts_semantics() {
        let arg_names = names(&["arg1", "arg2", "arg3"]);
        // zero typed → all remaining names, each bracketed, space-joined.
        assert_eq!(
            generate_progressive_argument_hint(&arg_names, &[]),
            Some("[arg1] [arg2] [arg3]".to_string())
        );
        // partial typed → only the names after the typed count.
        assert_eq!(
            generate_progressive_argument_hint(&arg_names, &names(&["x"])),
            Some("[arg2] [arg3]".to_string())
        );
        // all filled → None.
        assert_eq!(
            generate_progressive_argument_hint(&arg_names, &names(&["x", "y", "z"])),
            None
        );
        // typed beyond the declared names → None (TS Array.slice clamps; no panic).
        assert_eq!(
            generate_progressive_argument_hint(&arg_names, &names(&["x", "y", "z", "w"])),
            None
        );
        // no declared names → None regardless of typed args.
        assert_eq!(
            generate_progressive_argument_hint(&[], &names(&["x"])),
            None
        );
    }

    // ----- indexed / shorthand substitution -----

    #[test]
    fn arguments_indexed_and_shorthand() {
        // $ARGUMENTS[0] and $1 select the same token classes.
        assert_eq!(sub("[$ARGUMENTS[0]]", "a b c", true, &[]), "[a]");
        assert_eq!(sub("[$1]", "a b c", true, &[]), "[b]");
        // Preserving an out-of-range placeholder leaves the raw tail to append.
        assert_eq!(
            sub("[$ARGUMENTS[9]]", "a b", true, &[]),
            "[$ARGUMENTS[9]]\n\nARGUMENTS: a b"
        );
    }

    #[test]
    fn out_of_range_placeholders_preserved_verbatim() {
        assert_eq!(sub("[$ARGUMENTS[9]]", "a b", false, &[]), "[$ARGUMENTS[9]]");
        assert_eq!(sub("[$9]", "a b", false, &[]), "[$9]");
        // Mixed: matched index expands, out-of-range index preserved.
        assert_eq!(
            sub("$ARGUMENTS[0] $ARGUMENTS[9]", "a", false, &[]),
            "a $ARGUMENTS[9]"
        );
        assert_eq!(sub("$0 $9", "a", false, &[]), "a $9");
    }

    #[test]
    fn indexed_and_raw_substitutions_never_rescan_values() {
        assert_eq!(
            sub("$ARGUMENTS[0] $ARGUMENTS[9] $ARGUMENTS", "a", false, &[]),
            "a $ARGUMENTS[9] a"
        );
        assert_eq!(
            sub(
                "$first $ARGUMENTS[1] $2 $ARGUMENTS",
                "$second $0 $ARGUMENTS",
                true,
                &names(&["first", "second"])
            ),
            "$second $0 $ARGUMENTS $second $0 $ARGUMENTS"
        );
        assert_eq!(sub("$0", "$0", true, &[]), "$0");
        assert_eq!(
            sub("$ARGUMENTS[-1] $ARGUMENTSX", "one", true, &[]),
            "one[-1] oneX"
        );
    }

    #[test]
    fn native_358_reserved_noncharacters_are_replaced_in_prompt_text() {
        assert_eq!(
            sub(
                "$0 $ARGUMENTS[1] $ARGUMENTS",
                "\u{ffff}x y\u{fffe}",
                true,
                &[]
            ),
            "�x y� �x y�"
        );
        assert_eq!(sub("text", "\u{ffff}x", true, &[]), "text\n\nARGUMENTS: �x");
    }

    #[test]
    fn shorthand_is_single_digit_and_preserves_prices() {
        let args = "a0 a1 a2 a3 a4 a5 a6 a7 a8 a9 a10 a11 a12";
        assert_eq!(
            sub("$12 $01 $9 $ARGUMENTS[12] $ARGUMENTS[01]", args, true, &[]),
            "$12 $01 a9 a12 a1"
        );
        assert_eq!(
            sub(
                "$1 $1.20 $1,000 $1,23 $1,0000 $1. $1.2a $1/2 $1_ $1汉",
                args,
                true,
                &[]
            ),
            "a1 $1.20 $1,000 a1,23 a1,0000 a1. $1.2a a1/2 $1_ a1汉"
        );
    }

    #[test]
    fn native_358_escaped_placeholders_do_not_consume_arguments() {
        let arg_names = names(&["first", "second"]);
        assert_eq!(
            sub(
                r"\$0 \$first \$ARGUMENTS \$ARGUMENTS[0]",
                "a b",
                true,
                &arg_names
            ),
            "$0 $first $ARGUMENTS $ARGUMENTS[0]\n\nARGUMENTS: a b"
        );
        assert_eq!(
            sub(
                r"\\$1 \\\$1 \$first[0] \$firstX \$other \$99 \$0.5",
                "a b",
                true,
                &arg_names
            ),
            r"\\b \\\$1 \$first[0] \$firstX \$other $99 $0.5"
        );
    }

    #[test]
    fn shorthand_followed_by_word_char_does_not_match() {
        // The digit that follows `$1` also counts as a word character.
        assert_eq!(sub("x$12a", "a b c d", false, &[]), "x$12a");
        // `$1a` likewise leaves the text untouched.
        assert_eq!(sub("$1a", "a b", false, &[]), "$1a");
    }

    #[test]
    fn full_arguments_replacement_uses_raw_string() {
        assert_eq!(sub("all=$ARGUMENTS", "a b c", true, &[]), "all=a b c");
        // $ARGUMENTS[0] is consumed before bare $ARGUMENTS, so the bracket form wins.
        assert_eq!(sub("$ARGUMENTS[0]-$ARGUMENTS", "a b", true, &[]), "a-a b");
    }

    // ----- named args & (?!\w) boundary -----

    #[test]
    fn named_args_boundary_negative_lookahead() {
        let argnames = names(&["foo"]);
        // $foo replaced; $foobar (word char after) NOT replaced; $foo[0] (next
        // char `[`) NOT replaced — the `(?![\[\w])` lookahead rejects both.
        assert_eq!(
            sub("$foo $foobar $foo[0]", "X", true, &argnames),
            "X $foobar $foo[0]"
        );
    }

    #[test]
    fn named_args_map_by_position() {
        let argnames = names(&["first", "second"]);
        assert_eq!(
            sub("$first then $second", "alpha beta", true, &argnames),
            "alpha then beta"
        );
        // Missing positional -> empty.
        assert_eq!(sub("$second", "alpha", false, &argnames), "");
    }

    #[test]
    fn named_arguments_are_literal_and_prefer_longest_declared_match() {
        let argnames = names(&["a", "a.b", "a[b", "a)b", "a(b", "a\\", "a", "a-b"]);
        assert_eq!(
            sub(
                r"$a $a.b $aXb $a[b $a)b $a(b $a\ $a-b",
                "one two three four five six seven eight",
                true,
                &argnames
            ),
            "one two $aXb three four five six eight"
        );
        assert_eq!(
            sub(
                "$ARGUMENTS $ARGUMENTS[1]",
                "a b",
                true,
                &names(&["ARGUMENTS"])
            ),
            "a b"
        );
    }

    // ----- appendIfNoPlaceholder -----

    #[test]
    fn append_if_no_placeholder_on_appends_when_no_change() {
        assert_eq!(
            sub("no placeholders here", "a b", true, &[]),
            "no placeholders here\n\nARGUMENTS: a b"
        );
    }

    #[test]
    fn append_if_no_placeholder_off_does_not_append() {
        assert_eq!(
            sub("no placeholders here", "a b", false, &[]),
            "no placeholders here"
        );
    }

    #[test]
    fn append_if_no_placeholder_omits_empty_arguments() {
        // Empty args: no append even though append flag on (TS `&& args` guard).
        assert_eq!(sub("plain", "", true, &[]), "plain");
        // A placeholder present -> content changes -> no append even with text.
        // $1 is index 1 -> the SECOND token ("b"), matching $ARGUMENTS[1].
        assert_eq!(sub("got $1", "a b", true, &[]), "got b");
    }

    #[test]
    fn source_substitution_preserves_unpaired_argument_units() {
        let args = Utf16JsonProjection::root_string(
            "before �".into(),
            vec![
                b'b' as u16,
                b'e' as u16,
                b'f' as u16,
                b'o' as u16,
                b'r' as u16,
                b'e' as u16,
                b' ' as u16,
                0xd800,
            ],
        )
        .unwrap();
        let output = substitute_arguments_source(
            &Utf16JsonProjection::from("$ARGUMENTS"),
            &args,
            false,
            &[],
        )
        .unwrap();
        assert_eq!(
            output.string_units(""),
            Some(vec![
                b'b' as u16,
                b'e' as u16,
                b'f' as u16,
                b'o' as u16,
                b'r' as u16,
                b'e' as u16,
                b' ' as u16,
                0xd800,
            ])
        );
    }

    #[test]
    fn source_substitution_keeps_unmatchable_lone_argument_name() {
        let args = Utf16JsonProjection::from("value");
        let lone_name = Utf16JsonProjection::root_string("�".into(), vec![0xdfff]).unwrap();
        let output = substitute_arguments_source(
            &Utf16JsonProjection::from("prefix $value"),
            &args,
            false,
            &[lone_name],
        )
        .unwrap();
        assert_eq!(output.string_at(""), Some("prefix $value"));
    }

    #[test]
    fn source_substitution_preserves_unpaired_template_units() {
        let marker_candidate = char::from_u32(0xf0000).unwrap().to_string();
        let template = Utf16JsonProjection::root_string(
            format!("before {marker_candidate}� $ARGUMENTS"),
            [
                "before ".encode_utf16().collect::<Vec<_>>(),
                marker_candidate.encode_utf16().collect(),
                vec![0xd800],
                " $ARGUMENTS".encode_utf16().collect(),
            ]
            .concat(),
        )
        .unwrap();
        let output = substitute_arguments_source(
            &template,
            &Utf16JsonProjection::from("run now"),
            false,
            &[],
        )
        .unwrap();
        assert_eq!(
            output.string_units(""),
            Some(
                [
                    "before ".encode_utf16().collect::<Vec<_>>(),
                    marker_candidate.encode_utf16().collect(),
                    vec![0xd800],
                    " run now".encode_utf16().collect()
                ]
                .concat()
            )
        );
    }

    #[test]
    fn lone_template_units_keep_non_word_placeholder_boundaries() {
        let template_units = [
            "$name".encode_utf16().collect::<Vec<_>>(),
            vec![0xd800],
            " $1".encode_utf16().collect(),
            vec![0xdfff],
            " tail".encode_utf16().collect(),
        ]
        .concat();
        let template = Utf16JsonProjection::root_string(
            String::from_utf16_lossy(&template_units),
            template_units,
        )
        .unwrap();
        let output = substitute_arguments_source(
            &template,
            &Utf16JsonProjection::from("value second"),
            false,
            &[Utf16JsonProjection::from("name")],
        )
        .unwrap();
        let expected = [
            "value".encode_utf16().collect::<Vec<_>>(),
            vec![0xd800],
            " second".encode_utf16().collect(),
            vec![0xdfff],
            " tail".encode_utf16().collect(),
        ]
        .concat();
        assert_eq!(output.string_units(""), Some(expected));
    }

    #[test]
    fn session_id_placeholder_left_untouched() {
        // ${LINGXI_SESSION_ID} is not an arg placeholder; substitution ignores it.
        // $1 -> index 1 -> "b".
        let out = sub("id=${LINGXI_SESSION_ID} $1", "a b", true, &[]);
        assert_eq!(out, "id=${LINGXI_SESSION_ID} b");
    }

    // ----- parsed command helper -----

    #[test]
    fn parsed_command_helper_substitutes_positional_and_arguments() {
        let p = crate::parser::parse_slash_command(&"/foo a b c".into()).unwrap();
        // $1 -> index 1 -> "b" (faithful), $ARGUMENTS -> raw "a b c".
        assert_eq!(
            substitute_arguments(&Utf16JsonProjection::from("first=$1 all=$ARGUMENTS"), &p)
                .string_at(""),
            Some("first=b all=a b c")
        );
    }
}
