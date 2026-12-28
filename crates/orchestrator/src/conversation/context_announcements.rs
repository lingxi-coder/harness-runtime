//! Main-thread Or / yi / Br announcements use durable typed attachment rows.
//! The raw sidecar, in visible history order, is the announcement cursor.

use super::*;
use lingxi_core::host::instruction_announcements::{
    context_attachments, instruction_attachment_message,
};
use lingxi_core::host::instructions::InstructionRendering;
use lingxi_core::types::utf16_json::Utf16JsonProjection as Source;

#[derive(Clone)]
pub(crate) struct PreparedContextAnnouncements {
    pub(crate) messages: Vec<ConversationMessage>,
    pub(crate) refresh_reason: &'static str,
    /// Or/pi's outgoing-only scalar envelope captured before compaction.
    pub(crate) inline_context: Option<ConversationMessage>,
}

impl Default for PreparedContextAnnouncements {
    fn default() -> Self {
        Self {
            messages: Vec::new(),
            refresh_reason: "session_start",
            inline_context: None,
        }
    }
}

impl PreparedContextAnnouncements {
    pub(crate) fn reattach(&self, history: &mut Vec<ConversationMessage>) {
        let ids = self
            .messages
            .iter()
            .map(ConversationMessage::id)
            .collect::<HashSet<_>>();
        history.retain(|message| !ids.contains(&message.id()));
        history.extend(self.messages.iter().cloned());
    }
}

pub(crate) fn context_attachment_projection(
    id: MessageId,
    attachment: &lingxi_core::types::utf16_json::Utf16JsonProjection,
) -> ConversationMessage {
    instruction_attachment_message(id, attachment).unwrap_or_else(|| ConversationMessage::System {
        api_system: None,
        id,
        content: "".into(),
        subtype: Some("model_reminder_attachment".into()),
        compact_metadata: None,
        model_fallback: None,
        refusal_fallback: None,
    })
}

/// The SDK records the provider's original alias. Only a native outgoing
/// history copy should replay it using the name in the active catalog.
fn project_headless_agent_alias(
    messages: &mut [ConversationMessage],
    tools: &[lingxi_core::host::SourceToolWireDefinition],
) {
    if !tools.iter().any(|tool| tool.name == "Agent")
        || tools.iter().any(|tool| tool.name == "Task")
    {
        return;
    }
    for message in messages {
        if let ConversationMessage::Assistant { content, .. } = message {
            for block in content {
                if let lingxi_core::types::ContentBlock::ToolUse { name, .. } = block {
                    if name == "Task" {
                        *name = "Agent".into();
                    }
                }
            }
        }
    }
}

fn announcement_row(id: MessageId, text: Vec<u16>) -> ConversationMessage {
    ConversationMessage::api_system(
        id,
        lingxi_core::types::ApiSystemMessage {
            content: vec![lingxi_core::types::ContentBlock::TextJsUtf16 {
                text: String::from_utf16_lossy(&text),
                utf16_code_units: text,
                citations: None,
            }],
            output_config: None,
        },
    )
}

/// The typed sidecar, never the spelling of a user's message, authorizes
/// removing a reminder envelope. Keep the exact text after Mod screening.
fn announcement_body(
    row: &ConversationMessage,
    attachment: &Source,
    desktop: bool,
    native_submit: bool,
) -> Option<Vec<u16>> {
    let ConversationMessage::User {
        is_meta: true,
        content,
        ..
    } = row
    else {
        return None;
    };
    let [block] = content.as_slice() else {
        return None;
    };
    let kind = attachment.string_at("/type")?;
    match kind {
        "environment"
        | "model"
        | "date"
        | "session_context"
        | "deferred_tools_delta"
        | "agent_listing_delta"
        | "mcp_instructions_delta"
        | "skill_listing" => {}
        "total_tokens_reminder" => {}
        "auto_mode" | "side_catalog" if desktop => {}
        "hook_success" if attachment.string_at("/hookEvent") == Some("SessionStart") => {}
        "hook_additional_context"
            if native_submit && ConversationOrchestrator::is_native_submit_context(attachment) => {}
        _ => return None,
    }
    let units = crate::streaming_loop::visible_text_projection(block)?.string_units("")?;
    let opening = "<system-reminder>\n".encode_utf16().collect::<Vec<_>>();
    let closing = "\n</system-reminder>".encode_utf16().collect::<Vec<_>>();
    let units = units.strip_suffix(&[u16::from(b'\n')]).unwrap_or(&units);
    let mut body = units
        .strip_prefix(opening.as_slice())?
        .strip_suffix(closing.as_slice())?
        .to_vec();
    if body.is_empty() {
        return None;
    }
    if kind == "environment" && attachment.at_pointer("/changes").is_none() {
        body.extend(crate::prompt::env_block::HEADLESS_CURL_GUIDANCE.encode_utf16());
    }
    Some(body)
}

#[cfg(test)]
#[test]
fn headless_announcement_requires_a_typed_meta_row_and_preserves_code_units() {
    let date = Source::parse(r#"{"type":"date","date":"2026-12-12"}"#).unwrap();
    let unknown = Source::parse(r#"{"type":"other"}"#).unwrap();
    let text = "<system-reminder>\nexample\n</system-reminder>";
    let user = ConversationMessage::user(MessageId::new(), text.into());
    assert!(announcement_body(&user, &date, true, false).is_none());
    let mut units = "<system-reminder>\n".encode_utf16().collect::<Vec<_>>();
    units.push(0xd800);
    units.extend("\n</system-reminder>".encode_utf16());
    let meta = ConversationMessage::user_meta_js_utf16(
        MessageId::new(),
        String::from_utf16_lossy(&units),
        units,
    );
    assert!(announcement_body(&meta, &unknown, true, false).is_none());
    assert_eq!(
        announcement_body(&meta, &date, false, false),
        Some(vec![0xd800])
    );
}

#[cfg(test)]
#[test]
fn native_submit_announcement_requires_typed_hook_and_meta_message() {
    let source = hooks::additional_context_attachment(
        "UserPromptSubmit",
        "hook-id",
        "UserPromptSubmit",
        &["original".into()],
    );
    let plugin = hooks::additional_context_attachment(
        "prompt.submit",
        "hook-id",
        "UserPromptSubmit",
        &["original".into()],
    );
    let body = "UserPromptSubmit hook additional context: Hook Ω 🌿\nsecond line";
    let text = format!("<system-reminder>\n{body}\n</system-reminder>");
    let user = ConversationMessage::user(MessageId::new(), text.clone());
    let meta = ConversationMessage::user_meta(MessageId::new(), text);
    assert!(announcement_body(&user, &source, false, true).is_none());
    assert!(announcement_body(&meta, &plugin, false, true).is_none());
    assert!(announcement_body(&meta, &source, false, false).is_none());
    assert!(announcement_body(&meta, &source, true, false).is_none());
    assert_eq!(
        announcement_body(&meta, &source, false, true),
        Some(body.encode_utf16().collect())
    );
}

/// Reuse main-thread templates without importing the parent's tool inventory.
pub struct HeadlessChildPrompts(pub crate::config::HeadlessGitSettings);

impl tool_api::registry::HeadlessChildPrompts for HeadlessChildPrompts {
    fn git_instructions(&self) -> bool {
        self.0.instructions_enabled()
    }

    fn git_attribution(&self, model: &str) -> Option<lingxi_core::types::ContentBlock> {
        if !self.git_instructions() {
            return None;
        }
        let (mut row, _) = git_attribution_row(&self.0, model, None)?;
        if !before_catalog(&mut row) {
            return None;
        }
        let ConversationMessage::User { mut content, .. } = row else {
            return None;
        };
        content.pop()
    }

    fn project_builtin(
        &self,
        definition: &mut lingxi_core::host::SourceToolWireDefinition,
        options: &tool_api::tool_trait::PromptOptions,
        system_turns: bool,
        monitor: bool,
        shell_search: bool,
    ) {
        if !tool_api::prompt_uses_rewrite(options) {
            native_catalog::project_live_prompt(
                definition,
                tool_api::prompt_uses_lean(options),
                monitor,
                shell_search,
            );
        }
        native_catalog::project_reminder_format(definition, system_turns);
    }
}

/// Native stores the two attribution strings separately from the rendered
/// reminder. Compare their exact UTF-16 values, never user-visible prose.
fn git_attribution_row(
    settings: &crate::config::HeadlessGitSettings,
    model: &str,
    prior: Option<&Source>,
) -> Option<(ConversationMessage, Source)> {
    let configured = settings.attribution.as_ref();
    let disabled = configured.is_none() && settings.include_co_authored_by == Some(false);
    let (default_commit, default_pr) = if disabled {
        (String::new(), "")
    } else {
        branding::native_git_attribution_defaults(
            crate::prompt::env_meta::marketing_name_for_model(model),
        )
    };
    let commit = configured
        .and_then(|a| a.commit.clone())
        .unwrap_or_else(|| default_commit.into());
    let pr = configured
        .and_then(|a| a.pr.clone())
        .unwrap_or_else(|| default_pr.into());
    let commit_units = commit.string_units("")?;
    let pr_units = pr.string_units("")?;
    let clear = commit_units.is_empty() && pr_units.is_empty();
    if prior.map_or(clear, |last| {
        last.string_units("/commit").as_deref() == Some(commit_units.as_slice())
            && last.string_units("/pr").as_deref() == Some(pr_units.as_slice())
    }) {
        return None;
    }
    let mut units = "<system-reminder>\n".encode_utf16().collect::<Vec<_>>();
    units.extend(branding::native_git_attribution_preamble(clear).encode_utf16());
    for (label, value) in [
        ("\n- End git commit messages with:\n", commit_units),
        ("\n- End pull request descriptions with:\n", pr_units),
    ] {
        if !value.is_empty() {
            units.extend(label.encode_utf16());
            units.extend(value);
        }
    }
    units.extend("\n</system-reminder>".encode_utf16());
    let message = ConversationMessage::user_meta_js_utf16(
        MessageId::new(),
        String::from_utf16_lossy(&units),
        units,
    );
    let payload = Source::object(vec![
        ("type".into(), "remote_session_change".into()),
        ("url".into(), Source::plain(serde_json::Value::Null)),
        ("commit".into(), commit),
        ("pr".into(), pr),
        (
            "sendUserFileHint".into(),
            Source::plain(serde_json::json!(false)),
        ),
        (
            "managedCommit".into(),
            Source::plain(serde_json::json!(false)),
        ),
        ("managedPr".into(), Source::plain(serde_json::json!(false))),
    ])
    .expect("typed attribution attachment");
    Some((message, payload))
}

#[test]
fn headless_git_uses_typed_values_for_resume_customization_and_clearing() {
    let model = "claude-sonnet-5-5";
    let mut settings = crate::config::HeadlessGitSettings::default();
    let (message, payload) = git_attribution_row(&settings, model, None).unwrap();
    assert!(message.is_meta());
    assert_eq!(
        payload.string_at("/commit"),
        Some("Co-Authored-By: Claude Sonnet 5.5 <noreply@anthropic.com>")
    );
    assert!(git_attribution_row(&settings, model, Some(&payload)).is_none());
    assert!(git_attribution_row(&settings, "claude-haiku-4-5", Some(&payload)).is_some());
    for (id, byline) in [
        ("claude-3-5-haiku", "Haiku 3.5"),
        ("claude-3-5-sonnet", "Sonnet 3.5"),
        ("claude-3-7-sonnet", "Sonnet 3.7"),
    ] {
        let (_, git) = git_attribution_row(&settings, id, None).unwrap();
        assert_eq!(
            git.string_at("/commit").unwrap(),
            format!("Co-Authored-By: Claude {byline} <noreply@anthropic.com>")
        );
    }
    settings.include_co_authored_by = Some(false);
    assert!(git_attribution_row(&settings, model, None).is_none());
    let (clear, empty) = git_attribution_row(&settings, model, Some(&payload)).unwrap();
    assert!(clear
        .text_content()
        .contains(branding::native_git_attribution_preamble(true)));
    assert!(git_attribution_row(&settings, model, Some(&empty)).is_none());
    settings.attribution = Some(lingxi_core::settings::schema::Attribution {
        commit: Some(Source::parse(r#""custom\ud800""#).unwrap()),
        pr: Some(Source::from("")),
    });
    let (custom, value) = git_attribution_row(&settings, model, Some(&empty)).unwrap();
    let text = crate::request_context::rendered_system_message(&custom).unwrap();
    assert!(text.string_units("/0/content").unwrap().contains(&0xd800));
    assert!(!custom
        .text_content()
        .contains("End pull request descriptions"));
    assert!(git_attribution_row(&settings, model, Some(&value)).is_none());
}

/// A typed catalog follows the Git block without the usual text-to-user
/// separator. Preserve the serialized line ending only in the outgoing copy.
fn before_catalog(message: &mut ConversationMessage) -> bool {
    let ConversationMessage::User { content, .. } = message else {
        return false;
    };
    let [block] = content.as_mut_slice() else {
        return false;
    };
    let Some(mut units) = crate::streaming_loop::visible_text_projection(block)
        .and_then(|text| text.string_units(""))
    else {
        return false;
    };
    if !units.ends_with(&[b'\n' as u16]) {
        units.push(b'\n' as u16);
        *block = lingxi_core::types::ContentBlock::TextJsUtf16 {
            text: String::from_utf16_lossy(&units),
            utf16_code_units: units,
            citations: None,
        };
    }
    true
}

impl ConversationOrchestrator {
    /// Use the selected route and final visible tool pool. Keep prior rows in
    /// the transcript but omit them from non-native request copies.
    pub(crate) async fn project_headless_git(
        &self,
        messages: &mut Vec<ConversationMessage>,
        staged: &mut Vec<(ConversationMessage, Source)>,
        model: &str,
        profile: Option<&str>,
        tools: &[lingxi_core::host::SourceToolWireDefinition],
    ) {
        let desktop = self.native_desktop_prompt(model, profile);
        // A child inherits the parent's attribution with its frozen history.
        // Its foreground-only shell does not publish a new Git policy.
        if desktop && self.side_chat {
            return;
        }
        let admitted = !self.config.bare
            && (desktop || self.use_headless_tools_for(model, profile))
            && tools.iter().any(|tool| tool.name == "Bash")
            && self.config.headless_git.instructions_enabled();
        let mut prior = None;
        let mut first_catalog = None;
        {
            let attachments = self
                .transcript
                .model_reminder_attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            messages.retain(|row| {
                let Some(payload) = attachments.get(&row.id()) else {
                    return true;
                };
                match payload.string_at("/type") {
                    Some("remote_session_change") => {
                        prior = Some(payload.clone());
                        admitted
                    }
                    Some(
                        "agent_listing_delta"
                        | "skill_listing"
                        | "mcp_instructions_delta"
                        | "deferred_tools_delta",
                    ) if row.is_meta() => {
                        first_catalog.get_or_insert(row.id());
                        true
                    }
                    _ => true,
                }
            });
        }
        if !admitted {
            return;
        }
        // A continuation after a tool result must not introduce a second row.
        let start = messages
            .iter()
            .rposition(|m| matches!(m, ConversationMessage::Assistant { .. }))
            .map_or(0, |index| index + 1);
        let Some(relative) = messages[start..].iter().position(|row| matches!(row,
            ConversationMessage::User { is_meta: false, api_message_override: None, content, .. }
            if !content.iter().any(|block| matches!(block, lingxi_core::types::ContentBlock::ToolResult { .. }))
        )) else { return };
        let Some((message, payload)) =
            git_attribution_row(&self.config.headless_git, model, prior.as_ref())
        else {
            return;
        };
        if let Some(mut rendered) = self
            .mod_prompt_attachment(
                "remote_session_change",
                message.clone(),
                serde_json::json!({"kind":"engine"}),
            )
            .await
        {
            // Prefer the real user, after invisible session rows. In the
            // grouped layout the Git block precedes any extra host catalogs.
            // A typed attachment joins without the normal user-text newline.
            let user = start + relative;
            let index = first_catalog
                .filter(|_| start == 0 && self.api.uses_headless_announcement_row(model, profile))
                .and_then(|id| messages[..user].iter().position(|m| m.id() == id))
                .filter(|_| before_catalog(&mut rendered))
                .unwrap_or(user);
            messages.insert(index, rendered);
        }
        staged.push((message, payload));
    }

    /// Group the initial announcements on the outgoing copy. The stored
    /// source rows and their UUIDs remain available for resume and retries.
    pub(crate) fn project_request_announcements(
        &self,
        messages: &mut Vec<ConversationMessage>,
        staged: &[(ConversationMessage, Source)],
        model: &str,
        profile: Option<&str>,
        policy: &lingxi_core::host::prompt_policy::ResolvedPromptPolicy,
        tools: &[lingxi_core::host::SourceToolWireDefinition],
    ) {
        let desktop = self.native_desktop_prompt(model, profile) && policy.reminders.is_native();
        if self.config.bare || !(self.config.print || desktop) {
            return;
        }
        let headless =
            !desktop && policy.tools.is_native() && self.use_headless_tools_for(model, profile);
        if headless {
            project_headless_agent_alias(messages, tools);
        }
        let grouped = if desktop {
            // Text announcements do not require per-turn effort controls.
            !llm_runtime::model::thinking_binding_controls::native_disable_experimental_betas(
                std::env::var_os("CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS").as_deref(),
            ) && self
                .api
                .supports_native_mid_conversation_system(model, profile)
                && lingxi_llm_client::providers::anthropic::supports_system_text(
                    &policy.target.request_model,
                )
        } else {
            self.api.uses_headless_announcement_row(model, profile)
        };
        if !grouped && !desktop && !self.use_headless_tools_for(model, profile) {
            return;
        }
        let native_submit = grouped && !desktop && self.output.wants_native_stream_frames();
        let tagged = desktop && policy.target.canonical_model == "claude-sonnet-5";
        let end = messages
            .iter()
            .position(|m| matches!(m, ConversationMessage::Assistant { .. }))
            .unwrap_or(messages.len());
        let Some(user) = messages[..end]
            .iter()
            .rfind(|m| {
                matches!(
                    m,
                    ConversationMessage::User {
                        is_meta: false,
                        api_message_override: None,
                        ..
                    }
                )
            })
            .map(ConversationMessage::id)
        else {
            return;
        };
        let sources = self
            .transcript
            .model_reminder_attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // On text-capable headless routes the token countdown after a tool
        // result is a separate system turn. Only reframe a typed attachment
        // on this request copy, never the persisted row or a user lookalike.
        if grouped && !desktop {
            for row in &mut messages[end..] {
                let Some(source) = sources
                    .get(&row.id())
                    .filter(|s| s.string_at("/type") == Some("total_tokens_reminder"))
                else {
                    continue;
                };
                if let Some(body) = announcement_body(row, source, false, false) {
                    *row = announcement_row(row.id(), body);
                }
            }
        }
        let mut ids = HashSet::new();
        let mut first = None;
        let mut sections = Vec::new();
        for row in &mut messages[..end] {
            let id = row.id();
            let source = sources.get(&id).or_else(|| {
                staged
                    .iter()
                    .find(|(msg, _)| msg.id() == id)
                    .map(|(_, payload)| payload)
            });
            let Some(mut body) =
                source.and_then(|payload| announcement_body(row, payload, desktop, native_submit))
            else {
                continue;
            };
            if headless
                && tools.is_empty()
                && source.is_some_and(|s| {
                    s.string_at("/type") == Some("environment")
                        && s.at_pointer("/changes").is_none()
                })
            {
                body.extend("\n - You have no tools that can run commands or read or write files. The only exception is a tool that your instructions describe together with the text to write to call it.".encode_utf16());
            }
            if !grouped {
                // Haiku and earlier models keep each reminder inline. The
                // environment guidance is the same on both wire layouts.
                if source.is_some_and(|s| s.string_at("/type") == Some("environment")) {
                    let mut units = "<system-reminder>\n".encode_utf16().collect::<Vec<_>>();
                    units.extend(body);
                    units.extend("\n</system-reminder>".encode_utf16());
                    if let ConversationMessage::User { content, .. } = row {
                        content[0] = lingxi_core::types::ContentBlock::TextJsUtf16 {
                            text: String::from_utf16_lossy(&units),
                            utf16_code_units: units,
                            citations: None,
                        };
                    }
                }
                continue;
            }
            if !ids.insert(id) {
                continue;
            }
            // Native groups the initial catalog with the environment. Its
            // order is independent of discovery and attachment commit order.
            let order = match source.and_then(|s| s.string_at("/type")) {
                Some("deferred_tools_delta" | "side_catalog") => 1,
                Some("agent_listing_delta") => 2,
                Some("mcp_instructions_delta") => 3,
                Some("skill_listing") => 4,
                Some("auto_mode") => 5,
                Some("total_tokens_reminder") => 6,
                Some("hook_additional_context") => 7,
                Some("date") => 8,
                _ => 0,
            };
            first.get_or_insert(id);
            sections.push((order, body));
        }
        drop(sources);
        let Some(id) = first else { return };
        sections.sort_by_key(|(order, _)| *order);
        let mut text = Vec::new();
        for (_, body) in sections {
            if !text.is_empty() {
                text.extend("\n\n".encode_utf16());
            }
            if tagged {
                text.extend("<system-reminder>\n".encode_utf16());
            }
            text.extend(body);
            if tagged {
                text.extend("\n</system-reminder>".encode_utf16());
            }
        }
        messages.retain(|row| !ids.contains(&row.id()));
        // Announcements must immediately precede the first assistant turn.
        // A restored Desktop prefix can include older, untyped meta rows
        // after the original user. Leave their contents and order intact.
        let index = if desktop {
            messages
                .iter()
                .position(|row| matches!(row, ConversationMessage::Assistant { .. }))
                .unwrap_or(messages.len())
        } else {
            messages
                .iter()
                .position(|row| row.id() == user)
                .expect("retained user")
                + 1
        };
        messages.insert(index, announcement_row(id, text));
    }

    pub(crate) async fn current_context_rendering(&self) -> InstructionRendering {
        if self.config.context_rendering == InstructionRendering::Inline {
            return InstructionRendering::Inline;
        }
        if telemetry::feature_flags::flag_bool("tengu_foamy_spring", true) {
            if self.prompt_snapshot_resume() {
                return self
                    .prompt_runtime
                    .context_rendering_hint
                    .lock()
                    .await
                    .unwrap_or(InstructionRendering::Announced);
            }
            if let Some(rendering) = self
                .prompt_runtime
                .prompt_snapshot
                .lock()
                .await
                .as_ref()
                .and_then(|snapshot| snapshot.context_rendering)
            {
                return rendering;
            }
            // A bundle migration discards the cached prompt body and permits
            // recording its replacement. The admitted profile's context lane
            // remains independent of that cache lifetime.
            if let Some(rendering) = *self.prompt_runtime.context_rendering_hint.lock().await {
                return rendering;
            }
        }
        self.config.context_rendering
    }

    pub(crate) async fn uses_announced_context(&self) -> bool {
        self.current_context_rendering().await == InstructionRendering::Announced
    }

    #[cfg(test)]
    pub(crate) async fn context_announcement_messages(&self) -> Vec<ConversationMessage> {
        // This loads the host's eager descriptor snapshot and all existing
        // userContext producers once; the scalar projection is for inline only.
        self.additional_context_message()
            .await
            .expect("settings source must resolve before rendering context announcements");
        self.context_announcements_from_frozen_snapshot().await
    }

    /// PTL returns to the native outer query loop: Br runs again on the new
    /// history, while Or's eager file snapshot remains frozen for that query.
    #[cfg(test)]
    pub(crate) async fn context_announcements_from_frozen_snapshot(
        &self,
    ) -> Vec<ConversationMessage> {
        self.context_announcements_from_frozen_with_reason(
            self.frozen_instruction_refresh_reason().as_str(),
        )
        .await
    }

    pub(crate) async fn context_announcements_from_frozen_with_reason(
        &self,
        reason: &str,
    ) -> Vec<ConversationMessage> {
        let history = self.session.lock().await.model_context_history();
        let mut messages = Vec::new();
        for (projection, attachment) in self
            .context_announcement_rows_for_history(&history, reason)
            .await
        {
            messages.push(self.persist_model_reminder(projection, attachment).await);
        }
        messages
    }

    pub(crate) fn context_attachment_history(
        &self,
        history: &[ConversationMessage],
    ) -> Vec<lingxi_core::types::utf16_json::Utf16JsonProjection> {
        let attachments = self
            .transcript
            .model_reminder_attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        history
            .iter()
            .filter_map(|message| attachments.get(&message.id()).cloned())
            .collect()
    }

    pub(crate) async fn context_announcement_rows_for_history(
        &self,
        history: &[ConversationMessage],
        reason: &str,
    ) -> Vec<(
        ConversationMessage,
        lingxi_core::types::utf16_json::Utf16JsonProjection,
    )> {
        if self.config.bare || self.is_persistent_app_chat() {
            return Vec::new();
        }
        let mut context = self.instruction_context_snapshot().await;
        context.announcement_history = self.context_attachment_history(history);
        let toggle = self
            .memory_toggle_announcement(&context.announcement_history)
            .await;
        if context.rendering == InstructionRendering::Inline {
            return toggle.into_iter().collect();
        }
        // Jn freezes the git snapshot already announced in this history chain.
        // A new chain uses the existing host git-status seam.
        let prior_context = context
            .announcement_history
            .iter()
            .rev()
            .find(|attachment| attachment.string_at("/type") == Some("session_context"))
            .filter(|attachment| {
                lingxi_core::host::instruction_announcements::is_valid_context_attachment(
                    attachment,
                )
            })
            .and_then(|attachment| attachment.at_pointer("/context"));
        let git = if self.config.exclude_dynamic_system_prompt_sections {
            None
        } else if let Some(prior_context) = prior_context {
            prior_context
                .get_property("gitStatus")
                .and_then(|value| value.code_units())
                .map(|units| {
                    lingxi_core::types::utf16_json::Utf16JsonProjection::root_string(
                        String::from_utf16_lossy(units),
                        units.to_vec(),
                    )
                    .expect("git status display matches source units")
                })
        } else {
            let probe_cwd = self.prompt_probe_cwd(&self.session_cwd.cwd());
            self.cached_git_status(&probe_cwd).await.1.map(|block| {
                let text = block
                    .strip_prefix("gitStatus: ")
                    .unwrap_or(&block)
                    .to_owned();
                lingxi_core::types::utf16_json::Utf16JsonProjection::from(text)
            })
        };
        context
            .remove_user_context_text("gitStatus")
            .expect("userContext remains an object");
        if let Some(git) = git {
            context
                .set_user_context_text("gitStatus", git)
                .expect("userContext remains an object");
        }
        let date = crate::prompt::env_meta::current_date_string();
        context
            .set_user_context_text("currentDate", format!("Today's date is {date}."))
            .expect("userContext remains an object");
        // Capture the exact request context for a subsequent explicit fork.
        if let Some(stored) = self
            .prompt_runtime
            .instruction_context
            .lock()
            .await
            .as_mut()
        {
            stored.user_context.clone_from(&context.user_context);
        }
        if matches!(reason, "auto_memory_off" | "auto_memory_back_on")
            && self.frozen_native_memory_protocol().await.is_some()
        {
            // Toggling the store is not a file edit. Compare only the
            // instruction files that can actually have changed. This copy is
            // used for deltas only; the live context still honors the switch.
            use lingxi_core::host::instruction_announcements::recover_instruction_files;
            use lingxi_core::host::instructions::InstructionFileType;
            if let Some(files) = &mut context.eager_instructions {
                files.retain(|file| file.kind != InstructionFileType::AutoMem);
                if let Some(previous) = recover_instruction_files(&context.announcement_history) {
                    files.extend(
                        previous
                            .into_iter()
                            .filter(|file| file.kind == InstructionFileType::AutoMem),
                    );
                }
            }
        }
        context_attachments(&context, &date, reason)
            .into_iter()
            .map(|attachment| {
                (
                    context_attachment_projection(MessageId::new(), &attachment),
                    attachment,
                )
            })
            .chain(toggle)
            .collect()
    }
}
