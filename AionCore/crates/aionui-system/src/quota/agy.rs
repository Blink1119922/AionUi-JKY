use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use aionui_runtime::{Builder, kill_process_tree, resolve_command_in, resolve_command_path};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::Value;
use tokio::io::AsyncReadExt;

use super::types::{QuotaAccount, QuotaProvider, QuotaWindow};

pub(super) const SOURCE: &str = "Antigravity CLI · agy -p /usage";
const TIMEOUT: Duration = Duration::from_secs(25);
pub(super) const COMMAND_NOT_FOUND: &str = "AGY CLI not found.";
const COMMAND_FAILED: &str = "AGY /usage command failed.";
const COMMAND_TIMEOUT: &str = "AGY /usage timed out.";
const INVALID_OUTPUT: &str = "AGY /usage returned no valid quota windows.";

pub(super) fn retains_reading(provider: QuotaProvider, reading: &QuotaAccount) -> bool {
    provider != QuotaProvider::Antigravity || reading.source.as_deref() == Some(SOURCE)
}

pub(super) async fn sample() -> Result<Vec<QuotaWindow>, &'static str> {
    let path = resolve_agy().ok_or(COMMAND_NOT_FOUND)?;
    sample_at(&path).await
}

pub(super) async fn sample_at(path: &Path) -> Result<Vec<QuotaWindow>, &'static str> {
    let stdout = run(path, TIMEOUT).await?;
    parse(&stdout)
}

pub(super) fn resolve_agy() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let local = Path::new(r"J:\ExampleWorkspace\Profiles\Antigravity\bin\agy-local.exe");
        if valid_executable(local) {
            return Some(local.to_owned());
        }
    }

    let path = resolve_command_path("agy")?;
    if valid_executable(&path) {
        return Some(path);
    }

    // The global lookup can stop at a zero-byte WindowsApps alias.
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter_map(|dir| resolve_command_in("agy", &dir))
        .find(|candidate| valid_executable(candidate))
}

fn valid_executable(path: &Path) -> bool {
    path.metadata().is_ok_and(|meta| meta.is_file() && meta.len() > 0)
}

pub(super) async fn cli_account(path: &Path) -> Result<Option<String>, &'static str> {
    let (code, stdout) = invoke(path, &["login", "--status"], Duration::from_secs(6)).await?;
    // agy 1.5.32 login --help: 0 signed in, 1 signed out. Never start interactive login.
    match code {
        Some(0) => parse_account(&stdout)
            .map(Some)
            .ok_or("AGY login status could not be verified."),
        Some(1) => Ok(None),
        _ => Err("AGY login status check failed."),
    }
}

fn parse_account(stdout: &[u8]) -> Option<String> {
    let output = std::str::from_utf8(stdout).ok()?;
    let mut accounts = output
        .lines()
        .filter_map(|line| line.trim().strip_prefix("Signed in as "));
    let email = accounts.next()?.split_whitespace().next()?;
    let (name, domain) = email.split_once('@')?;
    if accounts.next().is_some()
        || name.is_empty()
        || domain.is_empty()
        || domain.contains('@')
        || !email
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-@".contains(&b))
    {
        return None;
    }
    Some(email.to_ascii_lowercase())
}

async fn run(path: &Path, timeout: Duration) -> Result<Vec<u8>, &'static str> {
    match invoke(path, &["-p", "/usage", "--output-format", "json"], timeout).await? {
        (Some(0), bytes) => Ok(bytes),
        _ => Err(COMMAND_FAILED),
    }
}

async fn invoke(path: &Path, args: &[&str], timeout: Duration) -> Result<(Option<i32>, Vec<u8>), &'static str> {
    let cwd = tempfile::tempdir().map_err(|_| COMMAND_FAILED)?;
    let mut command = Builder::clean_cli(path);
    command
        .args(args)
        .current_dir(cwd.path())
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    for (key, _) in std::env::vars_os() {
        if key
            .as_encoded_bytes()
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"AIONUI_"))
        {
            command.env_remove(key);
        }
    }
    let mut child = command.spawn().map_err(|_| COMMAND_FAILED)?;
    let mut stdout = child.stdout.take().expect("clean CLI stdout is piped");
    let mut bytes = Vec::new();
    let result = tokio::time::timeout(timeout, async {
        tokio::try_join!(child.wait(), stdout.read_to_end(&mut bytes))
    })
    .await;

    match result {
        Ok(Ok((status, _))) => Ok((status.code(), bytes)),
        Ok(_) => Err(COMMAND_FAILED),
        Err(_) => {
            if kill_process_tree(&mut child).await.is_err() {
                let _ = child.kill().await;
            }
            Err(COMMAND_TIMEOUT)
        }
    }
}

fn parse(stdout: &[u8]) -> Result<Vec<QuotaWindow>, &'static str> {
    let stdout = std::str::from_utf8(stdout).map_err(|_| INVALID_OUTPUT)?;
    let stdout = stdout.trim_start_matches('\u{feff}');
    let windows = match serde_json::from_str::<Value>(stdout) {
        Ok(body) => {
            if body["status"] != "SUCCESS" {
                return Err(INVALID_OUTPUT);
            }
            let structured = body["command"]["data"]["groups"]
                .as_array()
                .map(|groups| structured_windows(groups))
                .unwrap_or_default();
            if structured.is_empty() {
                tsv_windows(body["response"].as_str().unwrap_or_default())
            } else {
                structured
            }
        }
        Err(_) => tsv_windows(stdout),
    };
    if windows.is_empty() {
        return Err(INVALID_OUTPUT);
    }
    Ok(windows)
}

fn structured_windows(groups: &[Value]) -> Vec<QuotaWindow> {
    let mut windows = Vec::new();
    for group in groups {
        let (Some(group_name), Some(buckets)) = (text(&group["name"]), group["buckets"].as_array()) else {
            continue;
        };
        for bucket in buckets {
            let period = text(&bucket["window"]);
            let Some(name) = text(&bucket["name"]).or(period) else {
                continue;
            };
            let remaining = bucket["remaining_fraction"]
                .as_f64()
                .or_else(|| text(&bucket["remaining_fraction"])?.parse().ok());
            windows.push(window(
                group_name,
                name,
                period.unwrap_or(name),
                text(&bucket["id"]),
                remaining,
                text(&bucket["reset_time"]),
            ));
        }
    }
    windows
}

fn tsv_windows(response: &str) -> Vec<QuotaWindow> {
    response.lines().filter_map(tsv_window).collect()
}

fn tsv_window(line: &str) -> Option<QuotaWindow> {
    let mut fields = line.split('\t').map(str::trim);
    let (group, name, remaining, reset) = (fields.next()?, fields.next()?, fields.next()?, fields.next()?);
    if group.is_empty() || name.is_empty() || fields.next().is_some() {
        return None;
    }
    let remaining = match remaining {
        "" | "-" | "—" | "N/A" => None,
        _ => Some(remaining.strip_suffix('%')?.trim_end().parse::<f64>().ok()? / 100.0),
    };
    let window = window(group, name, name, None, remaining, Some(reset));
    (matches!(reset, "" | "-" | "—" | "N/A") || window.resets_at.is_some()).then_some(window)
}

fn text(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|value| !value.is_empty())
}

fn slug(value: &str) -> String {
    value
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("_")
        .to_lowercase()
}

fn window(
    group: &str,
    name: &str,
    period: &str,
    id: Option<&str>,
    remaining: Option<f64>,
    reset: Option<&str>,
) -> QuotaWindow {
    let suffix = id
        .map(slug)
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| slug(&format!("{group}_{name}")));
    let short_group = group.strip_suffix(" Models").unwrap_or(group);
    let period_slug = slug(period);
    let (short_period, window_seconds) =
        if period_slug == "5h" || period_slug.starts_with("five_hour") || period_slug.starts_with("5_hour") {
            ("5h", Some(18_000))
        } else if period_slug == "7d" || period_slug.starts_with("weekly") {
            ("7d", Some(604_800))
        } else {
            (period, None)
        };

    QuotaWindow {
        key: format!("agy_{suffix}"),
        label: format!("{short_group} {short_period}"),
        long_label: format!("{group} · {name}"),
        used_percent: remaining
            .filter(|fraction| fraction.is_finite())
            .map(|fraction| ((1.0 - fraction) * 100.0).clamp(0.0, 100.0)),
        resets_at: reset
            .and_then(|reset| DateTime::parse_from_rfc3339(reset).ok())
            .map(|reset| reset.with_timezone(&Utc).to_rfc3339_opts(SecondsFormat::Millis, true)),
        window_seconds,
        expired_pending_refresh: None,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;

    use super::*;

    const TSV: &str = "Gemini Models\tFive Hour Limit Remaining\t0%\t2026-12-06T08:10:00Z\r\n\
                       New Models\tWeekly Limit Remaining\t\t2026-12-13T08:10:00Z";

    #[test]
    fn structured_quota_takes_priority_and_maps_each_model_group() {
        let body = json!({
            "status": "SUCCESS",
            "response": "Discard Models\tWeekly Limit Remaining\t99%\t2026-12-13T08:10:00Z",
            "command": {"data": {"groups": [
                {"name": "Gemini Models", "buckets": [
                    {"id": "gemini-5h", "name": "Five Hour Limit Remaining", "window": "5h",
                     "remaining_fraction": 0, "reset_time": "2026-12-06T17:10:00.125678+09:00"},
                    {"id": "gemini-weekly", "name": "Weekly Limit Remaining", "window": "weekly",
                     "remaining_fraction": 0.8125}
                ]},
                {"name": "Claude Models", "buckets": [
                    {"id": "claude-weekly", "name": "Weekly Limit Remaining", "window": "weekly",
                     "remaining_fraction": null}
                ]},
                {"name": "New Models", "buckets": [
                    {"name": "Monthly Window", "window": "monthly", "remaining_fraction": 1}
                ]}
            ]}}
        });
        let reading = parse(body.to_string().as_bytes()).unwrap();
        let windows: Vec<_> = reading
            .iter()
            .map(|window| {
                (
                    window.key.as_str(),
                    window.label.as_str(),
                    window.window_seconds,
                    window.used_percent,
                )
            })
            .collect();
        assert_eq!(
            windows,
            [
                ("agy_gemini_5h", "Gemini 5h", Some(18_000), Some(100.0)),
                ("agy_gemini_weekly", "Gemini 7d", Some(604_800), Some(18.75)),
                ("agy_claude_weekly", "Claude 7d", Some(604_800), None),
                ("agy_new_models_monthly_window", "New monthly", None, Some(0.0)),
            ]
        );
        assert_eq!(reading[0].long_label, "Gemini Models · Five Hour Limit Remaining");
        assert_eq!(reading[0].resets_at.as_deref(), Some("2026-12-06T08:10:00.125Z"));
        assert_eq!(reading[1].resets_at, None);
    }

    #[test]
    fn tsv_quota_can_be_the_output_or_a_success_response_without_groups() {
        let json = json!({"status":"SUCCESS", "response":TSV}).to_string();
        for input in [TSV, &json] {
            let windows = parse(input.as_bytes()).unwrap();
            assert_eq!(windows.len(), 2);
            assert_eq!(windows[0].key, "agy_gemini_models_five_hour_limit_remaining");
            assert_eq!(windows[0].label, "Gemini 5h");
            assert_eq!(windows[0].used_percent, Some(100.0));
            assert_eq!(windows[0].window_seconds, Some(18_000));
            assert_eq!(windows[1].label, "New 7d");
            assert_eq!(windows[1].long_label, "New Models · Weekly Limit Remaining");
            assert_eq!(windows[1].used_percent, None);
            assert_eq!(windows[1].window_seconds, Some(604_800));
            assert_eq!(windows[1].resets_at.as_deref(), Some("2026-12-13T08:10:00.000Z"));
        }
    }

    #[test]
    fn malformed_or_unsuccessful_quota_is_rejected() {
        let failure = json!({"status": "ERROR", "response": TSV}).to_string();
        let empty_groups = json!({
            "status": "SUCCESS", "command": {"data": {"groups": []}}
        })
        .to_string();
        for input in [
            failure.as_str(),
            empty_groups.as_str(),
            "Group\tWindow\tRemaining%\tReset",
            "Group\tWindow\t25%\tnot-a-date",
            "Group\tWindow\t25%",
            "",
        ] {
            assert_eq!(parse(input.as_bytes()), Err(INVALID_OUTPUT), "{input}");
        }
        assert_eq!(parse(&[0xff]), Err(INVALID_OUTPUT));
    }

    #[test]
    fn executable_candidates_must_be_nonempty_files() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("agy.exe");
        fs::write(&empty, []).unwrap();
        assert!(!valid_executable(&empty));
        assert!(!valid_executable(dir.path()));
        assert!(!valid_executable(&dir.path().join("missing")));
        fs::write(&empty, b"fixture").unwrap();
        assert!(valid_executable(&empty));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn quota_command_runs_with_fixed_arguments_and_clean_stdin_and_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("agy-fixture.cmd");
        fs::write(
            &script,
            concat!(
                "@echo off\r\n",
                "if not \"%~1 %~2 %~3 %~4\"==\"-p /usage --output-format json\" exit /b 9\r\n",
                "for /f %%x in ('dir /b /a') do exit /b 10\r\n",
                "set AIONUI_ >nul 2>nul && exit /b 11\r\n",
                "set /p AgyFixtureRead=\r\n",
                "if not errorlevel 1 exit /b 12\r\n",
                "echo fixture\r\n",
            ),
        )
        .unwrap();
        let output = run(&script, Duration::from_secs(10)).await.unwrap();
        assert_eq!(std::str::from_utf8(&output).unwrap().trim(), "fixture");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn quota_command_reports_nonzero_exit_and_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("agy-fixture.cmd");
        fs::write(&script, "@exit /b 7\r\n").unwrap();
        assert_eq!(run(&script, Duration::from_secs(10)).await, Err(COMMAND_FAILED));
        fs::write(
            &script,
            "@powershell.exe -NoProfile -NonInteractive -Command \"Start-Sleep -Seconds 60\"\r\n",
        )
        .unwrap();
        assert_eq!(run(&script, Duration::from_millis(250)).await, Err(COMMAND_TIMEOUT));
    }
}
