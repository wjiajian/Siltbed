//! Every state that can be left behind when a store is quarantined, restored or put back and the
//! call is cut off, and every state that the next cut-off calls can make of that (§3.11).
//!
//! The file operations of one call are recorded and replayed on a model of the directories. The
//! model knows which changes to a directory were synced. A power failure keeps those, and any
//! selection of the others. A killed process leaves all changes in place, but the ones that were not
//! synced can still be lost to a power failure during a later call.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use siltbed_core::paths::SiltbedPaths;

use super::m2b_safety::{Home, count_events, store_with_a_purge_in_its_wal};
use crate::backup::{
    FsOp, RestoreFault, reconcile_quarantine, restore_backup_with_fault, start_fs_recording,
    take_fs_recording, verify_backup_file,
};
use crate::{StoreError, TruthStore, restore_backup};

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
        self.0.push((label, bytes));
        self.0.len() - 1
    }

    fn label(&self, entry: Entry) -> &'static str {
        match entry {
            Entry::Dir(_) => "dir",
            Entry::File(file) => self.0[file].0,
        }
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

fn check(volume: &Volume, files: &Files, backup: &Backup, untouched: &[String], context: &str) {
    let description = volume.describe(files);
    for line in untouched {
        assert!(description.contains(line), "{context}\nlost {line}");
    }

    // The old store is somewhere, and in one piece.
    let is_in_one_piece = volume.dirs.iter().any(|dir| {
        let names = dir.now();
        let label = |name| names.get(name).map(|entry| files.label(*entry));
        label("store.db") == Some(MAIN) && label("store.db-wal") == Some(WAL)
    });
    assert!(is_in_one_piece, "{context}");

    let materialize = || {
        let dir = tempfile::tempdir().unwrap();
        volume.write_to(dir.path(), files);
        let paths = SiltbedPaths::from_root(dir.path());
        (dir, paths)
    };

    let (_dir, paths) = materialize();
    match TruthStore::open_or_init(&paths) {
        Ok(store) => assert_nothing_deleted(&store, backup, context),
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
            assert_nothing_deleted(&store, backup, context);
        }
    }
}

/// Go through all states that up to `cut_offs` calls in a row can leave.
fn explore(start: &Volume, files: &mut Files, untouched: &[String], cut_offs: usize) -> usize {
    let backup = backup_of_another_store();
    check(start, files, &backup, untouched, "at the start");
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
                                check(&state, files, &backup, untouched, &context);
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
                let mut expected = Vec::new();
                volume.walk(&mut |path, _| expected.push(path.to_path_buf()));
                assert_eq!(found, expected, "{history}\n{action:?}");
            }
        }
        states = next;
    }
    checked.len()
}

#[test]
fn m2b_03_no_series_of_power_failures_brings_deleted_text_back() {
    let fixture = store_with_a_purge_in_its_wal();
    fs::remove_dir_all(fixture.paths.backups_dir()).unwrap();
    fs::write(fixture.paths.index_db(), b"an old index").unwrap();
    fs::write(fixture.paths.index_db_wal(), b"and its log").unwrap();
    let mut files = Files::default();
    let start = Volume::read_from(fixture.paths.root(), &mut files);
    let mut untouched = start.describe(&files);
    untouched.retain(|line| line.starts_with("quarantine/store-1000/"));
    assert_eq!(untouched.len(), 2);

    let states = explore(&start, &mut files, &untouched, CUT_OFFS);
    assert!(states > 300, "only {states} states");
}

#[test]
fn m2b_22_links_that_someone_else_made_stay_through_all_failures() {
    let fixture = store_with_a_purge_in_its_wal();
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

    explore(&start, &mut files, &untouched, 1);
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
