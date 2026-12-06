//! A daemon keeps its remote session across restarts (protocol.md 12.6, #6282).
//!
//! A headless daemon (`amp-harness serve`) restarts: an image update, a crash, a node drain. The
//! people watching it must find it again with the same session id and the same history, so it
//! keeps three files in its state directory (`$XDG_STATE_HOME/amp-harness`, on the container's
//! volume), each 0600 and written atomically and durably (temp file, fsync, rename, fsync the
//! directory):
//!
//! - [`DAEMON_FILE`] (`remote-daemon.json`): `{origin, project_id, session_id, harness_id,
//!   chat_session, accepted_through, seq_ceiling}` ([`DaemonRecord`]), never a token.
//!   `seq_ceiling` is the highest event seq any process of this daemon may sign (#6304): before
//!   signing past it, the daemon raises it by a block of [`SEQ_BLOCK`] and writes the record
//!   first, so every seq a browser applied is `<= seq_ceiling` on disk. `accepted_through` may lag.
//!   A record without `seq_ceiling` (from before #6304) is not resumed.
//! - [`SEQ_FILE`] (`remote-daemon-seq.json`): `{session_id, last_seq: {device_id: seq}}` (#6303),
//!   written at 5.6 step 11 before the command is acted on, so a command the old process accepted
//!   is `seq_not_increasing` in the new one. A file for another session counts as none.
//! - [`HANDLED_FILE`] (`remote-daemon-handled.json`): the AMP device requests (7.8.5) handled in
//!   the last 24 h, so a restart doesn't handle one again (#6276 follow-up).
//!
//! On start, with a record for the same origin, project and harness, the link refreshes the
//! session's token instead of registering, and continues its event seqs at
//! [`next_seq_after`]`(accepted_through, seq_ceiling)`. When the session is gone it drops the
//! record ([`DaemonStore::drop_session`]) and registers a new one.

use std::{
    collections::HashMap,
    fs::OpenOptions,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
    },
};

use serde::{Deserialize, Serialize};

use super::relay::now_ms;

/// The session record.
pub const DAEMON_FILE: &str = "remote-daemon.json";
/// The per-device `last_seq` of the session's commands.
pub const SEQ_FILE: &str = "remote-daemon-seq.json";
/// The AMP device requests handled lately.
pub const HANDLED_FILE: &str = "remote-daemon-handled.json";
/// Event seqs are reserved in blocks of this many (#6304).
pub const SEQ_BLOCK: i64 = 1000;
/// `accepted_through` is written at most this often (it may lag; `seq_ceiling` never does).
const ACCEPTED_SAVE_EVERY_MS: i64 = 2_000;

/// `remote-daemon.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonRecord {
    /// The AMP origin (`api_base`) the session lives on.
    pub origin: String,
    pub project_id: i64,
    pub session_id: String,
    pub harness_id: String,
    /// The local chat session file the daemon writes (and reopens after a restart).
    #[serde(default)]
    pub chat_session: Option<String>,
    /// The last event seq the relay accepted (may lag a few seconds).
    #[serde(default)]
    pub accepted_through: i64,
    /// The highest event seq this daemon may sign. `None`: a record from before #6304, which is
    /// not resumed.
    #[serde(default)]
    pub seq_ceiling: Option<i64>,
    /// When the relay started the session (the `hello`'s `started_at_ms` after a resume).
    #[serde(default)]
    pub started_at_ms: Option<i64>,
}

impl DaemonRecord {
    /// Whether this record is a session to resume for this AMP origin, project and harness key.
    pub fn resumable(&self, origin: &str, project_id: Option<i64>, harness_id: &str) -> bool {
        self.seq_ceiling.is_some()
            && self.origin == origin
            && Some(self.project_id) == project_id
            && self.harness_id == harness_id
            && !self.session_id.is_empty()
    }
}

/// The next event seq after a restart (12.6): `accepted_through + 1` when the relay knows it,
/// else `seq_ceiling + 1`, above every seq a browser can have applied.
pub fn next_seq_after(accepted_through: Option<i64>, seq_ceiling: i64) -> i64 {
    match accepted_through {
        Some(n) if n >= 0 => n + 1,
        _ => seq_ceiling.max(0) + 1,
    }
}

/// The ceiling to reserve so seqs up to `highest` may be signed: `highest + SEQ_BLOCK - 1`.
pub fn ceiling_for(highest: i64) -> i64 {
    highest + SEQ_BLOCK - 1
}

#[derive(Debug, Serialize, Deserialize)]
struct SeqFile {
    session_id: String,
    #[serde(default)]
    last_seq: HashMap<String, i64>,
}

/// Writes `bytes` to `path` atomically and durably: a 0600 temp file next to it, fsync, rename,
/// fsync the directory.
///
/// The directory fsync is best-effort. The rename is what makes the update atomic; the directory
/// fsync only makes the rename itself survive a power cut. Some filesystems (FUSE, virtiofs, 9p,
/// grpcfuse bind mounts under Docker Desktop, some NFS) refuse it with EINVAL/ENOTSUP, and failing
/// there would stop the daemon reserving seqs and saving last_seq for good. So once the rename has
/// succeeded, a failed directory open or fsync is logged (warn the first time, debug after) and
/// the write counts as done, as SQLite does. Errors from the temp write, its fsync and the rename
/// still propagate, and only those leave the temp file to be removed.
pub fn write_durable(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_durable_with(path, bytes, sync_dir)
}

/// fsyncs `dir` so a rename inside it is durable. A no-op off unix.
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Whether a directory fsync failure has been logged at warn yet in this process.
static DIR_SYNC_WARNED: AtomicBool = AtomicBool::new(false);

/// Makes every [`write_durable`] temp file name in this process unique (#6335).
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The temp file a write of `name` in `dir` goes through: `.{name}.{pid}.{n}.tmp`, unique per
/// call, so two writes of the same file never share (and truncate) one temp file.
fn temp_path(dir: &Path, name: &str) -> PathBuf {
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".{name}.{}.{n}.tmp", std::process::id()))
}

/// [`write_durable`] with the directory-sync step injected, so tests can make it fail.
fn write_durable_with(
    path: &Path,
    bytes: &[u8],
    sync_dir: impl FnOnce(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("record");
    let tmp = temp_path(dir, name);
    let mut o = OpenOptions::new();
    o.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        o.mode(0o600);
    }
    let replaced = (|| {
        let mut f = o.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = replaced {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = sync_dir(dir) {
        if DIR_SYNC_WARNED.swap(true, Ordering::Relaxed) {
            tracing::debug!(error = %e, dir = %dir.display(), "remote: directory fsync failed after a durable write; continuing");
        } else {
            tracing::warn!(error = %e, dir = %dir.display(), "remote: this filesystem refused a directory fsync; daemon state is still written atomically but a rename may not survive a power cut (logged once)");
        }
    }
    Ok(())
}

fn remove(path: &Path) {
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(error = %e, path = %path.display(), "remote: could not remove a daemon file");
    }
}

/// Where a daemon keeps its session state: the harness state directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonStore {
    dir: PathBuf,
}

impl DaemonStore {
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: state_dir.into(),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn record_path(&self) -> PathBuf {
        self.dir.join(DAEMON_FILE)
    }

    pub fn seq_path(&self) -> PathBuf {
        self.dir.join(SEQ_FILE)
    }

    pub fn handled_path(&self) -> PathBuf {
        self.dir.join(HANDLED_FILE)
    }

    /// The session record; `None` when there is none or it can't be read.
    pub fn load(&self) -> Option<DaemonRecord> {
        let bytes = std::fs::read(self.record_path()).ok()?;
        match serde_json::from_slice(&bytes) {
            Ok(r) => Some(r),
            Err(e) => {
                tracing::warn!(error = %e, "remote: the daemon session record is unreadable");
                None
            }
        }
    }

    pub fn save(&self, record: &DaemonRecord) -> Result<(), String> {
        let bytes = serde_json::to_vec(record).map_err(|e| e.to_string())?;
        write_durable(&self.record_path(), &bytes)
            .map_err(|e| format!("write {}: {e}", self.record_path().display()))
    }

    /// The session is over (or not to be resumed): its record and its command state go.
    pub fn drop_session(&self) {
        remove(&self.record_path());
        remove(&self.seq_path());
    }

    /// The per-device `last_seq` of `session_id`'s commands; empty when the file is another
    /// session's, missing or unreadable (every device starts at 0).
    pub fn load_last_seq(&self, session_id: &str) -> HashMap<String, i64> {
        std::fs::read(self.seq_path())
            .ok()
            .and_then(|b| serde_json::from_slice::<SeqFile>(&b).ok())
            .filter(|f| f.session_id == session_id)
            .map(|f| f.last_seq)
            .unwrap_or_default()
    }

    /// Writes the per-device `last_seq` durably (5.6 step 11, before the command is acted on).
    pub fn save_last_seq(
        &self,
        session_id: &str,
        last_seq: &HashMap<String, i64>,
    ) -> Result<(), String> {
        let file = SeqFile {
            session_id: session_id.to_owned(),
            last_seq: last_seq.clone(),
        };
        let bytes = serde_json::to_vec(&file).map_err(|e| e.to_string())?;
        write_durable(&self.seq_path(), &bytes)
            .map_err(|e| format!("write {}: {e}", self.seq_path().display()))
    }

    /// The AMP device requests handled within `keep_ms` of `now`.
    pub fn load_handled(&self, now: i64, keep_ms: i64) -> HashMap<String, i64> {
        let mut map: HashMap<String, i64> = std::fs::read(self.handled_path())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        map.retain(|_, at| now - *at < keep_ms);
        map
    }

    pub fn save_handled(&self, handled: &HashMap<String, i64>) -> Result<(), String> {
        let bytes = serde_json::to_vec(handled).map_err(|e| e.to_string())?;
        write_durable(&self.handled_path(), &bytes)
            .map_err(|e| format!("write {}: {e}", self.handled_path().display()))
    }
}

/// The live record of the session a daemon runs: what the link and its poster update.
///
/// Every write of the record holds `write` across taking the snapshot and writing it (#6335), so
/// writes land in the order their snapshots were taken and the last one on disk is the newest.
/// Without it, a snapshot taken before a [`reserve`](Self::reserve) could be written after it and
/// lower `seq_ceiling` on disk below seqs already signed. Lock order: `write`, then `record`.
#[derive(Debug)]
pub struct DaemonSession {
    store: DaemonStore,
    record: Mutex<DaemonRecord>,
    write: Mutex<()>,
    saved_at_ms: AtomicI64,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl DaemonSession {
    pub fn new(store: DaemonStore, record: DaemonRecord) -> Self {
        Self {
            store,
            record: Mutex::new(record),
            write: Mutex::new(()),
            saved_at_ms: AtomicI64::new(0),
        }
    }

    pub fn store(&self) -> &DaemonStore {
        &self.store
    }

    pub fn record(&self) -> DaemonRecord {
        lock(&self.record).clone()
    }

    pub fn session_id(&self) -> String {
        lock(&self.record).session_id.clone()
    }

    pub fn seq_ceiling(&self) -> i64 {
        lock(&self.record).seq_ceiling.unwrap_or(0)
    }

    /// Writes the record now.
    pub fn save(&self) -> Result<(), String> {
        let _w = lock(&self.write);
        self.save_locked()
    }

    /// Snapshots the record and writes it; the caller holds `write`.
    fn save_locked(&self) -> Result<(), String> {
        let r = self.record();
        self.store.save(&r)?;
        self.saved_at_ms.store(now_ms(), Ordering::Relaxed);
        Ok(())
    }

    /// Raises `seq_ceiling` to `ceiling` and writes the record durably before any event above
    /// the old ceiling is signed (#6304). On a failed write the old ceiling stays. The whole
    /// raise-write-restore runs under `write`, so no other write sees the raised ceiling of a
    /// reserve that then fails, and none can land after it with an older one.
    pub fn reserve(&self, ceiling: i64) -> Result<(), String> {
        let _w = lock(&self.write);
        let old = {
            let mut r = lock(&self.record);
            let old = r.seq_ceiling;
            if old.is_some_and(|c| c >= ceiling) {
                return Ok(());
            }
            r.seq_ceiling = Some(ceiling);
            old
        };
        let result = self.save_locked();
        if result.is_err() {
            lock(&self.record).seq_ceiling = old;
        }
        result
    }

    /// The relay accepted events through `seq`: written within a few seconds (it may lag).
    pub fn accepted(&self, seq: i64) {
        {
            let mut r = lock(&self.record);
            if seq <= r.accepted_through {
                return;
            }
            r.accepted_through = seq;
        }
        if now_ms() - self.saved_at_ms.load(Ordering::Relaxed) >= ACCEPTED_SAVE_EVERY_MS
            && let Err(e) = self.save()
        {
            tracing::warn!(error = %e, "remote: the daemon session record was not written");
        }
    }

    /// The chat session file the daemon writes now.
    pub fn set_chat_session(&self, path: Option<&Path>) {
        lock(&self.record).chat_session = path.map(|p| p.to_string_lossy().into_owned());
    }

    /// Writes the per-device `last_seq` of this session's commands (5.6 step 11).
    pub fn save_last_seq(&self, last_seq: &HashMap<String, i64>) -> Result<(), String> {
        self.store.save_last_seq(&self.session_id(), last_seq)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "amp-daemon-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn record() -> DaemonRecord {
        DaemonRecord {
            origin: "https://amp.example".into(),
            project_id: 2,
            session_id: "rs_abc".into(),
            harness_id: "h1".into(),
            chat_session: Some("/state/sessions/manager/x.jsonl".into()),
            accepted_through: 0,
            seq_ceiling: Some(0),
            started_at_ms: Some(1),
        }
    }

    #[test]
    fn next_seq_follows_the_relay_or_jumps_past_the_ceiling() {
        assert_eq!(next_seq_after(Some(0), 1000), 1);
        assert_eq!(next_seq_after(Some(41), 1000), 42);
        // null: the holder forgot; above anything a browser applied.
        assert_eq!(next_seq_after(None, 1000), 1001);
        assert_eq!(next_seq_after(None, 0), 1);
        // A relay ahead of the ceiling (not conforming) still continues after it.
        assert_eq!(next_seq_after(Some(5000), 1000), 5001);
        assert_eq!(ceiling_for(1), 1000);
        assert_eq!(ceiling_for(1001), 2000);
    }

    #[test]
    fn the_record_round_trips_and_an_old_one_is_not_resumed() {
        let d = dir("record");
        let store = DaemonStore::new(&d);
        assert_eq!(store.load(), None);
        store.save(&record()).unwrap();
        let back = store.load().unwrap();
        assert_eq!(back, record());
        assert!(back.resumable("https://amp.example", Some(2), "h1"));
        assert!(!back.resumable("https://other.example", Some(2), "h1"));
        assert!(!back.resumable("https://amp.example", Some(3), "h1"));
        assert!(!back.resumable("https://amp.example", Some(2), "h2"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(store.record_path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Written before #6304: no seq_ceiling, not resumed.
        std::fs::write(
            store.record_path(),
            r#"{"origin":"https://amp.example","project_id":2,"session_id":"rs_abc","harness_id":"h1"}"#,
        )
        .unwrap();
        assert!(
            !store
                .load()
                .unwrap()
                .resumable("https://amp.example", Some(2), "h1")
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn last_seq_belongs_to_its_session_and_goes_with_the_record() {
        let d = dir("seq");
        let store = DaemonStore::new(&d);
        store.save(&record()).unwrap();
        let mut m = HashMap::new();
        m.insert("dev1".to_owned(), 1_700_000_000_123);
        store.save_last_seq("rs_abc", &m).unwrap();
        assert_eq!(store.load_last_seq("rs_abc"), m);
        assert!(store.load_last_seq("rs_other").is_empty());
        store.drop_session();
        assert_eq!(store.load(), None);
        assert!(store.load_last_seq("rs_abc").is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_ceiling_is_on_disk_before_it_is_used_and_accepted_may_lag() {
        let d = dir("ceiling");
        let store = DaemonStore::new(&d);
        let s = DaemonSession::new(store.clone(), record());
        s.reserve(ceiling_for(1)).unwrap();
        assert_eq!(store.load().unwrap().seq_ceiling, Some(1000));
        // Lower or equal: nothing to do.
        s.reserve(10).unwrap();
        assert_eq!(s.seq_ceiling(), 1000);
        // Just saved: accepted_through waits for the next write.
        s.accepted(7);
        assert_eq!(s.record().accepted_through, 7);
        s.save().unwrap();
        assert_eq!(store.load().unwrap().accepted_through, 7);
        // A failed write keeps the old ceiling.
        let blocked = DaemonSession::new(
            DaemonStore::new(store.record_path().join("not-a-dir")),
            record(),
        );
        assert!(blocked.reserve(5000).is_err());
        assert_eq!(blocked.seq_ceiling(), 0);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_refused_directory_fsync_after_the_rename_still_counts_as_written() {
        let d = dir("dirsync");
        let path = d.join("record.json");
        write_durable(&path, b"old").unwrap();
        let refused = || std::io::Error::from_raw_os_error(22); // EINVAL, as FUSE/virtiofs answer
        write_durable_with(&path, b"new", |_| Err(refused())).unwrap();
        write_durable_with(&path, b"newer", |_| Err(refused())).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"newer");
        let left: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(left.is_empty(), "no temp file is left behind");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_failed_rename_still_fails_and_removes_the_temp_file() {
        let d = dir("renamefail");
        // A non-empty directory at the target makes the rename fail on every platform.
        let path = d.join("record.json");
        std::fs::create_dir_all(path.join("occupied")).unwrap();
        let mut synced = false;
        let err = write_durable_with(&path, b"x", |_| {
            synced = true;
            Ok(())
        });
        assert!(err.is_err());
        assert!(
            !synced,
            "the directory is not synced when the rename failed"
        );
        let left: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(left.is_empty(), "the temp file is removed");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn every_write_gets_its_own_temp_file() {
        let d = Path::new("/state");
        let a = temp_path(d, "remote-daemon.json");
        let b = temp_path(d, "remote-daemon.json");
        assert_ne!(a, b);
        let pid = std::process::id().to_string();
        for t in [&a, &b] {
            let name = t.file_name().unwrap().to_string_lossy().into_owned();
            assert!(
                name.starts_with(&format!(".remote-daemon.json.{pid}.")),
                "{name}"
            );
            assert!(name.ends_with(".tmp"), "{name}");
        }
    }

    #[test]
    fn concurrent_writes_of_one_file_all_succeed() {
        let d = dir("concurrent");
        let path = d.join("record.json");
        std::thread::scope(|s| {
            for i in 0..8 {
                let path = &path;
                s.spawn(move || {
                    for j in 0..50 {
                        write_durable(path, format!("{i}-{j}").as_bytes()).unwrap();
                    }
                });
            }
        });
        let left = std::fs::read_dir(&d)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(left, 0);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The poster raises the ceiling while the actor writes its shutdown record (#6335): the
    /// ceiling on disk never goes down, and it ends at the highest one reserved.
    #[test]
    fn a_shutdown_save_racing_a_ceiling_bump_never_lowers_the_ceiling_on_disk() {
        let d = dir("race");
        let store = DaemonStore::new(&d);
        let s = DaemonSession::new(store.clone(), record());
        s.save().unwrap();
        let done = AtomicBool::new(false);
        const BUMPS: i64 = 40;
        std::thread::scope(|scope| {
            // The poster: reserve after reserve; each one is on disk when it returns.
            scope.spawn(|| {
                // Stops the others even when an assert below fails.
                struct Done<'a>(&'a AtomicBool);
                impl Drop for Done<'_> {
                    fn drop(&mut self) {
                        self.0.store(true, Ordering::SeqCst);
                    }
                }
                let _done = Done(&done);
                for i in 1..=BUMPS {
                    let c = ceiling_for(i * SEQ_BLOCK + 1);
                    s.reserve(c).unwrap();
                    let on_disk = store.load().unwrap().seq_ceiling.unwrap();
                    assert!(on_disk >= c, "reserved {c}, but {on_disk} is on disk");
                }
            });
            // The actor (and accepted()): saves of whatever the record holds.
            for _ in 0..3 {
                scope.spawn(|| {
                    while !done.load(Ordering::SeqCst) {
                        s.save().unwrap();
                        // Paced, so the poster isn't starved of the (unfair) write lock.
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                });
            }
            // A watcher: the ceiling on disk only goes up.
            scope.spawn(|| {
                let mut seen = 0;
                while !done.load(Ordering::SeqCst) {
                    if let Some(c) = store.load().and_then(|r| r.seq_ceiling) {
                        assert!(
                            c >= seen,
                            "the ceiling on disk went from {seen} down to {c}"
                        );
                        seen = c;
                    }
                }
            });
        });
        // The final shutdown save.
        s.save().unwrap();
        assert_eq!(
            store.load().unwrap().seq_ceiling,
            Some(ceiling_for(BUMPS * SEQ_BLOCK + 1))
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn handled_requests_survive_and_expire() {
        let d = dir("handled");
        let store = DaemonStore::new(&d);
        let mut m = HashMap::new();
        m.insert("dr_old".to_owned(), 1_000);
        m.insert("dr_new".to_owned(), 90_000);
        store.save_handled(&m).unwrap();
        let back = store.load_handled(100_000, 50_000);
        assert!(back.contains_key("dr_new"));
        assert!(!back.contains_key("dr_old"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
