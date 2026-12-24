use super::*;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
};

const AUTO_OUTBOUND_LIMIT: u32 = 10;

pub(crate) struct Store {
    root: PathBuf,
    writer: Mutex<()>,
    #[cfg(test)]
    pub(super) fail_dispatch: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pub(super) failed_dispatch: tokio::sync::Notify,
    pub(super) boot: String,
    pub(super) users: dashmap::DashSet<String>,
    pub(super) signal: Arc<tokio::sync::Notify>,
}
#[derive(Serialize, Deserialize)]
pub(super) struct State {
    schema: u32,
    pub revision: u64,
    last_clock_ms: i64,
    pub records: Vec<Notice>,
    /// Present only for teams woken since their last user business turn.
    pub auto_outbound: BTreeMap<String, u32>,
}
impl State {
    fn empty() -> Self {
        Self {
            schema: 1,
            revision: 0,
            last_clock_ms: 0,
            records: vec![],
            auto_outbound: Default::default(),
        }
    }
    pub fn changed(&mut self) {
        self.revision += 1;
    }
    pub fn mark_read(&mut self, id: &str, now: i64, visible: impl Fn(&str) -> bool) -> Result<(i64, bool)> {
        let notice = self
            .records
            .iter_mut()
            .find(|n| n.notice_id == id && visible(&n.request.target_team_id))
            .ok_or(Error::Forbidden)?;
        if let Some(read_at) = notice.read_at {
            return Ok((read_at, true));
        }
        notice.read_at = Some(now);
        notice.updated_at = now;
        self.changed();
        Ok((now, false))
    }
    pub fn accept(
        &mut self,
        seat: &TeamSeatIdentity,
        req: Request,
        destination: Result<(String, Status)>,
        now: i64,
    ) -> Result<Value> {
        let source = &seat.team_id;
        if let Some(n) = self
            .records
            .iter()
            .find(|n| n.source_team_id == *source && n.request.idempotency_key == req.idempotency_key)
        {
            if n.request != req || n.source_slot_id != seat.slot_id {
                return Err(Error::Conflict("KEY_CONFLICT"));
            }
            return Ok(n.receipt(self.revision));
        }
        let count = self.auto_outbound.get_mut(source);
        if count.as_deref().is_some_and(|&n| n >= AUTO_OUTBOUND_LIMIT) {
            return Err(Error::Hop);
        }
        let (lead, status) = destination?;
        // Accepted records outlive both rolling windows, including terminal failures.
        let mut waits = vec![];
        for outgoing in [true, false] {
            let mut events = vec![];
            for n in &self.records {
                let sent = n.source_team_id == *source;
                let received = n.request.target_team_id == req.target_team_id;
                let age = now - n.accepted_at;
                if outgoing && sent && received && age < 90000 {
                    waits.push((90000 - age, "PAIR_COOLDOWN"))
                }
                if age < 600000 && if outgoing { sent } else { received } {
                    events.push(age)
                }
            }
            if events.len() >= 6 {
                waits.push((600000 - events[events.len() - 6], "TEAM_LIMIT"))
            }
        }
        if let Some((ms, code)) = waits.into_iter().max() {
            return Err(Error::Rate(code, ms));
        }
        if let Some(count) = count {
            *count += 1;
        }
        self.changed();
        let n = Notice {
            notice_id: generate_id(),
            request: req,
            source_team_id: source.clone(),
            source_slot_id: seat.slot_id.clone(),
            target_slot_id: lead,
            status,
            accepted_at: now,
            updated_at: now,
            started_at: None,
            read_at: None,
            error_code: None,
            execution_error: None,
            turn_id: None,
            dispatching: None,
        };
        let reply = n.receipt(self.revision);
        self.records.push(n);
        Ok(reply)
    }
}

fn safe(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(m) => {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if m.file_attributes() & 0x400 != 0 {
                    return Err(Error::Unavailable);
                }
            }
            if m.is_symlink() {
                return Err(Error::Unavailable);
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(Error::Unavailable),
    }
    Ok(())
}
impl Store {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.into(),
            writer: Mutex::new(()),
            #[cfg(test)]
            fail_dispatch: Default::default(),
            #[cfg(test)]
            failed_dispatch: Default::default(),
            boot: generate_id(),
            users: Default::default(),
            signal: Default::default(),
        }
    }
    pub(super) fn file(&self, user: &str) -> Result<PathBuf> {
        let mut path = self.root.clone();
        for part in ["cross-team-inbox", "v1", &format!("{:x}", Sha256::digest(user))] {
            path.push(part);
            safe(&path)?;
            if !path.exists() {
                let builder = fs::DirBuilder::new();
                #[cfg(unix)]
                let mut builder = builder;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                builder.create(&path)?;
            }
        }
        path.push("state.json");
        safe(&path)?;
        Ok(path)
    }
    pub(super) fn transact<T>(
        &self,
        user: &str,
        op: impl FnOnce(&mut State, i64) -> Result<T>,
    ) -> Result<(T, Option<u64>)> {
        let _guard = self.writer.lock().map_err(|_| Error::Unavailable)?;
        let path = self.file(user)?;
        let mut state: State = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| Error::Corrupt)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::empty(),
            Err(e) => return Err(e.into()),
        };
        if state.schema != 1 {
            return Err(Error::Corrupt);
        }
        let rev = state.revision;
        let now = now_ms().max(state.last_clock_ms);
        state.recover(&self.boot, now);
        let out = op(&mut state, now)?;
        if state.revision != rev {
            state.last_clock_ms = now;
            state
                .records
                .retain(|n| !n.status.terminal() || now - n.updated_at <= 30 * 86400000);
            let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
            serde_json::to_writer(&mut tmp, &state).map_err(|_| Error::Unavailable)?;
            tmp.flush()?;
            tmp.as_file().sync_all()?;
            #[cfg(test)]
            if self.fail_dispatch.load(std::sync::atomic::Ordering::SeqCst)
                && state.records.iter().any(|n| n.dispatching.is_some())
            {
                self.failed_dispatch.notify_one();
                return Err(Error::Unavailable);
            }
            tmp.persist(&path).map_err(|_| Error::Unavailable)?;
            return Ok((out, Some(state.revision)));
        }
        Ok((out, None))
    }
}
impl From<std::io::Error> for Error {
    fn from(_: std::io::Error) -> Self {
        Self::Unavailable
    }
}
