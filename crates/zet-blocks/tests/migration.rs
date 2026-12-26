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
        git_branch: branch.to_string(),
        duration: zet_blocks::Duration::Observed(3),
    }
}

#[test]
fn git_branch_round_trips_through_the_store() {
    let store = Store::open_in_memory().unwrap();
    let id = store.append(&block("s1", "feat/mcp")).unwrap();
    assert_eq!(store.get(id).unwrap().git_branch, "feat/mcp");
    assert_eq!(store.list("s1").unwrap()[0].git_branch, "feat/mcp");
    assert_eq!(store.recent(5).unwrap()[0].git_branch, "feat/mcp");
    // Empty stays empty: not a repo is a normal, common case.
    let id = store.append(&block("s1", "")).unwrap();
    assert_eq!(store.get(id).unwrap().git_branch, "");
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
    assert_eq!(legacy[0].git_branch, "", "unknown branch reads back empty");

    // New rows write and read the column.
    let id = store.append(&block("new", "main")).unwrap();
    assert_eq!(store.get(id).unwrap().git_branch, "main");
    assert_eq!(store.list("new").unwrap()[0].git_branch, "main");
    // And the replayed transcript is untouched by the migration.
    assert_eq!(
        store.replay("old").unwrap(),
        "$ echo legacy\nlegacy\n[exit 0 (legacy/unverified), 7ms (legacy/unverified)]\n"
    );
    drop(store);

    // Reopening migrates again (idempotent: no error, no duplicate column).
    let store = Store::open(path.to_str().unwrap()).unwrap();
    assert_eq!(store.get(id).unwrap().git_branch, "main");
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
    let branch = store.get(id).unwrap().git_branch;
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
