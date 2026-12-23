use crate::stream_persistence::{StreamPersistenceAdapter, TextSegmentState};
use aionui_api_types::ListMessagesQuery;
use aionui_db::{ITeamRepository, SqliteTeamRepository};
use std::time::Instant;
use tracing::instrument::WithSubscriber;
use tracing_subscriber::prelude::*;

use super::*;
use aionui_db::{SqliteAgentMetadataRepository, SqliteConversationRepository, init_database};
use sqlx::SqlitePool;

const USER: &str = "system_default_user";

fn service(
    repo: SqliteConversationRepository,
    metadata: &SqlitePool,
    definitions: &SqlitePool,
    resolver: Arc<dyn SkillResolver>,
) -> ConversationService {
    let svc = ConversationService::new(
        std::env::temp_dir(),
        Arc::new(MockBroadcaster::new()),
        resolver,
        Arc::new(MockTaskManager::new()),
        Arc::new(repo),
        Arc::new(SqliteAgentMetadataRepository::new(metadata.clone())),
        Arc::new(StubAcpSessionRepo::default()),
    );
    svc.with_assistant_definition_repo(Arc::new(SqliteAssistantDefinitionRepository::new(definitions.clone())));
    svc
}

async fn seed(pool: &SqlitePool, count: i32) {
    sqlx::query(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?)
        INSERT INTO conversations(id,user_id,name,type,extra,created_at,updated_at)
        SELECT 'c'||i,?,'test','acp',case i
            when 1 then '{\"skills\":[],\"teamId\":\"team\"}'
            when 2 then '{\"skills\":[],\"is_health_check\":true}'
            else '{\"skills\":[]}' end,i,i FROM n",
    )
    .bind(count)
    .bind(USER)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO teams(id,user_id,name,created_at,updated_at) VALUES('team',?,'test',1,1)")
        .bind(USER)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO assistant_definitions(id,user_id,assistant_id,source,owner_type,name,agent_id,
        rule_resource_type,default_model_mode,default_permission_mode,default_skills_mode,default_mcps_mode,created_at,updated_at)
        VALUES ('sys',NULL,'shared','builtin','system','Builtin','claude','none','auto','auto','auto','auto',1,1),
               ('own',?,'shared','user','user','Override','claude','none','auto','auto','auto','auto',1,2)")
        .bind(USER).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO conversation_assistant_snapshots(conversation_id,assistant_definition_id,assistant_id,
        assistant_source,agent_id,default_model_mode,default_permission_mode,default_skills_mode,default_mcps_mode,created_at,updated_at)
        SELECT id,'sys',case id when 'c3' then 'missing' else 'shared' end,'builtin',
            case id when 'c2' then 'codex' else '2d23ff1c' end,'auto','auto','auto','auto',1,1
        FROM conversations WHERE created_at <= 20")
        .execute(pool).await.unwrap();
}

// A single warmed connection per repository counts actual SQL checkouts, including
// accidental point reads. The concurrency test below uses the production pool.
async fn counted_pool(path: &Path) -> (SqlitePool, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .before_acquire(move |_, _| {
            counter.fetch_add(1, Ordering::Relaxed);
            Box::pin(async { Ok(true) })
        })
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(path))
        .await
        .unwrap();
    (pool, calls)
}

#[tokio::test]
async fn list_identity_budget_and_detail_parity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("budget.db");
    let db = init_database(&path).await.unwrap();
    seed(db.pool(), 4).await;
    sqlx::query("UPDATE assistant_definitions SET avatar_type='user_asset', avatar_value='pic' WHERE id='own'")
        .execute(db.pool())
        .await
        .unwrap();
    let (pool, queries) = counted_pool(&path).await;
    let (metadata, agents) = counted_pool(&path).await;
    let (definitions, defs) = counted_pool(&path).await;
    let svc = service(
        SqliteConversationRepository::new(pool.clone()),
        &metadata,
        &definitions,
        Arc::new(FixedSkillResolver { names: vec![] }),
    );
    for expected in ["Override", "Builtin"] {
        for counter in [&queries, &agents, &defs] {
            counter.store(0, Ordering::Relaxed);
        }
        let page = svc.list(USER, Default::default()).await.unwrap();
        assert_eq!(
            (
                queries.load(Ordering::Relaxed),
                agents.load(Ordering::Relaxed),
                defs.load(Ordering::Relaxed)
            ),
            (3, 1, 1)
        ); // count, page, snapshots + metadata + definitions
        assert_eq!(page.total, 4);
        assert!(!page.has_more);
        assert_eq!(
            page.items.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["c4", "c3", "c2", "c1"]
        );
        for row in page.items {
            let identity = row.assistant.as_ref().unwrap();
            assert_eq!(identity.backend, if row.id == "c2" { "codex" } else { "claude" });
            assert_eq!(identity.name, if row.id == "c3" { "missing" } else { expected });
            if row.id != "c3" && expected == "Override" {
                assert_eq!(identity.avatar, "/api/assistants/shared/avatar?v=2");
            }
            let mut detail = svc.get(USER, &row.id).await.unwrap();
            detail.runtime = None;
            assert_eq!(json!(row), json!(detail));
        }
        sqlx::query("UPDATE assistant_definitions SET deleted_at=3 WHERE id='own'")
            .execute(db.pool())
            .await
            .unwrap();
    }
    sqlx::query("DELETE FROM conversation_assistant_snapshots")
        .execute(db.pool())
        .await
        .unwrap();
    agents.store(0, Ordering::Relaxed);
    defs.store(0, Ordering::Relaxed);
    svc.list(USER, Default::default()).await.unwrap();
    assert_eq!((agents.load(Ordering::Relaxed), defs.load(Ordering::Relaxed)), (0, 0));
    for p in [&pool, &metadata, &definitions, db.pool()] {
        p.close().await;
    }
}

struct InterruptedCatalog {
    calls: AtomicUsize,
    pool: SqlitePool,
}

#[async_trait::async_trait]
impl SkillResolver for InterruptedCatalog {
    async fn auto_inject_names(&self) -> Vec<String> {
        vec![]
    }
    async fn resolve_skills(&self, _: &[String]) -> Vec<ResolvedAgentSkill> {
        vec![]
    }
    async fn try_auto_inject_names(&self) -> Result<Vec<String>, ExtensionError> {
        if self.calls.fetch_add(1, Ordering::Relaxed) < 2 {
            return Err(ExtensionError::FileReferenceNotFound("catalog".into()));
        }
        sqlx::query("UPDATE conversations SET extra='{\"skills\":[\"new\"]}' WHERE id='c1'")
            .execute(&self.pool)
            .await
            .unwrap();
        Ok(vec!["cron".into()])
    }
}

#[tokio::test]
async fn backfill_retries_failed_catalog_and_preserves_concurrent_change() {
    let db = init_database_memory().await.unwrap();
    let pool = db.pool();
    seed(pool, 3).await;
    sqlx::query("UPDATE conversations SET extra=case when id='c3' then '{\"skills\":[],\"enabled_skills\":[],\"teamMcpStdioConfig\":{}}'
        else '{\"enabled_skills\":[\"pdf\"],\"loaded_skills\":[],\"cronJobId\":\"job\"}' end").execute(pool).await.unwrap();
    let resolver = Arc::new(InterruptedCatalog {
        calls: AtomicUsize::new(0),
        pool: pool.clone(),
    });
    let svc = service(
        SqliteConversationRepository::new(pool.clone()).with_write_gate(db.write_gate()),
        pool,
        pool,
        resolver.clone(),
    );
    let list = svc.list(USER, Default::default()).await.unwrap();
    assert_eq!(resolver.calls.load(Ordering::Relaxed), 1);
    assert_eq!(list.items[0].extra, json!({"skills":[],"is_temporary_workspace":false}));
    assert!(svc.get(USER, "c1").await.unwrap().extra.get("skills").is_none());
    let rows: Vec<String> = sqlx::query_scalar("SELECT extra FROM conversations ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap();
    for raw in &rows[..2] {
        let extra: serde_json::Value = serde_json::from_str(raw).unwrap();
        assert!(extra.get("skills").is_none() && extra.get("loaded_skills").is_none());
        assert_eq!(extra["cron_job_id"], "job");
    }
    assert_eq!(rows[2], r#"{"skills":[]}"#);
    svc.list(USER, Default::default()).await.unwrap();
    assert_eq!(svc.get(USER, "c1").await.unwrap().extra["skills"], json!(["new"]));
    assert_eq!(
        svc.get(USER, "c2").await.unwrap().extra["skills"],
        json!(["cron", "pdf"])
    );
}

const SLOTS: usize = 18;
const ROUNDS: usize = 18;

// Adapter errors are logged, not returned. Capture only the monitored futures,
// never install a process-wide subscriber that would affect unrelated tests.
#[derive(Clone, Default)]
struct Failures(Arc<Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Failures {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if *event.metadata().level() == tracing::Level::ERROR {
            self.0.lock().unwrap().push(format!("{event:?}"));
        }
    }
}

async fn relay(
    slot: usize,
    repo: Arc<SqliteConversationRepository>,
    mut rx: broadcast::Receiver<usize>,
    progress: Arc<AtomicUsize>,
) -> (usize, u64) {
    let mut adapter = StreamPersistenceAdapter::new(USER.into(), format!("c{slot}"), format!("turn{slot}"), repo, None);
    let mut text = None;
    let mut lag = 0;
    let mut consumed = 0;
    loop {
        let frame = match rx.recv().await {
            Ok(n) => n,
            Err(broadcast::error::RecvError::Closed) => break,
            Err(broadcast::error::RecvError::Lagged(n)) => {
                lag += n;
                continue;
            }
        };
        let key = format!("s{slot}-{}", frame / 8);
        let done = frame % 2 == 1;
        match frame % 8 {
            0 | 1 => {
                let mut event = serde_json::from_value(
                    json!({"call_id":format!("tool-{key}"),"status":if done {"completed"} else {"running"}}),
                )
                .unwrap();
                adapter.persist_tool_call(&mut event).await;
            }
            2 | 3 => {
                let mut event = serde_json::from_value(json!({
                    "session_id": "s",
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "tool_call_id": format!("acp-{key}"),
                        "status": if done {"completed"} else {"in_progress"}
                    }
                }))
                .unwrap();
                adapter.persist_acp_tool_call(&mut event).await;
            }
            4 | 5 => {
                let mut entries = [serde_json::from_value(json!({
                    "call_id": format!("group-{key}"),
                    "name": "tool",
                    "status": if done {"Success"} else {"Executing"}
                }))
                .unwrap()];
                adapter.persist_tool_group(&mut entries).await;
            }
            6 => {
                let mut segment = TextSegmentState {
                    id: format!("text-{key}"),
                    buffer: key,
                    created_at: aionui_common::now_ms(),
                    record_created: false,
                    flush_counter: 0,
                };
                adapter.flush_text_segment(&mut segment).await;
                text = Some(segment);
            }
            _ => {
                if let Some(mut segment) = text.take() {
                    segment.buffer.push_str(" finished");
                    adapter.finalize_text_segment(&segment, "finish").await;
                }
            }
        }
        consumed += 1;
        progress.fetch_add(1, Ordering::Relaxed);
    }
    (consumed, lag)
}

fn report(name: &str, mut times: Vec<Duration>) {
    times.sort_unstable();
    let ms = |p: usize| times[(times.len() * p).div_ceil(100) - 1].as_secs_f64() * 1000.;
    println!(
        "{name}: n={} p50={:.2} p95={:.2} max={:.2} ms",
        times.len(),
        ms(50),
        ms(95),
        ms(100)
    );
}

async fn read_loop(kind: &str, pool: SqlitePool, svc: Arc<ConversationService>, stop: Arc<AtomicBool>) {
    let team = SqliteTeamRepository::new(pool.clone());
    let mut times = vec![];
    let mut older = vec![];
    loop {
        let start = Instant::now();
        match kind {
            "pool.acquire" => drop(pool.acquire().await.unwrap()),
            "team" => assert!(team.get_team(USER, "team").await.unwrap().is_some()),
            "get" => assert_eq!(svc.get(USER, "c1").await.unwrap().id, "c1"),
            "list" => assert_eq!(
                svc.list(
                    USER,
                    ListConversationsQuery {
                        limit: Some(100),
                        ..Default::default()
                    }
                )
                .await
                .unwrap()
                .items
                .len(),
                100
            ),
            _ => {
                let first = svc
                    .list_messages(
                        USER,
                        "c1",
                        ListMessagesQuery {
                            limit: Some(30),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
                times.push(start.elapsed());
                assert_eq!(first.items.len(), 30);
                assert!(first.has_more_before);
                let before = Some(first.oldest_cursor.unwrap());
                let next = Instant::now();
                let page = svc
                    .list_messages(
                        USER,
                        "c1",
                        ListMessagesQuery {
                            limit: Some(30),
                            before,
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
                older.push(next.elapsed());
                assert_eq!(page.items.len(), 30);
            }
        }
        if older.is_empty() {
            times.push(start.elapsed());
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    if kind == "list" && times.len() > 1 {
        println!(
            "list first (5 backfills)={:.2} ms subsequent max={:.2} ms",
            times[0].as_secs_f64() * 1000.,
            times[1..].iter().max().unwrap().as_secs_f64() * 1000.
        );
    }
    report(kind, times);
    if !older.is_empty() {
        report("list_messages.before", older);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn wal_18_relays_with_concurrent_reads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wal.db");
    let db = init_database(&path).await.unwrap();
    let pool = db.pool();
    assert_eq!(pool.options().get_max_connections(), 5);
    assert_eq!(
        sqlx::query_scalar::<_, String>("PRAGMA journal_mode")
            .fetch_one(pool)
            .await
            .unwrap(),
        "wal"
    );
    seed(pool, 100).await;
    sqlx::query("UPDATE conversations SET extra='{\"enabled_skills\":[\"pdf\"]}' WHERE created_at BETWEEN 21 AND 25")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<10000)
        INSERT INTO messages(id,msg_id,conversation_id,type,content,created_at,status,position)
        SELECT 'seed'||i,'seed'||i,'c'||(1+i%100),'tool_call',json_object('call_id','seed'||i,'status','completed'),i,'finish','left' FROM n")
        .execute(pool).await.unwrap();

    // Count actual SQLite row changes separately from broadcast consumption.
    // The terminal state of every message is checked after reopening below.
    let changes = Arc::new(AtomicUsize::new(0));
    let mut connections = Vec::new();
    for _ in 0..pool.options().get_max_connections() {
        let mut conn = pool.acquire().await.unwrap();
        let counter = changes.clone();
        conn.lock_handle().await.unwrap().set_update_hook(move |event| {
            if event.table == "messages" {
                counter.fetch_add(1, Ordering::Relaxed);
            }
        });
        connections.push(conn);
    }
    drop(connections);
    let repository = || SqliteConversationRepository::new(pool.clone()).with_write_gate(db.write_gate());
    let svc = Arc::new(service(
        repository(),
        pool,
        pool,
        Arc::new(FixedSkillResolver {
            names: vec!["cron".into()],
        }),
    ));
    let failures = Failures::default();
    let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(failures.clone()));
    let stop = Arc::new(AtomicBool::new(false));
    let mut writers = vec![];
    let mut readers = vec![];
    // One independent cursor per slot. Send more than the buffer capacity
    // without waiting for persistence, so a stalled relay can actually lag.
    let progress = Arc::new(AtomicUsize::new(0));
    let (tx, _) = broadcast::channel(128);
    for slot in 1..=SLOTS {
        let repo = Arc::new(repository());
        writers.push(tokio::spawn(
            relay(slot, repo, tx.subscribe(), progress.clone()).with_subscriber(dispatch.clone()),
        ));
    }
    for kind in ["list", "get", "list_messages", "team", "pool.acquire"] {
        readers.push(tokio::spawn(
            read_loop(kind, pool.clone(), svc.clone(), stop.clone()).with_subscriber(dispatch.clone()),
        ));
    }
    let start = Instant::now();
    let mut ticks = tokio::time::interval(Duration::from_millis(15));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    for frame in 0..ROUNDS * 8 {
        ticks.tick().await;
        tx.send(frame).unwrap();
    }
    println!(
        "last frame sent at {:?}, consumed={} message_changes={}",
        start.elapsed(),
        progress.load(Ordering::Relaxed),
        changes.load(Ordering::Relaxed)
    );
    drop(tx);
    let mut frames = 0;
    let mut lag = 0;
    for task in writers {
        let (n, skipped) = task.await.unwrap();
        frames += n;
        lag += skipped;
    }
    stop.store(true, Ordering::Release);
    for task in readers {
        task.await.unwrap();
    }
    let errors = failures.0.lock().unwrap().clone();
    let busy = errors
        .iter()
        .filter(|e| aionui_db::message_indicates_busy(e) || e.contains("(code: 5)"))
        .count();
    let writes = changes.load(Ordering::Relaxed);
    println!(
        "18 slots frames={frames} message_changes={writes} lag={lag} SQLITE_BUSY={busy} errors={} elapsed={:?}",
        errors.len(),
        start.elapsed()
    );
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(lag, 0);
    assert_eq!(frames, SLOTS * ROUNDS * 8);
    assert_eq!(writes, frames);
    drop(svc);
    db.close().await;

    let reopened = init_database(&path).await.unwrap();
    let pool = reopened.pool();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM messages WHERE id LIKE 'seed%'")
            .fetch_one(pool)
            .await
            .unwrap(),
        10000
    );
    let rows = sqlx::query_as::<_, MessageRow>("SELECT * FROM messages WHERE id NOT LIKE 'seed%'")
        .fetch_all(pool)
        .await
        .unwrap();
    let mut by_id = rows
        .into_iter()
        .map(|row| (row.id.clone(), row))
        .collect::<std::collections::HashMap<_, _>>();
    for slot in 1..=SLOTS {
        for round in 0..ROUNDS {
            for (prefix, kind) in [
                ("tool", "tool_call"),
                ("acp", "acp_tool_call"),
                ("group", "tool_group"),
                ("text", "text"),
            ] {
                let key = format!("s{slot}-{round}");
                let row = by_id.remove(&format!("{prefix}-{key}")).unwrap();
                assert_eq!(row.conversation_id, format!("c{slot}"));
                assert_eq!(row.r#type, kind);
                assert_eq!(row.status.as_deref(), Some("finish"));
                let body: serde_json::Value = serde_json::from_str(&row.content).unwrap();
                if kind == "text" {
                    assert_eq!(body["content"], format!("{key} finished"));
                }
            }
        }
    }
    assert!(by_id.is_empty());
    let migrated = sqlx::query_scalar::<_, i64>(
        r#"SELECT count(*) FROM conversations WHERE created_at BETWEEN 21 AND 25
           AND json_extract(extra,'$.skills') = '["cron","pdf"]'"#,
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(migrated, 5);
    println!(
        "reopened: 10000 original messages + {} verified new rows, {migrated} backfills",
        SLOTS * ROUNDS * 4
    );
    reopened.close().await;
}
