//! Account skills are prompt text held in the live registry. They are never
//! parsed as local frontmatter, executable templates or paths.
use crate::model::{
    source_concat, BundledPromptFn, CommandSource, NativeCommandType, PromptPart, SlashCommand,
    SlashCommandKind,
};
use crate::CommandRegistry;
use lingxi_core::types::{utf16_json::Utf16JsonProjection, SettingsScope};
use serde::Deserialize;
use std::{collections::HashSet, sync::Arc};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountSkill {
    name: String,
    description: String,
    body: String,
}

struct Instructions(String);
impl BundledPromptFn for Instructions {
    fn activation_definition_digest(&self) -> Option<[u8; 32]> {
        Some(lingxi_core::host::invoked_skills::definition_digest(
            &self.0.clone().into(),
        ))
    }

    fn skip_shell_expansion(&self) -> bool {
        true
    }

    fn build(&self, args: &Utf16JsonProjection) -> Utf16JsonProjection {
        if args.string_units("").is_some_and(|s| s.is_empty()) {
            return self.0.clone().into();
        }
        source_concat([
            PromptPart::Text(&self.0),
            PromptPart::Text("\n\n"),
            PromptPart::Source(args),
        ])
    }
}

impl SlashCommand {
    /// The in-memory account definition, without invocation arguments. No
    /// general bundled prompt builder may run when validating an activation.
    pub fn account_instruction_text(&self) -> Option<Utf16JsonProjection> {
        match &self.kind {
            SlashCommandKind::Bundled {
                prompt_fn: Some(f), ..
            } if self.loaded_from.as_deref() == Some("syncedSkills") => Some(f.build(&"".into())),
            _ => None,
        }
    }
}

impl CommandRegistry {
    /// Only a desktop host with user customizations enabled may opt in.
    pub fn allow_account_skills(&mut self) {
        self.account_skills.get_or_insert_with(Vec::new);
    }

    /// Replace one account snapshot under the registry's write lock. Invalid
    /// entries fail the entire update. Empty snapshots revoke all account skills.
    pub fn replace_account_skills(&mut self, payload: &str) -> Result<(), &'static str> {
        let Some(active) = &mut self.account_skills else {
            return Ok(());
        };
        const INVALID: &str = "Invalid account skill snapshot";
        if payload.len() > 512 * 1024 {
            return Err(INVALID);
        }
        let entries = serde_json::from_str::<Vec<AccountSkill>>(payload).map_err(|_| INVALID)?;
        if entries.len() > 64 {
            return Err(INVALID);
        }
        let mut names = HashSet::new();
        let mut commands = Vec::with_capacity(entries.len());
        for AccountSkill {
            name,
            description,
            body,
        } in entries
        {
            if !(1..=64).contains(&name.len())
                || !name.bytes().enumerate().all(|(i, byte)| {
                    byte.is_ascii_lowercase() || byte.is_ascii_digit() || (i > 0 && byte == b'-')
                })
                || !names.insert(name.clone())
                || description.trim().is_empty()
                || description.len() > 1024
                || description.chars().any(char::is_control)
                || body.trim().is_empty()
                || body.len() > 128 * 1024
                || body.contains('\0')
            {
                return Err(INVALID);
            }
            let short: Utf16JsonProjection = name.clone().into();
            commands.push(SlashCommand {
                name: format!("lingxi-skills:{name}").into(),
                unqualified_name: Some(short),
                description: format!("{description} (lingxi.ai)").into(),
                has_user_specified_description: true,
                source: CommandSource::Settings(SettingsScope::User),
                native_source: Some("userSettings".into()),
                loaded_from: Some("syncedSkills".into()),
                user_invocable: Some(true),
                native_type: Some(NativeCommandType::Prompt),
                content_length: Some(body.len()),
                kind: SlashCommandKind::Bundled {
                    frontmatter: Default::default(),
                    prompt_fn: Some(Arc::new(Instructions(body))),
                },
                ..Default::default()
            });
        }
        *active = commands;
        self.invalidate_snapshot();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const SNAPSHOT: &str =
        r#"[{"name":"report","description":"Summarize","body":"!\u0060example\u0060"}]"#;

    #[test]
    fn account_prompts_are_opt_in_literal_and_revocable() {
        let mut reg = CommandRegistry::new();
        reg.replace_account_skills(SNAPSHOT).unwrap();
        assert!(reg.list_all().is_empty());
        reg.allow_account_skills();
        reg.replace_account_skills(SNAPSHOT).unwrap();
        let command = reg.resolve(&"report".into()).unwrap();
        assert_eq!(command.name.string_at(""), Some("lingxi-skills:report"));
        let SlashCommandKind::Bundled {
            frontmatter,
            prompt_fn: Some(prompt),
        } = &command.kind
        else {
            panic!("missing prompt")
        };
        assert!(prompt.skip_shell_expansion());
        assert_eq!(
            prompt.activation_definition_digest(),
            command.activation_definition_digest()
        );
        assert_eq!(
            command.activation_definition_digest(),
            Some(lingxi_core::host::invoked_skills::definition_digest(
                &prompt.build(&"".into())
            ))
        );
        assert!(frontmatter.model.is_none() && frontmatter.allowed_tools.is_none());
        assert_eq!(
            prompt.build(&"sample".into()).string_at(""),
            Some("!`example`\n\nsample")
        );
        assert!(reg
            .replace_account_skills(&SNAPSHOT.replace("report", "../bad"))
            .is_err());
        assert_eq!(reg.list_all().len(), 1);
        reg.replace_account_skills("[]").unwrap();
        assert!(reg.resolve(&"report".into()).is_none());
    }

    #[test]
    fn local_commands_win_even_when_added_after_the_account_snapshot() {
        let mut reg = CommandRegistry::new();
        reg.allow_account_skills();
        reg.replace_account_skills(SNAPSHOT).unwrap();
        reg.register_command(SlashCommand {
            name: "report".into(),
            loaded_from: Some("skills".into()),
            ..Default::default()
        });
        assert_eq!(
            reg.resolve(&"report".into())
                .unwrap()
                .loaded_from
                .as_deref(),
            Some("skills")
        );
        assert!(reg.resolve(&"lingxi-skills:report".into()).is_some());
        reg.unregister_loaded_from("skills");
        assert_eq!(
            reg.resolve(&"report".into())
                .unwrap()
                .loaded_from
                .as_deref(),
            Some("syncedSkills")
        );
    }
}
