// Schema evolution: databases in the wild predate `git_branch`, and
// `CREATE TABLE IF NOT EXISTS` will not add a column to them. Opening
// one must migrate it, exactly once, without touching its rows.

use zet_blocks::{Block, Store};

fn temp_db(name: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "zet-blocks-{name}-{}-{nanos}.sqlite",
        std::process::id()
    ))
}

/// The schema before git_branch existed, written with raw SQL so the
/// test does not depend on Store having grown it.
fn write_old_schema(path: &std::path::Path) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute(
        "CREATE TABLE blocks (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            session     TEXT NOT NULL,
            command     TEXT NOT NULL,
            output      TEXT NOT NULL DEFAULT '',
            exit_code   INTEGER NOT NULL DEFAULT 0,
            cwd         TEXT NOT NULL DEFAULT '',
            duration_ms INTEGER NOT NULL DEFAULT 0
        )",
        (),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO blocks (session, command, output, exit_code, cwd, duration_ms)
         VALUES ('old', 'echo legacy', 'legacy\n', 0, '/tmp', 7)",
        (),
    )
    .unwrap();
}

fn block(session: &str, branch: &str) -> Block {
    Block {
        id: 0,
        session: session.to_string(),
        command: "echo hi".to_string(),
        output: "hi\n".to_string(),
        exit_status: zet_blocks::ExitStatus::Known(0),
        cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
        command_provenance: zet_blocks::CommandProvenance::Unknown,
        git_branch: zet_blocks::GitBranch::Legacy(branch.to_string()),
        duration: zet_blocks::Duration::Observed(3),
    }
}

#[test]
fn git_branch_round_trips_through_the_store() {
    let store = Store::open_in_memory().unwrap();
    let id = store.append(&block("s1", "feat/mcp")).unwrap();
    assert_eq!(
        store.get(id).unwrap().git_branch,
        zet_blocks::GitBranch::Legacy("feat/mcp".into())
    );
    assert_eq!(
        store.list("s1").unwrap()[0].git_branch,
        zet_blocks::GitBranch::Legacy("feat/mcp".into())
    );
    assert_eq!(
        store.recent(5).unwrap()[0].git_branch,
        zet_blocks::GitBranch::Legacy("feat/mcp".into())
    );
    // Empty stays empty: not a repo is a normal, common case.
    let id = store.append(&block("s1", "")).unwrap();
    assert_eq!(
        store.get(id).unwrap().git_branch,
        zet_blocks::GitBranch::Unknown
    );
}

#[test]
fn old_database_migrates_on_open_and_keeps_its_rows() {
    let path = temp_db("migrate");
    let _ = std::fs::remove_file(&path);
    write_old_schema(&path);

    let store = Store::open(path.to_str().unwrap()).unwrap();
    // Pre-existing row survives, now readable through the new schema.
    let legacy = store.list("old").unwrap();
    assert_eq!(legacy.len(), 1);
    assert_eq!(legacy[0].command, "echo legacy");
    assert_eq!(legacy[0].duration, zet_blocks::Duration::Legacy(7));
    assert_eq!(legacy[0].git_branch, zet_blocks::GitBranch::Unknown);

    // New rows write and read the column.
    let id = store.append(&block("new", "main")).unwrap();
    assert_eq!(
        store.get(id).unwrap().git_branch,
        zet_blocks::GitBranch::Legacy("main".into())
    );
    assert_eq!(
        store.list("new").unwrap()[0].git_branch,
        zet_blocks::GitBranch::Legacy("main".into())
    );
    // And the replayed transcript is untouched by the migration.
    assert_eq!(
        store.replay("old").unwrap(),
        "[command unknown] $ echo legacy\nlegacy\n[exit 0 (legacy/unverified), 7ms (legacy/unverified)]\n"
    );
    drop(store);

    // Reopening migrates again (idempotent: no error, no duplicate column).
    let store = Store::open(path.to_str().unwrap()).unwrap();
    assert_eq!(
        store.get(id).unwrap().git_branch,
        zet_blocks::GitBranch::Legacy("main".into())
    );
    drop(store);
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn branch_text_goes_through_the_scrub() {
    // Not a secret in practice, but it is arbitrary user text and append
    // is the one place rows are written.
    let store = Store::open_in_memory().unwrap();
    let id = store
        .append(&block(
            "s1",
            "leak/sk-or-v1-abcdefghijklmnopqrstuvwxyz0123456789",
        ))
        .unwrap();
    let branch = store.get(id).unwrap().git_branch.to_string();
    assert!(!branch.contains("sk-or-v1-"), "leaked: {branch}");
    assert!(branch.contains("[REDACTED]"), "{branch}");
}

#[test]
fn missing_required_index_is_recreated_on_open() {
    let path = temp_db("missing-required-index");
    let _ = std::fs::remove_file(&path);
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "CREATE TABLE blocks (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                session     TEXT NOT NULL,
                command     TEXT NOT NULL,
                output      TEXT NOT NULL DEFAULT '',
                exit_code   INTEGER NOT NULL DEFAULT 0,
                exit_status TEXT NOT NULL DEFAULT 'legacy',
                cwd         TEXT NOT NULL DEFAULT '',
                git_branch  TEXT NOT NULL DEFAULT '',
                duration_ms INTEGER NOT NULL DEFAULT 0
            )",
            (),
        )
        .unwrap();
        conn.execute("DROP INDEX IF EXISTS idx_blocks_session", ())
            .unwrap();
    }
    let store = Store::open(path.to_str().unwrap()).unwrap();
    assert_eq!(store.count("s1").unwrap(), 0);
    drop(store);

    let conn = rusqlite::Connection::open(&path).unwrap();
    let exists: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='index' AND name='idx_blocks_session'",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);
    assert!(exists, "required index was not recreated");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn missing_required_table_is_created_on_open() {
    let path = temp_db("missing-required-table");
    let _ = std::fs::remove_file(&path);
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "CREATE TABLE blocks (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                session     TEXT NOT NULL,
                command     TEXT NOT NULL,
                output      TEXT NOT NULL DEFAULT '',
                exit_code   INTEGER NOT NULL DEFAULT 0,
                exit_status TEXT NOT NULL DEFAULT 'legacy',
                cwd         TEXT NOT NULL DEFAULT '',
                git_branch  TEXT NOT NULL DEFAULT '',
                duration_ms INTEGER NOT NULL DEFAULT 0
            )",
            (),
        )
        .unwrap();
    }
    let store = Store::open(path.to_str().unwrap()).unwrap();
    let mission_id = store.create_mission("M", "").unwrap();
    assert!(mission_id > 0);
    drop(store);

    let conn = rusqlite::Connection::open(&path).unwrap();
    let exists: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='missions'",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);
    assert!(exists, "required table was not created");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn blocked_legacy_migration_fails_fast_under_contention() {
    use std::time::{Duration, Instant};

    let path = temp_db("blocked-legacy-migration");
    let _ = std::fs::remove_file(&path);
    write_old_schema(&path);

    let blocker = rusqlite::Connection::open(&path).unwrap();
    blocker.execute("BEGIN IMMEDIATE", []).unwrap();

    let started = Instant::now();
    let result = Store::open_with_busy_timeout(path.to_str().unwrap(), Duration::from_millis(0));
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(1000),
        "blocked migration did not return promptly: {elapsed:?}"
    );
    assert!(
        result.is_err(),
        "migration requiring write lock should fail under contention"
    );

    drop(blocker);

    let store = Store::open(path.to_str().unwrap()).unwrap();
    assert_eq!(store.list("old").unwrap().len(), 1);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn cwd_provenance_current_schema_upgrade_and_reopen() {
    let path = temp_db("cwd");
    // Keep all other columns, tables and indexes current to exercise
    // the schema fast path when only cwd_status is missing.
    let mut sample = block("s", "");
    sample.cwd = zet_blocks::Cwd::ProcessAtPump("/old".into());
    {
        let store = Store::open(path.to_str().unwrap()).unwrap();
        store.append(&sample).unwrap();
        sample.cwd = zet_blocks::Cwd::Unknown;
        store.append(&sample).unwrap();
    }
    let store = Store::open(path.to_str().unwrap()).unwrap();
    assert_eq!(
        store.get(1).unwrap().cwd,
        zet_blocks::Cwd::ProcessAtPump("/old".into())
    );
    assert_eq!(store.get(2).unwrap().cwd, zet_blocks::Cwd::Unknown);
    drop(store);

    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("ALTER TABLE blocks DROP COLUMN cwd_status")
        .unwrap();
    drop(db);
    for _ in 0..2 {
        let store = Store::open(path.to_str().unwrap()).unwrap();
        assert_eq!(
            store.get(1).unwrap().cwd.to_string(),
            "legacy/unverified: /old"
        );
        assert_eq!(store.timeline(1).unwrap()[0].cwd.to_string(), "unknown");
    }
}

#[test]
fn branch_only_upgrade_and_old_writer_keep_unverified_names() {
    let path = temp_db("branch-only");
    let open = || {
        Store::open_with_busy_timeout(path.to_str().unwrap(), std::time::Duration::from_millis(50))
            .unwrap()
    };
    open().append(&block("s", "old")).unwrap();
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("ALTER TABLE blocks DROP COLUMN git_branch_status")
        .unwrap();
    assert_eq!(
        open().get(1).unwrap().git_branch.to_string(),
        "legacy/unverified: old"
    );
    db.execute_batch(
        "INSERT INTO blocks(session,command,git_branch) VALUES ('s','x','older'),('s','y','')",
    )
    .unwrap();
    for _ in 0..2 {
        let store = open();
        assert_eq!(
            store.timeline(1).unwrap()[0].git_branch.to_string(),
            "unknown"
        );
        assert_eq!(
            store
                .mission_command_block(2, "s")
                .unwrap()
                .unwrap()
                .git_branch
                .to_string(),
            "legacy/unverified: older"
        );
    }
}

#[test]
fn queried_branch_is_scrubbed_before_storage_and_requires_pump_context() {
    use zet_blocks::{Cwd, GitBranch};
    let path = temp_db("branch-query");
    let open = || Store::open(path.to_str().unwrap()).unwrap();
    let mut sample = block("s", "");
    sample.git_branch = GitBranch::QueriedAtPump("topic/ghp_fakebranch00000000".into());
    sample.cwd = Cwd::ProcessAtPump("/project".into());
    let id = open().append(&sample).unwrap();
    let db = rusqlite::Connection::open(&path).unwrap();
    let stored: (String, String) = db
        .query_row(
            "SELECT git_branch, git_branch_status FROM blocks WHERE id=?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        stored,
        ("topic/[REDACTED]".into(), "queried_at_pump".into())
    );
    let store = open();
    let expected = GitBranch::QueriedAtPump("topic/[REDACTED]".into());
    assert_eq!(
        store.recent_commands("s", 1).unwrap()[0].git_branch,
        expected
    );
    assert_eq!(store.timeline(1).unwrap()[0].git_branch, expected);
    assert_eq!(
        store
            .mission_command_block(id, "s")
            .unwrap()
            .unwrap()
            .git_branch,
        expected
    );
    sample.cwd = Cwd::Unknown;
    let unknown = store.append(&sample).unwrap();
    assert_eq!(store.get(unknown).unwrap().git_branch, GitBranch::Unknown);
    db.execute("UPDATE blocks SET cwd_status='legacy' WHERE id=?1", [id])
        .unwrap();
    assert_eq!(store.get(id).unwrap().git_branch, GitBranch::Unknown);
    db.execute("UPDATE blocks SET cwd_status='process_at_pump', git_branch_status='unexpected' WHERE id=?1", [id]).unwrap();
    assert_eq!(store.get(id).unwrap().git_branch, GitBranch::Unknown);
}

#[test]
fn command_only_upgrade_preserves_links_and_defaults_old_writers() {
    let path = temp_db("command-only");
    let open = || {
        Store::open_with_busy_timeout(path.to_str().unwrap(), std::time::Duration::from_millis(50))
            .unwrap()
    };
    let store = open();
    let id = store.append(&block("s", "topic")).unwrap();
    let mission = store.create_mission("Review", "").unwrap();
    store.link_command(mission, id, "s", "user").unwrap();
    drop(store);
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("ALTER TABLE blocks DROP COLUMN command_status")
        .unwrap();
    drop(open());
    db.execute_batch("INSERT INTO blocks(session,command) VALUES ('s','pwd')")
        .unwrap();
    // Latest schema must open without acquiring a second writer lock.
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let store = open();
    let links = store.mission_commands(mission).unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].block_id, id);
    assert!(links[0].available);
    assert_eq!(links[0].provenance, "user");
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM blocks WHERE command_status='unknown'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        2
    );
    db.execute_batch("ROLLBACK").unwrap();
    db.execute_batch("UPDATE blocks SET command_status='unexpected'")
        .unwrap();
    assert!(store
        .timeline(2)
        .unwrap()
        .iter()
        .all(|b| b.command_provenance == zet_blocks::CommandProvenance::Unknown));
}
