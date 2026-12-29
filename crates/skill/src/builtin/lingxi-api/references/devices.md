# Computer Use and native device tools

Identify the requested device and the execution host separately. Answer for
the platform the user names. If it is unclear, use the session's host and
catalog or ask which device and build they mean. Missing tools alone cannot
identify the build. This guide grants no access.

When viewing a paired computer from Web, Android or iOS, [Remote
Control](webrtc.md) uses the **computer's** tools, permissions and files.
Resolve pending Computer Use approvals on that computer. Pairing grants
no control over the viewing device.

## Android

**Direct** exposes `android_use` when its native host is registered. In
**Settings → Computer Use** (设置 → Computer Use), enable the app's
Accessibility service, allow control notifications, select the target apps
and minimum tiers, then **Start Control Session** (启动控制会话). Android 10
also asks for screen capture. The selected model may receive screen text
and screenshots. **Google Play** builds omit local Computer Use.

- For an action, check `status` then `list_granted_apps`. Saved selections
  and browser defaults do not grant access. `request_access` only verifies
  existing grants. The user must start the session and approve any changes.
- **Read-only** (只读) observes. **Click** (点击) adds taps and gestures. For either,
  have the user bring the app to the foreground. **Full** (完整) also allows
  `open_app`, text input and navigation. System UI needs its own grant.
- Use the actual authorized package, including for a browser. Prefer
  `ui_tree` or `find` and fresh node IDs after changes. Respect protected
  screens and one-time confirmations. Never substitute shell commands.
  Listening and speaking have separate settings.
- Stop in Settings or the notification to revoke grants. Screen lock,
  service loss, 30 minutes idle or two hours total also end the session.

## iOS

There is no local cross-app `ios_use` or `android_use` control channel.
Use only the available native device actions. Opening a URL or a share
sheet cannot confirm completion in another app.

## Desktop

For the macOS native backend check **Settings → Coding → Computer use**
(设置 → 编码 → Computer use), OS permissions and app approval. **Any App**
enables the feature. Each app still needs approval. Clipboard and system
shortcuts have separate grants. Use the advertised `mcp__computer-use__*`
tools, such as `mcp__computer-use__request_access`.

Browser control is separate. In **Computer use → Browser**, check the
Chrome extension connection, session tab group and site grants. Use
`browser` or `mcp__claude-in-chrome__*` according to the catalog.
Installing the native messaging host alone does not establish a connection.

## Web

Standalone Web Chat has its own capabilities and no local native Computer
Use host. To work on a paired computer, open `/remote` and select that
host's session. A visible preview alone gives no control.

## CLI

Check the actual command and tool catalog. An interactive macOS CLI with
the native backend and prompts enabled can handle Computer Use approvals.
A headless run may omit the tools or deny requests that require approval.
The guide itself may be unavailable when skills or slash commands are disabled.

## Other mobile tools

When registered, `mobile-device` covers `device_status`, `clipboard`,
`share`, `notification`, `haptics` and `open_url`. `mobile-personal-context`
covers `location`, `calendar` and `contacts`. Narrow truncated queries.
For camera or microphone use see [Media](media.md). For shell and Git
see [Mobile Linux](mobile-linux.md).
