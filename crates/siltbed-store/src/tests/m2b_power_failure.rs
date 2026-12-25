//! Every state that can be left behind when a store is quarantined, restored, rolled back, opened,
//! or freshly initialized and the call is cut off, and every state that the next cut-off calls can
//! make of that (§3.11).
//!
//! The volume root is the parent directory of the data root (`data/`), so losing `data/`'s own
//! directory entry on power failure is also modeled. The file operations of each call are recorded
//! and replayed on the directory model. Synced changes survive power failure; unsynced changes may
//! survive or be lost in any subset. A killed process keeps all changes in place, while unsynced
//! ones remain vulnerable to a later power failure.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use siltbed_core::paths::SiltbedPaths;

use super::m2b_safety::{
    Home, count_events, make_real_hot_journal_pair, store_with_a_purge_in_its_wal,
};
use crate::backup::{
    FsOp, RestoreFault, reconcile_quarantine, restore_backup_with_fault, start_fs_recording,
    take_fs_recording, verify_backup_file,
};
use crate::{STORE_SCHEMA_VERSION, StoreError, TruthStore, create_backup, restore_backup};

/// How many calls may be cut off one after the other.
const CUT_OFFS: usize = 2;

/// Name of the Siltbed data root inside the modeled parent directory.
const DATA_DIR: &str = "data";

type Names = BTreeMap<String, Entry>;

/// What a name in a directory stands for: a place in [`Volume::dirs`] or [`Files`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Entry {
    Dir(usize),
    File(usize),
}

#[derive(Debug, Clone)]
enum Change {
    Put(String, Entry),
    Remove(String),
    Rename(String, String, Entry),
}

impl Change {
    fn apply(&self, names: &mut Names) {
        match self {
            Self::Put(name, entry) => {
                names.insert(name.clone(), *entry);
            }
            Self::Remove(name) => {
                names.remove(name);
            }
            Self::Rename(from, to, entry) => {
                names.remove(from);
                if matches!(entry, Entry::Dir(_)) {
                    // Unlike a file, a directory never has two names, even if the change that gave
                    // it the name `from` was lost.
                    names.retain(|_, other| other != entry);
                }
                names.insert(to.clone(), *entry);
            }
        }
    }

    fn referenced_dir(&self) -> Option<usize> {
        match self {
            Self::Put(_, Entry::Dir(id)) | Self::Rename(_, _, Entry::Dir(id)) => Some(*id),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Dir {
    synced: Names,
    pending: Vec<Change>,
}

impl Dir {
    fn now(&self) -> Names {
        let mut names = self.synced.clone();
        self.pending
            .iter()
            .for_each(|change| change.apply(&mut names));
        names
    }
}

/// The contents of all files there ever are, each with a label for what it is.
#[derive(Default)]
struct Files(Vec<(&'static str, Vec<u8>)>);

impl Files {
    fn add(&mut self, label: &'static str, bytes: Vec<u8>) -> usize {
        if let Some(id) = self.0.iter().position(|(existing_label, existing_bytes)| {
            *existing_label == label && *existing_bytes == bytes
        }) {
            return id;
        }
        self.0.push((label, bytes));
        self.0.len() - 1
    }

    fn label(&self, entry: Entry) -> &'static str {
        match entry {
            Entry::Dir(_) => "dir",
            Entry::File(file) => self.0[file].0,
        }
    }

    fn bytes(&self, file: usize) -> &[u8] {
        &self.0[file].1
    }
}

/// Parent directory of the data root (`dirs[0]`), plus every directory created beneath it.
#[derive(Debug, Clone)]
struct Volume {
    dirs: Vec<Dir>,
}

impl Volume {
    /// The directory at `path` relative to the volume root, if there is one.
    fn dir(&self, path: &Path) -> Option<usize> {
        path.components().try_fold(0, |dir, part| {
            match self.dirs[dir].now().get(part.as_os_str().to_str()?)? {
                Entry::Dir(id) => Some(*id),
                Entry::File(_) => None,
            }
        })
    }

    fn entry(&self, path: &Path) -> Option<Entry> {
        let names = self.dirs[self.dir(path.parent()?)?].now();
        names.get(path.file_name()?.to_str()?).copied()
    }

    fn change(&mut self, path: &Path, change: impl FnOnce(String) -> Change) {
        let dir = self.dir(path.parent().unwrap()).unwrap();
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        self.dirs[dir].pending.push(change(name));
    }

    /// Model SQLite committing into an already-created `store.db` inode (file data synced by
    /// `fullfsync=ON`, while the parent directory's entry sync state is unchanged).
    fn overwrite_file_in_place(&mut self, rel: &Path, new_file: usize) {
        let dir_id = self.dir(rel.parent().unwrap()).unwrap();
        let name = rel.file_name().unwrap().to_str().unwrap();
        let dir = &mut self.dirs[dir_id];
        if matches!(dir.synced.get(name), Some(Entry::File(_))) {
            dir.synced.insert(name.to_string(), Entry::File(new_file));
        }
        for change in &mut dir.pending {
            match change {
                Change::Put(n, entry) | Change::Rename(_, n, entry) if n == name => {
                    *entry = Entry::File(new_file);
                }
                _ => {}
            }
        }
    }

    /// Apply a relative `FsOp` to the volume. A newly created file receives `new_file`.
    fn replay_rel(&mut self, op: &RelFsOp, new_file: usize) {
        match op {
            RelFsOp::FsyncFile(path) => {
                if self.entry(path).is_none() {
                    let entry = Entry::File(new_file);
                    self.change(path, |name| Change::Put(name, entry));
                }
            }
            RelFsOp::FsyncDir(path) => {
                let dir = self.dir(path).unwrap();
                self.dirs[dir] = Dir {
                    synced: self.dirs[dir].now(),
                    pending: Vec::new(),
                };
            }
            RelFsOp::CreateDir(path) => {
                self.dirs.push(Dir::default());
                let entry = Entry::Dir(self.dirs.len() - 1);
                self.change(path, |name| Change::Put(name, entry));
            }
            RelFsOp::CreateFile(path) => {
                let entry = Entry::File(new_file);
                self.change(path, |name| Change::Put(name, entry));
            }
            RelFsOp::HardLink { from, to } => {
                let entry = self.entry(from).unwrap();
                self.change(to, |name| Change::Put(name, entry));
            }
            RelFsOp::Rename { from, to } => {
                assert_eq!(from.parent(), to.parent());
                let entry = self.entry(from).unwrap();
                let to_name = to.file_name().unwrap().to_str().unwrap().to_string();
                self.change(from, |name| Change::Rename(name, to_name, entry));
            }
            RelFsOp::RemoveFile(path) | RelFsOp::RemoveDir(path) => {
                assert!(self.entry(path).is_some(), "{path:?}");
                self.change(path, Change::Remove);
            }
        }
    }

    /// Replay a recorded `FsOp` against `volume_root`, ignoring `FsyncDir` above `volume_root`.
    fn replay(&mut self, op: &FsOp, volume_root: &Path, new_file: usize) {
        if let Some(rel) = RelFsOp::from_fs_op(op, volume_root) {
            self.replay_rel(&rel, new_file);
        }
    }

    /// Directories reachable from `dirs[0]` via any synced or pending entry. Dead directories
    /// outside this set can never become reachable again under any subset of pending changes.
    fn potentially_reachable_dirs(&self) -> Vec<usize> {
        let mut order = Vec::new();
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        visited.insert(0usize);
        queue.push_back(0usize);
        while let Some(id) = queue.pop_front() {
            order.push(id);
            let dir = &self.dirs[id];
            for entry in dir.synced.values() {
                if let Entry::Dir(child) = *entry
                    && visited.insert(child)
                {
                    queue.push_back(child);
                }
            }
            for change in &dir.pending {
                if let Some(child) = change.referenced_dir()
                    && visited.insert(child)
                {
                    queue.push_back(child);
                }
            }
        }
        order
    }

    /// Everything that may be left if the call is cut off now, by a kill or by a power failure.
    fn after_a_cut_off(&self) -> Vec<Self> {
        let mut volumes = self.after_a_power_failure();
        volumes.push(self.clone());
        volumes
    }

    fn after_a_power_failure(&self) -> Vec<Self> {
        let live_dirs = self.potentially_reachable_dirs();
        let mut volumes = vec![self.clone()];
        for dir in live_dirs {
            let Dir { synced, pending } = &self.dirs[dir];
            if pending.is_empty() {
                continue;
            }
            assert!(pending.len() < 8, "too much is not synced: {pending:?}");
            volumes = volumes
                .into_iter()
                .flat_map(|volume| {
                    (0..1u32 << pending.len()).map(move |kept| {
                        let mut names = synced.clone();
                        for (i, change) in pending.iter().enumerate() {
                            if kept & (1 << i) != 0 {
                                change.apply(&mut names);
                            }
                        }
                        let mut volume = volume.clone();
                        volume.dirs[dir] = Dir {
                            synced: names,
                            pending: Vec::new(),
                        };
                        volume
                    })
                })
                .collect();
        }
        // Clear pending changes on dead unreachable dirs too so power-failure states are clean.
        for volume in &mut volumes {
            for dir in &mut volume.dirs {
                if !dir.pending.is_empty() {
                    dir.synced = dir.now();
                    dir.pending.clear();
                }
            }
        }
        volumes
    }

    /// All directories reachable from the volume root via [`Volume::walk`].
    fn reachable_dirs(&self) -> Vec<(PathBuf, usize)> {
        let mut dirs = vec![(PathBuf::new(), 0)];
        self.walk(&mut |path, entry| {
            if let Entry::Dir(id) = entry {
                dirs.push((path.to_path_buf(), id));
            }
        });
        dirs
    }

    /// Call `visit` with the path of everything in this volume, directories first.
    fn walk(&self, visit: &mut impl FnMut(&Path, Entry)) {
        fn walk(volume: &Volume, dir: usize, at: &Path, visit: &mut impl FnMut(&Path, Entry)) {
            for (name, entry) in volume.dirs[dir].now() {
                visit(&at.join(&name), entry);
                if let Entry::Dir(child) = entry {
                    walk(volume, child, &at.join(&name), visit);
                }
            }
        }
        walk(self, 0, Path::new(""), visit);
    }

    /// Two volumes with the same description have the same files in the same places. Random parts
    /// of names are left out.
    fn describe(&self, files: &Files) -> Vec<String> {
        let mut lines = Vec::new();
        self.walk(&mut |path, entry| {
            let path = without_ids(path.to_str().unwrap());
            lines.push(format!("{path}: {}", files.label(entry)));
        });
        lines.sort();
        lines
    }

    /// Exact on-disk tree (preserving exact names and file identities, ignoring pending state),
    /// used to cache deterministic `Action::run` traces across states that only differ in `pending`.
    fn on_disk_key(&self) -> Vec<(PathBuf, Option<usize>)> {
        let mut entries = Vec::new();
        self.walk(&mut |path, entry| {
            let file_id = match entry {
                Entry::Dir(_) => None,
                Entry::File(id) => Some(id),
            };
            entries.push((path.to_path_buf(), file_id));
        });
        entries
    }

    /// Like `describe`, for what is on the disk and for each change that is not yet synced,
    /// using canonical directory indices so dead/unreachable directories do not prevent dedup.
    fn describe_with_pending(&self, files: &Files) -> Vec<String> {
        let mut lines = self.describe(files);
        let live = self.potentially_reachable_dirs();
        let canonical: HashMap<usize, usize> = live
            .iter()
            .enumerate()
            .map(|(canon, &dir)| (dir, canon))
            .collect();
        for &dir in &live {
            let canon = canonical[&dir];
            for change in &self.dirs[dir].pending {
                let text = match change {
                    Change::Put(name, entry) => format!("put {name}: {}", files.label(*entry)),
                    Change::Remove(name) => format!("remove {name}"),
                    Change::Rename(from, to, _) => format!("rename {from} to {to}"),
                };
                lines.push(format!("not synced in {canon}: {}", without_ids(&text)));
            }
        }
        lines
    }

    fn write_to(&self, volume_root: &Path, files: &Files) {
        let mut written = BTreeMap::new();
        self.walk(&mut |path, entry| {
            let path = volume_root.join(path);
            match entry {
                Entry::Dir(_) => fs::create_dir(path).unwrap(),
                Entry::File(file) => {
                    if let Some(first) = written.get(&file) {
                        fs::hard_link(first, path).unwrap();
                    } else {
                        fs::write(&path, &files.0[file].1).unwrap();
                        written.insert(file, path);
                    }
                }
            }
        });
    }

    fn read_from(volume_root: &Path, files: &mut Files) -> Self {
        let mut volume = Self { dirs: Vec::new() };
        let mut known = BTreeMap::new();
        volume.read_dir(volume_root, Path::new(""), files, &mut known);
        volume
    }

    fn read_dir(
        &mut self,
        dir: &Path,
        rel_dir: &Path,
        files: &mut Files,
        known: &mut BTreeMap<u64, usize>,
    ) -> usize {
        let id = self.dirs.len();
        self.dirs.push(Dir::default());
        let mut paths: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        // Put files inside `data/` before subdirectories so the live store files claim their labels.
        paths.sort_by_key(|path| (path.is_dir(), path.clone()));
        let is_data_root = rel_dir == Path::new(DATA_DIR);
        for path in paths {
            let name = path.file_name().unwrap().to_str().unwrap().to_string();
            let entry = if path.is_dir() {
                Entry::Dir(self.read_dir(&path, &rel_dir.join(&name), files, known))
            } else {
                let label = match name.as_str() {
                    "store.db" if is_data_root => MAIN,
                    "store.db-wal" if is_data_root => WAL,
                    "store.db-shm" if is_data_root => "old shm",
                    "store.db-journal" if is_data_root => JOURNAL,
                    _ => "other",
                };
                let inode = fs::metadata(&path).unwrap().ino();
                Entry::File(
                    *known
                        .entry(inode)
                        .or_insert_with(|| files.add(label, fs::read(&path).unwrap())),
                )
            };
            self.dirs[id].synced.insert(name, entry);
        }
        id
    }
}

/// Volume-relative equivalent of [`FsOp`] so recorded traces can be replayed across states with
/// identical on-disk trees.
#[derive(Debug, Clone)]
enum RelFsOp {
    FsyncFile(PathBuf),
    FsyncDir(PathBuf),
    CreateDir(PathBuf),
    CreateFile(PathBuf),
    HardLink { from: PathBuf, to: PathBuf },
    Rename { from: PathBuf, to: PathBuf },
    RemoveFile(PathBuf),
    RemoveDir(PathBuf),
}

impl RelFsOp {
    fn from_fs_op(op: &FsOp, volume_root: &Path) -> Option<Self> {
        let inside = |p: &Path| p.strip_prefix(volume_root).unwrap().to_path_buf();
        Some(match op {
            FsOp::FsyncFile(p) => Self::FsyncFile(inside(p)),
            FsOp::FsyncDir(p) => {
                // `ensure_private_dir` may also fsync the grandparent above our modeled parent dir.
                let rel = p.strip_prefix(volume_root).ok()?.to_path_buf();
                Self::FsyncDir(rel)
            }
            FsOp::CreateDir(p) => Self::CreateDir(inside(p)),
            FsOp::CreateFile(p) => Self::CreateFile(inside(p)),
            FsOp::HardLink { from, to } => Self::HardLink {
                from: inside(from),
                to: inside(to),
            },
            FsOp::Rename { from, to } => Self::Rename {
                from: inside(from),
                to: inside(to),
            },
            FsOp::RemoveFile(p) => Self::RemoveFile(inside(p)),
            FsOp::RemoveDir(p) => Self::RemoveDir(inside(p)),
        })
    }
}

fn without_ids(text: &str) -> String {
    let is_hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    text.split_inclusive(['-', '.', '/', ':', ' '])
        .map(|part| {
            let id = part.trim_end_matches(['-', '.', '/', ':', ' ']);
            if id.len() == 32 && id.bytes().all(is_hex) {
                part.replace(id, "*")
            } else {
                part.to_string()
            }
        })
        .collect()
}

/// File content labels.
const MAIN: &str = "old main";
const WAL: &str = "old wal";
const JOURNAL: &str = "old journal";
const RESTORED: &str = "restored";
const FRESH_EMPTY: &str = "fresh empty";
const FRESH_COMMITTED: &str = "fresh committed";

struct Backup {
    _home: Home,
    store_id: String,
    path: PathBuf,
}

/// The backup of a store that has nothing to do with the old one, so that nobody can mistake one
/// for the other.
fn backup_of_another_store() -> Backup {
    let mut home = Home::new();
    home.say("other-1", "from the backup");
    home.say("other-2", "from the backup as well");
    let store_id = home.truth.store_id().unwrap();
    let path = home.back_up(1_500).path;
    Backup {
        _home: home,
        store_id,
        path,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Action {
    Reconcile,
    Quarantine,
    Restore,
    RestoreFails,
    Open,
    Init,
}

enum ActionOutcome {
    /// All on-disk filesystem changes were captured in `ops`.
    Recorded,
    /// `Open` opened an existing database; SQLite itself may checkpoint WAL into `store.db` and
    /// unlink `-wal`/`-shm` on close outside `FsOp` tracing.
    OpenedExisting,
    /// `Init` (or `Open` on a blank/empty root) created a brand-new committed database.
    CreatedFresh { bytes: Vec<u8> },
}

impl Action {
    const ALL: [Self; 6] = [
        Self::Reconcile,
        Self::Quarantine,
        Self::Restore,
        Self::RestoreFails,
        Self::Open,
        Self::Init,
    ];

    fn run(
        self,
        paths: &SiltbedPaths,
        backup: &Backup,
        expected: &OldStoreExpected,
    ) -> ActionOutcome {
        match self {
            Self::Reconcile => {
                reconcile_quarantine(paths).unwrap();
                ActionOutcome::Recorded
            }
            Self::Quarantine => match TruthStore::quarantine(paths, 4_000) {
                Ok(_) | Err(StoreError::StoreMissing) => ActionOutcome::Recorded,
                Err(error) => panic!("{error:?}"),
            },
            Self::Restore => {
                restore_backup(paths, &backup.path, 4_000).unwrap();
                verify_backup_file(&paths.store_db(), Some(&backup.store_id), None).unwrap();
                ActionOutcome::Recorded
            }
            Self::RestoreFails => {
                let fault = Some(RestoreFault::Rename);
                restore_backup_with_fault(paths, &backup.path, 4_000, fault).unwrap_err();
                ActionOutcome::Recorded
            }
            Self::Open => {
                let had_nonempty_store =
                    fs::metadata(paths.store_db()).is_ok_and(|meta| meta.len() > 0);
                match TruthStore::open_or_init(paths) {
                    Ok(store) => {
                        assert_valid_store(&store, expected, backup, "Action::Open");
                        drop(store);
                        if had_nonempty_store {
                            ActionOutcome::OpenedExisting
                        } else {
                            let bytes = fs::read(paths.store_db()).unwrap();
                            ActionOutcome::CreatedFresh { bytes }
                        }
                    }
                    Err(StoreError::StoreMissing) => ActionOutcome::Recorded,
                    Err(error) => panic!("Action::Open unexpected error: {error:?}"),
                }
            }
            Self::Init => match TruthStore::init_new(paths) {
                Ok(store) => {
                    assert_fresh_empty_store(&store, expected, backup, "Action::Init");
                    drop(store);
                    let bytes = fs::read(paths.store_db()).unwrap();
                    ActionOutcome::CreatedFresh { bytes }
                }
                Err(StoreError::StoreAlreadyExists) => ActionOutcome::Recorded,
                Err(error) => panic!("Action::Init unexpected error: {error:?}"),
            },
        }
    }
}

/// Assert `store` is a freshly initialized empty store distinct from both the old store and backup.
fn assert_fresh_empty_store(
    store: &TruthStore,
    expected: &OldStoreExpected,
    backup: &Backup,
    context: &str,
) {
    let id = store.store_id().unwrap();
    assert_ne!(
        id, expected.store_id,
        "{context}: fresh store collided with old store_id"
    );
    assert_ne!(
        id, backup.store_id,
        "{context}: fresh store collided with backup store_id"
    );
    assert_eq!(count_events(store), 0, "{context}: fresh store has events");
    let tombstones: i64 = store
        .connection()
        .query_row("SELECT count(*) FROM tombstones", [], |row| row.get(0))
        .unwrap();
    assert_eq!(tombstones, 0, "{context}: fresh store has tombstones");
    assert_eq!(
        store.purge_cleanup_pending().unwrap(),
        None,
        "{context}: fresh store has pending cleanup"
    );
}

/// Distinguish all three legitimate store identities: old post-purge store, backup store, or a
/// freshly initialized empty store.
fn assert_valid_store(
    store: &TruthStore,
    expected: &OldStoreExpected,
    backup: &Backup,
    context: &str,
) {
    assert!(
        store.integrity_check().unwrap(),
        "{context}: store failed integrity_check"
    );
    let id = store.store_id().unwrap();
    if id == expected.store_id {
        assert_eq!(
            store.device_id().unwrap(),
            expected.device_id,
            "{context}: old store device_id mismatch (unrolled spill?)"
        );
        assert_eq!(
            count_events(store),
            expected.events,
            "{context}: old store event count mismatch"
        );
        let tombstones: i64 = store
            .connection()
            .query_row("SELECT count(*) FROM tombstones", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            tombstones, expected.tombstones,
            "{context}: old store lost tombstones"
        );
        assert_eq!(
            store.purge_cleanup_pending().unwrap(),
            expected.pending,
            "{context}: old store lost pending cleanup"
        );
    } else if id == backup.store_id {
        assert_eq!(count_events(store), 2, "{context}: backup store events");
        assert_eq!(
            store.purge_cleanup_pending().unwrap(),
            None,
            "{context}: backup store pending cleanup"
        );
    } else {
        assert_fresh_empty_store(store, expected, backup, context);
    }
}

/// Identity and expected invariants of the old store used to verify materialized file groups.
struct OldStoreExpected {
    store_id: String,
    device_id: String,
    events: i64,
    tombstones: i64,
    pending: Option<i64>,
    has_journal: bool,
}

impl OldStoreExpected {
    fn from_paths(paths: &SiltbedPaths) -> Self {
        let copy = tempfile::tempdir().unwrap();
        for name in [
            "store.db",
            "store.db-wal",
            "store.db-shm",
            "store.db-journal",
        ] {
            let src = paths.root().join(name);
            if src.exists() {
                fs::copy(&src, copy.path().join(name)).unwrap();
            }
        }
        let has_journal = paths.store_db_journal().is_file();
        let store = TruthStore::open_or_init(&SiltbedPaths::from_root(copy.path())).unwrap();
        assert!(store.integrity_check().unwrap());
        let store_id = store.store_id().unwrap();
        let device_id = store.device_id().unwrap();
        let events = count_events(&store);
        let tombstones: i64 = store
            .connection()
            .query_row("SELECT count(*) FROM tombstones", [], |row| row.get(0))
            .unwrap();
        let pending = store.purge_cleanup_pending().unwrap();
        Self {
            store_id,
            device_id,
            events,
            tombstones,
            pending,
            has_journal,
        }
    }
}

type GroupKey = (usize, Option<usize>, Option<usize>, Option<usize>);
type RestoreCandidateKey = (usize, bool, bool, bool, bool);

#[derive(Default)]
struct VerificationCache {
    old_groups: HashMap<GroupKey, bool>,
    restore_candidates: HashSet<RestoreCandidateKey>,
}

/// Materialize one directory's `(store.db, store.db-wal, store.db-shm, store.db-journal)` group
/// into a real temp directory and verify with SQLite that it is the intact old store. Results are
/// cached by file-content identity.
fn verify_old_store_group(
    names: &Names,
    files: &Files,
    expected: &OldStoreExpected,
    cache: &mut VerificationCache,
) -> bool {
    let Some(Entry::File(main_id)) = names.get("store.db").copied() else {
        return false;
    };
    let wal_id = match names.get("store.db-wal").copied() {
        Some(Entry::File(id)) => Some(id),
        _ => None,
    };
    let shm_id = match names.get("store.db-shm").copied() {
        Some(Entry::File(id)) => Some(id),
        _ => None,
    };
    let journal_id = match names.get("store.db-journal").copied() {
        Some(Entry::File(id)) => Some(id),
        _ => None,
    };
    if expected.has_journal && journal_id.is_none() {
        return false;
    }
    let key = (main_id, wal_id, shm_id, journal_id);
    if let Some(&result) = cache.old_groups.get(&key) {
        return result;
    }

    let ok = (|| {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("store.db"), files.bytes(main_id)).unwrap();
        if let Some(id) = wal_id {
            fs::write(dir.path().join("store.db-wal"), files.bytes(id)).unwrap();
        }
        if let Some(id) = shm_id {
            fs::write(dir.path().join("store.db-shm"), files.bytes(id)).unwrap();
        }
        if let Some(id) = journal_id {
            fs::write(dir.path().join("store.db-journal"), files.bytes(id)).unwrap();
        }
        let Ok(store) = TruthStore::open_or_init(&SiltbedPaths::from_root(dir.path())) else {
            return false;
        };
        if !store.integrity_check().unwrap_or(false) {
            return false;
        }
        let Ok(store_id) = store.store_id() else {
            return false;
        };
        if store_id != expected.store_id {
            return false;
        }
        if store.device_id().ok().as_deref() != Some(expected.device_id.as_str()) {
            return false;
        }
        if count_events(&store) != expected.events {
            return false;
        }
        let tombstones: i64 = store
            .connection()
            .query_row("SELECT count(*) FROM tombstones", [], |row| row.get(0))
            .unwrap_or(-1);
        if tombstones != expected.tombstones {
            return false;
        }
        store.purge_cleanup_pending().ok().flatten() == expected.pending
    })();
    cache.old_groups.insert(key, ok);
    ok
}

fn is_formal_quarantine_rel_path(path: &Path) -> bool {
    if path.parent() != Some(Path::new("data/quarantine")) {
        return false;
    }
    let Some(rest) = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix("store-"))
    else {
        return false;
    };
    let (ts, num) = rest.split_once('-').unwrap_or((rest, "0"));
    !ts.is_empty()
        && ts.bytes().all(|b| b.is_ascii_digit())
        && !num.is_empty()
        && num.bytes().all(|b| b.is_ascii_digit())
}

fn is_unfinished_quarantine_dir_name(name: &str) -> bool {
    name.starts_with(".store-") || name.starts_with(".undo-")
}

fn has_reachable_intact_old_store(
    volume: &Volume,
    files: &Files,
    expected: &OldStoreExpected,
    cache: &mut VerificationCache,
) -> bool {
    volume.reachable_dirs().into_iter().any(|(_, dir_id)| {
        let names = volume.dirs[dir_id].now();
        verify_old_store_group(&names, files, expected, cache)
    })
}

struct CheckSpec<'a> {
    backup: &'a Backup,
    expected: &'a OldStoreExpected,
    untouched: &'a [String],
    user_note_after_reconcile: Option<(&'a str, &'a [u8])>,
}

fn check_restore_candidates(
    volume: &Volume,
    files: &Files,
    spec: &CheckSpec<'_>,
    cache: &mut VerificationCache,
    context: &str,
) {
    let mut file_link_counts: HashMap<usize, usize> = HashMap::new();
    volume.walk(&mut |_, entry| {
        if let Entry::File(id) = entry {
            *file_link_counts.entry(id).or_insert(0) += 1;
        }
    });
    let mut uncached_candidates: Vec<(PathBuf, RestoreCandidateKey)> = Vec::new();
    for (rel_dir, dir_id) in volume.reachable_dirs() {
        let is_data_root = rel_dir == Path::new(DATA_DIR);
        let is_quarantine_child = rel_dir.parent() == Some(Path::new("data/quarantine"));
        if !is_data_root && !is_quarantine_child {
            continue;
        }
        let names = volume.dirs[dir_id].now();
        let Some(Entry::File(main_id)) = names.get("store.db").copied() else {
            continue;
        };
        let has_wal = matches!(
            names.get("store.db-wal"),
            Some(Entry::File(id)) if !files.bytes(*id).is_empty()
        );
        let has_journal = matches!(
            names.get("store.db-journal"),
            Some(Entry::File(id)) if !files.bytes(*id).is_empty()
        );
        let unfinished_parent = rel_dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_unfinished_quarantine_dir_name);
        let has_other_links = file_link_counts.get(&main_id).copied().unwrap_or(0) > 1;
        let key = (
            main_id,
            has_wal,
            has_journal,
            unfinished_parent,
            has_other_links,
        );
        if !cache.restore_candidates.contains(&key) {
            uncached_candidates.push((rel_dir.join("store.db"), key));
        }
    }
    if uncached_candidates.is_empty() {
        return;
    }
    let outer = tempfile::tempdir().unwrap();
    volume.write_to(outer.path(), files);
    for (rel_candidate, key) in uncached_candidates {
        if !cache.restore_candidates.insert(key) {
            continue;
        }
        let candidate = outer.path().join(&rel_candidate);
        let other = tempfile::tempdir().unwrap();
        let other_paths = SiltbedPaths::from_root(other.path().join(DATA_DIR));
        if restore_backup(&other_paths, &candidate, 5_000).is_ok() {
            let store = TruthStore::open_or_init(&other_paths).unwrap();
            assert_valid_store(&store, spec.expected, spec.backup, context);
        }
    }
}

fn check(
    volume: &Volume,
    files: &Files,
    spec: &CheckSpec<'_>,
    cache: &mut VerificationCache,
    context: &str,
) {
    let description = volume.describe(files);
    for line in spec.untouched {
        assert!(description.contains(line), "{context}\nlost {line}");
    }

    // Only directories reachable from the outer parent root count; unreachable dirs do not.
    assert!(
        has_reachable_intact_old_store(volume, files, spec.expected, cache),
        "{context}\nno reachable intact old store in {description:?}"
    );

    // No reachable state may place a new store in root alongside the old store's journal.
    if let Some(data_id) = volume.dir(Path::new(DATA_DIR)) {
        let root_names = volume.dirs[data_id].now();
        let has_new_store = root_names
            .get("store.db")
            .is_some_and(|entry| files.label(*entry) != MAIN);
        let has_old_journal = root_names
            .get("store.db-journal")
            .is_some_and(|entry| files.label(*entry) == JOURNAL);
        assert!(
            !(has_new_store && has_old_journal),
            "{context}\nold journal sits next to a new store in root: {description:?}"
        );
    }

    // Every reachable formal quarantine directory holding our old `store.db` must hold its WAL
    // and journal (when present in the starting store) too.
    for (rel_path, dir_id) in volume.reachable_dirs() {
        if !is_formal_quarantine_rel_path(&rel_path) {
            continue;
        }
        let names = volume.dirs[dir_id].now();
        if names
            .get("store.db")
            .is_some_and(|entry| files.label(*entry) == MAIN)
        {
            if spec.expected.has_journal {
                assert!(
                    names
                        .get("store.db-journal")
                        .is_some_and(|entry| files.label(*entry) == JOURNAL),
                    "{context}\nformal quarantine dir {rel_path:?} holds old store.db without its journal: {description:?}"
                );
            }
            assert!(
                verify_old_store_group(&names, files, spec.expected, cache),
                "{context}\nformal quarantine dir {rel_path:?} holds incomplete store.db: {description:?}"
            );
        }
    }

    let materialize = || {
        let outer = tempfile::tempdir().unwrap();
        volume.write_to(outer.path(), files);
        let paths = SiltbedPaths::from_root(outer.path().join(DATA_DIR));
        (outer, paths)
    };

    if let Some((rel_note, expected_bytes)) = spec.user_note_after_reconcile {
        let (_outer, paths) = materialize();
        reconcile_quarantine(&paths).unwrap();
        let note_path = paths.root().join(rel_note);
        assert_eq!(
            fs::read(&note_path).unwrap_or_else(|err| panic!(
                "{context}\nmissing user note at {rel_note} after reconcile: {err}\nstate={description:?}"
            )),
            expected_bytes,
            "{context}"
        );
    }

    let (_outer, paths) = materialize();
    match TruthStore::open_or_init(&paths) {
        Ok(store) => assert_valid_store(&store, spec.expected, spec.backup, context),
        Err(StoreError::StoreMissing) => {
            // `StoreMissing` is valid when `store.db` is absent or a 0-byte empty file left by a
            // cut-off `init_new` while prior usage traces exist.
            let is_missing_or_empty =
                !fs::metadata(paths.store_db()).is_ok_and(|meta| meta.len() > 0);
            assert!(is_missing_or_empty, "{context}");
        }
        Err(error) => panic!("{context}\nopen: {error:?}"),
    }

    let (_outer, paths) = materialize();
    match TruthStore::init_new(&paths) {
        Ok(store) => assert_fresh_empty_store(&store, spec.expected, spec.backup, context),
        Err(StoreError::StoreAlreadyExists) => {}
        Err(error) => panic!("{context}\ninit: {error:?}"),
    }

    // Any `store.db` lying around may be handed to `restore_backup` for another data directory.
    // Deduplicate candidate verification by `(file_id, has_wal, has_journal, unfinished_parent,
    // has_other_links)` so identical candidate shapes are not re-restored thousands of times.
    check_restore_candidates(volume, files, spec, cache, context);
}

type RunCacheKey = (Action, Vec<(PathBuf, Option<usize>)>);

struct CachedRun {
    ops: Vec<RelFsOp>,
    /// File ID used for `CreateFile`/`FsyncFile` of restored temp files.
    default_new_file: usize,
    /// When `Action::Init`/`Action::Open` creates `data/store.db`, replay branches into both an
    /// empty 0-byte file and a committed fresh store.
    fresh_pair: Option<(usize, usize)>,
}

#[allow(clippy::too_many_arguments)]
fn record_action_run(
    state: &Volume,
    action: Action,
    files: &mut Files,
    spec: &CheckSpec<'_>,
    fresh_empty_id: usize,
    canonical_fresh_committed_id: &mut Option<usize>,
    store_db_rel: &Path,
    history: &str,
) -> CachedRun {
    let outer = tempfile::tempdir().unwrap();
    state.write_to(outer.path(), files);
    let paths = SiltbedPaths::from_root(outer.path().join(DATA_DIR));

    start_fs_recording();
    let outcome = action.run(&paths, spec.backup, spec.expected);
    let raw_ops = take_fs_recording();
    let ops: Vec<RelFsOp> = raw_ops
        .iter()
        .filter_map(|op| RelFsOp::from_fs_op(op, outer.path()))
        .collect();

    let (default_new_file, fresh_pair) = match &outcome {
        ActionOutcome::CreatedFresh { bytes } => {
            let committed_id = *canonical_fresh_committed_id
                .get_or_insert_with(|| files.add(FRESH_COMMITTED, bytes.clone()));
            (committed_id, Some((fresh_empty_id, committed_id)))
        }
        ActionOutcome::Recorded | ActionOutcome::OpenedExisting => {
            let renamed_to_store = ops
                .iter()
                .any(|op| matches!(op, RelFsOp::Rename { to, .. } if to == store_db_rel));
            let bytes = if renamed_to_store {
                fs::read(paths.store_db()).unwrap()
            } else {
                b"a copy that never got its name".to_vec()
            };
            (files.add(RESTORED, bytes), None)
        }
    };

    // Verify no unrecorded filesystem changes occurred on disk.
    // Exception: when `Action::Open` opens an existing database (`OpenedExisting`), SQLite itself
    // checkpoints WAL frames into `store.db` and unlinks `-wal` and `-shm` on connection drop
    // outside our `FsOp` tracing, so we stop the model at the last recorded `FsOp` and skip the
    // post-close disk comparison for that case only. All other actions (including `Init` and
    // rejected `Open`) keep the strict check.
    if !matches!(outcome, ActionOutcome::OpenedExisting) {
        let mut replayed = state.clone();
        for op in &ops {
            replayed.replay_rel(op, default_new_file);
        }
        let mut found = Vec::new();
        Volume::read_from(outer.path(), &mut Files::default())
            .walk(&mut |path, _| found.push(path.to_path_buf()));
        let mut expected_paths = Vec::new();
        replayed.walk(&mut |path, _| expected_paths.push(path.to_path_buf()));
        assert_eq!(found, expected_paths, "{history}\n{action:?}");
    }

    CachedRun {
        ops,
        default_new_file,
        fresh_pair,
    }
}

/// Go through all states that up to `cut_offs` calls in a row can leave.
fn explore(
    start: &Volume,
    files: &mut Files,
    expected: &OldStoreExpected,
    untouched: &[String],
    user_note_after_reconcile: Option<(&str, &[u8])>,
    cut_offs: usize,
) -> usize {
    let backup = backup_of_another_store();
    let spec = CheckSpec {
        backup: &backup,
        expected,
        untouched,
        user_note_after_reconcile,
    };
    let mut cache = VerificationCache::default();
    check(start, files, &spec, &mut cache, "at the start");

    let fresh_empty_id = files.add(FRESH_EMPTY, Vec::new());
    let mut canonical_fresh_committed_id: Option<usize> = None;

    let mut checked = BTreeSet::from([start.describe(files)]);
    let mut seen = BTreeSet::from([start.describe_with_pending(files)]);
    let mut states = vec![(start.clone(), String::new())];
    let mut run_cache: HashMap<RunCacheKey, CachedRun> = HashMap::new();
    let store_db_rel = PathBuf::from(DATA_DIR).join("store.db");

    for step in 0..cut_offs {
        let is_last_step = step + 1 == cut_offs;
        let mut next = Vec::new();
        for (state, history) in &states {
            let disk_key = state.on_disk_key();
            for action in Action::ALL {
                let cache_key = (action, disk_key.clone());
                let cached = run_cache.entry(cache_key).or_insert_with(|| {
                    record_action_run(
                        state,
                        action,
                        files,
                        &spec,
                        fresh_empty_id,
                        &mut canonical_fresh_committed_id,
                        &store_db_rel,
                        history,
                    )
                });

                // Replay `ops`. A freshly created `store.db` starts as a 0-byte empty file when
                // `CreateFile` runs; once all recorded directory ops finish (before/after SQLite
                // commits the schema), branch into both empty (0-byte) and committed fresh store
                // contents (also covering `Open` reusing a pre-existing 0-byte `store.db`).
                let mut vol = state.clone();
                for done in 0..=cached.ops.len() {
                    let mut candidates = vec![vol.clone()];
                    if done == cached.ops.len()
                        && let Some((_, committed_id)) = cached.fresh_pair
                    {
                        let mut committed = vol.clone();
                        committed.overwrite_file_in_place(&store_db_rel, committed_id);
                        candidates.push(committed);
                    }
                    for cand in &candidates {
                        for (choice, cut_state) in cand.after_a_cut_off().into_iter().enumerate() {
                            if is_last_step {
                                if checked.insert(cut_state.describe(files)) {
                                    let context = format!(
                                        "{history}\n{action:?} ends after {done} of {} ops ({choice})",
                                        cached.ops.len()
                                    );
                                    check(&cut_state, files, &spec, &mut cache, &context);
                                }
                            } else if seen.insert(cut_state.describe_with_pending(files)) {
                                let context = format!(
                                    "{history}\n{action:?} ends after {done} of {} ops ({choice})",
                                    cached.ops.len()
                                );
                                if checked.insert(cut_state.describe(files)) {
                                    check(&cut_state, files, &spec, &mut cache, &context);
                                }
                                next.push((cut_state, context));
                            }
                        }
                    }
                    if let Some(op) = cached.ops.get(done) {
                        let new_file_id = if let Some((empty_id, _)) = cached.fresh_pair
                            && matches!(op, RelFsOp::CreateFile(p) if *p == store_db_rel)
                        {
                            empty_id
                        } else {
                            cached.default_new_file
                        };
                        vol.replay_rel(op, new_file_id);
                    }
                }
            }
        }
        states = next;
    }
    checked.len()
}

/// Copy a `WalPurgeFixture`'s root into `<outer>/data` and remove its `backups/` dir.
fn fixture_under_parent() -> (tempfile::TempDir, SiltbedPaths, OldStoreExpected) {
    let fixture = store_with_a_purge_in_its_wal();
    let expected = OldStoreExpected::from_paths(&fixture.paths);
    let outer = tempfile::tempdir().unwrap();
    let data = outer.path().join(DATA_DIR);
    copy_dir_all(fixture.paths.root(), &data);
    fs::remove_dir_all(data.join("backups")).unwrap();
    let paths = SiltbedPaths::from_root(&data);
    (outer, paths, expected)
}

fn copy_dir_all(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_all(&src_path, &dst_path);
        } else {
            fs::copy(&src_path, &dst_path).unwrap();
        }
    }
}

#[test]
fn m2b_03_no_series_of_power_failures_brings_deleted_text_back() {
    let (outer, paths, expected) = fixture_under_parent();
    assert!(expected.tombstones >= 1);
    assert_eq!(expected.pending, Some(3_000));
    assert_eq!(expected.events, 0);
    fs::write(paths.index_db(), b"an old index").unwrap();
    fs::write(paths.index_db_wal(), b"and its log").unwrap();
    fs::write(paths.index_db_journal(), b"and its journal").unwrap();
    let mut files = Files::default();
    let start = Volume::read_from(outer.path(), &mut files);
    let mut untouched = start.describe(&files);
    untouched.retain(|line| line.starts_with("data/quarantine/store-1000/"));
    assert_eq!(untouched.len(), 2);

    let states = explore(&start, &mut files, &expected, &untouched, None, CUT_OFFS);
    assert!(states > 300, "only {states} states");
}

#[test]
fn hot_journal_power_failures_keep_journal_and_store_inseparable() {
    let mut old_home = Home::new();
    old_home.say("old-hot", "old store with hot journal");
    let old_bak = old_home.back_up(1_000);
    let (hot_db, hot_journal) = make_real_hot_journal_pair(&old_bak.path);

    let outer = tempfile::tempdir().unwrap();
    let data = outer.path().join(DATA_DIR);
    fs::create_dir(&data).unwrap();
    let paths = SiltbedPaths::from_root(&data);
    fs::write(paths.store_db(), &hot_db).unwrap();
    fs::write(paths.store_db_journal(), &hot_journal).unwrap();
    fs::write(paths.index_db(), b"an old index").unwrap();
    fs::write(paths.index_db_journal(), b"old index journal").unwrap();
    let existing_q = paths.quarantine_dir().join("store-1000");
    fs::create_dir_all(&existing_q).unwrap();
    fs::write(existing_q.join("store.db"), b"earlier-quarantined-main").unwrap();
    fs::write(
        existing_q.join("store.db-journal"),
        b"earlier-quarantined-journal",
    )
    .unwrap();

    let expected = OldStoreExpected::from_paths(&paths);
    assert!(expected.has_journal);
    assert_eq!(expected.events, 1);

    let mut files = Files::default();
    let start = Volume::read_from(outer.path(), &mut files);
    let mut untouched = start.describe(&files);
    untouched.retain(|line| line.starts_with("data/quarantine/store-1000/"));
    assert_eq!(untouched.len(), 2);

    let states = explore(&start, &mut files, &expected, &untouched, None, CUT_OFFS);
    assert!(states > 100, "only {states} states");
}

#[test]
fn four_file_group_power_failures_keep_all_four_members_together() {
    let (outer, paths, _) = fixture_under_parent();
    // 0-byte journal lets WAL-mode SQLite open the 4-file fixture cleanly while exercising every
    // 4-file quarantine / reconcile / rollback / undo power-failure subset.
    fs::write(paths.store_db_journal(), b"").unwrap();
    fs::write(paths.index_db(), b"an old index").unwrap();
    fs::write(paths.index_db_wal(), b"and its log").unwrap();
    fs::write(paths.index_db_journal(), b"and its journal").unwrap();

    let expected = OldStoreExpected::from_paths(&paths);
    assert!(expected.has_journal);
    assert!(expected.tombstones >= 1);
    assert_eq!(expected.pending, Some(3_000));
    assert_eq!(expected.events, 0);

    let mut files = Files::default();
    let start = Volume::read_from(outer.path(), &mut files);
    let mut untouched = start.describe(&files);
    untouched.retain(|line| line.starts_with("data/quarantine/store-1000/"));
    assert_eq!(untouched.len(), 2);

    let states = explore(&start, &mut files, &expected, &untouched, None, CUT_OFFS);
    assert!(states > 500, "only {states} states");
}

#[test]
fn init_new_as_first_cut_off_survives_second_cut_off() {
    let (outer, paths, expected) = fixture_under_parent();
    TruthStore::quarantine(&paths, 4_000).unwrap();
    let mut files = Files::default();
    let start = Volume::read_from(outer.path(), &mut files);
    let mut untouched = start.describe(&files);
    untouched.retain(|line| line.starts_with("data/quarantine/store-1000/"));
    assert_eq!(untouched.len(), 2);

    let states = explore(&start, &mut files, &expected, &untouched, None, CUT_OFFS);
    assert!(states >= 40, "only {states} states");
}

#[test]
fn m2b_22_links_that_someone_else_made_stay_through_all_failures() {
    let (outer, paths, expected) = fixture_under_parent();
    for name in ["manual", "store-old", "store-7-", ".store-7-copy"] {
        let dir = paths.quarantine_dir().join(name);
        fs::create_dir(&dir).unwrap();
        fs::hard_link(paths.store_db(), dir.join("store.db")).unwrap();
        fs::write(dir.join("store.db-wal"), b"not the same file").unwrap();
    }
    let mut files = Files::default();
    let start = Volume::read_from(outer.path(), &mut files);
    let mut untouched = start.describe(&files);
    untouched.retain(|line| line.starts_with("data/quarantine/"));
    assert_eq!(untouched.len(), 15);

    explore(&start, &mut files, &expected, &untouched, None, 1);
}

#[test]
fn unreachable_directory_is_not_counted_as_intact_old_store() {
    let (outer, paths, expected) = fixture_under_parent();
    let mut files = Files::default();
    let mut volume = Volume::read_from(outer.path(), &mut files);

    start_fs_recording();
    TruthStore::quarantine(&paths, 4_000).unwrap();
    let ops = take_fs_recording();
    for op in ops {
        // Simulate missing `fsync(quarantine/)` so quarantine dir creation/rename can be lost.
        if op != FsOp::FsyncDir(paths.quarantine_dir()) {
            volume.replay(&op, outer.path(), 0);
        }
    }

    let lost_state = volume
        .after_a_power_failure()
        .into_iter()
        .find(|v| !v.describe(&files).iter().any(|line| line.contains(MAIN)))
        .expect("expected a power-failure state where old main is unreachable");
    let mut cache = VerificationCache::default();
    assert!(
        !has_reachable_intact_old_store(&lost_state, &files, &expected, &mut cache),
        "unreachable directory in volume.dirs must not satisfy intact old store check"
    );
}

#[test]
fn undo_quarantine_kill_retry_power_failure_and_user_note_recovery() {
    let (outer, paths, expected) = fixture_under_parent();
    let root = paths.root();
    let qdir = paths.quarantine_dir().join("store-4000-1");
    fs::create_dir(&qdir).unwrap();
    for name in ["store.db", "store.db-wal", "store.db-shm"] {
        fs::hard_link(root.join(name), qdir.join(name)).unwrap();
    }
    fs::write(qdir.join("user-note.txt"), b"keep-me").unwrap();

    let mut files = Files::default();
    let mut vol = Volume::read_from(outer.path(), &mut files);

    // First attempt: killed immediately after renaming formal dir to `.undo-...` before fsync.
    start_fs_recording();
    reconcile_quarantine(&paths).unwrap();
    let ops = take_fs_recording();
    let mut renamed_to = None;
    for op in &ops {
        vol.replay(op, outer.path(), 0);
        if let FsOp::Rename { to, .. } = op {
            renamed_to = Some(to.clone());
            break;
        }
    }
    let renamed_name = renamed_to
        .expect("expected rename during undo")
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        renamed_name.starts_with(".undo-") && renamed_name.ends_with("-store-4000-1"),
        "expected `.undo-<uuid>-store-4000-1`, got {renamed_name}"
    );

    // Second attempt on the killed state: must sync quarantine/ BEFORE unlinking any link,
    // and must return user-note.txt to `data/quarantine/store-4000-1/user-note.txt`.
    let retry_outer = tempfile::tempdir().unwrap();
    vol.write_to(retry_outer.path(), &files);
    let retry_paths = SiltbedPaths::from_root(retry_outer.path().join(DATA_DIR));
    start_fs_recording();
    reconcile_quarantine(&retry_paths).unwrap();
    let retry_ops = take_fs_recording();

    let first_remove = retry_ops
        .iter()
        .position(|op| matches!(op, FsOp::RemoveFile(_)))
        .expect("expected link removals on retry");
    let first_q_sync = retry_ops
        .iter()
        .position(|op| *op == FsOp::FsyncDir(retry_paths.quarantine_dir()))
        .expect("expected quarantine/ fsync on retry");
    assert!(
        first_q_sync < first_remove,
        "retry must fsync quarantine/ before removing any link: {retry_ops:#?}"
    );

    // Replay retry up to right before unlinking `store.db` and simulate power failure:
    // formal directory `data/quarantine/store-4000-1` must never appear with `store.db` but no WAL.
    for op in &retry_ops {
        if matches!(op, FsOp::RemoveFile(p) if p.ends_with("store.db")) {
            break;
        }
        vol.replay(op, retry_outer.path(), 0);
    }
    let formal = Path::new("data/quarantine/store-4000-1");
    let mut cache = VerificationCache::default();
    for state in vol.after_a_power_failure() {
        if let Some(dir_id) = state.dir(formal) {
            let names = state.dirs[dir_id].now();
            if names.contains_key("store.db") {
                assert!(
                    verify_old_store_group(&names, &files, &expected, &mut cache),
                    "power failure left formal dir without WAL: {:?}",
                    state.describe(&files)
                );
            }
        }
    }

    // After the retry completes, the user file is back at its original path with exact content.
    assert_eq!(
        fs::read(
            retry_paths
                .quarantine_dir()
                .join("store-4000-1")
                .join("user-note.txt")
        )
        .unwrap(),
        b"keep-me"
    );
    assert!(
        !retry_paths
            .quarantine_dir()
            .join("store-4000-1")
            .join("store.db")
            .exists()
    );
}

#[test]
fn undo_quarantine_with_user_note_preserves_file_and_formal_integrity() {
    let (outer, paths, expected) = fixture_under_parent();
    let root = paths.root();
    let qdir = paths.quarantine_dir().join("store-4000");
    fs::create_dir(&qdir).unwrap();
    for name in ["store.db", "store.db-wal", "store.db-shm"] {
        fs::hard_link(root.join(name), qdir.join(name)).unwrap();
    }
    fs::write(qdir.join("user-note.txt"), b"keep-me").unwrap();

    let mut files = Files::default();
    let start = Volume::read_from(outer.path(), &mut files);
    let mut untouched = start.describe(&files);
    untouched.retain(|line| line.starts_with("data/quarantine/store-1000/"));
    assert_eq!(untouched.len(), 2);

    let states = explore(
        &start,
        &mut files,
        &expected,
        &untouched,
        Some(("quarantine/store-4000/user-note.txt", b"keep-me")),
        CUT_OFFS,
    );
    assert!(states > 50, "only {states} states");
}

#[test]
fn restore_to_missing_dir_kill_at_every_step_retry_then_power_failure() {
    let backup = backup_of_another_store();
    let first_outer = tempfile::tempdir().unwrap();
    let first_paths = SiltbedPaths::from_root(first_outer.path().join(DATA_DIR));

    start_fs_recording();
    restore_backup(&first_paths, &backup.path, 4_000).unwrap();
    let first_ops = take_fs_recording();
    let restored_bytes = fs::read(first_paths.store_db()).unwrap();
    assert!(
        first_ops
            .iter()
            .any(|op| *op == FsOp::CreateDir(first_paths.root().to_path_buf())),
        "expected CreateDir(data) in restore_backup ops: {first_ops:?}"
    );

    let mut files = Files::default();
    let restored_id = files.add(RESTORED, restored_bytes);
    let store_rel = Path::new("data/store.db");

    // Kill the first restore at every possible step (including right after CreateDir(data) before
    // FsyncDir(outer)), retry restore_backup to completion, then simulate power failure.
    for kill_at in 0..=first_ops.len() {
        let mut vol = Volume {
            dirs: vec![Dir::default()],
        };
        for op in &first_ops[..kill_at] {
            vol.replay(op, first_outer.path(), restored_id);
        }

        let retry_outer = tempfile::tempdir().unwrap();
        vol.write_to(retry_outer.path(), &files);
        let retry_paths = SiltbedPaths::from_root(retry_outer.path().join(DATA_DIR));

        start_fs_recording();
        restore_backup(&retry_paths, &backup.path, 4_001).unwrap();
        let retry_ops = take_fs_recording();
        let retry_bytes = fs::read(retry_paths.store_db()).unwrap();
        let retry_id = files.add(RESTORED, retry_bytes);
        for op in &retry_ops {
            vol.replay(op, retry_outer.path(), retry_id);
        }

        let mut verified_states = BTreeSet::new();
        for pf_state in vol.after_a_power_failure() {
            assert!(
                pf_state.entry(store_rel).is_some(),
                "kill_at={kill_at}: power failure after retry lost data/store.db: {:?}",
                pf_state.describe(&files)
            );
            if verified_states.insert(pf_state.describe(&files)) {
                let check_outer = tempfile::tempdir().unwrap();
                pf_state.write_to(check_outer.path(), &files);
                let check_paths = SiltbedPaths::from_root(check_outer.path().join(DATA_DIR));
                let opened = TruthStore::open_or_init(&check_paths).unwrap();
                assert_eq!(opened.store_id().unwrap(), backup.store_id);
                assert_eq!(count_events(&opened), 2);
            }
        }
    }
}

#[test]
fn create_store_in_missing_dir_kill_at_every_step_retry_then_power_failure() {
    for use_init_new in [false, true] {
        let first_outer = tempfile::tempdir().unwrap();
        let first_paths = SiltbedPaths::from_root(first_outer.path().join(DATA_DIR));

        start_fs_recording();
        let store = if use_init_new {
            TruthStore::init_new(&first_paths).unwrap()
        } else {
            TruthStore::open_or_init(&first_paths).unwrap()
        };
        let first_ops = take_fs_recording();
        drop(store);
        let committed_bytes = fs::read(first_paths.store_db()).unwrap();

        let mut files = Files::default();
        let empty_id = files.add(FRESH_EMPTY, Vec::new());
        let committed_id = files.add(FRESH_COMMITTED, committed_bytes);
        let store_rel = Path::new("data/store.db");

        for kill_at in 0..=first_ops.len() {
            let mut base = Volume {
                dirs: vec![Dir::default()],
            };
            for op in &first_ops[..kill_at] {
                base.replay(op, first_outer.path(), empty_id);
            }
            let mut killed_variants = vec![base.clone()];
            if kill_at == first_ops.len() {
                // After all recorded directory ops finish, SQLite commits the schema in place;
                // model being killed either before or after that commit completes.
                let mut committed = base;
                committed.overwrite_file_in_place(store_rel, committed_id);
                killed_variants.push(committed);
            }

            for mut vol in killed_variants {
                let had_store = vol.entry(store_rel).is_some();
                let had_committed_store = vol.entry(store_rel) == Some(Entry::File(committed_id));
                let retry_outer = tempfile::tempdir().unwrap();
                vol.write_to(retry_outer.path(), &files);
                let retry_paths = SiltbedPaths::from_root(retry_outer.path().join(DATA_DIR));

                start_fs_recording();
                let retry_store = if use_init_new && !had_store {
                    TruthStore::init_new(&retry_paths).unwrap()
                } else {
                    if use_init_new && had_store {
                        assert!(matches!(
                            TruthStore::init_new(&retry_paths),
                            Err(StoreError::StoreAlreadyExists)
                        ));
                    }
                    TruthStore::open_or_init(&retry_paths).unwrap()
                };
                let retry_ops = take_fs_recording();
                drop(retry_store);

                let retry_bytes = fs::read(retry_paths.store_db()).unwrap();
                let retry_committed_id = files.add(FRESH_COMMITTED, retry_bytes);
                for op in &retry_ops {
                    vol.replay(op, retry_outer.path(), empty_id);
                }
                if !had_committed_store {
                    // Retry created or reused the 0-byte `store.db` and committed schema bytes
                    // into it via SQLite.
                    vol.overwrite_file_in_place(store_rel, retry_committed_id);
                }

                // When `open_or_init` opened an already-committed `store.db` whose directory entry
                // in `outer` was unsynced from a killed first attempt, a power failure could still
                // drop `data/` unless `data/`'s creation was synced before returning success; our
                // first attempt only created `store.db` AFTER `FsyncDir(outer)`, so `data/` MUST
                // already be synced in `outer` whenever `had_store` is true!
                let mut verified_states = BTreeSet::new();
                for pf_state in vol.after_a_power_failure() {
                    assert!(
                        pf_state.entry(store_rel).is_some(),
                        "use_init_new={use_init_new} kill_at={kill_at}: power failure after retry lost data/store.db: {:?}",
                        pf_state.describe(&files)
                    );
                    if verified_states.insert(pf_state.describe(&files)) {
                        let check_outer = tempfile::tempdir().unwrap();
                        pf_state.write_to(check_outer.path(), &files);
                        let check_paths =
                            SiltbedPaths::from_root(check_outer.path().join(DATA_DIR));
                        let opened = TruthStore::open_or_init(&check_paths).unwrap();
                        assert_eq!(opened.schema_version().unwrap(), STORE_SCHEMA_VERSION);
                        assert_eq!(count_events(&opened), 0);
                    }
                }
            }
        }
    }
}

#[test]
fn kill_retry_then_power_failure_keeps_created_dirs_and_deleted_restore_temp() {
    // 1. Root dir created, killed before syncing parent, retry succeeds, then power failure:
    //    `root` must survive in its parent directory.
    {
        let outer = tempfile::tempdir().unwrap();
        let mut files = Files::default();
        let mut vol = Volume::read_from(outer.path(), &mut files);
        let root = outer.path().join(DATA_DIR);
        fs::create_dir(&root).unwrap();
        vol.replay(&FsOp::CreateDir(root.clone()), outer.path(), 0);

        start_fs_recording();
        let _ = TruthStore::open_or_init(&SiltbedPaths::from_root(&root)).unwrap();
        let ops = take_fs_recording();
        for op in &ops {
            if matches!(op, FsOp::FsyncDir(p) if p.starts_with(outer.path())) {
                vol.replay(op, outer.path(), 0);
            }
        }
        for state in vol.after_a_power_failure() {
            assert!(
                state.dir(Path::new(DATA_DIR)).is_some(),
                "power failure after retry lost data dir: {:?}",
                state.describe(&files)
            );
        }
    }

    // 2. `backups/` created, killed before syncing `root`, retry `create_backup` succeeds, then
    //    power failure: `backups/` must survive in `root`.
    {
        let outer = tempfile::tempdir().unwrap();
        let root = outer.path().join(DATA_DIR);
        let paths = SiltbedPaths::from_root(&root);
        let truth = TruthStore::open_or_init(&paths).unwrap();
        let mut files = Files::default();
        let mut vol = Volume::read_from(outer.path(), &mut files);
        fs::create_dir(paths.backups_dir()).unwrap();
        vol.replay(&FsOp::CreateDir(paths.backups_dir()), outer.path(), 0);

        start_fs_recording();
        let outcome = create_backup(&truth, &paths, 5_000).unwrap();
        assert!(matches!(outcome, crate::BackupOutcome::Created(_)));
        let ops = take_fs_recording();
        for op in &ops {
            if matches!(op, FsOp::FsyncDir(p) if p.starts_with(outer.path())) {
                vol.replay(op, outer.path(), 0);
            }
        }
        for state in vol.after_a_power_failure() {
            assert!(
                state.dir(Path::new("data/backups")).is_some(),
                "power failure after backup retry lost data/backups dir: {:?}",
                state.describe(&files)
            );
        }
    }

    // 3. Restore temp file deleted in a killed `finish_purge`, retry `finish_purge` succeeds, then
    //    power failure: the deleted restore temp file must NOT reappear.
    {
        let (mut home, id) = Home::with_secret();
        let b = home.back_up(1_000);
        let tmp_name = ".store-restore-0123456789abcdef0123456789abcdef.db.tmp";
        let tmp_path = home.paths.root().join(tmp_name);
        fs::copy(&b.path, &tmp_path).unwrap();
        home.purge(id);

        let root = home.paths.root().to_path_buf();
        let mut files = Files::default();
        let mut vol = Volume::read_from(&root, &mut files);
        // Prior process removed the temp file and died before syncing `root`.
        fs::remove_file(&tmp_path).unwrap();
        vol.replay(&FsOp::RemoveFile(tmp_path), &root, 0);

        start_fs_recording();
        let report = home.finish(6_000);
        assert!(report.complete, "{report:?}");
        let ops = take_fs_recording();
        for op in &ops {
            if matches!(op, FsOp::FsyncDir(p) if p == &root) {
                vol.replay(op, &root, 0);
            }
        }
        for state in vol.after_a_power_failure() {
            assert!(
                state.entry(Path::new(tmp_name)).is_none(),
                "power failure after finish_purge retry resurrected deleted restore temp file: {:?}",
                state.describe(&files)
            );
        }
    }
}

#[test]
fn m2b_03_an_unfinished_quarantine_with_the_only_store_keeps_its_wal() {
    let fixture = store_with_a_purge_in_its_wal();
    let (paths, root) = (&fixture.paths, fixture.paths.root());
    let unfinished = paths
        .quarantine_dir()
        .join(".store-4000-00000000000040008000000000000000");
    fs::create_dir(&unfinished).unwrap();
    for name in ["store.db", "store.db-wal", "store.db-shm"] {
        fs::hard_link(root.join(name), unfinished.join(name)).unwrap();
    }
    // Siltbed never does this at that point, but the user may.
    fs::remove_file(paths.store_db()).unwrap();

    assert_eq!(reconcile_quarantine(paths).unwrap(), None);
    for name in ["store.db", "store.db-wal", "store.db-shm"] {
        assert!(unfinished.join(name).exists(), "{name}");
    }
}
