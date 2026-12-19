# Media and realtime assistance

Use the registered `media` skill and its host-filtered tool schemas when
the user requests execution. For a named remote device verify the selected
[connection](webrtc.md) and the sources it exposes before opening hardware.
Keep the exact typed references returned by the host.

| Intent | Operations when available |
| --- | --- |
| Find a source or check readiness | `media_sources`, `media_status` |
| Take a still or select media | `media_capture` with a listed source |
| Record and finalize | `media_record`, then `media_stop` with its recording reference |
| Transcribe speech | `media_transcribe` with the correct live-source or stored-media input |
| Produce speech, play an asset or speak directly | `media_synthesize`, `media_play` or `media_speak`, according to the requested result |
| Start or adjust live assistance | `media_session_start`, `media_session_update` |
| Observe, wait or stop | `media_observe`, `media_wait` or `media_stop` with the appropriate reference |

An `observation` session inspects a live source. A `conversation` session
can hand the current interactive Agent to realtime assistance after host
admission. Confirm a successful start before claiming live guidance.
If conversation is unavailable, ask before substituting observation.

A recording start needs a separate completion check. Keep the operation
reference after a bounded wait. Describe visual content only from returned
pixels and speech only from transcript or event text. A label, ID or byte
count contains neither.

Check OS permission, resource contention, installed speech models and the
selected connector's modality support separately. Local audio selection
does not authorize a cloud upload. [App Agent](local-app.md) input and
permissions are independent of the main chat.

Check Harness `crates/tools/media/skill/SKILL.md`,
`crates/runtime/src/media_skill.rs`, `crates/media-api` and product
`apps/audio-provider/src/{media_host,media_attachment}.rs`.
