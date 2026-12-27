//! Composer argument counts use the same grammar as slash command expansion.

// The protocol-only client can be built without pulling in command handlers or
// the orchestrator. Share only the dependency-free UTF-16 lexer.
#[path = "../../command-api/src/argument_words.rs"]
mod argument_words;

/// Count typed command arguments to select the remaining positional hints.
#[cfg_attr(feature = "uniffi", uniffi::export)]
#[must_use]
pub fn slash_command_argument_count(args: String) -> Option<u32> {
    let units = args.encode_utf16().collect::<Vec<_>>();
    u32::try_from(argument_words::split(&units).len()).ok()
}

#[cfg(test)]
mod tests {
    use super::slash_command_argument_count;

    #[test]
    fn native_358_argument_counter_matches_prompt_expansion() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../docs/parity/slash-arguments-2.1.358.json"
        ))
        .unwrap();
        for case in fixture["argumentCases"].as_array().unwrap() {
            let input = case["input"].as_str().unwrap();
            let expected = case["count"].as_u64().unwrap() as u32;
            assert_eq!(
                slash_command_argument_count(input.into()),
                Some(expected),
                "{input:?}"
            );
        }
    }

    #[test]
    fn native_358_interactive_progressive_hints() {
        // Remaining bracketed names observed in a clean 2.1.358 PTY with a
        // six-argument skill after typing the final space.
        for (typed, consumed) in [
            ("", 0),
            ("\u{00a0} ", 0),
            ("abc\\ def ", 1),
            ("one; two ", 2),
            ("A=B foo ", 2),
            ("a 'b c ", 2),
            ("a && b ", 3),
            ("a | b ", 3),
            ("a # issue ", 3),
            ("a >out b ", 3),
            ("a *.ts foo ", 3),
        ] {
            assert_eq!(
                slash_command_argument_count(typed.into()),
                Some(consumed),
                "{typed:?}"
            );
        }
    }
}
