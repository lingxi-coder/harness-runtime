//! Model output for macOS sandboxed commands. The structured stderr and raw
//! violation store keep their original records for auditing.
use sandbox::SandboxRuntimeConfig;
use std::path::Path;

fn event(line: &str) -> Option<(&str, &str)> {
    let (process, tail) = line.split_once('(')?;
    let (pid, reason) = tail.split_once(") deny(1) ")?;
    (!pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit())).then_some((process, reason))
}

fn reported_read(stderr: &str, path: &Path) -> bool {
    stderr.lines().any(|line| {
        let Some(file) = line.strip_suffix(": Operation not permitted") else {
            return false;
        };
        let file = file.split_once(": ").map_or(file, |(_, file)| file);
        !file.is_empty() && path.ends_with(file)
    })
}

// Seatbelt's log stream can arrive after waitpid. Only wait for a
// corresponding read event on a failed access, never trust stderr by itself.
pub(super) async fn collect_read_events(
    runner: &dyn tool_api::SandboxRunner,
    command: &str,
    stderr: &str,
    lines: &mut Vec<String>,
) {
    if !stderr.contains(": Operation not permitted") {
        return;
    }
    for delay in [10, 30, 80, 160] {
        if lines.iter().any(|line| {
            event(line)
                .and_then(|(_, reason)| reason.strip_prefix("file-read-data "))
                .is_some_and(|file| reported_read(stderr, Path::new(file)))
        }) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        *lines = runner.command_violations(command).await.lines;
    }
}

pub(super) fn render(
    stderr: &str,
    violations: &[String],
    config: &SandboxRuntimeConfig,
    failed: bool,
) -> String {
    let mut pending = None;
    let mut keep = Vec::new();
    for line in violations {
        let Some((process, reason)) = event(line) else {
            keep.push(line.clone());
            continue;
        };
        if process == "cat" && reason == "sysctl-read kern.iossupportversion" {
            continue;
        }
        if let Some(path) = reason.strip_prefix("file-read-data ") {
            let path = Path::new(path);
            if !config.filesystem.disabled
                && config
                    .filesystem
                    .deny_read
                    .iter()
                    .any(|root| path.starts_with(root))
            {
                // The outermost pending directory owns the hint, regardless
                // of the order of overlapping entries in the settings.
                let ask = config
                    .pending_read_paths
                    .iter()
                    .filter(|root| path.starts_with(root))
                    .min_by_key(|root| root.len());
                let reported = reported_read(stderr, path);
                if reported {
                    pending = pending.or(ask);
                }
                if reported || (ask.is_some() && stderr.is_empty()) {
                    continue;
                }
            }
        }
        keep.push(line.clone());
    }
    let mut display = super::append_sandbox_violations(stderr, &keep);
    if let Some(root) = pending {
        display.truncate(display.trim_end().len());
        display.push_str(if failed { "\n\n" } else { "\n" });
        display.push_str(&format!("The sandbox keeps {root} closed until it's allowed, and no one allowed it. Tell the user, and don't look for another way"));
    }
    display
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_358_only_reports_the_confirmed_pending_path_once() {
        let mut config = SandboxRuntimeConfig::default();
        config.filesystem.deny_read = vec!["/work/private".into(), "/work/denied".into()];
        config.pending_read_paths = vec!["/work/private".into()];
        let file = "cat(12) deny(1) file-read-data /work/private/a".to_owned();
        let plain = "cat: private/a: Operation not permitted\n";
        let note = "The sandbox keeps /work/private closed until it's allowed, and no one allowed it. Tell the user, and don't look for another way";
        for (failed, gap) in [(true, "\n\n"), (false, "\n")] {
            assert_eq!(
                render(plain, &[file.clone(), file.clone()], &config, failed),
                format!("{}{gap}{note}", plain.trim_end())
            );
        }
        assert!(render("", std::slice::from_ref(&file), &config, true).is_empty());
        let denied = "cat: denied: Operation not permitted\n";
        assert_eq!(
            render(
                denied,
                &["cat(2) deny(1) file-read-data /work/denied".into()],
                &config,
                true
            ),
            denied
        );
        let other = render(denied, &[file], &config, true);
        assert!(!other.contains(note));
        assert!(other.contains("file-read-data /work/private/a"));
    }

    #[test]
    fn sandbox_358_nested_ask_uses_the_outermost_directory() {
        let mut config = SandboxRuntimeConfig::default();
        config.filesystem.deny_read = vec!["/work/private/a".into(), "/work/private".into()];
        config.pending_read_paths = config.filesystem.deny_read.clone();
        let file = "cat(12) deny(1) file-read-data /work/private/a".to_owned();
        let plain = "cat: private/a: Operation not permitted\n";
        let expected = "cat: private/a: Operation not permitted\n\nThe sandbox keeps /work/private closed until it's allowed, and no one allowed it. Tell the user, and don't look for another way";
        for _ in 0..2 {
            assert_eq!(
                render(plain, std::slice::from_ref(&file), &config, true),
                expected
            );
            config.pending_read_paths.reverse();
        }
    }

    #[test]
    fn sandbox_358_preserves_unrelated_diagnostics() {
        let probes = [
            "cat(8) deny(1) sysctl-read kern.iossupportversion".into(),
            "sysctl(8) deny(1) sysctl-read kern.iossupportversion".into(),
            "cat(x) deny(1) sysctl-read kern.iossupportversion".into(),
            "cat(8) deny(1) network-outbound example.test:443".into(),
        ];
        let display = render("", &probes, &SandboxRuntimeConfig::default(), false);
        assert_eq!(
            display,
            super::super::append_sandbox_violations("", &probes[1..])
        );
    }
}
