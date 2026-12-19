# Computer, browser and native device tools

Identify the target device and the tool this session exposes. For a remote
source check [Remote Control](webrtc.md) first. A device name, open tab or SDK
declaration alone cannot establish control.

| Target | Check |
| --- | --- |
| Desktop app | On macOS the `computer` backend needs device settings, approval for the application and OS permissions. **Any App** is a master switch. It does not approve every app. Clipboard and system shortcuts have separate grants. |
| Browser tab | The `browser` integration uses a connected Chrome extension and native messaging on macOS. Check connection status and the authorized session's tab group. Installing the native host alone is insufficient. |
| Android UI | Look for `android_use` on Direct builds. The Google Play feature provider explicitly reports Computer Use unavailable. |
| Mobile device | When registered, `mobile-device` covers `device_status`, `clipboard`, `share`, `notification`, `haptics` and `open_url`. |
| Mobile personal context | `mobile-personal-context` covers `location`, `calendar` and `contacts`. Calendar and contacts provide bounded reads. Narrow a truncated query before claiming complete results. |

Use the current schema and the exact authorized app, device or tab. A
successful `open_url` or share-sheet handoff alone cannot confirm delivery.
Respect a denial or cancellation. For camera or microphone use see
[Media](media.md). For shell and Git see [Mobile Linux](mobile-linux.md).

Check Harness `crates/tools/{computer-use,android-use,mobile}`,
`crates/runtime/src/mobile/device_skills`, product
`docs/desktop-computer-use-permissions.md` and each Android channel's
`ComputerUseFeatureProvider.kt`.
