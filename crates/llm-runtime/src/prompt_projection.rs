//! Pure prompt-content projection shared by generation and token accounting.
//! Credential loading, cache observations and generation controls stay at egress.

use crate::LlmRequest;
use lingxi_llm_client::{protocol as wire, providers::anthropic::system_prompt as prompt};
use std::borrow::Cow;

pub(crate) fn apply_system(
    request: &mut LlmRequest,
    profile: Option<&wire::ProviderProfile>,
    protocol: wire::ProtocolFamily,
    policy: prompt::CachePolicy,
    cache_markers: bool,
) {
    let Some(projection) = project_system(request, profile, protocol, policy) else {
        return;
    };
    request.input.system = projection.iter().map(|item| item.block.clone()).collect();
    request
        .input
        .prompt_cache
        .breakpoints
        .retain(|point| !matches!(point.position, wire::CachePosition::System { .. }));
    if cache_markers {
        request.input.prompt_cache.breakpoints.extend(
            projection
                .into_iter()
                .filter_map(|item| item.cache_breakpoint),
        );
    }
}

fn project_system(
    request: &LlmRequest,
    profile: Option<&wire::ProviderProfile>,
    protocol: wire::ProtocolFamily,
    policy: prompt::CachePolicy,
) -> Option<Vec<prompt::EncodedSystemBlock>> {
    let Some(context) = request.execution.prompt_cache.as_ref() else {
        return None;
    };
    if !protocol.is_anthropic_family() {
        return Some(
            plain_system(request)
                .into_owned()
                .into_iter()
                .map(|block| prompt::EncodedSystemBlock {
                    block,
                    cache_breakpoint: None,
                })
                .collect(),
        );
    }
    let projection = if request.execution.classifier_system_blocks {
        prompt::project_classifier_system_blocks(&request.input.system, profile, protocol, policy)
    } else {
        use lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind;
        if request.execution.anthropic_request_kind == AnthropicRequestKind::Main
            && protocol == wire::ProtocolFamily::AnthropicMessages
        {
            if let Some(blocks) =
                project_gateway_boundary(context, profile, &request.input.model, &policy)
            {
                return Some(blocks);
            }
        }
        let include_native_identity = request.execution.anthropic_request_kind
            == AnthropicRequestKind::Main
            || (request.execution.anthropic_request_kind == AnthropicRequestKind::SideQuery
                && request
                    .execution
                    .include_native_system_identity_for_side_query
                && request.execution.query_source.as_deref() == Some("insights"));
        let prefixed = context
            .native_system_prefix
            .as_ref()
            .and_then(|(prefix, attribution)| {
                profile.map(|profile| {
                    if include_native_identity {
                        let mut prefixed = prompt::prepend_native_system_prefix(
                            context.system.as_ref(),
                            prefix,
                            attribution,
                            profile,
                        );
                        if request.execution.anthropic_request_kind == AnthropicRequestKind::Main
                            && prefix.compatibility_version
                                == crate::model::user_agent::CLAUDE_CODE_REFERENCE_VERSION
                        {
                            remove_replaced_host_role(context.system.as_ref(), &mut prefixed);
                        }
                        prefixed
                    } else {
                        prompt::prepend_native_attribution(
                            context.system.as_ref(),
                            prefix,
                            attribution,
                            profile,
                        )
                    }
                })
            });
        prefixed
            .as_ref()
            .or(context.system.as_ref())
            .map_or_else(Vec::new, |system| {
                // Auto review puts the stable policy in its own cacheable
                // block. The session identity is a separate, uncached block.
                // Split the typed source, never search the user's rule text.
                if request.execution.classifier_cache_layout.is_some() {
                    if let wire::SystemPromptInput::SourceVector {
                        elements,
                        dynamic_context: Some(identity),
                        host_branding_identity,
                    } = system
                    {
                        let stable = wire::SystemPromptInput::source_vector(
                            elements.clone(),
                            None,
                            host_branding_identity.clone(),
                        );
                        let mut blocks = prompt::project_system_prompt(
                            &stable,
                            profile,
                            &request.input.model,
                            protocol,
                            policy,
                        );
                        blocks.push(prompt::EncodedSystemBlock {
                            block: wire::SystemBlock::from_utf16_code_units(
                                identity.utf16_code_units(),
                            ),
                            cache_breakpoint: None,
                        });
                        return blocks;
                    }
                }
                prompt::project_system_prompt(
                    system,
                    profile,
                    &request.input.model,
                    protocol,
                    policy,
                )
            })
    };
    Some(projection)
}

/// The SDK prepends the wire role before the complete stored vector. A
/// generated prompt can already start with its own typed host role. Remove
/// just that element from the projection, preserving the original snapshot,
/// caller-supplied text, and any later references to the host.
fn remove_replaced_host_role(
    source: Option<&prompt::SystemPromptInput>,
    prefixed: &mut prompt::SystemPromptInput,
) {
    use prompt::SystemPromptInput::SourceVector;
    let Some(SourceVector {
        elements: original,
        host_branding_identity: Some(role),
        ..
    }) = source
    else {
        return;
    };
    let SourceVector { elements, .. } = prefixed else {
        return;
    };
    let Some(first) = elements.len().checked_sub(original.len()) else {
        return;
    };
    if first > 0 && original.first() == Some(role) && elements.get(first) == Some(role) {
        elements.remove(first);
    }
}

/// An explicit boundary splits a custom gateway prompt into two cacheable
/// blocks even when global cache scope is unavailable. Keep UTF-16 source
/// units and the SDK's selected TTL for both measurement and generation.
fn project_gateway_boundary(
    context: &crate::PromptCacheRequestContext,
    profile: Option<&wire::ProviderProfile>,
    model: &str,
    policy: &prompt::CachePolicy,
) -> Option<Vec<prompt::EncodedSystemBlock>> {
    let (prefix, attribution) = context.native_system_prefix.as_ref()?;
    let profile = profile?;
    let prompt::SystemPromptInput::CustomPrompt { text } = context.system.as_ref()? else {
        return None;
    };
    if prefix.compatibility_version != crate::model::user_agent::CLAUDE_CODE_REFERENCE_VERSION
        || profile.provider_id.as_str() != "anthropic"
        || prefix.checksum_placeholder_enabled(profile)
        || !text.display_text().contains(prompt::DYNAMIC_BOUNDARY)
    {
        return None;
    }
    let parsed = crate::service::native_custom_system_prompt(text.clone());
    let prompt::SystemPromptInput::NativeCustomPrompt {
        source_elements, ..
    } = &parsed
    else {
        return None;
    };
    // One-sided markers only remove the marker line. With two non-empty
    // sides the cache points move from the role and body to the two sides.
    let parts = match source_elements.as_slice() {
        [before, boundary, after] if boundary.equals_ascii(prompt::DYNAMIC_BOUNDARY) => {
            Some((before, after))
        }
        _ => None,
    };
    let source = prompt::prepend_native_system_prefix(
        parts.is_none().then_some(&parsed),
        prefix,
        attribution,
        profile,
    );
    let mut blocks = prompt::project_system_prompt(
        &source,
        Some(profile),
        model,
        profile.protocol,
        policy.clone(),
    );
    if let Some((before, after)) = parts {
        let cache = blocks.last_mut()?.cache_breakpoint.take();
        let mut tail = vec![u16::from(b'\n'); 2];
        tail.extend_from_slice(after.utf16_code_units());
        for units in [before.utf16_code_units(), tail.as_slice()] {
            let index = blocks.len();
            blocks.push(prompt::EncodedSystemBlock {
                block: wire::SystemBlock::from_utf16_code_units(units),
                cache_breakpoint: cache.clone().map(|point| wire::CacheBreakpoint {
                    position: wire::CachePosition::System { index },
                    ..point
                }),
            });
        }
    }
    Some(blocks)
}

/// Hashing/approximation needs only projected system text. Keep opaque message
/// receipts borrowed instead of cloning the full request on every cache hit.
pub(crate) fn system_for_route<'a>(
    request: &'a LlmRequest,
    profile: Option<&wire::ProviderProfile>,
    protocol: wire::ProtocolFamily,
) -> Cow<'a, [wire::SystemBlock]> {
    let Some(context) = request.execution.prompt_cache.as_ref() else {
        return Cow::Borrowed(&request.input.system);
    };
    Cow::Owned(
        project_system(request, profile, protocol, context.policy.clone())
            .expect("prompt-cache context is present")
            .into_iter()
            .map(|item| item.block)
            .collect(),
    )
}

fn plain_system(request: &LlmRequest) -> Cow<'_, [wire::SystemBlock]> {
    if let Some(context) = request.execution.prompt_cache.as_ref() {
        if !request.execution.classifier_system_blocks {
            return Cow::Owned(
                context
                    .system
                    .as_ref()
                    .and_then(wire::SystemPromptInput::to_system_block)
                    .into_iter()
                    .collect(),
            );
        }
    }
    Cow::Borrowed(&request.input.system)
}

pub(crate) fn system_for_estimate(request: &LlmRequest) -> Cow<'_, [wire::SystemBlock]> {
    let protocol = request
        .execution
        .context_usage_protocol
        .or(request.execution.input_protocol);
    match protocol {
        Some(protocol) if protocol.is_anthropic_family() => system_for_route(
            request,
            request.execution.prompt_projection_profile.as_ref(),
            protocol,
        ),
        _ => plain_system(request),
    }
}

/// The pinned codec omits output_config in CountTokens mode. Restore its
/// canonical input-affecting format before the captured Main/SideQuery merge.
pub(crate) fn apply_count_output_format(
    request: &LlmRequest,
    body: &mut wire::JsonPayload,
) -> Result<(), crate::LlmError> {
    let wire::OutputFormat::JsonSchema { schema, .. } = &request.input.output_format else {
        return Ok(());
    };
    let format = wire::JsonPayload::parse(r#"{"type":"json_schema"}"#)
        .expect("static format object")
        .with_object_field("schema", schema)
        .map_err(crate::upstream::error)?;
    let config = wire::JsonPayload::parse("{}")
        .expect("empty object")
        .with_object_field("format", &format)
        .map_err(crate::upstream::error)?;
    *body = body
        .with_object_field("output_config", &config)
        .map_err(crate::upstream::error)?;
    Ok(())
}

/// Project only model-visible content. Counting must not run generation's
/// credential/account/effort or retry policies merely to recover deferred text.
pub(crate) fn for_count<'a>(
    request: &'a LlmRequest,
    profile: Option<&wire::ProviderProfile>,
    protocol: wire::ProtocolFamily,
) -> Cow<'a, LlmRequest> {
    let Some(context) = &request.execution.prompt_cache else {
        return Cow::Borrowed(request);
    };
    let policy = context.policy.clone();
    let mut projected = request.clone();
    apply_system(&mut projected, profile, protocol, policy, false);
    Cow::Owned(projected)
}

#[cfg(test)]
mod tests {
    use super::prompt::{PromptText, SystemPromptInput};
    use super::remove_replaced_host_role;

    #[test]
    fn headless_role_replaces_only_the_declared_leading_host_identity() {
        let host = PromptText::from_string("host role");
        let wire = PromptText::from_string("wire role");
        let original = SystemPromptInput::source_vector(
            vec![host.clone(), host.clone()],
            None,
            Some(host.clone()),
        );
        let mut prefixed = SystemPromptInput::source_vector(
            vec![wire.clone(), host.clone(), host.clone()],
            None,
            Some(wire.clone()),
        );
        remove_replaced_host_role(Some(&original), &mut prefixed);
        let expected =
            SystemPromptInput::source_vector(vec![wire.clone(), host.clone()], None, Some(wire));
        assert_eq!(prefixed, expected);
        remove_replaced_host_role(Some(&SystemPromptInput::custom_prompt(host)), &mut prefixed);
        assert_eq!(prefixed, expected);
    }
}
