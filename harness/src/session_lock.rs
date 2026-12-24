//! One writer per stored session. A controller owns its store, including its lock handles,
//! until it finishes draining commands. The TUI and read-only tools keep the original store.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use nixxa_contracts::{
    AccountUsage, ActionRecord, Message, NewSession, SearchHit, SessionId, SessionInfo, SessionRecord, Store,
    StoreError, UsageRecord,
};

pub(crate) const BUSY: &str = "That session is open in another Nixxa.";

#[derive(Clone)]
pub(crate) struct Sessions {
    store: Arc<dyn Store>,
    directory: Option<PathBuf>,
}

pub(crate) struct Target {
    pub(crate) store: Arc<dyn Store>,
    pub(crate) resume: Option<SessionId>,
}

impl Sessions {
    /// No database for the scripted demo or the in-memory fallback.
    pub(crate) fn new(store: Arc<dyn Store>, database: Option<PathBuf>) -> Self {
        Self { store, directory: database.map(|path| path.with_file_name("locks")) }
    }

    pub(crate) fn fresh(&self) -> Target {
        self.target(None, None)
    }

    pub(crate) fn resume(&self, id: SessionId) -> Result<Target, String> {
        let file = self.directory.as_ref().map(|dir| acquire(dir, &id)).transpose()?;
        Ok(self.target(Some(id), file))
    }

    fn target(&self, resume: Option<SessionId>, file: Option<File>) -> Target {
        let store: Arc<dyn Store> = match &self.directory {
            None => self.store.clone(),
            Some(dir) => Arc::new(Writer {
                inner: self.store.clone(),
                directory: dir.clone(),
                held: Mutex::new(file.into_iter().collect()),
            }),
        };
        Target { store, resume }
    }

    pub(crate) async fn latest(&self, root: &Path) -> Result<Option<Target>, String> {
        let latest = crate::wiring::latest_session(&*self.store, root).await.map_err(|err| err.to_string())?;
        latest.map(|id| self.resume(id)).transpose()
    }

    /// Snapshot for the picker only. Don't create files for old sessions just by listing them.
    pub(crate) fn busy(&self, rows: &[SessionInfo], current: Option<&SessionId>) -> Vec<SessionId> {
        let Some(dir) = &self.directory else { return Vec::new() };
        rows.iter()
            .filter(|row| row.first_message.is_some() && Some(&row.id) != current)
            .filter(|row| matches!(try_lock(dir, &row.id, false), Err(err) if err.kind() == io::ErrorKind::WouldBlock))
            .map(|row| row.id.clone())
            .collect()
    }
}

fn acquire(dir: &Path, id: &SessionId) -> Result<File, String> {
    fs::create_dir_all(dir).and_then(|()| try_lock(dir, id, true)).map_err(|err| {
        if err.kind() == io::ErrorKind::WouldBlock {
            BUSY.into()
        } else {
            format!("Couldn't lock the session: {err}.")
        }
    })
}

fn try_lock(dir: &Path, id: &SessionId, create: bool) -> io::Result<File> {
    // Both stores generate 8 bytes as lower-case hex. Never interpret an id as a path.
    let name = id.as_str();
    if name.len() != 16 || !name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid session id"));
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(create).truncate(false);
    exclusive(&mut options, &dir.join(format!("{name}.lock")))
}

#[cfg(unix)]
fn exclusive(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    use rustix::fs::{FlockOperation, flock};

    let file = options.open(path)?;
    flock(&file, FlockOperation::NonBlockingLockExclusive)?;
    Ok(file)
}

#[cfg(windows)]
fn exclusive(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;

    // Deny competing opens for the lifetime of this handle, including in this process.
    const ERROR_SHARING_VIOLATION: i32 = 32;
    match options.share_mode(0).open(path) {
        Err(err) if err.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => Err(io::ErrorKind::WouldBlock.into()),
        result => result,
    }
}

// Acquire before returning the new id to the controller, even for its worker sessions.
// A failed acquisition leaves an empty row, which the picker and --continue already skip.
struct Writer {
    inner: Arc<dyn Store>,
    directory: PathBuf,
    held: Mutex<Vec<File>>,
}

#[async_trait]
impl Store for Writer {
    async fn create_session(&self, new: NewSession) -> Result<SessionInfo, StoreError> {
        let info = self.inner.create_session(new).await?;
        let file = acquire(&self.directory, &info.id).map_err(StoreError::Backend)?;
        self.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(file);
        Ok(info)
    }

    async fn load_session(&self, id: &SessionId) -> Result<SessionRecord, StoreError> {
        self.inner.load_session(id).await
    }

    async fn append_message(&self, id: &SessionId, message: Message) -> Result<(), StoreError> {
        self.inner.append_message(id, message).await
    }

    async fn append_action(&self, id: &SessionId, record: ActionRecord) -> Result<(), StoreError> {
        self.inner.append_action(id, record).await
    }

    async fn list_sessions(&self) -> Result<Vec<SessionInfo>, StoreError> {
        self.inner.list_sessions().await
    }

    async fn search(&self, query: &str) -> Result<Vec<SearchHit>, StoreError> {
        self.inner.search(query).await
    }

    async fn record_usage(&self, id: &SessionId, record: UsageRecord) -> Result<(), StoreError> {
        self.inner.record_usage(id, record).await
    }

    async fn usage_by_account(&self) -> Result<Vec<AccountUsage>, StoreError> {
        self.inner.usage_by_account().await
    }

    async fn usage_of_session(&self, id: &SessionId) -> Result<Vec<AccountUsage>, StoreError> {
        self.inner.usage_of_session(id).await
    }
}

// A separate test process is needed to prove release without a Rust destructor.
#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use nixxa_contracts::{AccountRef, Role, Timestamp, WorkspaceInfo};
    use nixxa_db::memory::MemoryStore;

    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
            let path = std::env::temp_dir().join(format!("nixxa-lock-{}-{nonce}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn writer_conforms_to_the_store_contract() {
        let dir = Scratch::new();
        nixxa_contracts::conformance::store::run(|| Writer {
            inner: Arc::new(MemoryStore::default()),
            directory: dir.0.join("locks"),
            held: Mutex::new(Vec::new()),
        })
        .await;
    }

    #[tokio::test]
    async fn an_unusable_lock_directory_refuses_writes_without_reporting_contention() {
        let dir = Scratch::new();
        let path = dir.0.join("locks");
        fs::write(&path, b"occupied").unwrap();
        let store = Arc::new(MemoryStore::default());
        let sessions = Sessions::new(store.clone(), Some(dir.0.join("history.db")));
        let new = NewSession {
            workspace: WorkspaceInfo { name: "project".into(), root: dir.0.clone() },
            account: AccountRef::new("scripted", "default"),
            started_at: Timestamp(1),
        };

        let result = sessions.fresh().store.create_session(new).await;
        assert!(matches!(result, Err(StoreError::Backend(why)) if why != BUSY));
        let rows = store.list_sessions().await.unwrap();
        assert_eq!(rows.len(), 1);
        let id = rows[0].id.clone();
        assert!(matches!(sessions.resume(id.clone()), Err(why) if why != BUSY));
        assert!(store.load_session(&id).await.unwrap().messages.is_empty());
        assert!(sessions.latest(&dir.0).await.unwrap().is_none());
        assert_eq!(fs::read(path).unwrap(), b"occupied");
    }

    #[test]
    fn independent_handles_conflict_until_drop_and_do_not_unlink() {
        let dir = Scratch::new();
        let id = SessionId::new("abcdef0123456789");
        let first = acquire(&dir.0, &id).unwrap();
        assert_eq!(acquire(&dir.0, &id).unwrap_err(), BUSY);
        drop(first);
        assert!(dir.0.join("abcdef0123456789.lock").is_file());
        assert!(acquire(&dir.0, &id).is_ok());
        assert!(acquire(&dir.0, &SessionId::new("../outside")).is_err());
    }

    #[test]
    fn crash_releases_the_handle() {
        const CHILD: &str = "NIXXA_TEST_SESSION_LOCK_DIR";
        let id = SessionId::new("aaaaaaaaaaaaaaaa");
        if let Some(dir) = std::env::var_os(CHILD) {
            let dir = PathBuf::from(dir);
            let _held = acquire(&dir, &id).unwrap();
            fs::write(dir.join("ready"), []).unwrap();
            std::thread::sleep(Duration::from_secs(30));
            return;
        }

        let dir = Scratch::new();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "session_lock::tests::crash_releases_the_handle"])
            .env(CHILD, &dir.0)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let ready = dir.0.join("ready");
        while !ready.exists() && Instant::now() < deadline && child.try_wait().unwrap().is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let before = acquire(&dir.0, &id);
        let _ = child.kill();
        child.wait().unwrap();
        assert!(ready.exists(), "child did not report holding the lock");
        assert_eq!(before.unwrap_err(), BUSY);
        assert!(acquire(&dir.0, &id).is_ok());
    }

    #[tokio::test]
    async fn stale_picker_cannot_resume_a_new_writer_and_latest_never_falls_back_to_older() {
        let dir = Scratch::new();
        let store = Arc::new(MemoryStore::default());
        let sessions = Sessions::new(store.clone(), Some(dir.0.join("history.db")));
        let new = |at| NewSession {
            workspace: WorkspaceInfo { name: "project".into(), root: dir.0.clone() },
            account: AccountRef::new("scripted", "default"),
            started_at: Timestamp(at),
        };
        let older = sessions.fresh();
        let old = older.store.create_session(new(1)).await.unwrap().id;
        older.store.append_message(&old, Message::text(Role::User, "old", Timestamp(2))).await.unwrap();
        drop(older);

        let writer = sessions.fresh();
        let id = writer.store.create_session(new(3)).await.unwrap().id;
        assert!(matches!(sessions.resume(id.clone()), Err(why) if why == BUSY));
        writer.store.append_message(&id, Message::text(Role::User, "new", Timestamp(4))).await.unwrap();
        let rows = store.list_sessions().await.unwrap();
        assert_eq!(sessions.busy(&rows, None), vec![id.clone()]);
        assert!(sessions.busy(&rows, Some(&id)).is_empty());
        assert!(matches!(sessions.latest(&dir.0).await, Err(why) if why == BUSY));
        let mut app = crate::app::App::new(false);
        let mut pending = true;
        let fallback = crate::tui::continue_target(&mut pending, &sessions, &new(5).workspace, &mut app).await;
        assert!(!pending && fallback.resume.is_none());
        assert!(app.conversation.last().unwrap().text.contains("open in another Nixxa"));
        drop(writer);

        assert!(sessions.busy(&rows, None).is_empty());
        let other = sessions.latest(&dir.0).await.unwrap().unwrap();
        assert_eq!(other.resume.as_ref(), Some(&id));
        let current = sessions.resume(old.clone()).unwrap();
        assert!(matches!(sessions.resume(id.clone()), Err(why) if why == BUSY));
        assert!(matches!(sessions.resume(old), Err(why) if why == BUSY));
        assert_eq!(store.load_session(&id).await.unwrap().messages.len(), 1);
        drop(other);
        assert!(sessions.resume(id).is_ok());
        drop(current);
    }

    #[test]
    fn in_memory_history_needs_no_files() {
        let sessions = Sessions::new(Arc::new(MemoryStore::default()), None);
        let first = sessions.resume(SessionId::new("fake")).unwrap();
        assert!(sessions.resume(SessionId::new("fake")).is_ok());
        drop(first);
    }
}
