//! Exercise the exact pipe used by the Node room owner.
use lingxi_webrtc_room::{MAX_MEMBERS, SAMPLES};
use std::io::Write;
use std::process::{Command, Output, Stdio};

fn mix(input: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_lingxi-room-pcm"))
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

fn frames(levels: &[i16]) -> Vec<u8> {
    levels
        .iter()
        .flat_map(|value| value.to_le_bytes().repeat(SAMPLES))
        .collect()
}

#[test]
fn successive_windows_change_roster_without_replaying_old_audio() {
    let mut request = vec![2];
    request.extend(frames(&[-1234, 25678, 20]));
    request.push(1);
    request.extend(frames(&[29000, -42]));
    let reply = mix(&request);
    assert!(reply.status.success());
    assert_eq!(reply.stdout, frames(&[25698, -1214, -42]));
}

#[test]
fn incomplete_or_oversized_windows_emit_no_partial_audio() {
    for input in [vec![0], vec![(MAX_MEMBERS + 1) as u8], vec![1; SAMPLES * 4]] {
        let reply = mix(&input);
        assert!(!reply.status.success());
        assert!(reply.stdout.is_empty());
    }
}
