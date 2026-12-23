use aionui_runtime::{Builder, kill_process_tree};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::io;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};

use super::types::*;
use crate::quota::vault::isolated_runtime;

#[async_trait]
pub trait BackgroundTaskHost: Send + Sync {
    async fn command(&self, spec: &CommandSpec) -> Result<String>;
    async fn command_action(&self, spec: &CommandSpec) -> Result<String> {
        self.command(spec).await
    }
    async fn scheduled(&self, selector: &ScheduleSelector, action: Option<Action>) -> Result<Value>;
}
#[async_trait]
pub trait CronHost: Send + Sync {
    async fn status(&self, user: &str, spec: &CronSelector) -> Result<Value>;
    async fn action(&self, user: &str, spec: &CronSelector, action: Action) -> Result<Value>;
}
pub struct SystemHost;
impl SystemHost {
    fn check() -> Result<()> {
        if isolated_runtime() {
            Err(TaskError::isolated())
        } else {
            Ok(())
        }
    }
}
fn failed(e: impl std::fmt::Display) -> TaskError {
    TaskError::new(502, "BACKGROUND_TASK_HOST_FAILED", e.to_string())
}

async fn bounded_read(mut pipe: impl AsyncRead + Unpin, limit: usize) -> io::Result<(Vec<u8>, bool)> {
    let mut buf = [0; 8192];
    let mut bytes = Vec::new();
    let mut truncated = false;
    loop {
        let n = pipe.read(&mut buf).await?;
        if n == 0 {
            return Ok((bytes, truncated));
        }
        let keep = n.min(limit - bytes.len());
        bytes.extend_from_slice(&buf[..keep]);
        truncated |= keep < n;
    }
}
async fn execute(mut builder: Builder, timeout: u64, require_complete_json: bool) -> Result<String> {
    SystemHost::check()?;
    builder
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("PYTHONIOENCODING", "utf-8")
        .env_remove("AIONCORE_BOOTSTRAP_SECRET")
        .env_remove("AIONUI_RUNTIME_TOKEN");
    let mut child = builder.spawn().map_err(failed)?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let process = async {
        let (status, (out, truncated), (err, _)) = tokio::try_join!(
            child.wait(),
            bounded_read(stdout, 1024 * 1024),
            bounded_read(stderr, 4096)
        )
        .map_err(failed)?;
        if !status.success() {
            return Err(failed(format!("Exit {status}: {}", String::from_utf8_lossy(&err))));
        }
        if truncated && require_complete_json {
            return Err(failed("Output exceeds 1 MiB"));
        }
        if !require_complete_json {
            return Ok(String::from_utf8_lossy(&out).into_owned());
        }
        String::from_utf8(out).map_err(failed)
    };
    match tokio::time::timeout(Duration::from_millis(timeout), process).await {
        Ok(r) => r,
        Err(_) => {
            let _ = kill_process_tree(&mut child).await;
            Err(TaskError::new(
                504,
                "BACKGROUND_TASK_TIMEOUT",
                "Host operation timed out",
            ))
        }
    }
}
impl SystemHost {
    async fn run(&self, spec: &CommandSpec, json: bool) -> Result<String> {
        Self::check()?;
        let mut builder = Builder::clean_cli(&spec.program);
        builder.args(&spec.args);
        if let Some(cwd) = &spec.cwd {
            builder.current_dir(cwd);
        }
        execute(builder, spec.timeout_ms.unwrap_or(15000), json).await
    }
}
#[async_trait]
impl BackgroundTaskHost for SystemHost {
    async fn command(&self, spec: &CommandSpec) -> Result<String> {
        self.run(spec, true).await
    }
    async fn command_action(&self, spec: &CommandSpec) -> Result<String> {
        self.run(spec, false).await
    }
    async fn scheduled(&self, selector: &ScheduleSelector, action: Option<Action>) -> Result<Value> {
        Self::check()?;
        if !cfg!(windows) {
            return Err(failed("Windows Task Scheduler is unavailable"));
        }
        let mut builder = Builder::clean_cli("powershell.exe");
        let params = json!({"selector":selector,"action":action});
        builder
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                include_str!("scheduled.ps1"),
            ])
            .env("AIONUI_BACKGROUND_SCHEDULE", params.to_string());
        let text = execute(builder, 15000, true).await?;
        serde_json::from_str(text.trim_start_matches('\u{feff}').trim()).map_err(failed)
    }
}
