//! Tool-schema assembly, host tool calls, and read-state integration.

use super::*;

fn effective_tool_name_projections(
    tools: &[std::sync::Arc<dyn tool_api::tool_trait::Tool>],
) -> Vec<lingxi_core::types::utf16_json::Utf16JsonProjection> {
    tools
        .iter()
        .flat_map(|tool| std::iter::once(tool.name()).chain(tool.aliases().iter().copied()))
        .map(lingxi_core::types::utf16_json::Utf16JsonProjection::from)
        .collect()
}

fn normalize_absolute_lexical_read_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut normalized = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            std::path::Component::RootDir => normalized.push(component.as_os_str()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if normalized.file_name().is_some() {
                    normalized.pop();
                } else if !normalized.has_root() {
                    normalized.push(component.as_os_str());
                }
            }
            std::path::Component::Normal(part) => normalized.push(part),
        }
    }
    normalized
}

async fn read_seed_content(
    reader: impl tokio::io::AsyncRead + Unpin,
    max_bytes: u64,
) -> Option<String> {
    use tokio::io::AsyncReadExt;

    let mut bytes = Vec::new();
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    if u64::try_from(bytes.len()).ok()? > max_bytes {
        return None;
    }
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod seed_content_tests {
    use super::read_seed_content;

    #[tokio::test]
    async fn seed_content_reads_at_most_one_byte_past_the_budget() {
        let mut input = &b"0123456789"[..];
        assert!(read_seed_content(&mut input, 4).await.is_none());
        assert_eq!(input, b"56789");
    }

    #[tokio::test]
    async fn seed_content_preserves_utf8_at_the_byte_limit() {
        assert_eq!(
            read_seed_content("😀".as_bytes(), 4).await.as_deref(),
            Some("😀")
        );
        assert!(read_seed_content("😀".as_bytes(), 3).await.is_none());
        assert!(read_seed_content(&b"\xff"[..], 4).await.is_none());
        assert_eq!(read_seed_content(&b""[..], 0).await.as_deref(), Some(""));
    }
}

fn deferred_token_cache_key(
    cache_key: &WireToolSchemaCacheKey,
    wire: &[lingxi_core::host::SourceToolWireDefinition],
    tools: &[Arc<dyn tool_api::tool_trait::Tool>],
) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    cache_key.hash(&mut hasher);
    for tool in tools.iter().filter(|tool| tool.prompt_is_dynamic()) {
        if let Some(definition) = wire
            .iter()
            .find(|definition| definition.name == tool.name())
        {
            definition.name.hash(&mut hasher);
            definition.description.string_units("").hash(&mut hasher);
        }
    }
    hasher.finish()
}

impl ConversationOrchestrator {
    /// Main requests advertise and dispatch against their own physical route.
    /// Outside that scope (including child invokers), retain the owning
    /// session's model gate rather than the most recently rendered child.
    pub(crate) fn tool_static_context(&self) -> tool_api::tool_trait::ToolStaticContext {
        let current_route = crate::query_model::current();
        let policy = super::prompt_selection::PROMPT_POLICY_OVERRIDE
            .try_with(|(policy_route, policy)| {
                current_route
                    .as_ref()
                    .is_none_or(|route| route == policy_route)
                    .then(|| Arc::clone(policy))
            })
            .ok()
            .flatten();
        let route = policy
            .as_ref()
            .map(|policy| crate::query_model::ModelRoute {
                model: policy.target.request_model.clone(),
                profile: policy.target.profile_name.clone(),
            })
            .or(current_route);
        let model = route
            .map(|route| {
                let context =
                    self.model_resolution_context_provider
                        .as_ref()
                        .and_then(|provider| {
                            provider
                                .context_for_route(&route.model, route.profile.as_deref())
                                .ok()
                        });
                canonical_main_loop_model(&route.model, context.as_ref()).unwrap_or(route.model)
            })
            .or_else(|| self.tools.main_loop_model());
        tool_api::tool_trait::ToolStaticContext {
            native_tool_prompts: policy.map(|policy| policy.tools.is_native()),
            main_loop_model: model,
            ..Default::default()
        }
    }

    pub(crate) fn refresh_main_loop_model_for_route(&self, model: &str, profile: Option<&str>) {
        let context = self
            .model_resolution_context_provider
            .as_ref()
            .and_then(|provider| provider.context_for_route(model, profile).ok());
        self.tools
            .set_main_loop_model(canonical_main_loop_model(model, context.as_ref()));
    }

    /// Seed the live read-state cache from an SDK host's `seed_read_state`
    /// control request.
    ///
    /// Claude Code accepts the host snapshot only when the file is at most
    /// 10 MiB and its floor-truncated on-disk mtime is no newer than the
    /// supplied mtime. Failures are intentionally swallowed by the control
    /// protocol; the boolean is exposed solely so callers and tests can observe
    /// whether an entry was installed.
    pub async fn seed_read_state_from_host(&self, path: &str, host_mtime_ms: f64) -> bool {
        const MAX_SEED_BYTES: u64 = 10 * 1024 * 1024;

        let requested = std::path::PathBuf::from(path);
        let absolute = if requested.is_absolute() {
            requested
        } else {
            self.session_cwd.cwd().join(requested)
        };
        let absolute = normalize_absolute_lexical_read_path(&absolute);

        let Ok(file) = tokio::fs::File::open(&absolute).await else {
            return false;
        };
        let Ok(metadata) = file.metadata().await else {
            return false;
        };
        if metadata.len() > MAX_SEED_BYTES {
            return false;
        }
        let Ok(modified) = metadata.modified() else {
            return false;
        };
        let Ok(since_epoch) = modified.duration_since(std::time::UNIX_EPOCH) else {
            return false;
        };
        let mtime_ms = since_epoch.as_millis().min(i64::MAX as u128) as i64;
        if (mtime_ms as f64) > host_mtime_ms.floor() {
            return false;
        }
        let Some(content) = read_seed_content(file, MAX_SEED_BYTES).await else {
            return false;
        };
        let content = content
            .strip_prefix('\u{feff}')
            .unwrap_or(&content)
            .replace("\r\n", "\n")
            .replace('\r', "\n");

        tool_api::read_file_state::set_with_requested_path(
            &self.prompt_runtime.read_state_map,
            absolute.clone(),
            tool_api::read_file_state::ReadFileEntry {
                content,
                mtime_ms,
                offset: None,
                limit: None,
                // The host explicitly marks this content as not present in the
                // model context. `from_read = false` preserves that invariant:
                // the next Read must not deduplicate against this seed.
                from_read: false,
                seeded_from_context: false,
                is_partial_view: false,
            },
            false,
            Some(absolute),
        );
        true
    }

    /// Verify a frozen instruction body against one admitted descriptor. Only
    /// bytes matching that body may supply its timestamp; a later pathname stat
    /// could associate an earlier model observation with unseen edits.
    async fn memory_seed_mtime(&self, file: &crate::prompt::MemoryFile) -> i64 {
        use tokio::io::AsyncReadExt;

        let Some(reader) = self.tools.find_registered("Read") else {
            return i64::MIN;
        };
        let Ok(Some(opened)) = reader.open_file_for_compaction(&file.path).await else {
            return i64::MIN;
        };
        let opened = tokio::fs::File::from_std(opened);
        let Ok(metadata) = opened.metadata().await else {
            return i64::MIN;
        };
        let Ok(modified) = metadata.modified() else {
            return i64::MIN;
        };
        let max_bytes = u64::try_from(file.raw_content.len()).unwrap_or(u64::MAX);
        let mut bytes = Vec::new();
        if opened
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .await
            .is_err()
            || bytes.len() > file.raw_content.len()
            || String::from_utf8_lossy(&bytes) != file.raw_content
        {
            return i64::MIN;
        }
        tool_api::read_file_state::mtime_ms_floor(modified)
    }

    /// Seed the loaded memory files (LINGXI.md + `.lingxi/rules/**`) into the
    /// shared read-state registry — the port of claude-code's startup loop
    /// `xCt` (2.1.220 @245883373):
    ///
    /// ```text
    /// for(let Fr of yt){
    ///   if(tHt(Fr.path))continue;
    ///   let jn=MLu(Fr),Ao;
    ///   try{Ao=jn?FQ(Fr.path):Date.now()}catch{Ao=Date.now()}
    ///   vM.current.set(Fr.path,{
    ///     content: Fr.contentDiffersFromDisk?Fr.rawContent??Fr.content:X9(Fr.content),
    ///     timestamp: Ao, offset:void 0, limit:void 0,
    ///     isPartialView: Fr.contentDiffersFromDisk,
    ///     seededFromContext: jn,
    ///     ...!jn&&{contentNotInModelContext:!0},
    ///     keepContent:!0}), …}
    /// ```
    ///
    /// This is what makes the Read tool's seeded dedup branch
    /// (`tool_file::read`, @235741459) reachable: the model already received
    /// these files' bodies in the system prompt's memory block, so re-`Read`ing
    /// one returns `FILE_UNCHANGED_SEEDED_PREFIX` instead of a second copy.
    ///
    /// Per-file decisions, each matching the oracle:
    /// - **Skip when already present.** `!readFileState.has(path)` (the site-2
    ///   guard @237715046). Uses the NON-promoting
    ///   [`tool_api::read_file_state::ReadFileStateLru::contains`] so seeding
    ///   never reshuffles LRU order, and so a file the model genuinely `Read`
    ///   is never overwritten by a seed. This is also what makes the
    ///   `reason = Compact` re-entry into
    ///   [`Self::fire_instructions_loaded_with_reason`] idempotent.
    /// - **`seeded_from_context = MLu(f)`** =
    ///   [`crate::prompt::memory_block::is_rendered_into_context`], derived from
    ///   the renderer so the two cannot drift. A `paths:`-gated conditional rule
    ///   is NOT rendered, so it seeds with `false` — its content is NOT in
    ///   context and must never dedup.
    /// - **`mtime_ms`** comes from a rooted descriptor whose complete decoded
    ///   body still matches the frozen acquisition. Missing metadata, changed
    ///   bytes or unavailable Read authority use the oldest timestamp, so a
    ///   later mutation must verify the model's observation against disk.
    /// - **`content`**. LingXi-local adaptation, deliberate: the oracle
    ///   normalizes the non-differing branch with `X9` (BOM strip + CRLF→LF),
    ///   but LingXi's `Read` stores `decode_utf8_strict`
    ///   (`tools/file/src/shared.rs` — BOM strip ONLY, no CRLF collapse) and
    ///   `edit.rs` feeds that same raw-decoded form to the staleness
    ///   comparator. Collapsing CRLF here would make every CRLF memory file
    ///   fail `check_read_before_write`'s content-equality fallback forever.
    ///   The oracle's asymmetry IS preserved: normalize only on the
    ///   `!differs` branch; store `raw_content` verbatim on the `differs`
    ///   branch.
    /// - **`in_model_context`** carries the `...!jn && {contentNotInModelContext:!0}`
    ///   spread: LingXi's existing LRU-slot flag is that field's inverted
    ///   analog, already consumed by `model_context_keys()` /
    ///   `drain_model_context()`, so no entry-level twin is introduced.
    ///
    /// # Divergence (reason)
    /// The oracle also skips sentinel paths via `tHt` (`"<policyHelper>"`
    /// @226886661 / `"<managed-settings>"` @230811638). LingXi's loader emits
    /// only real walked filesystem paths — verified, no analog exists — so the
    /// skip is omitted rather than approximated with a `starts_with('<')`
    /// heuristic, which would be WIDER than the oracle.
    ///
    /// The oracle's AutoMem eviction pass (@245883373-655: delete seeded
    /// entries once memory-stores mode latches on) likewise has no LingXi
    /// analog — `ARe()` / `CLAUDE_MEMORY_STORES` is unported and there is no
    /// `AutoMem` tier. No latch is invented here.
    pub(super) async fn seed_memory_read_state(&self, files: &[crate::prompt::MemoryFile]) {
        for f in files {
            // Native `seedMemoryFile` keys this entry by the memory producer's
            // absolute lexical path; Read uses `VE(file_path)` for that same
            // read-state key. Normalize without touching the filesystem, so a
            // symlink route remains the observed source instead of its target.
            let key = normalize_absolute_lexical_read_path(&f.path);
            // `!readFileState.has(path)` — never clobber a real Read, never
            // MRU-promote (see `contains`' doc).
            if self
                .prompt_runtime
                .read_state_map
                .lock()
                .is_ok_and(|guard| guard.contains(&key))
            {
                continue;
            }
            let in_context = crate::prompt::memory_block::is_rendered_into_context(f);
            let mtime_ms = self.memory_seed_mtime(f).await;
            // `contentDiffersFromDisk ? (rawContent ?? content) : X9(content)`,
            // with LingXi's BOM-strip-only normalization (see the doc above).
            let content = if f.content_differs_from_disk {
                f.raw_content.clone()
            } else {
                f.raw_content
                    .strip_prefix('\u{feff}')
                    .unwrap_or(&f.raw_content)
                    .replace("\r\n", "\n")
            };
            let mut state = self
                .prompt_runtime
                .read_state_map
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // A real Read may have completed while verifying the frozen body.
            if state.contains(&key) {
                continue;
            }
            state.set_with_requested_path(
                key.clone(),
                tool_api::read_file_state::ReadFileEntry {
                    content,
                    mtime_ms,
                    offset: None,
                    limit: None,
                    // A seed is not a Read; the non-seeded dedup branch must
                    // never fire off it.
                    from_read: false,
                    seeded_from_context: in_context,
                    is_partial_view: f.content_differs_from_disk,
                },
                // ALWAYS false — deliberately NOT `in_context`.
                //
                // Two different axes that an earlier draft conflated:
                //   * `seeded_from_context` (above) is the oracle's `jn`/`MLu`
                //     and gates ONLY the seeded dedup stub.
                //   * this flag is LingXi's post-compact RESTORE set
                //     (`drain_model_context` -> `restore_post_compact_attachments`)
                //     and the "files touched this turn" input to
                //     `nested_memory_reminder_messages`.
                //
                // A memory file is re-injected by the SYSTEM PROMPT on every
                // turn, so enrolling it here would re-attach LINGXI.md after
                // every compaction and report it as touched. It belongs with the
                // host-seeded snapshots the drain doc already excludes.
                false,
                // Native `NTr` iterates every read-state key, including
                // `contentNotInModelContext` seeds. Keep the normalized path
                // the producer actually keyed for both rendered and hidden files.
                Some(key.clone()),
            );
        }
    }

    /// Re-run a tool whose `can_use_tool` permission response was ORPHANED — the
    /// stdio control-plane received a late `control_response` it could not match
    /// to a pending request (a process restart with `--resume`, or a
    /// duplicate/late delivery). 1:1 with claude-code's `handleOrphanedPermission`
    /// (`queryHelpers.ts:224-343`), driven by the `mode:'orphaned-permission'`
    /// command (`print.ts:5291`).
    ///
    /// Locates the unresolved `tool_use` in the LIVE session history — which the
    /// CLI seeds from the transcript on `--resume`, so this mirrors claude-code's
    /// `findUnresolvedToolUse` over the transcript file while staying robust to
    /// compaction (a tool_use trimmed from the active context is not re-run) —
    /// forces the recovered permission `decision` past the gate, runs the tool
    /// through the SAME dispatch the normal turn loop uses, then appends +
    /// persists the resulting `tool_result`, completing the `tool_use →
    /// tool_result` chain.
    ///
    /// Returns `Ok(true)` when this id was handled (executed, OR short-circuited
    /// because its tool is no longer registered), `Ok(false)` when no unresolved
    /// `tool_use` with this id exists (already resolved, or absent). The caller
    /// records the id in its per-toolUseID "handled" set (twin of
    /// `handledOrphanedToolUseIds`) only on `Ok(true)`, so a not-found delivery
    /// can still recover later — matching claude-code (which adds to the set only
    /// when `findUnresolvedToolUse` succeeds).
    pub async fn run_orphaned_permission(
        &self,
        tool_use_id: &lingxi_core::types::ToolUseId,
        decision: lingxi_core::host::permission_gate::PermissionOutcome,
    ) -> Result<bool, OrchestratorError> {
        self.run_orphaned_permission_for_tool(tool_use_id, |_| decision, None)
            .await
    }

    /// Replay a recovered tool under the host's retained operation owner. The
    /// normal dispatcher observes each tool's Cancel/Block policy; the host
    /// must await this entire recovery, including result persistence.
    pub async fn run_orphaned_permission_with_cancel(
        &self,
        tool_use_id: &lingxi_core::types::ToolUseId,
        decision: lingxi_core::host::permission_gate::PermissionOutcome,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<bool, OrchestratorError> {
        self.run_orphaned_permission_for_tool(tool_use_id, |_| decision, Some(cancel))
            .await
    }

    /// Decode a recovered response against the tool identified by the live
    /// transcript. A transport must not trust a name from a late reply or
    /// discard fields before it knows whether this was a plan confirmation.
    pub async fn run_orphaned_permission_for_tool(
        &self,
        tool_use_id: &lingxi_core::types::ToolUseId,
        decode_decision: impl FnOnce(&str) -> lingxi_core::host::permission_gate::PermissionOutcome
            + Send,
        cancel: Option<tokio_util::sync::CancellationToken>,
    ) -> Result<bool, OrchestratorError> {
        use lingxi_core::types::{ContentBlock, ConversationMessage, MessageId};

        // 1. Locate the orphaned assistant message and confirm its `tool_use` is
        //    UNRESOLVED (no matching `tool_result`) — `findUnresolvedToolUse`
        //    (sessionStorage.ts:4478-4519). Snapshot a clone under the lock.
        let found = {
            let s = self.session.lock().await;
            find_unresolved_tool_use_in_history(&s.history, tool_use_id)
        };
        let Some(assistant_msg) = found else {
            // Already resolved (a tool_result exists) or never present — no-op,
            // exactly like claude-code's `findUnresolvedToolUse → null`.
            return Ok(false);
        };

        // Extract the matching `tool_use` block (queryHelpers.ts:238-251). The
        // lookup guarantees one exists; bail defensively otherwise.
        let Some((name, input, provider_id)) = (match &assistant_msg {
            ConversationMessage::Assistant { content, .. } => {
                content.iter().find_map(|b| match b {
                    ContentBlock::ToolUse {
                        id,
                        name,
                        input,
                        provider_id,
                        ..
                    } if id == tool_use_id => {
                        Some((name.clone(), input.clone(), provider_id.clone()))
                    }
                    _ => None,
                })
            }
            _ => None,
        }) else {
            return Ok(false);
        };

        // Unknown-tool guard (queryHelpers.ts:256-259 `findToolByName → return`):
        // if the orphaned tool is no longer registered, emit NOTHING and push NO
        // tool_result, but still report recovery (`Ok(true)`) so the caller marks
        // this id handled — the TS sets `hasHandledOrphanedPermission` BEFORE
        // `handleOrphanedPermission` runs, so the gate is consumed even here.
        if self.find_dispatchable_tool(&name).is_none() {
            return Ok(true);
        }

        // 2. Re-emit the recovered assistant message as a self-contained stream
        //    frame (twin of `yield sdkAssistantMessage`, queryHelpers.ts:314-319)
        //    so a stream-json consumer sees the `tool_use` before its
        //    `tool_result`. Default-no-op sinks (TUI/tests) ignore the
        //    message_start/boundary envelope.
        {
            let model = self.session.lock().await.model.clone();
            let (msg_id, stop_reason) = match &assistant_msg {
                ConversationMessage::Assistant {
                    id, stop_reason, ..
                } => (id.to_string(), stop_reason.clone()),
                _ => (assistant_msg.id().to_string(), None),
            };
            self.output.emit_message_start(&msg_id, &model).await;
            if let ConversationMessage::Assistant { content, .. } = &assistant_msg {
                for b in content {
                    if let Some(text) = crate::streaming_loop::visible_text_projection(b) {
                        self.output.emit_text(&text).await;
                        continue;
                    }
                    match b {
                        ContentBlock::ToolUse {
                            id, name, input, ..
                        } => self.output.emit_tool_call(id, name, input).await,
                        ContentBlock::Thinking {
                            thinking,
                            signature,
                        } => {
                            self.output
                                .emit_thinking(thinking, signature.as_deref())
                                .await;
                        }
                        _ => {}
                    }
                }
            }
            self.output
                .emit_assistant_message_identity(&assistant_msg.id())
                .await;
            self.output
                .emit_message_boundary(stop_reason.as_deref(), None)
                .await;
        }

        // 4. Apply `updatedInput` on an allow (queryHelpers.ts:262-276): an allow
        //    carries the host's possibly-rewritten input; a deny keeps the
        //    original (it will not run anyway).
        // Old clients could combine plan approval with a mode change.
        // Recovery must respect the same boundary as a live plan decision.
        let decision = decode_decision(&name);
        let decision = if matches!(name.as_str(), "EnterPlanMode" | "ExitPlanMode") {
            decision.validate_plan_approval()
        } else {
            decision
        };
        let (forced, final_input, permission_updates) = match decision {
            lingxi_core::host::permission_gate::PermissionOutcome::Allow {
                updated_input,
                permission_updates,
                decision_classification: _,
            } => (
                crate::test_support::PermissionDecision::Allow,
                updated_input.unwrap_or_else(|| input.clone()),
                permission_updates,
            ),
            lingxi_core::host::permission_gate::PermissionOutcome::AllowAuto { updated_input } => {
                if let Err(error) = self.perms.set_permission_mode("auto").await {
                    // The current call was explicitly approved. Keep the one-shot
                    // allow, but never claim the live mode switched when the
                    // session-owned transition failed.
                    tracing::warn!(
                        %error,
                        "orphaned permission approved Auto mode but mode switch failed"
                    );
                }
                (
                    crate::test_support::PermissionDecision::Allow,
                    updated_input.unwrap_or_else(|| input.clone()),
                    Vec::new(),
                )
            }
            lingxi_core::host::permission_gate::PermissionOutcome::Deny { reason } => (
                crate::test_support::PermissionDecision::Deny { reason },
                input,
                Vec::new(),
            ),
        };
        if !permission_updates.is_empty() {
            self.perms.apply_permission_updates(&permission_updates);
            self.perms
                .persist_permission_updates(&permission_updates)
                .await;
        }

        // The orphaned assistant message is ALREADY in history (we found it
        // there), so — like claude-code's `alreadyPresent` guard
        // (queryHelpers.ts:299-312) — it is NOT re-pushed or re-persisted; only
        // the new `tool_result` below is appended.

        // 5. Force the recovered decision past the permission gate for this one
        //    `tool_use`, then run it through the SAME dispatch the normal turn
        //    loop uses (the `runTools` analog). The gate consumes (removes) the
        //    forced entry; clear any residue defensively.
        self.orphan_forced_decisions
            .lock()
            .await
            .insert(tool_use_id.clone(), forced);
        let history = { self.session.lock().await.model_context_history() };
        let mut invocation = crate::turn_loop::streaming_tool_context_base(self, history).await;
        invocation.tool_use_id = Some(tool_use_id.clone());
        let tool_uses = vec![(tool_use_id.clone(), name, final_input, provider_id)];
        let dispatch_result =
            crate::turn_loop::tool_dispatch::dispatch_tool_uses_tracked_deferred_with_facts(
                self,
                &tool_uses,
                cancel,
                Some(assistant_msg.id()),
                None,
                None,
                Some(invocation),
                None,
                None,
            )
            .await;
        self.orphan_forced_decisions
            .lock()
            .await
            .remove(tool_use_id);
        let (tool_results, _prevent, injected_messages, context_modifiers) =
            crate::turn_loop::tool_dispatch::finish_direct_tool_dispatch(self, dispatch_result?)
                .await?;

        // 6. Append + persist the `tool_result` user message and any
        //    tool-injected follow-ups — mirroring the batched turn loop's
        //    post-dispatch block (`execute_one_turn_with_recovery_tracked`), the `recordTranscript`
        //    per-result twin (queryHelpers.ts:328-332).
        let tool_results_msg = ConversationMessage::User {
            api_message_override: None,
            interrupted_by_shutdown: None,
            refused_message_id: None,
            id: MessageId::new(),
            content: tool_results,
            is_meta: false,
            is_compact_summary: false,
            is_visible_in_transcript_only: false,
            turn_companion: None,
            usage_limit_note: None,
            origin: None,
            turn_origin: None,
        };
        {
            let mut s = self.session.lock().await;
            s.history.push(tool_results_msg.clone());
        }
        self.persist_message_to_jsonl(&tool_results_msg).await;
        // O3: this recovery path dispatches exactly one tool — flush its hook
        // attachment lines after its tool_result, and skip the ephemeral
        // renderings (see the batched driver in `turn_loop.rs`).
        self.flush_hook_attachments(tool_use_id).await;
        crate::turn_loop::append_tool_injected_messages(self, injected_messages, None).await;
        crate::turn_loop::apply_model_context_modifiers(self, context_modifiers).await?;

        Ok(true)
    }

    /// Seed `read_file_state` for files surfaced as NESTED MEMORY — `k$o`'s
    /// `readFileState.set` half.
    ///
    /// Deliberately NOT [`Self::seed_memory_read_state`], which ports the
    /// EAGER-block seeding site (`xCt` @245883373). The two sites disagree on
    /// two fields, and the difference is load-bearing:
    ///
    /// | | eager (`xCt`) | nested (`k$o`) |
    /// |---|---|---|
    /// | `seededFromContext` | `MLu(file)` — only if actually rendered | `!0` always |
    /// | `timestamp` | mtime when rendered, else `Date.now()` | mtime always |
    ///
    /// A conditional rule is NOT in the eager block, so the eager site would
    /// seed it `seeded_from_context:false` — and the dedup stub would never
    /// fire for exactly the files this reminder just put in the context.
    #[cfg(test)]
    pub(super) async fn seed_nested_memory_read_state(
        &self,
        f: &crate::prompt::MemoryFile,
    ) -> bool {
        self.seed_nested_memory_read_state_with_clipping(f, false)
            .await
    }

    pub(super) async fn seed_nested_memory_read_state_with_clipping(
        &self,
        f: &crate::prompt::MemoryFile,
        clipped: bool,
    ) -> bool {
        // Native nested-memory seeding preserves the current lexical path as
        // its read-state key, aligned with `seedMemoryFile` and `VE(file_path)`.
        let key = normalize_absolute_lexical_read_path(&f.path);
        let mtime_ms = self.memory_seed_mtime(f).await;
        let content = if f.content_differs_from_disk {
            f.raw_content.clone()
        } else {
            f.raw_content
                .strip_prefix('\u{feff}')
                .unwrap_or(&f.raw_content)
                .replace("\r\n", "\n")
        };
        let mut state = self
            .prompt_runtime
            .read_state_map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Native m7t rechecks after the asynchronous stat before claiming.
        if state.contains(&key) {
            return false;
        }
        state.set_with_requested_path(
            key.clone(),
            tool_api::read_file_state::ReadFileEntry {
                content,
                mtime_ms,
                offset: None,
                limit: None,
                from_read: false,
                seeded_from_context: true,
                is_partial_view: clipped || f.content_differs_from_disk,
            },
            // ALWAYS false, for the reason spelled out on
            // `seed_memory_read_state`, plus one specific to this site: the
            // touched-file set is this reminder's own INPUT, so enrolling a
            // surfaced memory file would make it a trigger for the next
            // turn's discovery — a feedback loop walking its own ancestors.
            false,
            Some(key.clone()),
        );
        if clipped {
            state.mark_start_only(key);
        }
        true
    }
    /// Build the wire `tools` array for a turn from the registry's enabled tool
    /// set, serialized via [`tool_api::wire::tools_to_wire`] to the
    /// `{name, description, input_schema}` shape claude-code sends
    /// (`utils/api.ts:169-178`). Used by both the batched ([`execute_one_turn_with_recovery_tracked`])
    /// and streaming ([`Self::run_turn_streaming`]) paths.
    ///
    /// `ToolStaticContext::default()` (no feature flags) mirrors the system
    /// prompt's enable-filter punt; `include_examples: true` requests the full
    /// tool prompt as the `description`. The post-filter base wire schemas are
    /// cached per session by `(tool names, model, model_profile)`; per-turn
    /// dynamic fields are still applied after cloning the cached base. The wire
    /// order is parity-fixed by
    /// [`available_tools`](tool_api::ToolRegistry::available_tools): builtins
    /// `locale_cmp`-sorted as a contiguous prefix, then MCP / LSP / plugin
    /// tools `locale_cmp`-sorted — matching claude-code's `assembleToolPool` /
    /// `mergeAndFilterTools` (`tools.ts:345-367`, `utils/toolPool.ts:65-70`),
    /// which sort with `name.localeCompare`. `tools_to_wire` preserves that
    /// order. A session-level cache is a recommended follow-up.
    ///
    /// [`execute_one_turn_with_recovery_tracked`]: crate::turn_loop::execute_one_turn_with_recovery_tracked
    pub(crate) async fn build_wire_tools(
        &self,
    ) -> Result<
        (Vec<lingxi_core::host::SourceToolWireDefinition>, bool),
        lingxi_core::settings::SettingsError,
    > {
        let (wire, skip_global_cache_for_system_prompt, _, _) =
            self.build_wire_tools_with_complete().await?;
        Ok((wire, skip_global_cache_for_system_prompt))
    }

    /// Return the exact pre-deferral schema snapshot alongside the final
    /// request tools. Native mid-conversation additions are built from the same
    /// once-produced descriptions and schemas, without rerunning Tool prompts
    /// or registry filters.
    pub(crate) async fn build_wire_tools_with_complete(
        &self,
    ) -> Result<
        (
            Vec<lingxi_core::host::SourceToolWireDefinition>,
            bool,
            Vec<lingxi_core::host::SourceToolWireDefinition>,
            Vec<lingxi_core::types::utf16_json::Utf16JsonProjection>,
        ),
        lingxi_core::settings::SettingsError,
    > {
        use tool_api::tool_trait::PromptOptions;
        // Native `rls()` initializes the host's GCe latch before declared-pool
        // helpers run. Initialize it before this builder assembles the tool view
        // and before the later pfr/reminder producer reads the shared cache.
        let _ = self.native_kept_deferred_tools_enabled();
        // claude-code builds the wire `tools` array with `prompt({model})`; the
        // session model gates model-dependent tool prompts (TodoWrite's
        // `Xla(model)=Dh(model)?FWd:UWd`). Snapshot it from the live session.
        let (session_id, owning_model, owning_profile) = {
            let session = self.session.lock().await;
            (
                session.session_id,
                session.model.clone(),
                session.model_profile.clone(),
            )
        };
        let prompt_policy = self.current_prompt_policy().await?;
        let model = prompt_policy.target.request_model.clone();
        let model_profile = prompt_policy.target.profile_name.clone();
        // The registry remains the owning-session fallback for child gates.
        // A Mod/fallback's physical route belongs only to this request's
        // static context; publishing it globally races buffered responses.
        self.refresh_main_loop_model_for_route(&owning_model, owning_profile.as_deref());
        let model_source = self
            .main_model_source_for_request(&model, model_profile.as_deref())
            .await;
        // Use the provider profile selected by the trusted runtime route, not
        // a model-name guess. This also fills in a configured default profile
        // when the session has no explicit profile pin.
        let mut tool_context = self.tool_static_context();
        tool_context.native_tool_prompts = Some(prompt_policy.tools.is_native());
        let tools = self
            .filtered_available_tools_for_context(&tool_context)
            .await;
        // Capture canonical names and aliases from the exact post-filter vector
        // used below to build this request's wire tool declarations. A later
        // catalog read could diverge if settings or hooks refresh mid-query.
        let available_tool_names = effective_tool_name_projections(&tools);
        let mod_host = if let Some(registry) = &self.lifecycle_runtime.hook_registry {
            registry.read().await.mod_host()
        } else {
            None
        };
        let mod_registration_identity = mod_host.as_ref().map(|host| host.registration_identity());
        let mod_tool_description_generation = self
            .prompt_runtime
            .mod_tool_descriptions
            .lock()
            .await
            .generation;
        // Upstream `nre`'s per-call conjunct: the Workflow description may only
        // point at the `workflow-authoring` skill when this request actually
        // offers the tool that loads it, and tool filtering can drop `Skill`.
        // Name-or-alias, matching `Wt(e, o)`.
        let skill_tool_advertised = tools.iter().any(|tool| {
            tool.name() == tool_skill::skill::SKILL_TOOL_NAME
                || tool.aliases().contains(&tool_skill::skill::SKILL_TOOL_NAME)
        });
        // The current host has no PolicyVerdictState, so Native's non-tool
        // workflow-authoring gate is false. Keep the Skill-tool conjunct sourced
        // from this exact post-filter request vector; do not publish it globally.
        let workflow_authoring_base_allowed = false;
        let workflow_authoring_available = workflow_authoring_base_allowed && skill_tool_advertised;
        let bash_precommit_skills =
            match (skill_tool_advertised, &self.prompt_runtime.skill_listing) {
                (true, Some(provider)) => {
                    let snapshot =
                        crate::prompt::skill_listing::preparation_snapshot(provider).await?;
                    provider.bash_precommit_skills(&snapshot.entries).await?
                }
                _ => tool_api::tool_trait::BashPrecommitSkills::default(),
            };
        let bash_precommit_session_generation = self.tools.bash_precommit_session_generation();
        let output_style_is_default = self.active_output_style_is_default().await;
        let plan_mode_hybrid_search = self.native_plan_mode_hybrid_search();
        let headless = self.use_headless_tools_for(&model, model_profile.as_deref())
            && prompt_policy.tools.is_native();
        // The Electron bridge owns its interactive schemas and tool set. Share
        // the native descriptions without opting into the CLI parser or flags.
        let desktop = self.native_desktop_prompt(&model, model_profile.as_deref())
            && prompt_policy.tools.is_native();
        let native_descriptions = headless || (desktop && !self.side_chat);
        let resumed_bash_domains = if self.prompt_snapshot_resume()
            && self.prompt_snapshot_eligible()
            && prompt_policy.tools.is_native()
        {
            let metadata = prompt_policy.metadata();
            self.prompt_runtime
                .prompt_snapshot
                .lock()
                .await
                .as_ref()
                .filter(|snapshot| snapshot.prompt_policy.as_ref() == Some(&metadata))
                .and_then(|snapshot| snapshot.tools.iter().find(|tool| tool.name == "Bash"))
                .and_then(|tool| tool.sandbox_domains)
        } else {
            None
        };
        let prompt_options = PromptOptions {
            bare: self.config.bare,
            resumed_bash_domains,
            prompt_policy: Some(Arc::clone(&prompt_policy)),
            include_examples: true,
            session_id: Some(session_id),
            is_scheduled_turn: crate::scheduled_turn::current().is_some(),
            model: Some(model.clone()),
            model_profile: model_profile.clone(),
            output_style_is_default: Some(output_style_is_default),
            plan_mode_hybrid_search: Some(plan_mode_hybrid_search),
            workflow_authoring_available,
            bash_precommit_skills,
            bash_precommit_session_generation,
            headless_agent_can_continue: native_descriptions
                .then(|| tools.iter().any(|tool| tool.name() == "SendMessage")),
            headless_git_instructions: (native_descriptions && !self.config.bare)
                .then(|| self.config.headless_git.instructions_enabled()),
        };
        let cache_key = WireToolSchemaCacheKey {
            native_descriptions,
            prompt_policy_fingerprint: prompt_policy.fingerprint(),
            exact_schema_identities: tools
                .iter()
                .map(|tool| {
                    (
                        Arc::as_ptr(tool) as *const () as usize,
                        tool.input_schema() as *const _ as usize,
                    )
                })
                .collect(),
            tool_names: tools.iter().map(|t| t.name().to_string()).collect(),
            dynamic_schema_revisions: tools
                .iter()
                .filter_map(|tool| {
                    tool.input_schema_revision_for_prompt(&prompt_options)
                        .map(|revision| (tool.name().to_string(), revision))
                })
                .collect(),
            session_id: Some(session_id),
            is_scheduled_turn: prompt_options.is_scheduled_turn,
            model: model.clone(),
            model_profile: model_profile.clone(),
            output_style_is_default,
            plan_mode_hybrid_search,
            workflow_authoring_available,
            bash_precommit_skills,
            bash_precommit_session_generation,
            mod_registration_identity,
            mod_tool_description_generation,
        };
        let mut wire = {
            let cached_wire = {
                let cache = self.prompt_runtime.wire_tool_schema_cache.lock().await;
                cache
                    .as_ref()
                    .filter(|entry| entry.key == cache_key)
                    .map(|entry| entry.wire.clone())
            };
            if let Some(mut wire) = cached_wire {
                for tool in tools.iter().filter(|tool| tool.prompt_is_dynamic()) {
                    if let Some(definition) = wire
                        .iter_mut()
                        .find(|definition| definition.name == tool.name())
                    {
                        definition.description =
                            tool_api::wire::tool_to_wire(tool.as_ref(), &prompt_options)
                                .await
                                .description;
                    }
                }
                wire
            } else {
                let wire = tool_api::wire::tools_to_wire(&tools, &prompt_options).await;
                *self.prompt_runtime.wire_tool_schema_cache.lock().await =
                    Some(WireToolSchemaCache {
                        owners: tools.clone(),
                        key: cache_key.clone(),
                        wire: wire.clone(),
                    });
                // Token counts belong to this exact wire generation. Clearing
                // on replacement also rules out ABA reuse of an old pointer key.
                self.prompt_runtime
                    .deferred_tool_token_cache
                    .lock()
                    .await
                    .clear();
                wire
            }
        };
        // Structured-output strict mode (claude-code `tengu_structured_output_strict`
        // + `strictInputJSONSchema`): when the flag is on, mark the forced
        // `StructuredOutput` tool `strict` so the Anthropic codec sends its
        // schema in strict form. Default-OFF ⇒ no tool is marked ⇒ wire bytes
        // unchanged. Provider-gated downstream (only the Anthropic codec acts on
        // `strict`).
        if telemetry::flag_bool("tengu_structured_output_strict", false) {
            for t in &mut wire {
                if t.name == crate::structured_output::STRUCTURED_OUTPUT_TOOL_NAME {
                    t.strict = true;
                }
            }
        }
        // Project the copy only. A later turn can select another provider
        // (even the same model name) or a user-supplied template.
        if prompt_policy.tools.is_native() {
            let lean = tool_api::prompt_uses_lean(&prompt_options);
            let live_prompts = ((headless && self.config.print) || desktop)
                && !self.config.bare
                && !tool_api::prompt_uses_rewrite(&prompt_options);
            let default_selection = self.tools.uses_default_builtin_selection();
            let monitor_available = tools
                .iter()
                .any(|tool| tool.name() == "Monitor" && self.tools.is_registered_builtin(tool));
            let shell_search = !tools
                .iter()
                .any(|tool| matches!(tool.name(), "Glob" | "Grep"));
            let system_turns = lingxi_core::host::model_capabilities::prompt_system_turns_for_route(
                &prompt_policy.target.canonical_model,
                self.api
                    .supports_native_mid_conversation_system(&model, model_profile.as_deref()),
            );
            for (tool, definition) in tools.iter().zip(&mut wire) {
                if headless {
                    tool.project_headless_wire(self.config.bare, &prompt_options, definition);
                } else if !desktop
                    && !matches!(tool.name(), "Agent" | "Skill" | "Workflow" | "ToolSearch")
                {
                    continue;
                }
                if self.tools.is_registered_builtin(tool) {
                    if headless && self.tools.native_headless_defaults() {
                        native_catalog::project_builtin(definition, lean);
                    }
                    if desktop && tool.name() == "AskUserQuestion" {
                        native_catalog::project_question_prompt(definition, lean);
                    }
                    if live_prompts
                        && !self.side_chat
                        && (desktop || default_selection || matches!(tool.name(), "Bash" | "Agent"))
                    {
                        native_catalog::project_live_prompt(
                            definition,
                            lean,
                            monitor_available,
                            shell_search && default_selection,
                        );
                        if desktop
                            && lean
                            && tool.name() == "Bash"
                            && self.desktop_bash_first(
                                &prompt_policy.target.canonical_model,
                                &cache_key.tool_names,
                            )
                        {
                            native_catalog::project_bash_first(definition);
                        }
                    }
                    native_catalog::project_reminder_format(definition, system_turns);
                }
            }
        }
        // Supply resource defaults to the same pass that publishes Mod
        // overrides. Discovery and request pruning must use the same answer.
        let mut defer_overrides = std::collections::HashMap::new();
        if headless {
            for tool in tools
                .iter()
                .filter(|tool| Self::mcp_resource_helper(tool.name()))
            {
                defer_overrides.insert(tool.name().to_owned(), true);
            }
        }
        self.apply_mod_tool_descriptions(
            mod_host.as_ref(),
            &tools,
            &mut wire,
            false,
            Some(defer_overrides),
        )
        .await;

        let tool_search_present = tools.iter().any(|tool| tool.name() == "ToolSearch");
        let has_deferred_candidates = tools.iter().any(|tool| {
            self.tools
                .deferral()
                .wants_defer(tool.name(), tool.should_defer())
        });
        // Keep ToolSearch available while an MCP server is still connecting,
        // even if the current catalog has no deferred definitions yet. Claude
        // does this so a model can retry discovery after the pending server
        // publishes its tools instead of permanently losing ToolSearch for the
        // turn/session.
        let has_pending_mcp_servers = if has_deferred_candidates {
            false
        } else if let Some(registry) = &self.mcp_registry {
            !registry.servers_pending().await.is_empty()
        } else {
            false
        };
        let request_supported = tool_search_present
            && (has_deferred_candidates || has_pending_mcp_servers)
            && tool_search_supported_for_request(
                self.api.as_ref(),
                &model,
                model_profile.as_deref(),
                model_source.as_ref(),
            );
        self.tools
            .deferral()
            .set_request_supported(request_supported);
        // Refresh the session-scoped tool-search gate (Claude Code `$U()`) for the
        // request builder now that the model/profile are resolved. Unlike
        // `request_supported`, `$U()` depends ONLY on the session mode + provider
        // support — never on a present `ToolSearch` tool or deferred candidates —
        // so side queries assembled with an empty toolset take the same
        // normalization branch as the main loop.
        if !self.side_chat {
            self.api.set_tool_search_enabled(
                self.tools.deferral().mode().is_enabled()
                    && tool_search_supported_for_request(
                        self.api.as_ref(),
                        &model,
                        model_profile.as_deref(),
                        model_source.as_ref(),
                    ),
            );
        }
        let mut complete_wire = wire.clone();
        // Tool Search (2.1.216): omit undiscovered deferred definitions and
        // stamp discovered definitions with `defer_loading: true`. The shared
        // `DeferralState` is owned by the registry and restored on resume, so a
        // prior ToolSearch result remains available without exposing the rest
        // of the deferred catalog.
        let context_window = self
            .api
            .input_context_budget(&model, model_profile.as_deref())
            .unwrap_or(0);
        let exact_deferred_tokens = if self.tools.deferral().auto_percentage().is_some()
            && request_supported
            && has_deferred_candidates
        {
            // A live description can change while the tool and schema identities stay the same.
            let token_cache_key = deferred_token_cache_key(&cache_key, &complete_wire, &tools);
            let cached = self
                .prompt_runtime
                .deferred_tool_token_cache
                .lock()
                .await
                .get(&token_cache_key)
                .copied();
            if let Some(cached) = cached {
                cached
            } else {
                let deferred_names: std::collections::HashSet<&str> = tools
                    .iter()
                    .filter(|tool| {
                        self.tools
                            .deferral()
                            .wants_defer(tool.name(), tool.should_defer())
                    })
                    .map(|tool| tool.name())
                    .collect();
                let deferred_wire: Vec<lingxi_core::host::SourceToolWireDefinition> = complete_wire
                    .iter()
                    .filter(|tool| deferred_names.contains(tool.name.as_str()))
                    .cloned()
                    .collect();
                // Claude subtracts the fixed request/tool envelope from the
                // exact count. A zero response means the endpoint is
                // unavailable and selects the character fallback.
                let counted = match self
                    .api
                    .count_tokens_exact(
                        &model,
                        model_profile.as_deref(),
                        None,
                        Vec::new(),
                        deferred_wire,
                    )
                    .await
                {
                    Ok(Some(total)) if total != 0 => {
                        Some(total.saturating_sub(TOOL_TOKEN_COUNT_OVERHEAD))
                    }
                    Ok(_) | Err(_) => None,
                };
                let mut cache = self.prompt_runtime.deferred_tool_token_cache.lock().await;
                // Bounded even if concurrent request routes replace the wire
                // cache while exact token-count requests are in flight.
                if cache.len() >= 16 {
                    cache.clear();
                }
                cache.insert(token_cache_key, counted);
                counted
            }
        } else {
            None
        };
        tool_api::wire::apply_defer_loading_with_context_and_tokens(
            &mut wire,
            &tools,
            self.tools.deferral(),
            context_window,
            exact_deferred_tokens,
        );
        // Loaded MCP descriptions enter tool.describe with the larger source
        // budget. Keep keyword search and auto-threshold counting on the
        // ordinary description above; a Mod can transform either form.
        let mut loaded_tools = Vec::new();
        let mut loaded_wire = Vec::new();
        for tool in &tools {
            if !self.tools.deferral().is_enabled()
                || !self
                    .tools
                    .deferral()
                    .wants_defer(tool.name(), tool.should_defer())
            {
                continue;
            }
            let Some(description) = tool.prompt_for_loading_mode(true) else {
                continue;
            };
            let Some(mut entry) = complete_wire
                .iter()
                .find(|entry| entry.name == tool.name())
                .cloned()
            else {
                continue;
            };
            entry.description =
                tool_api::apply_prompt_tool_override(tool.name(), &prompt_options, description);
            entry.defer_loading = true;
            loaded_tools.push(tool.clone());
            loaded_wire.push(entry);
        }
        // Publish ordinary search text alongside the exact definitions returned on discovery.
        if loaded_wire.is_empty() {
            self.tools.refresh_tool_search_view_for_context(
                &tool_context,
                &complete_wire,
                &complete_wire,
            );
        } else {
            self.apply_mod_tool_descriptions(
                mod_host.as_ref(),
                &loaded_tools,
                &mut loaded_wire,
                true,
                None,
            )
            .await;
            let mut discovery_definitions = complete_wire.clone();
            for loaded in loaded_wire {
                if let Some(entry) = wire.iter_mut().find(|entry| entry.name == loaded.name) {
                    entry.description = loaded.description.clone();
                }
                if let Some(entry) = discovery_definitions
                    .iter_mut()
                    .find(|entry| entry.name == loaded.name)
                {
                    *entry = loaded;
                }
            }
            self.tools.refresh_tool_search_view_for_context(
                &tool_context,
                &complete_wire,
                &discovery_definitions,
            );
        }
        if !self.tools.deferral().is_enabled() {
            wire.retain(|tool| tool.name != "ToolSearch");
        }
        // Carved-slate keeps descriptions for already-inline tools stable
        // while allowing deferred tools to remain provider-discovered. Apply
        // the recorded map only to entries that are actually inline on this
        // request; the schema and defer markers stay live.
        self.apply_prompt_snapshot_tool_descriptions(&mut wire)
            .await;
        self.apply_prompt_snapshot_tool_descriptions(&mut complete_wire)
            .await;
        // Native jqt's `Rr` derives `skipGlobalCacheForSystemPrompt` from the
        // active registered tools and the same `hr(tool)` decision serialized
        // as `defer_loading`. Do this before `Tool` identity is flattened into
        // provider JSON; pending servers and non-MCP tools do not participate.
        let skip_global_cache_for_system_prompt = tools.iter().any(|tool| {
            tool.is_mcp()
                && wire
                    .iter()
                    .find(|definition| definition.name == tool.name())
                    .is_some_and(|definition| !definition.defer_loading)
        });
        Ok((
            wire,
            skip_global_cache_for_system_prompt,
            complete_wire,
            available_tool_names,
        ))
    }

    async fn mod_tool_provider(&self, tool: &dyn tool_api::tool_trait::Tool) -> serde_json::Value {
        if let Some(owner) = self.tools.mod_tool_owner(tool.name()) {
            return serde_json::json!({"plugin":owner,"tier":"user"});
        }
        if tool.is_mcp() {
            if let Some(owner) = tool.mcp_server_provenance() {
                let tier = if matches!(owner.source.as_str(), "managed" | "enterprise") {
                    "prepend"
                } else {
                    "user"
                };
                return serde_json::json!({"plugin":format!("mcp:{}",owner.name.normalized()),"tier":tier});
            }
            if let Some(server) = tool
                .name()
                .strip_prefix("mcp__")
                .and_then(|rest| rest.split_once("__"))
                .map(|(server, _)| server)
            {
                let config = if let Some(registry) = &self.mcp_registry {
                    registry.get_config(server).await
                } else {
                    None
                };
                // Native `rNn` conservatively seats an unread server record
                // at the organization tier. A known non-policy source is user.
                let tier = match config.map(|config| config.scope) {
                    None
                    | Some(
                        mcp::connection::ConfigScope::Settings(
                            lingxi_core::types::SettingsScope::Managed,
                        )
                        | mcp::connection::ConfigScope::Enterprise,
                    ) => "prepend",
                    Some(_) => "user",
                };
                return serde_json::json!({"plugin":format!("mcp:{server}"),"tier":tier});
            }
            return serde_json::json!({"plugin":"mcp","tier":"user"});
        }
        serde_json::json!({"plugin":"engine","tier":"core"})
    }

    async fn apply_mod_tool_descriptions(
        &self,
        host: Option<&std::sync::Arc<hooks::mods::ModHost>>,
        tools: &[std::sync::Arc<dyn tool_api::tool_trait::Tool>],
        wire: &mut [lingxi_core::host::SourceToolWireDefinition],
        loaded_through_tool_search: bool,
        mut defer_overrides: Option<std::collections::HashMap<String, bool>>,
    ) {
        let Some(host) = host.filter(|host| host.has_event("tool.describe")) else {
            if let Some(defaults) = defer_overrides {
                self.tools.deferral().set_mod_overrides(defaults);
            }
            return;
        };
        let identity = host.registration_identity();
        let generation = self
            .prompt_runtime
            .mod_tool_descriptions
            .lock()
            .await
            .generation;
        for (tool, entry) in tools.iter().zip(wire.iter_mut()) {
            let name = tool.name();
            let cache_key = (name.to_owned(), loaded_through_tool_search);
            if entry.description.string_units("").is_none() {
                continue;
            }
            let raw_deferred = defer_overrides
                .as_ref()
                .and_then(|defaults| defaults.get(name))
                .copied()
                .unwrap_or_else(|| tool.should_defer());
            let provider_value = self.mod_tool_provider(tool.as_ref()).await;
            let provider = lingxi_core::types::utf16_json::Utf16JsonProjection::from_serde_value(
                &provider_value,
            )
            .expect("tool provider metadata is valid JSON");
            let mut input_fields = vec![
                (
                    "tool".to_owned(),
                    lingxi_core::types::utf16_json::Utf16JsonProjection::from(name),
                ),
                ("description".to_owned(), entry.description.clone()),
                ("provider".to_owned(), provider.clone()),
            ];
            if raw_deferred {
                input_fields.push((
                    "isDeferred".to_owned(),
                    lingxi_core::types::utf16_json::Utf16JsonProjection::parse("true")
                        .expect("static boolean"),
                ));
            }
            let input = lingxi_core::types::utf16_json::Utf16JsonProjection::object(input_fields)
                .expect("tool description Mod input is a valid object");
            let cached = {
                let cache = self.prompt_runtime.mod_tool_descriptions.lock().await;
                cache
                    .answers
                    .get(&cache_key)
                    .and_then(|(source, catalog, answer)| {
                        (source == &input && catalog == &identity).then_some(answer.clone())
                    })
            };
            let answer = if let Some(cached) = cached {
                cached
            } else {
                let pinned_name = name.to_owned();
                let pinned_provider = provider.clone();
                let log_output = self.output.clone();
                let toast_output = self.output.clone();
                let status_output = self.output.clone();
                let result = host
                    .dispatch_with_ui_at_session(
                        "tool.describe",
                        input.clone(),
                        self,
                        move |forwarded| {
                            let pinned_name = pinned_name.clone();
                            let pinned_provider = pinned_provider.clone();
                            async move {
                                let forwarded = forwarded.ok_or_else(|| {
                                    hooks::mods::ModError::Hook(
                                        "tool.describe removed its input".into(),
                                    )
                                })?;
                                if forwarded.string_at("/tool") != Some(pinned_name.as_str())
                                    || forwarded.subprojection("/provider").ok().as_ref()
                                        != Some(&pinned_provider)
                                {
                                    return Err(hooks::mods::ModError::Hook(
                                        "tool.describe tool and provider are pinned".into(),
                                    ));
                                }
                                let description = forwarded
                                    .subprojection("/description")
                                    .ok()
                                    .filter(|value| value.string_units("").is_some())
                                    .ok_or_else(|| {
                                        hooks::mods::ModError::Hook(
                                            "tool.describe needs description".into(),
                                        )
                                    })?;
                                let mut result_fields =
                                    vec![("description".to_owned(), description)];
                                if let Some(deferred) = forwarded
                                    .at_pointer("/isDeferred")
                                    .and_then(|value| value.as_bool())
                                {
                                    result_fields.push((
                                        "isDeferred".to_owned(),
                                        lingxi_core::types::utf16_json::Utf16JsonProjection::parse(
                                            if deferred { "true" } else { "false" },
                                        )
                                        .expect("static boolean"),
                                    ));
                                }
                                lingxi_core::types::utf16_json::Utf16JsonProjection::object(
                                    result_fields,
                                )
                                .map(Some)
                                .map_err(|error| hooks::mods::ModError::Hook(error.to_string()))
                            }
                        },
                        move |plugin, text| {
                            let output = log_output.clone();
                            async move { output.emit_mod_log(&plugin, &text).await }
                        },
                        move |plugin, text, timeout_ms| {
                            let output = toast_output.clone();
                            async move { output.emit_mod_toast(&plugin, &text, timeout_ms).await }
                        },
                        move |plugin, text| {
                            let output = status_output.clone();
                            async move { output.emit_mod_status(&plugin, text.as_ref()).await }
                        },
                    )
                    .await;
                let result = match result {
                    Ok(result)
                        if result
                            .subprojection("/description")
                            .is_ok_and(|value| value.string_units("").is_some()) =>
                    {
                        result
                    }
                    Ok(_) => input.clone(),
                    Err(error) => {
                        tracing::warn!(tool = name, %error, "tool.describe Mod failed");
                        input.clone()
                    }
                };
                let mut cache = self.prompt_runtime.mod_tool_descriptions.lock().await;
                if cache.generation == generation {
                    cache
                        .answers
                        .insert(cache_key, (input, identity, result.clone()));
                }
                result
            };
            if let Some(description) = answer
                .subprojection("/description")
                .ok()
                .filter(|value| value.string_units("").is_some())
            {
                entry.description = description;
            }
            let deferred = answer
                .at_pointer("/isDeferred")
                .and_then(|value| value.as_bool())
                .unwrap_or(raw_deferred);
            if let Some(overrides) = &mut defer_overrides {
                overrides.insert(name.to_owned(), deferred);
            }
        }
        if let Some(overrides) = defer_overrides {
            self.tools.deferral().set_mod_overrides(overrides);
        }
    }

    async fn apply_prompt_snapshot_tool_descriptions(
        &self,
        wire: &mut [lingxi_core::host::SourceToolWireDefinition],
    ) {
        if !self.prompt_snapshot_eligible() {
            return;
        }
        let Ok(policy) = self.current_prompt_policy().await else {
            return;
        };
        let metadata = policy.metadata();
        let recorded = self
            .prompt_runtime
            .prompt_snapshot
            .lock()
            .await
            .as_ref()
            .filter(|snapshot| {
                !snapshot.system_prompt.is_empty()
                    && snapshot.prompt_policy.as_ref() == Some(&metadata)
                    && snapshot.system_prompt.iter().all(|part| !part.is_empty())
                    && snapshot.tools.iter().all(|tool| !tool.name.is_empty())
            })
            .map(|snapshot| {
                snapshot
                    .tools
                    .iter()
                    .map(|tool| (tool.name.clone(), tool.description.clone()))
                    .collect::<std::collections::HashMap<_, _>>()
            })
            .unwrap_or_default();
        if recorded.is_empty() {
            return;
        }
        for tool in wire {
            if tool.defer_loading {
                continue;
            }
            let Some(description) = recorded.get(tool.name.as_str()) else {
                continue;
            };
            tool.description = description.clone();
        }
    }

    /// `getTools`' (`iJ`) 2.1.238 tail block — the path that puts
    /// `WaitForMcpServers` in front of the model while MCP servers are still
    /// connecting:
    ///
    /// ```text
    /// if(eZf()&&!l.some((c)=>il(c,y0))&&!l.some((c)=>il(c,Qze)))l=[...l,...Ohe([Sdl],e)];
    /// ```
    ///
    /// (`cc-238.js @230759940`; `y0="ToolSearch"`, `Qze="WaitForMcpServers"`,
    /// `Ohe` = the deny-rule filter, `eZf(){return bdl(b7e()??[]).length>0}` =
    /// "at least one MCP client is `type === "pending"`"). 2.1.220's `d6` has no
    /// such block; the TOOL itself is not new (2.1.220 registers it too).
    ///
    /// The composite is: `WaitForMcpServers` is advertised iff at least one MCP
    /// server is still pending AND `ToolSearch` is not in the final list.
    ///
    /// The first half is `Sdl.isEnabled`'s `bdl(t).length>0` leg, delivered
    /// through the registry's synchronous pending mirror (refreshed here, read
    /// by `WaitForMcpServersTool::is_enabled` so `available_tools` still sorts
    /// the tool into the builtin prefix at its `locale_cmp` position). The
    /// second half is the tail block's `!l.some((c)=>il(c,y0))` guard, applied
    /// as a removal because `is_enabled` cannot see the rest of the list.
    ///
    /// `Ohe`'s deny filter runs over the whole list in the caller, so a deny
    /// rule naming `WaitForMcpServers` still removes it — no separate pass is
    /// needed for the appended tool the way the oracle needs `Ohe([Sdl],e)`.
    pub(super) fn apply_wait_for_mcp_servers_gate(
        tools: &mut Vec<std::sync::Arc<dyn tool_api::tool_trait::Tool>>,
    ) {
        // Name literals rather than `tool_mcp::…::WAIT_FOR_MCP_SERVERS_TOOL_NAME`
        // / `tool_meta::tool_search::TOOL_SEARCH_TOOL_NAME`: `orchestrator` does
        // not (and should not) depend on the tool crates. Pinned by
        // `tool_mcp::wait_for_mcp_servers::tests::name_is_byte_exact`.
        const WAIT_FOR_MCP_SERVERS: &str = "WaitForMcpServers";
        const TOOL_SEARCH: &str = "ToolSearch";

        if !tools.iter().any(|t| t.name() == WAIT_FOR_MCP_SERVERS) {
            return;
        }
        if tools.iter().any(|t| t.name() == TOOL_SEARCH) {
            tools.retain(|t| t.name() != WAIT_FOR_MCP_SERVERS);
        }
    }

    pub(super) fn native_desktop_prompt(&self, model: &str, profile: Option<&str>) -> bool {
        self.config.mod_render_surface == Some(crate::config::ModRenderSurface::Desktop)
            && !self.config.bare
            && !self.config.print
            && !self.config.interactive_session
            && self.api.is_first_party_route(model, profile)
    }

    pub fn use_headless_tools_for(&self, model: &str, profile: Option<&str>) -> bool {
        (self.config.print || self.config.interactive_session)
            && !self.side_chat
            && self.api.uses_headless_system_prompt(model, profile)
    }

    fn mcp_resource_helper(name: &str) -> bool {
        tool_mcp::mcp_tool::headless_resource_schema(name).is_some()
    }

    /// The SDK and model-facing tools share the same route and product policy.
    /// Embedded, interactive, bare, side-chat and portable routes opt out.
    pub async fn uses_headless_agent_catalog(&self) -> bool {
        if !self.config.print || self.config.bare || self.side_chat {
            return false;
        }
        let (model, profile) = self.current_prompt_route().await;
        self.use_headless_tools_for(&model, profile.as_deref())
            && self
                .current_prompt_policy()
                .await
                .is_ok_and(|policy| policy.tools.is_native())
    }

    pub(crate) async fn filtered_available_tools(
        &self,
    ) -> Vec<std::sync::Arc<dyn tool_api::tool_trait::Tool>> {
        self.filtered_available_tools_for_context(&self.tool_static_context())
            .await
    }

    async fn filtered_available_tools_for_context(
        &self,
        ctx: &tool_api::tool_trait::ToolStaticContext,
    ) -> Vec<std::sync::Arc<dyn tool_api::tool_trait::Tool>> {
        // `eZf()` — refresh the registry's synchronous pending-server mirror
        // before the enable-filter runs, so `WaitForMcpServersTool::is_enabled`
        // observes the live state. See `apply_wait_for_mcp_servers_gate`.
        if let Some(registry) = self.mcp_registry.as_ref() {
            registry.refresh_pending_servers().await;
        }
        let mut tools = self.tools.available_tools(ctx);
        crate::desktop_assistance::Restriction::filter_catalog(self, &mut tools);
        // Resource helpers arrive through the dynamic registry but are builtins
        // for --tools. Do not filter server-provided tools or disconnect MCP:
        // the SDK's direct resource control is independent of model visibility.
        if self.config.print
            && tools
                .iter()
                .any(|tool| Self::mcp_resource_helper(tool.name()) || tool.name() == "McpAuth")
        {
            let (model, profile) = self.current_prompt_route().await;
            if self.use_headless_tools_for(&model, profile.as_deref()) {
                // Resource helpers are builtins on the native wire. Both SDK
                // init and model requests keep them before server-provided tools.
                tools.sort_by_key(|tool| tool.is_mcp());
                let needs_auth = match &self.mcp_registry {
                    Some(registry) => !registry.needs_auth_deferred_tool_servers().await.is_empty(),
                    None => false,
                };
                tools.retain(|tool| match tool.name() {
                    "McpAuth" => needs_auth && self.tools.builtin_selection_includes(tool.name()),
                    name if Self::mcp_resource_helper(name) => {
                        self.tools.builtin_selection_includes(name)
                    }
                    _ => true,
                });
            }
        }
        let deny_context = self.perms.native_mcp_deny_context().await;
        *self
            .tool_pool_deny_context
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = deny_context.clone();
        if !deny_context.deny_rules.is_empty() {
            tools.retain(|tool| {
                !self.is_tool_pool_denied_with_context(tool.as_ref(), &deny_context)
            });
        }
        Self::apply_wait_for_mcp_servers_gate(&mut tools);
        let has_main_agent = {
            let guard = self.lifecycle_runtime.main_thread_agent.read().await;
            if let Some(agent) = guard.as_ref() {
                if !agent.disallowed_tools.is_empty() {
                    let def_denied: std::collections::HashSet<&str> = agent
                        .disallowed_tools
                        .iter()
                        .map(|spec| spec.split('(').next().unwrap_or(spec).trim())
                        .collect();
                    tools.retain(|t| {
                        !def_denied.contains(t.name())
                            && !t.mcp_deny_aliases().iter().any(|alias| {
                                def_denied
                                    .iter()
                                    .any(|denied| permission::tool_wide_name_matches(denied, alias))
                            })
                    });
                }
                match &agent.tool_policy {
                    agent::AgentToolPolicy::All { .. } => {}
                    agent::AgentToolPolicy::Explicit(names) => {
                        let allowed: std::collections::HashSet<&str> =
                            names.iter().map(String::as_str).collect();
                        // Append missing memory tools in native order, using
                        // only tools that survived both deny filters above.
                        let mut additions = Vec::new();
                        if agent.memory.is_some() && self.active_agent_memory().is_some() {
                            for name in ["Write", "Edit", "Read"] {
                                if !allowed.contains(name) {
                                    if let Some(tool) =
                                        tools.iter().find(|tool| tool.name() == name)
                                    {
                                        additions.push(tool.clone());
                                    }
                                }
                            }
                        }
                        tools.retain(|t| allowed.contains(t.name()));
                        tools.extend(additions);
                    }
                    agent::AgentToolPolicy::Except(names) => {
                        let blocked: std::collections::HashSet<&str> =
                            names.iter().map(String::as_str).collect();
                        tools.retain(|t| {
                            !blocked.contains(t.name())
                                && !t.mcp_deny_aliases().iter().any(|alias| {
                                    blocked.iter().any(|denied| {
                                        permission::tool_wide_name_matches(denied, alias)
                                    })
                                })
                        });
                    }
                }
                *self
                    .main_agent_tool_names
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(tools.iter().map(|tool| tool.name().to_string()).collect());
            } else {
                *self
                    .main_agent_tool_names
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            }
            guard.is_some()
        };
        if self.is_coordinator_mode_enabled() {
            tools.retain(|t| self.is_coordinator_pool_tool(t.as_ref()));
        }
        // The native Unix print default uses Bash for search. Decide after
        // policy filtering, on the same pool used for the system body, wire
        // declarations, SDK listing and dispatch. Never change the registry.
        if cfg!(unix)
            && !has_main_agent
            && self.config.print
            && !self.config.bare
            && !self.side_chat
            && self.tools.uses_default_builtin_selection()
            && tools
                .iter()
                .any(|t| t.name() == "Bash" && self.tools.is_registered_builtin(t))
            && self.native_plan_mode_hybrid_search()
            && self.uses_headless_agent_catalog().await
        {
            tools.retain(|t| {
                !matches!(t.name(), "Glob" | "Grep") || !self.tools.is_registered_builtin(t)
            });
        }
        tools
    }

    pub(super) fn text_content(message: &ConversationMessage) -> Option<String> {
        match message {
            ConversationMessage::User { content, .. } => content.iter().find_map(|block| {
                if let lingxi_core::types::ContentBlock::Text { text, .. } = block {
                    Some(text.clone())
                } else {
                    None
                }
            }),
            _ => None,
        }
    }

    pub(super) fn is_mobile_runtime_environment_message(message: &ConversationMessage) -> bool {
        Self::text_content(message).is_some_and(|text| {
            text.starts_with("<system-reminder>\nMobile runtime environment (version ")
        })
    }

    /// Return the canonical names and aliases in the current post-filter tool
    /// catalog. Raw slash dispatch uses this live per-dispatch view.
    pub async fn current_effective_tool_name_projections(
        &self,
    ) -> Vec<lingxi_core::types::utf16_json::Utf16JsonProjection> {
        let tools = self.filtered_available_tools().await;
        effective_tool_name_projections(&tools)
    }

    /// Return the live, policy-filtered tool catalog in MCP's 2025-06-18
    /// `tools/list` shape. This deliberately reuses the normal model-facing
    /// schema builder so tool enablement, permission-wide denies, active-agent
    /// restrictions, descriptions, and ordering cannot drift between hosts.
    pub async fn mcp_tool_definitions(
        &self,
    ) -> Result<
        Vec<lingxi_core::types::utf16_json::Utf16JsonProjection>,
        lingxi_core::settings::SettingsError,
    > {
        let (wire, _) = self.build_wire_tools().await?;
        Ok(wire
            .into_iter()
            .filter_map(|wire| {
                let mut fields = vec![
                    (
                        "name".to_owned(),
                        lingxi_core::types::utf16_json::Utf16JsonProjection::from(wire.name),
                    ),
                    ("inputSchema".to_owned(), wire.input_schema),
                ];
                if wire.description.string_units("").is_some() {
                    fields.insert(1, ("description".to_owned(), wire.description));
                }
                lingxi_core::types::utf16_json::Utf16JsonProjection::object(fields).ok()
            })
            .collect())
    }

    /// Count the current model-visible MCP tools after the same filtering the
    /// turn prompt uses.
    pub(crate) async fn filtered_mcp_tool_count(&self) -> usize {
        self.filtered_available_tools()
            .await
            .into_iter()
            .filter(|tool| tool.is_mcp())
            .count()
    }

    /// Execute an explicit Native-style Bash input against the registered Shell
    /// tool. This direct-user path intentionally skips the model tool dispatcher,
    /// its Pre/PostToolUse hooks, and AdapterPermissionGate; the Shell tool still
    /// applies its own command validation, platform restrictions, sandbox, and
    /// owned-process cancellation boundary.
    pub async fn call_direct_bash_from_host(
        &self,
        command: lingxi_core::types::utf16_json::Utf16JsonProjection,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<tool_api::ToolCallResult, tool_api::ToolError> {
        use lingxi_core::types::utf16_json::Utf16JsonProjection;

        let tool = self
            .find_tool_for_dispatch("Shell")
            .ok_or_else(|| tool_api::ToolError::NotFound("Shell".into()))?;
        let disable_sandbox = Utf16JsonProjection::parse("true")
            .map_err(|error| tool_api::ToolError::InvalidInput(error.to_string().into()))?;
        let input = Utf16JsonProjection::object(vec![
            ("command".into(), command),
            ("dangerouslyDisableSandbox".into(), disable_sandbox),
        ])
        .map_err(|error| tool_api::ToolError::InvalidInput(error.to_string().into()))?;
        let history = self.snapshot_history().await;
        let mut context = crate::turn_loop::streaming_tool_context_base(self, history).await;
        context.tool_use_id = Some(lingxi_core::types::ToolUseId::new());
        context.cancel = Some(cancel);
        let (progress, _progress_receiver) = tool_api::progress_channel();
        tool_api::Tool::call(tool.as_ref(), input, context, progress).await
    }

    /// Execute one host-originated tool request through the same dispatcher as
    /// a model-originated tool use: schema validation, PreToolUse hooks,
    /// permission policy, sandbox-backed tool execution, PostToolUse hooks, and
    /// result shaping. `None` identifies an unknown tool before dispatch.
    pub async fn call_tool_from_host(
        &self,
        tool_use_id: lingxi_core::types::ToolUseId,
        name: String,
        input: lingxi_core::types::utf16_json::Utf16JsonProjection,
        cancel: Option<tokio_util::sync::CancellationToken>,
    ) -> Result<Option<lingxi_core::types::ContentBlock>, OrchestratorError> {
        self.dispatch_host_tool(tool_use_id, name, input, cancel, false)
            .await
    }

    /// Execute an external request whose cancellation must stop and settle its
    /// owned work rather than handing a foreground shell to a model-turn task.
    pub async fn call_tool_from_host_request(
        &self,
        tool_use_id: lingxi_core::types::ToolUseId,
        name: String,
        input: lingxi_core::types::utf16_json::Utf16JsonProjection,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<Option<lingxi_core::types::ContentBlock>, OrchestratorError> {
        self.dispatch_host_tool(tool_use_id, name, input, Some(cancel), true)
            .await
    }

    async fn dispatch_host_tool(
        &self,
        tool_use_id: lingxi_core::types::ToolUseId,
        name: String,
        input: lingxi_core::types::utf16_json::Utf16JsonProjection,
        cancel: Option<tokio_util::sync::CancellationToken>,
        request_owned: bool,
    ) -> Result<Option<lingxi_core::types::ContentBlock>, OrchestratorError> {
        if self.find_dispatchable_tool(&name).is_none() {
            return Ok(None);
        }
        let tool_uses = vec![(tool_use_id, name, input, None)];
        let (mut results, _prevent_continuation, _injected, modifiers) =
            if request_owned {
                let mut context = crate::turn_loop::streaming_tool_context_base(
                    self,
                    self.snapshot_history().await,
                )
                .await;
                context.cancellation_scope = tool_api::context::ToolCancellationScope::HostRequest;
                let dispatched =
                crate::turn_loop::tool_dispatch::dispatch_tool_uses_tracked_deferred_with_facts(
                    self, &tool_uses, cancel, None, None, None, Some(context), None, None,
                )
                .await?;
                crate::turn_loop::tool_dispatch::finish_direct_tool_dispatch(self, dispatched)
                    .await?
            } else {
                crate::turn_loop::dispatch_tool_uses_tracked(self, &tool_uses, cancel).await?
            };
        crate::turn_loop::apply_model_context_modifiers(self, modifiers).await?;
        // O3: this host-driven path writes NO transcript line at all (the block
        // is handed back to the caller), so a queued hook attachment would be a
        // chain orphan. Drain it rather than leaving the entry in the map for
        // the life of the session.
        let _ = self.take_queued_hook_attachments(&tool_uses[0].0).await;
        Ok(results.pop())
    }
}

/// Port of claude-code `HR(e) = Xt(Ue(e,{identity:!0}))` — the canonicalisation
/// applied to the model setting before it becomes `mainLoopCanonical`.
///
/// `Ue(_,{identity:true})` resolves the setting to a concrete model id (the
/// port's `resolve_user_specified_model`, which also turns a bare `opus` /
/// `opusplan` / `sonnet` alias into a wire id), and `Xt(e)` strips a trailing
/// `[1m]` long-context suffix.
///
/// Deliberately NOT `lingxi_core::host::model_capabilities::normalize_model_id`:
/// that additionally strips `-eap` and dated/Bedrock/Vertex wrappers, which
/// `HR` does not. Feeding it to the gate would gate `claude-opus-5-eap`, an id
/// the oracle's `^claude-([a-z]+)-(\d+(?:-\d+)*)$` rejects and therefore
/// leaves enabled.
pub(crate) fn canonical_main_loop_model(
    raw: &str,
    context: Option<&agent::model_resolution::ModelResolutionContext>,
) -> Option<String> {
    use lingxi_core::host::effort::{javascript_whitespace, trim_js_whitespace};
    let resolved = match context {
        Some(context) => {
            agent::model_resolution::resolve_user_specified_model(raw, context).ok()?
        }
        None => {
            // A concrete wire id can be normalized without provider facts.
            // Family aliases require actual route defaults; unwired callers
            // have no authority to choose a first-party model for them.
            let raw = trim_js_whitespace(raw);
            let normalized = raw.to_lowercase();
            let family = trim_js_whitespace(normalized.trim_end_matches("[1m]"));
            if matches!(
                family,
                "opus" | "opusplan" | "sonnet" | "haiku" | "fable" | "best"
            ) {
                return None;
            }
            raw.to_owned()
        }
    };
    let trimmed = trim_js_whitespace(&resolved);
    // `replace(/\[1m\]$/i, "")`.
    let base = if trimmed.to_lowercase().ends_with("[1m]") {
        trimmed[..trimmed.len() - "[1m]".len()].trim_end_matches(javascript_whitespace)
    } else {
        trimmed
    };
    (!base.is_empty()).then(|| base.to_string())
}

#[cfg(test)]
mod live_prompt_cache_tests {
    use super::*;
    use async_trait::async_trait;
    use lingxi_core::types::utf16_json::Utf16JsonProjection;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use tool_api::tool_trait::*;
    struct FixtureTool {
        schema: Utf16JsonProjection,
        version: Arc<AtomicUsize>,
        dynamic: bool,
    }
    #[async_trait]
    impl Tool for FixtureTool {
        fn name(&self) -> &str {
            if self.dynamic {
                "LiveFixture"
            } else {
                "StaticFixture"
            }
        }
        fn input_schema(&self) -> &Utf16JsonProjection {
            &self.schema
        }
        fn input_repair_metadata(&self) -> ToolInputRepairMetadata {
            ToolInputRepairMetadata::Known {
                schema: ToolInputRepairSchema::Advertised,
                schema_provenance: ToolInputSchemaProvenance::GeneratedBuiltin,
                exempt_top_level_keys: None,
            }
        }
        fn is_enabled(&self, _: &ToolStaticContext) -> bool {
            true
        }
        fn max_result_size_chars(&self) -> usize {
            1024
        }
        fn is_concurrency_safe(&self, _: &Utf16JsonProjection) -> bool {
            true
        }
        fn is_read_only(&self, _: &Utf16JsonProjection) -> bool {
            true
        }
        async fn check_permissions(
            &self,
            _: &Utf16JsonProjection,
            _: &tool_api::context::ToolUseContext,
        ) -> permission::PermissionResult {
            unreachable!()
        }
        async fn description(&self, _: &Utf16JsonProjection, _: &DescriptionOptions) -> String {
            "fixture".into()
        }
        fn prompt_is_dynamic(&self) -> bool {
            self.dynamic
        }
        async fn prompt(&self, _: &PromptOptions) -> Utf16JsonProjection {
            format!("version {}", self.version.load(Ordering::SeqCst)).into()
        }
        async fn call(
            &self,
            _: Utf16JsonProjection,
            _: tool_api::context::ToolUseContext,
            _: tool_api::progress::ToolProgressSender,
        ) -> Result<ToolCallResult, ToolError> {
            unreachable!()
        }
    }
    #[tokio::test]
    async fn warm_wire_cache_refreshes_live_descriptions_and_reuses_static_descriptions() {
        use crate::test_support::{
            noop_hook_executor, MockApiClient, MockOutputStream, NoOpPermissionGate,
            StaticMemoryProvider,
        };
        let root = tempfile::tempdir().unwrap();
        let version = Arc::new(AtomicUsize::new(0));
        let mut tools = tool_api::ToolRegistry::new();
        let mut fixtures: Vec<Arc<dyn Tool>> = Vec::new();
        for dynamic in [false, true] {
            let tool: Arc<dyn Tool> = Arc::new(FixtureTool {
                schema: generated_builtin_schema(&serde_json::json!({"type":"object"})),
                version: version.clone(),
                dynamic,
            });
            tools.register_builtin(tool.clone());
            fixtures.push(tool);
        }
        let orch = ConversationOrchestrator::new(
            crate::OrchestratorConfig::default(),
            Arc::new(MockApiClient::new(Vec::new())),
            Arc::new(tools),
            noop_hook_executor(),
            Arc::new(NoOpPermissionGate),
            Arc::new(MockOutputStream::new()),
            Arc::new(StaticMemoryProvider::empty()),
            root.path().to_path_buf(),
        );
        let first = orch.build_wire_tools().await.unwrap().0;
        assert!(orch
            .prompt_runtime
            .wire_tool_schema_cache
            .lock()
            .await
            .is_some());
        let schema_key = orch
            .prompt_runtime
            .wire_tool_schema_cache
            .lock()
            .await
            .as_ref()
            .unwrap()
            .key
            .clone();
        let old_token_key = deferred_token_cache_key(&schema_key, &first, &fixtures);
        orch.prompt_runtime
            .deferred_tool_token_cache
            .lock()
            .await
            .insert(old_token_key, Some(250));
        version.store(1, Ordering::SeqCst);
        let second = orch.build_wire_tools().await.unwrap().0;
        let new_token_key = deferred_token_cache_key(&schema_key, &second, &fixtures);
        assert_ne!(
            old_token_key, new_token_key,
            "a live description changes exact token-count ownership"
        );
        assert!(
            !orch
                .prompt_runtime
                .deferred_tool_token_cache
                .lock()
                .await
                .contains_key(&new_token_key),
            "an old description's token count must not be reused"
        );
        assert_eq!(
            first
                .iter()
                .find(|tool| tool.name == "LiveFixture")
                .unwrap()
                .description
                .string_at(""),
            Some("version 0")
        );
        assert_eq!(
            second
                .iter()
                .find(|tool| tool.name == "LiveFixture")
                .unwrap()
                .description
                .string_at(""),
            Some("version 1")
        );
        assert_eq!(
            second
                .iter()
                .find(|tool| tool.name == "StaticFixture")
                .unwrap()
                .description
                .string_at(""),
            Some("version 0")
        );
    }
}
