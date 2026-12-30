//! Protocol version constant + semver helpers.
//!
//! `CLIENT_PROTOCOL_VERSION` is the distinct, client-facing protocol version
//! (governing decision §0.10), separate from `bridge::BRIDGE_PROTOCOL_VERSION`.
//! Both are exchanged independently in the handshake. The version-guard
//! (F1-09) treats this as a STRUCTURAL diff: a removed/renamed/retyped variant
//! or field requires a MAJOR bump; a new variant or new optional field is
//! additive and requires no bump.

/// The client::protocol contract version, pinned for the M10 foundation
/// (decision §0.10). A change here is a deliberate, reviewed bump.
///
/// Bumped to 2.0.0 (app questionnaire, Task 2 fix-forward): removing
/// `AppRecordDto.template` / `AppManifestDto.template` (the core
/// `AppRecord`/`AppManifest` no longer carry a template — apps
/// are now designed from a free-text `brief`) is a BREAKING structural
/// change per the F1-09 guard.
///
/// Bumped to 3.0.0 when the static catalog and its command/event fields were
/// removed in favor of the dynamic brief/questionnaire/plan contract. Those
/// removals are BREAKING structural changes under the F1-09 guard, so this is
/// a real major bump rather than an additive protocol revision.
///
/// Bumped to 4.0.0 when app records began carrying the persisted
/// `git_enabled` creation choice.
///
/// Bumped to 5.0.0 when the app designer/generation pipeline was
/// removed from the wire contract: the design/questionnaire/plan/generation
/// command, event, and DTO families are gone and `AppWorkflowStateDto`
/// collapsed to `draft` / `ready`. Removals are BREAKING structural changes
/// under the F1-09 guard, so this is a real major bump.
/// Bumped to 6.0.0 when `DeviceContextDto` shrank to the stable
/// `os`/`form_factor` target pair. The viewport, safe-area, color-scheme,
/// reduced-motion and input-mode fields were removed: they are live values
/// the generated page reads from `window.lingxi.v2.deviceContext`, and the
/// record is now written by the host from its own device facts rather than
/// declared by the agent. Removals are BREAKING under the F1-09 guard.
/// Bumped to 7.0.0 for the create-flow reshape: creating an app no longer
/// defers to an intake conversation. The library's create sheet resolved the
/// name and the surface up front and then created the app outright with
/// `CreateApp.surface`, so the app's very first conversation is already rooted
/// in the app's own workspace, and `AppEventDto::AppCreated` names the record
/// that landed.
///
/// Bumped to 8.0.0 for the conversational create flow. This one IS breaking
/// under the F1-09 guard — the diff removes entries, it does not only add them:
///
/// - REMOVED the create sheet's identity-proposal command and its answering
///   event (the host's pre-creation guess at a name and a surface). "+" now
///   creates an empty shell and the app's own conversation settles both, so
///   there is nothing left to guess at before anything exists. Named
///   descriptively rather than by symbol so the deletion sweep's zero-hit grep
///   for those identifiers stays honest.
/// - ADDED `CreateApp.mode` (`shell` / `scaffolded`) — required, so an existing
///   client's `CreateApp` no longer deserializes. That is deliberate: the mode
///   is the single decision point for whether a scaffold lands, and a default
///   would let a client that never heard of shells mint one by accident.
/// - ADDED `AppRecordDto.scaffolded` — required, no serde default, for the same
///   reason: a record whose shell-ness is guessed is worse than a record that
///   fails to parse.
/// - ADDED the `request_id` correlation key on `CreateApp`,
///   `AppEventDto::AppCreated` and `ClientEvent::AppOperationFailed`, so the
///   caller that started a creation can recognise its own outcome instead of
///   inferring it from whatever record appeared last.
///
/// `snapshots/blessed_major.txt` is re-blessed in lockstep with EVERY
/// `contract_index.json` bless, additive ones included — its job is to answer
/// "what major was checked in", and a sidecar left behind at the previous
/// major silently satisfies the next breaking change's `current > blessed`
/// check with no bump at all.
///
/// Bumped to 9.0.0 for runtime-profile persistence. This is breaking under the
/// F1-09 guard because `AppManifestDto` now carries two new optional records
/// (`runtime_profile`, `dependency_snapshot`) whose UniFFI layout changes the
/// native bindings. The wire JSON is additive, but the mobile bindings are
/// positional and must version-lock with the host.
///
/// Bumped to 10.0.0 for the Phase 9 app plugin cutover. This removes the
/// obsolete runtime-profile selection command/event/capability path: runtime
/// family confirmation now flows only through the Host-owned app create
/// confirmation sheet and plugin commands, so keeping the old client command
/// family would preserve a dead incompatible UniFFI surface.
///
/// Bumped to 11.0.0 for mobile session-mode propagation. Session rows, app
/// session rows, and session started/resumed/forked events now carry a
/// required Chat/Code mode, and the Android/iOS launch configs gained a
/// session-mode field. Those binding layouts are positional on mobile, so this
/// is a real major bump.
///
/// Bumped to 12.0.0 for the shared provider model catalog. The protocol adds a
/// new `ProviderModelCatalog` event and a new `ProviderModelCatalogEntryDto`
/// record consumed by Android/iOS/Desktop settings and picker filtering. The
/// JSON addition is wire-additive, but the UniFFI-generated native enums and
/// records change shape, so mobile bindings version-lock with the host.
///
/// Bumped to 13.0.0 for the `receipt` removal (r1-backlog-native-confirmation-13).
/// `AppCreateConfirmationRequestDto::receipt` and
/// `McpProposalApprovalRequestDto::receipt` had no production emitter --
/// both sheets are raised BEFORE the user answers, while `McpReceiptBook::issue`
/// mints only after approval -- and with both gone `ReceiptStatusDto`
/// had no production producer or reader either, so the record went too. Both
/// fields were LAST in their records, so nothing that survives moved ordinal;
/// the bump is required because the structural guard treats any REMOVED indexed
/// leaf as breaking, not because a surviving field shifted.
///
/// `CompactionStatus` is appended after every existing ClientEvent variant;
/// existing native ordinals and field layouts are unchanged. Per §0.10 this
/// additive lifecycle event keeps 13.0.0 and updates the contract index only.
/// 13.1.0 appends TaskMessage for trusted human task follow-ups. Existing
/// variant ordinals and payload layouts are unchanged.
///
/// Bumped to 14.0.0 for multi-connection providers. `ProviderModelCatalogEntryDto`
/// gains `group` + `connection_id`, which say that several catalog entries are
/// one vendor reached different ways (a domestic and an international host, or
/// several API keys) rather than unrelated providers. The JSON is additive and
/// both fields are LAST in the record, but the UniFFI-generated native record
/// grows two fields and mobile binding layouts are positional — the same reason
/// 9.0.0 and 12.0.0 were real majors for otherwise wire-additive additions
/// (12.0.0 was this very record). Mobile bindings version-lock with the host.
/// Bumped to 17.0.0 for the unified audio operation/request contract. The old
/// split voice/STT/TTS operation and result DTOs were replaced by a single
/// owner-scoped request, targeted cancellation, structured outcomes, status,
/// and capability snapshots; mobile bindings change positionally as well.
/// Bumped to 18.0.0 for the current Mod UI control protocol: session-bound
/// render/module/message/client-fault/client-press and host-local VM operation
/// requests, correlated JSON results, client-module frames, and targeted site
/// invalidations. The generated mobile bindings grow new command and event
/// variants, so this release intentionally advances the protocol major.
/// Bumped to 19.0.0 for UUID-addressable child transcript rows. Live messages
/// require their row identity, snapshots retain original message indices and
/// complete synthetic API-error metadata, and child tombstones delete by UUID.
/// The snapshot element and native binding layouts change; no old row format
/// is accepted by this current contract.
/// Bumped to 20.0.0 because `TerminalApiError` now requires the provider's
/// `stop_reason` alongside API status and native terminal reason. This changes
/// an existing serialized event layout and distinguishes statusless refusals
/// from provider API errors without inferring from rendered text.
///
/// Bumped to 21.0.0 because the existing `UiLog`, `UiToast` and `UiStatus`
/// text fields now use `ClientTextDto` so isolated UTF-16 code units survive
/// the native client boundary. `AppAgentTurnResponseDto.text` also uses the
/// source-preserving `ClientTextDto` introduced by the UTF-16 carrier update.
/// These retyped fields change generated UniFFI record layouts. `UiNotify` is
/// appended and does not add another breaking change.
///
/// Bumped to 22.0.0 for exact prompt/slash input text, command catalog fields,
/// agent summaries and compaction summaries. These existing fields now carry
/// `ClientTextDto`; JSON remains string-valued while UniFFI layouts change.
/// Current hosts and generated native consumers must use the same contract.
///
/// Bumped to 23.0.0 because `SkillAdminCommandDto.target` now carries
/// `Option<ClientTextDto>` instead of `Option<String>`. The optional JSON value
/// remains string-shaped, but the generated UniFFI record layout changes.
///
/// Bumped to 20.0.0 when the app families left the client protocol. Apps are an
/// externally installed plugin now: the app/bridge/plugin command families
/// (`ListApps` … `DeleteApp`, `ExecuteAppBridgeRequest`, `ResolveApp*`,
/// `PluginCommand`), the `App*` events and their DTOs are gone. Removals are
/// BREAKING structural changes under the F1-09 guard, and the generated mobile
/// bindings change positionally.
/// Bumped to 21.0.0 for persisted message clocks. `MessageDto` gains an optional
/// timestamp; JSON remains additive, while the UniFFI record layout grows and
/// native clients must regenerate their version-locked bindings.
/// Version 25 carries source-preserving UTF-16 strings in ClientEvent::Error and
/// the SetModel/NewSession model-selection fields. JSON remains string-shaped,
/// while the generated native layouts change. Side Chat variants append after
/// the protocol-25 frozen prefixes and preserve all existing native ordinals.
/// Version 26 adds resolved context budgets and exact pricing intervals to
/// model records. Generated native bindings must be rebuilt with the runtime.
/// Version 27 removes the duplicated legacy raw diff fields from ToolResult and
/// requires host-derived `header` / `display` projections on tool blocks and
/// tool events. `ToolResultDisplayDto.diff` remains optional for non-diff tools.
/// Version 28 requires ordered inline image attachments on RunSlashCommand.
/// Version 29 carries prompt suggestions as exact UTF-16 text in native
/// bindings while preserving their JSON string wire representation.
/// The 29.0.0 media additions append host-private media-service, media-control,
/// media-device and media-connection request/response variants and introduce
/// new DTO families. They do not retype or remove an existing field/variant;
/// host routing keeps these control messages outside model history and AG-UI.
/// Version 30 adds attachment-scoped media/audio owners and requires an opaque
/// operation incarnation in media references, responses, and cancellation.
/// Native bindings and bridge peers must be regenerated together.
/// Version 31 introduces provider-account routing.
/// Version 32 combines fixed session modes, context manifests and handoffs with
/// provider accounts, and removes the mutable-mode notification. Native
/// bindings must be regenerated together with the host.
/// Version 32.1 adds host-private Side Chat checkpoints and non-executing restore.
/// `PageBlock` is appended after every existing ClientEvent variant. Existing
/// native ordinals are unchanged, so this additive event keeps 32.1.0 and
/// updates the contract index only.
/// Version 33 requires `by_account` on `CostDto` and `CostUpdate`. The array is
/// always present; a missing field is not filled from an older total, and the
/// generated native record no longer defaults it.
/// Version 34 adds takeover/teaching interaction metadata and response choices
/// to computer-access records. The JSON fields are optional, but the generated
/// UniFFI request/response record layouts change. Native libraries and generated
/// Kotlin/Swift bindings must be regenerated and shipped together.
/// Version 35 removes the script-resume command, its event, the associated
/// progress callback, and obsolete task and permission fields. The Agent
/// icon now identifies the tool it represents. Regenerate both native bindings.
pub const CLIENT_PROTOCOL_VERSION: &str = "35.0.0";
