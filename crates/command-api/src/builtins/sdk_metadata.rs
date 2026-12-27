//! SDK initialize text captured separately from the 2.1.358 interactive menu.
//! These labels never enter the model prompt, product settings or provider routing.
use crate::{CommandSource, SlashCommand, SlashCommandKind};
use std::collections::HashMap;
use std::sync::LazyLock;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Descriptions {
    builtin: HashMap<String, String>,
    bundled: HashMap<String, String>,
}

pub(super) fn reference_config_dir() -> &'static str {
    branding::NATIVE_AGENT_DIRECTORY
        .strip_suffix("/agents")
        .expect("native agent directory")
}

static DESCRIPTIONS: LazyLock<Descriptions> = LazyLock::new(|| {
    let mut labels: Descriptions = serde_json::from_str(include_str!("sdk_descriptions.json"))
        .expect("valid 2.1.358 SDK command labels");
    for text in labels
        .builtin
        .values_mut()
        .chain(labels.bundled.values_mut())
    {
        *text = text
            .replace("{{instruction_file}}", branding::NATIVE_INSTRUCTION_FILE)
            .replace("{{config_dir}}", reference_config_dir())
            .replace("{{host}}", branding::NATIVE_AGENT_HOST);
    }
    labels
});

/// The native SDK has its own descriptions for some shared commands. Require
/// provenance as well as a matching name: a plugin, Mod, workflow, or local
/// skill named like a builtin owns its own text, including raw UTF-16.
#[must_use]
pub fn native_headless_description(command: &SlashCommand) -> Option<&'static str> {
    let name = command.name.string_at("")?;
    if !crate::registry::is_native_builtin_factory(command) || command.native_slash_kind.is_some() {
        return None;
    }
    let descriptions = match (&command.source, &command.kind) {
        (CommandSource::Builtin, SlashCommandKind::Builtin { .. })
            if command.native_catalog_order.is_some() =>
        {
            &DESCRIPTIONS.builtin
        }
        (CommandSource::Bundled, SlashCommandKind::Bundled { .. })
            if command.loaded_from.as_deref() == Some("bundled") =>
        {
            &DESCRIPTIONS.bundled
        }
        _ => return None,
    };
    descriptions.get(name).map(String::as_str)
}
