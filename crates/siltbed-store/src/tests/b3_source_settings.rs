#![allow(clippy::too_many_lines)]

//! Store-layer tests for migration `0005_source_settings.sql`, upgrades from v1–v4 preserving
//! rows and enabling all three sources, corrupt `source_settings` failing closed, backup
//! verification, and backup restore merging rules (`docs/MODULES_AND_ACCESS.md` §8.2, §8.6).

use std::fs;

use rusqlite::{Connection, OpenFlags, params};
use siltbed_core::api::human::SourceSetting;
use siltbed_core::model::SourceProvider;
use siltbed_core::paths::SiltbedPaths;
use tempfile::TempDir;

use crate::backup::{
    BackupOutcome, RestoreFault, create_backup, list_backups, restore_backup,
    restore_backup_with_fault, verify_backup_file,
};
use crate::truth::{configure_connection, open_connection};
use crate::{STORE_SCHEMA_VERSION, StoreError, TruthStore};

fn make_temp_paths(prefix: &str) -> (TempDir, SiltbedPaths) {
    let dir = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in("/tmp")
        .unwrap();
    let paths = SiltbedPaths::from_root(dir.path().join("s"));
    (dir, paths)
}

fn dump_tables(conn: &Connection, tables: &[&str]) -> Vec<(String, Vec<Vec<String>>)> {
    let mut out = Vec::new();
    for &table in tables {
        let mut stmt = conn
            .prepare(&format!("SELECT * FROM {table} ORDER BY 1"))
            .unwrap();
        let col_count = stmt.column_count();
        let rows = stmt
            .query_map([], |r| {
                let mut vals = Vec::with_capacity(col_count);
                for i in 0..col_count {
                    vals.push(format!("{:?}", r.get_ref(i).unwrap()));
                }
                Ok(vals)
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        out.push((table.to_owned(), rows));
    }
    out
}

fn create_populated_store_at_version(paths: &SiltbedPaths, target_version: u32) {
    fs::create_dir_all(paths.root()).unwrap();
    let conn = open_connection(
        paths.store_db(),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )
    .unwrap();
    configure_connection(&conn).unwrap();
    let migrations: [&str; 4] = [
        include_str!("../../migrations/0001_init.sql"),
        include_str!("../../migrations/0002_memory_imports.sql"),
        include_str!("../../migrations/0003_access_policy.sql"),
        include_str!("../../migrations/0004_embedding_consent.sql"),
    ];
    for sql in migrations.iter().take(target_version as usize) {
        conn.execute_batch(sql).unwrap();
    }

    let hmac = [0x42u8; 32];
    let hash32 = [0x99u8; 32];
    conn.execute(
        "INSERT INTO meta(key, value) VALUES
            ('store_id', 'store-v5-mig'),
            ('store_epoch', 1),
            ('device_id', 'dev-v5-mig'),
            ('tombstone_hmac_key', ?1),
            ('tombstone_count', 0)",
        params![hmac.as_slice()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projects(id, name, kind, no_egress, allow_l1_sync, created_at)
         VALUES ('p-one', 'one', 'repo', 0, 0, 1000)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO project_aliases(kind, value, project_id)
         VALUES ('cwd', '/work/one', 'p-one')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sources(id, provider, locator, fingerprint, cursor, parser_version, author_rule_version, last_ok_at)
         VALUES (1, 'claude_code', '/synthetic/s1.jsonl', 'fp1', '{\"byte_offset\":12}', 1, 1, 1500)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sessions(id, provider, native_session_id, project_id, title, cwd, started_at, last_event_at)
         VALUES ('sess-one', 'claude_code', 'nat-one', 'p-one', 'Sample', '/work/one', 1500, 1600)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO events(id, provider, dedupe_key, role, author_kind, author_basis, origin_kind, text, vendor_meta, content_hash, occurred_at, recorded_at)
         VALUES ('ev-one', 'claude_code', 'dk-one', 'user', 'human', 'origin_human', 'direct', 'Keep source migration clean.', '{}', ?1, 1550, 1560)",
        params![hash32.as_slice()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_events(session_id, event_id, ordinal, source_id, parser_version, author_rule_version, redactor_version)
         VALUES ('sess-one', 'ev-one', 0, 1, 1, 1, 1)",
        [],
    )
    .unwrap();
    conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
    conn.execute(
        "INSERT INTO memories(id, scope, project_id, lifecycle, topic_key, head_version_id, head_state, effective_version_id, effective_basis, created_at)
         VALUES ('mem-one', 'project', 'p-one', 'durable', 'sources/default', 'ver-one', 'active', 'ver-one', 'human_approved', 2000)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_versions(id, memory_id, origin_project_id, category, stance, title, body, reason, author_kind, provider, native_session_id, device_id, confidence, recorded_at, redactor_version, content_hash, dedupe_hash)
         VALUES ('ver-one', 'mem-one', 'p-one', 'decision', 'affirmed', 'Keep defaults', 'All sources enabled by default.', 'spec', 'human', 'claude_code', 'nat-one', 'dev-v5-mig', 1.0, 2000, 1, ?1, ?1)",
        params![hash32.as_slice()],
    )
    .unwrap();
    if target_version >= 2 {
        conn.execute(
            "INSERT INTO memory_imports(source, locator_hmac, content_hmac, memory_id, updated_at)
             VALUES ('claude_memory', ?1, ?1, 'mem-one', 2100)",
            params![hash32.as_slice()],
        )
        .unwrap();
    }
    if target_version >= 3 {
        conn.execute(
            "UPDATE access_policy SET agent_mode = 'write_only', require_terminal = 1, updated_at = 2200 WHERE singleton = 1",
            [],
        )
        .unwrap();
    }
    if target_version >= 4 {
        conn.execute(
            "UPDATE embedding_consent SET spec_id = ?1, endpoint = 'https://api.example.com/v1', model = 'demo', include_events = 0, revision = 3, granted_at = 2300 WHERE singleton = 1",
            params!["a".repeat(64)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO embedding_consent_projects(project_id) VALUES ('p-one')",
            [],
        )
        .unwrap();
    }
    conn.execute_batch("COMMIT;").unwrap();
    conn.pragma_update(None, "user_version", target_version)
        .unwrap();
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
}

#[test]
fn upgrade_from_v1_v2_v3_v4_to_v5_preserves_rows_and_enables_all_three_sources() {
    assert_eq!(STORE_SCHEMA_VERSION, 6);
    for from_ver in [1u32, 2, 3, 4] {
        let (_tmp, paths) = make_temp_paths(&format!("sbs5v{from_ver}"));
        create_populated_store_at_version(&paths, from_ver);

        let mut tables = vec![
            "meta",
            "projects",
            "project_aliases",
            "sources",
            "sessions",
            "events",
            "session_events",
            "memories",
            "memory_versions",
        ];
        if from_ver >= 2 {
            tables.push("memory_imports");
        }
        if from_ver >= 3 {
            tables.push("access_policy");
        }
        if from_ver >= 4 {
            tables.push("embedding_consent");
            tables.push("embedding_consent_projects");
        }

        let before = {
            let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
            assert_eq!(ro.schema_version().unwrap(), from_ver);
            let settings = ro.source_settings().unwrap();
            assert_eq!(settings.len(), 3);
            assert!(
                settings
                    .iter()
                    .all(|s| s.enabled && s.root_dir.is_none() && s.updated_at == 0)
            );
            assert_eq!(list_backups(&paths).unwrap(), vec![]);
            dump_tables(ro.connection(), &tables)
        };

        let upgraded = TruthStore::open_or_init_at(&paths, 1_700_000_000_500).unwrap();
        assert_eq!(upgraded.schema_version().unwrap(), STORE_SCHEMA_VERSION);
        assert_eq!(dump_tables(upgraded.connection(), &tables), before);
        let settings = upgraded.source_settings().unwrap();
        assert_eq!(
            settings,
            vec![
                SourceSetting::default_for("claude_code"),
                SourceSetting::default_for("codex"),
                SourceSetting::default_for("antigravity"),
            ]
        );
        for p in SourceProvider::ALL {
            assert!(upgraded.is_source_enabled(p.as_str()).unwrap());
        }
        drop(upgraded);

        let backups = list_backups(&paths).unwrap();
        assert_eq!(backups.len(), 1);
        let verified = verify_backup_file(&backups[0].path, None, Some(from_ver)).unwrap();
        assert_eq!(verified.schema_version, from_ver);
    }
}

#[test]
fn corrupt_or_missing_source_settings_table_returns_error_instead_of_defaults() {
    let (_tmp, paths) = make_temp_paths("sbs5cor");
    let store = TruthStore::open_or_init_at(&paths, 1_000).unwrap();
    drop(store);

    // Case 1: Invalid enabled value inserted bypassing CHECK.
    {
        let conn = open_connection(paths.store_db(), OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
        conn.execute_batch("PRAGMA ignore_check_constraints = ON;")
            .unwrap();
        conn.execute(
            "INSERT INTO source_settings(provider, enabled, root_dir, updated_at)
             VALUES ('codex', 2, NULL, 10)",
            [],
        )
        .unwrap();
    }
    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    assert!(matches!(
        ro.source_settings(),
        Err(StoreError::CorruptData {
            context: "source_settings.enabled"
        })
    ));
    // Even querying another provider (`claude_code`) must fail closed!
    assert!(ro.is_source_enabled("claude_code").is_err());
    // Unknown provider must fail closed!
    assert!(ro.is_source_enabled("unknown_vendor").is_err());
    drop(ro);

    // Case 2: Table dropped while user_version stays 5.
    {
        let conn = open_connection(paths.store_db(), OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
        conn.execute_batch("DROP TABLE source_settings;").unwrap();
    }
    let ro2 = TruthStore::open_read_only(&paths.store_db()).unwrap();
    assert!(ro2.source_settings().is_err());
    assert!(ro2.is_source_enabled("claude_code").is_err());
    assert!(ro2.is_source_enabled("codex").is_err());
    assert!(ro2.is_source_enabled("antigravity").is_err());
}

#[test]
fn restore_backup_merges_source_settings_per_section_8_2() {
    let (_tmp, paths) = make_temp_paths("sbs5rst");
    let mut store = TruthStore::open_or_init_at(&paths, 1_000).unwrap();

    // Backup state:
    // - claude_code: disabled, root_dir = /bak/claude
    // - codex:       enabled,  root_dir = /bak/codex
    // - antigravity: enabled,  root_dir = None
    store
        .set_source_setting(
            SourceProvider::ClaudeCode,
            Some(false),
            Some(Some("/bak/claude")),
            1_010,
        )
        .unwrap();
    store
        .set_source_setting(
            SourceProvider::Codex,
            Some(true),
            Some(Some("/bak/codex")),
            1_020,
        )
        .unwrap();
    let BackupOutcome::Created(bak) = create_backup(&store, &paths, 1_700_000_001_000).unwrap()
    else {
        panic!("expected backup created");
    };

    // Current state before restore:
    // - claude_code: enabled,  root_dir = /cur/claude
    // - codex:       disabled, root_dir = None
    // - antigravity: enabled,  root_dir = /cur/agy
    store
        .set_source_setting(
            SourceProvider::ClaudeCode,
            Some(true),
            Some(Some("/cur/claude")),
            1_030,
        )
        .unwrap();
    store
        .set_source_setting(SourceProvider::Codex, Some(false), Some(None), 1_040)
        .unwrap();
    store
        .set_source_setting(
            SourceProvider::Antigravity,
            Some(true),
            Some(Some("/cur/agy")),
            1_050,
        )
        .unwrap();
    drop(store);

    // Expected merge:
    // - claude_code: disabled (from backup), dir = /cur/claude (from current)
    // - codex:       disabled (from current), dir = None (from current)
    // - antigravity: enabled (both enabled), dir = /cur/agy (from current)
    let report = restore_backup(&paths, &bak.path, 1_700_000_002_000).unwrap();
    assert_eq!(report.disabled_sources, vec!["claude_code", "codex"]);

    let restored = TruthStore::open_or_init_at(&paths, 1_700_000_002_100).unwrap();
    let settings = restored.source_settings().unwrap();
    let get = |p: &str| settings.iter().find(|s| s.provider == p).unwrap().clone();
    assert!(!get("claude_code").enabled);
    assert_eq!(get("claude_code").root_dir.as_deref(), Some("/cur/claude"));
    assert!(!get("codex").enabled);
    assert_eq!(get("codex").root_dir, None);
    assert!(get("antigravity").enabled);
    assert_eq!(get("antigravity").root_dir.as_deref(), Some("/cur/agy"));
}

#[test]
fn restore_backup_disables_all_three_when_current_unreadable_or_missing_or_interrupted() {
    let (_tmp, paths) = make_temp_paths("sbs5rcr");
    let store = TruthStore::open_or_init_at(&paths, 1_000).unwrap();
    let BackupOutcome::Created(bak) = create_backup(&store, &paths, 1_700_000_010_000).unwrap()
    else {
        panic!("expected backup");
    };
    drop(store);

    // Case 1: Current store's `source_settings` table is dropped -> restore MUST still succeed,
    // failing closed with all three sources disabled.
    {
        let conn = open_connection(paths.store_db(), OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
        conn.execute_batch("DROP TABLE source_settings;").unwrap();
    }
    let report = restore_backup(&paths, &bak.path, 1_700_000_011_000).unwrap();
    assert_eq!(
        report.disabled_sources,
        vec!["claude_code", "codex", "antigravity"]
    );
    let restored = TruthStore::open_or_init_at(&paths, 1_700_000_011_100).unwrap();
    for s in restored.source_settings().unwrap() {
        assert!(!s.enabled, "expected {} disabled", s.provider);
        assert_eq!(s.root_dir, None);
    }
    drop(restored);

    // Case 2: Fresh directory with no current store.db -> all three disabled.
    let (_tmp2, empty_paths) = make_temp_paths("sbs5emp");
    let report2 = restore_backup(&empty_paths, &bak.path, 1_700_000_012_000).unwrap();
    assert_eq!(
        report2.disabled_sources,
        vec!["claude_code", "codex", "antigravity"]
    );
    let restored2 = TruthStore::open_or_init_at(&empty_paths, 1_700_000_012_100).unwrap();
    assert!(
        restored2
            .source_settings()
            .unwrap()
            .iter()
            .all(|s| !s.enabled && s.root_dir.is_none())
    );
    drop(restored2);

    // Case 3: Interrupted restore after quarantine -> retry still leaves all three disabled.
    let (_tmp3, crash_paths) = make_temp_paths("sbs5csh");
    let store3 = TruthStore::open_or_init_at(&crash_paths, 1_000).unwrap();
    let BackupOutcome::Created(bak3) =
        create_backup(&store3, &crash_paths, 1_700_000_013_000).unwrap()
    else {
        panic!("expected backup");
    };
    drop(store3);
    assert!(
        restore_backup_with_fault(
            &crash_paths,
            &bak3.path,
            1_700_000_014_000,
            Some(RestoreFault::CrashAfterQuarantine),
        )
        .is_err()
    );
    let report3 = restore_backup(&crash_paths, &bak3.path, 1_700_000_015_000).unwrap();
    assert_eq!(
        report3.disabled_sources,
        vec!["claude_code", "codex", "antigravity"]
    );
    let restored3 = TruthStore::open_or_init_at(&crash_paths, 1_700_000_015_100).unwrap();
    assert!(
        restored3
            .source_settings()
            .unwrap()
            .iter()
            .all(|s| !s.enabled && s.root_dir.is_none())
    );
}

#[test]
fn restore_old_v4_backup_treats_absent_source_settings_as_defaults_merged_with_current() {
    let (_tmp, paths) = make_temp_paths("sbs5v4b");
    create_populated_store_at_version(&paths, 4);

    // Open upgrades to v5 and creates a pre-upgrade v4 backup automatically.
    let mut store = TruthStore::open_or_init_at(&paths, 1_700_000_020_000).unwrap();
    let backups = list_backups(&paths).unwrap();
    assert_eq!(backups.len(), 1);
    let v4_backup = backups[0].clone();
    assert_eq!(
        verify_backup_file(&v4_backup.path, None, Some(4))
            .unwrap()
            .schema_version,
        4
    );

    // Disable codex and set custom dir on claude_code in current v5 store.
    store
        .set_source_setting(SourceProvider::Codex, Some(false), None, 1_700_000_021_000)
        .unwrap();
    store
        .set_source_setting(
            SourceProvider::ClaudeCode,
            Some(true),
            Some(Some("/cur/custom-claude")),
            1_700_000_022_000,
        )
        .unwrap();
    drop(store);

    let report = restore_backup(&paths, &v4_backup.path, 1_700_000_023_000).unwrap();
    assert_eq!(report.disabled_sources, vec!["codex"]);

    let restored = TruthStore::open_or_init_at(&paths, 1_700_000_023_100).unwrap();
    assert_eq!(restored.schema_version().unwrap(), STORE_SCHEMA_VERSION);
    let settings = restored.source_settings().unwrap();
    let get = |p: &str| settings.iter().find(|s| s.provider == p).unwrap().clone();
    assert!(get("claude_code").enabled);
    assert_eq!(
        get("claude_code").root_dir.as_deref(),
        Some("/cur/custom-claude")
    );
    assert!(!get("codex").enabled);
    assert_eq!(get("codex").root_dir, None);
    assert!(get("antigravity").enabled);
    assert_eq!(get("antigravity").root_dir, None);
}

#[test]
fn relative_root_dir_rejected_on_write_read_probe_and_backup_restore() {
    use crate::probe_source_settings;

    let (tmp, paths) = make_temp_paths("sbs5rel");
    let mut store = TruthStore::open_or_init_at(&paths, 1_000).unwrap();

    // Positive control: absolute path works on write, read, probe, and backup.
    store
        .set_source_setting(
            SourceProvider::ClaudeCode,
            Some(true),
            Some(Some("/abs/claude")),
            1_010,
        )
        .unwrap();
    let probed_ok = probe_source_settings(&paths).unwrap().unwrap();
    assert_eq!(
        probed_ok
            .iter()
            .find(|s| s.provider == "claude_code")
            .unwrap()
            .root_dir
            .as_deref(),
        Some("/abs/claude")
    );
    let BackupOutcome::Created(good_bak) =
        create_backup(&store, &paths, 1_700_000_030_000).unwrap()
    else {
        panic!("expected backup");
    };

    // Write rejection: non-absolute paths return UnsafePath via both set and atomic update.
    for bad in ["relative/claude", "./claude", "../claude", ""] {
        assert!(
            matches!(
                store
                    .set_source_setting(SourceProvider::Codex, Some(true), Some(Some(bad)), 1_020,),
                Err(StoreError::UnsafePath {
                    context: "source_settings.root_dir"
                })
            ),
            "expected UnsafePath for set_source_setting({bad:?})"
        );
        assert!(
            matches!(
                store.update_source_setting_atomic(|_| -> Result<SourceSetting, ()> {
                    Ok(SourceSetting {
                        provider: "codex".into(),
                        enabled: true,
                        root_dir: Some(bad.into()),
                        updated_at: 1_021,
                    })
                }),
                Err(StoreError::UnsafePath {
                    context: "source_settings.root_dir"
                })
            ),
            "expected UnsafePath for update_source_setting_atomic({bad:?})"
        );
    }
    drop(store);

    // Inject a relative path directly into SQLite (bypassing write validation).
    {
        let conn = open_connection(paths.store_db(), OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
        conn.execute(
            "INSERT INTO source_settings(provider, enabled, root_dir, updated_at)
             VALUES ('codex', 1, 'relative/codex', 1030)
             ON CONFLICT(provider) DO UPDATE SET root_dir = excluded.root_dir",
            [],
        )
        .unwrap();
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
    }

    // Read & probe must fail closed with CorruptData for ALL providers.
    let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
    assert!(matches!(
        ro.source_settings(),
        Err(StoreError::CorruptData {
            context: "source_settings.root_dir"
        })
    ));
    assert!(matches!(
        ro.is_source_enabled("claude_code"),
        Err(StoreError::CorruptData {
            context: "source_settings.root_dir"
        })
    ));
    assert!(matches!(
        probe_source_settings(&paths),
        Err(StoreError::CorruptData {
            context: "source_settings.root_dir"
        })
    ));
    drop(ro);

    // Backup file containing a relative root_dir must be rejected by verify & restore.
    let corrupt_bak = tmp.path().join("corrupt_rel_backup.db");
    fs::copy(paths.store_db(), &corrupt_bak).unwrap();
    assert!(matches!(
        verify_backup_file(&corrupt_bak, None, None),
        Err(StoreError::StoreCorrupt {
            reason: "missing_or_corrupt_source_settings"
        })
    ));
    assert!(matches!(
        restore_backup(&paths, &corrupt_bak, 1_700_000_031_000),
        Err(StoreError::StoreCorrupt {
            reason: "missing_or_corrupt_source_settings"
        })
    ));

    // Restoring a GOOD backup over a current store whose `root_dir` is relative treats current
    // settings as unreadable (§8.2): succeeds and disables all three sources with `root_dir = None`.
    let report = restore_backup(&paths, &good_bak.path, 1_700_000_032_000).unwrap();
    assert_eq!(
        report.disabled_sources,
        vec!["claude_code", "codex", "antigravity"]
    );
    let restored = TruthStore::open_or_init_at(&paths, 1_700_000_032_100).unwrap();
    for s in restored.source_settings().unwrap() {
        assert!(!s.enabled, "expected {} disabled", s.provider);
        assert_eq!(s.root_dir, None);
    }
}

#[test]
fn probe_source_settings_creates_no_sidecars_and_handles_missing_v4_and_v5() {
    use crate::probe_source_settings;

    // 1. Missing store.db -> Ok(None), creates nothing.
    let (_tmp1, missing_paths) = make_temp_paths("sbs5pm");
    assert_eq!(probe_source_settings(&missing_paths).unwrap(), None);
    assert!(!missing_paths.root().exists());

    // 2. Pre-v5 store (v4) -> returns defaults without migrating or creating sidecars.
    let (_tmp2, v4_paths) = make_temp_paths("sbs5pv4");
    create_populated_store_at_version(&v4_paths, 4);
    let entries_before = |dir: &std::path::Path| -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    let before_v4 = entries_before(v4_paths.root());
    let probed_v4 = probe_source_settings(&v4_paths).unwrap().unwrap();
    assert_eq!(
        probed_v4,
        vec![
            SourceSetting::default_for("claude_code"),
            SourceSetting::default_for("codex"),
            SourceSetting::default_for("antigravity"),
        ]
    );
    assert_eq!(entries_before(v4_paths.root()), before_v4);
    let ro_v4 = TruthStore::open_read_only(&v4_paths.store_db()).unwrap();
    assert_eq!(ro_v4.schema_version().unwrap(), 4);
    drop(ro_v4);

    // 3. Clean checkpointed v5 store -> reads settings without leaving -wal/-shm sidecars.
    let (_tmp3, v5_paths) = make_temp_paths("sbs5pv5");
    {
        let mut store = TruthStore::open_or_init_at(&v5_paths, 1_000).unwrap();
        store
            .set_source_setting(
                SourceProvider::ClaudeCode,
                Some(false),
                Some(Some("/custom/c")),
                1_010,
            )
            .unwrap();
        assert!(store.checkpoint_wal_truncate().unwrap());
    }
    let _ = fs::remove_file(v5_paths.store_db_wal());
    let _ = fs::remove_file(v5_paths.root().join("store.db-shm"));
    let before_v5 = entries_before(v5_paths.root());
    let probed_v5 = probe_source_settings(&v5_paths).unwrap().unwrap();
    let claude = probed_v5
        .iter()
        .find(|s| s.provider == "claude_code")
        .unwrap();
    assert!(!claude.enabled);
    assert_eq!(claude.root_dir.as_deref(), Some("/custom/c"));
    assert_eq!(entries_before(v5_paths.root()), before_v5);
}
