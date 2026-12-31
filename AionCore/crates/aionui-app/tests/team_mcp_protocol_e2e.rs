mod common;

use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aionui_ai_agent::IWorkerTaskManager;
use aionui_api_types::TeamMcpStdioConfig;
use aionui_app::{AppConfig, AppServices, create_router_with_runtime};
use aionui_team::TeamSessionService;
use axum::http::StatusCode;
use futures_util::{FutureExt as _, future::join_all};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt as _;
use tower::ServiceExt;

use common::{body_json, get_with_token, json_with_token, setup_and_login};

const USER: &str = "system_default_user";
const AGY_ID: &str = "a9f3c21e";
const ASSISTANT: &str = "native-team-test";
const CORE: &str = env!("CARGO_BIN_EXE_aioncore");

#[cfg(windows)]
const FAKE_AGY_SHIM_COMPILE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

#[cfg(windows)]
const FAKE_AGY_SHIM_CACHE_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(75);

#[cfg(windows)]
const FAKE_AGY_SHIM_STALE_LOCK_AFTER: std::time::Duration = std::time::Duration::from_secs(70);

#[cfg(windows)]
const FAKE_AGY_SHIM_SOURCE: &str = r#"use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

fn main() -> ExitCode {
    let exe = std::env::current_exe().expect("resolve fake-agy shim executable");
    let mut config_path = exe.into_os_string();
    config_path.push(".cfg");
    let config = std::fs::read_to_string(PathBuf::from(&config_path))
        .unwrap_or_else(|err| panic!("read fake-agy shim config {:?}: {err}", config_path));

    let mut node = None;
    let mut script = None;
    let mut events = None;
    let mut core = None;
    let mut version = None;
    for line in config.lines() {
        if let Some((key, value)) = line.split_once('=') {
            match key {
                "node" => node = Some(value),
                "script" => script = Some(value),
                "events" => events = Some(value),
                "core" => core = Some(value),
                "version" => version = Some(value),
                _ => {}
            }
        }
    }

    let version = version.expect("fake-agy shim config missing version");
    if std::env::args_os().nth(1).as_deref() == Some(OsStr::new("--version")) {
        println!("agy {version}");
        return ExitCode::SUCCESS;
    }

    let node = node.expect("fake-agy shim config missing node");
    let script = script.expect("fake-agy shim config missing script");
    let events = events.expect("fake-agy shim config missing events");
    let core = core.expect("fake-agy shim config missing core");
    let status = Command::new(node)
        .arg(script)
        .arg(events)
        .arg(core)
        .arg(version)
        .args(std::env::args_os().skip(1))
        .status()
        .expect("spawn node fixture");
    ExitCode::from(status.code().unwrap_or(1) as u8)
}
"#;

#[cfg(windows)]
static FAKE_AGY_SHIM_BYTES: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();

#[cfg(windows)]
static FAKE_AGY_SHIM_COMPILE_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(windows)]
fn fake_agy_shim_config_path(program: &Path) -> PathBuf {
    let mut path = program.as_os_str().to_os_string();
    path.push(".cfg");
    PathBuf::from(path)
}

#[cfg(windows)]
fn format_fake_agy_shim_config(node: &Path, script: &Path, events: &Path, core: &str, version: &str) -> String {
    let fields = [
        ("node", node.to_str().expect("UTF-8 node path")),
        ("script", script.to_str().expect("UTF-8 script path")),
        ("events", events.to_str().expect("UTF-8 events path")),
        ("core", core),
        ("version", version),
    ];
    let mut out = String::new();
    for (key, value) in fields {
        assert!(
            !value.contains(['\r', '\n']),
            "fake-agy shim config field {key} must not contain newlines: {value:?}"
        );
        out.push_str(key);
        out.push('=');
        out.push_str(value);
        out.push('\n');
    }
    out
}

#[cfg(windows)]
fn valid_windows_linker(raw: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let raw = raw?;
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    if path.is_file() {
        return Some(std::path::absolute(&path).unwrap_or(path));
    }
    let trimmed = raw.to_str()?.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("link")
        || trimmed.eq_ignore_ascii_case("link.exe")
        || trimmed.contains(['\\', '/'])
    {
        return None;
    }
    aionui_runtime::resolve_command_path(trimmed).filter(|resolved| resolved.is_file())
}

#[cfg(windows)]
fn configure_fake_agy_rustc_command(
    compiler: &mut std::process::Command,
    shim_src: &Path,
    output_exe: &Path,
    working_dir: &Path,
    configured_linker: Option<&std::ffi::OsStr>,
) {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    compiler
        .args(["--edition=2021", "--crate-name", "agy_fixture_shim", "-Cdebuginfo=0"])
        .arg(shim_src)
        .arg("-o")
        .arg(output_exe)
        .current_dir(working_dir)
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        .env_remove("NODE_OPTIONS")
        .env_remove("NODE_INSPECT")
        .env_remove("NODE_DEBUG")
        .env_remove("CLAUDECODE")
        .creation_flags(CREATE_NO_WINDOW);

    #[cfg(target_env = "msvc")]
    {
        compiler.arg("-Clink-arg=/DEBUG:NONE");
    }

    if let Some(linker) = valid_windows_linker(configured_linker) {
        let mut linker_arg = std::ffi::OsString::from("-Clinker=");
        linker_arg.push(&linker);
        compiler.arg(linker_arg);
        if linker
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem.eq_ignore_ascii_case("lld-link") || stem.eq_ignore_ascii_case("link"))
        {
            compiler.arg("-Clinker-flavor=msvc");
        }
    }
}

#[cfg(windows)]
fn resolve_rustc_program() -> PathBuf {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let candidate = PathBuf::from(&rustc);
    if candidate.is_file() {
        return std::path::absolute(&candidate).unwrap_or(candidate);
    }
    rustc
        .to_str()
        .and_then(aionui_runtime::resolve_command_path)
        .unwrap_or(candidate)
}

#[cfg(windows)]
fn configured_windows_linker_env() -> Option<std::ffi::OsString> {
    #[cfg(all(target_arch = "x86_64", target_env = "msvc"))]
    {
        std::env::var_os("CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER")
    }
    #[cfg(not(all(target_arch = "x86_64", target_env = "msvc")))]
    {
        None
    }
}

#[cfg(windows)]
fn default_fake_agy_cache_dir() -> PathBuf {
    if let Some(dir) = Path::new(CORE).parent().map(|p| p.join("aionui-test-fixtures"))
        && std::fs::create_dir_all(&dir).is_ok()
    {
        return dir;
    }
    let fallback = std::env::temp_dir().join("aionui-test-fixtures");
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

#[cfg(windows)]
fn hash_bytes_with_len(hasher: &mut sha2::Sha256, bytes: &[u8]) {
    use sha2::Digest as _;
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

#[cfg(windows)]
fn hash_path_and_metadata(hasher: &mut sha2::Sha256, path: Option<&Path>) {
    use sha2::Digest as _;
    match path {
        Some(path) => {
            hasher.update([1u8]);
            hash_bytes_with_len(hasher, path.as_os_str().as_encoded_bytes());
            match std::fs::metadata(path) {
                Ok(meta) => {
                    hasher.update([1u8]);
                    hasher.update(meta.len().to_le_bytes());
                    match meta.modified() {
                        Ok(modified) => match modified.duration_since(std::time::UNIX_EPOCH) {
                            Ok(duration) => {
                                hasher.update([1u8]);
                                hasher.update(duration.as_secs().to_le_bytes());
                                hasher.update(duration.subsec_nanos().to_le_bytes());
                            }
                            Err(err) => {
                                let duration = err.duration();
                                hasher.update([2u8]);
                                hasher.update(duration.as_secs().to_le_bytes());
                                hasher.update(duration.subsec_nanos().to_le_bytes());
                            }
                        },
                        Err(_) => hasher.update([0u8]),
                    }
                }
                Err(_) => hasher.update([0u8]),
            }
        }
        None => hasher.update([0u8]),
    }
}

#[cfg(windows)]
fn fake_agy_shim_cache_key() -> String {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;

    let rustc_path = resolve_rustc_program();
    let configured_linker = configured_windows_linker_env();
    let effective_linker = valid_windows_linker(configured_linker.as_deref());

    let mut hasher = Sha256::new();
    hash_bytes_with_len(&mut hasher, b"fake-agy-shim-v2");
    hash_bytes_with_len(&mut hasher, FAKE_AGY_SHIM_SOURCE.as_bytes());
    hash_path_and_metadata(&mut hasher, Some(&rustc_path));
    hash_path_and_metadata(&mut hasher, effective_linker.as_deref());
    hasher.update([u8::from(cfg!(target_env = "msvc"))]);

    let digest = hasher.finalize();
    let mut key = String::with_capacity(16);
    for byte in &digest[..8] {
        let _ = write!(&mut key, "{byte:02x}");
    }
    key
}

#[cfg(windows)]
fn fake_agy_shim_cache_artifact_path(cache_dir: &Path, cache_key: &str) -> PathBuf {
    cache_dir.join(format!("agy_fixture_shim-{cache_key}.exe"))
}

#[cfg(windows)]
fn read_cached_fake_agy_shim(path: &Path) -> Option<Vec<u8>> {
    let retry_deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    loop {
        match std::fs::read(path) {
            Ok(bytes) => return (!bytes.is_empty()).then_some(bytes),
            Err(err)
                if (err.raw_os_error() == Some(32) || err.kind() == std::io::ErrorKind::PermissionDenied)
                    && std::time::Instant::now() < retry_deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(_) => return None,
        }
    }
}

#[cfg(windows)]
enum StaleLockEvent<'a> {
    BeforeRemove,
    AfterRemove(&'a std::io::Result<()>),
}

#[cfg(windows)]
fn get_or_build_fake_agy_shim_in(
    cache_dir: &Path,
    cache_key: &str,
    wait_timeout: std::time::Duration,
    stale_lock_after: std::time::Duration,
    build_fn: impl FnOnce() -> Vec<u8>,
) -> Vec<u8> {
    get_or_build_fake_agy_shim_with_hook(cache_dir, cache_key, wait_timeout, stale_lock_after, build_fn, |_| {})
}

#[cfg(windows)]
fn get_or_build_fake_agy_shim_with_hook(
    cache_dir: &Path,
    cache_key: &str,
    wait_timeout: std::time::Duration,
    stale_lock_after: std::time::Duration,
    build_fn: impl FnOnce() -> Vec<u8>,
    mut on_stale_lock_event: impl FnMut(StaleLockEvent<'_>),
) -> Vec<u8> {
    use std::os::windows::fs::OpenOptionsExt as _;
    // FILE_SHARE_READ (1) | FILE_SHARE_WRITE (2): omit FILE_SHARE_DELETE (4) so a
    // concurrent stale-lock reclaimer cannot delete this active lock before release.
    const LOCK_SHARE_MODE: u32 = 1 | 2;

    struct LockFileGuard {
        file: Option<std::fs::File>,
        path: PathBuf,
    }

    impl Drop for LockFileGuard {
        fn drop(&mut self) {
            drop(self.file.take());
            let _ = std::fs::remove_file(&self.path);
        }
    }

    struct TempFileGuard {
        path: PathBuf,
        active: bool,
    }

    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            if self.active {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    let cached_exe = fake_agy_shim_cache_artifact_path(cache_dir, cache_key);
    if let Some(bytes) = read_cached_fake_agy_shim(&cached_exe) {
        return bytes;
    }

    std::fs::create_dir_all(cache_dir)
        .unwrap_or_else(|err| panic!("create fake-agy cache dir {}: {err}", cache_dir.display()));

    let lock_path = cache_dir.join(format!("agy_fixture_shim-{cache_key}.lock"));
    let deadline = std::time::Instant::now() + wait_timeout;
    let mut build_fn = Some(build_fn);
    let mut permission_denied_retries = 0u32;

    loop {
        if let Some(bytes) = read_cached_fake_agy_shim(&cached_exe) {
            return bytes;
        }

        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(LOCK_SHARE_MODE)
            .open(&lock_path)
        {
            Ok(mut lock_file) => {
                let _ = std::io::Write::write_all(&mut lock_file, format!("pid={}\n", std::process::id()).as_bytes());
                let _lock_guard = LockFileGuard {
                    file: Some(lock_file),
                    path: lock_path.clone(),
                };

                if let Some(bytes) = read_cached_fake_agy_shim(&cached_exe) {
                    return bytes;
                }

                let bytes = build_fn.take().expect("fake-agy shim builder must run at most once")();
                assert!(
                    !bytes.is_empty(),
                    "fake-agy shim builder produced empty executable bytes"
                );

                let pid = std::process::id();
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos();
                let staged = cache_dir.join(format!("agy_fixture_shim-{cache_key}-{pid}-{nanos}.tmp"));
                let mut staged_guard = TempFileGuard {
                    path: staged.clone(),
                    active: true,
                };
                {
                    let mut file = std::fs::File::create(&staged)
                        .unwrap_or_else(|err| panic!("create staged fake-agy shim {}: {err}", staged.display()));
                    std::io::Write::write_all(&mut file, &bytes)
                        .unwrap_or_else(|err| panic!("write staged fake-agy shim {}: {err}", staged.display()));
                    std::io::Write::flush(&mut file)
                        .unwrap_or_else(|err| panic!("flush staged fake-agy shim {}: {err}", staged.display()));
                }

                match std::fs::rename(&staged, &cached_exe) {
                    Ok(()) => {
                        staged_guard.active = false;
                        return bytes;
                    }
                    Err(err) => {
                        if let Some(existing) = read_cached_fake_agy_shim(&cached_exe) {
                            drop(staged_guard);
                            return existing;
                        }
                        panic!(
                            "rename staged fake-agy shim {} -> {}: {err}",
                            staged.display(),
                            cached_exe.display()
                        );
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                if let Some(bytes) = read_cached_fake_agy_shim(&cached_exe) {
                    return bytes;
                }
                if let Ok(meta) = std::fs::metadata(&lock_path)
                    && let Ok(modified) = meta.modified()
                    && let Ok(age) = modified.elapsed()
                    && age >= stale_lock_after
                {
                    on_stale_lock_event(StaleLockEvent::BeforeRemove);
                    let remove_result = std::fs::remove_file(&lock_path);
                    on_stale_lock_event(StaleLockEvent::AfterRemove(&remove_result));
                    match remove_result {
                        Ok(()) => continue,
                        Err(remove_err) if remove_err.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(_) => {}
                    }
                }
                if std::time::Instant::now() >= deadline {
                    if let Some(bytes) = read_cached_fake_agy_shim(&cached_exe) {
                        return bytes;
                    }
                    panic!(
                        "timed out after {}s waiting for fake-agy shim cache lock {}",
                        wait_timeout.as_secs(),
                        lock_path.display()
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::PermissionDenied
                    && permission_denied_retries < 20
                    && std::time::Instant::now() < deadline =>
            {
                if let Some(bytes) = read_cached_fake_agy_shim(&cached_exe) {
                    return bytes;
                }
                permission_denied_retries += 1;
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(err) => {
                panic!("acquire fake-agy shim cache lock {}: {err}", lock_path.display());
            }
        }
    }
}

#[cfg(windows)]
fn compile_fake_agy_shim() -> Vec<u8> {
    FAKE_AGY_SHIM_COMPILE_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let build_dir = tempfile::tempdir().expect("create fake-agy shim build dir");
    let shim_src = build_dir.path().join("agy-shim.rs");
    let built_exe = build_dir.path().join("agy_fixture_shim.exe");
    let stdout_path = build_dir.path().join("rustc.stdout.log");
    let stderr_path = build_dir.path().join("rustc.stderr.log");
    std::fs::write(&shim_src, FAKE_AGY_SHIM_SOURCE).expect("write fake-agy shim source");

    let stdout_file = std::fs::File::create(&stdout_path).expect("create rustc stdout log");
    let stderr_file = std::fs::File::create(&stderr_path).expect("create rustc stderr log");

    let configured_linker = configured_windows_linker_env();

    let mut compiler = std::process::Command::new(resolve_rustc_program());
    configure_fake_agy_rustc_command(
        &mut compiler,
        &shim_src,
        &built_exe,
        build_dir.path(),
        configured_linker.as_deref(),
    );
    compiler
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(stdout_file))
        .stderr(std::process::Stdio::from(stderr_file));

    let mut child = compiler.spawn().expect("compile fake-agy shim");
    drop(compiler);
    let deadline = std::time::Instant::now() + FAKE_AGY_SHIM_COMPILE_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait for fake-agy shim rustc") {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
            panic!(
                "fake-agy shim compilation timed out after {}s: {}",
                FAKE_AGY_SHIM_COMPILE_TIMEOUT.as_secs(),
                stderr
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    };

    assert!(
        status.success(),
        "rustc failed to build fake-agy shim: {}",
        std::fs::read_to_string(&stderr_path).unwrap_or_default()
    );
    std::fs::read(&built_exe).expect("read compiled fake-agy shim")
}

#[cfg(windows)]
fn cached_fake_agy_shim_bytes() -> &'static [u8] {
    FAKE_AGY_SHIM_BYTES
        .get_or_init(|| {
            let cache_dir = default_fake_agy_cache_dir();
            let cache_key = fake_agy_shim_cache_key();
            get_or_build_fake_agy_shim_in(
                &cache_dir,
                &cache_key,
                FAKE_AGY_SHIM_CACHE_WAIT_TIMEOUT,
                FAKE_AGY_SHIM_STALE_LOCK_AFTER,
                compile_fake_agy_shim,
            )
        })
        .as_slice()
}

async fn fake_agy(root: &Path, node: &Path, version: &str) -> PathBuf {
    let script = root.join("fake-agy.cjs");
    let events = root.join("frames.jsonl");
    std::fs::write(&script, include_str!("fixtures/fake_team_agy.cjs")).unwrap();
    #[cfg(windows)]
    {
        let shim_bytes = tokio::task::spawn_blocking(cached_fake_agy_shim_bytes)
            .await
            .expect("compile fake-agy shim task failed");
        let program = root.join(format!("agy-{version}.exe"));
        std::fs::write(&program, shim_bytes).unwrap();
        let config_path = fake_agy_shim_config_path(&program);
        let config_body = format_fake_agy_shim_config(node, &script, &events, CORE, version);
        std::fs::write(&config_path, config_body).unwrap();
        program
    }
    #[cfg(not(windows))]
    {
        let program = root.join(format!("agy-{version}"));
        let source = format!(
            "#!/bin/sh\nexec \"{}\" \"{}\" \"{}\" \"{}\" {version} \"$@\"\n",
            node.display(),
            script.display(),
            events.display(),
            CORE,
        );
        std::fs::write(&program, source).unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        program
    }
}

async fn select_program(services: &AppServices, program: &Path) {
    sqlx::query("UPDATE agent_metadata SET command_override = ?, enabled = 1 WHERE agent_id = ?")
        .bind(program.to_str().unwrap())
        .bind(AGY_ID)
        .execute(services.database.pool())
        .await
        .unwrap();
    services.agent_registry.reload_one(AGY_ID).await.unwrap();
}

async fn get_extra(services: &AppServices, conversation: &str) -> Value {
    let row = services
        .conversation_repo
        .get(USER, conversation)
        .await
        .unwrap()
        .unwrap();
    serde_json::from_str(&row.extra).unwrap()
}

async fn helper(base: &str, conversation: &str, token: &str, args: &[&str], input: Option<Value>) -> Value {
    let mut command = aionui_runtime::Builder::clean_cli(CORE);
    command
        .args(args)
        .env("AIONUI_BASE_URL", base)
        .env("AIONUI_USER_ID", USER)
        .env("AIONUI_CONVERSATION_ID", conversation)
        .env("AIONUI_RUNTIME_TOKEN", token)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command.spawn().unwrap();
    if let Some(input) = input {
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.to_string().as_bytes()).await.unwrap();
        drop(stdin);
    } else {
        drop(child.stdin.take());
    }
    let output = tokio::time::timeout(std::time::Duration::from_secs(15), child.wait_with_output())
        .await
        .expect("helper CLI timed out")
        .unwrap();
    assert!(!String::from_utf8_lossy(&output.stderr).contains(token));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains(token));
    serde_json::from_str(&stdout).unwrap_or_else(|err| {
        panic!(
            "helper {args:?} invalid stdout JSON ({err}): stdout={stdout:?} stderr={:?}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

async fn wait_for_frame(path: &Path, predicate: impl Fn(&Value) -> bool) {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            if let Ok(frames) = std::fs::read_to_string(path) {
                for event in frames
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                {
                    assert!(
                        event.get("error").is_none(),
                        "AGY fixture could not process its protocol request"
                    );
                    if predicate(&event) {
                        return;
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("expected protocol outcome");
}

fn resume_count(path: &Path, slot: &str) -> usize {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["method"] == "session/resume" && event["mcp"] == true && event["slot"] == slot)
        .count()
}

async fn reap_fixture_tasks(services: &AppServices, conversations: &[&str]) {
    // AppServices gives both the team and cross-session drainer this manager.
    // clear() only logs errors when the OS process exit cannot be confirmed.
    for conversation in conversations {
        services
            .worker_task_manager
            .kill_and_wait_checked(conversation, None)
            .await
            .unwrap_or_else(|error| panic!("fixture conversation {conversation} did not exit: {error}"));
    }
    assert_eq!(services.worker_task_manager.active_count(), 0);
}

struct AbortServerOnDrop<T>(tokio::task::JoinHandle<T>);
impl<T> Drop for AbortServerOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Default)]
struct FixtureCleanup {
    database: Option<aionui_db::Database>,
    workers: Vec<Arc<dyn IWorkerTaskManager>>,
    teams: Vec<Arc<TeamSessionService>>,
}

impl FixtureCleanup {
    async fn finish(self, failed: bool) {
        if failed {
            // Stop the team loops without reading the database, then reap
            // workers even if finishing the session shutdown is still pending.
            let stops = join_all(self.teams.iter().map(|team| team.stop_sessions_for_user(USER)));
            let reaps = join_all(self.workers.iter().map(|workers| workers.clear()));
            tokio::join!(stops, reaps);
        }
        if let Some(database) = self.database {
            database.close().await;
        }
    }
}

fn remove_fixture_dir(root: tempfile::TempDir) -> std::io::Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match std::fs::remove_dir_all(root.path()) {
            // Windows may still hold SQLite files while canceled database work finishes.
            Err(error) if cfg!(windows) && error.raw_os_error() == Some(32) && std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            result => return result,
        }
    }
}

#[test]
fn native_agy_bridge_and_legacy_helper_share_live_seat_generations() {
    run_protocol(false);
}

#[test]
fn team_agy_guard_process_tree() {
    guard_subprocess("team_agy_guard_process_tree");
}

#[test]
fn team_agy_guard_settled_stalls() {
    guard_subprocess("team_agy_guard_settled_stalls");
}

fn guard_subprocess(name: &str) {
    // Keep shortened deadlines local to a dedicated child test process.
    if std::env::var_os("AGY_GUARD_FIXTURE").is_none() {
        assert!(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env("AGY_GUARD_FIXTURE", name)
                .env("AIONUI_TURN_SILENCE_SETTLED_TIMEOUT_SECS", "2")
                .env("AIONUI_TURN_SILENCE_TIMEOUT_SECS", "30")
                .status()
                .unwrap()
                .success()
        );
        return;
    }
    run_protocol(true);
}

fn run_protocol(guard: bool) {
    // Warm up the cross-process shim cache before starting the 90s protocol timeout
    // so cold rustc compilation or lock contention never eats into E2E protocol time.
    #[cfg(windows)]
    let _ = cached_fake_agy_shim_bytes();

    let root = tempfile::tempdir().unwrap();
    let executor = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (result, cleanup) = executor.block_on(async {
        let mut fixture = FixtureCleanup::default();
        let result = AssertUnwindSafe(tokio::time::timeout(
            std::time::Duration::from_secs(if guard { 220 } else { 90 }),
            native_agy_bridge_and_legacy_helper_inner(&root, &mut fixture, guard),
        ))
        .catch_unwind()
        .await;
        let failed = !matches!(result, Ok(Ok(())));
        let cleanup = tokio::time::timeout(std::time::Duration::from_secs(15), fixture.finish(failed)).await;
        (result, cleanup)
    });
    // Release background tasks' file handles before removing the fixture directory.
    executor.shutdown_timeout(std::time::Duration::from_secs(5));
    let removed = remove_fixture_dir(root);
    let failed = !matches!(result, Ok(Ok(())));
    if failed && cleanup.is_err() {
        eprintln!("Team MCP fixture cleanup timed out");
    }
    if failed && let Err(error) = &removed {
        eprintln!("Team MCP fixture directory cleanup failed: {error}");
    }
    result
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        .expect("native_agy_bridge_and_legacy_helper_share_live_seat_generations timed out");
    cleanup.expect("Team MCP fixture cleanup timed out");
    removed.expect("Team MCP fixture directory cleanup failed");
}

async fn native_agy_bridge_and_legacy_helper_inner(
    root: &tempfile::TempDir,
    fixture: &mut FixtureCleanup,
    guard: bool,
) {
    let node = aionui_runtime::resolve_command_path("node").expect("Node fixture runtime");
    let acp = fake_agy(root.path(), &node, "1.5.12").await;
    let legacy = fake_agy(root.path(), &node, "1.5.0").await;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let base = format!("http://{address}");
    let configuration = AppConfig {
        port: address.port(),
        work_dir: root.path().to_path_buf(),
        data_dir: root.path().to_path_buf(),
        ..Default::default()
    };
    let database = aionui_db::init_database(&root.path().join("team_mcp_protocol_e2e.db"))
        .await
        .unwrap();
    let applied: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations WHERE success=1")
        .fetch_one(database.pool())
        .await
        .unwrap();
    assert_eq!(applied, 43);
    fixture.database = Some(database.clone());
    let services = AppServices::from_config_with_backend_binary_path(database, &configuration, PathBuf::from(CORE))
        .await
        .unwrap();
    fixture.workers.push(services.worker_task_manager.clone());
    select_program(&services, &acp).await;
    let (mut app, runtime) = create_router_with_runtime(&services).await.unwrap();
    fixture.teams.push(runtime.team_service.clone());
    let (jwt, csrf) = setup_and_login(&mut app, &services, "admin", "TeamFixturePassword1").await;
    let server_app = app.clone();
    let server = AbortServerOnDrop(tokio::spawn(async move { axum::serve(listener, server_app).await }));
    let owner_request =
        |method, path: &str, body| app.clone().oneshot(json_with_token(method, path, body, &jwt, &csrf));

    let assistant = owner_request(
        "POST",
        "/api/assistants",
        json!({
            "id": ASSISTANT, "name": "Native team test", "agent_id": AGY_ID,
        }),
    )
    .await
    .unwrap();
    assert_eq!(assistant.status(), StatusCode::CREATED);
    let response = owner_request(
        "POST",
        "/api/teams",
        json!({
            "name": "Native MCP test",
            "workspace": root.path(),
            "agents": [
                { "name": "Lead", "role": "lead", "assistant_id": ASSISTANT, "model": "default" },
                { "name": "Worker", "role": "teammate", "assistant_id": ASSISTANT, "model": "default" },
            ],
        }),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let created = body_json(response).await;
    let team = created["data"]["id"].as_str().unwrap();
    let lead = &created["data"]["assistants"][0];
    let slot = lead["slot_id"].as_str().unwrap();
    let conversation = lead["conversation_id"].as_str().unwrap();

    runtime.team_service.ensure_session(USER, team).await.unwrap();
    let seats = services.runtime_token_service.team_seats();
    let first = seats.current(USER, conversation).unwrap();
    let extra = get_extra(&services, conversation).await;
    assert!(extra["team_mcp_stdio_config"].get("token").is_none());
    let cfg: TeamMcpStdioConfig = serde_json::from_value(extra["team_mcp_stdio_config"].clone())
        .expect("the modern AGY fixture must provision a native Team MCP server");
    let first_issue = services
        .runtime_token_service
        .issue_for_runtime(USER, conversation, Some(team))
        .unwrap();
    assert!(seats.runtime_mcp_config(&first, &cfg, false).is_some());

    let events = root.path().join("frames.jsonl");
    wait_for_frame(&events, |event| {
        event["method"] == "session/new" && event["mcp"] == true && event["slot"] == slot
    })
    .await;

    runtime
        .team_service
        .set_session_mode(USER, team, "default")
        .await
        .unwrap();
    if guard {
        use aionui_ai_agent::AgentStreamEvent;
        use aionui_api_types::{AgentErrorCode, TeamSlotWorkState, TeamTurnEndCause, TeamTurnPhase};
        use std::time::{Duration, Instant};
        let worker = &created["data"]["assistants"][1];
        let worker_slot = worker["slot_id"].as_str().unwrap();
        let worker_conv = worker["conversation_id"].as_str().unwrap();
        let send = async |marker: &str| {
            let response = owner_request(
                "POST",
                &format!("/api/teams/{team}/agents/{worker_slot}/messages"),
                json!({"content":marker}),
            )
            .await
            .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        };
        let snapshot = async || {
            runtime
                .team_service
                .get_run_state(USER, team)
                .await
                .unwrap()
                .slot_work
                .into_iter()
                .find(|w| w.slot_id == worker_slot)
                .unwrap()
        };
        let seat = async || {
            let response = app
                .clone()
                .oneshot(get_with_token(&format!("/api/teams/{team}"), &jwt))
                .await
                .unwrap();
            body_json(response).await["data"]["assistants"][1].clone()
        };
        let frame = |name: &str| {
            std::fs::read_to_string(&events)
                .unwrap()
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find(|row| row["guard"] == name)
                .unwrap()
        };
        let alive = |pid: &Value| {
            std::process::Command::new(&node)
                .args(["-e", &format!("try{{process.kill({pid},0)}}catch{{process.exit(1)}}")])
                .status()
                .unwrap()
                .success()
        };
        let wait_end = async |id: &str| {
            tokio::time::timeout(Duration::from_secs(35), async {
                loop {
                    let work = snapshot().await;
                    if work.last_turn_end.as_ref().is_some_and(|e| e.turn_id == id) {
                        break work;
                    }
                    tokio::time::sleep(Duration::from_millis(80)).await;
                }
            })
            .await
            .expect("missing batch settlement")
        };
        if std::env::var("AGY_GUARD_FIXTURE").unwrap() == "team_agy_guard_process_tree" {
            // A mode change can retire the initial warmup process. Require
            // the same live lead to answer on both sides of worker teardown.
            let ping_lead = async |name: &str| {
                let response = owner_request(
                    "POST",
                    &format!("/api/teams/{team}/messages"),
                    json!({"content":format!("guard-test-{name}")}),
                )
                .await
                .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                wait_for_frame(&events, |e| e["guard"] == name).await;
                frame(name)["pid"].clone()
            };
            let sibling_pid = ping_lead("before").await;
            let sibling = services.worker_task_manager.get_task(conversation).unwrap();
            assert!(sibling_pid.is_u64() && alive(&sibling_pid));
            for (marker, resume) in [("pauseTree", "resumePause"), ("cancelTree", "resumeCancel")] {
                send(&format!("guard-test-{marker}")).await;
                wait_for_frame(&events, |e| e["guard"] == marker).await;
                let tree = frame(marker);
                assert!(alive(&tree["pid"]) && alive(&tree["child"]));
                let work = snapshot().await;
                let turn = work.active_turn_id.unwrap();
                let (path, body) = if marker == "pauseTree" {
                    let run = work.team_run_id.unwrap();
                    (
                        format!("/api/teams/{team}/runs/{run}/agents/{worker_slot}/pause"),
                        json!({"reason":"fixture pause"}),
                    )
                } else {
                    (
                        format!("/api/conversations/{worker_conv}/cancel"),
                        json!({"turn_id":turn}),
                    )
                };
                let start = Instant::now();
                let response = owner_request("POST", &path, body).await.unwrap();
                assert!(response.status().is_success(), "{marker}: {}", response.status());
                assert_eq!(
                    wait_end(&turn).await.last_turn_end.unwrap().cause,
                    TeamTurnEndCause::UserCancelled
                );
                assert!(
                    !alive(&tree["pid"]) && !alive(&tree["child"]),
                    "{marker} left live processes"
                );
                assert!(start.elapsed() < Duration::from_secs(15));
                wait_for_frame(&events, |e| e["failedOnCancel"] == marker).await;
                assert!(alive(&sibling_pid));
                send(&format!("guard-test-{resume}")).await;
                wait_for_frame(&events, |e| e["guard"] == resume).await;
                assert_ne!(frame(resume)["pid"], tree["pid"]);
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let work = snapshot().await;
                        if work.active_turn_id.is_none()
                            && work
                                .last_turn_end
                                .as_ref()
                                .is_some_and(|t| t.turn_id != turn && t.cause == TeamTurnEndCause::Completed)
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                })
                .await
                .expect("restored worker failed to complete");
            }
            send("guard-test-quick").await;
            wait_for_frame(&events, |e| e["guard"] == "quick").await;
            let quick = snapshot().await.active_turn_id.unwrap();
            let response = owner_request(
                "POST",
                &format!("/api/conversations/{worker_conv}/cancel"),
                json!({"turn_id":quick}),
            )
            .await
            .unwrap();
            assert!(response.status().is_success());
            assert_eq!(
                wait_end(&quick).await.last_turn_end.unwrap().cause,
                TeamTurnEndCause::UserCancelled
            );
            // Observe a queued user message on the lead during the worker's
            // existing 60s tool wait. The 180s boundary is tested with virtual time.
            assert_eq!(ping_lead("leadHold").await, sibling_pid);
            let lead_work = async || {
                runtime
                    .team_service
                    .get_run_state(USER, team)
                    .await
                    .unwrap()
                    .slot_work
                    .into_iter()
                    .find(|w| w.slot_id == slot)
                    .unwrap()
            };
            let lead_turn = lead_work().await.active_turn_id.unwrap();
            let queued = owner_request(
                "POST",
                &format!("/api/teams/{team}/messages"),
                json!({"content":"guard-test-queuedLead"}),
            )
            .await
            .unwrap();
            assert_eq!(queued.status(), StatusCode::OK);
            send("guard-test-hang").await;
            wait_for_frame(&events, |e| e["guard"] == "hang").await;
            let tree = frame("hang");
            assert!(alive(&tree["child"]));
            assert_eq!(
                frame("quick")["pid"],
                tree["pid"],
                "the next turn must reuse the process while the previous cancel timer remains armed"
            );
            tokio::time::timeout(Duration::from_secs(85), async {
                loop {
                    let work = snapshot().await;
                    if work
                        .active_turn_activity
                        .as_ref()
                        .is_some_and(|a| a.phase == TeamTurnPhase::ToolRunning)
                    {
                        break;
                    }
                    assert!(work.active_turn_id.is_some(), "{work:?}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            })
            .await
            .expect("open tool remained active");
            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    let work = lead_work().await;
                    assert_eq!(work.active_turn_id.as_ref(), Some(&lead_turn));
                    assert_eq!(work.queued_foreground_count, 1);
                    assert!(work.active_turn_backlog.is_none());
                    if work
                        .active_turn_activity
                        .is_some_and(|a| a.phase == TeamTurnPhase::ToolRunning)
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            })
            .await
            .expect("lead did not report the running tool");
            std::fs::write(events.with_extension("jsonl.release"), []).unwrap();
            wait_for_frame(&events, |e| e["guard"] == "queuedLead").await;
            assert_eq!(frame("queuedLead")["pid"], sibling_pid);
            let started = Instant::now();
            let turn = snapshot().await.active_turn_id.unwrap();
            let response = owner_request(
                "POST",
                &format!("/api/conversations/{worker_conv}/cancel"),
                json!({"turn_id":turn}),
            )
            .await
            .unwrap();
            assert!(response.status().is_success());
            wait_for_frame(&events, |e| e["ignoredCancel"] == tree["pid"]).await;
            assert_eq!(
                wait_end(&turn).await.last_turn_end.unwrap().cause,
                TeamTurnEndCause::UserCancelled
            );
            assert!(started.elapsed() >= Duration::from_secs(14));
            assert!(!alive(&tree["pid"]) && !alive(&tree["child"]));
            assert!(
                services
                    .worker_task_manager
                    .get_task(conversation)
                    .unwrap()
                    .is_same_task(&sibling)
            );
            assert!(
                alive(&sibling_pid),
                "cancelling the worker killed the original lead process"
            );
            assert_eq!(ping_lead("after").await, sibling_pid);
            send("guard-test-probe").await;
            wait_for_frame(&events, |e| e["guard"] == "probe").await;
            assert_ne!(frame("probe")["pid"], tree["pid"]);
        } else {
            for marker in ["stall1", "stall2"] {
                let created = helper(
                    &base,
                    conversation,
                    &first_issue.token,
                    &["team", "task", "create"],
                    Some(json!({"subject":format!("guard-test-{marker}"),"owner":worker_slot})),
                )
                .await;
                assert_eq!(created["success"], true, "{created}");
                wait_for_frame(&events, |e| e["guard"] == marker).await;
                let mut stream = services.worker_task_manager.get_task(worker_conv).unwrap().subscribe();
                let id = snapshot().await.active_turn_id.unwrap();
                let work = wait_end(&id).await;
                assert_eq!(work.last_turn_end.unwrap().cause, TeamTurnEndCause::TurnStalled);
                let mut errors = 0;
                while let Ok(event) = stream.try_recv() {
                    match event {
                        AgentStreamEvent::Error(e) => {
                            assert_eq!(e.code, Some(AgentErrorCode::UserAgentTurnStalled));
                            errors += 1;
                        }
                        AgentStreamEvent::Finish(_) => panic!("stalled turn emitted clean finish"),
                        _ => {}
                    }
                }
                assert_eq!(errors, 1);
                assert!(!alive(&frame(marker)["pid"]));
                if marker == "stall1" {
                    assert_ne!(work.state, TeamSlotWorkState::Paused);
                    tokio::time::timeout(Duration::from_secs(15), async {
                        loop {
                            let agent = seat().await;
                            let receipt = &agent["context_reset_state"];
                            assert!(receipt["failure_reason"].is_null(), "{receipt}");
                            if agent["context_reset_epoch"] == 1 && receipt["binding_state"] == "backend_bound" {
                                assert_eq!(agent["awaiting_context_reset"], false);
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    })
                    .await
                    .expect("automatic recovery after first delivery");
                } else {
                    assert_eq!(work.state, TeamSlotWorkState::Paused);
                    assert_eq!(seat().await["awaiting_context_reset"], true);
                    tokio::time::timeout(Duration::from_secs(5),async{
                        loop {
                            let notices:i64=sqlx::query_scalar("SELECT COUNT(*) FROM mailbox WHERE team_id=? AND to_agent_id=? AND content LIKE '%two consecutive stalled turns%'")
                                .bind(team).bind(slot).fetch_one(services.database.pool()).await.unwrap();
                            if notices>0 {assert_eq!(notices,1); break;}
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }).await.expect("circuit breaker not reported to lead");
                }
            }
        }
        runtime.team_service.stop_sessions_for_user(USER).await;
        services.worker_task_manager.clear().await;
        return;
    }
    for (answer, outcome) in [("allow", "allow"), ("reject", "deny")] {
        let response = owner_request(
            "POST",
            &format!("/api/teams/{team}/messages"),
            json!({
                "content": format!("Fixture request for {answer}"),
            }),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let confirmation_path = format!("/api/conversations/{conversation}/confirmations");
        let confirmation = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                let response = app
                    .clone()
                    .oneshot(get_with_token(&confirmation_path, &jwt))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let mut pending: Vec<aionui_common::Confirmation> =
                    serde_json::from_value(body_json(response).await["data"].clone()).unwrap();
                if let Some(confirmation) = pending.pop() {
                    break confirmation;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("native ACP permission request reached the host");
        let response = owner_request(
            "POST",
            &format!("{confirmation_path}/{}/confirm", confirmation.call_id),
            json!({
                "msg_id": confirmation.id, "data": answer,
            }),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        wait_for_frame(&events, |event| event["permission"] == outcome).await;

        // The permission reply precedes the rest of the ACP turn. Wait for
        // the lead to settle before exercising the other permission choice.
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                let state = runtime.team_service.get_run_state(USER, team).await.unwrap();
                if state
                    .slot_work
                    .iter()
                    .any(|work| work.slot_id == slot && work.state == aionui_api_types::TeamSlotWorkState::Idle)
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("lead finished the permission turn");
    }
    wait_for_frame(&events, |event| event["changed"] == true && event["tasks"] == 1).await;
    wait_for_frame(&events, |event| event["received"] == true).await;
    let worker = &created["data"]["assistants"][1];
    let worker_conversation = worker["conversation_id"].as_str().unwrap();
    let worker_token = services
        .runtime_token_service
        .issue_for_runtime(USER, worker_conversation, Some(team))
        .unwrap();
    assert_eq!(
        helper(
            &base,
            worker_conversation,
            &worker_token.token,
            &["team", "read-messages"],
            None
        )
        .await["success"],
        true
    );
    assert_eq!(
        helper(
            &base,
            worker_conversation,
            &worker_token.token,
            &["team", "task", "create"],
            Some(json!({"subject": "Worker helper fixture task"})),
        )
        .await["success"],
        true
    );
    for tool in [
        "team_clear_agent_context",
        "team_spawn_agent",
        "team_rename_agent",
        "team_shutdown_agent",
        "team_interrupt_agent",
    ] {
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/runtime/team-tools/call")
                    .header("content-type", "application/json")
                    .header("x-aionui-user-id", USER)
                    .header("x-aionui-conversation-id", worker_conversation)
                    .header("x-aionui-runtime-token", &worker_token.token)
                    .body(axum::body::Body::from(
                        json!({"tool": tool, "arguments": {}}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{tool}");
        assert_eq!(body_json(response).await["error"]["code"], "permission_denied");
    }
    let worker_slot = worker["slot_id"].as_str().unwrap();
    let deputy_path = format!("/api/teams/{team}/deputy");
    let assigned = owner_request("PUT", &deputy_path, json!({"slot_id":worker_slot}))
        .await
        .unwrap();
    assert_eq!(assigned.status(), StatusCode::OK);
    let deputy_context = helper(
        &base,
        worker_conversation,
        &worker_token.token,
        &["team", "context"],
        None,
    )
    .await;
    assert_eq!(deputy_context["data"]["role"], "deputy");
    let allowed_tools = deputy_context["data"]["allowed_tools"].as_array().unwrap();
    assert!(!allowed_tools.contains(&json!("team_spawn_agent")));
    assert!(!allowed_tools.contains(&json!("team_shutdown_agent")));
    for (command, tool, arguments) in [
        (
            "clear-agent-context",
            "team_clear_agent_context",
            json!({"slot_id":worker_slot}),
        ),
        (
            "retry-agent-handoff",
            "team_retry_agent_handoff",
            json!({"slot_id":worker_slot}),
        ),
        (
            "interrupt-agent",
            "team_interrupt_agent",
            json!({"slot_id":worker_slot,"message":"redirect"}),
        ),
        (
            "rename-agent",
            "team_rename_agent",
            json!({"slot_id":worker_slot,"new_name":"Self rename"}),
        ),
    ] {
        assert!(allowed_tools.contains(&json!(tool)));
        let rejected = helper(
            &base,
            worker_conversation,
            &worker_token.token,
            &["team", command],
            Some(arguments),
        )
        .await;
        assert_eq!(rejected["success"], false, "{tool}");
        assert_eq!(rejected["error"]["code"], "TEAM_TOOL_SELF_TARGET_FORBIDDEN", "{tool}");
    }
    let cancelled = owner_request("PUT", &deputy_path, json!({"slot_id":null}))
        .await
        .unwrap();
    assert_eq!(cancelled.status(), StatusCode::OK);
    let revoked = helper(
        &base,
        worker_conversation,
        &worker_token.token,
        &["team", "clear-agent-context"],
        Some(json!({"slot_id":worker_slot})),
    )
    .await;
    assert_eq!(revoked["error"]["code"], "permission_denied");

    assert_eq!(
        helper(
            &base,
            conversation,
            &first_issue.token,
            &["team", "rename-agent"],
            Some(json!({"slot_id": worker["slot_id"], "new_name": "Worker renamed via team CLI"})),
        )
        .await["success"],
        true
    );

    let resumes = resume_count(&events, slot);
    services
        .worker_task_manager
        .kill_and_wait_checked(conversation, Some(aionui_common::AgentKillReason::RuntimeRestart))
        .await
        .unwrap();
    runtime.team_service.ensure_session(USER, team).await.unwrap();
    let replacement = seats.current(USER, conversation).unwrap();
    assert_eq!(replacement.session_generation, first.session_generation);
    assert!(replacement.credential_version > first.credential_version);
    assert!(!seats.is_current(&first));
    assert!(resume_count(&events, slot) > resumes);

    select_program(&services, &legacy).await;
    runtime
        .team_service
        .restart_agent_runtime(USER, team, slot)
        .await
        .unwrap();
    assert!(!seats.is_current(&first));
    assert!(get_extra(&services, conversation).await["team_mcp_stdio_config"].is_null());
    let legacy_turn_resp = owner_request(
        "POST",
        &format!("/api/teams/{team}/messages"),
        json!({ "content": "Legacy fallback runtime token check" }),
    )
    .await
    .unwrap();
    assert_eq!(legacy_turn_resp.status(), StatusCode::OK);
    wait_for_frame(&events, |event| {
        event["method"] == "legacy/turn"
            && event["hasRuntimeToken"] == true
            && event["helperOk"] == true
            && event["slot"] == slot
            && event["transport"] == "cli_assumed"
    })
    .await;
    let legacy_issue = services
        .runtime_token_service
        .issue_for_runtime(USER, conversation, Some(team))
        .unwrap();
    assert_ne!(first_issue.claims.team_seat, legacy_issue.claims.team_seat);
    assert_eq!(
        helper(&base, conversation, &legacy_issue.token, &["team", "context"], None).await["success"],
        true
    );
    assert_eq!(
        helper(&base, conversation, &first_issue.token, &["team", "context"], None).await["error"]["code"],
        "runtime_auth_failed"
    );
    assert_eq!(
        helper(
            &base,
            conversation,
            &legacy_issue.token,
            &["diagnose", "teams", "summary"],
            None
        )
        .await["success"],
        true
    );

    let new_name = "Renamed through helper";
    assert_eq!(
        helper(
            &base,
            conversation,
            &legacy_issue.token,
            &["config", "conversation", "rename"],
            Some(json!({"conversation_id": conversation, "name": new_name})),
        )
        .await["success"],
        true
    );
    let renamed = body_json(
        app.clone()
            .oneshot(get_with_token(&format!("/api/conversations/{conversation}"), &jwt))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(renamed["data"]["name"], new_name);

    let resumes = resume_count(&events, slot);
    select_program(&services, &acp).await;
    runtime.team_service.stop_session(USER, team).await.unwrap();
    runtime.team_service.ensure_session(USER, team).await.unwrap();
    let current = seats.current(USER, conversation).unwrap();
    assert_ne!(current.session_generation, first.session_generation);
    assert!(get_extra(&services, conversation).await["team_mcp_stdio_config"].is_object());
    assert!(resume_count(&events, slot) > resumes);
    let response = app
        .clone()
        .oneshot(get_with_token(&format!("/api/conversations/{conversation}"), &jwt))
        .await
        .unwrap();
    assert!(
        body_json(response).await["data"]["extra"]
            .get("team_mcp_stdio_config")
            .is_none()
    );

    // Also verify retained non-team helper CLIs (`conversation create`, `session list`, `session send-message`).
    let solo_resp = owner_request(
        "POST",
        "/api/conversations",
        json!({
            "type": "antigravity",
            "name": "Solo helper caller",
            "extra": { "agent_id": AGY_ID, "workspace": root.path() },
        }),
    )
    .await
    .unwrap();
    assert_eq!(solo_resp.status(), StatusCode::CREATED);
    let solo_caller = body_json(solo_resp).await["data"]["id"].as_str().unwrap().to_owned();
    let solo_token = services
        .runtime_token_service
        .issue_for_runtime(USER, &solo_caller, None)
        .unwrap();
    let created_target = helper(
        &base,
        &solo_caller,
        &solo_token.token,
        &["conversation", "create"],
        Some(json!({"name": "Helper created target"})),
    )
    .await;
    assert_eq!(created_target["success"], true);
    let target_conv_id = created_target["data"]["id"].as_str().unwrap().to_owned();
    let read_target = helper(
        &base,
        &solo_caller,
        &solo_token.token,
        &["session", "read"],
        Some(json!({"link":format!("aionui://navigate?route=%2Fconversation%2F{target_conv_id}")})),
    )
    .await;
    assert_eq!(read_target["data"]["title"], "Helper created target", "{read_target}");
    let read_team = helper(
        &base,
        &solo_caller,
        &solo_token.token,
        &["session", "read"],
        Some(json!({"type":"team","id":team})),
    )
    .await;
    assert!(
        read_team["data"]["members"].as_array().is_some_and(|m| m.len() >= 2),
        "{read_team}"
    );
    let session_listed = helper(
        &base,
        &solo_caller,
        &solo_token.token,
        &["session", "list"],
        Some(json!({"q": "Helper created target"})),
    )
    .await;
    assert_eq!(session_listed["success"], true, "{session_listed}");
    assert!(
        session_listed["data"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == target_conv_id)
    );
    let session_sent = helper(
        &base,
        &solo_caller,
        &solo_token.token,
        &["session", "send-message"],
        Some(json!({"to": target_conv_id, "message": "Hello across solo sessions"})),
    )
    .await;
    assert_eq!(session_sent["success"], true, "{session_sent}");
    wait_for_frame(&events, |event| {
        event["method"] == "session/new" && event["mcp"] == false && event["sessionId"] == "team-mcp-test-anchor-solo"
    })
    .await;

    runtime.team_service.stop_session(USER, team).await.unwrap();
    drop(server);
    reap_fixture_tasks(
        &services,
        &[conversation, worker_conversation, &solo_caller, &target_conv_id],
    )
    .await;

    let reopened = AppServices::from_config_with_backend_binary_path(
        services.database.clone(),
        &configuration,
        PathBuf::from(CORE),
    )
    .await
    .unwrap();
    fixture.workers.push(reopened.worker_task_manager.clone());
    let (_, reopened_runtime) = create_router_with_runtime(&reopened).await.unwrap();
    fixture.teams.push(reopened_runtime.team_service.clone());
    let resumes = resume_count(&events, slot);
    reopened_runtime.team_service.ensure_session(USER, team).await.unwrap();
    let reopened_seat = reopened
        .runtime_token_service
        .team_seats()
        .current(USER, conversation)
        .unwrap();
    assert_ne!(reopened_seat.session_generation, current.session_generation);
    assert!(resume_count(&events, slot) > resumes);
    reopened_runtime.team_service.stop_session(USER, team).await.unwrap();
    reap_fixture_tasks(&reopened, &[conversation, worker_conversation]).await;
}

#[cfg(windows)]
#[test]
fn fake_agy_rustc_command_enables_no_debuginfo_and_valid_linker() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("agy-shim.rs");
    let exe = dir.path().join("agy_fixture_shim.exe");
    let lld = dir.path().join("lld-link.exe");
    std::fs::write(&lld, b"").unwrap();

    assert_eq!(FAKE_AGY_SHIM_COMPILE_TIMEOUT, std::time::Duration::from_secs(60));

    let mut with_lld = std::process::Command::new("rustc");
    configure_fake_agy_rustc_command(&mut with_lld, &src, &exe, dir.path(), Some(lld.as_os_str()));
    let with_lld_args: Vec<String> = with_lld
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert!(with_lld_args.iter().any(|arg| arg == "-Cdebuginfo=0"));
    assert!(
        with_lld_args
            .iter()
            .any(|arg| arg == &format!("-Clinker={}", lld.display()))
    );
    assert!(with_lld_args.iter().any(|arg| arg == "-Clinker-flavor=msvc"));

    let missing = dir.path().join("missing-lld-link.exe");
    let mut with_missing = std::process::Command::new("rustc");
    configure_fake_agy_rustc_command(&mut with_missing, &src, &exe, dir.path(), Some(missing.as_os_str()));
    let with_missing_args: Vec<String> = with_missing
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert!(with_missing_args.iter().any(|arg| arg == "-Cdebuginfo=0"));
    assert!(!with_missing_args.iter().any(|arg| arg.starts_with("-Clinker=")));

    let mut with_bare_link = std::process::Command::new("rustc");
    configure_fake_agy_rustc_command(
        &mut with_bare_link,
        &src,
        &exe,
        dir.path(),
        Some(std::ffi::OsStr::new("link.exe")),
    );
    let with_bare_link_args: Vec<String> = with_bare_link
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert!(with_bare_link_args.iter().any(|arg| arg == "-Cdebuginfo=0"));
    assert!(!with_bare_link_args.iter().any(|arg| arg.starts_with("-Clinker=")));
}

#[cfg(windows)]
#[test]
fn fake_agy_disk_cache_serializes_concurrent_builders_and_reuses_artifact() {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let cache_dir = tempfile::tempdir().unwrap();
    let cache_key = "0123456789abcdef";
    let expected_bytes = b"fake-agy-shim-binary-payload-v2".to_vec();
    let build_count = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(4));

    let handles: Vec<_> = (0..4)
        .map(|_| {
            let dir = cache_dir.path().to_path_buf();
            let count = Arc::clone(&build_count);
            let barrier = Arc::clone(&barrier);
            let payload = expected_bytes.clone();
            std::thread::spawn(move || {
                barrier.wait();
                get_or_build_fake_agy_shim_in(
                    &dir,
                    cache_key,
                    std::time::Duration::from_secs(5),
                    std::time::Duration::from_secs(4),
                    move || {
                        count.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        payload
                    },
                )
            })
        })
        .collect();

    let results: Vec<Vec<u8>> = handles
        .into_iter()
        .map(|handle| handle.join().expect("cache worker thread panicked"))
        .collect();

    assert_eq!(
        build_count.load(Ordering::SeqCst),
        1,
        "concurrent builders must serialize on the lock and execute only once"
    );
    for bytes in &results {
        assert_eq!(bytes, &expected_bytes);
    }

    let cached_exe = fake_agy_shim_cache_artifact_path(cache_dir.path(), cache_key);
    assert!(cached_exe.is_file(), "cached shim .exe must exist on disk");
    assert_eq!(std::fs::read(&cached_exe).unwrap(), expected_bytes);

    let entries: Vec<String> = std::fs::read_dir(cache_dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        entries,
        vec![format!("agy_fixture_shim-{cache_key}.exe")],
        "cache dir must have no .lock or .tmp leftovers"
    );

    let count = Arc::clone(&build_count);
    let reused = get_or_build_fake_agy_shim_in(
        cache_dir.path(),
        cache_key,
        std::time::Duration::from_secs(5),
        std::time::Duration::from_secs(4),
        move || {
            count.fetch_add(1, Ordering::SeqCst);
            b"unexpected-rebuild".to_vec()
        },
    );
    assert_eq!(reused, expected_bytes);
    assert_eq!(
        build_count.load(Ordering::SeqCst),
        1,
        "subsequent call must reuse the on-disk artifact without rebuilding"
    );

    // Verify stale lock files left behind by crashed builders are cleared and recovered.
    let stale_dir = tempfile::tempdir().unwrap();
    let stale_key = "fedcba9876543210";
    let stale_lock = stale_dir.path().join(format!("agy_fixture_shim-{stale_key}.lock"));
    std::fs::write(&stale_lock, b"pid=999999\n").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(25));
    let stale_builds = AtomicUsize::new(0);
    let recovered = get_or_build_fake_agy_shim_in(
        stale_dir.path(),
        stale_key,
        std::time::Duration::from_secs(5),
        std::time::Duration::from_millis(10),
        || {
            stale_builds.fetch_add(1, Ordering::SeqCst);
            expected_bytes.clone()
        },
    );
    assert_eq!(recovered, expected_bytes);
    assert_eq!(stale_builds.load(Ordering::SeqCst), 1);
    let stale_entries: Vec<String> = std::fs::read_dir(stale_dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        stale_entries,
        vec![format!("agy_fixture_shim-{stale_key}.exe")],
        "stale lock recovery must leave only the finalized .exe"
    );
}

#[cfg(windows)]
#[test]
fn fake_agy_disk_cache_protects_reclaimed_lock_from_concurrent_stale_delete() {
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
    use std::sync::{Barrier, mpsc};

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum HookStage {
        WaitingForBefore,
        WaitingForAfter,
        Done,
    }

    let cache_dir = tempfile::tempdir().unwrap();
    let cache_key = "1122334455667788";
    let expected_bytes = b"fake-agy-shim-reclaimed-lock-payload".to_vec();
    let lock_path = cache_dir.path().join(format!("agy_fixture_shim-{cache_key}.lock"));

    // Leave behind an orphaned stale lock with no open handle (simulating a crashed builder).
    std::fs::write(&lock_path, b"pid=999999\n").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));

    let build_count = Arc::new(AtomicUsize::new(0));
    let b_delete_blocked = Arc::new(AtomicBool::new(false));
    let b_delete_os_error = Arc::new(AtomicI32::new(0));
    let lock_intact_right_after_b_delete = Arc::new(AtomicBool::new(false));
    let lock_intact_before_publish = Arc::new(AtomicBool::new(false));

    // Deterministic interleaving:
    // 1. B confirms the stale lock is expired and pauses right before remove_file.
    // 2. A reclaims the stale lock, installs its new lock, and pauses inside build_fn.
    // 3. B executes its pre-decided remove_file against the same lock path while A is building.
    // 4. A observes whether its new lock stayed protected before publishing the artifact.
    let (b_saw_stale_tx, b_saw_stale_rx) = mpsc::channel::<()>();
    let a_entered_build = Arc::new(Barrier::new(2));
    let (b_after_remove_tx, b_after_remove_rx) = mpsc::channel::<bool>();
    let (b_entered_build_tx, b_entered_build_rx) = mpsc::channel::<()>();

    let dir_b = cache_dir.path().to_path_buf();
    let lock_path_b = lock_path.clone();
    let count_b = Arc::clone(&build_count);
    let delete_blocked_b = Arc::clone(&b_delete_blocked);
    let delete_os_error_b = Arc::clone(&b_delete_os_error);
    let lock_intact_b = Arc::clone(&lock_intact_right_after_b_delete);
    let a_entered_build_b = Arc::clone(&a_entered_build);
    let b_handle = std::thread::spawn(move || {
        let mut stage = HookStage::WaitingForBefore;
        get_or_build_fake_agy_shim_with_hook(
            &dir_b,
            cache_key,
            std::time::Duration::from_secs(5),
            std::time::Duration::from_millis(10),
            move || {
                count_b.fetch_add(1, Ordering::SeqCst);
                let _ = b_entered_build_tx.send(());
                b"unexpected-second-builder-payload".to_vec()
            },
            move |event| match (stage, event) {
                (HookStage::WaitingForBefore, StaleLockEvent::BeforeRemove) => {
                    stage = HookStage::WaitingForAfter;
                    b_saw_stale_tx.send(()).expect("signal B saw stale lock");
                    a_entered_build_b.wait();
                }
                (HookStage::WaitingForAfter, StaleLockEvent::AfterRemove(result)) => {
                    stage = HookStage::Done;
                    delete_blocked_b.store(result.is_err(), Ordering::SeqCst);
                    if let Err(err) = result {
                        delete_os_error_b.store(err.raw_os_error().unwrap_or(0), Ordering::SeqCst);
                    }
                    lock_intact_b.store(lock_path_b.is_file(), Ordering::SeqCst);
                    let _ = b_after_remove_tx.send(result.is_ok());
                }
                _ => {}
            },
        )
    });

    b_saw_stale_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("reclaimer B did not observe stale lock before timeout");

    let count_a = Arc::clone(&build_count);
    let lock_path_a = lock_path.clone();
    let lock_intact_a = Arc::clone(&lock_intact_before_publish);
    let payload_a = expected_bytes.clone();
    let bytes_a = get_or_build_fake_agy_shim_with_hook(
        cache_dir.path(),
        cache_key,
        std::time::Duration::from_secs(5),
        std::time::Duration::from_millis(10),
        move || {
            count_a.fetch_add(1, Ordering::SeqCst);
            a_entered_build.wait();
            let b_removed_lock = b_after_remove_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("reclaimer B did not finish its remove attempt");
            if b_removed_lock {
                // On the broken implementation, give B a moment to loop into a duplicate build
                // before A publishes so the double-build regression fails deterministically.
                let _ = b_entered_build_rx.recv_timeout(std::time::Duration::from_secs(2));
            } else {
                // Keep A inside build_fn past another stale-lock check/poll interval to prove
                // the live lock handle continues blocking deletions until publication.
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
            lock_intact_a.store(lock_path_a.is_file(), Ordering::SeqCst);
            payload_a
        },
        |_| {},
    );

    let bytes_b = b_handle.join().expect("reclaimer B panicked");

    assert_eq!(
        build_count.load(Ordering::SeqCst),
        1,
        "concurrent reclaimers of the same stale lock must build strictly once (b_delete_blocked={}, b_delete_os_error={}, lock_intact_after_delete={}, lock_intact_before_publish={})",
        b_delete_blocked.load(Ordering::SeqCst),
        b_delete_os_error.load(Ordering::SeqCst),
        lock_intact_right_after_b_delete.load(Ordering::SeqCst),
        lock_intact_before_publish.load(Ordering::SeqCst),
    );
    assert!(
        b_delete_blocked.load(Ordering::SeqCst),
        "concurrent stale-lock delete must be blocked while reclaimer A holds the new lock"
    );
    assert_eq!(
        b_delete_os_error.load(Ordering::SeqCst),
        32,
        "Windows must reject deleting A's active lock with ERROR_SHARING_VIOLATION (32)"
    );
    assert!(
        lock_intact_right_after_b_delete.load(Ordering::SeqCst),
        "A's newly created lock file must still exist immediately after B's remove attempt"
    );
    assert!(
        lock_intact_before_publish.load(Ordering::SeqCst),
        "A's newly created lock file must remain protected until publication"
    );
    assert_eq!(bytes_a, expected_bytes);
    assert_eq!(bytes_b, expected_bytes);

    let cached_exe = fake_agy_shim_cache_artifact_path(cache_dir.path(), cache_key);
    assert!(cached_exe.is_file(), "cached shim .exe must exist on disk");
    let published_bytes = std::fs::read(&cached_exe).unwrap();
    assert!(!published_bytes.is_empty(), "cached shim .exe must be non-empty");
    assert_eq!(published_bytes, expected_bytes);

    let entries: Vec<String> = std::fs::read_dir(cache_dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        entries,
        vec![format!("agy_fixture_shim-{cache_key}.exe")],
        "stale-lock dual recovery must leave only the finalized .exe with no .lock or .tmp leftovers"
    );
}

#[cfg(windows)]
#[test]
fn fake_agy_shim_compiles_once_and_reads_per_instance_config() {
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    executor.block_on(async {
        let node = aionui_runtime::resolve_command_path("node").expect("Node fixture runtime");
        let root_a = tempfile::tempdir().unwrap();
        let root_b = tempfile::tempdir().unwrap();

        let acp = fake_agy(root_a.path(), &node, "1.5.12").await;
        let legacy = fake_agy(root_a.path(), &node, "1.5.0").await;
        let other = fake_agy(root_b.path(), &node, "2.0.0").await;

        assert!(
            FAKE_AGY_SHIM_COMPILE_COUNT.load(std::sync::atomic::Ordering::SeqCst) <= 1,
            "generic fake-agy shim must compile at most once per process"
        );

        let cache_key = fake_agy_shim_cache_key();
        assert_eq!(cache_key.len(), 16);
        assert!(
            cache_key
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );
        let cached_exe = fake_agy_shim_cache_artifact_path(&default_fake_agy_cache_dir(), &cache_key);
        assert!(
            cached_exe.is_file(),
            "shared fake-agy shim cache artifact must exist at {}",
            cached_exe.display()
        );
        let cached_bytes = std::fs::read(&cached_exe).unwrap();
        assert!(
            !cached_bytes.is_empty(),
            "shared fake-agy shim cache artifact must be non-empty"
        );
        assert_eq!(std::fs::read(&acp).unwrap(), cached_bytes);
        assert_eq!(std::fs::read(&legacy).unwrap(), cached_bytes);
        assert_eq!(std::fs::read(&other).unwrap(), cached_bytes);

        for (program, expected_version) in [(&acp, "agy 1.5.12"), (&legacy, "agy 1.5.0"), (&other, "agy 2.0.0")] {
            assert!(fake_agy_shim_config_path(program).is_file());
            let mut version_cmd = aionui_runtime::Builder::clean_cli(program);
            version_cmd.arg("--version");
            let output = version_cmd.output().await.unwrap();
            assert!(output.status.success());
            assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected_version);
        }

        let mut models_cmd = aionui_runtime::Builder::clean_cli(&acp);
        models_cmd.arg("models");
        let models = models_cmd.output().await.unwrap();
        assert!(models.status.success());
        assert!(String::from_utf8_lossy(&models.stdout).contains("gemini-3.6-flash-high"));
    });
}
