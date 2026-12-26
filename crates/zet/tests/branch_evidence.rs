use std::{fs, path::PathBuf, process::Command};
use zet_blocks::{Cwd, Recorder, Store};
use zet_term::Terminal;

struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str) -> Self {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target");
        fs::create_dir_all(&root).unwrap();
        let path = root
            .canonicalize()
            .unwrap()
            .join(format!("branch-{name}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut cmd = Command::new(program);
        cmd.current_dir(&self.0)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", &self.0)
            .env("TMPDIR", &self.0)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CEILING_DIRECTORIES", self.0.parent().unwrap());
        cmd
    }

    fn db(&self) -> String {
        self.0.join("blocks.db").to_str().unwrap().to_owned()
    }

    fn display(&self, branch: &str) -> String {
        let out = self
            .command(env!("CARGO_BIN_EXE_zet"))
            .args(["blocks", "--db", &self.db(), "--session", "s1"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        let line = text
            .lines()
            .find(|line| line.ends_with("echo hi"))
            .expect("missing block");
        assert!(line.contains(branch), "{line}");
        // The exit status may carry its own legacy label before the session.
        line.split_once("(s1) ").unwrap().1.to_lowercase()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn record(db: &str, sample: &str) -> i64 {
    let mut rec = Recorder::new(Store::open(db).unwrap(), "s1");
    let mut term = Terminal::new(40, 10);
    term.feed(b"$ \x1b]133;B\x07echo hi\r\n\x1b]133;C\x07hi\r\n\x1b]133;D;0\x07");
    rec.pump(&mut term, sample);
    let blocks = rec.blocks().unwrap();
    assert_eq!(blocks.len(), 1);
    blocks[0].id
}

#[test]
fn blocks_labels_git_query_at_pump() {
    // Run the recorder's own Git subprocess with fixture-only configuration.
    if std::env::var_os("ZET_BRANCH_CHILD").is_some() {
        let cwd = std::env::current_dir().unwrap();
        record("blocks.db", cwd.to_str().unwrap());
        return;
    }
    let fixture = Fixture::new("pump");
    // An unborn named branch suffices for branch --show-current.
    let init = fixture
        .command("git")
        .args(["init", "--template=", "-b", "sample-topic"])
        .output()
        .unwrap();
    assert!(init.status.success(), "{init:?}");
    let child = fixture
        .command(std::env::current_exe().unwrap())
        .env("ZET_BRANCH_CHILD", "1")
        .args(["--exact", "blocks_labels_git_query_at_pump"])
        .output()
        .unwrap();
    assert!(child.status.success(), "{child:?}");
    let store = Store::open(&fixture.db()).unwrap();
    let blocks = store.list("s1").unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        blocks[0].git_branch,
        zet_blocks::GitBranch::QueriedAtPump("sample-topic".into())
    );
    let line = fixture.display("sample-topic");
    assert!(
        line.contains("git") && line.contains("pump") && line.contains("quer"),
        "expected a pump-time Git query label, got {line}"
    );
}

#[test]
fn blocks_marks_historical_branch_unverified() {
    let fixture = Fixture::new("legacy");
    rusqlite::Connection::open(fixture.db())
        .unwrap()
        .execute_batch(
            "CREATE TABLE blocks (
            id INTEGER PRIMARY KEY AUTOINCREMENT, session TEXT NOT NULL,
            command TEXT NOT NULL, output TEXT NOT NULL DEFAULT '',
            exit_code INTEGER NOT NULL DEFAULT 0, cwd TEXT NOT NULL DEFAULT '',
            git_branch TEXT NOT NULL DEFAULT '', duration_ms INTEGER NOT NULL DEFAULT 0
        );
        INSERT INTO blocks (session, command, git_branch) VALUES ('s1', 'echo hi', 'old-topic');",
        )
        .unwrap();
    let line = fixture.display("old-topic");
    assert!(
        line.contains("legacy") && line.contains("unverified"),
        "expected legacy, unverified branch evidence, got {line}"
    );
}

#[test]
fn unknown_cwd_has_no_branch_and_preserves_user_link() {
    let fixture = Fixture::new("unknown");
    let db = fixture.db();
    let id = record(&db, "");
    let mission = {
        let store = Store::open(&db).unwrap();
        let mission = store.create_mission("Review", "").unwrap();
        assert!(store.link_command(mission, id, "s1", "user").unwrap());
        mission
    };
    let store = Store::open(&db).unwrap();
    let links = store.mission_commands(mission).unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].provenance, "user");
    assert!(links[0].available);
    assert_eq!(links[0].block_id, id);
    let block = store.mission_command_block(id, "s1").unwrap().unwrap();
    assert_eq!(block.cwd, Cwd::Unknown);
    assert_eq!(block.git_branch, zet_blocks::GitBranch::Unknown);
}

#[cfg(unix)]
#[test]
fn git_runs_once_for_a_sample_and_never_for_unknown_cwd() {
    use std::os::unix::fs::PermissionsExt;
    if std::env::var_os("ZET_BRANCH_SPY_CHILD").is_some() {
        let cwd = std::env::current_dir().unwrap();
        record("unknown.db", "");
        assert!(!cwd.join("calls").exists());
        let id = record("sample.db", cwd.to_str().unwrap());
        assert_eq!(
            fs::read_to_string("calls").unwrap(),
            format!("-C {} branch --show-current\n", cwd.display())
        );
        let block = Store::open("sample.db").unwrap().get(id).unwrap();
        assert_eq!(block.git_branch, zet_blocks::GitBranch::Unknown);
        return;
    }
    let fixture = Fixture::new("spy");
    let git = fixture.0.join("git");
    fs::write(
        &git,
        "#!/bin/sh\necho \"$@\" >>calls\nprintf 'one\\ntwo\\n'\n",
    )
    .unwrap();
    fs::set_permissions(&git, fs::Permissions::from_mode(0o700)).unwrap();
    let child = fixture
        .command(std::env::current_exe().unwrap())
        .env("ZET_BRANCH_SPY_CHILD", "1")
        .env("PATH", &fixture.0)
        .args([
            "--exact",
            "git_runs_once_for_a_sample_and_never_for_unknown_cwd",
        ])
        .output()
        .unwrap();
    assert!(child.status.success(), "{child:?}");
}
