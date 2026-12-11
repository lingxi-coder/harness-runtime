# Goal contracts for Claude Code 2.1.345

The reference is the macOS arm64 executable for [Claude Code 2.1.345](https://github.com/anthropics/claude-code/releases/tag/v2.1.345) with SHA-256 `5aa4a299fe6fc9d03003c1e98684b2f27ccb9ebf0f29fd0467e98eacd5ab737c`.

The [live oracle](../../scripts/tests/goal_345_live_oracle.py) runs the unmodified executable with temporary settings and a loopback Messages server. The [captured fixture](../../crates/command-api/tests/fixtures/goal_2_1_345_live.json) records status and clear output, disabled-command handling, ordered local SDK frames, the UTF-16 limit, kickoff content blocks, evaluator input, and the next request after an unmet verdict. The script replaces session and prompt identifiers and paths in the evaluator arguments while retaining key order and formatting. The local SDK frames use compact JSON with stable field order and placeholders for per-run identifiers and timestamps. Run it from the Runtime checkout.

```sh
python3 scripts/tests/goal_345_live_oracle.py --check
python3 scripts/tests/goal_345_tools_oracle.py --check
```

The model-facing tools are `SetGoal`, `GetGoal`, and `PauseGoal`. `SetGoal` accepts `ProposeGoal` as a compatibility alias. Direct set activates the Stop evaluator immediately. Replacing an active goal goes through approval. An approved proposal activates before its queued `Goal set` message, and the queue admits that message only while its goal and session are current. A paused goal still records evaluator results and can finish as met or impossible. Human input resumes its continuation.

Goal Stop payloads use the selected provider model and its effective context size. The captured evaluator instructions match the prior reference. The runtime renders its own product name in the evaluator’s system prompt. Goal conditions retain their source UTF-16 units through the kickoff, including text that resembles inline shell markup. The bridge and mobile host accept `/goal clear` during a running turn. The paired Remote Control gateway dispatches `/goal` with the viewer’s turn ID.

The achieved transcript attachment counts output tokens from the main and evaluator requests since activation. The live oracle captures that attachment and the local SDK result after resuming an achieved session. A PTY replay also confirmed that interactive completion shows duration, Stop evaluations and output tokens. Interactive `/goal` renders the no-goal text and the achieved report from the transcript. The text is shown in LingXi’s own interface. Additional PTY replays captured the active panel after resume, the panel after a model-issued `PauseGoal`, and the panel after nine unmet evaluations. The status text keeps the two pause explanations distinct. Resuming the paused transcript in stream JSON returned the compact active status with zero evaluations.

The native set and unmet attachments contain the condition and, for unmet evaluations, the reason. The runtime writes those payloads and reads existing session records that carry the older goal snapshot. An interactive resume of a paused native Goal restored its condition, reset its timer and turn count, and showed it as active again.

The [interactive tool replay](../../scripts/tests/goal_345_tools_oracle.py) captures ordered declarations and model-facing results from an isolated terminal in eager and deferred tool-loading modes. The [tool fixture](../../crates/tools/ui/tests/fixtures/goal-tools-2.1.345.json) includes direct activation, a new goal’s first-turn pause guard, pausing an active manual goal, and proposing a replacement while the current goal is active. The replay accepts the approval in the isolated terminal and captures the next model request’s `Goal set` block. It excludes request-level reminders appended after the tool result. Rust tests compare the serialized declarations in both loading modes and the captured result text.

## Mobile workspace consent

An Android or iOS user who first sets a Goal in an untrusted workspace can approve the built-in evaluator through the native question card. The grant is scoped to the app account and the exact directory identity, including after engine recreation. Native secure storage retains the approval when available. An approval applies to Goal and leaves the wider workspace and hook policies in place. SetGoal proposals and evaluator continuation use the same workspace check.

The Android installer validates the archive against the same branded `<config>-workspaces` path as the Rust SDK. Mobile prompt hooks record evaluator responses against the session’s cost tracker so the achieved report includes their output tokens.

The App native acceptance tests passed on Android API 37 and the iOS 27.0 simulator. Both drove the real UniFFI engines against a loopback Messages provider and covered trust denial and approval, clearing during a live turn, completion after an unmet verdict, impossible and paused outcomes, cold transcript resume, and a separate approval prompt in a child directory. Both completion notices reported two checks and 20 output tokens. Android used the app’s Keystore-backed store. The unsigned iOS simulator build used an isolated secure-storage test adapter.

The initial App QA builds used a local Runtime override. Android used an installer built from Mobile Linux SDK commit `e3aa9fae09eabcb49ceec11fb077280cfb3e88b1`. Builds from the published pins are verified separately.
