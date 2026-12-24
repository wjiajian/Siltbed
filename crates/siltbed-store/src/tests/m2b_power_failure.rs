//! Every state that can be left behind when a store is quarantined, restored or put back and the
//! call is cut off, and every state that the next cut-off calls can make of that (§3.11).
//!
//! The file operations of one call are recorded and replayed on a model of the directories. The
//! model knows which changes to a directory were synced. A power failure keeps those, and any
//! selection of the others. A killed process leaves all changes in place, but the ones that were not
//! synced can still be lost to a power failure during a later call.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use siltbed_core::paths::SiltbedPaths;

use super::m2b_safety::{Home, count_events, store_with_a_purge_in_its_wal};
use crate::backup::{
    FsOp, RestoreFault, reconcile_quarantine, restore_backup_with_fault, start_fs_recording,
    take_fs_recording, verify_backup_file,
};
use crate::{StoreError, TruthStore, create_backup, restore_backup};

/// How many calls may be cut off one after the other.
const CUT_OFFS: usize = 2;

type Names = BTreeMap<String, Entry>;

/// What a name in a directory stands for: a place in [`Volume::dirs`] or [`Files`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

/// The data directory, which is the first of `dirs`.
#[derive(Debug, Clone)]
struct Volume {
    dirs: Vec<Dir>,
}

impl Volume {
    /// The directory at `path` relative to the root, if there is one.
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

    /// Do what `op` did in the directory `root`. A file that nobody has seen yet is `new_file`.
    fn replay(&mut self, op: &FsOp, root: &Path, new_file: usize) {
        let inside = |path: &Path| path.strip_prefix(root).unwrap().to_path_buf();
        match op {
            FsOp::FsyncFile(path) => {
                if self.entry(&inside(path)).is_none() {
                    let entry = Entry::File(new_file);
                    self.change(&inside(path), |name| Change::Put(name, entry));
                }
            }
            FsOp::FsyncDir(path) => {
                let dir = self.dir(&inside(path)).unwrap();
                self.dirs[dir] = Dir {
                    synced: self.dirs[dir].now(),
                    pending: Vec::new(),
                };
            }
            FsOp::CreateDir(path) => {
                self.dirs.push(Dir::default());
                let entry = Entry::Dir(self.dirs.len() - 1);
                self.change(&inside(path), |name| Change::Put(name, entry));
            }
            FsOp::HardLink { from, to } => {
                let entry = self.entry(&inside(from)).unwrap();
                self.change(&inside(to), |name| Change::Put(name, entry));
            }
            FsOp::Rename { from, to } => {
                assert_eq!(from.parent(), to.parent());
                let entry = self.entry(&inside(from)).unwrap();
                let to = to.file_name().unwrap().to_str().unwrap().to_string();
                self.change(&inside(from), |name| Change::Rename(name, to, entry));
            }
            FsOp::RemoveFile(path) | FsOp::RemoveDir(path) => {
                assert!(self.entry(&inside(path)).is_some(), "{path:?}");
                self.change(&inside(path), Change::Remove);
            }
        }
    }

    /// Everything that may be left if the call is cut off now, by a kill or by a power failure.
    fn after_a_cut_off(&self) -> Vec<Self> {
        let mut volumes = self.after_a_power_failure();
        volumes.push(self.clone());
        volumes
    }

    fn after_a_power_failure(&self) -> Vec<Self> {
        let mut volumes = vec![self.clone()];
        for (dir, Dir { synced, pending }) in self.dirs.iter().enumerate() {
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
        volumes
    }

    /// All directories reachable from the data root via [`Volume::walk`].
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

    /// Two volumes with the same description have the same files in the same places. Random parts of
    /// names are left out.
    fn describe(&self, files: &Files) -> Vec<String> {
        let mut lines = Vec::new();
        self.walk(&mut |path, entry| {
            let path = without_ids(path.to_str().unwrap());
            lines.push(format!("{path}: {}", files.label(entry)));
        });
        lines.sort();
        lines
    }

    /// Like `describe`, for what is on the disk and for each change that is not.
    fn describe_with_pending(&self, files: &Files) -> Vec<String> {
        let mut lines = self.describe(files);
        for (dir, Dir { pending, .. }) in self.dirs.iter().enumerate() {
            for change in pending {
                let change = match change {
                    Change::Put(name, entry) => format!("put {name}: {}", files.label(*entry)),
                    Change::Remove(name) => format!("remove {name}"),
                    Change::Rename(from, to, _) => format!("rename {from} to {to}"),
                };
                lines.push(format!("not synced in {dir}: {}", without_ids(&change)));
            }
        }
        lines
    }

    fn write_to(&self, root: &Path, files: &Files) {
        let mut written = BTreeMap::new();
        self.walk(&mut |path, entry| {
            let path = root.join(path);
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

    fn read_from(root: &Path, files: &mut Files) -> Self {
        let mut volume = Self { dirs: Vec::new() };
        let mut known = BTreeMap::new();
        volume.read_dir(root, files, &mut known);
        volume
    }

    fn read_dir(
        &mut self,
        dir: &Path,
        files: &mut Files,
        known: &mut BTreeMap<u64, usize>,
    ) -> usize {
        let id = self.dirs.len();
        self.dirs.push(Dir::default());
        let mut paths: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        // The files of the store itself come first, and get their labels.
        paths.sort_by_key(|path| (path.is_dir(), path.clone()));
        for path in paths {
            let name = path.file_name().unwrap().to_str().unwrap().to_string();
            let entry = if path.is_dir() {
                Entry::Dir(self.read_dir(&path, files, known))
            } else {
                let label = match name.as_str() {
                    "store.db" if id == 0 => MAIN,
                    "store.db-wal" if id == 0 => WAL,
                    "store.db-shm" if id == 0 => "old shm",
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

/// The old store: its main file still has an event that only its WAL deletes.
const MAIN: &str = "old main";
const WAL: &str = "old wal";
const RESTORED: &str = "restored";

struct Backup {
    home: Home,
    path: std::path::PathBuf,
}

/// The backup of a store that has nothing to do with the old one, so that nobody can mistake one
/// for the other.
fn backup_of_another_store() -> Backup {
    let mut home = Home::new();
    home.say("other-1", "from the backup");
    home.say("other-2", "from the backup as well");
    let path = home.back_up(1_500).path;
    Backup { home, path }
}

#[derive(Debug, Clone, Copy)]
enum Action {
    Reconcile,
    Quarantine,
    Restore,
    RestoreFails,
}

impl Action {
    const ALL: [Self; 4] = [
        Self::Reconcile,
        Self::Quarantine,
        Self::Restore,
        Self::RestoreFails,
    ];

    fn run(self, paths: &SiltbedPaths, backup: &Backup) {
        match self {
            Self::Reconcile => {
                reconcile_quarantine(paths).unwrap();
            }
            Self::Quarantine => match TruthStore::quarantine(paths, 4_000) {
                Ok(_) | Err(StoreError::StoreMissing) => {}
                Err(error) => panic!("{error:?}"),
            },
            Self::Restore => {
                restore_backup(paths, &backup.path, 4_000).unwrap();
                let store_id = backup.home.truth.store_id().unwrap();
                verify_backup_file(&paths.store_db(), Some(&store_id), None).unwrap();
            }
            Self::RestoreFails => {
                let fault = Some(RestoreFault::Rename);
                restore_backup_with_fault(paths, &backup.path, 4_000, fault).unwrap_err();
            }
        }
    }
}

/// Whether the store is the old one after its hard delete, or the one from the backup.
fn assert_nothing_deleted(store: &TruthStore, backup: &Backup, context: &str) {
    if store.store_id().unwrap() == backup.home.truth.store_id().unwrap() {
        assert_eq!(count_events(store), 2, "{context}");
        assert_eq!(store.purge_cleanup_pending().unwrap(), None, "{context}");
    } else {
        assert_eq!(count_events(store), 0, "{context}");
        let pending = store.purge_cleanup_pending().unwrap();
        assert_eq!(pending, Some(3_000), "{context}");
    }
}

/// Identity and post-purge invariants of the old store used to verify materialized file groups.
struct OldStoreExpected {
    store_id: String,
    tombstones: i64,
    pending: Option<i64>,
}

impl OldStoreExpected {
    fn from_paths(paths: &SiltbedPaths) -> Self {
        // Copy into an isolated directory before opening so we do not checkpoint or modify the
        // fixture's live WAL/SHM files.
        let copy = tempfile::tempdir().unwrap();
        for name in ["store.db", "store.db-wal", "store.db-shm"] {
            let src = paths.root().join(name);
            if src.exists() {
                fs::copy(&src, copy.path().join(name)).unwrap();
            }
        }
        let store = TruthStore::open_or_init(&SiltbedPaths::from_root(copy.path())).unwrap();
        let store_id = store.store_id().unwrap();
        let tombstones: i64 = store
            .connection()
            .query_row("SELECT count(*) FROM tombstones", [], |row| row.get(0))
            .unwrap();
        assert!(tombstones >= 1, "expected purged tombstones in old store");
        let pending = store.purge_cleanup_pending().unwrap();
        assert_eq!(pending, Some(3_000));
        assert_eq!(count_events(&store), 0);
        Self {
            store_id,
            tombstones,
            pending,
        }
    }
}

type GroupKey = (usize, Option<usize>, Option<usize>);
type VerificationCache = HashMap<GroupKey, bool>;

/// Materialize one directory's `(store.db, store.db-wal, store.db-shm)` group into a real temp
/// directory and verify with SQLite that it is the intact old store with tombstones and pending
/// cleanup flag intact. Results are cached by file-content identity.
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
    let key = (main_id, wal_id, shm_id);
    if let Some(&result) = cache.get(&key) {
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
        let Ok(store) = TruthStore::open_or_init(&SiltbedPaths::from_root(dir.path())) else {
            return false;
        };
        let Ok(store_id) = store.store_id() else {
            return false;
        };
        if store_id != expected.store_id {
            return false;
        }
        if count_events(&store) != 0 {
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
    cache.insert(key, ok);
    ok
}

fn is_formal_quarantine_rel_path(path: &Path) -> bool {
    if path.parent() != Some(Path::new("quarantine")) {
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

    // Only directories reachable from the data root count; unreachable dirs in `volume.dirs` do not.
    assert!(
        has_reachable_intact_old_store(volume, files, spec.expected, cache),
        "{context}\nno reachable intact old store in {description:?}"
    );

    // Every reachable formal quarantine directory holding our old `store.db` must hold its WAL too.
    for (rel_path, dir_id) in volume.reachable_dirs() {
        if !is_formal_quarantine_rel_path(&rel_path) {
            continue;
        }
        let names = volume.dirs[dir_id].now();
        if names
            .get("store.db")
            .is_some_and(|entry| files.label(*entry) == MAIN)
        {
            assert!(
                verify_old_store_group(&names, files, spec.expected, cache),
                "{context}\nformal quarantine dir {rel_path:?} holds incomplete store.db: {description:?}"
            );
        }
    }

    let materialize = || {
        let dir = tempfile::tempdir().unwrap();
        volume.write_to(dir.path(), files);
        let paths = SiltbedPaths::from_root(dir.path());
        (dir, paths)
    };

    if let Some((rel_note, expected_bytes)) = spec.user_note_after_reconcile {
        let (_dir, paths) = materialize();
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

    let (_dir, paths) = materialize();
    match TruthStore::open_or_init(&paths) {
        Ok(store) => assert_nothing_deleted(&store, spec.backup, context),
        Err(StoreError::StoreMissing) => assert!(!paths.store_db().exists(), "{context}"),
        Err(error) => panic!("{context}\nopen: {error:?}"),
    }

    let (_dir, paths) = materialize();
    match TruthStore::init_new(&paths) {
        Ok(store) => assert_eq!(count_events(&store), 0, "{context}"),
        Err(StoreError::StoreAlreadyExists) => {}
        Err(error) => panic!("{context}\ninit: {error:?}"),
    }

    // Any store lying around may be given to another data directory.
    let (_dir, paths) = materialize();
    let mut candidates = vec![paths.store_db()];
    for dir in fs::read_dir(paths.quarantine_dir()).unwrap() {
        candidates.push(dir.unwrap().path().join("store.db"));
    }
    for candidate in candidates.iter().filter(|path| path.exists()) {
        let other = tempfile::tempdir().unwrap();
        let other = SiltbedPaths::from_root(other.path());
        if restore_backup(&other, candidate, 5_000).is_ok() {
            let store = TruthStore::open_or_init(&other).unwrap();
            assert_nothing_deleted(&store, spec.backup, context);
        }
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
    let mut cache = VerificationCache::new();
    check(start, files, &spec, &mut cache, "at the start");
    let mut checked = BTreeSet::from([start.describe(files)]);
    let mut seen = BTreeSet::from([start.describe_with_pending(files)]);
    let mut states = vec![(start.clone(), String::new())];
    for _ in 0..cut_offs {
        let mut next = Vec::new();
        for (state, history) in &states {
            for action in Action::ALL {
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path();
                state.write_to(root, files);
                start_fs_recording();
                action.run(&SiltbedPaths::from_root(root), &backup);
                let ops = take_fs_recording();

                let is_new = ops.iter().any(
                    |op| matches!(op, FsOp::Rename { to, .. } if *to == root.join("store.db")),
                );
                let bytes = if is_new {
                    fs::read(root.join("store.db")).unwrap()
                } else {
                    b"a copy that never got its name".to_vec()
                };
                let new_file = files.add(RESTORED, bytes);

                let mut volume = state.clone();
                for done in 0..=ops.len() {
                    for (choice, state) in volume.after_a_cut_off().into_iter().enumerate() {
                        if seen.insert(state.describe_with_pending(files)) {
                            let context = format!(
                                "{history}\n{action:?} ends after {done} of {ops:#?} ({choice})"
                            );
                            if checked.insert(state.describe(files)) {
                                check(&state, files, &spec, &mut cache, &context);
                            }
                            next.push((state, context));
                        }
                    }
                    if let Some(op) = ops.get(done) {
                        volume.replay(op, root, new_file);
                    }
                }
                // Nothing happened that was not recorded.
                let mut found = Vec::new();
                Volume::read_from(root, &mut Files::default())
                    .walk(&mut |path, _| found.push(path.to_path_buf()));
                let mut expected_paths = Vec::new();
                volume.walk(&mut |path, _| expected_paths.push(path.to_path_buf()));
                assert_eq!(found, expected_paths, "{history}\n{action:?}");
            }
        }
        states = next;
    }
    checked.len()
}

#[test]
fn m2b_03_no_series_of_power_failures_brings_deleted_text_back() {
    let fixture = store_with_a_purge_in_its_wal();
    let expected = OldStoreExpected::from_paths(&fixture.paths);
    fs::remove_dir_all(fixture.paths.backups_dir()).unwrap();
    fs::write(fixture.paths.index_db(), b"an old index").unwrap();
    fs::write(fixture.paths.index_db_wal(), b"and its log").unwrap();
    let mut files = Files::default();
    let start = Volume::read_from(fixture.paths.root(), &mut files);
    let mut untouched = start.describe(&files);
    untouched.retain(|line| line.starts_with("quarantine/store-1000/"));
    assert_eq!(untouched.len(), 2);

    let states = explore(&start, &mut files, &expected, &untouched, None, CUT_OFFS);
    assert!(states > 300, "only {states} states");
}

#[test]
fn m2b_22_links_that_someone_else_made_stay_through_all_failures() {
    let fixture = store_with_a_purge_in_its_wal();
    let expected = OldStoreExpected::from_paths(&fixture.paths);
    fs::remove_dir_all(fixture.paths.backups_dir()).unwrap();
    for name in ["manual", "store-old", "store-7-", ".store-7-copy"] {
        let dir = fixture.paths.quarantine_dir().join(name);
        fs::create_dir(&dir).unwrap();
        fs::hard_link(fixture.paths.store_db(), dir.join("store.db")).unwrap();
        fs::write(dir.join("store.db-wal"), b"not the same file").unwrap();
    }
    let mut files = Files::default();
    let start = Volume::read_from(fixture.paths.root(), &mut files);
    let mut untouched = start.describe(&files);
    untouched.retain(|line| line.starts_with("quarantine/"));
    assert_eq!(untouched.len(), 15);

    explore(&start, &mut files, &expected, &untouched, None, 1);
}

#[test]
fn unreachable_directory_is_not_counted_as_intact_old_store() {
    let fixture = store_with_a_purge_in_its_wal();
    let expected = OldStoreExpected::from_paths(&fixture.paths);
    fs::remove_dir_all(fixture.paths.backups_dir()).unwrap();
    let mut files = Files::default();
    let mut volume = Volume::read_from(fixture.paths.root(), &mut files);
    let root = fixture.paths.root();

    start_fs_recording();
    TruthStore::quarantine(&fixture.paths, 4_000).unwrap();
    let ops = take_fs_recording();
    for op in ops {
        // Simulate missing `fsync(quarantine/)` so quarantine dir creation/rename can be lost.
        if op != FsOp::FsyncDir(fixture.paths.quarantine_dir()) {
            volume.replay(&op, root, 0);
        }
    }

    let lost_state = volume
        .after_a_power_failure()
        .into_iter()
        .find(|v| !v.describe(&files).iter().any(|line| line.contains(MAIN)))
        .expect("expected a power-failure state where old main is unreachable");
    let mut cache = VerificationCache::new();
    assert!(
        !has_reachable_intact_old_store(&lost_state, &files, &expected, &mut cache),
        "unreachable directory in volume.dirs must not satisfy intact old store check"
    );
}

#[test]
fn undo_quarantine_kill_retry_power_failure_and_user_note_recovery() {
    let fixture = store_with_a_purge_in_its_wal();
    let expected = OldStoreExpected::from_paths(&fixture.paths);
    fs::remove_dir_all(fixture.paths.backups_dir()).unwrap();
    let root = fixture.paths.root();
    let qdir = fixture.paths.quarantine_dir().join("store-4000-1");
    fs::create_dir(&qdir).unwrap();
    for name in ["store.db", "store.db-wal", "store.db-shm"] {
        fs::hard_link(root.join(name), qdir.join(name)).unwrap();
    }
    fs::write(qdir.join("user-note.txt"), b"keep-me").unwrap();

    let mut files = Files::default();
    let mut vol = Volume::read_from(root, &mut files);

    // First attempt: killed immediately after renaming formal dir to `.undo-...` before fsync.
    start_fs_recording();
    reconcile_quarantine(&fixture.paths).unwrap();
    let ops = take_fs_recording();
    let mut renamed_to = None;
    for op in &ops {
        vol.replay(op, root, 0);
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
    // and must return user-note.txt to `quarantine/store-4000-1/user-note.txt`.
    let retry_dir = tempfile::tempdir().unwrap();
    vol.write_to(retry_dir.path(), &files);
    let retry_paths = SiltbedPaths::from_root(retry_dir.path());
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
    // formal directory `quarantine/store-4000-1` must never appear with `store.db` but no WAL.
    for op in &retry_ops {
        if matches!(op, FsOp::RemoveFile(p) if p.ends_with("store.db")) {
            break;
        }
        vol.replay(op, retry_dir.path(), 0);
    }
    let formal = Path::new("quarantine/store-4000-1");
    let mut cache = VerificationCache::new();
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
        fs::read(retry_paths.root().join(formal).join("user-note.txt")).unwrap(),
        b"keep-me"
    );
    assert!(!retry_paths.root().join(formal).join("store.db").exists());
}

#[test]
fn undo_quarantine_with_user_note_preserves_file_and_formal_integrity() {
    let fixture = store_with_a_purge_in_its_wal();
    let expected = OldStoreExpected::from_paths(&fixture.paths);
    fs::remove_dir_all(fixture.paths.backups_dir()).unwrap();
    let root = fixture.paths.root();
    let qdir = fixture.paths.quarantine_dir().join("store-4000");
    fs::create_dir(&qdir).unwrap();
    for name in ["store.db", "store.db-wal", "store.db-shm"] {
        fs::hard_link(root.join(name), qdir.join(name)).unwrap();
    }
    fs::write(qdir.join("user-note.txt"), b"keep-me").unwrap();

    let mut files = Files::default();
    let start = Volume::read_from(root, &mut files);
    let mut untouched = start.describe(&files);
    untouched.retain(|line| line.starts_with("quarantine/store-1000/"));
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
fn kill_retry_then_power_failure_keeps_created_dirs_and_deleted_restore_temp() {
    // 1. Root dir created, killed before syncing parent, retry succeeds, then power failure:
    //    `root` must survive in its parent directory.
    {
        let outer = tempfile::tempdir().unwrap();
        let mut files = Files::default();
        let mut vol = Volume::read_from(outer.path(), &mut files);
        let root = outer.path().join("root");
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
                state.dir(Path::new("root")).is_some(),
                "power failure after retry lost root dir: {:?}",
                state.describe(&files)
            );
        }
    }

    // 2. `backups/` created, killed before syncing `root`, retry `create_backup` succeeds, then
    //    power failure: `backups/` must survive in `root`.
    {
        let outer = tempfile::tempdir().unwrap();
        let root = outer.path().join("root");
        let paths = SiltbedPaths::from_root(&root);
        let truth = TruthStore::open_or_init(&paths).unwrap();
        let mut files = Files::default();
        let mut vol = Volume::read_from(&root, &mut files);
        fs::create_dir(paths.backups_dir()).unwrap();
        vol.replay(&FsOp::CreateDir(paths.backups_dir()), &root, 0);

        start_fs_recording();
        let outcome = create_backup(&truth, &paths, 5_000).unwrap();
        assert!(matches!(outcome, crate::BackupOutcome::Created(_)));
        let ops = take_fs_recording();
        for op in &ops {
            if matches!(op, FsOp::FsyncDir(p) if p.starts_with(&root)) {
                vol.replay(op, &root, 0);
            }
        }
        for state in vol.after_a_power_failure() {
            assert!(
                state.dir(Path::new("backups")).is_some(),
                "power failure after backup retry lost backups/ dir: {:?}",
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
