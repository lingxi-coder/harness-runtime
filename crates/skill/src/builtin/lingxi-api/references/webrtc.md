# Remote Control and WebRTC

## Pair and continue a session

1. Sign in on Desktop and enable **Remote Control** in Settings. Keep
   LingXi running and the computer online.
2. On the viewing device open the remote page (`/remote` on Web), sign in
   with the same account and select the computer.
3. On first use compare the pairing codes and approve on the computer.
   Open the intended host session or Bot. Work and files stay on
   that computer.

Team membership and friendship grant no pairing rights. The CLI
`lingxi remote-control` handler returns `NOT_IMPLEMENTED`. It cannot start
this Desktop service.

## Connection problems

| Symptom | Check |
| --- | --- |
| Computer missing | Account, host connectivity, Remote Control switch and administrator policy |
| Computer visible but session or Bot missing | Remote-access switch for that session or Bot, current viewer approval and host availability |
| App missing | Public releases disable [Local Apps](local-app.md) and local providers. Pairing cannot restore them. Open [cloud cards](datasets.md) in their authorized conversation. |
| Asked to pair again | Private browsing may discard pairing. Forgetting a computer in the browser leaves Desktop's device record in place. Remove it there as well for revocation. |
| Camera or microphone unavailable | Check [Media](media.md) sources, readiness and permissions for the requested device. A control connection alone grants no capture rights. |

## Integrating a viewer

The control link negotiates a separate media peer. Distinguish signaling,
control and fallback transport from actual audio/video streams. File
transfer has its own grants. Local App access requires a separate internal host.
Do not expose host administration through a page or assume transport types
are callable model tools.

Check Harness `packages/webrtc/{core,media}` and product
`packages/remote-control-client/src/{media,host_media}.rs`,
`apps/electron/src/main/remoteControl` and
`apps/cli/host/src/commands/remote_control.rs`.
