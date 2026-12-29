//! On-demand topics for the compiled-in LingXi product guide.
//!
//! Uses the existing bundled prompt path: no filesystem, network, device
//! probes or privileged host dispatcher are needed to read a topic.

use lingxi_core::types::utf16_json::Utf16JsonProjection;
use serde::Deserialize;
use std::sync::LazyLock;

#[derive(Deserialize)]
struct Workflow {
    topic: String,
    page: String,
    section: String,
    queries: Vec<String>,
    #[serde(default)]
    contexts: Vec<String>,
    #[serde(default)]
    refinements: Vec<Refinement>,
}

#[derive(Deserialize)]
struct Refinement {
    section: String,
    qualifiers: Vec<String>,
}

// The website imports this same index from its pinned Harness revision.
static WORKFLOWS: LazyLock<Vec<Workflow>> = LazyLock::new(|| {
    let mut workflows: Vec<Workflow> =
        serde_json::from_str(include_str!("lingxi-api/workflows.json")).expect("bundled workflows");
    for workflow in &mut workflows {
        for query in &mut workflow.queries {
            *query = query
                .replace("{{product_name}}", branding::PRODUCT_NAME)
                .replace("{{product_name_zh}}", branding::PRODUCT_NAME_ZH);
        }
        // Contexts and qualifiers are only used as search keys.
        for context in &mut workflow.contexts {
            *context = workflow_key(context);
        }
        for refinement in &mut workflow.refinements {
            for qualifier in &mut refinement.qualifiers {
                *qualifier = workflow_key(qualifier);
            }
        }
    }
    workflows
});

// Keep ASCII words whole and match Han characters with or without surrounding
// whitespace. Padding makes substring searches respect both word boundaries.
fn workflow_key(text: &str) -> String {
    let mut key = String::new();
    let mut in_ascii_word = false;
    for ch in text.chars().flat_map(char::to_lowercase) {
        let ascii_word = ch.is_ascii_alphanumeric();
        if ch.is_alphanumeric() || ch == '@' {
            if !(ascii_word && in_ascii_word) {
                key.push(' ');
            }
            key.push(ch);
        }
        in_ascii_word = ascii_word;
    }
    key.push(' ');
    key
}

static WORKFLOW_PHRASES: LazyLock<Vec<(String, &Workflow)>> = LazyLock::new(|| {
    let mut phrases: Vec<_> = WORKFLOWS
        .iter()
        .flat_map(|workflow| {
            workflow
                .queries
                .iter()
                .map(move |q| (workflow_key(q), workflow))
        })
        .collect();
    // Stable ties follow the shared index order on both surfaces.
    phrases.sort_by_cached_key(|(key, _)| std::cmp::Reverse(key.chars().count()));
    phrases
});

fn question_key(units: &[u16]) -> Option<String> {
    let question = String::from_utf16(units).ok()?;
    let first_word = question.split_whitespace().next()?;
    if first_word.starts_with(['/', '\\', '.'])
        || question.contains("://")
        || question.contains("/../")
    {
        return None;
    }
    Some(workflow_key(&question))
}

fn alias_keys(aliases: &[&str]) -> Vec<String> {
    aliases.iter().map(|alias| workflow_key(alias)).collect()
}

// Device setup has an offline reference but no corresponding handbook section.
// Keep its aliases out of the shared website index.
static DEVICE_ALIASES: LazyLock<Vec<String>> = LazyLock::new(|| {
    alias_keys(&[
        "computer use",
        "computeruse",
        "android_use",
        "ios_use",
        "应用控制",
        "应用操作服务",
        "电脑控制",
        "手机操控",
        "屏幕操控",
        "控制手机应用",
    ])
});

static PLATFORM_ALIASES: LazyLock<Vec<(&str, Vec<String>)>> = LazyLock::new(|| {
    vec![
        (
            "Android",
            alias_keys(&["android", "安卓", "google play", "应用操作服务"]),
        ),
        ("iOS", alias_keys(&["ios", "iphone", "ipad"])),
        (
            "Desktop",
            alias_keys(&["desktop", "mac", "macos", "桌面", "电脑端"]),
        ),
        ("Web", alias_keys(&["web", "网页端", "网页版"])),
        ("CLI", alias_keys(&["cli", "命令行", "终端版"])),
    ]
});

fn contains_alias(key: &str, aliases: &[String]) -> bool {
    aliases.iter().any(|alias| key.contains(alias))
}

fn workflow_for_key(query: &str) -> Option<&'static Workflow> {
    let direct = WORKFLOW_PHRASES
        .iter()
        .find(|(phrase, _)| query.contains(phrase))
        .map(|(_, workflow)| *workflow);
    // A bare product name only provides context for a more specific action.
    let workflow = direct.or_else(|| {
        WORKFLOWS
            .iter()
            .find(|workflow| contains_alias(query, &workflow.contexts))
    })?;
    for refinement in &workflow.refinements {
        if contains_alias(query, &refinement.qualifiers) {
            return WORKFLOWS
                .iter()
                .find(|item| item.page == workflow.page && item.section == refinement.section);
        }
    }
    direct
}

struct Topic {
    id: &'static str,
    path: &'static str,
    content: &'static str,
}

impl Topic {
    fn rendered(&self) -> String {
        let mut text = branding::render_namespace_template(self.content);
        if self.id == "agents" && !lingxi_core::host::fusion::FUSION_AVAILABLE {
            // Keep the bundled source intact for builds that support Fusion.
            // Remove only its section, preserving any subsequent guide topics.
            text = text.replacen(" and Fusion\n", "\n", 1);
            if let Some(start) = text.find("\n## Fusion\n") {
                let end = text[start + 1..]
                    .find("\n## ")
                    .map_or(text.len(), |n| start + 1 + n);
                text.replace_range(start..end, "");
            }
        }
        text
    }
}

// A named platform narrows the guide, never the caller's permissions. Retain
// the shared remote-host guidance even for a single explicitly named client.
// Broad questions and the isolated guide agent get the full comparison.
fn device_sections(markdown: String, key: &str) -> String {
    let requested: Vec<_> = PLATFORM_ALIASES
        .iter()
        .filter_map(|(heading, aliases)| contains_alias(key, aliases).then_some(*heading))
        .collect();
    if requested.is_empty() {
        return markdown;
    }
    let mut sections = markdown.split("\n## ");
    let mut result = sections.next().unwrap_or_default().to_owned();
    for section in sections {
        let heading = section.lines().next().unwrap_or_default();
        if requested.contains(&heading)
            || (heading == "Other mobile tools"
                && requested
                    .iter()
                    .any(|name| matches!(*name, "Android" | "iOS")))
        {
            result.push_str("\n## ");
            result.push_str(section);
        }
    }
    result
}

macro_rules! topic {
    ($id:literal) => {
        Topic {
            id: $id,
            path: concat!("references/", $id, ".md"),
            content: include_str!(concat!("lingxi-api/references/", $id, ".md")),
        }
    };
}

const TOPICS: &[Topic] = &[
    topic!("overview"),
    topic!("accounts"),
    topic!("teams"),
    topic!("friends"),
    topic!("datasets"),
    topic!("configuration"),
    topic!("media"),
    topic!("webrtc"),
    topic!("local-app"),
    topic!("bots"),
    topic!("devices"),
    topic!("mobile-linux"),
    topic!("sessions"),
    topic!("automation"),
    topic!("agents"),
    topic!("models"),
    topic!("integrations"),
    topic!("troubleshooting"),
];

fn whitespace(unit: u16) -> bool {
    char::from_u32(u32::from(unit)).is_some_and(char::is_whitespace)
}

pub(super) fn guide_context() -> Utf16JsonProjection {
    // The read-only guide has its own instructions and no Skill tool. Give it
    // the references directly, without the interactive Skill invocation menu.
    let mut units = Vec::new();
    for topic in TOPICS {
        units.extend(
            format!(
                "\n\n---\n\n## Bundled resource: `{}`\n\n{}",
                topic.path,
                topic.rendered()
            )
            .encode_utf16(),
        );
    }
    Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units)
        .expect("compiled reference context is text")
}

pub(super) fn render(body: Utf16JsonProjection, args: &Utf16JsonProjection) -> Utf16JsonProjection {
    render_with_tools(body, args, None)
}

pub(super) fn render_with_tools(
    body: Utf16JsonProjection,
    args: &Utf16JsonProjection,
    tool_names: Option<&[Utf16JsonProjection]>,
) -> Utf16JsonProjection {
    let args = args.string_units("").unwrap_or_default();
    if args.is_empty() || args.iter().all(|unit| whitespace(*unit)) {
        return body;
    }
    let start = args.iter().position(|unit| !whitespace(*unit)).unwrap_or(0);
    let args = &args[start..];
    let end = args
        .iter()
        .position(|unit| whitespace(*unit))
        .unwrap_or(args.len());
    let selector = String::from_utf16(&args[..end]).ok();
    let selector = selector.as_deref().unwrap_or("").to_ascii_lowercase();
    let canonical = match selector.as_str() {
        "team" | "channel" | "channels" | "频道" => "teams",
        "friend" | "好友" => "friends",
        "bot" => "bots",
        "dataset" | "数据集" => "datasets",
        "remote-control" => "webrtc",
        "local-apps" => "local-app",
        other => other,
    };
    let key = question_key(args).unwrap_or_default();
    let devices = contains_alias(&key, &DEVICE_ALIASES);
    let (natural, inferred) = if devices {
        (None, Some("devices"))
    } else {
        let workflow = workflow_for_key(&key);
        (workflow, workflow.map(|item| item.topic.as_str()))
    };
    // A canonical topic is explicit. A leading alias can be the first word
    // of a question, e.g. "bot dm" or "Bot 自主回复".
    let selected = TOPICS
        .iter()
        .find(|topic| topic.id == canonical)
        .filter(|_| {
            selector == canonical
                || matches!(
                    selector.as_str(),
                    "remote-control" | "local-apps" | "dataset" | "数据集" | "好友" | "频道"
                )
                || inferred.is_none()
                || args[end..].iter().all(|unit| whitespace(*unit))
        });
    let workflow =
        natural.filter(|workflow| selected.is_none_or(|topic| topic.id == workflow.topic));
    let topic = selected.or_else(|| {
        let id = inferred?;
        TOPICS.iter().find(|topic| topic.id == id)
    });
    let mut units = body.string_units("").expect("bundled guide body is text");
    let request = if let Some(topic) = topic {
        let mut content = topic.rendered();
        if topic.id == "devices" {
            content = device_sections(content, &key);
            if let Some(names) = tool_names {
                content.push_str(&super::device_tool_hint(names));
            }
        }
        units.extend(
            format!(
                "\n\n---\n\n## Bundled resource: `{}`\n\n{content}",
                topic.path
            )
            .encode_utf16(),
        );
        if selected.is_some() {
            &args[end..]
        } else {
            args
        }
    } else {
        units.extend("\n\nNo bundled topic matched the first argument. Use the topic table above to select the relevant reference.\n".encode_utf16());
        args
    };
    if let Some(workflow) = workflow {
        units.extend(
            format!(
                "\n\nHandbook section: `/docs/{}#{}`",
                workflow.page, workflow.section
            )
            .encode_utf16(),
        );
    }
    if request.iter().any(|unit| !whitespace(*unit)) {
        units.extend("\n\n## User Request\n\n".encode_utf16());
        units.extend(request);
    }
    Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units)
        .expect("bundled prompt preserves source text")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body() -> Utf16JsonProjection {
        super::super::desktop_builtin_skill_content("lingxi-api").unwrap()
    }

    #[test]
    fn computer_use_questions_route_offline_for_the_requested_platform() {
        let mut registry = crate::SkillRegistry::new();
        crate::register_desktop(&mut registry);
        for (question, heading, fact) in [
            (
                "现在安卓有 computer use 吗？",
                "Android",
                "list_granted_apps",
            ),
            (
                "Google Play 版有没有应用控制？",
                "Android",
                "omit local Computer Use",
            ),
            ("How do I enable android_use?", "Android", "open_app"),
            ("iPhone 支持 ios_use 吗？", "iOS", "no local cross-app"),
            (
                "桌面端怎么启用电脑控制？",
                "Desktop",
                "mcp__computer-use__request_access",
            ),
            ("Does Computer Use work in Web Chat?", "Web", "`/remote`"),
            ("CLI supports computer-use?", "CLI", "headless"),
        ] {
            assert!(
                registry
                    .discover(question)
                    .iter()
                    .any(|entry| entry.name == "lingxi-api"),
                "{question}"
            );
            let prompt = render(body(), &question.into());
            let text = prompt.string_at("").unwrap();
            assert!(text.contains("## Bundled resource: `references/devices.md`"));
            assert_eq!(text.matches("## Bundled resource:").count(), 1);
            assert!(!text.contains("Handbook section:"));
            assert!(text.contains(fact), "{question}");
            for platform in ["Android", "iOS", "Desktop", "Web", "CLI"] {
                assert_eq!(
                    text.contains(&format!("\n## {platform}\n")),
                    platform == heading,
                    "{question}"
                );
            }
            assert!(text.ends_with(question));
        }
    }

    #[test]
    fn cached_aliases_preserve_word_boundaries_and_normalized_workflow_matches() {
        for (question, platform) in [
            ("Enable ANDROID_USE", "Android"),
            ("应 用 操 作 服 务", "Android"),
            ("Computer-Use on MACOS", "Desktop"),
            ("computeruse on iPad", "iOS"),
        ] {
            let prompt = render(body(), &question.into());
            let text = prompt.string_at("").unwrap();
            assert!(text.contains(&format!("\n## {platform}\n")), "{question}");
            assert_eq!(text.matches("## Bundled resource:").count(), 1);
            assert!(text.ends_with(question));
        }
        let key = workflow_key("COMPUTER users on the WEBsite");
        assert!(!contains_alias(&key, &DEVICE_ALIASES));
        assert!(!PLATFORM_ALIASES
            .iter()
            .any(|(_, aliases)| contains_alias(&key, aliases)));
        let query = workflow_key("Can I send a LOCAL-APP only to one PERSON?");
        let workflow = workflow_for_key(&query).unwrap();
        assert_eq!(workflow.section, "source-zip");
    }

    #[test]
    fn device_guide_separates_requested_clients_from_available_tools() {
        let args = "iOS 和 Web 端能用 Computer Use 吗？";
        let prompt = render_with_tools(body(), &args.into(), Some(&["android_use".into()]));
        let text = prompt.string_at("").unwrap();
        assert!(text.contains("## iOS\n") && text.contains("## Web\n"));
        assert!(!text.contains("## Android\n"));
        assert!(text.contains("approvals on that computer"));
        assert!(text.contains("session's catalog: Android (android_use)."));
        assert!(text.ends_with(args));
        let generic = render(body(), &"Computer Use 怎么开？".into());
        let text = generic.string_at("").unwrap();
        assert!(!text.contains("session's catalog:"));
        for heading in ["Android", "iOS", "Desktop", "Web", "CLI"] {
            assert!(text.contains(&format!("\n## {heading}\n")));
        }
    }

    #[test]
    fn device_inference_respects_explicit_topics_and_ignores_paths() {
        for request in [
            "../computer-use/SKILL.md",
            "https://example.org/android_use",
            "what is a computer user",
            "teams Computer Use",
            "远程控制如何配对",
        ] {
            let prompt = render(body(), &request.into());
            assert!(
                !prompt
                    .string_at("")
                    .unwrap()
                    .contains("## Bundled resource: `references/devices.md`"),
                "{request}"
            );
        }
    }

    #[test]
    fn dataset_topic_loads_in_english_and_chinese() {
        for args in ["datasets", "dataset how do I write?", "数据集 如何撤权？"] {
            let result = render(body(), &args.into());
            let text = result.string_at("").unwrap();
            assert!(text.contains("# Datasets / 数据集"), "{args}");
            assert!(text.contains("fixed/latest/edit grants"), "{args}");
        }
    }

    #[test]
    fn friend_and_channel_selectors_load_their_topics() {
        for (args, topic, fact) in [
            ("friends", "friends", "**Let people find me by email**"),
            ("friend how do I add someone?", "friends", "My friend link"),
            ("好友 如何拉黑？", "friends", "Blocked people"),
            ("channel", "teams", "New channel"),
            ("频道 如何创建？", "teams", "Create channel"),
        ] {
            let result = render(body(), &args.into());
            let text = result.string_at("").unwrap();
            assert!(
                text.contains(&format!("## Bundled resource: `references/{topic}.md`")),
                "{args}"
            );
            assert_eq!(text.matches("## Bundled resource:").count(), 1, "{args}");
            assert!(text.contains(fact), "{args} missing {fact}");
        }
    }

    #[test]
    fn product_topics_state_the_shipped_controls() {
        for (topic, facts) in [
            (
                "teams",
                &[
                    "**Make owner**",
                    "1–50 uses",
                    "200 members",
                    "Invite friends",
                    "Recall",
                ][..],
            ),
            (
                "friends",
                &[
                    "without your approval",
                    "Unblocking does not restore the friendship",
                    "one Bot DM per",
                    "**Team invitations**",
                    "500",
                ][..],
            ),
            (
                "bots",
                &[
                    "**Publish a",
                    "**All current and future members**",
                    "UTC",
                    "**Take",
                    "**Bot Dataset permission**",
                ][..],
            ),
            (
                "datasets",
                &[
                    "`TeamDataset`",
                    "`describe`",
                    "Pass `cursor` as `after`",
                    "without default tables",
                    "pending proposals",
                    "**Data permissions**",
                    "**View only** (default)",
                    "**Edit together**",
                    "`canInsert === true`",
                    "`openSnapshot`",
                ][..],
            ),
        ] {
            let result = render(body(), &topic.into());
            let text = result.string_at("").unwrap();
            for fact in facts {
                assert!(text.contains(fact), "{topic} missing {fact}");
            }
        }
    }

    #[test]
    fn empty_arguments_load_only_the_entrypoint() {
        for args in ["", " \t\n", "\u{3000}"] {
            assert_eq!(render(body(), &args.into()), body());
        }
    }

    #[test]
    fn every_linked_topic_is_embedded_and_loads_alone() {
        let root = body();
        let root_text = root.string_at("").unwrap();
        for topic in TOPICS {
            assert!(
                root_text.contains(&format!("]({})", topic.path)),
                "{} is reachable",
                topic.id
            );
            let prompt = render(root.clone(), &topic.id.into());
            let text = prompt.string_at("").unwrap();
            assert!(
                text.contains(&topic.rendered()),
                "{} loads offline",
                topic.id
            );
            assert_eq!(text.matches("## Bundled resource:").count(), 1);
            for other in TOPICS.iter().filter(|other| other.id != topic.id) {
                assert!(
                    !text.contains(&branding::render_namespace_template(other.content)),
                    "{} did not preload {}",
                    topic.id,
                    other.id
                );
            }
            assert!(
                text.chars().count() < 14_000,
                "{} remains bounded",
                topic.id
            );
        }
    }

    #[test]
    fn isolated_guide_agent_context_reuses_the_same_topic_sources() {
        let context = guide_context();
        let text = context.string_at("").unwrap();
        assert_eq!(text.matches("## Bundled resource:").count(), TOPICS.len());
        for topic in TOPICS {
            assert!(text.contains(&topic.rendered()));
        }
        // The public handbook facts live in these same topics. Keep the
        // isolated guide under one bounded prompt (about 20k tokens).
        let chars = text.chars().count();
        assert!(chars < 76_000, "guide context grew to {chars} characters");
    }

    #[test]
    fn fusion_guidance_tracks_product_availability() {
        for prompt in [body(), render(body(), &"agents".into()), guide_context()] {
            let text = prompt.string_at("").unwrap();
            assert_eq!(
                text.contains("Fusion"),
                lingxi_core::host::fusion::FUSION_AVAILABLE
            );
            assert!(text.contains("/subtask"));
        }
    }

    #[test]
    fn every_resource_uses_the_injected_brand_namespace() {
        for topic in TOPICS {
            let text = branding::render_namespace_template(topic.content);
            assert!(!text.contains("{{"), "unresolved namespace in {}", topic.id);
            assert!(
                !topic.content.contains(branding::DOT_DIR),
                "hardcoded brand path in {}",
                topic.id
            );
        }
        let context = guide_context();
        assert!(!context.string_at("").unwrap().contains("{{"));
    }

    #[test]
    fn topic_selection_is_case_insensitive_and_preserves_question() {
        let prompt = render(body(), &"\u{3000}MEDIA\t请解释实时指导".into());
        let text = prompt.string_at("").unwrap();
        assert!(text.contains(
            TOPICS
                .iter()
                .find(|topic| topic.id == "media")
                .unwrap()
                .content
        ));
        assert!(text.ends_with("\t请解释实时指导"));
    }

    #[test]
    fn an_unknown_topic_cannot_read_a_path_or_url() {
        for request in [
            "../../settings.json",
            "https://example.com",
            "media/../bots",
        ] {
            let prompt = render(body(), &request.into());
            let text = prompt.string_at("").unwrap();
            assert!(!text.contains("## Bundled resource:"));
            assert!(text.ends_with(request));
        }
    }

    #[test]
    fn product_workflows_and_legacy_selectors_load_one_offline_topic() {
        for (question, topic) in [
            ("team", "teams"),
            ("BOT", "bots"),
            ("remote-control", "webrtc"),
            ("webrtc", "webrtc"),
            ("如何创建 team？", "teams"),
            ("如何开启 Bot 自主判断是否回复？", "teams"),
            ("不需要 @ 也能自动回复吗？", "teams"),
            ("how do I create a DM?", "teams"),
            ("如何发送 message？", "teams"),
            ("怎么把 Bot 分享给团队", "teams"),
            ("手机继续电脑上的会话", "webrtc"),
            ("怎么共享 Local App 给同事", "local-app"),
            ("How do I publish a local app?", "local-app"),
        ] {
            let prompt = render(body(), &question.into());
            let text = prompt.string_at("").unwrap();
            assert!(
                text.contains(&format!("## Bundled resource: `references/{topic}.md`")),
                "{question}"
            );
            assert_eq!(text.matches("## Bundled resource:").count(), 1);
            if question.contains('？') || question.ends_with('?') {
                assert!(text.ends_with(question));
            }
        }
        for workflow in WORKFLOWS.iter() {
            assert!(TOPICS.iter().any(|topic| topic.id == workflow.topic));
        }
        let decision = render(body(), &"不需要 @ 也能自主回复吗？".into());
        assert!(decision
            .string_at("")
            .unwrap()
            .contains("/docs/teams#auto-reply"));
    }

    #[test]
    fn bot_creation_workflows_use_both_product_names() {
        for question in [
            format!("How do I create a {} bot?", branding::PRODUCT_NAME),
            format!("如何创建{} Bot？", branding::PRODUCT_NAME_ZH),
        ] {
            let workflow =
                workflow_for_key(&workflow_key(&question)).expect("branded bot creation question");
            assert_eq!(
                (workflow.topic.as_str(), workflow.section.as_str()),
                ("bots", "create")
            );
        }
    }

    #[test]
    fn every_workflow_question_opens_its_registered_topic_and_section() {
        for workflow in WORKFLOWS.iter() {
            for question in &workflow.queries {
                let prompt =
                    crate::desktop_builtin_skill_prompt("lingxi-api", &question.as_str().into())
                        .expect("registered skill");
                let text = prompt.string_at("").unwrap();
                assert_eq!(
                    text.matches("## Bundled resource:").count(),
                    1,
                    "{question}"
                );
                assert!(
                    text.contains(&format!(
                        "## Bundled resource: `references/{}.md`",
                        workflow.topic
                    )),
                    "{question}"
                );
                assert!(
                    text.contains(&format!(
                        "Handbook section: `/docs/{}#{}`",
                        workflow.page, workflow.section
                    )),
                    "{question}"
                );
            }
        }
    }

    #[test]
    fn ordinary_questions_preserve_the_request_and_route_by_intent() {
        for (question, section) in [
            ("如何发送团队消息", "teams#send-message"),
            ("如何创建一个团队？", "teams#create-team"),
            ("Bot 自主回复", "teams#auto-reply"),
            (
                "如何配置团队里的 Bot 自主回复，让它在没有被 @ 的时候也能自己判断要不要回答？",
                "teams#auto-reply",
            ),
            ("Bot DM?", "teams#bot-chat"),
            ("创建群聊并发送消息", "teams#group-chat"),
            (
                "How do I publish a local app to the market?",
                "local-apps#market",
            ),
            (
                "Can I publish my local app directly to the app market?",
                "local-apps#market",
            ),
            ("如何把 Local App 发布到市场？", "local-apps#market"),
            ("如何发布 Local App 到应用市场？", "local-apps#market"),
            (
                "publish a local app on my phone",
                "local-apps#publish-local",
            ),
            ("怎么私下分享 Local App 给朋友？", "local-apps#source-zip"),
            (
                "如何把我做的 Local App 共享给一位同事？",
                "local-apps#source-zip",
            ),
            ("我只在 iPhone 上有这个 Local App，怎么只发给一个同事？如果后来决定让大家都能安装，要怎么操作？", "local-apps#source-zip"),
            ("我的手机通过远控打开电脑上的应用，我昨天记的数据这次还能继续用吗？", "local-apps#paired-devices"),
            ("如何添加好友？", "friends#add-friend"),
            ("How do I add a friend by username?", "friends#add-friend"),
            ("怎么重置我的好友链接？", "friends#friend-link"),
            ("如何拉黑一个人？", "friends#block"),
            ("怎么邀请好友加入团队？", "friends#team-offer"),
            ("怎么把 Bot 分享给好友？", "friends#friend-bots"),
            ("如何转让团队所有者？", "teams#roles"),
            ("如何创建数据集？", "datasets#personal-data"),
            ("怎么在群里分享数据集？", "datasets#share-data"),
            ("How do I connect a database as a data source?", "datasets#data-providers"),
            ("如何给 Local App 绑定数据集？", "datasets#bindings"),
            ("新账号有哪些默认数据集？", "datasets#default-tables"),
            ("如何使用云端数据表？", "datasets#find-tables"),
            ("What are the default cloud tables?", "datasets#default-tables"),
            (
                "How can I list my remote datasets?",
                "datasets#find-tables",
            ),
            (
                "现在默认用户有哪些remote dataset？",
                "datasets#default-tables",
            ),
            ("团队 Bot 如何用数据集生成可视化？", "datasets#bindings"),
            ("频道建表由谁批准？", "datasets#team-approval"),
            ("Who can approve a team table?", "datasets#team-approval"),
            ("How do I edit a record on a card?", "datasets#conversation-data"),
            ("在哪里管理数据权限？", "datasets#share-data"),
            ("Where is the Datasets tab?", "datasets#dataset-workspace"),
            ("本地应用不见了怎么办？", "local-apps#publish-local"),
        ] {
            let prompt = render(body(), &question.into());
            let text = prompt.string_at("").unwrap();
            assert!(
                text.contains(&format!("Handbook section: `/docs/{section}`")),
                "{question}"
            );
            assert!(text.ends_with(question), "{question}");
        }
        for question in [
            "create admin account",
            "How do I create a chatbot?",
            "local app SDK protocol",
        ] {
            assert!(
                !render(body(), &question.into())
                    .string_at("")
                    .unwrap()
                    .contains("Handbook section:"),
                "{question}"
            );
        }
        let explicit = render(body(), &"bots 如何发送团队消息".into());
        let text = explicit.string_at("").unwrap();
        assert!(text.contains("## Bundled resource: `references/bots.md`"));
        assert!(!text.contains("Handbook section:"));
        assert!(text.ends_with("如何发送团队消息"));
    }

    #[test]
    fn local_app_guide_checks_release_availability_before_internal_sharing_routes() {
        let prompt =
            crate::desktop_builtin_skill_prompt("lingxi-api", &"share a local app".into()).unwrap();
        let text = prompt.string_at("").unwrap();
        let disabled = text.find("Public builds disable Local Apps").unwrap();
        let internal = text
            .find("Internal builds with an enabled Local App host only")
            .unwrap();
        let hidden = text.find("starts hidden").unwrap();
        assert!(disabled < internal && internal < hidden);
        let public = text.find("**Make public**").unwrap();
        assert!(hidden < public);
        for control in [
            "iOS",
            "Android",
            "The **Export source ZIP** entry is available only on iOS and Android.",
            "source ZIP",
            "Import source",
            "localStorage",
            "IndexedDB",
        ] {
            assert!(text.contains(control), "missing {control}");
        }
    }

    #[test]
    fn guide_answers_shipped_behavior_that_claude_priors_get_wrong() {
        let root = body();
        let root_text = root.string_at("").unwrap();
        assert!(
            root_text.contains("Read the matching topic before answering"),
            "entrypoint must route before answering from memory"
        );
        let context = guide_context();
        let text = context.string_at("").unwrap();
        for fact in [
            branding::DISABLE_AGENT_VIEW_ENV,
            "runs only after the first assistant turn",
            "`/subtask` is not registered",
            "`lingxi agents --json` prints that listing",
            "add-from-claude-desktop",
            "--disable-slash-commands",
            "then `settings.local.json`, then `--settings`, then managed policy",
            "They cannot grant `auto` or `bypassPermissions`.",
            "User settings, `--settings`, and managed policy can.",
            "`--bare` and `--safe-mode` both disable settings hooks, plugins, skills, and custom agents.",
            "`--bare` skips instruction auto-discovery unless `--add-dir` is set",
            "still runs managed policy hooks",
            "ends at the git root when that root is below the home directory, and at the home directory when there is no such root",
        ] {
            assert!(text.contains(fact), "guide missing {fact}");
        }
        let agents = render(root.clone(), &"agents".into());
        let agents_text = agents.string_at("").unwrap();
        assert!(
            agents_text.contains("runs only after the first assistant turn"),
            "agents topic missing the /subtask first-turn gate"
        );
        assert!(
            agents_text.contains("`/subtask` is not registered"),
            "agents topic missing the agent-view-off /subtask absence"
        );
        assert!(
            agents_text.contains("`lingxi agents --json` prints that listing"),
            "agents topic missing the non-interactive agents listing"
        );
        assert!(
            !agents_text.contains("is not that command"),
            "agents topic still describes /subtask as some other command"
        );
        let configuration = render(root, &"configuration".into());
        let configuration_text = configuration.string_at("").unwrap();
        assert!(
            configuration_text
                .contains("then `settings.local.json`, then `--settings`, then managed policy"),
            "configuration topic missing the boot permission fold"
        );
        assert!(
            configuration_text.contains("They cannot grant `auto` or `bypassPermissions`."),
            "configuration topic missing the project and local grant limit"
        );
        assert!(
            configuration_text.contains("User settings, `--settings`, and managed policy can."),
            "configuration topic missing the trusted permission grantors"
        );
        assert!(
            configuration_text.contains(
                "`--bare` and `--safe-mode` both disable settings hooks, plugins, skills, and custom agents."
            ),
            "configuration topic missing the shared bare and safe-mode disables"
        );
        assert!(
            configuration_text.contains("still runs managed policy hooks"),
            "configuration topic missing the safe-mode policy-hook exception"
        );
        assert!(
            configuration_text.contains(
                "ends at the git root when that root is below the home directory, and at the home directory when there is no such root"
            ),
            "configuration topic missing the skill-walk bound"
        );
        assert!(
            !configuration_text.contains("permission-mode reader does not load"),
            "configuration topic still denies that settings.local.json can set the mode"
        );
        assert!(
            !configuration_text.contains("Only the user tier can grant"),
            "configuration topic still hides flag and managed grants"
        );
    }

    #[test]
    fn question_keeps_exact_utf16_units() {
        let mut question = "media ".encode_utf16().collect::<Vec<_>>();
        question.extend([0xd800, 0x0000, 0xdc00]);
        let args =
            Utf16JsonProjection::root_string(String::from_utf16_lossy(&question), question.clone())
                .unwrap();
        let prompt = render(body(), &args);
        assert!(prompt.string_units("").unwrap().ends_with(&question[5..]));
    }
}
