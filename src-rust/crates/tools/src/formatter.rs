// formatter.rs — run a configured file formatter after writes/edits.

use crate::ToolContext;

/// Try to format a file using any configured formatter.
/// Returns silently if no formatter is configured or the formatter fails.
pub async fn try_format_file(path: &str, ctx: &ToolContext) {
    let formatters = &ctx.config.formatter;
    if formatters.is_empty() {
        return;
    }

    // Determine the file's extension (with leading dot, e.g. ".ts").
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e))
        .unwrap_or_default();

    for fmt in formatters.values() {
        if fmt.disabled || fmt.command.is_empty() {
            continue;
        }
        if !fmt.extensions.iter().any(|e| e == &ext) {
            continue;
        }

        let mut cmd = tokio::process::Command::new(&fmt.command[0]);
        let mut file_injected = false;
        for arg in &fmt.command[1..] {
            if arg == "$FILE" || arg == "{file}" {
                cmd.arg(path);
                file_injected = true;
            } else {
                cmd.arg(arg);
            }
        }
        // Append the file path if no explicit placeholder was present.
        if !file_injected {
            cmd.arg(path);
        }

        // Run with a 30-second timeout; silently ignore all errors. The
        // formatter (and anything it starts) is killed when it times out or
        // when this future is dropped (the edit's tool call was cancelled).
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        crate::pty_bash::isolate_process_group(&mut cmd);
        if let Ok(mut child) = cmd.spawn() {
            let mut tree_guard = crate::pty_bash::ChildTreeGuard::new(child.id());
            match tokio::time::timeout(std::time::Duration::from_secs(30), child.wait()).await {
                Ok(_) => tree_guard.disarm(),
                Err(_) => tree_guard.kill_now(),
            }
        }

        // Only apply the first matching formatter.
        break;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;

    fn running(marker: &str) -> Option<bool> {
        let out = std::process::Command::new("pgrep").arg("-f").arg(marker).output().ok()?;
        Some(!out.stdout.is_empty())
    }

    /// A formatter run whose caller is cancelled (the edit's future is
    /// dropped) is killed with its children, not left running.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dropped_formatter_run_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = crate::test_support::allow_all_context(dir.path().to_path_buf());
        // `sh -c` runs the sleep as a child: the whole group must go.
        ctx.config.formatter.insert(
            "slow".to_string(),
            claurst_core::config::FormatterConfig {
                command: vec!["sh".into(), "-c".into(), "sleep 31343; true".into(), "fmt".into()],
                extensions: vec![".fmtx".into()],
                disabled: false,
            },
        );
        let file = dir.path().join("a.fmtx");
        std::fs::write(&file, "x").unwrap();
        let path = file.display().to_string();
        let task = tokio::spawn(async move { try_format_file(&path, &ctx).await });
        let mut started = false;
        for _ in 0..100 {
            if running("sleep 31343") == Some(true) {
                started = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if running("sleep 31343").is_none() {
            return; // no pgrep here
        }
        assert!(started, "the formatter ran");
        task.abort();
        let _ = task.await;
        let mut gone = false;
        for _ in 0..100 {
            if running("sleep 31343") == Some(false) {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(gone, "the cancelled formatter and its child were killed");
    }
}
