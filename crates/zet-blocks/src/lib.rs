use rusqlite::{params, Connection, OptionalExtension, Result};

pub mod recorder;

pub use recorder::{git_branch, Recorder};

/// The one state root: `$ZET_HOME` when set, else `$HOME/.zet`, else
/// `/tmp/.zet`. Every zet file — blocks, journal, usage log, recipes,
/// schedules, runs — lives under it, so `ZET_HOME` relocates the whole
/// state of a machine in one move.
///
/// This crate owns the resolution. Crates that cannot depend on it
/// (zet-models) repeat the same three steps locally; zet-agent reaches
/// this crate transitively through zet-context and could take a direct
/// edge, but repeats the steps too so the resolution stays in one
/// readable place per crate.
pub fn zet_home() -> std::path::PathBuf {
    if let Some(dir) = std::env::var("ZET_HOME").ok().filter(|s| !s.is_empty()) {
        return std::path::PathBuf::from(dir);
    }
    if let Some(home) = std::env::var("HOME").ok().filter(|s| !s.is_empty()) {
        return std::path::Path::new(&home).join(".zet");
    }
    std::path::PathBuf::from("/tmp/.zet")
}

/// Shared typed classification of an exit status for UI tone. Unknown and
/// legacy statuses are always `Neutral`: they are neither successes nor
/// failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusTone {
    Success,
    Failure,
    Neutral,
}

/// Provenance of a recorded exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitStatus {
    /// Exact parseable i32 reported by the completion marker.
    Known(i32),
    /// Absent/empty/malformed/overflow marker: no observed outcome.
    Unknown,
    /// Legacy stored integer with unrecoverable provenance.
    Legacy(i32),
}

impl ExitStatus {
    pub fn code(&self) -> Option<i32> {
        match self {
            ExitStatus::Known(c) | ExitStatus::Legacy(c) => Some(*c),
            ExitStatus::Unknown => None,
        }
    }

    pub fn is_known(&self) -> bool {
        matches!(self, ExitStatus::Known(_))
    }

    pub fn is_unknown(&self) -> bool {
        matches!(self, ExitStatus::Unknown)
    }

    pub fn is_legacy(&self) -> bool {
        matches!(self, ExitStatus::Legacy(_))
    }

    pub fn tone(&self) -> StatusTone {
        match self {
            ExitStatus::Known(0) => StatusTone::Success,
            ExitStatus::Known(_) => StatusTone::Failure,
            ExitStatus::Unknown | ExitStatus::Legacy(_) => StatusTone::Neutral,
        }
    }

    pub fn classification(&self) -> StatusTone {
        self.tone()
    }

    pub fn is_success(&self) -> bool {
        matches!(self, ExitStatus::Known(0))
    }

    /// Shell-reported success: a reported exit code of zero. This is not a
    /// verified mission/agent result.
    pub fn is_reported_success(&self) -> bool {
        matches!(self, ExitStatus::Known(0))
    }

    pub fn is_shell_reported_success(&self) -> bool {
        self.is_reported_success()
    }

    pub fn is_observed_success(&self) -> bool {
        self.is_reported_success()
    }

    pub fn is_exit_success(&self) -> bool {
        self.is_reported_success()
    }

    pub fn is_failure(&self) -> bool {
        matches!(self, ExitStatus::Known(c) if *c != 0)
    }

    pub fn is_neutral(&self) -> bool {
        !self.is_success() && !self.is_failure()
    }

    // method removed: is_verified_success (renamed to is_reported_success)

    /// Internal placeholder used in the legacy non-null `exit_code` column
    /// for unknown rows, so old `exit_code = 0` query paths cannot misread
    /// them as successful.
    pub(crate) const UNKNOWN_PLACEHOLDER: i32 = -1;

    pub fn from_db(status: &str, code: i32) -> Self {
        match status {
            "known" => ExitStatus::Known(code),
            "unknown" => ExitStatus::Unknown,
            _ => ExitStatus::Legacy(code),
        }
    }

    pub fn as_db(&self) -> &'static str {
        match self {
            ExitStatus::Known(_) => "known",
            ExitStatus::Unknown => "unknown",
            ExitStatus::Legacy(_) => "legacy",
        }
    }
}

impl std::fmt::Display for ExitStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExitStatus::Known(c) => write!(f, "{}", c),
            ExitStatus::Unknown => write!(f, "unknown"),
            ExitStatus::Legacy(c) => write!(f, "{} (legacy/unverified)", c),
        }
    }
}

/// Provenance of a recorded command duration. `Observed` is an interval
/// between two PTY read-completion observations only; it is not shell
/// runtime. `Unknown` means no honest interval could be measured (missing,
/// coalesced or non-increasing observations). `Legacy` preserves a
/// historical numeric value with unrecoverable provenance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Duration {
    /// Interval measured from PTY-read observations.
    Observed(u64),
    /// No honest observed interval.
    Unknown,
    /// Retained unverified historical value.
    Legacy(u64),
}

impl Duration {
    pub fn ms(&self) -> Option<u64> {
        match self {
            Duration::Observed(ms) | Duration::Legacy(ms) => Some(*ms),
            Duration::Unknown => None,
        }
    }

    pub fn is_observed(&self) -> bool {
        matches!(self, Duration::Observed(_))
    }

    pub fn is_unknown(&self) -> bool {
        matches!(self, Duration::Unknown)
    }

    pub fn is_legacy(&self) -> bool {
        matches!(self, Duration::Legacy(_))
    }

    pub fn from_db(status: &str, ms: u64) -> Self {
        match status {
            "observed" => Duration::Observed(ms),
            "unknown" => Duration::Unknown,
            _ => Duration::Legacy(ms),
        }
    }

    pub fn as_db(&self) -> &'static str {
        match self {
            Duration::Observed(_) => "observed",
            Duration::Unknown => "unknown",
            Duration::Legacy(_) => "legacy",
        }
    }
}

impl std::fmt::Display for Duration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Duration::Observed(ms) => write!(f, "{}ms", ms),
            Duration::Unknown => write!(f, "unknown"),
            Duration::Legacy(ms) => write!(f, "{}ms (legacy/unverified)", ms),
        }
    }
}

/// Shell process context only. Neither the execution nor the completion
/// directory of a command can be established from a recorder pump.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cwd {
    ProcessAtPump(String),
    Legacy(String),
    Unknown,
}

impl Cwd {
    fn from_db(status: &str, path: String) -> Self {
        match status {
            _ if path.is_empty() => Self::Unknown,
            "process_at_pump" => Self::ProcessAtPump(scrub_secrets(&path)),
            "legacy" => Self::Legacy(scrub_secrets(&path)),
            _ => Self::Unknown,
        }
    }

    fn as_db(&self) -> (&str, &str) {
        match self {
            Self::ProcessAtPump(path) if !path.is_empty() => ("process_at_pump", path),
            Self::Legacy(path) if !path.is_empty() => ("legacy", path),
            _ => ("unknown", ""),
        }
    }
}

impl std::fmt::Display for Cwd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ProcessAtPump(path) if !path.is_empty() => {
                write!(f, "process at pump: {}", scrub_secrets(path))
            }
            Self::Legacy(path) if !path.is_empty() => {
                write!(f, "legacy/unverified: {}", scrub_secrets(path))
            }
            _ => f.write_str("unknown"),
        }
    }
}

/// Recorded context only. A pump-time query cannot establish the branch
/// at execution, repository identity, or verification of an outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitBranch {
    QueriedAtPump(String),
    Legacy(String),
    Unknown,
}

impl GitBranch {
    /// Optional inline metadata, including its leading separator.
    pub fn tag(&self) -> String {
        match self {
            Self::Legacy(name) | Self::QueriedAtPump(name) if !name.is_empty() => {
                format!(" [branch {self}]")
            }
            _ => String::new(),
        }
    }

    fn from_db(row: &rusqlite::Row<'_>, cwd: &Cwd) -> Result<Self> {
        let name = row.get_ref("git_branch")?.as_str()?;
        Ok(match row.get_ref("git_branch_status")?.as_str()? {
            _ if name.is_empty() => Self::Unknown,
            "queried_at_pump" if matches!(cwd, Cwd::ProcessAtPump(_)) => {
                Self::QueriedAtPump(scrub_secrets(name))
            }
            "legacy" => Self::Legacy(scrub_secrets(name)),
            _ => Self::Unknown,
        })
    }

    fn as_db(&self, cwd: &Cwd) -> (&str, &str) {
        match self {
            Self::QueriedAtPump(name)
                if !name.is_empty()
                    && matches!(cwd, Cwd::ProcessAtPump(path) if !path.is_empty()) =>
            {
                ("queried_at_pump", name)
            }
            Self::Legacy(name) if !name.is_empty() => ("legacy", name),
            _ => ("unknown", ""),
        }
    }
}

impl std::fmt::Display for GitBranch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::QueriedAtPump(name) if !name.is_empty() => {
                write!(f, "Git query at pump: {}", scrub_secrets(name))
            }
            Self::Legacy(name) if !name.is_empty() => {
                write!(f, "legacy/unverified: {}", scrub_secrets(name))
            }
            _ => f.write_str("unknown"),
        }
    }
}

/// Source of the stored command text, independent of shell exit evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandProvenance {
    /// Bounded terminal grid reconstruction, not keystrokes or shell expansion.
    Reconstructed,
    /// Historical or otherwise unverified input.
    Unknown,
}

impl CommandProvenance {
    fn from_db(row: &rusqlite::Row<'_>) -> Result<Self> {
        Ok(match row.get_ref("command_status")? {
            rusqlite::types::ValueRef::Text(b"reconstructed") => Self::Reconstructed,
            _ => Self::Unknown,
        })
    }

    fn as_db(self) -> &'static str {
        match self {
            Self::Reconstructed => "reconstructed",
            Self::Unknown => "unknown",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Reconstructed => "[command reconstructed]",
            Self::Unknown => "[command unknown]",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub command_provenance: CommandProvenance,
    pub id: i64,
    pub session: String,
    pub command: String,
    pub output: String,
    /// Canonical typed exit status. This is the only public exit field;
    /// SQL storage code and provenance are derived from it in `append`.
    pub exit_status: ExitStatus,
    pub cwd: Cwd,
    pub git_branch: GitBranch,
    /// Typed provenance of the recorded duration. `Observed` is a PTY-read
    /// observation interval only; `Unknown` means no honest interval could
    /// be measured; `Legacy` preserves a historical numeric value with
    /// unrecoverable provenance.
    pub duration: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputPreview {
    pub text: String,
    pub truncated: bool,
}

pub type CommandOutputPreview = OutputPreview;
pub type BoundedOutput = OutputPreview;

impl PartialEq<str> for OutputPreview {
    fn eq(&self, other: &str) -> bool {
        self.text == other
    }
}

impl PartialEq<String> for OutputPreview {
    fn eq(&self, other: &String) -> bool {
        self.text == *other
    }
}

impl std::ops::Deref for OutputPreview {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        &self.text
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mission {
    pub id: i64,
    pub title: String,
    pub description: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissionCommand {
    pub mission_id: i64,
    pub block_id: i64,
    pub session: String,
    pub provenance: String,
    pub created_at: i64,
    /// Whether the referenced block still exists in the recorded store
    /// with the same session. False means the evidence is unavailable.
    pub available: bool,
}

struct TransactionGuard<'a> {
    conn: &'a Connection,
    committed: bool,
}

impl Drop for TransactionGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.conn.execute("ROLLBACK", []);
        }
    }
}

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let store = Store { conn };
        store.init()?;
        Ok(store)
    }

    pub fn open(path: &str) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let store = Store { conn };
        store.init()?;
        Ok(store)
    }

    /// Open a store with an explicit SQLite busy timeout applied before
    /// schema initialization. The native UI uses this; CLI and recorder
    /// paths keep their established default.
    pub fn open_with_busy_timeout(path: &str, timeout: std::time::Duration) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(timeout)?;
        let store = Store { conn };
        store.init()?;
        Ok(store)
    }

    /// Set the SQLite busy timeout for this connection. Useful for stores
    /// opened through the ordinary path.
    pub fn set_busy_timeout(&self, timeout: std::time::Duration) -> Result<()> {
        self.conn.busy_timeout(timeout)
    }

    fn init(&self) -> Result<()> {
        // Read-only fast path: if the schema is already current, do not
        // acquire any write lock. This keeps latest-schema opens working
        // under a reserved/exclusive lock held by another connection.
        if self.schema_current() {
            return Ok(());
        }
        // Initialization/migration may need to write: acquire the write lock.
        self.conn.execute("BEGIN IMMEDIATE", [])?;
        let result = (|| {
            // Re-check under the lock; another connection may have migrated.
            if self.schema_current() {
                return Ok(());
            }
            self.init_inner()
        })();
        if result.is_ok() {
            self.conn.execute("COMMIT", [])?;
        } else {
            let _ = self.conn.execute("ROLLBACK", []);
        }
        result
    }

    fn init_inner(&self) -> Result<()> {
        self.conn.execute(
            "CREATE TABLE IF NOT EXISTS blocks (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                session     TEXT NOT NULL,
                command     TEXT NOT NULL,
                output      TEXT NOT NULL DEFAULT '',
                exit_code   INTEGER NOT NULL DEFAULT 0,
                exit_status TEXT NOT NULL DEFAULT 'legacy',
                cwd         TEXT NOT NULL DEFAULT '',
                git_branch  TEXT NOT NULL DEFAULT '',
                duration_ms INTEGER NOT NULL DEFAULT 0,
                duration_status TEXT NOT NULL DEFAULT 'legacy',
                cwd_status TEXT NOT NULL DEFAULT 'legacy',
                git_branch_status TEXT NOT NULL DEFAULT 'legacy',
                command_status TEXT NOT NULL DEFAULT 'unknown'
            )",
            (),
        )?;
        // Databases in the wild predate git_branch, and CREATE TABLE IF
        // NOT EXISTS leaves an existing table exactly as it is — so add
        // the column when it is missing. Runs on every open, so it must
        // stay idempotent: one PRAGMA, one ALTER only the first time.
        if !self.has_column("git_branch")? {
            self.conn.execute(
                "ALTER TABLE blocks ADD COLUMN git_branch TEXT NOT NULL DEFAULT ''",
                (),
            )?;
        }
        if !self.has_column("exit_status")? {
            self.conn.execute(
                "ALTER TABLE blocks ADD COLUMN exit_status TEXT NOT NULL DEFAULT 'legacy'",
                (),
            )?;
        }
        if !self.has_column("duration_status")? {
            self.conn.execute(
                "ALTER TABLE blocks ADD COLUMN duration_status TEXT NOT NULL DEFAULT 'legacy'",
                (),
            )?;
        }
        if !self.has_column("cwd_status")? {
            self.conn.execute(
                "ALTER TABLE blocks ADD COLUMN cwd_status TEXT NOT NULL DEFAULT 'legacy'",
                (),
            )?;
        }
        if !self.has_column("command_status")? {
            self.conn.execute(
                "ALTER TABLE blocks ADD COLUMN command_status TEXT NOT NULL DEFAULT 'unknown'",
                [],
            )?;
        }
        if !self.has_column("git_branch_status")? {
            self.conn.execute(
                "ALTER TABLE blocks ADD COLUMN git_branch_status TEXT NOT NULL DEFAULT 'legacy'",
                (),
            )?;
        }
        self.conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_blocks_session ON blocks (session, id)",
            (),
        )?;
        // P3-B1: additive mission tables. These are separate from blocks and
        // never modify recorded command data. Foreign keys are best-effort;
        // availability is re-checked against blocks at read time.
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS missions (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                title       TEXT NOT NULL,
                description TEXT NOT NULL DEFAULT '',
                created_at  INTEGER NOT NULL,
                updated_at  INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS mission_commands (
                mission_id  INTEGER NOT NULL,
                block_id    INTEGER NOT NULL,
                session     TEXT NOT NULL,
                provenance  TEXT NOT NULL DEFAULT 'user',
                created_at  INTEGER NOT NULL,
                PRIMARY KEY (mission_id, block_id, session)
            );
            CREATE INDEX IF NOT EXISTS idx_mission_commands_mission
                ON mission_commands (mission_id, created_at);
            CREATE INDEX IF NOT EXISTS idx_mission_commands_block
                ON mission_commands (block_id, session);",
        )?;
        Ok(())
    }

    fn has_column(&self, name: &str) -> Result<bool> {
        let cols = self.table_columns("blocks")?;
        Ok(cols.iter().any(|c| c == name))
    }

    fn has_table(&self, name: &str) -> Result<bool> {
        let mut stmt = self
            .conn
            .prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1")?;
        let exists = stmt.exists([name])?;
        Ok(exists)
    }

    fn has_index(&self, name: &str) -> Result<bool> {
        let mut stmt = self
            .conn
            .prepare("SELECT 1 FROM sqlite_master WHERE type='index' AND name=?1")?;
        let exists = stmt.exists([name])?;
        Ok(exists)
    }

    fn table_columns(&self, table: &str) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare(&format!("PRAGMA table_info({})", table))?;
        let mut rows = stmt.query([])?;
        let mut cols = Vec::new();
        while let Some(row) = rows.next()? {
            let column: String = row.get(1)?;
            cols.push(column);
        }
        Ok(cols)
    }

    fn has_columns(&self, table: &str, required: &[&str]) -> Result<bool> {
        if !self.has_table(table)? {
            return Ok(false);
        }
        let cols = self.table_columns(table)?;
        Ok(required.iter().all(|c| cols.iter().any(|x| x == *c)))
    }

    /// Read-only check that every table/column/index required by the
    /// current schema is present. Used as a fast path before taking any
    /// write lock.
    fn schema_current(&self) -> bool {
        // blocks
        if !self
            .has_columns(
                "blocks",
                &[
                    "id",
                    "session",
                    "command",
                    "output",
                    "exit_code",
                    "exit_status",
                    "cwd",
                    "git_branch",
                    "duration_ms",
                    "duration_status",
                    "cwd_status",
                    "git_branch_status",
                    "command_status",
                ],
            )
            .unwrap_or(false)
        {
            return false;
        }
        if !self.has_index("idx_blocks_session").unwrap_or(false) {
            return false;
        }
        // missions
        if !self
            .has_columns(
                "missions",
                &["id", "title", "description", "created_at", "updated_at"],
            )
            .unwrap_or(false)
        {
            return false;
        }
        // mission_commands
        if !self
            .has_columns(
                "mission_commands",
                &[
                    "mission_id",
                    "block_id",
                    "session",
                    "provenance",
                    "created_at",
                ],
            )
            .unwrap_or(false)
        {
            return false;
        }
        if !self
            .has_index("idx_mission_commands_mission")
            .unwrap_or(false)
        {
            return false;
        }
        if !self
            .has_index("idx_mission_commands_block")
            .unwrap_or(false)
        {
            return false;
        }
        true
    }

    /// Caller-supplied text has unknown origin, even when copying a recorded block.
    pub fn append(&self, block: &Block) -> Result<i64> {
        self.insert_block(block, CommandProvenance::Unknown)
    }

    fn insert_block(&self, block: &Block, source: CommandProvenance) -> Result<i64> {
        // Secrets must never reach the store...
        let command = scrub_secrets(&block.command);
        let output = scrub_secrets(&block.output);
        let (git_branch_status, name) = block.git_branch.as_db(&block.cwd);
        let git_branch = scrub_secrets(name);
        let (cwd_status, path) = block.cwd.as_db();
        let cwd = scrub_secrets(path);
        let sql_exit_code = match block.exit_status {
            ExitStatus::Known(code) | ExitStatus::Legacy(code) => code,
            ExitStatus::Unknown => ExitStatus::UNKNOWN_PLACEHOLDER,
        };
        let sql_duration_ms = i64::try_from(block.duration.ms().unwrap_or(0))
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        let sql_duration_status = block.duration.as_db();
        self.conn.execute(
            "INSERT INTO blocks (session, command, output, exit_code, exit_status, cwd, git_branch, duration_ms, duration_status, cwd_status, git_branch_status, command_status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                block.session,
                command,
                output,
                sql_exit_code,
                block.exit_status.as_db(),
                cwd,
                git_branch,
                sql_duration_ms,
                sql_duration_status,
                cwd_status,
                git_branch_status,
                source.as_db(),
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Bounded, session-scoped preview of a recorded block's output.
    /// Data returned from SQLite is capped before display processing.
    pub fn output_preview(
        &self,
        session: &str,
        id: i64,
        max_chars: usize,
    ) -> Result<Option<OutputPreview>> {
        self.output_preview_impl(session, id, max_chars)
    }

    pub fn preview_output(
        &self,
        session: &str,
        id: i64,
        max_chars: usize,
    ) -> Result<Option<OutputPreview>> {
        self.output_preview_impl(session, id, max_chars)
    }

    pub fn get_output_preview(
        &self,
        session: &str,
        id: i64,
        max_chars: usize,
    ) -> Result<Option<OutputPreview>> {
        self.output_preview_impl(session, id, max_chars)
    }

    pub fn command_output_preview(
        &self,
        session: &str,
        id: i64,
        max_chars: usize,
    ) -> Result<Option<OutputPreview>> {
        self.output_preview_impl(session, id, max_chars)
    }

    pub fn bounded_output(
        &self,
        session: &str,
        id: i64,
        max_chars: usize,
    ) -> Result<Option<OutputPreview>> {
        self.output_preview_impl(session, id, max_chars)
    }

    fn output_preview_impl(
        &self,
        session: &str,
        id: i64,
        max_chars: usize,
    ) -> Result<Option<OutputPreview>> {
        const MAX_PREVIEW_CHARS: usize = 4096;
        const UTF8_BYTES_PER_CHAR: usize = 4;
        const SECRET_MARGIN_BYTES: usize = 1024;
        const SENTINEL: usize = 1;
        let max_chars = max_chars.min(MAX_PREVIEW_CHARS);
        let fetch = max_chars
            .saturating_mul(UTF8_BYTES_PER_CHAR)
            .saturating_add(SECRET_MARGIN_BYTES);
        let fetch_with_sentinel = fetch.saturating_add(SENTINEL);
        // CAST(output AS BLOB) makes substr byte-oriented, so an embedded
        // NUL cannot terminate retrieval. The fetch size is bounded before
        // display processing; SQLite does not need length(output).
        let mut stmt = self.conn.prepare(
            "SELECT CASE
                WHEN output IS NULL THEN NULL
                ELSE COALESCE(substr(CAST(output AS BLOB), 1, ?2), zeroblob(0))
             END
             FROM blocks WHERE id = ?1 AND session = ?3",
        )?;
        // The outer Option is the row-presence contract. The inner Option
        // preserves a genuine SQL NULL (possible in legacy/corrupt stores)
        // as unavailable, while COALESCE above turns SQLite's NULL result for
        // a valid zero-length output into an empty blob.
        let raw: Option<Option<Vec<u8>>> = stmt
            .query_row(
                rusqlite::params![id, fetch_with_sentinel as i64, session],
                |row| row.get(0),
            )
            .optional()?;
        let raw = match raw {
            Some(Some(value)) => value,
            Some(None) | None => return Ok(None),
        };
        let more_data = raw.len() == fetch_with_sentinel;
        let bytes = if raw.len() > fetch {
            &raw[..fetch]
        } else {
            &raw[..]
        };
        // Keep the largest valid UTF-8 prefix so a byte boundary cannot
        // create an invalid string or expose a partial code point.
        let mut valid_len = bytes.len();
        while valid_len > 0 && std::str::from_utf8(&bytes[..valid_len]).is_err() {
            valid_len -= 1;
        }
        let preview = String::from_utf8_lossy(&bytes[..valid_len]).to_string();
        let scrubbed = scrub_secrets(&preview);
        let mut text = String::new();
        for (count, c) in scrubbed.chars().enumerate() {
            if count >= max_chars {
                break;
            }
            text.push(c);
        }
        let truncated = more_data || preview.chars().count() > max_chars;
        Ok(Some(OutputPreview { text, truncated }))
    }

    pub fn get(&self, id: i64) -> Result<Block> {
        self.conn.query_row(
            "SELECT id, session, command, output, exit_code, exit_status, cwd, git_branch, duration_ms, duration_status, cwd_status, git_branch_status, command_status
             FROM blocks WHERE id = ?1",
            params![id],
            row_to_block,
        )
    }

    pub fn list(&self, session: &str) -> Result<Vec<Block>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, session, command, output, exit_code, exit_status, cwd, git_branch, duration_ms, duration_status, cwd_status, git_branch_status, command_status
             FROM blocks WHERE session = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![session], row_to_block)?;
        rows.collect()
    }

    /// Number of recorded blocks for a session, without loading rows.
    pub fn count(&self, session: &str) -> Result<usize> {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM blocks WHERE session = ?1",
                params![session],
                |row| row.get::<_, i64>(0),
            )
            .map(|count| usize::try_from(count).unwrap_or(0))
    }

    /// The most recent commands for a session, without loading their
    /// output blobs. Returned oldest-first for display.
    pub fn recent_commands(&self, session: &str, limit: usize) -> Result<Vec<Block>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "SELECT id, session, command, exit_code, exit_status, cwd, git_branch, duration_ms, duration_status, cwd_status, git_branch_status, command_status
             FROM blocks WHERE session = ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![session, limit as i64], |row| {
            let raw_duration: i64 = row.get(7)?;
            let duration_ms = u64::try_from(raw_duration).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    7,
                    rusqlite::types::Type::Integer,
                    Box::new(e),
                )
            })?;
            let duration_status: String = row.get(8)?;
            let code: i32 = row.get(3)?;
            let status = ExitStatus::from_db(&row.get::<_, String>(4)?, code);
            let cwd = Cwd::from_db(row.get_ref(9)?.as_str()?, row.get(5)?);
            Ok(Block {
                command_provenance: CommandProvenance::from_db(row)?,
                id: row.get(0)?,
                session: row.get(1)?,
                command: scrub_secrets(&row.get::<_, String>(2)?),
                output: String::new(),
                exit_status: status,
                git_branch: GitBranch::from_db(row, &cwd)?,
                cwd,
                duration: Duration::from_db(&duration_status, duration_ms),
            })
        })?;
        let mut blocks: Vec<Block> = rows.collect::<Result<Vec<_>>>()?;
        blocks.reverse();
        Ok(blocks)
    }

    /// Bounded metadata-only timeline across all sessions. Returned oldest-first
    /// for display. This is database insertion order, not wall-clock time.
    pub fn timeline(&self, limit: usize) -> Result<Vec<Block>> {
        self.timeline_impl(limit)
    }

    fn timeline_impl(&self, limit: usize) -> Result<Vec<Block>> {
        const MAX_TIMELINE: usize = 1000;
        let limit = limit.min(MAX_TIMELINE);
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "SELECT id, session, command, exit_code, exit_status, cwd, git_branch, duration_ms, duration_status, cwd_status, git_branch_status, command_status
             FROM blocks ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(rusqlite::params![limit as i64], |row| {
            let raw_duration: i64 = row.get(7)?;
            let duration_ms = u64::try_from(raw_duration).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    7,
                    rusqlite::types::Type::Integer,
                    Box::new(e),
                )
            })?;
            let duration_status: String = row.get(8)?;
            let code: i32 = row.get(3)?;
            let status = ExitStatus::from_db(&row.get::<_, String>(4)?, code);
            let cwd = Cwd::from_db(row.get_ref(9)?.as_str()?, row.get(5)?);
            Ok(Block {
                command_provenance: CommandProvenance::from_db(row)?,
                id: row.get(0)?,
                session: row.get(1)?,
                command: scrub_secrets(&row.get::<_, String>(2)?),
                output: String::new(),
                exit_status: status,
                git_branch: GitBranch::from_db(row, &cwd)?,
                cwd,
                duration: Duration::from_db(&duration_status, duration_ms),
            })
        })?;
        let mut blocks: Vec<Block> = rows.collect::<Result<Vec<_>>>()?;
        blocks.reverse();
        Ok(blocks)
    }

    /// Highest block ID currently stored, if any. Used as a cheap
    /// cross-session change signal.
    pub fn latest_block_id(&self) -> Result<Option<i64>> {
        self.conn
            .query_row("SELECT MAX(id) FROM blocks", [], |row| row.get(0))
            .map(Some)
            .or_else(|err| {
                if matches!(err, rusqlite::Error::QueryReturnedNoRows) {
                    Ok(None)
                } else {
                    Err(err)
                }
            })
    }

    pub fn max_block_id(&self) -> Result<Option<i64>> {
        self.latest_block_id()
    }

    /// Newest blocks across sessions, most recent last (display order).
    pub fn recent(&self, limit: usize) -> Result<Vec<Block>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, session, command, output, exit_code, exit_status, cwd, git_branch, duration_ms, duration_status, cwd_status, git_branch_status, command_status
             FROM blocks ORDER BY id DESC LIMIT ?1",
        )?;
        let rows: Vec<Block> = stmt
            .query_map(params![limit as i64], row_to_block)?
            .collect::<Result<Vec<_>>>()?;
        Ok(rows.into_iter().rev().collect())
    }

    /// Most recent successful command starting with `prefix` (and longer
    /// than it), across all sessions. LIKE wildcards in the prefix are
    /// escaped so they match literally. Empty prefix yields nothing.
    pub fn complete(&self, prefix: &str) -> Result<Option<String>> {
        if prefix.is_empty() {
            return Ok(None);
        }
        let mut escaped = String::with_capacity(prefix.len());
        for c in prefix.chars() {
            if matches!(c, '%' | '_' | '\\') {
                escaped.push('\\');
            }
            escaped.push(c);
        }
        let pattern = format!("{escaped}%");
        let mut stmt = self.conn.prepare(
            "SELECT command FROM blocks
             WHERE command LIKE ?1 ESCAPE '\\' AND command != ?2 AND exit_code = 0 AND exit_status = 'known'
             ORDER BY id DESC LIMIT 1",
        )?;
        let mut rows = stmt.query_map(params![pattern, prefix], |row| {
            Ok(scrub_secrets(&row.get::<_, String>(0)?))
        })?;
        rows.next().transpose()
    }

    /// `<state root>/blocks.sqlite`, creating the root when missing.
    pub fn open_default() -> std::io::Result<Self> {
        let dir = zet_home();
        std::fs::create_dir_all(&dir)?;
        Self::open(
            dir.join("blocks.sqlite")
                .to_str()
                .ok_or_else(|| std::io::Error::other("non-UTF8 state root"))?,
        )
        .map_err(std::io::Error::other)
    }

    /// Open the default store with an explicit busy timeout before schema
    /// initialization. Used by the native UI to avoid multi-second freezes
    /// when another process holds the database lock.
    pub fn open_default_with_busy_timeout(timeout: std::time::Duration) -> std::io::Result<Self> {
        let dir = zet_home();
        std::fs::create_dir_all(&dir)?;
        Self::open_with_busy_timeout(
            dir.join("blocks.sqlite")
                .to_str()
                .ok_or_else(|| std::io::Error::other("non-UTF8 state root"))?,
            timeout,
        )
        .map_err(std::io::Error::other)
    }

    pub fn replay(&self, session: &str) -> Result<String> {
        let mut out = String::new();
        for block in self.list(session)? {
            out.push_str(block.command_provenance.label());
            out.push_str(" $ ");
            out.push_str(&block.command);
            out.push('\n');
            out.push_str(&block.output);
            if !block.output.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&format!(
                "[exit {}, {}]\n",
                block.exit_status, block.duration
            ));
        }
        Ok(out)
    }

    fn now_millis() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    /// Sanitize mission title/description text before persistence:
    /// scrub secret-like tokens and drop control characters, while
    /// preserving legitimate UTF-8 text.
    pub fn sanitize_mission_text(text: &str) -> String {
        scrub_secrets(text)
            .chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
            .trim()
            .to_string()
    }

    pub fn create_mission(&self, title: &str, description: &str) -> Result<i64> {
        let title = Self::sanitize_mission_text(title);
        let description = Self::sanitize_mission_text(description);
        let now = Self::now_millis();
        self.conn.execute(
            "INSERT INTO missions (title, description, created_at, updated_at) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![title, description, now, now],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn get_mission(&self, id: i64) -> Result<Option<Mission>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, title, description, created_at, updated_at FROM missions WHERE id = ?1",
        )?;
        let mut rows = stmt.query(rusqlite::params![id])?;
        if let Some(row) = rows.next()? {
            Ok(Some(Mission {
                id: row.get(0)?,
                title: row.get(1)?,
                description: row.get(2)?,
                created_at: row.get(3)?,
                updated_at: row.get(4)?,
            }))
        } else {
            Ok(None)
        }
    }

    pub fn list_missions(&self) -> Result<Vec<Mission>> {
        let mut stmt = self.conn.prepare("SELECT id, title, description, created_at, updated_at FROM missions ORDER BY created_at ASC, id ASC")?;
        let rows = stmt.query_map([], |row| {
            Ok(Mission {
                id: row.get(0)?,
                title: row.get(1)?,
                description: row.get(2)?,
                created_at: row.get(3)?,
                updated_at: row.get(4)?,
            })
        })?;
        rows.collect()
    }

    /// Bounded mission list for native panel rendering. `limit` is clamped
    /// to a sane range so a bad caller cannot request an unbounded read.
    pub fn list_missions_bounded(&self, limit: usize) -> Result<Vec<Mission>> {
        let limit = limit.clamp(1, 256) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT id, title, description, created_at, updated_at
             FROM missions ORDER BY created_at ASC, id ASC LIMIT ?1",
        )?;
        let rows = stmt.query_map(rusqlite::params![limit], |row| {
            Ok(Mission {
                id: row.get(0)?,
                title: row.get(1)?,
                description: row.get(2)?,
                created_at: row.get(3)?,
                updated_at: row.get(4)?,
            })
        })?;
        rows.collect()
    }

    pub fn update_mission(&self, id: i64, title: &str, description: &str) -> Result<bool> {
        let title = Self::sanitize_mission_text(title);
        let description = Self::sanitize_mission_text(description);
        let now = Self::now_millis();
        let changed = self.conn.execute(
            "UPDATE missions SET title = ?1, description = ?2, updated_at = ?3 WHERE id = ?4",
            rusqlite::params![title, description, now, id],
        )?;
        Ok(changed > 0)
    }

    pub fn delete_mission(&self, id: i64) -> Result<bool> {
        self.conn.execute("BEGIN IMMEDIATE", [])?;
        let mut __tx_guard = TransactionGuard {
            conn: &self.conn,
            committed: false,
        };
        self.conn.execute(
            "DELETE FROM mission_commands WHERE mission_id = ?1",
            rusqlite::params![id],
        )?;
        let changed = self
            .conn
            .execute("DELETE FROM missions WHERE id = ?1", rusqlite::params![id])?;
        self.conn.execute("COMMIT", [])?;
        __tx_guard.committed = true;
        Ok(changed > 0)
    }

    pub fn link_command(
        &self,
        mission_id: i64,
        block_id: i64,
        session: &str,
        provenance: &str,
    ) -> Result<bool> {
        self.conn.execute("BEGIN IMMEDIATE", [])?;
        let mut __tx_guard = TransactionGuard {
            conn: &self.conn,
            committed: false,
        };
        let exists: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM missions WHERE id = ?1",
            rusqlite::params![mission_id],
            |row| row.get(0),
        )?;
        if exists == 0 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        let now = Self::now_millis();
        let provenance = if provenance.trim().is_empty() {
            "user"
        } else {
            provenance.trim()
        };
        let inserted = self.conn.execute(
            "INSERT OR IGNORE INTO mission_commands (mission_id, block_id, session, provenance, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![mission_id, block_id, session, provenance, now],
        )?;
        if inserted > 0 {
            self.conn.execute(
                "UPDATE missions SET updated_at = ?1 WHERE id = ?2",
                rusqlite::params![now, mission_id],
            )?;
        }
        self.conn.execute("COMMIT", [])?;
        __tx_guard.committed = true;
        Ok(inserted > 0)
    }

    pub fn unlink_command(&self, mission_id: i64, block_id: i64, session: &str) -> Result<bool> {
        self.conn.execute("BEGIN IMMEDIATE", [])?;
        let mut __tx_guard = TransactionGuard {
            conn: &self.conn,
            committed: false,
        };
        let changed = self.conn.execute(
            "DELETE FROM mission_commands WHERE mission_id = ?1 AND block_id = ?2 AND session = ?3",
            rusqlite::params![mission_id, block_id, session],
        )?;
        if changed > 0 {
            self.conn.execute(
                "UPDATE missions SET updated_at = ?1 WHERE id = ?2",
                rusqlite::params![Self::now_millis(), mission_id],
            )?;
        }
        self.conn.execute("COMMIT", [])?;
        __tx_guard.committed = true;
        Ok(changed > 0)
    }

    pub fn mission_commands(&self, mission_id: i64) -> Result<Vec<MissionCommand>> {
        let mut stmt = self.conn.prepare("SELECT mission_id, block_id, session, provenance, created_at FROM mission_commands WHERE mission_id = ?1 ORDER BY created_at ASC, block_id ASC")?;
        let rows = stmt.query_map(rusqlite::params![mission_id], |row| {
            Ok(MissionCommand {
                mission_id: row.get(0)?,
                block_id: row.get(1)?,
                session: row.get(2)?,
                provenance: row.get(3)?,
                created_at: row.get(4)?,
                available: false,
            })
        })?;
        let mut out: Vec<MissionCommand> = rows.collect::<Result<Vec<_>>>()?;
        for mc in &mut out {
            mc.available = self.block_available(mc.block_id, &mc.session)?;
        }
        Ok(out)
    }

    /// Bounded evidence list for the native Mission view. The limit is
    /// clamped so panel refreshes cannot read an unbounded association set.
    pub fn mission_commands_bounded(
        &self,
        mission_id: i64,
        limit: usize,
    ) -> Result<Vec<MissionCommand>> {
        let limit = limit.clamp(1, 256) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT mission_id, block_id, session, provenance, created_at
             FROM mission_commands WHERE mission_id = ?1
             ORDER BY created_at ASC, block_id ASC LIMIT ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![mission_id, limit], |row| {
            Ok(MissionCommand {
                mission_id: row.get(0)?,
                block_id: row.get(1)?,
                session: row.get(2)?,
                provenance: row.get(3)?,
                created_at: row.get(4)?,
                available: false,
            })
        })?;
        let mut out: Vec<MissionCommand> = rows.collect::<Result<Vec<_>>>()?;
        for mc in &mut out {
            mc.available = self.block_available(mc.block_id, &mc.session)?;
        }
        Ok(out)
    }

    fn block_available(&self, block_id: i64, session: &str) -> Result<bool> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM blocks WHERE id = ?1 AND session = ?2",
            rusqlite::params![block_id, session],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    pub fn missions_for_block(&self, block_id: i64, session: &str) -> Result<Vec<i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT mission_id FROM mission_commands WHERE block_id = ?1 AND session = ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![block_id, session], |row| row.get(0))?;
        rows.collect()
    }

    pub fn mission_command_block(&self, block_id: i64, session: &str) -> Result<Option<Block>> {
        let mut stmt = self.conn.prepare("SELECT id, session, command, output, exit_code, exit_status, cwd, git_branch, duration_ms, duration_status, cwd_status, git_branch_status, command_status FROM blocks WHERE id = ?1 AND session = ?2")?;
        let mut rows = stmt.query(rusqlite::params![block_id, session])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row_to_block(row)?))
        } else {
            Ok(None)
        }
    }
}

fn row_to_block(row: &rusqlite::Row<'_>) -> Result<Block> {
    let raw_duration: i64 = row.get(8)?;
    let duration_ms = u64::try_from(raw_duration).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Integer, Box::new(e))
    })?;
    let duration_status: String = row.get(9)?;
    let code: i32 = row.get(4)?;
    let status = ExitStatus::from_db(&row.get::<_, String>(5)?, code);
    let cwd = Cwd::from_db(row.get_ref(10)?.as_str()?, row.get(6)?);
    Ok(Block {
        command_provenance: CommandProvenance::from_db(row)?,
        id: row.get(0)?,
        session: row.get(1)?,
        command: scrub_secrets(&row.get::<_, String>(2)?),
        output: scrub_secrets(&row.get::<_, String>(3)?),
        exit_status: status,
        git_branch: GitBranch::from_db(row, &cwd)?,
        cwd,
        duration: Duration::from_db(&duration_status, duration_ms),
    })
}

/// Key prefixes scrubbed from stored text, longest first, with the
/// minimum tail length that counts as a secret (keeps `sk-folders`
/// and short fragments intact).
const SECRET_PREFIXES: &[(&str, usize)] = &[
    ("github_pat_", 16),
    ("sk-or-", 16),
    ("sk-ant-", 16),
    ("sk-proj-", 16),
    ("xoxb-", 16),
    ("xoxp-", 16),
    ("xoxa-", 16),
    ("xoxo-", 16),
    ("Bearer ", 8),
    ("ghp_", 16),
    ("gho_", 16),
    ("AKIA", 16),
    ("sk-", 16),
];

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '~' | '+' | '/' | '=' | '.')
}

/// Replace key-like tokens with [REDACTED]. Runs on every stored
/// command and output; history search and ghost text see only the
/// scrubbed form.
pub fn scrub_secrets(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        let mut hit: Option<usize> = None;
        for (prefix, min_tail) in SECRET_PREFIXES {
            if let Some(tail) = rest.strip_prefix(prefix) {
                let tail_len: usize = tail.chars().take_while(|c| is_token_char(*c)).count();
                if tail_len >= *min_tail {
                    hit =
                        Some(prefix.len() + tail.chars().take_while(|c| is_token_char(*c)).count());
                    break;
                }
            }
        }
        match hit {
            Some(len) => {
                out.push_str("[REDACTED]");
                i += len;
            }
            None => {
                let c = rest.chars().next().unwrap();
                out.push(c);
                i += c.len_utf8();
            }
        }
    }
    out
}
