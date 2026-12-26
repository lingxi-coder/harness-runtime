# Mobile Linux execution

Use the host's reported backend, ABI, rootfs state, guest cwd and writable
mounts when diagnosing Mobile Shell, Git or an internal Mobile-hosted Local App.

| Target | Execution |
| --- | --- |
| Android | PRoot on supported devices and builds |
| Physical iOS | iSH on supported devices and builds |
| iOS simulator | Unavailable guest backend. It can check linking and API integration only. |
| Mobile viewing a Desktop app | The backend runs on Desktop. See [Remote Control](webrtc.md). |

If the runtime is unavailable, use its reported reason and native setup or
repair entry. Rootfs verification, repair and reset belong to the host.
A missing package or wrong path alone does not call for resetting the guest.
A command run on a different machine cannot verify Mobile execution.

Native paths, guest paths and app-relative paths have different roots.
Resolve them through the active host. Install dependencies in the target
project for its ABI. Avoid copying Desktop binaries, virtual environments
or `node_modules`. PRoot and iSH provide compatibility and do not guarantee
security isolation.

Use the actual shell or Git schema. Check process output, readiness and
exit state. Streaming, PTYs and background execution depend on host support
and lifecycle. Reconnecting does not prove an earlier process survived.

For SDK work check the pinned mobile-linux-runtime `crates/mobile-linux-api`
and platform wrappers for probe, boot, process handles and shutdown.
Harness integration lives in
`crates/runtime/src/mobile/host/{linux_runtime,assembly}.rs` and
`crates/tools/{shell-mobile,git-mobile}`.
