use super::QueuedTask;
use crate::filelock::FileLock;
use crate::task::TaskId;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use thiserror::Error;

/// Failure to persist or reload the queue.
#[derive(Debug, Error)]
pub enum QueueStoreError {
    #[error("queue store I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("queue store record is not valid JSON: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("queue store rejected the operation: {0}")]
    Rejected(String),
}

/// Durable record of queued entries.
///
/// The store only tracks entries that have not reached a terminal state:
/// [`insert`](Self::insert) on submission, [`remove`](Self::remove) on
/// completion, failure or cancellation. A rebuilt manager reloads everything
/// still present, so a task that was running when the process died is
/// queued again on restart.
pub trait QueueStore: Send + Sync {
    /// All persisted entries, in no particular order.
    fn load(&self) -> Result<Vec<QueuedTask>, QueueStoreError>;
    /// Persist an entry, replacing any existing record with the same id.
    fn insert(&self, task: &QueuedTask) -> Result<(), QueueStoreError>;
    /// Forget an entry. Removing an unknown id is not an error.
    fn remove(&self, id: &TaskId) -> Result<(), QueueStoreError>;
}

/// Store that lives in process memory. Clones share the same records, which
/// lets tests rebuild a manager from the store it was using.
///
/// ```
/// use nanna::scheduler::{InMemoryQueueStore, QueueStore, QueuedTask};
/// use std::path::PathBuf;
///
/// let store = InMemoryQueueStore::default();
/// let task = QueuedTask::new("t", PathBuf::from("/r"), "HEAD", "m", 1);
/// store.insert(&task).unwrap();
/// assert_eq!(store.clone().load().unwrap(), vec![task.clone()]);
/// store.remove(&task.id).unwrap();
/// assert!(store.load().unwrap().is_empty());
/// ```
#[derive(Debug, Clone, Default)]
pub struct InMemoryQueueStore {
    entries: Arc<Mutex<Vec<QueuedTask>>>,
}

impl QueueStore for InMemoryQueueStore {
    fn load(&self) -> Result<Vec<QueuedTask>, QueueStoreError> {
        Ok(self.entries.lock().unwrap().clone())
    }

    fn insert(&self, task: &QueuedTask) -> Result<(), QueueStoreError> {
        let mut entries = self.entries.lock().unwrap();
        entries.retain(|t| t.id != task.id);
        entries.push(task.clone());
        Ok(())
    }

    fn remove(&self, id: &TaskId) -> Result<(), QueueStoreError> {
        self.entries.lock().unwrap().retain(|t| &t.id != id);
        Ok(())
    }
}

/// Environment variable overriding the queue log location.
pub const QUEUE_PATH_ENV: &str = "NANNA_QUEUE_PATH";

/// Location of the queue log for this user: `NANNA_QUEUE_PATH` when set,
/// otherwise `$HOME/.local/state/nanna/queue.jsonl`, or `None` when neither
/// is available.
pub fn default_queue_path() -> Option<PathBuf> {
    queue_path_from(std::env::var_os(QUEUE_PATH_ENV), std::env::var_os("HOME"))
}

/// Pure form of [`default_queue_path`].
///
/// ```
/// use nanna::scheduler::queue_path_from;
/// use std::path::PathBuf;
///
/// assert_eq!(
///     queue_path_from(Some("/var/lib/nanna/q.jsonl".into()), Some("/home/u".into())),
///     Some(PathBuf::from("/var/lib/nanna/q.jsonl"))
/// );
/// assert_eq!(
///     queue_path_from(None, Some("/home/u".into())),
///     Some(PathBuf::from("/home/u/.local/state/nanna/queue.jsonl"))
/// );
/// assert_eq!(queue_path_from(None, None), None);
/// ```
pub fn queue_path_from(
    override_path: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    override_path.map(PathBuf::from).or_else(|| {
        home.map(|h| {
            PathBuf::from(h)
                .join(".local")
                .join("state")
                .join("nanna")
                .join("queue.jsonl")
        })
    })
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
enum Record {
    Insert { task: QueuedTask },
    Remove { id: TaskId },
}

/// Append-only JSON Lines store: one [`Record`] per line. `load` replays the
/// log and rewrites it with only the live entries, so the file stays
/// proportional to the queue depth.
///
/// ```
/// use nanna::scheduler::{JsonlQueueStore, QueueStore, QueuedTask};
/// use std::path::PathBuf;
///
/// let dir = tempfile::tempdir().unwrap();
/// let path = dir.path().join("queue.jsonl");
/// let task = QueuedTask::new("t", PathBuf::from("/r"), "HEAD", "m", 1);
/// JsonlQueueStore::open(&path).unwrap().insert(&task).unwrap();
/// let reopened = JsonlQueueStore::open(&path).unwrap();
/// assert_eq!(reopened.load().unwrap(), vec![task]);
/// ```
#[derive(Debug, Clone)]
pub struct JsonlQueueStore {
    path: PathBuf,
    write_lock: Arc<Mutex<()>>,
}

impl JsonlQueueStore {
    /// Open or create the log at `path`, creating parent directories.
    pub fn open(path: &Path) -> Result<Self, QueueStoreError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            path: path.to_path_buf(),
            write_lock: Arc::new(Mutex::new(())),
        })
    }

    /// Location of the log file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn append(&self, record: &Record) -> Result<(), QueueStoreError> {
        let _guard = self.write_lock.lock().unwrap();
        let _lock = crate::filelock::exclusive(&self.path)?;
        let mut file = OpenOptions::new().append(true).open(&self.path)?;
        let mut line = serde_json::to_string(record)?;
        line.push('\n');
        file.write_all(line.as_bytes())?;
        file.flush()?;
        Ok(())
    }

    fn replay(&self) -> Result<Vec<QueuedTask>, QueueStoreError> {
        let mut live: Vec<QueuedTask> = Vec::new();
        for line in BufReader::new(File::open(&self.path)?).lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Record>(&line)? {
                Record::Insert { task } => {
                    live.retain(|t| t.id != task.id);
                    live.push(task);
                }
                Record::Remove { id } => live.retain(|t| t.id != id),
            }
        }
        Ok(live)
    }
}

impl QueueStore for JsonlQueueStore {
    fn load(&self) -> Result<Vec<QueuedTask>, QueueStoreError> {
        let _guard = self.write_lock.lock().unwrap();
        let _lock = crate::filelock::exclusive(&self.path)?;
        let live = self.replay()?;
        let mut compacted = String::new();
        for task in &live {
            compacted.push_str(&serde_json::to_string(&Record::Insert {
                task: task.clone(),
            })?);
            compacted.push('\n');
        }
        fs::write(&self.path, compacted)?;
        Ok(live)
    }

    fn insert(&self, task: &QueuedTask) -> Result<(), QueueStoreError> {
        self.append(&Record::Insert { task: task.clone() })
    }

    fn remove(&self, id: &TaskId) -> Result<(), QueueStoreError> {
        self.append(&Record::Remove { id: id.clone() })
    }
}

pub(crate) const MAX_SERVERS: usize = 64;

fn journal(base: &Path, server: usize) -> PathBuf {
    match server {
        0 => base.to_path_buf(),
        n => crate::filelock::beside(base, &format!(".server-{n}")),
    }
}

fn own(journal: &Path) -> std::io::Result<Option<FileLock>> {
    crate::filelock::try_exclusive(&crate::filelock::beside(journal, ".owner"))
}

/// A journal one server owns for as long as this store lives, so that no other
/// server restores or runs its entries.
///
/// The first server takes `base`; each further concurrent one takes
/// `base.server-N`. Entries left in a higher-numbered journal that no live server
/// owns are moved into the claimed one, so an entry only ever moves down.
///
/// ```
/// use nanna::scheduler::{ClaimedQueueStore, QueueStore, QueuedTask};
/// use std::path::PathBuf;
///
/// let dir = tempfile::tempdir().unwrap();
/// let base = dir.path().join("queue.jsonl");
/// let first = ClaimedQueueStore::claim(&base).unwrap();
/// first.insert(&QueuedTask::new("t", PathBuf::from("/r"), "HEAD", "m", 1)).unwrap();
/// let second = ClaimedQueueStore::claim(&base).unwrap();
/// assert_ne!(first.path(), second.path());
/// assert!(second.load().unwrap().is_empty());
/// ```
#[derive(Debug)]
pub struct ClaimedQueueStore {
    store: JsonlQueueStore,
    server: usize,
    _owner: FileLock,
}

impl ClaimedQueueStore {
    /// Claim the first journal of `base` that no live server owns.
    pub fn claim(base: &Path) -> Result<Self, QueueStoreError> {
        for server in 0..MAX_SERVERS {
            let path = journal(base, server);
            if let Some(owner) = own(&path)? {
                let store = JsonlQueueStore::open(&path)?;
                let claimed = Self {
                    store,
                    server,
                    _owner: owner,
                };
                claimed.adopt(base);
                return Ok(claimed);
            }
        }
        Err(QueueStoreError::Rejected(format!(
            "{MAX_SERVERS} servers already share {}",
            base.display()
        )))
    }

    /// Which of the servers sharing `base` this is: 0 for the one that owns `base` itself,
    /// else the `N` of its `base.server-N`.
    ///
    /// ```
    /// use nanna::scheduler::ClaimedQueueStore;
    ///
    /// let dir = tempfile::tempdir().unwrap();
    /// let base = dir.path().join("queue.jsonl");
    /// let first = ClaimedQueueStore::claim(&base).unwrap();
    /// let second = ClaimedQueueStore::claim(&base).unwrap();
    /// assert_eq!((first.server(), second.server()), (0, 1));
    /// ```
    pub fn server(&self) -> usize {
        self.server
    }

    /// The journal this store owns.
    pub fn path(&self) -> &Path {
        self.store.path()
    }

    fn adopt(&self, base: &Path) {
        let others = (self.server + 1..MAX_SERVERS)
            .map(|server| journal(base, server))
            .filter(|path| path.exists());
        for path in others {
            if let Err(e) = self.adopt_one(&path) {
                tracing::error!(journal = %path.display(), error = %e, "Could not adopt the entries of an unowned journal");
            }
        }
    }

    fn adopt_one(&self, path: &Path) -> Result<(), QueueStoreError> {
        let Some(_owner) = own(path)? else {
            return Ok(());
        };
        let other = JsonlQueueStore::open(path)?;
        for task in other.load()? {
            self.store.insert(&task)?;
            other.remove(&task.id)?;
        }
        Ok(())
    }
}

/// The entries in every `base.server-N` journal, for a caller that must know what any server
/// sharing `base` has queued. Nothing is rewritten or claimed. Journals are read from the
/// highest number down, the opposite of the way adoption moves entries, so reading `base`
/// afterwards cannot miss an entry that moves meanwhile. A journal that does not parse is
/// logged and skipped, as adoption leaves it unrun.
///
/// ```
/// use nanna::scheduler::{queued_by_other_servers, ClaimedQueueStore, QueueStore, QueuedTask};
/// use std::path::PathBuf;
///
/// let dir = tempfile::tempdir().unwrap();
/// let base = dir.path().join("queue.jsonl");
/// let _first = ClaimedQueueStore::claim(&base).unwrap();
/// let second = ClaimedQueueStore::claim(&base).unwrap();
/// let task = QueuedTask::new("t", PathBuf::from("/r"), "HEAD", "m", 1);
/// second.insert(&task).unwrap();
/// assert_eq!(queued_by_other_servers(&base).unwrap(), vec![task]);
/// ```
pub fn queued_by_other_servers(base: &Path) -> Result<Vec<QueuedTask>, QueueStoreError> {
    let mut found = Vec::new();
    for server in (1..MAX_SERVERS).rev() {
        let path = journal(base, server);
        if !path.exists() {
            continue;
        }
        let _lock = crate::filelock::exclusive(&path)?;
        match JsonlQueueStore::open(&path)?.replay() {
            Ok(entries) => found.extend(entries),
            Err(QueueStoreError::Serde(error)) => {
                tracing::error!(journal = %path.display(), %error, "Skipped an unreadable journal");
            }
            Err(other) => return Err(other),
        }
    }
    Ok(found)
}

impl QueueStore for ClaimedQueueStore {
    fn load(&self) -> Result<Vec<QueuedTask>, QueueStoreError> {
        self.store.load()
    }

    fn insert(&self, task: &QueuedTask) -> Result<(), QueueStoreError> {
        self.store.insert(task)
    }

    fn remove(&self, id: &TaskId) -> Result<(), QueueStoreError> {
        self.store.remove(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_journal_is_free_at_once_even_while_a_child_still_has_its_lock_handle() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("queue.jsonl");
        let first = ClaimedQueueStore::claim(&base).unwrap();
        let left = task("left");
        first.insert(&left).unwrap();
        let inherited = first._owner.handle_for_a_child();
        drop(first);
        let next = ClaimedQueueStore::claim(&base).unwrap();
        assert_eq!(next.server(), 0);
        assert_eq!(next.load().unwrap(), vec![left]);
        drop(inherited);
    }

    #[test]
    fn concurrent_servers_never_restore_each_others_entries() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("queue.jsonl");
        let first = ClaimedQueueStore::claim(&base).unwrap();
        let mine = task("first");
        first.insert(&mine).unwrap();
        let second = ClaimedQueueStore::claim(&base).unwrap();
        assert_eq!(first.path(), base);
        assert_eq!(second.path(), dir.path().join("queue.jsonl.server-1"));
        assert!(second.load().unwrap().is_empty());
        second.insert(&task("second")).unwrap();
        assert_eq!(first.load().unwrap(), vec![mine]);
    }

    fn claim_once_released(base: &Path, entries: usize) -> ClaimedQueueStore {
        let started = std::time::Instant::now();
        let mut claimed = ClaimedQueueStore::claim(base).unwrap();
        while claimed.path() != base || claimed.load().unwrap().len() != entries {
            assert!(started.elapsed() < std::time::Duration::from_secs(10));
            drop(claimed);
            std::thread::sleep(std::time::Duration::from_millis(10));
            claimed = ClaimedQueueStore::claim(base).unwrap();
        }
        claimed
    }

    #[test]
    fn a_dead_servers_entries_are_moved_to_the_next_one_once() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("queue.jsonl");
        let first = ClaimedQueueStore::claim(&base).unwrap();
        let second = ClaimedQueueStore::claim(&base).unwrap();
        let (a, b) = (task("a"), task("b"));
        first.insert(&a).unwrap();
        second.insert(&b).unwrap();
        drop((first, second));
        let next = claim_once_released(&base, 2);
        let loaded = next.load().unwrap();
        assert_eq!(loaded.len(), 2);
        assert!(loaded.contains(&a) && loaded.contains(&b));
        let after = ClaimedQueueStore::claim(&base).unwrap();
        assert!(after.load().unwrap().is_empty());
        next.remove(&a.id).unwrap();
        assert_eq!(next.load().unwrap(), vec![b]);
    }

    #[test]
    fn an_entry_never_moves_up_to_a_higher_numbered_journal() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("queue.jsonl");
        let first = ClaimedQueueStore::claim(&base).unwrap();
        let second = ClaimedQueueStore::claim(&base).unwrap();
        let left = task("left behind");
        first.insert(&left).unwrap();
        drop(first);
        second.adopt(&base);
        assert!(second.load().unwrap().is_empty());
        let next = claim_once_released(&base, 1);
        assert_eq!(next.load().unwrap(), vec![left]);
    }

    #[test]
    fn an_unreadable_orphan_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let orphan = dir.path().join("queue.jsonl.server-3");
        std::fs::write(&orphan, "{not json}\n").unwrap();
        let claimed = ClaimedQueueStore::claim(&dir.path().join("queue.jsonl")).unwrap();
        assert!(claimed.load().unwrap().is_empty());
        assert_eq!(std::fs::read_to_string(&orphan).unwrap(), "{not json}\n");
    }

    #[test]
    fn a_claim_reports_the_server_number_it_took() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("queue.jsonl");
        let held: Vec<ClaimedQueueStore> = (0..3)
            .map(|_| ClaimedQueueStore::claim(&base).unwrap())
            .collect();
        let servers: Vec<usize> = held.iter().map(ClaimedQueueStore::server).collect();
        assert_eq!(servers, vec![0, 1, 2]);
    }

    #[test]
    fn other_servers_entries_are_read_without_rewriting_their_journals() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("queue.jsonl");
        JsonlQueueStore::open(&base)
            .unwrap()
            .insert(&task("base"))
            .unwrap();
        let (one, two) = (task("one"), task("two"));
        for (name, entry) in [
            ("queue.jsonl.server-1", &one),
            ("queue.jsonl.server-2", &two),
        ] {
            let store = JsonlQueueStore::open(&dir.path().join(name)).unwrap();
            store.insert(entry).unwrap();
            store.insert(entry).unwrap();
        }
        std::fs::write(dir.path().join("queue.jsonl.server-3"), "{not json}\n").unwrap();
        let found = queued_by_other_servers(&base).unwrap();
        assert_eq!(found, vec![two, one]);
        let raw = fs::read_to_string(dir.path().join("queue.jsonl.server-1")).unwrap();
        assert_eq!(raw.lines().count(), 2);
    }

    #[test]
    fn a_journal_that_cannot_be_read_is_an_error_not_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("queue.jsonl");
        std::fs::create_dir(dir.path().join("queue.jsonl.server-1")).unwrap();
        let refused = queued_by_other_servers(&base).unwrap_err();
        assert!(matches!(refused, QueueStoreError::Io(_)));
        std::fs::remove_dir(dir.path().join("queue.jsonl.server-1")).unwrap();
        std::fs::write(dir.path().join("queue.jsonl.server-1"), [0xff, b'\n']).unwrap();
        let refused = queued_by_other_servers(&base).unwrap_err();
        assert!(matches!(refused, QueueStoreError::Io(_)));
    }

    #[test]
    fn a_full_state_directory_refuses_one_more_server() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("queue.jsonl");
        let held: Vec<ClaimedQueueStore> = (0..MAX_SERVERS)
            .map(|_| ClaimedQueueStore::claim(&base).unwrap())
            .collect();
        assert!(matches!(
            ClaimedQueueStore::claim(&base),
            Err(QueueStoreError::Rejected(_))
        ));
        drop(held);
    }

    fn task(desc: &str) -> QueuedTask {
        QueuedTask::new(desc, PathBuf::from("/r"), "HEAD", "m", 1)
    }

    #[test]
    fn in_memory_insert_replaces_same_id() {
        let store = InMemoryQueueStore::default();
        let mut t = task("a");
        store.insert(&t).unwrap();
        t.description = "b".to_string();
        store.insert(&t).unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].description, "b");
        store.remove(&TaskId("unknown".to_string())).unwrap();
        assert_eq!(store.load().unwrap().len(), 1);
    }

    #[test]
    fn jsonl_round_trip_replays_and_compacts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("queue.jsonl");
        let store = JsonlQueueStore::open(&path).unwrap();
        assert_eq!(store.path(), path.as_path());
        let a = task("a");
        let b = task("b");
        store.insert(&a).unwrap();
        store.insert(&b).unwrap();
        store.remove(&a.id).unwrap();
        let mut updated = b.clone();
        updated.description = "b2".to_string();
        store.insert(&updated).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 4);

        let loaded = JsonlQueueStore::open(&path).unwrap().load().unwrap();
        assert_eq!(loaded, vec![updated.clone()]);
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 1);
        assert_eq!(store.load().unwrap(), vec![updated]);
    }

    #[test]
    fn jsonl_skips_blank_lines_and_rejects_garbage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.jsonl");
        fs::write(&path, "\n\n").unwrap();
        let store = JsonlQueueStore::open(&path).unwrap();
        assert!(store.load().unwrap().is_empty());
        fs::write(&path, "{not json}\n").unwrap();
        let err = store.load().unwrap_err();
        assert!(matches!(err, QueueStoreError::Serde(_)));
        assert!(err.to_string().contains("not valid JSON"));
    }

    #[test]
    fn default_queue_path_reads_environment() {
        let resolved = default_queue_path();
        let expected = queue_path_from(std::env::var_os(QUEUE_PATH_ENV), std::env::var_os("HOME"));
        assert_eq!(resolved, expected);
    }

    #[test]
    fn jsonl_reports_io_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.jsonl");
        let store = JsonlQueueStore::open(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert!(matches!(store.load().unwrap_err(), QueueStoreError::Io(_)));
        assert!(matches!(
            store.insert(&task("a")).unwrap_err(),
            QueueStoreError::Io(_)
        ));
        let blocker = dir.path().join("blocker");
        fs::write(&blocker, "").unwrap();
        let err = JsonlQueueStore::open(&blocker.join("x")).unwrap_err();
        assert!(err.to_string().contains("I/O error"));
        assert_eq!(
            QueueStoreError::Rejected("nope".to_string()).to_string(),
            "queue store rejected the operation: nope"
        );
    }
}
