// RED regressions for migration audit defects. Test-only.

use zet_blocks::Store;

fn temp_db(name: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "zet-blocks-{name}-{}-{:?}-{nanos}.sqlite",
        std::process::id(),
        std::thread::current().id()
    ))
}

#[test]
fn legacy_exit_status_migration_preserves_zero_and_nonzero() {
    let path = temp_db("legacy-exit-status");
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
                cwd         TEXT NOT NULL DEFAULT '',
                duration_ms INTEGER NOT NULL DEFAULT 0
            )",
            (),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO blocks (session, command, output, exit_code, cwd, duration_ms)
             VALUES ('s1', 'echo ok', 'ok\n', 0, '/tmp', 3)",
            (),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO blocks (session, command, output, exit_code, cwd, duration_ms)
             VALUES ('s1', 'false', 'bad\n', 7, '/tmp', 4)",
            (),
        )
        .unwrap();
    }

    let store = Store::open(path.to_str().unwrap()).unwrap();
    let blocks = store.list("s1").unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].exit_status, zet_blocks::ExitStatus::Legacy(0));
    assert_eq!(blocks[0].exit_status, zet_blocks::ExitStatus::Legacy(0));
    assert_eq!(blocks[1].exit_status, zet_blocks::ExitStatus::Legacy(7));
    assert_eq!(blocks[1].exit_status, zet_blocks::ExitStatus::Legacy(7));
    assert!(store
        .replay("s1")
        .unwrap()
        .contains("[exit 0 (legacy/unverified), 3ms (legacy/unverified)]"));
    assert!(store
        .replay("s1")
        .unwrap()
        .contains("[exit 7 (legacy/unverified), 4ms (legacy/unverified)]"));

    drop(store);
    let store = Store::open(path.to_str().unwrap()).unwrap();
    let blocks = store.list("s1").unwrap();
    assert_eq!(blocks[0].exit_status, zet_blocks::ExitStatus::Legacy(0));
    assert_eq!(blocks[1].exit_status, zet_blocks::ExitStatus::Legacy(7));
    drop(store);

    let _ = std::fs::remove_file(&path);
}

#[test]
fn legacy_mission_links_survive_migration_and_reopen() {
    let path = temp_db("legacy-mission-links");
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
                cwd         TEXT NOT NULL DEFAULT '',
                duration_ms INTEGER NOT NULL DEFAULT 0
            )",
            (),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO blocks (session, command, output, exit_code, cwd, duration_ms)
             VALUES ('s1', 'echo legacy', 'legacy\n', 5, '/tmp', 7)",
            (),
        )
        .unwrap();
    }

    let store = Store::open(path.to_str().unwrap()).unwrap();
    let block_id = store.list("s1").unwrap()[0].id;
    let mission_id = store.create_mission("M", "").unwrap();
    assert!(store
        .link_command(mission_id, block_id, "s1", "user")
        .unwrap());

    let cmds = store.mission_commands(mission_id).unwrap();
    assert_eq!(cmds.len(), 1);
    assert!(cmds[0].available);
    assert_eq!(
        store
            .mission_command_block(block_id, "s1")
            .unwrap()
            .unwrap()
            .exit_status,
        zet_blocks::ExitStatus::Legacy(5)
    );

    drop(store);
    let store = Store::open(path.to_str().unwrap()).unwrap();
    let mission = store.get_mission(mission_id).unwrap().unwrap();
    assert_eq!(mission.title, "M");
    let cmds = store.mission_commands(mission_id).unwrap();
    assert_eq!(cmds.len(), 1);
    assert!(cmds[0].available);
    let block = store
        .mission_command_block(block_id, "s1")
        .unwrap()
        .unwrap();
    assert_eq!(block.cwd.to_string(), "legacy/unverified: /tmp");
    assert_eq!(block.exit_status, zet_blocks::ExitStatus::Legacy(5));
    assert_eq!(block.exit_status, zet_blocks::ExitStatus::Legacy(5));

    drop(store);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn migration_rolls_back_exit_status_when_later_init_fails() {
    let path = temp_db("migration-rollback");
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
        conn.execute("CREATE TABLE idx_mission_commands_mission (x INTEGER)", ())
            .unwrap();
    }

    let result = Store::open(path.to_str().unwrap());
    assert!(result.is_err(), "expected later schema init failure");
    drop(result);

    let conn = rusqlite::Connection::open(&path).unwrap();
    let mut stmt = conn.prepare("PRAGMA table_info(blocks)").unwrap();
    let columns: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(!columns.iter().any(|c| c == "cwd_status"));
    assert!(!columns.iter().any(|c| c == "command_status"));
    assert!(!columns.iter().any(|c| c == "git_branch_status"));
    assert!(
        !columns.iter().any(|c| c == "exit_status"),
        "exit_status leaked after failed migration: {columns:?}"
    );

    let _ = std::fs::remove_file(&path);
}

// RED: an older writer that only knows the pre-migration columns can still
// append after migration; its row stays readable as legacy provenance.
#[test]
fn old_writer_after_migration_remains_readable() {
    let path = temp_db("old-writer-after-migration");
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
                cwd         TEXT NOT NULL DEFAULT '',
                duration_ms INTEGER NOT NULL DEFAULT 0
            )",
            (),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO blocks (session, command, output, exit_code, cwd, duration_ms)
             VALUES ('s1', 'echo old', 'old\\n', 5, '/tmp', 7)",
            (),
        )
        .unwrap();
    }

    let store = zet_blocks::Store::open(path.to_str().unwrap()).unwrap();
    assert_eq!(store.list("s1").unwrap().len(), 1);
    drop(store);

    // Simulate an old writer that inserts only the legacy columns. The
    // migrated schema keeps exit_status non-null with a 'legacy' default.
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO blocks (session, command, output, exit_code, cwd, duration_ms)
             VALUES ('s1', 'echo newer-old', 'newer\\n', 9, '/tmp', 11)",
            (),
        )
        .unwrap();
    }

    let store = zet_blocks::Store::open(path.to_str().unwrap()).unwrap();
    let blocks = store.list("s1").unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[1].cwd.to_string(), "legacy/unverified: /tmp");
    assert_eq!(blocks[1].exit_status, zet_blocks::ExitStatus::Legacy(9));
    drop(store);

    let _ = std::fs::remove_file(&path);
}

// RED: two concurrent migrators of the same legacy database must both
// succeed and leave the migrated rows intact.
#[test]
fn concurrent_legacy_migration_succeeds() {
    let path = temp_db("concurrent-legacy-migration");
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
                cwd         TEXT NOT NULL DEFAULT '',
                duration_ms INTEGER NOT NULL DEFAULT 0
            )",
            (),
        )
        .unwrap();
        for code in [0i32, 7] {
            conn.execute(
                "INSERT INTO blocks (session, command, output, exit_code, cwd, duration_ms)
                 VALUES ('s1', 'echo x', 'x\\n', ?1, '/tmp', 1)",
                rusqlite::params![code],
            )
            .unwrap();
        }
    }

    let mut handles = Vec::new();
    for _ in 0..2 {
        let p = path.clone();
        handles.push(std::thread::spawn(move || {
            let store = zet_blocks::Store::open(p.to_str().unwrap()).unwrap();
            let blocks = store.list("s1").unwrap();
            assert_eq!(blocks.len(), 2);
            assert_eq!(blocks[0].cwd.to_string(), "legacy/unverified: /tmp");
            drop(store);
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }

    let store = zet_blocks::Store::open(path.to_str().unwrap()).unwrap();
    assert_eq!(store.list("s1").unwrap().len(), 2);
    drop(store);

    let _ = std::fs::remove_file(&path);
}
