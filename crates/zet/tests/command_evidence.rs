use std::{fs, path::PathBuf, process::Command};
use zet_blocks::{Recorder, Store};
use zet_term::Terminal;

struct Fixture {
    home: PathBuf,
    db: String,
    fresh: i64,
}

impl Fixture {
    fn new(case: &str) -> Self {
        Self::seed(case, None)
    }

    fn seed(case: &str, raw: Option<&str>) -> Self {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target");
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let home = (0..)
            .find_map(|index| {
                let path = root.join(format!("command-{case}-{index}"));
                match fs::create_dir(&path) {
                    Ok(()) => Some(path),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                    Err(e) => panic!("fixture creation failed: {e}"),
                }
            })
            .unwrap();
        let db = home.join("blocks.sqlite").to_str().unwrap().to_owned();
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch(
                "CREATE TABLE blocks (
                id INTEGER PRIMARY KEY AUTOINCREMENT, session TEXT NOT NULL,
                command TEXT NOT NULL, output TEXT NOT NULL DEFAULT '',
                exit_code INTEGER NOT NULL DEFAULT 0, cwd TEXT NOT NULL DEFAULT '',
                git_branch TEXT NOT NULL DEFAULT '', duration_ms INTEGER NOT NULL DEFAULT 0
            );
            INSERT INTO blocks (session, command, cwd, git_branch)
            VALUES ('old', 'echo [REDACTED]', '/sample', 'old-topic');",
            )
            .unwrap();

        if let Some(raw) = raw {
            rusqlite::Connection::open(&db)
                .unwrap()
                .execute(
                    "UPDATE blocks SET command=?1, output=?1, cwd=?1, git_branch=?1 WHERE id=1",
                    [raw],
                )
                .unwrap();
        }

        // Same displayed command in both sessions. Only the new row went through Recorder.
        let mut recorder = Recorder::new(Store::open(&db).unwrap(), "fresh");
        let mut term = Terminal::new(80, 10);
        term.feed(
            b"$ \x1b]133;B\x07echo Bearer synthetic_marker\r\n\x1b]133;C\x07\x1b]133;D;0\x07",
        );
        recorder.pump(&mut term, "");
        let blocks = recorder.blocks().unwrap();
        assert_eq!(blocks.len(), 1);
        let fresh = blocks[0].id;
        Self { home, db, fresh }
    }

    fn cli(&self, subcommand: &str, args: &[&str]) -> String {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_zet"));
        cmd.current_dir(&self.home)
            .env_clear()
            .env("HOME", &self.home)
            .env("TMPDIR", &self.home)
            .env("ZET_HOME", &self.home)
            .arg(subcommand);
        if subcommand != "journal" {
            cmd.args(["--db", &self.db]);
        }
        let out = cmd.args(args).output().unwrap();
        assert!(out.status.success());
        assert!(out.stderr.is_empty());
        String::from_utf8(out.stdout).unwrap_or_else(|_| panic!("invalid CLI UTF-8"))
    }

    fn header(&self, session: &str) -> String {
        let text = self.cli("blocks", &["--session", session]);
        assert!(!text.contains("synthetic_marker"));
        let mut headers = text.lines().filter(|line| line.starts_with('#'));
        let header = headers.next().expect("missing block");
        assert!(headers.next().is_none());
        assert!(header.contains(&format!("({session}) ")));
        header
            .strip_suffix("echo [REDACTED]")
            .expect("missing scrubbed command")
            .to_lowercase()
    }

    fn command_label(&self, session: &str) -> String {
        // Limit matching to one command field, excluding exit, duration, cwd and Git.
        let header = self.header(session);
        header
            .split('[')
            .filter_map(|part| part.split_once(']'))
            .map(|(field, _)| field)
            .find(|field| field.starts_with("command ") || field.starts_with("command:"))
            .unwrap_or_default()
            .to_owned()
    }
}

#[test]
fn blocks_labels_recorder_command_as_reconstructed() {
    let label = Fixture::new("recorder").command_label("fresh");
    assert!(
        label.contains("reconstructed")
            && !label.contains("unverified")
            && !label.contains("unknown"),
        "expected explicit command reconstruction label"
    );
}

#[test]
fn blocks_marks_historical_command_unverified() {
    let label = Fixture::new("legacy").command_label("old");
    assert!(
        (label.contains("unknown") || label.contains("unverified"))
            && !label.contains("reconstruct"),
        "expected unknown or unverified historical command provenance"
    );
}

#[test]
fn blocks_preserves_session_scrubbing_and_manual_link() {
    let fixture = Fixture::new("controls");
    let store = Store::open(&fixture.db).unwrap();
    let mission = store.create_mission("Review", "").unwrap();
    assert!(store
        .link_command(mission, fixture.fresh, "fresh", "user")
        .unwrap());
    drop(store);
    assert!(fixture.header("old").contains("old-topic"));
    assert!(!fixture.header("fresh").contains("old-topic"));
    let store = Store::open(&fixture.db).unwrap();
    let links = store.mission_commands(mission).unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].block_id, fixture.fresh);
    assert!(links[0].available);
    assert_eq!(links[0].provenance, "user");
    assert!(store
        .mission_command_block(fixture.fresh, "old")
        .unwrap()
        .is_none());
    let block = store
        .mission_command_block(fixture.fresh, "fresh")
        .unwrap()
        .unwrap();
    assert!(block.command == "echo [REDACTED]");
}

#[test]
fn public_append_cannot_claim_recorder_origin() {
    use zet_blocks::CommandProvenance::{Reconstructed, Unknown};
    let fixture = Fixture::new("manual");
    let store = Store::open(&fixture.db).unwrap();
    let mut block = store.get(fixture.fresh).unwrap();
    assert_eq!(block.command_provenance, Reconstructed);
    block.session = "manual".into();
    block.command_provenance = Reconstructed;
    let id = store.append(&block).unwrap();
    let reopened = Store::open(&fixture.db).unwrap();
    assert_eq!(reopened.get(id).unwrap().command_provenance, Unknown);
    assert!(fixture.command_label("manual").contains("unknown"));
    assert!(reopened
        .replay("manual")
        .unwrap()
        .contains("command unknown"));
}

#[test]
fn legacy_reads_scrub_without_rewriting() {
    use zet_blocks::{Cwd, GitBranch};
    let marker = "x".repeat(40);
    let raw = format!("echo 海 Bearer {marker}\n  fin");
    let clean = "echo 海 [REDACTED]\n  fin";
    let f = Fixture::seed("raw", Some(&raw));
    let s = Store::open(&f.db).unwrap();
    let m = s.create_mission("Review", "").unwrap();
    assert!(s.link_command(m, 1, "old", "user").unwrap());
    let mut leaks = Vec::new();
    for (path, b) in [
        ("get", s.get(1).unwrap()),
        ("list", s.list("old").unwrap().remove(0)),
        (
            "recent",
            s.recent(2)
                .unwrap()
                .into_iter()
                .find(|b| b.id == 1)
                .unwrap(),
        ),
        (
            "mission",
            s.mission_command_block(1, "old").unwrap().unwrap(),
        ),
        (
            "timeline",
            s.timeline(2)
                .unwrap()
                .into_iter()
                .find(|b| b.id == 1)
                .unwrap(),
        ),
        (
            "recent_commands",
            s.recent_commands("old", 1).unwrap().remove(0),
        ),
    ] {
        let metadata = matches!(path, "timeline" | "recent_commands");
        if b.command != clean
            || b.output != if metadata { "" } else { clean }
            || b.cwd != Cwd::Legacy(clean.into())
            || b.git_branch != GitBranch::Legacy(clean.into())
        {
            leaks.push(path);
        }
    }
    for (path, text) in [
        ("store replay", s.replay("old").unwrap()),
        ("blocks session", f.cli("blocks", &["--session", "old"])),
        ("blocks recent", f.cli("blocks", &[])),
        ("cli replay", f.cli("replay", &["old"])),
    ] {
        if text.contains(&marker)
            || text.matches("echo 海 [REDACTED]").count() < 2
            || !text.contains("  fin")
        {
            leaks.push(path);
        }
    }
    let journal = f.cli("journal", &[]);
    assert!(!journal.contains(&marker) && journal.contains("echo 海 [REDACTED]"));
    for preview in [
        Store::output_preview,
        Store::preview_output,
        Store::get_output_preview,
        Store::command_output_preview,
        Store::bounded_output,
    ] {
        let p = preview(&s, "old", 1, 128).unwrap().unwrap();
        assert!(p.text == clean && !p.truncated);
    }
    let db = rusqlite::Connection::open(&f.db).unwrap();
    let unchanged: bool = db
        .query_row(
            "SELECT command=?1 AND output=?1 AND cwd=?1 AND git_branch=?1
         FROM blocks WHERE id=1 AND session='old'",
            [&raw],
            |row| row.get(0),
        )
        .unwrap();
    assert!(unchanged);
    assert!(s.mission_commands(m).unwrap()[0].available);
    db.execute("UPDATE blocks SET exit_status='known' WHERE id=1", [])
        .unwrap();
    if s.complete("echo 海").unwrap().as_deref() != Some(clean) {
        leaks.push("complete");
    }
    assert!(leaks.is_empty(), "unexpected display fields in {leaks:?}");
}
