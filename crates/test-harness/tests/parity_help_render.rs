//! Static product help has no live registry, selected model or account.
//! Project the 2.1.358 interactive labels onto its supported commands, keeping
//! the product's host-bound rows, provider-aware descriptions and layout.
use command_api::builtin_support::help_render::render_help_screen;
use std::collections::BTreeMap;

const LEGACY: &str = include_str!("../src/parity/fixtures/parity_help_screen.txt");
const INTERACTIVE: &str = include_str!("../src/parity/fixtures/interactive_commands_358.txt");

fn product_branded_golden() -> String {
    let mut rows: BTreeMap<_, _> = LEGACY
        .lines()
        .skip(1)
        .map(|line| {
            let (name, description) = line.trim_start().split_once(' ').unwrap();
            (name, description.trim_start().to_owned())
        })
        .collect();
    assert_eq!(rows.len(), 76);
    for name in ["/login", "/logout", "/agents", "/workflows"] {
        assert!(rows.remove(name).is_some());
    }
    let mut measured = 0;
    for line in INTERACTIVE.lines() {
        let (name, description) = line.split_once('\t').unwrap();
        if !rows.contains_key(name) && name != "/auto-mode-setup" {
            // Bundled prompts, account-only and terminal-only commands are
            // listed by the live host rather than this static builtin table.
            continue;
        }
        let label = match name {
            // No distribution checks, subscription-specific fast model,
            // upstream feedback destination or live model in this renderer.
            "/doctor" | "/fast" | "/feedback" | "/model" => continue,
            "/btw" | "/goal" => description.replace("Claude", branding::PRODUCT_NAME),
            "/init" | "/memory" => {
                description.replace(branding::NATIVE_INSTRUCTION_FILE, branding::MEMORY_FILE)
            }
            "/insights" | "/plugin" | "/powerup" | "/stickers" | "/team-onboarding" => {
                description.replace(branding::NATIVE_AGENT_HOST, branding::PRODUCT_NAME)
            }
            _ => description.to_owned(),
        };
        rows.insert(name, label);
        measured += 1;
    }
    assert_eq!(measured, 54);
    assert_eq!(rows.len(), 73);
    let mut expected = String::from("Commands:\n");
    for (name, description) in rows {
        expected.push_str(&format!("  {name:<20}  {description}\n"));
    }
    expected
}

#[test]
fn render_help_screen_matches_native_golden_with_product_projection() {
    assert_eq!(render_help_screen(), product_branded_golden());
}

#[test]
fn captured_interactive_rows_are_complete_unique_and_sorted() {
    let names: Vec<_> = INTERACTIVE
        .lines()
        .map(|line| line.split_once('\t').unwrap().0)
        .collect();
    assert_eq!(names.len(), 80);
    assert!(names.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(names.contains(&"/auto-mode-setup"));
    assert!(!names.contains(&"/agents"));
    assert!(names.contains(&"/code-review"));
    assert!(!names.contains(&"/review"));
}

#[test]
fn product_projection_preserves_host_commands_and_omits_hidden_rows() {
    use command_api::builtin_support::names::{
        CORRECT_BY_DESIGN_STUBS, HIDDEN_PALETTE_COMMANDS, STATICALLY_DISABLED_COMMANDS,
        USAGE_CREDITS_BNR_GATED,
    };
    let screen = render_help_screen();
    assert!(screen.starts_with("Commands:\n"));
    assert_eq!(screen.matches('\n').count(), 74);
    for name in ["team-onboarding", "auto-mode-setup", "voice", "desktop"] {
        assert!(screen.contains(&format!("  /{name} ")));
    }
    for name in HIDDEN_PALETTE_COMMANDS
        .iter()
        .copied()
        .chain(USAGE_CREDITS_BNR_GATED.iter().copied())
        .chain(STATICALLY_DISABLED_COMMANDS.iter().copied())
        .chain(CORRECT_BY_DESIGN_STUBS.iter().map(|(n, _)| *n))
        .chain(["login", "logout"])
    {
        assert!(
            !screen.contains(&format!("  /{name} ")),
            "unexpected /{name}"
        );
    }
}
