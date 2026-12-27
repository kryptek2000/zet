// Block recorder: FinalTerm OSC 133 markers (emitted by shell/zet-integration
// scripts) become Store blocks. Markers carry absolute grid positions
// snapshotted at parse time, so pump timing is free: one pump per frame is
// fine, and positions survive scrolls between feed and pump (up to scrollback
// cap eviction, which shifts absolute rows and is out of scope).
//
// Markers: B = command input starts (cursor = prompt end), C = pre-exec
// (command = prompt row from B column), D;<code> = done (output = absolute
// lines after the command row through D's row, edge-trimmed). D without a
// preceding C (aborted prompt) records nothing.

use zet_term::{MarkerKind, Terminal};

use crate::{Block, Cwd, GitBranch, Store};
use std::collections::VecDeque;

/// At most one query per completed block with usable process context.
pub fn git_branch(cwd: &Cwd) -> GitBranch {
    let Cwd::ProcessAtPump(path) = cwd else {
        return GitBranch::Unknown;
    };
    if path.is_empty() {
        return GitBranch::Unknown;
    }
    let Ok(out) = std::process::Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["branch", "--show-current"])
        .output()
    else {
        return GitBranch::Unknown;
    };
    if !out.status.success() {
        return GitBranch::Unknown;
    }
    branch_output(&out.stdout)
}

fn branch_output(bytes: &[u8]) -> GitBranch {
    let Ok(line) = std::str::from_utf8(bytes) else {
        return GitBranch::Unknown;
    };
    let name = line.strip_suffix('\n').unwrap_or(line);
    if name.is_empty() || name.contains(|c: char| c.is_ascii_control() || c == ' ') {
        return GitBranch::Unknown;
    }
    GitBranch::QueriedAtPump(name.to_owned())
}

#[test]
fn ambiguous_branch_output_is_unknown() {
    for bytes in [
        b"".as_slice(),
        b"\n",
        b"a\nb\n",
        b"a\n\n",
        b"\xff",
        b"two names",
    ] {
        assert_eq!(branch_output(bytes), GitBranch::Unknown);
    }
}

pub struct Recorder {
    store: Store,
    session: String,
    cmd: Option<(usize, usize)>,
    pending: Option<(String, String)>,
    exec_observed: Option<std::time::Instant>,
    /// Shell-reported command names (133;X markers), drained by the
    /// window into its KnownCommands set.
    cmd_names: Vec<String>,
    /// Last nonzero-exit block (command, cwd, output, exit), drained by
    /// the window for did-you-mean offers. Preview fuel only.
    last_failed: Option<(String, Cwd, String, i32)>,
    recorded_events: VecDeque<i64>,
    recorded_dropped: u64,
    /// Lifetime count of failed block appends. History only: callers that
    /// report loss must consume the delta below, not this running total.
    recorded_failed_persists: u64,
    /// Failed appends not yet reported to an observer. Drained exactly
    /// once so a pump/finalize pair cannot double count.
    pending_failed_persists: u64,
    recorded_capacity: usize,
}

impl Recorder {
    pub fn new(store: Store, session: &str) -> Self {
        Recorder {
            store,
            session: session.to_string(),
            cmd: None,
            pending: None,
            exec_observed: None,
            cmd_names: Vec::new(),
            last_failed: None,
            recorded_events: VecDeque::new(),
            recorded_dropped: 0,
            recorded_failed_persists: 0,
            pending_failed_persists: 0,
            recorded_capacity: 128,
        }
    }

    /// Shell-reported names since the last call (aliases/functions).
    pub fn drain_cmd_names(&mut self) -> Vec<String> {
        std::mem::take(&mut self.cmd_names)
    }

    /// Last failed block since the last call, for fix-it offers.
    pub fn drain_failed(&mut self) -> Option<(String, Cwd, String, i32)> {
        self.last_failed.take()
    }

    /// Last recorded block since the last pump, if one settled. Used by
    /// the agent-observation adapter; the block id is the persisted
    /// identity and the command is the recorded command text.
    pub fn drain_recorded(&mut self) -> Vec<i64> {
        self.recorded_events.drain(..).collect()
    }

    pub fn recorded_dropped(&self) -> u64 {
        self.recorded_dropped
    }

    /// Lifetime number of failed block appends, for audit and tests.
    /// Reporting paths must use [`Self::drain_persistence_failures`].
    pub fn recorded_failed_persists(&self) -> u64 {
        self.recorded_failed_persists
    }

    /// Consume the failed appends that have not been reported yet. Each
    /// failure is returned exactly once; repeated pumps and finalization
    /// therefore cannot double count. Saturating, so an exhausted counter
    /// stays exhausted instead of wrapping.
    pub fn drain_persistence_failures(&mut self) -> u64 {
        std::mem::take(&mut self.pending_failed_persists)
    }

    pub fn blocks(&self) -> rusqlite::Result<Vec<Block>> {
        self.store.list(&self.session)
    }

    /// Number of recorded blocks for this session, without loading rows.
    pub fn block_count(&self) -> usize {
        self.store.count(&self.session).unwrap_or(0)
    }

    /// The most recent recorded commands for this session, without
    /// loading their output blobs.
    pub fn recent_commands(&self, limit: usize) -> rusqlite::Result<Vec<Block>> {
        self.store.recent_commands(&self.session, limit)
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn timeline(&self, limit: usize) -> rusqlite::Result<Vec<Block>> {
        self.store.timeline(limit)
    }

    pub fn latest_block_id(&self) -> rusqlite::Result<Option<i64>> {
        self.store.latest_block_id()
    }

    pub fn output_preview(
        &self,
        id: i64,
        max_chars: usize,
    ) -> rusqlite::Result<Option<crate::OutputPreview>> {
        self.store.output_preview(&self.session, id, max_chars)
    }

    pub fn preview_output(
        &self,
        id: i64,
        max_chars: usize,
    ) -> rusqlite::Result<Option<crate::OutputPreview>> {
        self.store.preview_output(&self.session, id, max_chars)
    }

    pub fn get_output_preview(
        &self,
        id: i64,
        max_chars: usize,
    ) -> rusqlite::Result<Option<crate::OutputPreview>> {
        self.store.get_output_preview(&self.session, id, max_chars)
    }

    /// The session key this recorder is bound to.
    pub fn session(&self) -> &str {
        &self.session
    }

    /// Text being typed at the current prompt: (text, prompt column,
    /// absolute prompt row). Some only while typing (after B, before C);
    /// None while executing or idle. Ghost-text source for autocomplete.
    pub fn current_input(&self, term: &Terminal) -> Option<(String, usize, usize)> {
        let (abs, col) = self.cmd?;
        if self.pending.is_some() {
            return None;
        }
        let sb = term.scrollback_len();
        let cur_abs = sb + term.cursor().1;
        let mut text = String::new();
        for r in abs..=cur_abs {
            let line = abs_line_text(term, r);
            let part = if r == abs {
                line.chars().skip(col).collect::<String>()
            } else {
                line
            };
            text.push_str(&part);
        }
        Some((text.trim_end().to_string(), col, abs))
    }

    pub fn pump(&mut self, term: &mut Terminal, cwd: &str) {
        let markers = term.drain_markers();
        // Even an unmatched Done makes this single process sample ambiguous.
        let mut done = markers
            .iter()
            .filter(|m| matches!(m.kind, MarkerKind::Done));
        let cwd = if !cwd.is_empty() && done.next().is_some() && done.next().is_none() {
            Cwd::ProcessAtPump(cwd.to_owned())
        } else {
            Cwd::Unknown
        };
        for m in markers {
            match m.kind {
                MarkerKind::Input => {
                    self.cmd = Some((m.abs_row, m.col));
                    self.pending = None;
                    self.exec_observed = None;
                }
                MarkerKind::Exec => {
                    let Some((b_abs, b_col)) = self.cmd else {
                        continue;
                    };
                    // Real shells put C on the row after the command (the
                    // Enter echo moves down first): the command spans rows
                    // B..C, output never lands there. Join them (wrapped and
                    // PS2-continuation rows alike, newline-joined).
                    // Degenerate C-on-command-row falls back to the snapshot.
                    let command = if m.abs_row == b_abs {
                        m.line
                            .chars()
                            .skip(b_col)
                            .collect::<String>()
                            .trim_end()
                            .to_string()
                    } else {
                        let mut text = String::new();
                        for r in b_abs..m.abs_row {
                            let line = abs_line_text(term, r);
                            let part = if r == b_abs {
                                line.chars().skip(b_col).collect::<String>()
                            } else {
                                line
                            };
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(&part);
                        }
                        text.trim_end().to_string()
                    };
                    if command.is_empty() {
                        self.cmd = None;
                        continue;
                    }
                    self.pending = Some((command, m.line.clone()));
                    self.exec_observed = m.observed_at;
                }
                MarkerKind::Done => self.finish(term, &cwd, &m),
                // X: shell-reported names; never a block, just vocab.
                MarkerKind::Cmds => {
                    self.cmd_names
                        .extend(m.line.split_whitespace().map(str::to_string));
                }
            }
        }
    }

    /// Persist an unfinished (no Done marker) executed command as an
    /// `ExitStatus::Unknown` block. Used when feeding is aborted mid-command
    /// so already-observed evidence is not lost. Does not fabricate output.
    pub fn finalize_pending_as_unknown(&mut self, _term: &mut Terminal) {
        let (command, _c_line) = match self.pending.take() {
            Some(p) => p,
            None => return,
        };
        let abs = match self.cmd.take() {
            Some((abs, _)) => abs,
            None => return,
        };
        self.exec_observed.take();
        if command.is_empty() {
            return;
        }
        let block = Block {
            command_provenance: crate::CommandProvenance::Reconstructed,
            id: 0,
            session: self.session.clone(),
            command,
            output: String::new(),
            exit_status: crate::ExitStatus::Unknown,
            cwd: Cwd::Unknown,
            git_branch: GitBranch::Unknown,
            duration: crate::Duration::Unknown,
        };
        let _ = abs;
        match self
            .store
            .insert_block(&block, crate::CommandProvenance::Reconstructed)
        {
            Ok(id) => {
                if self.recorded_events.len() >= self.recorded_capacity {
                    self.recorded_events.pop_front();
                    self.recorded_dropped = self.recorded_dropped.saturating_add(1);
                }
                self.recorded_events.push_back(id);
            }
            Err(_) => {
                self.recorded_failed_persists = self.recorded_failed_persists.saturating_add(1);
                self.pending_failed_persists = self.pending_failed_persists.saturating_add(1);
            }
        }
    }
    fn finish(&mut self, term: &Terminal, cwd: &Cwd, done: &zet_term::Marker) {
        let (command, c_line) = self.pending.take().unwrap_or_default();
        let abs = match self.cmd.take() {
            Some((abs, _)) => abs,
            None => return,
        };
        let exec_observed = self.exec_observed.take();
        if command.is_empty() {
            return;
        }
        // Rows strictly between command and Done come from the grid (they
        // predate any later prompt). Done's own row uses its parse-time
        // snapshot: the next prompt lands there after D fires, and a lazy
        // read would leak it into output.
        let mut lines: Vec<String> = ((abs + 1)..done.abs_row)
            .map(|r| abs_line_text(term, r))
            .collect();
        let tail = if done.abs_row == abs {
            // Same row: strip the exact prompt+command prefix.
            done.line
                .trim_end()
                .strip_prefix(c_line.trim_end())
                .unwrap_or("")
                .trim_end()
                .to_string()
        } else {
            done.line.trim_end().to_string()
        };
        lines.push(tail);
        while lines.first().is_some_and(|l| l.is_empty()) {
            lines.remove(0);
        }
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        let branch = git_branch(cwd);
        let exit_status = match done.exit_code {
            Some(code) => crate::ExitStatus::Known(code),
            None => crate::ExitStatus::Unknown,
        };
        let duration = match (exec_observed, done.observed_at) {
            (Some(start), Some(end)) if end > start => {
                crate::Duration::Observed(end.duration_since(start).as_millis() as u64)
            }
            _ => crate::Duration::Unknown,
        };
        let block = Block {
            command_provenance: crate::CommandProvenance::Reconstructed,
            id: 0,
            session: self.session.clone(),
            command,
            output: lines.join("\n"),
            exit_status,
            cwd: cwd.clone(),
            git_branch: branch,
            duration,
        };
        if let crate::ExitStatus::Known(code) = exit_status {
            if code != 0 {
                self.last_failed = Some((
                    block.command.clone(),
                    block.cwd.clone(),
                    block.output.clone(),
                    code,
                ));
            }
        }
        match self
            .store
            .insert_block(&block, crate::CommandProvenance::Reconstructed)
        {
            Ok(id) => {
                if self.recorded_events.len() >= self.recorded_capacity {
                    self.recorded_events.pop_front();
                    self.recorded_dropped = self.recorded_dropped.saturating_add(1);
                }
                self.recorded_events.push_back(id);
            }
            Err(_) => {
                self.recorded_failed_persists = self.recorded_failed_persists.saturating_add(1);
                self.pending_failed_persists = self.pending_failed_persists.saturating_add(1);
            }
        }
    }
}

fn abs_line_text(term: &Terminal, abs: usize) -> String {
    let sb = term.scrollback_len();
    let raw = if abs < sb {
        term.scrollback_line(abs).unwrap_or_default()
    } else {
        term.line_text(abs - sb)
    };
    raw.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failing_recorder() -> Recorder {
        let store = Store::open_in_memory().unwrap();
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER zet_fail_append
                 BEFORE INSERT ON blocks
                 BEGIN SELECT RAISE(ABORT, 'injected append failure'); END;",
            )
            .unwrap();
        Recorder::new(store, "s1")
    }

    #[test]
    fn one_failed_append_is_drained_exactly_once() {
        let mut rec = failing_recorder();
        let mut term = Terminal::new(40, 10);
        term.feed(b"$ \x1b]133;B\x07echo hi\x1b]133;C\x07\r\nhi\r\n\x1b]133;D;0\x07");
        rec.pump(&mut term, "/tmp");

        assert_eq!(rec.recorded_failed_persists(), 1);
        assert_eq!(rec.drain_persistence_failures(), 1);
        assert_eq!(rec.drain_persistence_failures(), 0);

        // Repeated pumps and final-style pumps observe no new failure.
        for _ in 0..500 {
            rec.pump(&mut term, "/tmp");
        }
        assert_eq!(rec.drain_persistence_failures(), 0);
        // Historical total is preserved for audit.
        assert_eq!(rec.recorded_failed_persists(), 1);
    }
}
