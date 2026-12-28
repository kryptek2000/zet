//! The terminal window: real PTY + grid + GPU, keyboard in, pixels out.
//!
//! This is the product. It lives in the `zet` binary crate (the
//! composition root) so `zet-gpu` stays a pure renderer with no edge
//! to the agent/model stack. `run(goal)` opens the window; `Some(goal)`
//! starts that agent turn once the shell reaches its first prompt.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::Window;
use zet_gpu::input::{
    is_agent_toggle, is_close_tab, is_copy, is_cycle_tab, is_inspector_toggle, is_mission_mode,
    is_new_tab, is_paste, is_rail_toggle, is_search, is_select_all, translate,
};
use zet_gpu::presentation::{
    UI_BODY, UI_BRAND, UI_COMMAND, UI_HEADER, UI_META, UI_OUTPUT, UI_SECTION, UI_SESSION, UI_VALUE,
};
use zet_gpu::selection::Selection;
use zet_gpu::Renderer;
use zet_pty::shell::ShellState;
use zet_pty::Session;
use zet_term::Terminal;

use crate::terminal_engine::{EngineKind, TerminalEngine};

mod finalize;
pub mod layout;
mod mouse_report;
pub mod panels;
mod perf_activity;
mod perf_stage;
mod welcome;

const HOOKS: [(&str, &str); 2] = [
    ("bash", "zet-integration.bash"),
    ("zsh", "zet-integration.zsh"),
];

/// Three compact pixel rows reserve enough vertical room for Aperture's
/// identity/header band while leaving Terminal Focus completely untouched.
const APP_CHROME_ROWS: usize = 3;

fn shell_program() -> (String, Option<String>) {
    shell_program_for(std::env::var("SHELL").ok().as_deref())
}

/// Resolve the shell program and its integration hook from an explicit
/// `SHELL` value (or `None` for the default). Kept separate from
/// `shell_program` so tests and callers can pass the value directly
/// instead of mutating the process environment.
fn shell_program_for(shell: Option<&str>) -> (String, Option<String>) {
    let prog = shell.unwrap_or("bash").to_string();
    let stem = std::path::Path::new(&prog)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let hook = HOOKS
        .iter()
        .find(|(name, _)| *name == stem)
        .map(|(_, file)| format!("{}/../../shell/{file}", env!("CARGO_MANIFEST_DIR")));
    (prog, hook)
}

/// The lines typed into a fresh shell, in order: the session id the
/// shell exports, then the shell integration hook.
///
/// The session id travels by environment variable: the shell exports
/// it, so every child — `zet blocks`, `zet replay`, `zet journal` —
/// names this session without anyone having to pass it on the command
/// line. Typed into the PTY like the hook line below, so no zet-pty
/// change is needed.
fn setup_lines(session_id: &str, hook: Option<&str>) -> String {
    let mut out = format!("export ZET_SESSION={session_id}\n");
    if let Some(hook) = hook {
        out.push_str(&format!("source {hook}\nclear\n"));
    }
    out
}

/// One terminal tab: everything bound to a single shell session.
/// The window holds a Vec<Tab> + active index; shared chrome
/// (renderer, key/mouse state, model specs, perf) stays on App.
struct Tab {
    session: Option<Session>,
    term: Terminal,
    shell_state: ShellState,
    session_id: u64,
    rx: Option<Receiver<(Vec<u8>, std::time::Instant)>>,
    dead: bool,
    /// Set by the first `finalize_tab_for_closure` call. Shutdown is
    /// idempotent: a second pass must not re-report recorder loss,
    /// persistence failures, or incomplete delivery.
    finalized: bool,
    /// Per-tab terminal engine failure. A feed or frame failure on one tab
    /// is isolated here instead of poisoning the app-global `engine_error`,
    /// so other tabs remain usable.
    engine_error: Option<String>,
    #[cfg(test)]
    test_feed_error_chunk: Option<usize>,
    #[cfg(test)]
    test_resize_error: bool,
    #[cfg(test)]
    test_resize_reply_write_error: bool,
    #[cfg(test)]
    test_frame_error: bool,
    erase: u8,
    recorder: Option<zet_blocks::Recorder>,
    ghost: zet_suggest::Ghost,
    selection: Option<Selection>,
    selecting: bool,
    pending_fix: Option<String>,
    nl_rx: Option<Receiver<Result<Option<String>, String>>>,
    nl_wake: bool,
    goal_mode: bool,
    agent_busy: bool,
    agent_rx: Option<Receiver<Option<AgentDone>>>,
    plan_rx: Option<Receiver<PlanDraft>>,
    pending_plan: Option<(String, Vec<String>)>,
    exec_req_rx: Option<Receiver<String>>,
    exec_res_tx: Option<Sender<ExecRes>>,
    exec_pending: Option<PendingExec>,
    last_journal: Vec<zet_agent::JournalEntry>,
    undo_rx: Option<Receiver<Result<(), String>>>,
    was_alt: bool,
    search: SearchState,
    /// The one live terminal engine for this tab. Resolved once at spawn and
    /// never swapped, so a run is never half one engine and half the other.
    engine: TerminalEngine,
    #[cfg(feature = "ghostty-vt")]
    ghostty_frame: Option<zet_gpu::renderer::GhosttyRichFrame>,
    #[cfg(feature = "ghostty-vt")]
    ghostty_background: Option<zet_gpu::quad::Rgba>,
    #[cfg(feature = "ghostty-vt")]
    ghostty_cursor_shape: zet_gpu::renderer::GhosttyCursorShape,
}

/// Scrollback find state (per tab): the query, absolute-row matches,
/// and the current hit. Typing goes to the query, never the PTY.
struct SearchState {
    on: bool,
    query: String,
    matches: Vec<(usize, usize, usize)>,
    current: usize,
    /// Ghostty-native find state. Contains only UI/scalar progress and owned
    /// viewport-relative spans — never observer matches or raw FFI handles.
    #[cfg(feature = "ghostty-vt")]
    ghostty: GhosttySearchState,
}

#[cfg(feature = "ghostty-vt")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GhosttySearchNotice {
    Failed,
    QueryTooLong,
}

#[cfg(feature = "ghostty-vt")]
#[derive(Default)]
struct GhosttySearchState {
    overlay: Option<zet_gpu::renderer::ViewportSearchOverlay>,
    progress: Option<crate::ghostty::SearchProgress>,
    notice: Option<GhosttySearchNotice>,
    first_select_pending: bool,
    next_turn: Option<std::time::Instant>,
    overlay_dims: Option<(u16, u16)>,
}

/// Search hit list + current index handed to the renderer overlay.
type SearchHighlights = (Vec<(usize, usize, usize)>, usize);

#[cfg(test)]
thread_local! {
    static TEST_CLIPBOARD: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
    static TEST_CLIPBOARD_FAILURE: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
    static TEST_CLIPBOARD_STALE_READBACK: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
    static TEST_CLIPBOARD_OWNER_ACTIVE: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(not(test))]
thread_local! {
    // Linux clipboards are hosted by the application that wrote them. Keep
    // this owner alive on the UI thread so other applications can request the
    // copied text after the write returns.
    static OS_CLIPBOARD_OWNER: std::cell::RefCell<Option<arboard::Clipboard>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(all(test, feature = "ghostty-vt"))]
fn reset_test_clipboard(value: Option<&str>) {
    TEST_CLIPBOARD.with(|clip| *clip.borrow_mut() = value.map(str::to_string));
    TEST_CLIPBOARD_FAILURE.with(|failure| *failure.borrow_mut() = None);
    TEST_CLIPBOARD_STALE_READBACK.with(|stale| *stale.borrow_mut() = None);
    TEST_CLIPBOARD_OWNER_ACTIVE.with(|active| active.set(false));
}

#[cfg(all(test, feature = "ghostty-vt"))]
fn next_test_clipboard_write_leaves_stale_text(text: &str) {
    TEST_CLIPBOARD_STALE_READBACK.with(|stale| *stale.borrow_mut() = Some(text.to_string()));
}

#[cfg(all(test, feature = "ghostty-vt"))]
fn test_clipboard() -> Option<String> {
    TEST_CLIPBOARD.with(|clip| clip.borrow().clone())
}

#[cfg(all(test, feature = "ghostty-vt"))]
fn test_clipboard_owner_active() -> bool {
    TEST_CLIPBOARD_OWNER_ACTIVE.with(std::cell::Cell::get)
}

#[cfg(all(test, feature = "ghostty-vt"))]
fn fail_next_clipboard_write(message: &str) {
    TEST_CLIPBOARD_FAILURE.with(|failure| *failure.borrow_mut() = Some(message.to_string()));
}

/// Write copied terminal text to the OS clipboard. Failure text is surfaced
/// through the existing content-free ghost notice and never includes copied
/// content.
#[cfg(test)]
fn clipboard_set_text(text: &str) -> Result<(), String> {
    TEST_CLIPBOARD_FAILURE.with(|failure| {
        if let Some(message) = failure.borrow_mut().take() {
            return Err(message);
        }
        let stale = TEST_CLIPBOARD_STALE_READBACK.with(|value| value.borrow_mut().take());
        TEST_CLIPBOARD
            .with(|clip| *clip.borrow_mut() = Some(stale.unwrap_or_else(|| text.to_string())));
        TEST_CLIPBOARD_OWNER_ACTIVE.with(|active| active.set(true));
        let actual = TEST_CLIPBOARD.with(|clip| clip.borrow().clone());
        if actual.as_deref() != Some(text) {
            return Err("clipboard read-back mismatch".to_string());
        }
        Ok(())
    })
}

/// Write copied terminal text to the OS clipboard. Failure text is surfaced
/// through the existing content-free ghost notice and never includes copied
/// content.
#[cfg(not(test))]
fn clipboard_set_text(text: &str) -> Result<(), String> {
    OS_CLIPBOARD_OWNER.with(|owner| {
        let mut owner = owner.borrow_mut();
        if owner.is_none() {
            *owner = Some(arboard::Clipboard::new().map_err(|e| e.to_string())?);
        }
        let clipboard = owner
            .as_mut()
            .ok_or_else(|| "clipboard owner unavailable".to_string())?;
        clipboard
            .set_text(text.to_string())
            .map_err(|e| e.to_string())?;
        let actual = clipboard.get_text().map_err(|e| e.to_string())?;
        if actual != text {
            return Err("clipboard read-back mismatch".to_string());
        }
        Ok(())
    })
}

type PtyOutputQueue = (
    mpsc::SyncSender<(Vec<u8>, std::time::Instant)>,
    mpsc::Receiver<(Vec<u8>, std::time::Instant)>,
);

/// Bounded PTY reader output queue: 256 chunks of at most 4096 bytes
/// (1 MiB). The reader blocks once this is full and resumes losslessly
/// after the receiver drains. The 4096-byte reader maximum is what keeps
/// the chunk-count bound equivalent to a 1 MiB byte bound.
const PTY_OUTPUT_QUEUE_CAPACITY: usize = 256;

/// Construct the bounded queue used to carry PTY reader output.
fn pty_output_queue() -> PtyOutputQueue {
    mpsc::sync_channel(PTY_OUTPUT_QUEUE_CAPACITY)
}

fn submit_reply_batch(
    replies: &[Vec<u8>],
    mut write: impl FnMut(&[u8]) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let total_len = replies.iter().map(Vec::len).sum();
    let mut batch = Vec::with_capacity(total_len);
    for reply in replies {
        batch.extend_from_slice(reply);
    }
    if batch.is_empty() {
        return Ok(());
    }
    write(&batch)
}

fn spawn_pty_reader(
    reader: Box<dyn std::io::Read + Send>,
    tx: mpsc::SyncSender<(Vec<u8>, std::time::Instant)>,
    wake: impl Fn(usize, std::time::Instant) + Send + 'static,
) {
    std::thread::spawn(move || {
        let mut reader = reader;
        let mut buf = [0u8; 4096];
        use std::io::Read;
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    // Capture the observation instant at true reader read
                    // completion, before the bytes enter the channel.
                    let observed = std::time::Instant::now();
                    if tx.send((buf[..n].to_vec(), observed)).is_err() {
                        break;
                    }
                    wake(n, observed);
                }
                Err(_) => break,
            }
        }
    });
}

impl Tab {
    /// Spawn a shell + reader thread + recorder: the per-tab pieces
    /// of what main() built inline. `wake` nudges the event loop when
    /// PTY bytes land so output renders instantly.
    fn spawn(
        prog: &str,
        hook: Option<String>,
        wake: EventLoopProxy<()>,
        kind: EngineKind,
    ) -> Result<Self, crate::terminal_engine::EngineError> {
        // Resolve the engine before spawning a shell: an explicit request
        // that cannot be honoured must fail before a session exists.
        let engine = TerminalEngine::init(kind)?;
        let mut session =
            Session::spawn("env", &["TERM=xterm-256color", prog, "-i"], 80, 24).unwrap();
        zet_gpu::perf_mark("shell_spawn");
        let terminal_session_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        static TAB_SESSION_COUNTER: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let tab_number = TAB_SESSION_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let session_id = format!(
            "{}-{}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
            std::process::id(),
            tab_number
        );
        let setup = setup_lines(&session_id, hook.as_deref());
        let _ = session.write_all(setup.as_bytes());
        let reader = session.clone_reader().unwrap();
        let (tx, rx) = pty_output_queue();
        spawn_pty_reader(reader, tx, move |_, _| {
            let _ = wake.send_event(());
        });
        let recorder =
            zet_blocks::Store::open_default_with_busy_timeout(std::time::Duration::from_millis(50))
                .map(|store| zet_blocks::Recorder::new(store, &session_id))
                .ok();
        let ghost = zet_suggest::Ghost::new(
            zet_blocks::Store::open_default_with_busy_timeout(std::time::Duration::from_millis(50))
                .or_else(|_| zet_blocks::Store::open_in_memory())
                .expect("in-memory store"),
        );
        let erase = session.erase_char();
        Ok(Tab {
            session: Some(session),
            term: Terminal::new(80, 24),
            shell_state: ShellState::new(),
            session_id: terminal_session_id,
            rx: Some(rx),
            dead: false,
            finalized: false,
            engine_error: None,
            #[cfg(test)]
            test_feed_error_chunk: None,
            #[cfg(test)]
            test_resize_error: false,
            #[cfg(test)]
            test_resize_reply_write_error: false,
            #[cfg(test)]
            test_frame_error: false,
            erase,
            recorder,
            ghost,
            selection: None,
            selecting: false,
            pending_fix: None,
            nl_rx: None,
            nl_wake: false,
            goal_mode: false,
            agent_busy: false,
            agent_rx: None,
            plan_rx: None,
            pending_plan: None,
            exec_req_rx: None,
            exec_res_tx: None,
            exec_pending: None,
            last_journal: zet_agent::read_journal(&zet_agent::journal_path_default())
                .map(|all| {
                    let start = all.len().saturating_sub(50);
                    all[start..].to_vec()
                })
                .unwrap_or_default(),
            undo_rx: None,
            was_alt: false,
            search: SearchState {
                on: false,
                query: String::new(),
                matches: Vec::new(),
                current: 0,
                #[cfg(feature = "ghostty-vt")]
                ghostty: GhosttySearchState::default(),
            },
            engine,
            #[cfg(feature = "ghostty-vt")]
            ghostty_frame: None,
            #[cfg(feature = "ghostty-vt")]
            ghostty_background: None,
            #[cfg(feature = "ghostty-vt")]
            ghostty_cursor_shape: zet_gpu::renderer::GhosttyCursorShape::Block,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Terminal,
    Rail,
    Inspector,
}

const MISSION_LIST_LIMIT: usize = 64;
const MISSION_EVIDENCE_LIMIT: usize = 64;
const MISSION_DB_BUSY_TIMEOUT_MS: u64 = 50;
const MISSION_EVIDENCE_START: u32 = 6;
const MISSION_EVIDENCE_ROW_HEIGHT: u32 = 3;

/// Single authoritative vertical map for the Mission Rail. Drawing,
/// hit-testing, and scrolling all consume this so the New Mission label and
/// the first mission row can never collide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MissionRailLayout {
    header: u32,
    separator: u32,
    new_action: u32,
    list_start: u32,
    list_rows: usize,
    footer: u32,
}

fn mission_rail_layout(rows: u32) -> MissionRailLayout {
    if rows == 0 {
        return MissionRailLayout {
            header: 0,
            separator: 0,
            new_action: 0,
            list_start: 0,
            list_rows: 0,
            footer: 0,
        };
    }
    let footer = rows - 1;
    let header = 1.min(footer);
    let separator = 2.min(footer);
    let new_action = 3.min(footer);
    let list_start = new_action.saturating_add(1).min(footer);
    let list_rows = footer.saturating_sub(list_start) as usize;
    MissionRailLayout {
        header,
        separator,
        new_action,
        list_start,
        list_rows,
        footer,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MissionRailTarget {
    NewMission,
    Mission(usize),
    None,
}

fn mission_rail_target(
    layout: MissionRailLayout,
    row: u32,
    mission_count: usize,
    scroll: usize,
) -> MissionRailTarget {
    if row == layout.new_action {
        return MissionRailTarget::NewMission;
    }
    if row < layout.list_start || row >= layout.footer {
        return MissionRailTarget::None;
    }
    let index = scroll + (row - layout.list_start) as usize;
    if index < mission_count && ((row - layout.list_start) as usize) < layout.list_rows {
        MissionRailTarget::Mission(index)
    } else {
        MissionRailTarget::None
    }
}

fn mission_evidence_visible_rows_for(rows: u32) -> usize {
    rows.saturating_sub(MISSION_EVIDENCE_START)
        .saturating_sub(1) as usize
        / MISSION_EVIDENCE_ROW_HEIGHT as usize
}

#[derive(Debug, Clone)]
struct MissionLinkView {
    block_id: i64,
    session: String,
    provenance: String,
    available: bool,
    command: Option<String>,
    exit: Option<String>,
    duration: Option<zet_blocks::Duration>,
    command_provenance: zet_blocks::CommandProvenance,
    git_branch: zet_blocks::GitBranch,
}

/// Single-owner mission state for the native UI. `rusqlite::Connection` is
/// not `Sync`; the store is owned by the UI thread and never shared. All
/// reads are bounded and all writes go through the audited P3-B1 Store API.
#[derive(Default)]
struct MissionState {
    store: Option<zet_blocks::Store>,
    missions: Vec<zet_blocks::Mission>,
    selected_id: Option<i64>,
    links: Vec<MissionLinkView>,
    error: Option<String>,
    /// Rail mode: true shows Missions instead of Sessions/commands.
    mode: bool,
    /// Active native title editor. `Some` while the overlay owns the keyboard.
    input: Option<String>,
    input_error: Option<String>,
    status: Option<String>,
    scroll: usize,
    link_sel: usize,
    link_scroll: usize,
    saved_layout: Option<crate::window::layout::Layout>,
    layout_touched: bool,
}

impl MissionState {
    fn open_default() -> Self {
        let mut state = Self::default();
        match zet_blocks::Store::open_default_with_busy_timeout(std::time::Duration::from_millis(
            MISSION_DB_BUSY_TIMEOUT_MS,
        )) {
            Ok(store) => {
                state.store = Some(store);
                state.reload_missions();
            }
            Err(e) => state.error = Some(format!("{e}")),
        }
        state
    }

    fn reload_missions(&mut self) {
        let Some(store) = self.store.as_ref() else {
            self.error = Some("mission store unavailable".to_string());
            return;
        };
        match store.list_missions_bounded(MISSION_LIST_LIMIT) {
            Ok(missions) => {
                self.missions = missions;
                self.error = None;
                if let Some(id) = self.selected_id {
                    if !self.missions.iter().any(|m| m.id == id) {
                        self.selected_id = self.missions.first().map(|m| m.id);
                    }
                } else {
                    self.selected_id = self.missions.first().map(|m| m.id);
                }
                self.reload_links();
            }
            Err(e) => {
                self.missions.clear();
                self.selected_id = None;
                self.links.clear();
                self.error = Some(format!("{e}"));
            }
        }
    }

    fn select(&mut self, id: i64) {
        if self.selected_id == Some(id) {
            return;
        }
        self.selected_id = Some(id);
        self.link_sel = 0;
        self.link_scroll = 0;
        self.reload_links();
    }

    fn reload_links(&mut self) {
        self.links.clear();
        self.link_sel = 0;
        self.link_scroll = 0;
        let Some(id) = self.selected_id else {
            return;
        };
        let Some(store) = self.store.as_ref() else {
            return;
        };
        match store.mission_commands_bounded(id, MISSION_EVIDENCE_LIMIT) {
            Ok(links) => {
                self.links = links
                    .into_iter()
                    .map(|link| {
                        let block = store
                            .mission_command_block(link.block_id, &link.session)
                            .ok()
                            .flatten();
                        MissionLinkView {
                            block_id: link.block_id,
                            session: link.session,
                            provenance: link.provenance,
                            available: link.available,
                            command: block.as_ref().map(|b| b.command.clone()),
                            exit: block.as_ref().map(|b| b.exit_status.to_string()),
                            duration: block.as_ref().map(|b| b.duration),
                            command_provenance: block
                                .as_ref()
                                .map_or(zet_blocks::CommandProvenance::Unknown, |b| {
                                    b.command_provenance
                                }),
                            git_branch: block
                                .map_or(zet_blocks::GitBranch::Unknown, |b| b.git_branch),
                        }
                    })
                    .collect();
            }
            Err(e) => self.error = Some(format!("{e}")),
        }
    }

    fn begin_input(&mut self) {
        self.input = Some(String::new());
        self.input_error = None;
        self.status = None;
    }

    fn cancel_input(&mut self) {
        self.input = None;
        self.input_error = None;
    }

    fn create_from_input(&mut self) -> bool {
        let Some(raw) = self.input.clone() else {
            return false;
        };
        let title = zet_blocks::Store::sanitize_mission_text(&raw);
        if title.trim().is_empty() {
            self.input_error = Some("TITLE MUST NOT BE EMPTY".to_string());
            return false;
        }
        let Some(store) = self.store.as_ref() else {
            self.input_error = Some("MISSION STORE UNAVAILABLE".to_string());
            return false;
        };
        match store.create_mission(&title, "") {
            Ok(id) => {
                self.input = None;
                self.input_error = None;
                self.status = Some(format!("MISSION #{id} CREATED"));
                self.selected_id = Some(id);
                self.mode = true;
                self.reload_missions();
                true
            }
            Err(e) => {
                self.input_error = Some(format!("CREATE FAILED: {e}"));
                false
            }
        }
    }

    fn selected(&self) -> Option<&zet_blocks::Mission> {
        let id = self.selected_id?;
        self.missions.iter().find(|m| m.id == id)
    }
}

struct App {
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,
    tabs: Vec<Tab>,
    active: usize,
    shell_name: String,
    /// Spawn recipe for new tabs: same shell + hooks, fresh PTY.
    prog: String,
    hook: Option<String>,
    wake: Option<EventLoopProxy<()>>,
    mods: ModifiersState,
    key_repeat: bool,
    cols: usize,
    rows: usize,
    layout: crate::window::layout::Layout,
    focus: Focus,
    rail_sel: usize,
    chrome: panels::ChromeCache,
    inspector_sel: Option<usize>,
    /// Recorded block id backing the current command selection, scoped to
    /// the active session/store. Visual row indices remain in
    /// `inspector_sel`.
    inspector_sel_id: Option<i64>,
    /// Whether the Inspector is showing the cross-session observed work
    /// timeline instead of the active session's commands.
    inspector_view: panels::InspectorView,
    /// Bounded, sanitized output for the currently selected recorded
    /// command, if available.
    inspector_output: Option<String>,
    inspector_output_id: Option<i64>,
    inspector_output_truncated: bool,
    /// Selected Timeline event whose bounded output is expanded in the
    /// preview. Cleared whenever a different event becomes selected.
    inspector_expanded_id: Option<i64>,
    inspector_cache: panels::InspectorCache,
    agent_observations: zet_agent_observe::AgentObservationStore,
    agent_inspector_sel: Option<usize>,
    agent_inspector_sel_id: Option<u64>,
    agent_inspector_key: Option<zet_agent_observe::ObservationKey>,
    agent_list_offset: usize,
    agent_detail_expanded: bool,
    agent_detail_offset: usize,
    agent_evidence_open: bool,
    agent_evidence: Option<panels::AgentRecordedEvidence>,
    agent_evidence_offset: usize,
    evidence_refs: Vec<crate::evidence_refs::GroundedReference>,
    evidence_ref_baselines: Vec<Option<crate::evidence_refs::Fingerprint>>,
    evidence_ref_index: usize,
    evidence_ref_cwd: Option<std::path::PathBuf>,
    evidence_ref_root: Option<crate::evidence_refs::PinnedCwd>,
    evidence_ref_notice: Option<String>,
    #[cfg(test)]
    pub chrome_query_count: usize,
    #[cfg(test)]
    pub chrome_build_count: usize,
    env_spec: Option<String>,
    startup_spec: Option<String>,
    /// Commands that run without translation (PATH at startup +
    /// shell-reported aliases/functions). Unknown first words route
    /// to the model instead — no modes, no chords.
    known: zet_pty::KnownCommands,
    mouse_px: Option<(f64, f64)>,
    /// Mouse buttons currently held, in press order. Used for Ghostty motion
    /// button identity and `any_button_pressed`; ZET chrome clicks that are
    /// not delivered to the app never enter this set.
    #[cfg(feature = "ghostty-vt")]
    mouse_pressed: Vec<MouseButton>,
    #[cfg(all(test, feature = "ghostty-vt"))]
    test_cell_px: Option<(u32, u32)>,
    last_frame: std::time::Instant,
    needs_draw: bool,
    perf_t0: Option<std::time::Instant>,
    perf_input: Option<std::time::Instant>,
    perf_frames: u64,
    cmd_t0: Option<std::time::Instant>,
    perf_blocks: usize,
    /// A turn handed to us on the command line (`zet "fix the test"`).
    /// It waits for the shell's first prompt, then starts that turn.
    /// `None` (the plain `zet` case) changes nothing.
    pending_goal: Option<String>,
    /// Decorative signature identity, planned from genuinely free terminal
    /// rows and retired on interaction or conflicting output.
    welcome: welcome::WelcomeIdentity,
    /// Native mission rail / creation / evidence state (single-owner store).
    mission: MissionState,
    /// Set when the live terminal engine failed. The terminal area then shows
    /// this failure instead of another engine's pixels: ZET never presents a
    /// different engine under the selected engine's name.
    engine_error: Option<String>,
}

/// One approved agent step, serviced by the main loop: typed visibly into
/// the PTY (Ctrl+U, command, Enter) so hooks record it as a normal block,
/// then completed from the recorded block (output + exit code).
struct PendingExec {
    cmd: String,
    typed: bool,
    blocks_before: usize,
    started: std::time::Instant,
    watch: zet_gpu::exec_watch::StepWatch,
}

type ExecRes = (Option<i32>, String);
type AgentDone = (String, Vec<zet_agent::JournalEntry>);
/// Planner loop phase one: the Enter-time goal plus its drafted steps
/// (or the draft failure). Lives on the plan channel into poll_plan.
type PlanDraft = (String, Result<Vec<String>, String>);

/// Executor that runs agent steps in the visible shell: sends the command
/// to the window (main loop types it) and blocks for the recorded result.
/// Syntax-gated like NL answers: broken commands fail fast with exit 2
/// (bash's own syntax-error code) instead of stranding a continuation.
struct PtyExec {
    req: Sender<String>,
    res: Receiver<ExecRes>,
    shell: String,
}

impl zet_agent::Executor for PtyExec {
    fn check(&self, command: &str) -> Option<String> {
        if zet_pty::syntax_ok(&self.shell, command) {
            None
        } else {
            Some(format!("syntax error, not executed: {command}"))
        }
    }

    fn exec(&mut self, command: &str, _workdir: &std::path::Path) -> ExecRes {
        if self.req.send(command.to_string()).is_err() {
            return (None, "window gone".to_string());
        }
        self.res.recv().unwrap_or((None, "window gone".to_string()))
    }
}

/// Agent-mode approver: entering agent mode pre-consents T0-T2 (Ask);
/// T3 (ConfirmType) is never approved — the model sees a denial and adapts.
/// Every step is journaled; repos get pre-mutation checkpoints + undo.
struct AgentMode;

impl zet_agent::Approver for AgentMode {
    fn approve(&self, tier: zet_policy::Tier, _command: &str) -> bool {
        !matches!(tier, zet_policy::Tier::T3)
    }
}

/// Heartbeat for the NL-answer poll and missed-wake safety net. PTY
/// output and input wake the loop immediately (proxy + needs_draw);
/// idleness costs one cheap render per beat, not sixty per second.
const FRAME: std::time::Duration = std::time::Duration::from_millis(250);
/// Ghostty find continuation pacing. Not a performance claim: one bounded
/// turn (at most two feed/tick operations) per scheduled wake.
#[cfg(feature = "ghostty-vt")]
const GHOSTTY_SEARCH_TURN_INTERVAL: std::time::Duration = std::time::Duration::from_millis(16);
#[cfg(feature = "ghostty-vt")]
const GHOSTTY_SEARCH_TURN_BUDGET: usize = 2;
#[cfg(feature = "ghostty-vt")]
const GHOSTTY_SEARCH_STATUS_QUERY_CHARS: usize = 48;

#[cfg(feature = "ghostty-vt")]
fn add_ghostty_search_interval(now: std::time::Instant) -> std::time::Instant {
    now.checked_add(GHOSTTY_SEARCH_TURN_INTERVAL).unwrap_or(now)
}

#[cfg(feature = "ghostty-vt")]
fn ghostty_search_query_preview(query: &str) -> String {
    let mut out = String::new();
    let mut chars = 0usize;
    let mut truncated = false;
    for ch in query.chars() {
        if ch.is_control() {
            continue;
        }
        if chars >= GHOSTTY_SEARCH_STATUS_QUERY_CHARS {
            truncated = true;
            break;
        }
        out.push(ch);
        chars += 1;
    }
    if truncated {
        out.push_str("...");
    }
    out
}

#[cfg(feature = "ghostty-vt")]
fn ghostty_flatten_match_spans(
    matches: Vec<crate::ghostty::SearchMatchSpans>,
) -> Vec<zet_gpu::renderer::ViewportSearchSpan> {
    let mut out = Vec::new();
    for match_spans in matches {
        for span in match_spans.spans {
            out.push(zet_gpu::renderer::ViewportSearchSpan {
                row: span.row,
                start_col: span.start_col,
                end_col: span.end_col,
            });
        }
    }
    out
}

/// Single authoritative window title decision. Process death has precedence
/// over any prior shell-reported exit code.
pub fn window_title(
    shell_name: &str,
    dead: bool,
    agent_busy: bool,
    goal_mode: bool,
    tab_count: usize,
    active_index: usize,
    shell_state: &zet_pty::shell::ShellState,
) -> String {
    let mode = if agent_busy {
        " (agent…)"
    } else if goal_mode {
        " (agent)"
    } else {
        ""
    };
    let tabs = if tab_count > 1 {
        format!(" [{}/{}]", active_index + 1, tab_count)
    } else {
        String::new()
    };
    if dead {
        format!("ZET — {} (exited){mode}{tabs}", shell_name)
    } else if shell_state.completed() {
        if let Some(code) = shell_state.last_exit() {
            format!("ZET — {} (exit {code}){mode}{tabs}", shell_name)
        } else {
            format!("ZET — {}{mode}{tabs}", shell_name)
        }
    } else {
        format!("ZET — {}{mode}{tabs}", shell_name)
    }
}

/// Alias for the single authoritative window title decision.
pub fn title_for(
    shell_name: &str,
    dead: bool,
    agent_busy: bool,
    goal_mode: bool,
    tab_count: usize,
    active_index: usize,
    shell_state: &zet_pty::shell::ShellState,
) -> String {
    window_title(
        shell_name,
        dead,
        agent_busy,
        goal_mode,
        tab_count,
        active_index,
        shell_state,
    )
}

/// Alias for the single authoritative window title decision.
pub fn title_for_state(
    shell_name: &str,
    dead: bool,
    agent_busy: bool,
    goal_mode: bool,
    tab_count: usize,
    active_index: usize,
    shell_state: &zet_pty::shell::ShellState,
) -> String {
    window_title(
        shell_name,
        dead,
        agent_busy,
        goal_mode,
        tab_count,
        active_index,
        shell_state,
    )
}

/// Alias for the single authoritative window title decision.
pub fn current_title(
    shell_name: &str,
    dead: bool,
    agent_busy: bool,
    goal_mode: bool,
    tab_count: usize,
    active_index: usize,
    shell_state: &zet_pty::shell::ShellState,
) -> String {
    window_title(
        shell_name,
        dead,
        agent_busy,
        goal_mode,
        tab_count,
        active_index,
        shell_state,
    )
}

/// Alias for the single authoritative window title decision.
pub fn tab_title(
    shell_name: &str,
    dead: bool,
    agent_busy: bool,
    goal_mode: bool,
    tab_count: usize,
    active_index: usize,
    shell_state: &zet_pty::shell::ShellState,
) -> String {
    window_title(
        shell_name,
        dead,
        agent_busy,
        goal_mode,
        tab_count,
        active_index,
        shell_state,
    )
}

/// Alias for the single authoritative window title decision.
pub fn actual_title(
    shell_name: &str,
    dead: bool,
    agent_busy: bool,
    goal_mode: bool,
    tab_count: usize,
    active_index: usize,
    shell_state: &zet_pty::shell::ShellState,
) -> String {
    window_title(
        shell_name,
        dead,
        agent_busy,
        goal_mode,
        tab_count,
        active_index,
        shell_state,
    )
}

/// Alias for the single authoritative window title decision.
pub fn title_decision(
    shell_name: &str,
    dead: bool,
    agent_busy: bool,
    goal_mode: bool,
    tab_count: usize,
    active_index: usize,
    shell_state: &zet_pty::shell::ShellState,
) -> String {
    window_title(
        shell_name,
        dead,
        agent_busy,
        goal_mode,
        tab_count,
        active_index,
        shell_state,
    )
}

/// Alias for the single authoritative window title decision.
pub fn title(
    shell_name: &str,
    dead: bool,
    agent_busy: bool,
    goal_mode: bool,
    tab_count: usize,
    active_index: usize,
    shell_state: &zet_pty::shell::ShellState,
) -> String {
    window_title(
        shell_name,
        dead,
        agent_busy,
        goal_mode,
        tab_count,
        active_index,
        shell_state,
    )
}

/// Shell's current directory via /proc (unix). Best effort: "" when unknown.
fn shell_cwd(session: &Option<Session>) -> String {
    #[cfg(unix)]
    {
        if let Some(pid) = session.as_ref().and_then(|s| s.child_id()) {
            if let Ok(link) = std::fs::read_link(format!("/proc/{pid}/cwd")) {
                return link.to_string_lossy().into_owned();
            }
        }
    }
    String::new()
}

/// Emergency Ctrl+C classification for the agent-busy PTY input lock.
///
/// Only a pressed Ctrl+C without Shift/Alt/Super may reach the active encoder.
/// Ghostty requires both physical `KeyC` and logical `c`; an unidentified or
/// mismatched physical key never authorizes (it is not inferred from the
/// logical key). Keyboard layouts where the C key does not produce logical `c`
/// are therefore not recognized as emergency Ctrl+C in Ghostty mode.
fn is_busy_emergency_ctrl_c(
    ghostty_mode: bool,
    physical: &winit::keyboard::PhysicalKey,
    logical: &Key,
    pressed: bool,
    mods: &ModifiersState,
) -> bool {
    if !pressed || !mods.contains(ModifiersState::CONTROL) {
        return false;
    }
    if mods.intersects(ModifiersState::SHIFT | ModifiersState::ALT | ModifiersState::SUPER) {
        return false;
    }
    if !matches!(logical, Key::Character(s) if s.eq_ignore_ascii_case("c")) {
        return false;
    }
    if ghostty_mode {
        matches!(
            physical,
            winit::keyboard::PhysicalKey::Code(winit::keyboard::KeyCode::KeyC)
        )
    } else {
        true
    }
}

/// Encode one winit key event through the tab's engine.
///
/// In Ghostty mode the pinned key encoder is the sole authority: an encoder
/// failure yields no bytes and is never replaced by the legacy translator.
/// `zet-term` keeps the historical shared translator unchanged.
fn encode_pty_key(
    engine: &mut TerminalEngine,
    physical: &winit::keyboard::PhysicalKey,
    logical: &winit::keyboard::Key,
    text: Option<&str>,
    pressed: bool,
    repeat: bool,
    mods: &winit::keyboard::ModifiersState,
) -> Option<Vec<u8>> {
    #[cfg(feature = "ghostty-vt")]
    {
        if engine.is_ghostty() {
            return match engine.encode_key(logical, physical, text, pressed, repeat, mods) {
                Ok(crate::ghostty::KeyEncodeOutcome::Encoded(bytes)) => Some(bytes),
                Ok(crate::ghostty::KeyEncodeOutcome::NoOutput) => None,
                Err(e) => {
                    eprintln!("zet: ghostty key encode error: {e}");
                    None
                }
            };
        }
    }
    #[cfg(not(feature = "ghostty-vt"))]
    let _ = (engine, physical, repeat);
    translate(logical, text, pressed, mods)
}

/// Legacy `zet-term` path rewrites DEL to the PTY line discipline's erase
/// character. Ghostty mode sends Ghostty-encoded bytes unchanged, as required
/// by the single keyboard-encoding authority contract.
fn apply_erase_character(ghostty_mode: bool, mut bytes: Vec<u8>, erase: u8) -> Vec<u8> {
    if !ghostty_mode && bytes == [0x7f] {
        bytes = vec![erase];
    }
    bytes
}

/// Map winit mouse buttons to the pinned Ghostty enum. Unsupported host
/// buttons map to `Unknown`, which the Ghostty encoder fails closed on.
#[cfg(feature = "ghostty-vt")]
fn ghostty_mouse_button(button: MouseButton) -> crate::ghostty::MouseButton {
    use crate::ghostty::MouseButton as G;
    match button {
        MouseButton::Left => G::Left,
        MouseButton::Right => G::Right,
        MouseButton::Middle => G::Middle,
        MouseButton::Back | MouseButton::Forward | MouseButton::Other(_) => G::Unknown,
    }
}

/// Convert winit's wheel line count to the pinned Ghostty scroll delta.
///
/// Positive winit y means wheel-up into history while Ghostty's delta is
/// negative for up and positive for down. `saturating_neg` keeps extreme
/// floating-point deltas panic-free; the library clamps at both ends.
#[cfg(feature = "ghostty-vt")]
fn ghostty_scroll_delta(lines: isize) -> isize {
    lines.saturating_neg()
}

impl App {
    /// Stop only the PTY associated with a failed terminal-engine operation.
    /// Keep the tab itself present so its error surface remains visible and
    /// the rest of the application can continue running.
    fn stop_tab_engine_session(tab: &mut Tab, message: String, finalize_pending: bool) {
        tab.engine_error.get_or_insert(message);
        if let Some(session) = tab.session.as_mut() {
            session.shutdown();
        }
        tab.rx = None;
        if finalize_pending {
            if let Some(recorder) = tab.recorder.as_mut() {
                recorder.finalize_pending_as_unknown(&mut tab.term);
            }
        }
    }

    fn pump(&mut self) {
        // Every tab drains PTY bytes + records blocks (a background tab
        // with a full pipe would stall its shell otherwise). Title and
        // settle probe stay active-tab-only.
        let mut died_active = false;
        for i in 0..self.tabs.len() {
            if self.pump_tab(i) && i == self.active {
                died_active = true;
            }
        }
        if died_active {
            // Title decision is centralized below; process death has
            // precedence over any prior shell-reported exit code.
            self.retitle();
        }
        // Settle probe (ZET_PERF=1 only): Enter-to-block with a fully
        // drained channel. Parsed + recorded; pixels ≤1 frame behind
        // (the D chunk's proxy poke already requested the frame).
        if self.perf_t0.is_some() {
            if let Some(rec) = &self.tabs[self.active].recorder {
                if let Ok(blocks) = rec.blocks() {
                    if blocks.len() > self.perf_blocks {
                        self.perf_blocks = blocks.len();
                        if let Some(t0) = self.cmd_t0.take() {
                            eprintln!("perf: cmd_settle_ms={}", t0.elapsed().as_millis());
                        }
                    }
                }
            }
        }
        self.service_exec();
        self.poll_agent_done();
        self.poll_plan();
        self.poll_undo_done();
        self.poll_fix_offer();
        self.retitle();
        self.update_ghost();
    }

    /// Drain one tab's PTY + record its blocks. Returns true when its
    /// shell newly exited (caller titles only the active tab).
    fn pump_tab(&mut self, i: usize) -> bool {
        if self.tabs[i].finalized {
            return false;
        }
        let mut died = false;
        // Drain PTY bytes first (borrow ends), then feed the grid.
        let chunks: Vec<(Vec<u8>, std::time::Instant)> = match &self.tabs[i].rx {
            Some(rx) => std::iter::from_fn(|| rx.try_recv().ok()).collect(),
            None => Vec::new(),
        };
        #[cfg(feature = "ghostty-vt")]
        let had_chunks = !chunks.is_empty();
        // One engine consumes each chunk and owns the responses written back
        // to the PTY. In Ghostty mode `zet-term` is a passive observer for the
        // recorder and shell state; the engine discards its responses.
        let mut feed_error = None;
        #[cfg(test)]
        let test_feed_error_chunk = self.tabs[i].test_feed_error_chunk.take();
        {
            let tab = &mut self.tabs[i];
            #[cfg(test)]
            let mut chunk_index = 0usize;
            for (chunk, observed) in chunks {
                #[cfg(test)]
                let feed_result = if test_feed_error_chunk == Some(chunk_index) {
                    Err(crate::terminal_engine::EngineError::Runtime(
                        "injected non-overflow feed failure".to_string(),
                    ))
                } else {
                    tab.engine
                        .feed_with_observation(&chunk, &mut tab.term, Some(observed))
                };
                #[cfg(test)]
                {
                    chunk_index = chunk_index.saturating_add(1);
                }
                #[cfg(not(test))]
                let feed_result =
                    tab.engine
                        .feed_with_observation(&chunk, &mut tab.term, Some(observed));
                match feed_result {
                    Ok(responses) => {
                        if let Some(s) = &mut tab.session {
                            if let Err(e) =
                                submit_reply_batch(&responses, |bytes| s.write_all(bytes))
                            {
                                feed_error = Some(format!("terminal reply write failed: {e}"));
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        feed_error = Some(e.to_string());
                        break;
                    }
                }
            }
        }
        let feed_failed = feed_error.is_some();
        if let Some(err) = feed_error {
            Self::stop_tab_engine_session(&mut self.tabs[i], err, false);
        }
        if self.tabs[i].engine_error.is_none() {
            if let Some(s) = &mut self.tabs[i].session {
                if let Ok(Some(_)) = s.try_exit() {
                    died = true;
                }
            }
        }
        if died {
            self.tabs[i].dead = true;
        }
        let events = self.tabs[i].term.drain_events();
        for event in events {
            self.tabs[i].shell_state.observe(&event);
        }
        // Cwd owned before the recorder borrow; drains collected before
        // shared App state (known) is touched.
        let cwd = shell_cwd(&self.tabs[i].session);
        let session_id = self.tabs[i]
            .recorder
            .as_ref()
            .map(|rec| rec.session().to_string());
        let tab = &mut self.tabs[i];
        let (names, failed, recorded, failed_persists) = match &mut tab.recorder {
            Some(rec) => {
                rec.pump(&mut tab.term, &cwd);
                if feed_failed {
                    rec.finalize_pending_as_unknown(&mut tab.term);
                }
                (
                    rec.drain_cmd_names(),
                    rec.drain_failed(),
                    rec.drain_recorded(),
                    // Consumption, not the recorder's lifetime total: a
                    // failure must be counted exactly once across pumps.
                    rec.drain_persistence_failures(),
                )
            }
            None => (Vec::new(), None, Vec::new(), 0),
        };
        // Frames come from the authoritative engine only. A failed update
        // clears the frame so stale pixels are never presented; there is no
        // legacy fallback.
        if self.engine_error.is_none() && self.tabs[i].engine_error.is_none() {
            let capture_extraction = self.perf_t0.is_some() && self.tabs[i].engine.is_ghostty();
            let (frame_result, extraction_elapsed_us) = {
                let tab = &mut self.tabs[i];
                let extraction_start =
                    perf_stage::enabled_timestamp(capture_extraction, std::time::Instant::now);
                #[cfg(test)]
                let frame_result = if tab.test_frame_error {
                    Err(crate::terminal_engine::EngineError::Runtime(
                        "injected frame extraction failure".to_string(),
                    ))
                } else {
                    tab.engine.frame_rich_snapshot_with_background()
                };
                #[cfg(not(test))]
                let frame_result = tab.engine.frame_rich_snapshot_with_background();
                let elapsed_us = extraction_start.map(|started| started.elapsed().as_micros());
                (frame_result, elapsed_us)
            };
            let extraction_record = extraction_elapsed_us.map(|elapsed_us| {
                let outcome = match &frame_result {
                    Ok(Some(_)) => perf_stage::ExtractionOutcome::Ok,
                    Ok(None) => perf_stage::ExtractionOutcome::MissingFrame,
                    Err(_) => perf_stage::ExtractionOutcome::EngineError,
                };
                (elapsed_us, outcome)
            });
            let (frame, background, cursor_shape, frame_error) = match frame_result {
                Ok(Some((frame, background, cursor_shape))) => {
                    (Some(frame), Some(background), Some(cursor_shape), None)
                }
                Ok(None) => (None, None, None, None),
                Err(e) => (None, None, None, Some(e.to_string())),
            };
            if let Some((elapsed_us, outcome)) = extraction_record {
                eprintln!(
                    "{}",
                    perf_stage::format_extraction_record(i, "ghostty", outcome, elapsed_us)
                );
            }
            #[cfg(feature = "ghostty-vt")]
            {
                self.tabs[i].ghostty_frame = frame;
                self.tabs[i].ghostty_background = background;
                self.tabs[i].ghostty_cursor_shape =
                    cursor_shape.unwrap_or(zet_gpu::renderer::GhosttyCursorShape::Block);
            }
            #[cfg(not(feature = "ghostty-vt"))]
            let _ = (frame, background, cursor_shape);
            if let Some(err) = frame_error {
                Self::stop_tab_engine_session(&mut self.tabs[i], err, true);
            }
        }
        self.agent_observations
            .record_persistence_failures(failed_persists);
        if let Some(session) = session_id {
            if let Ok(session) = zet_agent_observe::SessionRef::new(session) {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                if let Some(store) = self.tabs[i].recorder.as_ref().map(|r| r.store()) {
                    for block_id in recorded {
                        self.agent_observations.observe_recorded_command(
                            store,
                            session.clone(),
                            block_id,
                            now_ms,
                        );
                    }
                }
            }
        }
        // Forward recorder loss even when no events were drained.
        if let Some(rec) = self.tabs[i].recorder.as_ref() {
            if let Some(session) = self.tabs[i]
                .recorder
                .as_ref()
                .map(|r| r.session().to_string())
            {
                if let Ok(session) = zet_agent_observe::SessionRef::new(session) {
                    self.agent_observations
                        .record_recorder_dropped(session, rec.recorded_dropped());
                }
            }
        }
        // Shell-reported aliases/functions feed the router.
        self.known.insert_names(names);
        // Failures become did-you-mean offers (preview only).
        if let Some((cmd, cwd, output, exit)) = failed {
            let fix = match cwd {
                zet_blocks::Cwd::ProcessAtPump(path) => {
                    zet_pty::suggest_fix(&cmd, &path, &output, exit, &self.known)
                }
                // Command-name corrections do not consult the filesystem.
                _ if exit == 127 => zet_pty::suggest_fix(&cmd, "", &output, exit, &self.known),
                _ => None,
            };
            if fix.is_some() {
                self.tabs[i].pending_fix = fix;
            }
        }
        // Alt switch swaps the visible grid: any selection addresses
        // stale rows, so drop it (both directions). An unknown query result
        // leaves the previous authoritative state untouched.
        let alt = {
            let tab = &self.tabs[i];
            tab.engine.alt_active(&tab.term)
        };
        #[cfg(feature = "ghostty-vt")]
        let mut alt_changed = false;
        match alt {
            Ok(alt) => {
                if alt != self.tabs[i].was_alt {
                    self.tabs[i].selection = None;
                    self.tabs[i].selecting = false;
                    #[cfg(feature = "ghostty-vt")]
                    if self.tabs[i].engine.is_ghostty() {
                        let result = self.tabs[i].engine.clear_selection();
                        if let Err(e) = result {
                            eprintln!("zet: ghostty selection clear failed: {e}");
                        }
                    }
                    self.tabs[i].was_alt = alt;
                    #[cfg(feature = "ghostty-vt")]
                    {
                        alt_changed = true;
                    }
                }
            }
            Err(e) => eprintln!("zet: ghostty alternate-screen query failed: {e}"),
        }
        #[cfg(feature = "ghostty-vt")]
        if had_chunks
            || alt_changed
            || self.engine_error.is_some()
            || self.tabs[i].engine_error.is_some()
        {
            self.ghostty_search_terminal_mutated(i);
        }
        died
    }

    /// Type one pending agent step visibly, then complete it from the
    /// recorded block. Single-lane: the agent waits, input is locked, so
    /// the newest block past `blocks_before` is our step's.
    fn service_exec(&mut self) {
        for i in 0..self.tabs.len() {
            self.service_exec_at(i);
        }
    }

    fn service_exec_at(&mut self, i: usize) {
        if self.tabs[i].exec_pending.is_none() {
            if let Some(rx) = &self.tabs[i].exec_req_rx {
                if let Ok(cmd) = rx.try_recv() {
                    let before = self.tabs[i]
                        .recorder
                        .as_ref()
                        .and_then(|r| r.blocks().ok())
                        .map(|b| b.len())
                        .unwrap_or(0);
                    self.tabs[i].exec_pending = Some(PendingExec {
                        cmd,
                        typed: false,
                        blocks_before: before,
                        started: std::time::Instant::now(),
                        watch: zet_gpu::exec_watch::StepWatch::new(
                            std::time::Duration::from_secs(120),
                            std::time::Duration::from_secs(10),
                        ),
                    });
                }
            }
        }
        let res: Option<ExecRes> = {
            let tab = &mut self.tabs[i];
            let Some(st) = &mut tab.exec_pending else {
                return;
            };
            if !st.typed {
                if let Some(s) = &mut tab.session {
                    let _ = s.write_all(&[0x15]);
                    let _ = s.write_all(st.cmd.as_bytes());
                    let _ = s.write_all(b"\r");
                }
                st.typed = true;
                // Agent-typed steps record blocks too: void any human stamp
                // so their settle never prints against it.
                self.cmd_t0 = None;
                return;
            }
            if tab.dead {
                Some((None, "shell exited".to_string()))
            } else if tab.recorder.is_none() {
                Some((None, "block recorder unavailable".to_string()))
            } else {
                let blocks = tab
                    .recorder
                    .as_ref()
                    .and_then(|r| r.blocks().ok())
                    .unwrap_or_default();
                let settled = blocks.len() > st.blocks_before;
                let elapsed = st.started.elapsed();
                match st.watch.poll(elapsed, settled) {
                    zet_gpu::exec_watch::StepPoll::Settle => blocks.last().map(|b| {
                        (
                            b.exit_status.code(),
                            format!("{}\n[exit {}]", b.output, b.exit_status),
                        )
                    }),
                    zet_gpu::exec_watch::StepPoll::Wait => None,
                    zet_gpu::exec_watch::StepPoll::Interrupt => {
                        // Stuck on stdin (pager, bat-on-stdin alias): ^C
                        // reclaims the prompt; the 130 block usually
                        // settles inside grace and completes normally.
                        if let Some(s) = &mut tab.session {
                            let _ = s.write_all(&[0x03]);
                        }
                        None
                    }
                    zet_gpu::exec_watch::StepPoll::Abandon => Some((
                        None,
                        "step produced no result after 120s; sent Ctrl+C and \
                         the prompt never returned"
                            .to_string(),
                    )),
                }
            }
        };
        if let Some(res) = res {
            if let Some(tx) = &self.tabs[i].exec_res_tx {
                let _ = tx.send(res);
            }
            self.tabs[i].exec_pending = None;
        }
    }

    /// Collect a finished F12 undo: sticky notice on the current line.
    /// A dead worker (panicked thread) clears the channel with a failure
    /// notice instead of locking F12 forever.
    fn poll_undo_done(&mut self) {
        for i in 0..self.tabs.len() {
            self.poll_undo_done_at(i);
        }
    }

    fn poll_undo_done_at(&mut self, i: usize) {
        let Some(rx) = &self.tabs[i].undo_rx else {
            return;
        };
        match rx.try_recv() {
            Err(std::sync::mpsc::TryRecvError::Empty) => (),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.tabs[i].undo_rx = None;
                let input = self.text_at(i).unwrap_or_default();
                self.tabs[i]
                    .ghost
                    .notify(input, "(undo failed: worker gone)".to_string());
            }
            Ok(res) => {
                self.tabs[i].undo_rx = None;
                let input = self.text_at(i).unwrap_or_default();
                match res {
                    Ok(()) => self.tabs[i].ghost.notify(input, "(undone)".to_string()),
                    Err(e) => self.tabs[i]
                        .ghost
                        .notify(input, format!("(undo failed: {e})")),
                }
            }
        }
    }

    /// Refresh the visible ghost suffix from current input. History only
    /// (sync, sub-ms); the model runs solely on NL Enter, in a thread.
    fn update_ghost(&mut self) {
        // NL answer landed: swap the NL line for the command (the preview).
        if let Some(rx) = &self.tabs[self.active].nl_rx {
            match rx.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.tabs[self.active].ghost.waiting();
                    return;
                }
                // Dead worker: drop back to history instead of "…" forever.
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.tabs[self.active].nl_rx = None;
                    self.tabs[self.active].nl_wake = false;
                }
                // Model failures notice LOUD (rate limits, net, auth) —
                // never dissolve into `(no command)` again.
                Ok(Err(e)) => {
                    self.tabs[self.active].nl_rx = None;
                    self.tabs[self.active].nl_wake = false;
                    if let Some(input) = self.current_text() {
                        let short: String = e.chars().take(100).collect();
                        self.tabs[self.active]
                            .ghost
                            .notify(input, format!("(model error: {short})"));
                    }
                }
                Ok(Ok(answer)) => {
                    self.tabs[self.active].nl_rx = None;
                    if let Some(cmd) = answer {
                        // Conversation, not a command: answer it on the
                        // prompt line instead of swapping. `hello` gets a
                        // reply, not an exit 127.
                        if let Some(chat) = zet_suggest::chat_reply(&cmd) {
                            if let Some(input) = self.current_text() {
                                self.tabs[self.active]
                                    .ghost
                                    .notify(input, format!("agent: {chat}"));
                            }
                        // Never strand the shell in a continuation prompt:
                        // syntactically broken replies notice instead of swap.
                        } else if zet_pty::syntax_ok(&self.shell_name, &cmd) {
                            self.accept_line(&cmd);
                            // Wake-word orders (`zet update linux`) run:
                            // explicit instruction, T3 never auto-passes.
                            if self.tabs[self.active].nl_wake
                                && zet_policy::classify(&cmd) != zet_policy::Tier::T3
                            {
                                if let Some(s) = &mut self.tabs[self.active].session {
                                    let _ = s.write_all(b"\r");
                                }
                            } else if self.tabs[self.active].nl_wake {
                                self.tabs[self.active].ghost.notify(
                                    cmd.clone(),
                                    "(review: critical command — Enter to run)".to_string(),
                                );
                            }
                        } else if let Some(input) = self.current_text() {
                            let short: String = cmd.chars().take(60).collect();
                            self.tabs[self.active]
                                .ghost
                                .notify(input, format!("(invalid: {short})"));
                        }
                    } else if let Some(input) = self.current_text() {
                        self.tabs[self.active]
                            .ghost
                            .notify(input, "(no command)".to_string());
                    }
                    self.tabs[self.active].nl_wake = false;
                    self.retitle();
                }
            }
        }
        let input = self.prompt_input();
        self.tabs[self.active].ghost.update(input);
    }

    /// Recompute matches for the search query, jump to the first hit,
    /// and show the count on the prompt line.
    fn research(&mut self) {
        let active = self.active;
        // Ghostty find uses its own per-tab scheduler and renderer overlay;
        // never search or reveal the passive observer grid.
        if self.tabs[active].engine.is_ghostty() {
            return;
        }
        let query = self.tabs[active].search.query.clone();
        let matches = self.tabs[active].term.search_matches(&query);
        let input = self.text_at(active).unwrap_or_default();
        let tab = &mut self.tabs[active];
        tab.search.matches = matches;
        tab.search.current = 0;
        if let Some(&(r, _, _)) = tab.search.matches.first() {
            tab.term.reveal_row(r);
        }
        let msg = if tab.search.query.is_empty() {
            "search: (type to find)".to_string()
        } else if tab.search.matches.is_empty() {
            format!("search: {} (no match)", tab.search.query)
        } else {
            format!(
                "search: {} (1/{})",
                tab.search.query,
                tab.search.matches.len()
            )
        };
        tab.ghost.notify(input, msg);
        self.needs_draw = true;
    }

    /// Step the current hit (dir = +1 next, -1 previous), wrapping.
    fn search_step(&mut self, dir: isize) {
        let active = self.active;
        #[cfg(feature = "ghostty-vt")]
        if self.tabs[active].engine.is_ghostty() {
            self.ghostty_search_navigate(dir, std::time::Instant::now());
            self.needs_draw = true;
            return;
        }
        let n = self.tabs[active].search.matches.len();
        if n == 0 {
            return;
        }
        let input = self.text_at(active).unwrap_or_default();
        let tab = &mut self.tabs[active];
        tab.search.current = (tab.search.current as isize + dir).rem_euclid(n as isize) as usize;
        let (r, _, _) = tab.search.matches[tab.search.current];
        tab.term.reveal_row(r);
        let msg = format!(
            "search: {} ({}/{})",
            tab.search.query,
            tab.search.current + 1,
            n
        );
        tab.ghost.notify(input, msg);
        self.needs_draw = true;
    }

    /// Leave search mode (view stays where it landed).
    fn search_exit(&mut self) {
        #[cfg(feature = "ghostty-vt")]
        if self.tabs[self.active].engine.is_ghostty() {
            self.ghostty_search_exit();
            self.needs_draw = true;
            return;
        }
        self.tabs[self.active].search.on = false;
        self.tabs[self.active].ghost.reset();
        self.needs_draw = true;
    }

    /// Search-hit highlights for the active terminal surface, if any.
    /// `zet-term` keeps its historical observer-backed overlay; Ghostty
    /// highlights are owned viewport-relative spans rendered separately.
    fn search_highlights(&self) -> Option<SearchHighlights> {
        let tab = self.tabs.get(self.active)?;
        if tab.engine.is_ghostty() || !tab.search.on {
            return None;
        }
        Some((tab.search.matches.clone(), tab.search.current))
    }

    /// Offer a pending did-you-mean fix once the prompt is fresh.
    /// Called every frame: waits for the empty line, then previews.
    fn poll_fix_offer(&mut self) {
        if self.tabs[self.active].pending_fix.is_some()
            && self.current_text().is_some_and(|t| t.is_empty())
        {
            if let Some(fix) = self.tabs[self.active].pending_fix.take() {
                self.tabs[self.active].ghost.preview(fix);
            }
        }
    }

    /// Enter Ghostty-native find with an empty query. Does not touch the
    /// observer grid or the ghost suggestion notice.
    #[cfg(feature = "ghostty-vt")]
    fn ghostty_search_enter(&mut self) {
        let active = self.active;
        self.tabs[active].search.on = true;
        self.tabs[active].search.matches.clear();
        self.tabs[active].search.current = 0;
        self.ghostty_search_apply_query(String::new(), std::time::Instant::now());
    }

    /// Accept or reject one proposed query edit. Oversized UTF-8 is rejected
    /// before mutating the accepted query or calling into Ghostty; a changed
    /// query invalidates prior progress/overlays before the fallible setter.
    #[cfg(feature = "ghostty-vt")]
    fn ghostty_search_apply_query(&mut self, proposed: String, now: std::time::Instant) -> bool {
        let active = self.active;
        if !self.tabs[active].engine.is_ghostty() {
            return false;
        }
        if proposed.len() > crate::ghostty::MAX_SEARCH_NEEDLE_BYTES {
            let ui = &mut self.tabs[active].search.ghostty;
            ui.overlay = None;
            ui.overlay_dims = None;
            ui.progress = None;
            ui.next_turn = None;
            ui.first_select_pending = false;
            ui.notice = Some(GhosttySearchNotice::QueryTooLong);
            self.needs_draw = true;
            return false;
        }
        {
            let tab = &mut self.tabs[active];
            tab.search.query = proposed.clone();
            tab.search.matches.clear();
            tab.search.current = 0;
            tab.search.ghostty = GhosttySearchState {
                first_select_pending: !proposed.is_empty(),
                ..GhosttySearchState::default()
            };
        }
        let result = {
            let tab = &mut self.tabs[active];
            tab.engine.search_set_needle(&proposed)
        };
        let ok = result.is_ok();
        match result {
            Ok(()) if !proposed.is_empty() => {
                self.tabs[active].search.ghostty.next_turn = Some(add_ghostty_search_interval(now));
            }
            Ok(()) => {}
            Err(e) => self.ghostty_search_fail_active(&e),
        }
        self.needs_draw = true;
        ok
    }

    /// Leave Ghostty find; cached overlays and scheduled work are cancelled.
    #[cfg(feature = "ghostty-vt")]
    fn ghostty_search_exit(&mut self) {
        let active = self.active;
        let tab = &mut self.tabs[active];
        tab.search.on = false;
        tab.search.matches.clear();
        tab.search.current = 0;
        tab.search.ghostty = GhosttySearchState::default();
        self.needs_draw = true;
    }

    /// Fail closed: discard spans/progress, cancel the schedule, and show only
    /// a content-free notice that cannot leak query or terminal text.
    #[cfg(feature = "ghostty-vt")]
    fn ghostty_search_fail_active(&mut self, error: &dyn std::fmt::Display) {
        eprintln!("zet: ghostty search failed: {error}");
        let active = self.active;
        let ui = &mut self.tabs[active].search.ghostty;
        ui.overlay = None;
        ui.overlay_dims = None;
        ui.progress = None;
        ui.next_turn = None;
        ui.first_select_pending = false;
        ui.notice = Some(GhosttySearchNotice::Failed);
        self.needs_draw = true;
    }

    /// Render-independent status text for the active Ghostty find session.
    /// Fresh complete zero is the only state that says "no match"; errors
    /// are content-free and never include the query or terminal content.
    #[cfg(feature = "ghostty-vt")]
    fn ghostty_search_status_text(&self) -> Option<String> {
        let tab = self.tabs.get(self.active)?;
        if !tab.engine.is_ghostty() || !tab.search.on {
            return None;
        }
        let query = &tab.search.query;
        let ui = &tab.search.ghostty;
        if tab.engine_error.is_some() {
            return Some("search: failed".to_string());
        }
        if let Some(notice) = ui.notice {
            return Some(match notice {
                GhosttySearchNotice::Failed => "search: failed".to_string(),
                GhosttySearchNotice::QueryTooLong => "search: query too long".to_string(),
            });
        }
        if query.is_empty() {
            return Some("search: (type to find)".to_string());
        }
        let preview = ghostty_search_query_preview(query);
        match ui.progress {
            Some(progress)
                if !progress.stale && progress.status == crate::ghostty::SearchStatus::Complete =>
            {
                if progress.total_matches == 0 {
                    Some(format!("search: {preview} (no match)"))
                } else if let Some(index) = progress.selected_index {
                    Some(format!(
                        "search: {preview} ({}/{})",
                        index + 1,
                        progress.total_matches
                    ))
                } else {
                    Some(format!(
                        "search: {preview} ({} matches)",
                        progress.total_matches
                    ))
                }
            }
            _ => Some(format!("search: {preview} (searching)")),
        }
    }

    /// Deadline for the active Ghostty find continuation; `None` when no
    /// eligible active search needs scheduled work.
    #[cfg(feature = "ghostty-vt")]
    fn ghostty_search_deadline(&self) -> Option<std::time::Instant> {
        let tab = self.tabs.get(self.active)?;
        if !tab.engine.is_ghostty()
            || !tab.search.on
            || tab.search.query.is_empty()
            || tab.search.ghostty.notice.is_some()
            || self.engine_error.is_some()
            || tab.engine_error.is_some()
        {
            return None;
        }
        tab.search.ghostty.next_turn
    }

    /// Return the owned overlay only when it is fresh, complete, error-free,
    /// and matches both the passed viewport and the authoritative frame.
    /// Any mismatch discards cached spans rather than presenting stale data.
    #[cfg(feature = "ghostty-vt")]
    fn ghostty_search_render_overlay(
        &mut self,
        vp: zet_gpu::renderer::Viewport,
    ) -> Option<zet_gpu::renderer::ViewportSearchOverlay> {
        let active = self.active;
        if self.engine_error.is_some() || self.tabs[active].engine_error.is_some() {
            self.clear_ghostty_search_overlay(active);
            self.tabs[active].search.ghostty.next_turn = None;
            return None;
        }
        if !self.tabs[active].engine.is_ghostty()
            || !self.tabs[active].search.on
            || self.tabs[active].search.query.is_empty()
            || self.tabs[active].search.ghostty.notice.is_some()
        {
            return None;
        }
        let Ok(cols) = u16::try_from(vp.cols) else {
            self.clear_ghostty_search_overlay(active);
            return None;
        };
        let Ok(rows) = u16::try_from(vp.rows) else {
            self.clear_ghostty_search_overlay(active);
            return None;
        };
        let (dims_ok, progress_ok) = {
            let tab = &self.tabs[active];
            let dims_ok = tab.search.ghostty.overlay_dims == Some((cols, rows))
                && tab.ghostty_frame.as_ref().is_some_and(|frame| {
                    frame.cols == vp.cols as usize && frame.rows == vp.rows as usize
                });
            let progress_ok = tab.search.ghostty.progress.is_some_and(|progress| {
                !progress.stale && progress.status == crate::ghostty::SearchStatus::Complete
            });
            (dims_ok, progress_ok)
        };
        if !dims_ok || !progress_ok {
            self.clear_ghostty_search_overlay(active);
            if progress_ok {
                // A fresh stale-overlay mismatch gets a paced refresh rather
                // than leaving a completed query permanently unhighlighted.
                let ui = &mut self.tabs[active].search.ghostty;
                ui.progress = None;
                ui.next_turn = Some(add_ghostty_search_interval(std::time::Instant::now()));
                self.needs_draw = true;
            }
            return None;
        }
        self.tabs[active].search.ghostty.overlay.clone()
    }

    /// Fetch owned clipped viewport spans for the active Ghostty search.
    /// Stale snapshots or a frame/layout dimension mismatch discard overlays.
    #[cfg(feature = "ghostty-vt")]
    fn extract_ghostty_search_overlay(
        &mut self,
        index: usize,
    ) -> Result<bool, crate::ghostty::GhosttyError> {
        let vp = self.frame_layout().term;
        let frame_dims = self.tabs[index]
            .ghostty_frame
            .as_ref()
            .map(|frame| (frame.cols, frame.rows));
        let Ok(cols) = u16::try_from(vp.cols) else {
            self.clear_ghostty_search_overlay(index);
            return Ok(false);
        };
        let Ok(rows) = u16::try_from(vp.rows) else {
            self.clear_ghostty_search_overlay(index);
            return Ok(false);
        };
        if cols == 0 || rows == 0 || frame_dims != Some((vp.cols as usize, vp.rows as usize)) {
            self.clear_ghostty_search_overlay(index);
            return Ok(false);
        }
        let viewport = {
            let tab = &mut self.tabs[index];
            tab.engine.search_viewport_spans(cols, rows)?
        };
        let selected = {
            let tab = &mut self.tabs[index];
            tab.engine.search_selected_span(cols, rows)?
        };
        match (viewport, selected) {
            (
                crate::ghostty::SearchSnapshot::Fresh(matches),
                crate::ghostty::SearchSnapshot::Fresh(selected),
            ) => {
                let overlay = zet_gpu::renderer::ViewportSearchOverlay {
                    matches: ghostty_flatten_match_spans(matches),
                    selected: selected
                        .map(|spans| ghostty_flatten_match_spans(vec![spans]))
                        .unwrap_or_default(),
                };
                let ui = &mut self.tabs[index].search.ghostty;
                ui.overlay = Some(overlay);
                ui.overlay_dims = Some((cols, rows));
                Ok(true)
            }
            _ => {
                self.clear_ghostty_search_overlay(index);
                Ok(false)
            }
        }
    }

    #[cfg(feature = "ghostty-vt")]
    fn clear_ghostty_search_overlay(&mut self, index: usize) {
        let ui = &mut self.tabs[index].search.ghostty;
        ui.overlay = None;
        ui.overlay_dims = None;
    }

    /// Advance the active Ghostty find by at most one bounded turn. Only the
    /// active open nonempty search can be scheduled; each turn performs at
    /// most two feed/tick operations and continuation is paced at 16 ms.
    #[cfg(feature = "ghostty-vt")]
    fn service_ghostty_search_at(&mut self, now: std::time::Instant) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        if !tab.engine.is_ghostty() {
            return;
        }
        if self.engine_error.is_some() || self.tabs[self.active].engine_error.is_some() {
            self.clear_ghostty_search_overlay(self.active);
            self.tabs[self.active].search.ghostty.next_turn = None;
            return;
        }
        let eligible =
            tab.search.on && !tab.search.query.is_empty() && tab.search.ghostty.notice.is_none();
        if !eligible {
            self.tabs[self.active].search.ghostty.next_turn = None;
            return;
        }
        let Some(deadline) = self.tabs[self.active].search.ghostty.next_turn else {
            return;
        };
        if now < deadline {
            return;
        }
        let active = self.active;
        self.tabs[active].search.ghostty.next_turn = None;
        let budget = if self.tabs[active].search.ghostty.first_select_pending {
            1
        } else {
            GHOSTTY_SEARCH_TURN_BUDGET
        };
        let result = {
            let tab = &mut self.tabs[active];
            tab.engine.search_step(budget)
        };
        let mut progress = match result {
            Ok(Some(progress)) => progress,
            Ok(None) => return,
            Err(e) => {
                self.ghostty_search_fail_active(&e);
                return;
            }
        };
        self.needs_draw = true;
        if progress.stale {
            self.clear_ghostty_search_overlay(active);
            self.tabs[active].search.ghostty.progress = Some(progress);
            self.tabs[active].search.ghostty.next_turn = Some(add_ghostty_search_interval(now));
            return;
        }
        if progress.status != crate::ghostty::SearchStatus::Complete {
            self.clear_ghostty_search_overlay(active);
            self.tabs[active].search.ghostty.progress = Some(progress);
            self.tabs[active].search.ghostty.next_turn = Some(add_ghostty_search_interval(now));
            return;
        }
        self.tabs[active].search.ghostty.progress = Some(progress);

        let select_first = self.tabs[active].search.ghostty.first_select_pending;
        if select_first {
            self.tabs[active].search.ghostty.first_select_pending = false;
            if progress.total_matches > 0 {
                let selected = {
                    let tab = &mut self.tabs[active];
                    tab.engine.search_select_next()
                };
                match selected {
                    Ok(selected_index) => {
                        let refreshed = {
                            let tab = &mut self.tabs[active];
                            tab.engine.search_progress()
                        };
                        match refreshed {
                            Ok(Some(mut refreshed)) => {
                                if refreshed.selected_index.is_none() {
                                    refreshed.selected_index = selected_index;
                                }
                                progress = refreshed;
                            }
                            Ok(None) => {
                                self.ghostty_search_fail_active(&"missing search progress");
                                return;
                            }
                            Err(e) => {
                                self.ghostty_search_fail_active(&e);
                                return;
                            }
                        }
                        if progress.stale {
                            self.clear_ghostty_search_overlay(active);
                            self.tabs[active].search.ghostty.progress = Some(progress);
                            self.tabs[active].search.ghostty.next_turn =
                                Some(add_ghostty_search_interval(now));
                            return;
                        }
                        if progress.status != crate::ghostty::SearchStatus::Complete {
                            self.clear_ghostty_search_overlay(active);
                            self.tabs[active].search.ghostty.progress = Some(progress);
                            self.tabs[active].search.ghostty.next_turn =
                                Some(add_ghostty_search_interval(now));
                            return;
                        }
                        self.tabs[active].search.ghostty.progress = Some(progress);
                    }
                    Err(e) => {
                        self.ghostty_search_fail_active(&e);
                        return;
                    }
                }
                self.refresh_active_ghostty_frame();
                if self.engine_error.is_some() || self.tabs[active].engine_error.is_some() {
                    self.ghostty_search_fail_active(&"frame refresh failed");
                    return;
                }
            }
        }

        match self.extract_ghostty_search_overlay(active) {
            Ok(true) => {
                self.tabs[active].search.ghostty.next_turn = None;
            }
            Ok(false) => {
                self.tabs[active].search.ghostty.progress = None;
                self.tabs[active].search.ghostty.next_turn = Some(add_ghostty_search_interval(now));
            }
            Err(e) => self.ghostty_search_fail_active(&e),
        }
    }

    #[cfg(feature = "ghostty-vt")]
    fn ghostty_search_active_tab_changed(&mut self) {
        // Background tabs cannot be scheduled; active find state refreshes on
        // reactivation or after a close switches focus.
        for index in 0..self.tabs.len() {
            if self.tabs[index].engine.is_ghostty() {
                self.ghostty_search_terminal_mutated(index);
            }
        }
        self.needs_draw = true;
    }

    /// Mutating terminal operations (output, resize, scroll, screen change)
    /// invalidate cached overlays; only the active eligible search reschedules.
    #[cfg(feature = "ghostty-vt")]
    fn ghostty_search_terminal_mutated(&mut self, index: usize) {
        if index >= self.tabs.len() || !self.tabs[index].engine.is_ghostty() {
            return;
        }
        let active = self.active;
        let now = std::time::Instant::now();
        let tab = &mut self.tabs[index];
        if !tab.search.on {
            let ui = &mut tab.search.ghostty;
            ui.overlay = None;
            ui.overlay_dims = None;
            ui.progress = None;
            ui.next_turn = None;
            return;
        }
        let ui = &mut tab.search.ghostty;
        ui.overlay = None;
        ui.overlay_dims = None;
        ui.progress = None;
        if index == active
            && !tab.search.query.is_empty()
            && ui.notice.is_none()
            && self.engine_error.is_none()
            && tab.engine_error.is_none()
        {
            ui.next_turn = Some(add_ghostty_search_interval(now));
        } else {
            ui.next_turn = None;
        }
    }

    /// Navigate the current Ghostty search result. Only a fresh complete search
    /// may navigate; stale/incomplete/error states fail closed or wait.
    #[cfg(feature = "ghostty-vt")]
    fn ghostty_search_navigate(&mut self, dir: isize, now: std::time::Instant) {
        let active = self.active;
        let ready = {
            let tab = &self.tabs[active];
            if !tab.engine.is_ghostty()
                || !tab.search.on
                || tab.search.query.is_empty()
                || tab.search.ghostty.notice.is_some()
                || tab.engine_error.is_some()
                || self.engine_error.is_some()
            {
                false
            } else {
                tab.search.ghostty.progress.is_some_and(|progress| {
                    !progress.stale
                        && progress.status == crate::ghostty::SearchStatus::Complete
                        && progress.total_matches > 0
                })
            }
        };
        if !ready {
            return;
        }
        let result = {
            let tab = &mut self.tabs[active];
            if dir >= 0 {
                tab.engine.search_select_next()
            } else {
                tab.engine.search_select_prev()
            }
        };
        match result {
            Ok(selected_index) => {
                let refreshed = {
                    let tab = &mut self.tabs[active];
                    tab.engine.search_progress()
                };
                let mut progress = match refreshed {
                    Ok(Some(progress)) => progress,
                    Ok(None) => {
                        self.ghostty_search_fail_active(&"missing search progress");
                        return;
                    }
                    Err(e) => {
                        self.ghostty_search_fail_active(&e);
                        return;
                    }
                };
                if progress.selected_index.is_none() {
                    progress.selected_index = selected_index;
                }
                self.needs_draw = true;
                if progress.stale || progress.status != crate::ghostty::SearchStatus::Complete {
                    self.clear_ghostty_search_overlay(active);
                    self.tabs[active].search.ghostty.progress = Some(progress);
                    self.tabs[active].search.ghostty.next_turn =
                        Some(add_ghostty_search_interval(now));
                    self.refresh_active_ghostty_frame();
                    if self.engine_error.is_some() || self.tabs[active].engine_error.is_some() {
                        self.ghostty_search_fail_active(&"frame refresh failed");
                    }
                    return;
                }
                self.tabs[active].search.ghostty.progress = Some(progress);
                // Navigation may have scrolled the authoritative viewport;
                // refresh the frame before extracting viewport spans.
                self.refresh_active_ghostty_frame();
                if self.engine_error.is_some() || self.tabs[active].engine_error.is_some() {
                    self.ghostty_search_fail_active(&"frame refresh failed");
                    return;
                }
                match self.extract_ghostty_search_overlay(active) {
                    Ok(true) => {
                        self.tabs[active].search.ghostty.next_turn = None;
                    }
                    Ok(false) => {
                        self.tabs[active].search.ghostty.overlay = None;
                        self.tabs[active].search.ghostty.overlay_dims = None;
                        self.tabs[active].search.ghostty.progress = Some(progress);
                        self.tabs[active].search.ghostty.next_turn =
                            Some(add_ghostty_search_interval(now));
                    }
                    Err(e) => self.ghostty_search_fail_active(&e),
                }
            }
            Err(e) => self.ghostty_search_fail_active(&e),
        }
    }

    fn current_text(&self) -> Option<String> {
        self.text_at(self.active)
    }

    /// Prompt-line text of a specific tab (poll fns use this: bg-tab
    /// completions must read their own line, not the visible one).
    fn text_at(&self, i: usize) -> Option<String> {
        self.tabs[i]
            .recorder
            .as_ref()
            .and_then(|rec| rec.current_input(&self.tabs[i].term))
            .map(|(text, _, _)| text)
    }

    /// Cell under the last known mouse position (absolute rows).
    fn mouse_cell(&self) -> Option<zet_gpu::selection::CellPos> {
        let (x, y) = self.mouse_px?;
        let r = self.renderer.as_ref()?;
        let (cw, ch) = r.cell_px();
        let vp = self.frame_layout().term;
        let gpu_vp = zet_gpu::renderer::Viewport {
            x: vp.x,
            y: vp.y,
            cols: vp.cols,
            rows: vp.rows,
        };
        zet_gpu::renderer::viewport_hit_test(
            x,
            y,
            gpu_vp,
            cw,
            ch,
            self.tabs[self.active].term.visible_base(),
        )
    }

    /// Terminal-relative cell for mouse protocol reporting. This intentionally
    /// uses a zero scrollback offset, unlike `mouse_cell()` which is used for
    /// text selection.
    fn terminal_mouse_cell(&self) -> Option<zet_gpu::selection::CellPos> {
        let (x, y) = self.mouse_px?;
        let r = self.renderer.as_ref()?;
        let (cw, ch) = r.cell_px();
        let vp = self.frame_layout().term;
        let gpu_vp = zet_gpu::renderer::Viewport {
            x: vp.x,
            y: vp.y,
            cols: vp.cols,
            rows: vp.rows,
        };
        zet_gpu::renderer::viewport_hit_test(x, y, gpu_vp, cw, ch, 0)
    }

    #[cfg(feature = "ghostty-vt")]
    fn copy_ghostty_selection(&mut self) {
        let input = self.current_text().unwrap_or_default();
        let text = {
            let tab = &mut self.tabs[self.active];
            match tab.engine.copy_selection_text() {
                Ok(Some(text)) if !text.is_empty() => text,
                Ok(_) => return,
                Err(e) => {
                    self.tabs[self.active]
                        .ghost
                        .notify(input, format!("(copy failed: {e})"));
                    return;
                }
            }
        };
        let lines = text.lines().count().max(1);
        let word = if lines == 1 { "line" } else { "lines" };
        match clipboard_set_text(&text) {
            Ok(()) => {
                self.tabs[self.active].ghost.notify(
                    input,
                    format!("(copied {lines} line{})", if lines == 1 { "" } else { "s" }),
                );
                std::thread::spawn(move || {
                    let _ = notify_rust::Notification::new()
                        .summary("Copied to clipboard")
                        .body(&format!("{lines} {word} from ZET"))
                        .show();
                });
            }
            Err(e) => {
                self.tabs[self.active]
                    .ghost
                    .notify(input, format!("(copy failed: {e})"));
            }
        }
    }

    /// Copy the mouse selection to the clipboard (no-op when empty).
    fn copy_selection(&mut self) {
        // In Ghostty mode only the native terminal-owned selection is readable.
        // Drop stale observer state and never fall back to observer text.
        if self.tabs[self.active].engine.is_ghostty() {
            #[cfg(feature = "ghostty-vt")]
            self.copy_ghostty_selection();
            self.tabs[self.active].selection = None;
            self.tabs[self.active].selecting = false;
            return;
        }
        let Some(sel) = &self.tabs[self.active].selection else {
            return;
        };
        let text = sel.text(&self.tabs[self.active].term);
        if text.is_empty() {
            return;
        }
        let input = self.current_text().unwrap_or_default();
        match clipboard_set_text(&text) {
            Ok(()) => {
                let (s, e) = sel.normalized();
                let lines = e.row - s.row + 1;
                let word = if lines == 1 { "line" } else { "lines" };
                self.tabs[self.active].ghost.notify(
                    input,
                    format!("(copied {lines} line{})", if lines == 1 { "" } else { "s" }),
                );
                // OS bubble too (best effort, off-thread so D-Bus never
                // hitches a frame; failures stay silent — the prompt
                // notice above is the reliable channel).
                std::thread::spawn(move || {
                    let _ = notify_rust::Notification::new()
                        .summary("Copied to clipboard")
                        .body(&format!("{lines} {word} from ZET"))
                        .show();
                });
            }
            Err(e) => {
                self.tabs[self.active]
                    .ghost
                    .notify(input, format!("(copy failed: {e})"));
            }
        }
    }

    /// Paste the system clipboard into the active terminal (Ctrl+Shift+V,
    /// Shift+Insert). Failures surface through the ghost notice like copy
    /// failures do; the notice is content-free — clipboard text is never
    /// printed, only that a failure occurred and why.
    fn paste_from_clipboard(&mut self) {
        let input = self.current_text().unwrap_or_default();
        let text = match arboard::Clipboard::new().and_then(|mut clip| clip.get_text()) {
            Ok(text) => text,
            Err(e) => {
                self.tabs[self.active]
                    .ghost
                    .notify(input, format!("(paste failed: {e})"));
                return;
            }
        };
        // Empty clipboard: nothing to paste, stay quiet.
        if text.is_empty() {
            return;
        }
        #[cfg(feature = "ghostty-vt")]
        let bytes = {
            let tab = &self.tabs[self.active];
            match tab.engine.try_paste(&text, &tab.term) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => {
                    self.tabs[self.active].ghost.notify(
                        input,
                        "multiline paste is disabled in Ghostty mode until authoritative bracketed-paste state is available".to_string(),
                    );
                    return;
                }
                Err(e) => {
                    self.tabs[self.active]
                        .ghost
                        .notify(input, format!("(paste failed: {e})"));
                    return;
                }
            }
        };
        #[cfg(not(feature = "ghostty-vt"))]
        let bytes = {
            let tab = &self.tabs[self.active];
            zet_gpu::input::paste_wrapped(&text, tab.term.bracketed_paste())
        };
        if let Some(s) = &mut self.tabs[self.active].session {
            if let Err(e) = s.write_all(&bytes) {
                self.tabs[self.active]
                    .ghost
                    .notify(input, format!("(paste failed: {e})"));
            }
        }
    }

    /// Highlight the whole buffer (scrollback + grid) for copying.
    /// Follow with Ctrl+Shift+C or right-click to copy it.
    fn select_all(&mut self) {
        #[cfg(feature = "ghostty-vt")]
        if self.tabs[self.active].engine.is_ghostty() {
            self.tabs[self.active].selection = None;
            self.tabs[self.active].selecting = false;
            let result = {
                let tab = &mut self.tabs[self.active];
                tab.engine.select_all()
            };
            match result {
                Ok(()) => self.refresh_active_ghostty_frame(),
                Err(e) => eprintln!("zet: ghostty select-all failed: {e}"),
            }
            self.needs_draw = true;
            return;
        }
        // Alt screen owns its grid: no scrollback above it. An unknown
        // authoritative query fails closed instead of assuming primary.
        let alt = {
            let tab = &self.tabs[self.active];
            match tab.engine.alt_active(&tab.term) {
                Ok(alt) => alt,
                Err(e) => {
                    eprintln!("zet: ghostty alternate-screen query failed: {e}");
                    return;
                }
            }
        };
        let total = if alt {
            self.rows
        } else {
            self.tabs[self.active].term.scrollback_len() + self.rows
        };
        let sel = Selection::all(self.cols, total);
        self.tabs[self.active].selection = if sel.is_empty() { None } else { Some(sel) };
        self.tabs[self.active].selecting = false;
        self.needs_draw = true;
    }

    fn prompt_input(&self) -> Option<zet_suggest::PromptInput> {
        let (text, col, abs) = self.tabs[self.active]
            .recorder
            .as_ref()
            .and_then(|rec| rec.current_input(&self.tabs[self.active].term))?;
        let (cx, cy) = self.tabs[self.active].term.cursor();
        Some(zet_suggest::PromptInput {
            text,
            prompt_col: col,
            prompt_row: abs,
            cursor: (cx, self.tabs[self.active].term.scrollback_len() + cy),
        })
    }

    /// Replace the current line with `cmd` (Ctrl+U then type).
    fn accept_line(&mut self, cmd: &str) {
        self.tabs[self.active].ghost.reset();
        if let Some(s) = &mut self.tabs[self.active].session {
            let _ = s.write_all(&[0x15]);
            let _ = s.write_all(cmd.as_bytes());
        }
    }

    fn retitle(&self) {
        if let Some(w) = &self.window {
            w.set_title(&self.title());
        }
    }

    /// Single authoritative window title decision. Process death has
    /// precedence over any prior shell-reported exit code, so a dead
    /// tab never inherits `D;<code>` or a plain prompt title.
    pub fn title(&self) -> String {
        let tab = &self.tabs[self.active];
        window_title(
            &self.shell_name,
            tab.dead,
            tab.agent_busy,
            tab.goal_mode,
            self.tabs.len(),
            self.active,
            &tab.shell_state,
        )
    }

    /// Initial attributes for the main window. Routed through the
    /// authoritative title decision so creation cannot bypass dead/completed
    /// shell state.
    fn initial_window_attributes(&self) -> winit::window::WindowAttributes {
        Window::default_attributes().with_title(self.title())
    }

    /// The active tab's shell has reported a prompt, so a goal can run
    /// in it.
    ///
    /// The shell reports the end of a command with OSC 133 `D;<code>`,
    /// which puts `ShellState` back at `Phase::Prompt` and records the
    /// exit code. That marker is also proof that the shell-integration
    /// hook is live — the agent's steps are recorded as blocks only
    /// from then on, so a goal started earlier would lose them.
    ///
    /// The phase alone cannot say this: `ShellState::new()` starts at
    /// `Phase::Prompt`, before the shell has said anything at all.
    fn shell_reported_prompt(&self) -> bool {
        let tab = &self.tabs[self.active];
        !tab.dead
            && tab.shell_state.ready()
            && (tab.shell_state.phase() == zet_pty::shell::Phase::Prompt
                || tab.shell_state.phase() == zet_pty::shell::Phase::Input)
    }

    /// Aperture's integrated chrome owns a compact pixel-oriented band
    /// whenever tabs need a tab bar or a contextual panel is visible.
    /// Terminal Focus with one tab remains a full-height terminal.
    fn bar_rows(&self) -> usize {
        if self.tabs.len() > 1 || self.layout.rail || self.layout.inspector {
            APP_CHROME_ROWS
        } else {
            0
        }
    }

    /// Width of the currently resolved rail, in columns. Zero in the
    /// default Terminal Focus layout, so existing tab-bar behavior is
    /// unchanged until a rail is actually enabled.
    fn rail_cols(&self) -> usize {
        self.frame_layout().rail.map_or(0, |vp| vp.cols as usize)
    }

    fn hovered_rail_row(&self) -> Option<u32> {
        let rail_cols = self.rail_cols();
        let (x, y) = self.mouse_px?;
        let renderer = self.renderer.as_ref()?;
        let (cw, ch) = renderer.cell_px();
        let rail_width = rail_cols as f64 * cw.max(1) as f64;
        let top = self.bar_rows() as f64 * ch.max(1) as f64;
        if x < 0.0 || x >= rail_width || y < top {
            return None;
        }
        let row = ((y - top) / ch.max(1) as f64).floor() as u32;
        (row < self.rows.saturating_sub(self.bar_rows()) as u32).then_some(row)
    }

    fn hovered_inspector_row(&self) -> Option<u32> {
        let vp = self.frame_layout().inspector?;
        let (x, y) = self.mouse_px?;
        let renderer = self.renderer.as_ref()?;
        let (cw, ch) = renderer.cell_px();
        let left = vp.x as f64 * cw.max(1) as f64;
        let right = (vp.x + vp.cols) as f64 * cw.max(1) as f64;
        let top = vp.y as f64 * ch.max(1) as f64;
        let bottom = (vp.y + vp.rows) as f64 * ch.max(1) as f64;
        if x < left || x >= right || y < top || y >= bottom {
            return None;
        }
        Some(((y - top) / ch.max(1) as f64).floor() as u32)
    }

    #[allow(dead_code)]
    fn grid_rows(&self) -> usize {
        self.rows.saturating_sub(self.bar_rows())
    }
    fn frame_layout(&self) -> layout::FrameLayout {
        layout::resolve(
            self.cols as u32,
            self.rows as u32,
            self.layout,
            self.bar_rows(),
        )
    }

    fn refresh_chrome(&mut self) {
        self.refresh_chrome_at(std::time::Instant::now());
    }

    fn refresh_inspector(&mut self) {
        self.refresh_inspector_at(std::time::Instant::now());
    }

    pub fn refresh_inspector_at(&mut self, now: std::time::Instant) {
        if self.frame_layout().inspector.is_none() {
            if self.focus == Focus::Inspector {
                self.focus = Focus::Terminal;
                self.inspector_sel = None;
                self.inspector_sel_id = None;
                self.inspector_output = None;
                self.inspector_output_id = None;
                self.inspector_output_truncated = false;
                self.inspector_expanded_id = None;
            }
            return;
        }
        if self.inspector_cache.last_active != self.active {
            self.inspector_sel = None;
            self.inspector_sel_id = None;
            self.inspector_output = None;
            self.inspector_output_id = None;
            self.inspector_output_truncated = false;
            self.inspector_expanded_id = None;
        }
        let phase = self
            .tabs
            .get(self.active)
            .map(|tab| tab.shell_state.phase());
        let cwd = self
            .tabs
            .get(self.active)
            .map(|tab| shell_cwd(&tab.session))
            .unwrap_or_default();
        let tab_count = self.tabs.len();
        let active_dead = self
            .tabs
            .get(self.active)
            .map(|tab| tab.dead)
            .unwrap_or(true);
        let session_id = self
            .tabs
            .get(self.active)
            .map(|tab| tab.session_id)
            .unwrap_or(0);
        if self.inspector_cache.last_session_id == Some(session_id) {
            // Same session: retain the existing selection.
        } else if self.inspector_cache.last_session_id.is_some() {
            self.inspector_sel = None;
            self.inspector_sel_id = None;
            self.inspector_output = None;
            self.inspector_output_id = None;
            self.inspector_output_truncated = false;
            self.inspector_expanded_id = None;
        }
        let cheap_changed = self.inspector_cache.cheap_changed(
            session_id,
            self.active,
            phase,
            &cwd,
            tab_count,
            active_dead,
        );
        if !cheap_changed && !self.inspector_cache.poll_due(now) {
            return;
        }
        // A command recorded in another session changes the cross-session
        // timeline even when the active session is unchanged. This query is
        // only performed when a refresh is already due, avoiding per-frame
        // database work.
        let latest_timeline_id = self
            .tabs
            .get(self.active)
            .and_then(|tab| tab.recorder.as_ref())
            .and_then(|recorder| recorder.latest_block_id().ok())
            .flatten();
        let mut cheap_changed = cheap_changed;
        if latest_timeline_id != self.inspector_cache.last_timeline_max_id {
            cheap_changed = true;
            self.inspector_cache.mark_dirty();
        }
        let session_id = self
            .tabs
            .get(self.active)
            .map(|tab| tab.session_id)
            .unwrap_or(0);
        let block_count = self
            .tabs
            .get(self.active)
            .and_then(|tab| tab.recorder.as_ref())
            .map(|recorder| recorder.block_count())
            .unwrap_or(0);
        if !cheap_changed && block_count == self.inspector_cache.last_blocks {
            if let Some(id) = self.inspector_sel_id {
                if !self
                    .inspector_cache
                    .snapshot()
                    .map(|snapshot| {
                        let displayed = if self.inspector_view == panels::InspectorView::Timeline {
                            &snapshot.timeline
                        } else {
                            &snapshot.commands
                        };
                        displayed.iter().any(|command| command.id == id)
                    })
                    .unwrap_or(false)
                {
                    self.inspector_sel = None;
                    self.inspector_sel_id = None;
                    self.inspector_output = None;
                    self.inspector_output_id = None;
                    self.inspector_output_truncated = false;
                    self.inspector_expanded_id = None;
                }
            }
            self.sync_inspector_output();
            self.inspector_cache.last_timeline_max_id = latest_timeline_id;
            self.inspector_cache.mark_refreshed(now);
            return;
        }
        let snapshot = self.build_inspector_snapshot();
        if let Some(id) = self.inspector_sel_id {
            let displayed = if self.inspector_view == panels::InspectorView::Timeline {
                &snapshot.timeline
            } else {
                &snapshot.commands
            };
            if let Some(pos) = displayed.iter().position(|command| command.id == id) {
                self.inspector_sel = Some(panels::INSPECTOR_CONTEXT_ROWS + pos);
            } else {
                self.inspector_sel = None;
                self.inspector_sel_id = None;
                self.inspector_output = None;
                self.inspector_output_id = None;
                self.inspector_output_truncated = false;
                self.inspector_expanded_id = None;
            }
        }
        self.inspector_cache.commit_refresh(
            session_id,
            self.active,
            phase,
            cwd.clone(),
            tab_count,
            active_dead,
            snapshot,
            now,
        );
        self.inspector_cache.last_blocks = block_count;
        self.inspector_cache.last_timeline_max_id = latest_timeline_id;
        self.sync_inspector_output();
    }

    fn inspector_view(&self) -> panels::InspectorView {
        self.inspector_view
    }

    fn inspector_displayed(&self) -> Option<&[panels::CommandRow]> {
        let snapshot = self.inspector_cache.snapshot()?;
        if self.inspector_view == panels::InspectorView::Agents {
            None
        } else {
            Some(if self.inspector_view == panels::InspectorView::Timeline {
                &snapshot.timeline
            } else {
                &snapshot.commands
            })
        }
    }

    fn inspector_expanded(&self) -> bool {
        self.inspector_expanded_id.is_some() && self.inspector_expanded_id == self.inspector_sel_id
    }

    fn clear_inspector_selection(&mut self) {
        self.inspector_sel = None;
        self.agent_inspector_sel = None;
        self.agent_inspector_sel_id = None;
        self.agent_inspector_key = None;
        self.agent_list_offset = 0;
        self.agent_detail_expanded = false;
        self.agent_detail_offset = 0;
        self.agent_evidence_open = false;
        self.agent_evidence = None;
        self.agent_evidence_offset = 0;
        self.evidence_refs.clear();
        self.evidence_ref_baselines.clear();
        self.evidence_ref_index = 0;
        self.evidence_ref_root = None;
        self.evidence_ref_notice = None;
        self.inspector_sel_id = None;
        self.inspector_output = None;
        self.inspector_output_id = None;
        self.inspector_output_truncated = false;
        self.inspector_expanded_id = None;
    }

    /// Switch views and drop every piece of stale selection/output state
    /// before the new layout is painted.
    fn set_inspector_view(&mut self, view: panels::InspectorView) {
        self.agent_evidence_open = false;
        self.agent_evidence = None;
        self.agent_evidence_offset = 0;
        self.evidence_refs.clear();
        self.evidence_ref_baselines.clear();
        self.evidence_ref_index = 0;
        self.evidence_ref_root = None;
        self.evidence_ref_notice = None;
        self.inspector_view = view;
        self.clear_inspector_selection();
        self.agent_list_offset = 0;
        self.inspector_cache.mark_dirty();
        self.needs_draw = true;
    }

    fn inspector_visible_count(&self) -> usize {
        let rows = self
            .frame_layout()
            .inspector
            .map(|viewport| viewport.rows)
            .unwrap_or(0);
        let count = self
            .inspector_displayed()
            .map(|displayed| displayed.len())
            .unwrap_or(0);
        panels::inspector_visible_commands(
            self.inspector_view(),
            rows,
            count,
            self.inspector_expanded(),
        )
    }

    fn inspector_selection_id(&self, selection: Option<usize>) -> Option<i64> {
        let position = selection.and_then(panels::inspector_command_position)?;
        self.inspector_displayed()
            .and_then(|displayed| displayed.get(position))
            .map(|command| command.id)
    }

    /// Move over the currently displayed and actually visible commands.
    /// Hidden entries are not part of the selectable set.
    fn move_inspector_selection(&mut self, delta: isize) {
        let visible = self.inspector_visible_count();
        if visible == 0 {
            self.clear_inspector_selection();
            self.needs_draw = true;
            return;
        }
        let current = self
            .inspector_sel
            .and_then(panels::inspector_command_position)
            .filter(|position| *position < visible);
        let next = match current {
            Some(position) => (position as isize + delta).rem_euclid(visible as isize) as usize,
            None if delta < 0 => visible - 1,
            None => 0,
        };
        let id = self
            .inspector_displayed()
            .and_then(|displayed| displayed.get(next))
            .map(|command| command.id);
        self.inspector_sel = Some(panels::inspector_selection_for_command(next));
        self.inspector_sel_id = id;
        self.inspector_expanded_id = None;
        self.inspector_output = None;
        self.inspector_output_id = None;
        self.inspector_output_truncated = false;
        self.sync_inspector_output();
        self.needs_draw = true;
    }

    fn move_agent_inspector_selection(&mut self, delta: isize) {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let snapshot = self.agent_observations.snapshot(now_ms);
        let count = snapshot.observations.len();
        let rows = self.frame_layout().inspector.map(|vp| vp.rows).unwrap_or(0);
        let layout = panels::agent_inspector_layout(rows, count, self.agent_list_offset);
        let visible = layout.visible_observations.max(1);
        if count == 0 {
            self.agent_inspector_sel = None;
            self.agent_inspector_sel_id = None;
            self.agent_inspector_key = None;
            self.agent_list_offset = 0;
            self.needs_draw = true;
            return;
        }
        let current = self
            .agent_inspector_sel
            .unwrap_or(0)
            .min(count.saturating_sub(1));
        let next = if delta >= 0 {
            (current + delta as usize).min(count - 1)
        } else {
            current.saturating_sub((-delta) as usize)
        };
        // wrap
        let next = if delta > 0 && current == count - 1 {
            0
        } else if delta < 0 && current == 0 {
            count - 1
        } else {
            next
        };
        // adjust offset
        if next < self.agent_list_offset {
            self.agent_list_offset = next;
        } else if next >= self.agent_list_offset + visible {
            self.agent_list_offset = next + 1 - visible;
        }
        let obs = snapshot.observations.get(next);
        let id = obs.map(|o| o.id().0);
        let key = obs.map(|o| o.key());
        self.agent_inspector_sel = Some(next);
        self.agent_inspector_sel_id = id;
        self.agent_inspector_key = key;
        self.needs_draw = true;
    }

    fn open_agent_recorded_evidence(&mut self) {
        self.agent_evidence_open = true;
        self.agent_evidence = None;
        self.agent_evidence_offset = 0;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let snap = self.agent_observations.snapshot(now_ms);
        let obs = self
            .agent_inspector_sel
            .and_then(|i| snap.observations.get(i));
        let Some(obs) = obs else {
            self.agent_evidence = Some(panels::AgentRecordedEvidence {
                command: String::new(),
                session: String::new(),
                exit: "—".to_string(),
                duration: "—".to_string(),
                cwd: "—".to_string(),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                output: None,
                output_truncated: false,
                available: false,
                unavailable_reason: Some("No observation selected.".to_string()),
            });
            return;
        };
        let obs_session = obs.session().as_str().to_string();
        let cmd_ref = match obs.command() {
            Some(c) => c,
            None => {
                self.agent_evidence = Some(panels::AgentRecordedEvidence {
                    command: String::new(),
                    session: obs_session,
                    exit: "—".to_string(),
                    duration: "—".to_string(),
                    cwd: "—".to_string(),
                    command_provenance: zet_blocks::CommandProvenance::Unknown,
                    git_branch: zet_blocks::GitBranch::Unknown,
                    output: None,
                    output_truncated: false,
                    available: false,
                    unavailable_reason: Some(
                        "No persisted recorded-command reference; command-text evidence only."
                            .to_string(),
                    ),
                });
                return;
            }
        };
        // Find the recorder whose session identity matches the observation.
        let mut found = false;
        for tab in &self.tabs {
            if let Some(rec) = tab.recorder.as_ref() {
                if rec.session() != obs_session {
                    continue;
                }
                let store = rec.store();
                if let Ok(block) = store.get(cmd_ref.0) {
                    if block.session != obs_session || block.id != cmd_ref.0 {
                        continue;
                    }
                    let preview = store
                        .output_preview(&obs_session, cmd_ref.0, 4096)
                        .ok()
                        .flatten();
                    let output = preview.as_ref().map(|p| {
                        panels::sanitize_inspector_output(&zet_blocks::scrub_secrets(&p.text), 4096)
                    });
                    let truncated = preview.as_ref().map(|p| p.truncated).unwrap_or(false);
                    self.agent_evidence = Some(panels::AgentRecordedEvidence {
                        command: zet_blocks::scrub_secrets(&block.command),
                        session: block.session.clone(),
                        exit: block.exit_status.to_string(),
                        duration: format!("{}", block.duration),
                        cwd: panels::recorded_cwd(&block.cwd),
                        command_provenance: block.command_provenance,
                        git_branch: block.git_branch,
                        output,
                        output_truncated: truncated,
                        available: true,
                        unavailable_reason: None,
                    });
                    found = true;
                    break;
                }
            }
        }
        if !found {
            self.agent_evidence = Some(panels::AgentRecordedEvidence {
                command: String::new(),
                session: obs_session,
                exit: "—".to_string(),
                duration: "—".to_string(),
                cwd: "—".to_string(),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                output: None,
                output_truncated: false,
                available: false,
                unavailable_reason: Some(
                    "Recorded command unavailable, evicted, or inaccessible for this session."
                        .to_string(),
                ),
            });
        }
    }

    fn open_command_recorded_evidence(&mut self) {
        self.agent_evidence_open = true;
        self.agent_evidence = None;
        self.agent_evidence_offset = 0;
        self.evidence_refs.clear();
        self.evidence_ref_baselines.clear();
        self.evidence_ref_index = 0;
        self.evidence_ref_root = None;
        self.evidence_ref_notice = None;
        let Some(id) = self.inspector_sel_id else {
            self.agent_evidence = Some(panels::AgentRecordedEvidence {
                command: String::new(),
                session: String::new(),
                exit: "—".to_string(),
                duration: "—".to_string(),
                cwd: "—".to_string(),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                output: None,
                output_truncated: false,
                available: false,
                unavailable_reason: Some("No command selected.".to_string()),
            });
            return;
        };
        let snapshot = self.inspector_cache.snapshot();
        let displayed = snapshot.as_ref().map(|s| {
            if self.inspector_view == panels::InspectorView::Timeline {
                s.timeline.as_slice()
            } else {
                s.commands.as_slice()
            }
        });
        let row = displayed.and_then(|d| d.iter().find(|c| c.id == id));
        let Some(row) = row else {
            self.agent_evidence = Some(panels::AgentRecordedEvidence {
                command: String::new(),
                session: String::new(),
                exit: "—".to_string(),
                duration: "—".to_string(),
                cwd: "—".to_string(),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                output: None,
                output_truncated: false,
                available: false,
                unavailable_reason: Some(
                    "Recorded command unavailable for this selection.".to_string(),
                ),
            });
            return;
        };
        self.agent_evidence = Some(panels::AgentRecordedEvidence {
            command: row.command.clone(),
            session: row.session.clone(),
            exit: row.exit_status.to_string(),
            duration: row.duration.clone(),
            cwd: row.cwd.clone(),
            command_provenance: row.command_provenance,
            git_branch: row.git_branch.clone(),
            output: self.inspector_output.clone(),
            output_truncated: self.inspector_output_truncated,
            available: true,
            unavailable_reason: None,
        });
        // Record the real recorded CWD for explicit validation later, or
        // None when unknown. Never substitute the application CWD, and do
        // no filesystem access while merely opening evidence.
        self.evidence_ref_cwd = self
            .tabs
            .get(self.active)
            .and_then(|t| t.recorder.as_ref())
            .and_then(|r| r.store().get(id).ok())
            .and_then(|b| crate::evidence_refs::authoritative_cwd(&b.cwd));
        let mut text = row.command.clone();
        text.push('\n');
        if let Some(o) = &self.inspector_output {
            text.push_str(o);
        }
        for c in crate::evidence_refs::extract_references(&text) {
            let ref_ = crate::evidence_refs::unchecked_reference(&c);
            self.evidence_refs.push(ref_);
            self.evidence_ref_baselines.push(None);
        }
    }

    /// Explicit user action: validate the next inferred reference and
    /// report its observation state. First action inspects the first
    /// candidate. No file contents are read or external actions run.
    fn check_next_reference(&mut self) {
        if self.evidence_refs.is_empty() {
            self.evidence_ref_notice =
                Some("No inferred textual references in this evidence.".to_string());
            return;
        }
        let Some((idx, next_cursor)) = crate::evidence_refs::next_reference_action(
            self.evidence_ref_index,
            self.evidence_refs.len(),
        ) else {
            return;
        };
        self.evidence_ref_index = next_cursor;
        let cand = self.evidence_refs[idx].candidate.clone();
        let baseline = self.evidence_ref_baselines.get(idx).cloned().flatten();
        if self.evidence_ref_root.is_none() {
            if let Some(cwd) = self.evidence_ref_cwd.clone() {
                if let Ok(pinned) = crate::evidence_refs::PinnedCwd::open(&cwd) {
                    self.evidence_ref_root = Some(pinned);
                }
            }
        }
        let updated = match self.evidence_ref_root.as_ref() {
            Some(root) => root.validate(&cand, baseline.as_ref()),
            None => crate::evidence_refs::validate_reference(None, &cand, baseline.as_ref()),
        };
        if baseline.is_none() {
            if let Some(obs) = updated.observation.clone() {
                if idx < self.evidence_ref_baselines.len() {
                    self.evidence_ref_baselines[idx] = Some(obs);
                }
            }
        }
        let detail = format!(
            "[inferred reference] {}:{} {:?} ({})",
            cand.path,
            cand.line.unwrap_or(0),
            updated.status,
            updated.detail
        );
        self.evidence_ref_notice = Some(detail.clone());
        self.evidence_refs[idx] = updated;
        if let Some(ev) = self.agent_evidence.as_mut() {
            let out = ev.output.get_or_insert_with(String::new);
            if !out.contains(&detail) {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str(&detail);
                out.push('\n');
            }
        }
    }

    fn agent_evidence_max_offset(&self) -> usize {
        let viewport = self.frame_layout().inspector;
        let rows = viewport.map(|vp| vp.rows).unwrap_or(0);
        let cols = viewport.map(|vp| vp.cols).unwrap_or(0);
        panels::agent_evidence_layout_with_refs(
            rows,
            cols,
            self.agent_evidence.as_ref(),
            self.agent_evidence_offset,
            !self.evidence_refs.is_empty(),
        )
        .max_offset
    }

    fn scroll_agent_evidence(&mut self, delta: isize) {
        let max = self.agent_evidence_max_offset();
        // Clamp a stale offset left by a resize before applying either
        // direction, so one Up press recovers instead of requiring many.
        let current = self.agent_evidence_offset.min(max);
        self.agent_evidence_offset = if delta < 0 {
            current.saturating_sub((-delta) as usize)
        } else {
            current.saturating_add(delta as usize).min(max)
        };
        self.needs_draw = true;
    }

    /// Enter inspects the selected Timeline event by expanding or collapsing
    /// its bounded output preview. With no selection, Enter selects the first
    /// visible observed event.
    fn inspector_enter(&mut self) {
        // While the recorded-evidence surface owns the panel, Enter must not
        // mutate the hidden AGENTS detail state.
        if self.agent_evidence_open {
            self.needs_draw = true;
            return;
        }
        if self.inspector_view == panels::InspectorView::Agents {
            if self.agent_inspector_sel_id.is_none() {
                self.move_agent_inspector_selection(1);
            }
            // Enter toggles the accepted observation detail card.
            self.agent_detail_expanded = !self.agent_detail_expanded;
            self.agent_detail_offset = 0;
            self.needs_draw = true;
            return;
        }
        if self.inspector_view != panels::InspectorView::Timeline {
            return;
        }
        if self.inspector_sel_id.is_none() {
            self.move_inspector_selection(1);
            return;
        }
        let selected_id = self.inspector_sel_id;
        if self.inspector_expanded_id == selected_id {
            self.inspector_expanded_id = None;
        } else {
            self.inspector_expanded_id = selected_id;
        }
        self.sync_inspector_output();
        self.needs_draw = true;
    }

    fn sync_inspector_output(&mut self) {
        if self.inspector_expanded_id.is_some()
            && self.inspector_expanded_id != self.inspector_sel_id
        {
            self.inspector_expanded_id = None;
        }
        let selected_id = self.inspector_sel_id;
        if selected_id == self.inspector_output_id {
            if selected_id.is_none() {
                self.inspector_output = None;
                self.inspector_output_truncated = false;
                self.inspector_expanded_id = None;
            }
            return;
        }
        self.inspector_output_id = selected_id;
        let preview = selected_id.and_then(|id| {
            let snapshot = self.inspector_cache.snapshot()?;
            let displayed = if self.inspector_view == panels::InspectorView::Timeline {
                &snapshot.timeline
            } else {
                &snapshot.commands
            };
            let entry = displayed.iter().find(|command| command.id == id)?;
            let tab = self.tabs.get(self.active)?;
            let recorder = tab.recorder.as_ref()?;
            recorder
                .store()
                .output_preview(entry.session.as_str(), id, 4096)
                .ok()
                .flatten()
        });
        self.inspector_output_truncated = preview
            .as_ref()
            .map(|preview| preview.truncated)
            .unwrap_or(false);
        self.inspector_output = preview.map(|preview| {
            panels::sanitize_inspector_output(&zet_blocks::scrub_secrets(&preview.text), 4096)
        });
    }

    fn build_inspector_snapshot(&self) -> panels::InspectorSnapshot {
        let tab = self.tabs.get(self.active);
        let raw_cwd = tab.map(|tab| shell_cwd(&tab.session)).unwrap_or_default();
        let cwd = panels::sanitize_inspector_text(&zet_blocks::scrub_secrets(&raw_cwd), 64);
        let state = tab
            .map(|tab| {
                if tab.dead {
                    "exited".to_string()
                } else {
                    match tab.shell_state.phase() {
                        zet_pty::shell::Phase::Prompt => "prompt".to_string(),
                        zet_pty::shell::Phase::Input => "input".to_string(),
                        zet_pty::shell::Phase::Running => "running".to_string(),
                    }
                }
            })
            .unwrap_or_else(|| "unknown".to_string());
        let exit = tab
            .and_then(|tab| tab.shell_state.last_exit())
            .map(|code| code.to_string())
            .unwrap_or_else(|| "—".to_string());
        let session = format!("{}", self.active + 1);
        let cwd = if cwd.is_empty() {
            "—".to_string()
        } else {
            cwd
        };
        // Real recorded commands for the active session. Bounded to 8 and
        // without output blobs (recent_commands). Scrub secrets at display
        // time too, so legacy unsanitized rows cannot leak.
        let commands: Vec<panels::CommandRow> = tab
            .and_then(|tab| tab.recorder.as_ref())
            .map(|recorder| {
                recorder
                    .recent_commands(8)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|block| panels::CommandRow {
                        id: block.id,
                        session: block.session.clone(),
                        command: zet_blocks::scrub_secrets(&block.command),
                        exit_status: block.exit_status,
                        duration: format!("{}", block.duration),
                        cwd: panels::recorded_cwd(&block.cwd),
                        command_provenance: block.command_provenance,
                        git_branch: block.git_branch,
                        provenance: panels::Provenance::Observed,
                    })
                    .collect()
            })
            .unwrap_or_default();
        // Bounded cross-session observed work timeline. This uses metadata
        // only; full output is retrieved separately by block identity. A
        // readable store with zero rows is an empty history; a missing
        // recorder or a failed read is an unavailable history. They must not
        // be presented as the same state.
        let (timeline_blocks, timeline_availability) =
            match tab.and_then(|tab| tab.recorder.as_ref()) {
                Some(recorder) => match recorder.store().timeline(8) {
                    Ok(blocks) => (blocks, panels::TimelineAvailability::Recorded),
                    Err(_) => (Vec::new(), panels::TimelineAvailability::Unavailable),
                },
                None => (Vec::new(), panels::TimelineAvailability::Unavailable),
            };
        let timeline = timeline_blocks
            .into_iter()
            .map(|block| panels::CommandRow {
                id: block.id,
                session: block.session.clone(),
                command: zet_blocks::scrub_secrets(&block.command),
                exit_status: block.exit_status,
                duration: format!("{}", block.duration),
                cwd: panels::recorded_cwd(&block.cwd),
                command_provenance: block.command_provenance,
                git_branch: block.git_branch,
                provenance: panels::Provenance::Observed,
            })
            .collect();

        panels::InspectorSnapshot {
            active: self.active,
            session,
            cwd,
            state,
            exit,
            commands,
            timeline,
            timeline_availability,
        }
    }

    pub fn refresh_chrome_at(&mut self, now: std::time::Instant) {
        if !self.layout.rail {
            return;
        }
        let phase = self
            .tabs
            .get(self.active)
            .map(|tab| tab.shell_state.phase());
        let cwd = self
            .tabs
            .get(self.active)
            .map(|tab| shell_cwd(&tab.session))
            .unwrap_or_default();
        let tab_count = self.tabs.len();
        let active_dead = self
            .tabs
            .get(self.active)
            .map(|tab| tab.dead)
            .unwrap_or(true);
        let cheap_changed = self.chrome.cheap_changed(
            self.active,
            self.layout.rail,
            phase,
            &cwd,
            tab_count,
            active_dead,
        );
        if !cheap_changed && !self.chrome.poll_due(now) {
            return;
        }
        #[cfg(test)]
        {
            self.chrome_query_count += 1;
        }
        let block_count = self
            .tabs
            .get(self.active)
            .and_then(|tab| tab.recorder.as_ref())
            .map(|recorder| recorder.block_count())
            .unwrap_or(0);
        if !cheap_changed && block_count == self.chrome.last_blocks {
            self.chrome.mark_refreshed(now);
            return;
        }
        #[cfg(test)]
        {
            self.chrome_build_count += 1;
        }
        let snapshot = self.build_rail_snapshot();
        self.chrome.commit_refresh(
            self.active,
            self.layout.rail,
            block_count,
            phase,
            cwd,
            tab_count,
            active_dead,
            snapshot,
            now,
        );
    }

    fn build_rail_snapshot(&self) -> panels::RailSnapshot {
        let mode = if self.layout.rail {
            "Workspace"
        } else {
            "Terminal Focus"
        };
        let home = std::env::var("HOME").unwrap_or_default();
        let sessions = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, tab)| {
                let cwd = shell_cwd(&tab.session);
                let cwd_tail = if cwd.is_empty() {
                    "—".to_string()
                } else {
                    cwd.rsplit('/').next().unwrap_or(&cwd).to_string()
                };
                let cwd_display = if cwd.is_empty() {
                    "—".to_string()
                } else {
                    panels::shorten_home(&cwd, &home)
                };
                let state = if tab.dead {
                    "exited".to_string()
                } else {
                    match tab.shell_state.phase() {
                        zet_pty::shell::Phase::Prompt => "prompt".to_string(),
                        zet_pty::shell::Phase::Input => "input".to_string(),
                        zet_pty::shell::Phase::Running => "running".to_string(),
                    }
                };
                let exit = tab
                    .shell_state
                    .last_exit()
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "—".to_string());
                panels::SessionRow {
                    index: i + 1,
                    cwd_tail,
                    cwd: cwd_display,
                    shell: self.shell_name.clone(),
                    state,
                    exit,
                    provenance: panels::Provenance::Inferred,
                }
            })
            .collect();
        let commands = self
            .tabs
            .get(self.active)
            .and_then(|tab| tab.recorder.as_ref())
            .map(|recorder| {
                recorder
                    .recent_commands(8)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|block| panels::CommandRow {
                        id: block.id,
                        session: block.session.clone(),
                        command: zet_blocks::scrub_secrets(&block.command),
                        exit_status: block.exit_status,
                        duration: format!("{}", block.duration),
                        cwd: panels::recorded_cwd(&block.cwd),
                        command_provenance: block.command_provenance,
                        git_branch: block.git_branch,
                        provenance: panels::Provenance::Observed,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let footer = self
            .tabs
            .get(self.active)
            .map(|tab| shell_cwd(&tab.session))
            .unwrap_or_default();
        let (footer, footer_provenance) = if footer.is_empty() {
            ("—".to_string(), panels::Provenance::Unknown)
        } else {
            (
                panels::shorten_home(&footer, &home),
                panels::Provenance::Observed,
            )
        };
        panels::RailSnapshot {
            mode: mode.to_string(),
            active: self.active,
            sessions,
            commands,
            footer,
            footer_provenance,
        }
    }

    /// Size every tab's grid + PTY to the terminal viewport.
    fn fit_all(&mut self) {
        let (cols, rows) = layout::terminal_viewport(
            self.layout,
            self.cols as u32,
            self.rows as u32,
            self.bar_rows(),
        );
        let (cols, rows) = (cols as usize, rows as usize);
        self.welcome.release_placement();
        for i in 0..self.tabs.len() {
            let tab = &mut self.tabs[i];
            if tab.engine_error.is_some() {
                continue;
            }
            tab.term.resize(cols, rows);
            // The authoritative engine resizes too. A refusal is a runtime
            // failure of that engine, never a silent switch to zet-term.
            let engine_cols = cols.min(u16::MAX as usize) as u16;
            let engine_rows = rows.min(u16::MAX as usize) as u16;
            #[cfg(test)]
            let resize_result = if tab.test_resize_error {
                Err(crate::terminal_engine::EngineError::Runtime(
                    "injected terminal resize failure".to_string(),
                ))
            } else {
                tab.engine.resize(engine_cols, engine_rows)
            };
            #[cfg(not(test))]
            let resize_result = tab.engine.resize(engine_cols, engine_rows);
            if let Err(e) = resize_result {
                let message = e.to_string();
                Self::stop_tab_engine_session(tab, message, true);
                continue;
            }
            let pty_resize_result = tab.session.as_ref().map_or(Ok(()), |session| {
                session.resize(cols.min(32767) as u16, rows.min(32767) as u16)
            });
            let reply_result = pty_resize_result
                .map_err(|e| {
                    crate::terminal_engine::EngineError::Runtime(format!(
                        "terminal PTY resize failed: {e}"
                    ))
                })
                .and_then(|()| tab.engine.take_replies())
                .and_then(|replies| {
                    if let Some(s) = &mut tab.session {
                        submit_reply_batch(&replies, |bytes| {
                            #[cfg(test)]
                            if tab.test_resize_reply_write_error {
                                return Err(std::io::Error::other(
                                    "injected resize reply write failure",
                                ));
                            }
                            s.write_all(bytes)
                        })
                        .map_err(|e| {
                            crate::terminal_engine::EngineError::Runtime(format!(
                                "terminal resize reply write failed: {e}"
                            ))
                        })
                    } else {
                        Ok(())
                    }
                });
            if let Err(e) = reply_result {
                Self::stop_tab_engine_session(tab, e.to_string(), true);
            }
        }
        #[cfg(feature = "ghostty-vt")]
        for index in 0..self.tabs.len() {
            if self.tabs[index].engine.is_ghostty() && self.tabs[index].engine_error.is_none() {
                self.ghostty_search_terminal_mutated(index);
            }
        }
    }

    /// Paint the explicit engine-failure surface over the terminal viewport.
    ///
    /// Nothing else is drawn there: the grid behind it belongs to a different
    /// engine, and presenting it would misreport which engine is live.
    fn draw_engine_error(r: &mut Renderer, vp: zet_gpu::renderer::Viewport, message: &str) {
        r.draw_fill(vp, zet_gpu::renderer::RAIL_BG);
        let ink = zet_gpu::quad::Rgba::rgb(1.0, 0.45, 0.45);
        for (i, line) in engine_error_lines(message, vp.cols).into_iter().enumerate() {
            if i as u32 >= vp.rows {
                break;
            }
            r.draw_text_row(vp, i as u32, 0, &line, ink);
        }
    }

    fn toggle_rail(&mut self) {
        if self.mission.mode {
            self.mission.layout_touched = true;
        }
        self.layout.rail = !self.layout.rail;
        self.focus = Focus::Terminal;
        self.chrome.mark_dirty();
        self.fit_all();
        self.needs_draw = true;
        self.retitle();
    }

    fn toggle_inspector(&mut self) {
        if self.mission.mode {
            self.mission.layout_touched = true;
        }
        self.layout.inspector = !self.layout.inspector;
        if self.layout.inspector {
            self.focus = Focus::Inspector;
        } else {
            self.focus = Focus::Terminal;
            self.inspector_view = panels::InspectorView::Session;
            self.inspector_sel = None;
            self.inspector_sel_id = None;
            self.inspector_output = None;
            self.inspector_output_id = None;
            self.inspector_output_truncated = false;
            self.inspector_expanded_id = None;
        }
        self.inspector_cache.mark_dirty();
        self.fit_all();
        self.needs_draw = true;
    }

    fn toggle_mission_mode(&mut self) {
        self.mission.mode = !self.mission.mode;
        if self.mission.mode {
            if self.mission.saved_layout.is_none() {
                self.mission.saved_layout = Some(self.layout);
                self.mission.layout_touched = false;
            }
            if !self.layout.rail || !self.layout.inspector {
                self.layout.rail = true;
                self.layout.inspector = true;
                self.chrome.mark_dirty();
                self.inspector_cache.mark_dirty();
                self.fit_all();
            }
            self.mission.reload_missions();
            self.focus = Focus::Rail;
        } else {
            if !self.mission.layout_touched {
                if let Some(saved) = self.mission.saved_layout.take() {
                    self.layout = saved;
                    self.chrome.mark_dirty();
                    self.inspector_cache.mark_dirty();
                    self.fit_all();
                }
            } else {
                self.mission.saved_layout = None;
            }
            self.focus = Focus::Terminal;
        }
        self.needs_draw = true;
    }

    fn mission_visible_rows(&self) -> usize {
        let rail_rows = self.rows.saturating_sub(self.bar_rows()) as u32;
        mission_rail_layout(rail_rows).list_rows
    }

    fn move_mission_selection(&mut self, delta: isize) {
        if self.mission.missions.is_empty() {
            return;
        }
        let current = self
            .mission
            .selected_id
            .and_then(|id| self.mission.missions.iter().position(|m| m.id == id))
            .unwrap_or(0);
        let next =
            (current as isize + delta).clamp(0, self.mission.missions.len() as isize - 1) as usize;
        let id = self.mission.missions[next].id;
        self.mission.select(id);
        let visible = self.mission_visible_rows().max(1);
        if next < self.mission.scroll {
            self.mission.scroll = next;
        } else if next >= self.mission.scroll.saturating_add(visible) {
            self.mission.scroll = next.saturating_add(1).saturating_sub(visible);
        }
        self.needs_draw = true;
    }

    fn mission_evidence_visible_rows(&self) -> usize {
        let rows = self.frame_layout().inspector.map(|vp| vp.rows).unwrap_or(0);
        mission_evidence_visible_rows_for(rows)
    }

    fn selected_recorded_command(&self) -> Option<(i64, String)> {
        let id = self.inspector_sel_id?;
        let snapshot = self.inspector_cache.snapshot()?;
        let list = if self.inspector_view == panels::InspectorView::Timeline {
            &snapshot.timeline
        } else {
            &snapshot.commands
        };
        list.iter()
            .find(|command| command.id == id)
            .map(|command| (command.id, command.session.clone()))
    }

    fn link_selected_command(&mut self) {
        let Some(mission_id) = self.mission.selected_id else {
            self.mission.status = Some("SELECT A MISSION FIRST".to_string());
            self.needs_draw = true;
            return;
        };
        let Some((block_id, session)) = self.selected_recorded_command() else {
            self.mission.status = Some("SELECT A RECORDED COMMAND FIRST".to_string());
            self.needs_draw = true;
            return;
        };
        let Some(store) = self.mission.store.as_ref() else {
            self.mission.status = Some("MISSION STORE UNAVAILABLE".to_string());
            self.needs_draw = true;
            return;
        };
        match store.link_command(mission_id, block_id, &session, "user") {
            Ok(true) => {
                self.mission.status =
                    Some(format!("LINKED BLOCK #{block_id} TO MISSION #{mission_id}"));
                self.mission.reload_links();
            }
            Ok(false) => {
                self.mission.status = Some("ALREADY LINKED".to_string());
            }
            Err(e) => {
                self.mission.status = Some(format!("LINK FAILED: {e}"));
            }
        }
        self.needs_draw = true;
    }

    fn unlink_selected_link(&mut self) {
        let Some(mission_id) = self.mission.selected_id else {
            return;
        };
        let Some(link) = self.mission.links.get(self.mission.link_sel).cloned() else {
            self.mission.status = Some("NO LINK SELECTED".to_string());
            self.needs_draw = true;
            return;
        };
        let Some(store) = self.mission.store.as_ref() else {
            self.mission.status = Some("MISSION STORE UNAVAILABLE".to_string());
            self.needs_draw = true;
            return;
        };
        match store.unlink_command(mission_id, link.block_id, &link.session) {
            Ok(true) => {
                self.mission.status = Some(format!("UNLINKED BLOCK #{}", link.block_id));
                self.mission.reload_links();
            }
            Ok(false) => {
                self.mission.status = Some("LINK NOT FOUND".to_string());
            }
            Err(e) => {
                self.mission.status = Some(format!("UNLINK FAILED: {e}"));
            }
        }
        self.needs_draw = true;
    }

    fn mission_overlay_owns_pointer(&self) -> bool {
        self.mission.input.is_some()
    }

    fn handle_mouse_click(&mut self, x: f64, y: f64, cw: u32, ch: u32) {
        // Modal New Mission editor: background clicks must not change
        // missions, selection, tabs, or panel state while it is open.
        if self.mission.input.is_some() {
            return;
        }
        self.needs_draw = true;
        // The bottom row of Aperture's compact header owns tab switching;
        // identity/header pixels above it are not ghost controls.
        if self.bar_rows() > 0
            && x >= 0.0
            && y >= 0.0
            && (y / ch.max(1) as f64).floor() as usize == self.bar_rows() - 1
        {
            let col = (x / cw.max(1) as f64).floor() as usize;
            if col >= self.cols {
                return;
            }
            if let Some(seg) = zet_gpu::selection::tabbar_hit_segment(
                col,
                self.rail_cols(),
                self.cols,
                self.tabs.len(),
            ) {
                #[cfg(feature = "ghostty-vt")]
                let previous = self.active;
                self.active = seg;
                #[cfg(feature = "ghostty-vt")]
                if previous != self.active {
                    self.ghostty_search_active_tab_changed();
                }
                self.rail_sel = seg;
                self.inspector_cache.mark_dirty();
                self.inspector_sel = None;
                self.inspector_sel_id = None;
                self.inspector_output = None;
                self.inspector_output_id = None;
                self.inspector_output_truncated = false;
                self.inspector_expanded_id = None;
                self.focus = Focus::Terminal;
                self.needs_draw = true;
                self.retitle();
            }
            return;
        }
        // Rail clicks focus the rail instead of selecting terminal cells.
        let rail_cols = self.rail_cols();
        if rail_cols > 0 {
            let vp = self.frame_layout().term;
            let rail_px = rail_cols as f64 * cw as f64;
            let top = vp.y as f64 * ch as f64;
            let bottom = (vp.y as f64 + vp.rows as f64) * ch as f64;
            if x >= 0.0 && x < rail_px && y >= top && y < bottom {
                let row = ((y - top) / ch as f64).floor() as usize as u32;
                if self.mission.mode {
                    let layout = mission_rail_layout(vp.rows);
                    match mission_rail_target(
                        layout,
                        row,
                        self.mission.missions.len(),
                        self.mission.scroll,
                    ) {
                        MissionRailTarget::NewMission => self.mission.begin_input(),
                        MissionRailTarget::Mission(index) => {
                            if let Some(mission) = self.mission.missions.get(index) {
                                let id = mission.id;
                                self.mission.select(id);
                            }
                        }
                        MissionRailTarget::None => {}
                    }
                    self.focus = Focus::Rail;
                    self.needs_draw = true;
                    return;
                }
                if let Some(session) = panels::rail_row_target(row, self.tabs.len(), vp.rows) {
                    self.rail_sel = session;
                } else if let Some(command_index) = self.chrome.snapshot().and_then(|snapshot| {
                    panels::rail_command_at_row(
                        row,
                        snapshot.sessions.len(),
                        snapshot.commands.len(),
                        vp.rows,
                    )
                }) {
                    self.inspector_sel = Some(panels::INSPECTOR_CONTEXT_ROWS + command_index);
                    self.inspector_sel_id = self
                        .chrome
                        .snapshot()
                        .and_then(|snapshot| snapshot.commands.get(command_index))
                        .map(|command| command.id);
                    self.inspector_output = None;
                    self.inspector_output_id = None;
                    self.inspector_output_truncated = false;
                    self.inspector_expanded_id = None;
                    self.sync_inspector_output();
                }
                self.focus = Focus::Rail;
                self.needs_draw = true;
                return;
            }
        }
        // Inspector clicks focus the Inspector instead of selecting
        // terminal cells.
        if let Some(insp_vp) = self.frame_layout().inspector {
            let left = insp_vp.x as f64 * cw as f64;
            let right = (insp_vp.x + insp_vp.cols) as f64 * cw as f64;
            let top = insp_vp.y as f64 * ch as f64;
            let bottom = (insp_vp.y + insp_vp.rows) as f64 * ch as f64;
            if x >= left && x < right && y >= top && y < bottom {
                self.focus = Focus::Inspector;
                let row = ((y - top) / ch as f64).floor() as usize;
                let col = ((x - left) / cw as f64).floor() as usize;
                if self.mission.mode {
                    if row >= MISSION_EVIDENCE_START as usize {
                        let index = self.mission.link_scroll
                            + (row - MISSION_EVIDENCE_START as usize)
                                / MISSION_EVIDENCE_ROW_HEIGHT as usize;
                        if index < self.mission.links.len() {
                            self.mission.link_sel = index;
                        }
                    }
                    self.needs_draw = true;
                    return;
                }
                // Clickable Inspector view switch.
                if row == 2 {
                    if (8..16).contains(&col) {
                        self.set_inspector_view(panels::InspectorView::Session);
                        return;
                    }
                    if (16..25).contains(&col) {
                        self.set_inspector_view(panels::InspectorView::Timeline);
                        return;
                    }
                    if (25..33).contains(&col) {
                        self.set_inspector_view(panels::InspectorView::Agents);
                        return;
                    }
                }
                if self.inspector_view == panels::InspectorView::Agents {
                    if self.agent_evidence_open {
                        self.focus = Focus::Inspector;
                        self.needs_draw = true;
                        return;
                    }
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    let count = self.agent_observations.snapshot(now_ms).observations.len();
                    let layout =
                        panels::agent_inspector_layout(insp_vp.rows, count, self.agent_list_offset);
                    let visible = layout.visible_observations;
                    if row >= layout.list_start as usize {
                        let index = self.agent_list_offset + (row - layout.list_start as usize);
                        if index < count && (row - layout.list_start as usize) < visible {
                            self.agent_inspector_sel = Some(index);
                            let snap = self.agent_observations.snapshot(now_ms);
                            self.agent_inspector_sel_id =
                                snap.observations.get(index).map(|o| o.id().0);
                            self.agent_inspector_key =
                                snap.observations.get(index).map(|o| o.key());
                        } else {
                            self.agent_inspector_sel = None;
                            self.agent_inspector_sel_id = None;
                            self.agent_inspector_key = None;
                        }
                    } else {
                        self.agent_inspector_sel = None;
                        self.agent_inspector_sel_id = None;
                        self.agent_inspector_key = None;
                    }
                    self.inspector_sel = None;
                    self.inspector_sel_id = None;
                    self.inspector_output = None;
                    self.inspector_output_id = None;
                    self.inspector_output_truncated = false;
                    self.inspector_expanded_id = None;
                    self.needs_draw = true;
                    return;
                }
                let cmd_count = self
                    .inspector_displayed()
                    .map(|displayed| displayed.len())
                    .unwrap_or(0);
                let new_sel = panels::inspector_selection_at_row(
                    self.inspector_view(),
                    row as u32,
                    cmd_count,
                    insp_vp.rows,
                    self.inspector_expanded(),
                );
                self.inspector_sel = new_sel;
                self.inspector_output = None;
                self.inspector_output_id = None;
                self.inspector_output_truncated = false;
                self.inspector_expanded_id = None;
                self.inspector_sel_id = self.inspector_selection_id(new_sel);
                if self.inspector_expanded_id != self.inspector_sel_id {
                    self.inspector_expanded_id = None;
                }
                self.sync_inspector_output();
                self.needs_draw = true;
                return;
            }
        }
        let vp = self.frame_layout().term;
        let gpu_vp = zet_gpu::renderer::Viewport {
            x: vp.x,
            y: vp.y,
            cols: vp.cols,
            rows: vp.rows,
        };
        #[cfg(feature = "ghostty-vt")]
        if self.tabs[self.active].engine.is_ghostty() {
            let Some(geometry) = self.terminal_mouse_geometry() else {
                return;
            };
            if geometry.local_point(x, y).is_none() {
                self.tabs[self.active].selecting = false;
                self.tabs[self.active].selection = None;
                let result = self.tabs[self.active].engine.clear_selection();
                match result {
                    Ok(()) => self.refresh_active_ghostty_frame(),
                    Err(e) => eprintln!("zet: ghostty selection clear failed: {e}"),
                }
                return;
            }
            self.focus = Focus::Terminal;
            self.tabs[self.active].selection = None;
            let result = {
                let tab = &mut self.tabs[self.active];
                tab.engine.begin_selection(x, y, geometry)
            };
            match result {
                Ok(true) => {
                    self.tabs[self.active].selecting = true;
                    self.refresh_active_ghostty_frame();
                }
                Ok(false) => {
                    self.tabs[self.active].selecting = false;
                    self.refresh_active_ghostty_frame();
                }
                Err(e) => {
                    self.tabs[self.active].selecting = false;
                    eprintln!("zet: ghostty selection failed: {e}");
                }
            }
            return;
        }
        if let Some(cell) = zet_gpu::renderer::viewport_hit_test(
            x,
            y,
            gpu_vp,
            cw,
            ch,
            self.tabs[self.active].term.visible_base(),
        ) {
            self.focus = Focus::Terminal;
            self.tabs[self.active].selecting = true;
            self.tabs[self.active].selection =
                Some(Selection::new((cell.col, cell.row), (cell.col, cell.row)));
        }
    }

    fn draw_panel_card(
        r: &mut Renderer,
        vp: zet_gpu::renderer::Viewport,
        row: u32,
        rows: u32,
        fill: zet_gpu::quad::Rgba,
        border: zet_gpu::quad::Rgba,
    ) {
        let (cw, ch) = r.cell_px();
        let x = vp.x.saturating_mul(cw).saturating_add(4);
        let y =
            vp.y.saturating_add(row)
                .saturating_mul(ch)
                .saturating_add(2);
        let width = vp.cols.saturating_mul(cw).saturating_sub(8);
        let height = rows.saturating_mul(ch).saturating_sub(4);
        if width < 4 || height < 4 {
            return;
        }
        r.draw_chamfered_panel_px(x, y, width, height, 5, fill, border);
    }

    /// Cell-addressed callers can still express panel rows in the existing
    /// layout model, but their text is placed in pixel space with an explicit
    /// presentation role. This keeps mouse/layout contracts cell-safe while
    /// removing chrome typography from the terminal glyph grid.
    fn draw_ui_row(
        r: &mut Renderer,
        vp: zet_gpu::renderer::Viewport,
        row: u32,
        col: u32,
        text: &str,
        style: zet_gpu::presentation::UiTextStyle,
        ink: zet_gpu::quad::Rgba,
    ) {
        if row >= vp.rows || col >= vp.cols {
            return;
        }
        let (cw, ch) = r.cell_px();
        let x = (vp.x.saturating_add(col)).saturating_mul(cw) as f32;
        let row_top = (vp.y.saturating_add(row)).saturating_mul(ch) as f32;
        let baseline =
            row_top + ((ch as f32 - style.line_height_px).max(0.0) * 0.5) + style.baseline_offset();
        let max_width = vp.cols.saturating_sub(col).saturating_mul(cw);
        r.draw_ui_text_px(x, baseline, text, style, ink, Some(max_width));
    }

    /// Draw one indexed rail heading with a quiet datum line. The line gives
    /// each section a visual home without turning every row into a bordered
    /// card.
    fn draw_indexed_section(
        r: &mut Renderer,
        vp: zet_gpu::renderer::Viewport,
        row: u32,
        index: &str,
        title: &str,
        index_ink: zet_gpu::quad::Rgba,
        title_ink: zet_gpu::quad::Rgba,
    ) {
        use zet_gpu::renderer::PANEL_BORDER;

        if row >= vp.rows {
            return;
        }
        Self::draw_ui_row(r, vp, row, 2, index, UI_SECTION, index_ink);
        Self::draw_ui_row(r, vp, row, 5, title, UI_SECTION, title_ink);

        let (cw, ch) = r.cell_px();
        let title_end =
            vp.x.saturating_add(5)
                .saturating_add(panels::text_cells(title) as u32 + 1)
                .saturating_mul(cw);
        let right =
            vp.x.saturating_add(vp.cols)
                .saturating_mul(cw)
                .saturating_sub(10);
        if right > title_end {
            r.draw_rect_px(
                title_end,
                vp.y.saturating_add(row)
                    .saturating_mul(ch)
                    .saturating_add(ch.saturating_sub(4)),
                right.saturating_sub(title_end),
                1,
                PANEL_BORDER,
            );
        }
    }

    /// Paint a command as two aligned information fields: the command owns
    /// the left hierarchy, while the observed exit and duration stay legible
    /// at the right edge. This prevents long commands from visually colliding
    /// with their evidence metadata.
    #[allow(clippy::too_many_arguments)]
    fn draw_command_summary_row(
        r: &mut Renderer,
        vp: zet_gpu::renderer::Viewport,
        row: u32,
        text_col: u32,
        right_inset: u32,
        command: &panels::CommandRow,
        command_ink: zet_gpu::quad::Rgba,
        status_ink: zet_gpu::quad::Rgba,
    ) {
        if row >= vp.rows || text_col >= vp.cols {
            return;
        }
        let status = format!("exit {}  {}", command.exit_status, command.duration);
        let status_cells = panels::text_cells(&status) as u32;
        let status_col = vp
            .cols
            .saturating_sub(right_inset)
            .saturating_sub(status_cells);
        let text_budget = status_col.saturating_sub(text_col.saturating_add(1));
        let command_text = command.summary(text_budget as usize);
        if !command_text.is_empty() {
            Self::draw_ui_row(r, vp, row, text_col, &command_text, UI_BODY, command_ink);
        }
        if status_col > text_col {
            Self::draw_ui_row(r, vp, row, status_col, &status, UI_META, status_ink);
        }
    }

    fn mission_safe_text(text: &str) -> String {
        text.chars().filter(|c| !c.is_control()).collect()
    }

    fn draw_mission_rail(
        r: &mut Renderer,
        vp: zet_gpu::renderer::Viewport,
        mission: &MissionState,
        focused: bool,
    ) {
        use zet_gpu::renderer::{
            PANEL_CYAN, PANEL_DANGER, PANEL_MUTED, PANEL_SECONDARY, RAIL_ACCENT, RAIL_BG,
            RAIL_BORDER, RAIL_FOOTER_INK, RAIL_HEADER_INK, RAIL_SELECTED_BG, RAIL_TEXT_INK,
        };
        let (cw, ch) = r.cell_px();
        let x = vp.x.saturating_mul(cw);
        let y = vp.y.saturating_mul(ch);
        let w = vp.cols.saturating_mul(cw);
        let h = vp.rows.saturating_mul(ch);
        r.draw_rect_px(x, y, w, h, RAIL_BG);
        r.draw_rect_px(x, y, 1, h, if focused { PANEL_CYAN } else { RAIL_BORDER });
        r.draw_rect_px(x, y, w, 1, RAIL_BORDER);
        r.draw_rect_px(x, y.saturating_add(h.saturating_sub(1)), w, 1, RAIL_BORDER);

        let width = vp.cols.saturating_sub(4).max(1) as usize;
        let row = |r: &mut Renderer, row: u32, text: &str, ink| {
            let text = panels::truncate_to_cells(&Self::mission_safe_text(text), width);
            r.draw_text_row(vp, row, 2, &text, ink);
        };
        let separator = |r: &mut Renderer, row: u32| {
            let line_y =
                vp.y.saturating_add(row)
                    .saturating_mul(ch)
                    .saturating_add(ch.saturating_sub(2));
            r.draw_rect_px(
                x.saturating_add(8),
                line_y,
                w.saturating_sub(16),
                1,
                RAIL_BORDER,
            );
        };

        let layout = mission_rail_layout(vp.rows);
        row(r, layout.header, "MISSIONS", RAIL_HEADER_INK);
        separator(r, layout.separator);
        if layout.new_action < layout.footer {
            row(r, layout.new_action, "+ NEW MISSION   n", RAIL_ACCENT);
        }

        if let Some(error) = &mission.error {
            row(r, layout.list_start, "MISSIONS UNAVAILABLE", PANEL_DANGER);
            if layout.list_start + 1 < layout.footer {
                row(
                    r,
                    layout.list_start + 1,
                    "STORE ERROR — RETRY WITH N",
                    PANEL_SECONDARY,
                );
            }
            if layout.list_start + 2 < layout.footer {
                row(r, layout.list_start + 2, error, PANEL_MUTED);
            }
        } else if mission.missions.is_empty() {
            row(r, layout.list_start, "NO MISSIONS", PANEL_MUTED);
            if layout.list_start + 1 < layout.footer {
                row(
                    r,
                    layout.list_start + 1,
                    "PRESS N TO CREATE ONE",
                    PANEL_SECONDARY,
                );
            }
        } else {
            for index in 0..layout.list_rows {
                let position = mission.scroll + index;
                let Some(entry) = mission.missions.get(position) else {
                    break;
                };
                let selected = mission.selected_id == Some(entry.id);
                let row_number = layout.list_start + index as u32;
                let row_y = vp.y.saturating_add(row_number).saturating_mul(ch);
                if selected {
                    let fill = zet_gpu::renderer::Viewport {
                        x: vp.x,
                        y: vp.y.saturating_add(row_number),
                        cols: vp.cols,
                        rows: 1,
                    };
                    r.draw_fill(fill, RAIL_SELECTED_BG);
                    r.draw_rect_px(
                        x.saturating_add(4),
                        row_y.saturating_add(3),
                        2,
                        ch.saturating_sub(6),
                        RAIL_ACCENT,
                    );
                }
                let label = format!(
                    "{:02}  #{}  {}",
                    position.saturating_add(1),
                    entry.id,
                    entry.title
                );
                row(
                    r,
                    row_number,
                    &label,
                    if selected {
                        RAIL_TEXT_INK
                    } else {
                        PANEL_SECONDARY
                    },
                );
            }
        }
        if layout.footer > 0 {
            separator(r, layout.footer.saturating_sub(1));
        }
        let footer = mission
            .status
            .as_deref()
            .unwrap_or("CTRL+SHIFT+N   SESSIONS");
        row(
            r,
            layout.footer,
            footer,
            if mission.status.is_some() {
                RAIL_ACCENT
            } else {
                RAIL_FOOTER_INK
            },
        );
    }

    fn draw_mission_inspector(
        r: &mut Renderer,
        vp: zet_gpu::renderer::Viewport,
        mission: &MissionState,
        focused: bool,
    ) {
        use zet_gpu::renderer::{
            PANEL_BORDER_STRONG, PANEL_CYAN, PANEL_DANGER, PANEL_INSET, PANEL_MUTED,
            PANEL_SECONDARY, PANEL_TEXT, RAIL_ACCENT, RAIL_TEXT_INK,
        };
        let (cw, ch) = r.cell_px();
        let x = vp.x.saturating_mul(cw);
        let y = vp.y.saturating_mul(ch);
        let w = vp.cols.saturating_mul(cw);
        let h = vp.rows.saturating_mul(ch);
        r.draw_rect_px(x, y, w, h, PANEL_INSET);
        r.draw_rect_px(
            x,
            y,
            1,
            h,
            if focused {
                PANEL_CYAN
            } else {
                PANEL_BORDER_STRONG
            },
        );
        let width = vp.cols.saturating_sub(4).max(1) as usize;
        let row = |r: &mut Renderer, row: u32, text: &str, ink| {
            let text = panels::truncate_to_cells(&Self::mission_safe_text(text), width);
            r.draw_text_row(vp, row, 2, &text, ink);
        };
        let separator = |r: &mut Renderer, row: u32| {
            let line_y =
                vp.y.saturating_add(row)
                    .saturating_mul(ch)
                    .saturating_add(ch.saturating_sub(2));
            r.draw_rect_px(
                x.saturating_add(8),
                line_y,
                w.saturating_sub(16),
                1,
                PANEL_BORDER_STRONG,
            );
        };

        row(r, 1, "MISSION EVIDENCE", RAIL_ACCENT);
        let title = mission
            .selected()
            .map(|m| format!("#{}  {}", m.id, m.title))
            .unwrap_or_else(|| "NO MISSION SELECTED".to_string());
        row(r, 2, &title, RAIL_TEXT_INK);
        separator(r, 3);
        row(r, 4, "USER-LINKED COMMANDS", PANEL_MUTED);

        if mission.links.is_empty() {
            row(r, MISSION_EVIDENCE_START, "NO LINKED COMMANDS", PANEL_MUTED);
            row(
                r,
                MISSION_EVIDENCE_START + 1,
                "TO LINK A COMMAND:",
                PANEL_SECONDARY,
            );
            row(
                r,
                MISSION_EVIDENCE_START + 2,
                "1  CTRL+SHIFT+N  COMMANDS",
                PANEL_SECONDARY,
            );
            row(
                r,
                MISSION_EVIDENCE_START + 3,
                "2  CTRL+SHIFT+I  INSPECTOR",
                PANEL_SECONDARY,
            );
            row(
                r,
                MISSION_EVIDENCE_START + 4,
                "3  SELECT RECORDED COMMAND",
                PANEL_SECONDARY,
            );
            row(
                r,
                MISSION_EVIDENCE_START + 5,
                "4  PRESS M TO LINK",
                RAIL_ACCENT,
            );
            row(
                r,
                MISSION_EVIDENCE_START + 6,
                "5  CTRL+SHIFT+N  EVIDENCE",
                PANEL_SECONDARY,
            );
        } else {
            let visible = mission_evidence_visible_rows_for(vp.rows);
            let end = (mission.link_scroll + visible).min(mission.links.len());
            for (index, link) in mission
                .links
                .iter()
                .enumerate()
                .take(end)
                .skip(mission.link_scroll)
            {
                let row_number = MISSION_EVIDENCE_START
                    + (index - mission.link_scroll) as u32 * MISSION_EVIDENCE_ROW_HEIGHT;
                if row_number + 2 >= vp.rows.saturating_sub(1) {
                    break;
                }
                let row_y = vp.y.saturating_add(row_number).saturating_mul(ch);
                if index == mission.link_sel {
                    let fill = zet_gpu::renderer::Viewport {
                        x: vp.x,
                        y: vp.y.saturating_add(row_number),
                        cols: vp.cols,
                        rows: 3.min(vp.rows.saturating_sub(row_number)),
                    };
                    r.draw_fill(fill, zet_gpu::renderer::RAIL_SELECTED_BG);
                    r.draw_rect_px(
                        x.saturating_add(4),
                        row_y.saturating_add(3),
                        2,
                        ch.saturating_sub(6),
                        RAIL_ACCENT,
                    );
                }
                let prefix = format!("#{}  ", link.block_id);
                let command = link
                    .command
                    .as_deref()
                    .map(|cmd| {
                        panels::labeled_command(
                            link.command_provenance,
                            &Self::mission_safe_text(cmd),
                            width.saturating_sub(prefix.len()),
                        )
                    })
                    .unwrap_or_else(|| "(command unavailable)".to_string());
                row(
                    r,
                    row_number,
                    &format!("{prefix}{command}"),
                    if index == mission.link_sel {
                        RAIL_TEXT_INK
                    } else {
                        PANEL_TEXT
                    },
                );
                row(
                    r,
                    row_number + 1,
                    &format!(
                        "{}   exit {}   {}{}",
                        link.session,
                        link.exit.clone().unwrap_or_else(|| "—".to_string()),
                        link.duration
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "—".to_string()),
                        link.git_branch.tag()
                    ),
                    PANEL_SECONDARY,
                );
                row(
                    r,
                    row_number + 2,
                    &format!(
                        "{}   {}",
                        link.provenance,
                        if link.available {
                            "evidence available"
                        } else {
                            "UNAVAILABLE"
                        }
                    ),
                    if link.available {
                        PANEL_MUTED
                    } else {
                        PANEL_DANGER
                    },
                );
            }
        }
        row(
            r,
            vp.rows.saturating_sub(1),
            "ARROWS SELECT   D UNLINK   ESC TERMINAL",
            PANEL_MUTED,
        );
    }

    fn draw_mission_overlay(
        r: &mut Renderer,
        vp: zet_gpu::renderer::Viewport,
        input: &str,
        error: Option<&str>,
    ) {
        use zet_gpu::renderer::{
            PANEL_BORDER_STRONG, PANEL_CYAN, PANEL_DANGER, PANEL_INSET, PANEL_MUTED,
            PANEL_SECONDARY, RAIL_TEXT_INK,
        };
        let (cw, ch) = r.cell_px();
        // Clamp to the terminal viewport so a narrow window never paints a
        // modal wider or taller than the space it owns.
        let box_cols = vp.cols.saturating_sub(8).clamp(12, 64).min(vp.cols.max(1));
        let box_rows = 8.min(vp.rows.saturating_sub(2)).max(3).min(vp.rows.max(1));
        let box_x = vp.x + (vp.cols.saturating_sub(box_cols)) / 2;
        let box_y = vp.y + (vp.rows.saturating_sub(box_rows)) / 2;
        let px = box_x.saturating_mul(cw);
        let py = box_y.saturating_mul(ch);
        let pw = box_cols.saturating_mul(cw);
        let ph = box_rows.saturating_mul(ch);
        r.draw_rect_px(px, py, pw, ph, PANEL_INSET);
        r.draw_rect_px(px, py, pw, 1, PANEL_BORDER_STRONG);
        r.draw_rect_px(
            px,
            py.saturating_add(ph.saturating_sub(1)),
            pw,
            1,
            PANEL_BORDER_STRONG,
        );
        let box_vp = zet_gpu::renderer::Viewport {
            x: box_x,
            y: box_y,
            cols: box_cols,
            rows: box_rows,
        };
        let width = box_cols.saturating_sub(2).max(1) as usize;
        let row = |r: &mut Renderer, row: u32, text: &str, ink| {
            let text = panels::truncate_to_cells(&Self::mission_safe_text(text), width);
            r.draw_text_row(box_vp, row, 1, &text, ink);
        };
        row(r, 1, "NEW MISSION", PANEL_CYAN);
        row(r, 2, "TITLE", PANEL_MUTED);
        row(r, 3, &format!("{input}_"), RAIL_TEXT_INK);
        if let Some(error) = error {
            row(r, 4, error, PANEL_DANGER);
        } else {
            row(r, 4, "ENTER CREATE   ESC CANCEL", PANEL_SECONDARY);
        }
        row(r, 6, "TEXT IS ISOLATED FROM THE SHELL", PANEL_MUTED);
    }

    fn draw_rail(
        r: &mut Renderer,
        vp: zet_gpu::renderer::Viewport,
        snapshot: &panels::RailSnapshot,
        selected: usize,
        selected_command: Option<i64>,
        hovered_row: Option<u32>,
        focused: bool,
    ) {
        use zet_gpu::renderer::{
            PANEL_BORDER_STRONG, PANEL_CYAN, PANEL_DANGER, PANEL_INSET, PANEL_RED, PANEL_SECONDARY,
            PANEL_TEAL, PANEL_TEXT, PANEL_VIOLET, RAIL_ACCENT, RAIL_ACTIVE_BG, RAIL_BORDER,
            RAIL_DIM_INK, RAIL_FOCUS, RAIL_FOOTER_BG, RAIL_FOOTER_INK, RAIL_HEADER_INK,
            RAIL_HOVER_BG, RAIL_SELECTED_BG, RAIL_TEXT_INK,
        };
        let (cw, ch) = r.cell_px();
        let origin_x = vp.x.saturating_mul(cw);
        let origin_y = vp.y.saturating_mul(ch);
        let rail_w = vp.cols.saturating_mul(cw);
        let rail_h = vp.rows.saturating_mul(ch);

        // Architectural chamfered frame for Mission Rail (cut top-left and cut bottom-left)
        r.draw_chamfered_panel_px(
            origin_x.saturating_add(2),
            origin_y.saturating_add(2),
            rail_w.saturating_sub(4),
            rail_h.saturating_sub(4),
            10,
            zet_gpu::renderer::RAIL_BG,
            RAIL_BORDER,
        );
        r.draw_rect_px(
            origin_x,
            origin_y,
            if focused { 2 } else { 1 },
            rail_h,
            if focused {
                RAIL_FOCUS
            } else {
                PANEL_BORDER_STRONG
            },
        );

        // Precision corner brackets on the chamfered cuts
        r.draw_line_px(
            origin_x as f32 + 2.0,
            origin_y as f32 + 12.0,
            origin_x as f32 + 12.0,
            origin_y as f32 + 2.0,
            2.0,
            if focused {
                PANEL_CYAN
            } else {
                PANEL_BORDER_STRONG
            },
        );
        r.draw_line_px(
            origin_x as f32 + 2.0,
            origin_y as f32 + rail_h as f32 - 12.0,
            origin_x as f32 + 12.0,
            origin_y as f32 + rail_h as f32 - 2.0,
            2.0,
            if focused {
                PANEL_CYAN
            } else {
                PANEL_BORDER_STRONG
            },
        );

        // Vertical indexed spine connecting sections 01..04
        let spine_x = origin_x.saturating_add(14);
        r.draw_rect_px(
            spine_x,
            origin_y.saturating_add(ch),
            1,
            rail_h.saturating_sub(ch * 2),
            PANEL_BORDER_STRONG,
        );

        // Content viewport (leaving 1 column for border)
        let content_cols = vp.cols.saturating_sub(1).max(1);
        let content = zet_gpu::renderer::Viewport {
            x: vp.x,
            y: vp.y,
            cols: content_cols,
            rows: vp.rows,
        };
        let divider_x = (vp.x + vp.cols.saturating_sub(1)) * cw;
        r.draw_rect_px(divider_x, origin_y, 2, rail_h, RAIL_BORDER);

        let rows = panels::rail_rows(vp.rows, snapshot.sessions.len(), snapshot.commands.len());
        let footer_row = vp.rows.saturating_sub(1);
        let resources_row = rows
            .iter()
            .enumerate()
            .take(footer_row as usize)
            .rev()
            .find_map(|(row, kind)| {
                (row >= 4 && matches!(kind, panels::RailRow::Empty)).then_some(row as u32)
            });

        for (row, kind) in rows.into_iter().enumerate() {
            let row = row as u32;
            let node_y = origin_y + row * ch + ch / 2;
            match kind {
                panels::RailRow::Header => {
                    r.draw_status_dot_px(spine_x, node_y, 3, RAIL_ACCENT, None);
                    Self::draw_indexed_section(
                        r,
                        content,
                        row,
                        "01",
                        "WORKSPACE",
                        RAIL_ACCENT,
                        RAIL_HEADER_INK,
                    );
                }
                panels::RailRow::Mode => {
                    Self::draw_ui_row(r, content, row, 4, "CWD", UI_META, PANEL_CYAN);
                    let ws_path = if snapshot.footer.is_empty() {
                        "/tmp"
                    } else {
                        &snapshot.footer
                    };
                    Self::draw_ui_row(
                        r,
                        content,
                        row,
                        8,
                        &panels::truncate_to_cells(
                            ws_path,
                            content_cols.saturating_sub(9) as usize,
                        ),
                        UI_BODY,
                        PANEL_SECONDARY,
                    );
                }
                panels::RailRow::SessionsHeader => {
                    r.draw_status_dot_px(spine_x, node_y, 3, RAIL_ACCENT, None);
                    Self::draw_indexed_section(
                        r,
                        content,
                        row,
                        "02",
                        "SESSIONS",
                        RAIL_ACCENT,
                        RAIL_HEADER_INK,
                    );
                    let count = snapshot.sessions.len().to_string();
                    let count_col = content_cols.saturating_sub(panels::text_cells(&count) as u32);
                    if count_col > 4 {
                        Self::draw_ui_row(
                            r,
                            content,
                            row,
                            count_col,
                            &count,
                            UI_META,
                            RAIL_DIM_INK,
                        );
                    }
                }
                panels::RailRow::Session(index) => {
                    let Some(session) = snapshot.sessions.get(index) else {
                        continue;
                    };
                    let is_active = index == snapshot.active;
                    let is_selected = index == selected;
                    let is_hovered = hovered_row
                        .is_some_and(|hover| hover == row || hover == row.saturating_add(1));

                    let card_border = if is_selected || is_hovered {
                        PANEL_VIOLET
                    } else if is_active {
                        PANEL_BORDER_STRONG
                    } else {
                        RAIL_BORDER
                    };
                    let card_fill = if is_selected {
                        RAIL_SELECTED_BG
                    } else if is_hovered {
                        RAIL_HOVER_BG
                    } else if is_active {
                        RAIL_ACTIVE_BG
                    } else {
                        PANEL_INSET
                    };

                    if is_active || is_selected || is_hovered {
                        Self::draw_panel_card(r, vp, row, 2, card_fill, card_border);
                    }

                    if is_active || is_selected {
                        r.draw_rect_px(
                            origin_x.saturating_add(4),
                            origin_y
                                .saturating_add(row.saturating_mul(ch))
                                .saturating_add(4),
                            3,
                            ch.saturating_mul(2).saturating_sub(8),
                            if is_selected {
                                PANEL_VIOLET
                            } else {
                                PANEL_CYAN
                            },
                        );
                    }

                    let index_ink = if is_active {
                        PANEL_CYAN
                    } else if is_selected {
                        PANEL_VIOLET
                    } else {
                        RAIL_DIM_INK
                    };
                    Self::draw_ui_row(
                        r,
                        content,
                        row,
                        3,
                        &format!("{:02}", session.index),
                        UI_META,
                        index_ink,
                    );

                    if is_active {
                        let dot_x = origin_x
                            .saturating_add(content_cols.saturating_mul(cw))
                            .saturating_sub(cw / 2 + 4);
                        r.draw_status_dot_px(
                            dot_x,
                            node_y,
                            4,
                            PANEL_CYAN,
                            Some(PANEL_BORDER_STRONG),
                        );
                    }

                    let name_budget = content_cols.saturating_sub(7);
                    let name = panels::truncate_to_cells(&session.cwd_tail, name_budget as usize);
                    let name_ink = if is_active {
                        PANEL_CYAN
                    } else if is_selected {
                        PANEL_TEXT
                    } else {
                        RAIL_TEXT_INK
                    };
                    Self::draw_ui_row(r, content, row, 6, &name, UI_SESSION, name_ink);

                    if row + 1 < vp.rows {
                        let detail_cols = content_cols.saturating_sub(6);
                        let state_text = if session.state == "exited" && session.exit != "—" {
                            format!("exit {}", session.exit)
                        } else {
                            session.state.clone()
                        };
                        let (state, path) =
                            panels::format_session_detail(&state_text, &session.cwd, detail_cols);
                        if !state.is_empty() {
                            let state_ink = if session.state == "running" {
                                PANEL_TEAL
                            } else if session.state == "exited" {
                                PANEL_RED
                            } else if is_active {
                                PANEL_CYAN
                            } else {
                                RAIL_DIM_INK
                            };
                            Self::draw_ui_row(r, content, row + 1, 6, &state, UI_META, state_ink);
                        }
                        if !path.is_empty() {
                            let state_cells = panels::text_cells(&state) as u32;
                            Self::draw_ui_row(
                                r,
                                content,
                                row + 1,
                                6 + state_cells + 1,
                                &path,
                                UI_META,
                                RAIL_DIM_INK,
                            );
                        }
                    }
                }
                panels::RailRow::SessionDetail(_) => {}
                panels::RailRow::CommandsHeader => {
                    r.draw_status_dot_px(spine_x, node_y, 3, RAIL_ACCENT, None);
                    Self::draw_indexed_section(
                        r,
                        content,
                        row,
                        "03",
                        "COMMAND LEDGER",
                        RAIL_ACCENT,
                        RAIL_HEADER_INK,
                    );
                    let count = snapshot.commands.len().to_string();
                    let count_col = content_cols.saturating_sub(panels::text_cells(&count) as u32);
                    if count_col > 4 {
                        Self::draw_ui_row(
                            r,
                            content,
                            row,
                            count_col,
                            &count,
                            UI_META,
                            RAIL_DIM_INK,
                        );
                    }
                }
                panels::RailRow::Command(index) => {
                    if let Some(command) = snapshot.commands.get(index) {
                        let failed =
                            panels::status_tone(command.exit_status) == panels::StatusTone::Failure;
                        let selected_command_row = selected_command == Some(command.id);
                        let hovered_command_row = hovered_row
                            .is_some_and(|hover| hover == row || hover == row.saturating_add(1));

                        if selected_command_row || hovered_command_row {
                            Self::draw_panel_card(
                                r,
                                vp,
                                row,
                                panels::COMMAND_CARD_ROWS as u32,
                                if selected_command_row {
                                    RAIL_SELECTED_BG
                                } else {
                                    RAIL_HOVER_BG
                                },
                                PANEL_BORDER_STRONG,
                            );
                        }

                        if selected_command_row {
                            r.draw_rect_px(
                                origin_x.saturating_add(4),
                                origin_y
                                    .saturating_add(row.saturating_mul(ch))
                                    .saturating_add(4),
                                3,
                                ch.saturating_mul(panels::COMMAND_CARD_ROWS as u32)
                                    .saturating_sub(8),
                                if failed {
                                    PANEL_RED
                                } else if focused {
                                    PANEL_CYAN
                                } else {
                                    PANEL_VIOLET
                                },
                            );
                        }

                        let line_ink = if selected_command_row {
                            PANEL_TEXT
                        } else {
                            RAIL_TEXT_INK
                        };
                        let index_ink = if selected_command_row {
                            if failed {
                                PANEL_RED
                            } else {
                                PANEL_CYAN
                            }
                        } else {
                            RAIL_DIM_INK
                        };
                        Self::draw_ui_row(
                            r,
                            content,
                            row,
                            2,
                            &format!("{:02}", index + 1),
                            UI_META,
                            index_ink,
                        );
                        let command_text = command.summary(content_cols.saturating_sub(5) as usize);
                        Self::draw_ui_row(r, content, row, 5, &command_text, UI_BODY, line_ink);
                    }
                }
                panels::RailRow::CommandDetail(index) => {
                    if let Some(command) = snapshot.commands.get(index) {
                        let tone = panels::status_tone(command.exit_status);
                        let selected_command_row = selected_command == Some(command.id);
                        let status_ink =
                            panels::rail_command_status_ink(tone, selected_command_row);
                        if tone == panels::StatusTone::Failure {
                            r.draw_status_dot_px(
                                origin_x + cw * 2 + 2,
                                node_y,
                                if selected_command_row { 5 } else { 4 },
                                PANEL_RED,
                                Some(PANEL_DANGER),
                            );
                        } else {
                            r.draw_status_dot_px(
                                origin_x + cw * 2 + 2,
                                node_y,
                                if selected_command_row { 4 } else { 3 },
                                panels::status_color(tone),
                                None,
                            );
                        }
                        let (exit_col, duration_col) = panels::rail_command_detail_columns(
                            content_cols,
                            &command.exit_status.to_string(),
                            &command.duration,
                        );
                        let exit_text = format!("exit {}", command.exit_status);
                        Self::draw_ui_row(
                            r, content, row, exit_col, &exit_text, UI_META, status_ink,
                        );
                        if let Some(duration_col) = duration_col {
                            Self::draw_ui_row(
                                r,
                                content,
                                row,
                                duration_col,
                                &command.duration,
                                UI_META,
                                if selected_command_row {
                                    PANEL_SECONDARY
                                } else {
                                    RAIL_DIM_INK
                                },
                            );
                        }
                    }
                }
                panels::RailRow::Footer => {
                    r.draw_fill(
                        zet_gpu::renderer::Viewport {
                            x: vp.x,
                            y: vp.y + row,
                            cols: content_cols,
                            rows: 1,
                        },
                        RAIL_FOOTER_BG,
                    );
                    let footer =
                        panels::format_footer(&snapshot.footer, content_cols.saturating_sub(1));
                    Self::draw_ui_row(r, content, row, 1, &footer, UI_META, RAIL_FOOTER_INK);
                }
                panels::RailRow::Empty => {}
            }
        }

        if let Some(row) = resources_row {
            r.draw_status_dot_px(spine_x, origin_y + row * ch + ch / 2, 3, RAIL_ACCENT, None);
            Self::draw_indexed_section(
                r,
                content,
                row,
                "04",
                "RESOURCES",
                RAIL_ACCENT,
                RAIL_HEADER_INK,
            );
            let empty_label = "NO SOURCES";
            let empty_col = content_cols.saturating_sub(panels::text_cells(empty_label) as u32 + 1);
            if empty_col > 16 {
                Self::draw_ui_row(
                    r,
                    content,
                    row,
                    empty_col,
                    empty_label,
                    UI_META,
                    RAIL_DIM_INK,
                );
            }
            if row.saturating_add(1) < footer_row {
                Self::draw_ui_row(
                    r,
                    content,
                    row + 1,
                    4,
                    "— NO CONFIGURED SOURCES",
                    UI_META,
                    RAIL_DIM_INK,
                );
            }
        }

        if focused {
            let fx = origin_x.saturating_add(2);
            let fy = origin_y.saturating_add(2);
            let fw = rail_w.saturating_sub(4);
            let fh = rail_h.saturating_sub(4);
            r.draw_rect_px(fx, fy, 2, fh, RAIL_FOCUS);
            r.draw_rect_px(
                fx.saturating_add(fw.saturating_sub(2)),
                fy,
                2,
                fh,
                RAIL_FOCUS,
            );
            r.draw_rect_px(fx, fy, fw, 2, RAIL_FOCUS);
            r.draw_rect_px(
                fx,
                fy.saturating_add(fh.saturating_sub(2)),
                fw,
                2,
                RAIL_FOCUS,
            );
        }
    }

    fn draw_instrument_surface(
        r: &mut Renderer,
        vp: zet_gpu::renderer::Viewport,
        row: u32,
        rows: u32,
        fill: zet_gpu::quad::Rgba,
        border: zet_gpu::quad::Rgba,
        cut: u32,
    ) {
        let (cw, ch) = r.cell_px();
        let x = vp.x.saturating_mul(cw).saturating_add(4);
        let y =
            vp.y.saturating_add(row)
                .saturating_mul(ch)
                .saturating_add(2);
        let width = vp.cols.saturating_mul(cw).saturating_sub(8);
        let height = rows.saturating_mul(ch).saturating_sub(4);
        if width >= 6 && height >= 6 {
            r.draw_chamfered_panel_px(x, y, width, height, cut, fill, border);
        }
    }

    fn draw_evidence_command_header(
        r: &mut Renderer,
        vp: zet_gpu::renderer::Viewport,
        row: u32,
        failed: bool,
        focused: bool,
    ) {
        use zet_gpu::renderer::{
            PANEL_BORDER_STRONG, PANEL_CYAN, PANEL_INSET, PANEL_RAISED, PANEL_RED, PANEL_VIOLET,
        };

        let (cw, ch) = r.cell_px();
        let x = vp.x.saturating_mul(cw).saturating_add(10);
        let y =
            vp.y.saturating_add(row)
                .saturating_mul(ch)
                .saturating_add(2);
        let width = vp.cols.saturating_mul(cw).saturating_sub(20);
        let height = ch.saturating_sub(4);
        if width < 20 || height < 8 {
            return;
        }
        let seam = if failed {
            PANEL_RED
        } else if focused {
            PANEL_CYAN
        } else {
            PANEL_VIOLET
        };
        r.draw_chamfered_panel_px(x, y, width, height, 7, PANEL_INSET, PANEL_BORDER_STRONG);
        r.draw_rect_px(
            x.saturating_add(5),
            y.saturating_add(6),
            3,
            height.saturating_sub(12).max(2),
            seam,
        );
        r.draw_rect_px(
            x.saturating_add(width.saturating_sub(5)),
            y.saturating_add(7),
            1,
            height.saturating_sub(14).max(1),
            if failed { PANEL_RED } else { PANEL_RAISED },
        );
    }

    fn draw_evidence_divider(
        r: &mut Renderer,
        vp: zet_gpu::renderer::Viewport,
        row: u32,
        color: zet_gpu::quad::Rgba,
    ) {
        let (cw, ch) = r.cell_px();
        let x = vp.x.saturating_mul(cw).saturating_add(12);
        let y =
            vp.y.saturating_add(row)
                .saturating_mul(ch)
                .saturating_sub(1);
        let width = vp.cols.saturating_mul(cw).saturating_sub(24);
        if width > 8 {
            r.draw_rect_px(x, y, width, 1, color);
        }
    }

    fn draw_evidence_group_heading(
        r: &mut Renderer,
        vp: zet_gpu::renderer::Viewport,
        row: u32,
        title: &str,
        ink: zet_gpu::quad::Rgba,
    ) {
        if row >= vp.rows {
            return;
        }
        Self::draw_ui_row(r, vp, row, 2, title, UI_SECTION, ink);
        Self::draw_evidence_divider(r, vp, row + 1, zet_gpu::renderer::PANEL_BORDER);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_agents_inspector(
        r: &mut Renderer,
        vp: zet_gpu::renderer::Viewport,
        agent_snapshot: Option<zet_agent_observe::AgentObservationSnapshot>,
        list_offset: usize,
        selected_id: Option<i64>,
        hovered_row: Option<u32>,
        focused: bool,
        expanded: bool,
        detail_offset: usize,
        evidence_open: bool,
        evidence: Option<&panels::AgentRecordedEvidence>,
        evidence_offset: usize,
    ) {
        use zet_gpu::renderer::{PANEL_CYAN, PANEL_MUTED, PANEL_RED, PANEL_SECONDARY, PANEL_TEXT};
        if vp.rows == 0 {
            return;
        }
        let (cw, ch) = r.cell_px();
        let origin_x = vp.x.saturating_mul(cw);
        let origin_y = vp.y.saturating_mul(ch);
        let count = agent_snapshot
            .as_ref()
            .map(|s| s.observations.len())
            .unwrap_or(0);
        let layout = panels::agent_inspector_layout(vp.rows, count, list_offset);

        Self::draw_ui_row(
            r,
            vp,
            3,
            2,
            "CANDIDATE EVIDENCE, NOT VERIFIED STATE",
            UI_META,
            PANEL_MUTED,
        );
        let (hint_col, hint) = panels::agent_shortcut_hint(vp.cols);
        if hint_col == 2 {
            Self::draw_ui_row(r, vp, 4, hint_col, hint, UI_META, PANEL_MUTED);
        } else {
            Self::draw_ui_row(
                r,
                vp,
                4,
                2,
                "RECORDED COMMAND CANDIDATES",
                UI_META,
                PANEL_MUTED,
            );
            Self::draw_ui_row(r, vp, 4, hint_col, hint, UI_META, PANEL_MUTED);
        }

        let snap = match agent_snapshot {
            Some(s) => s,
            None => {
                Self::draw_ui_row(r, vp, 5, 2, "NO OBSERVATION STORE", UI_BODY, PANEL_MUTED);
                Self::draw_ui_row(
                    r,
                    vp,
                    6,
                    2,
                    "RECORDING UNAVAILABLE",
                    UI_META,
                    PANEL_SECONDARY,
                );
                return;
            }
        };

        if evidence_open {
            let evidence_layout =
                panels::agent_evidence_layout(vp.rows, vp.cols, evidence, evidence_offset);
            for evidence_row in &evidence_layout.rows {
                if evidence_row.row >= vp.rows {
                    continue;
                }
                let (font, ink) = match evidence_row.kind {
                    panels::AgentEvidenceRowKind::Title => (UI_HEADER, PANEL_TEXT),
                    panels::AgentEvidenceRowKind::Command => (UI_BODY, PANEL_TEXT),
                    panels::AgentEvidenceRowKind::Session
                    | panels::AgentEvidenceRowKind::Exit
                    | panels::AgentEvidenceRowKind::Duration
                    | panels::AgentEvidenceRowKind::Cwd => (UI_META, PANEL_SECONDARY),
                    panels::AgentEvidenceRowKind::Output => (UI_BODY, PANEL_MUTED),
                    panels::AgentEvidenceRowKind::EmptyOutput
                    | panels::AgentEvidenceRowKind::Unavailable => (UI_META, PANEL_MUTED),
                    panels::AgentEvidenceRowKind::More => (UI_META, PANEL_MUTED),
                    panels::AgentEvidenceRowKind::Truncated => (UI_META, PANEL_RED),
                    panels::AgentEvidenceRowKind::Footer => (UI_META, PANEL_MUTED),
                    panels::AgentEvidenceRowKind::Notice => (UI_META, PANEL_SECONDARY),
                };
                Self::draw_ui_row(r, vp, evidence_row.row, 2, &evidence_row.text, font, ink);
            }
            let _ = (
                selected_id,
                hovered_row,
                focused,
                origin_x,
                origin_y,
                expanded,
                detail_offset,
            );
            return;
        }

        if snap.observations.is_empty() {
            Self::draw_ui_row(
                r,
                vp,
                5,
                2,
                "NO OBSERVED AGENT COMMANDS",
                UI_BODY,
                PANEL_MUTED,
            );
            Self::draw_ui_row(
                r,
                vp,
                6,
                2,
                "NO RECORDED EVIDENCE LOSSES",
                UI_META,
                PANEL_SECONDARY,
            );
        } else if expanded {
            if let Some(sel_id) = selected_id {
                if let Some(obs) = snap.observations.iter().find(|o| o.id().0 as i64 == sel_id) {
                    let lines = panels::agent_detail_lines(obs);
                    let start = layout.list_start;
                    Self::draw_ui_row(r, vp, start, 2, "SELECTED EVIDENCE", UI_META, PANEL_MUTED);
                    let mut row = start + 1;
                    let visible_rows =
                        layout.warning_row.saturating_sub(layout.list_start) as usize;
                    for line in lines.iter().skip(detail_offset) {
                        if row >= layout.warning_row {
                            break;
                        }
                        if (row - (start + 1)) as usize >= visible_rows.saturating_sub(1) {
                            break;
                        }
                        if row < vp.rows {
                            Self::draw_ui_row(
                                r,
                                vp,
                                row,
                                2,
                                &panels::truncate_to_cells(
                                    line,
                                    vp.cols.saturating_sub(4) as usize,
                                ),
                                UI_BODY,
                                PANEL_TEXT,
                            );
                        }
                        row += 1;
                    }
                    if row < layout.warning_row {
                        Self::draw_ui_row(
                            r,
                            vp,
                            layout.warning_row.saturating_sub(1),
                            2,
                            "ENTER COLLAPSE",
                            UI_META,
                            PANEL_MUTED,
                        );
                    }
                }
            }
        } else {
            let mut row = layout.list_start;
            for obs in snap
                .observations
                .iter()
                .skip(list_offset)
                .take(layout.visible_observations)
            {
                let label = format!("{}  LAUNCH CANDIDATE", obs.agent().as_str().to_uppercase());
                let ink = if selected_id == Some(obs.id().0 as i64) {
                    PANEL_CYAN
                } else {
                    PANEL_TEXT
                };
                if row < vp.rows {
                    Self::draw_ui_row(r, vp, row, 2, &label, UI_BODY, ink);
                }
                row = row.saturating_add(1);
                if row >= layout.list_end {
                    break;
                }
            }
            if let Some(sel_id) = selected_id {
                if let Some(obs) = snap.observations.iter().find(|o| o.id().0 as i64 == sel_id) {
                    if let Some(detail_start) = layout.detail_start {
                        Self::draw_ui_row(
                            r,
                            vp,
                            detail_start,
                            2,
                            "OBSERVED EVIDENCE",
                            UI_META,
                            PANEL_MUTED,
                        );
                        Self::draw_ui_row(
                            r,
                            vp,
                            detail_start + 1,
                            2,
                            &panels::truncate_to_cells(
                                &format!("AGENT: {}", obs.agent().as_str()),
                                vp.cols.saturating_sub(4) as usize,
                            ),
                            UI_BODY,
                            PANEL_TEXT,
                        );
                        let source = match obs.source() {
                            zet_agent_observe::EvidenceSource::RecordedCommand => {
                                "SOURCE: RECORDED COMMAND"
                            }
                            zet_agent_observe::EvidenceSource::CommandText => {
                                "SOURCE: COMMAND TEXT"
                            }
                            _ => "SOURCE: UNSUPPORTED",
                        };
                        Self::draw_ui_row(
                            r,
                            vp,
                            detail_start + 2,
                            2,
                            &panels::truncate_to_cells(source, vp.cols.saturating_sub(4) as usize),
                            UI_META,
                            PANEL_SECONDARY,
                        );
                        Self::draw_ui_row(
                            r,
                            vp,
                            detail_start + 3,
                            2,
                            &panels::truncate_to_cells(
                                &format!("SESSION: {}", obs.session().as_str()),
                                vp.cols.saturating_sub(4) as usize,
                            ),
                            UI_META,
                            PANEL_SECONDARY,
                        );
                    }
                }
            }
        }

        let lim_row = layout.warning_row;
        let labels = panels::agent_evidence_limitations(
            snap.dropped,
            snap.recorded_dropped,
            snap.recorded_loss_complete,
            snap.recorded_persistence_failures,
            snap.recorded_delivery_incomplete,
            snap.conflict_status,
        );
        if !labels.is_empty() && lim_row < vp.rows {
            let joined = labels.join(" | ");
            Self::draw_ui_row(
                r,
                vp,
                lim_row,
                2,
                &panels::truncate_to_cells(&joined, vp.cols.saturating_sub(4) as usize),
                UI_META,
                PANEL_RED,
            );
        }
        let _ = (
            selected_id,
            hovered_row,
            focused,
            origin_x,
            origin_y,
            expanded,
        );
    }
    #[allow(clippy::too_many_arguments)]
    fn draw_timeline_inspector(
        r: &mut Renderer,
        vp: zet_gpu::renderer::Viewport,
        displayed_commands: &[panels::CommandRow],
        availability: panels::TimelineAvailability,
        selected_id: Option<i64>,
        output: Option<&str>,
        output_truncated: bool,
        expanded: bool,
        hovered_row: Option<u32>,
        focused: bool,
    ) {
        use zet_gpu::renderer::{
            PANEL_BG, PANEL_BORDER, PANEL_BORDER_STRONG, PANEL_CYAN, PANEL_MUTED, PANEL_RAISED,
            PANEL_RED, PANEL_SECONDARY, PANEL_TEXT, PANEL_VIOLET,
        };
        if vp.rows == 0 {
            return;
        }
        let _ = focused;
        let (cw, ch) = r.cell_px();
        let origin_x = vp.x.saturating_mul(cw);
        let origin_y = vp.y.saturating_mul(ch);
        if vp.rows > 3 {
            r.draw_fill(
                zet_gpu::renderer::Viewport {
                    x: vp.x,
                    y: vp.y.saturating_add(3),
                    cols: vp.cols,
                    rows: vp.rows.saturating_sub(3),
                },
                PANEL_BG,
            );
        }

        if vp.rows > 4 {
            Self::draw_ui_row(r, vp, 3, 2, "SOURCE", UI_META, PANEL_MUTED);
            Self::draw_ui_row(
                r,
                vp,
                3,
                12.min(vp.cols.saturating_sub(1)),
                "RECORDED BLOCKS",
                UI_BODY,
                PANEL_SECONDARY,
            );
            Self::draw_ui_row(r, vp, 4, 2, "ORDER", UI_META, PANEL_MUTED);
            Self::draw_ui_row(
                r,
                vp,
                4,
                12.min(vp.cols.saturating_sub(1)),
                "DATABASE INSERTION",
                UI_BODY,
                PANEL_SECONDARY,
            );
        }

        let activity_header = 5u32;
        if activity_header < vp.rows {
            Self::draw_ui_row(
                r,
                vp,
                activity_header,
                2,
                "OBSERVED WORK",
                UI_SECTION,
                PANEL_VIOLET,
            );
            let count = displayed_commands.len().to_string();
            let count_col = vp
                .cols
                .saturating_sub(panels::text_cells(&count) as u32 + 2);
            if count_col > 2 {
                Self::draw_ui_row(
                    r,
                    vp,
                    activity_header,
                    count_col,
                    &count,
                    UI_META,
                    PANEL_MUTED,
                );
            }
        }

        let layout = panels::timeline_layout(vp.rows, displayed_commands.len(), expanded);
        let selected =
            selected_id.and_then(|id| displayed_commands.iter().find(|cmd| cmd.id == id));

        // The shared display model owns the measured columns and truncation.
        // Nothing outside the visible list is ever painted or selectable.
        for model in panels::timeline_display_rows(displayed_commands, vp.rows, expanded, vp.cols) {
            let row = model.row;
            if row >= vp.rows {
                break;
            }
            let Some(command) = displayed_commands.get(model.position) else {
                break;
            };
            let is_selected = selected_id == Some(command.id);
            let hovered = hovered_row == Some(row);
            if is_selected || hovered {
                Self::draw_panel_card(r, vp, row, 1, PANEL_RAISED, PANEL_BORDER_STRONG);
            }
            if vp.cols >= 3 {
                r.draw_status_dot_px(
                    origin_x.saturating_add(14),
                    origin_y
                        .saturating_add(row.saturating_mul(ch))
                        .saturating_add(ch / 2),
                    if is_selected { 4 } else { 2 },
                    panels::status_color(panels::status_tone(command.exit_status)),
                    None,
                );
            }
            if is_selected && vp.cols >= 4 {
                r.draw_rect_px(
                    origin_x.saturating_add(5),
                    origin_y
                        .saturating_add(row.saturating_mul(ch))
                        .saturating_add(5),
                    2,
                    ch.saturating_sub(10),
                    if model.failed { PANEL_RED } else { PANEL_CYAN },
                );
            }
            Self::draw_ui_row(
                r,
                vp,
                row,
                panels::TIMELINE_INDEX_COL,
                &model.index_label,
                UI_META,
                if is_selected { PANEL_CYAN } else { PANEL_MUTED },
            );
            Self::draw_ui_row(
                r,
                vp,
                row,
                panels::TIMELINE_BADGE_COL,
                &model.session_badge,
                UI_META,
                if is_selected { PANEL_CYAN } else { PANEL_MUTED },
            );
            if !model.command_text.is_empty() {
                Self::draw_ui_row(
                    r,
                    vp,
                    row,
                    model.command_col,
                    &model.command_text,
                    UI_BODY,
                    if is_selected {
                        PANEL_TEXT
                    } else {
                        PANEL_SECONDARY
                    },
                );
            }
            if let (Some(status), Some(status_col)) =
                (model.status_text.as_deref(), model.status_col)
            {
                if status_col > model.command_col {
                    Self::draw_ui_row(
                        r,
                        vp,
                        row,
                        status_col,
                        status,
                        UI_META,
                        panels::status_color(panels::status_tone(command.exit_status)),
                    );
                }
            }
        }

        if displayed_commands.is_empty() {
            if let Some(row) = panels::timeline_empty_row(vp.rows) {
                Self::draw_ui_row(
                    r,
                    vp,
                    row,
                    2,
                    availability.empty_message(),
                    UI_BODY,
                    if availability == panels::TimelineAvailability::Unavailable {
                        PANEL_RED
                    } else {
                        PANEL_MUTED
                    },
                );
            }
        }

        // Compact selected-event preview. Exit code and duration live here
        // when a narrow row spends its cells on the command.
        if let Some(preview_start) = layout.preview_start {
            let (label, hint) = panels::timeline_preview_heading(vp.cols, expanded);
            Self::draw_ui_row(r, vp, preview_start, 2, label, UI_SECTION, PANEL_VIOLET);
            if let Some((hint, hint_col)) = hint {
                Self::draw_ui_row(r, vp, preview_start, hint_col, hint, UI_META, PANEL_MUTED);
            }
            let content = preview_start.saturating_add(1);
            if let Some(command) = selected {
                if content < vp.rows {
                    Self::draw_ui_row(
                        r,
                        vp,
                        content,
                        2,
                        &command.labeled_command(vp.cols.saturating_sub(4) as usize),
                        UI_COMMAND,
                        PANEL_TEXT,
                    );
                }
                if content.saturating_add(1) < layout.footer_row {
                    Self::draw_ui_row(
                        r,
                        vp,
                        content.saturating_add(1),
                        2,
                        &panels::truncate_to_cells(
                            &format!("SESSION {}", command.session),
                            vp.cols.saturating_sub(3) as usize,
                        ),
                        UI_META,
                        PANEL_SECONDARY,
                    );
                }
                if content.saturating_add(2) < layout.footer_row {
                    Self::draw_ui_row(
                        r,
                        vp,
                        content.saturating_add(2),
                        2,
                        &panels::truncate_to_cells(
                            &format!(
                                "EXIT {}  {}{}",
                                command.exit_status,
                                command.duration,
                                command.git_branch.tag()
                            ),
                            vp.cols.saturating_sub(4) as usize,
                        ),
                        UI_META,
                        panels::status_color(panels::status_tone(command.exit_status)),
                    );
                }
                let output_start = content.saturating_add(3);
                let capacity = layout.footer_row.saturating_sub(output_start) as usize;
                if capacity > 0 {
                    if let Some(text) = output {
                        if text.is_empty() {
                            Self::draw_ui_row(
                                r,
                                vp,
                                output_start,
                                2,
                                "EMPTY OUTPUT",
                                UI_OUTPUT,
                                PANEL_MUTED,
                            );
                        } else {
                            let lines: Vec<&str> = text.lines().collect();
                            let more = lines.len() > capacity || output_truncated;
                            let body_capacity = if more && capacity > 1 {
                                capacity - 1
                            } else {
                                capacity
                            };
                            let mut rendered = 0usize;
                            for line in lines.iter().take(body_capacity) {
                                Self::draw_ui_row(
                                    r,
                                    vp,
                                    output_start.saturating_add(rendered as u32),
                                    2,
                                    &panels::truncate_to_cells(
                                        line,
                                        vp.cols.saturating_sub(4) as usize,
                                    ),
                                    UI_OUTPUT,
                                    PANEL_TEXT,
                                );
                                rendered += 1;
                            }
                            if rendered == 0 {
                                if let Some(line) = lines.first() {
                                    Self::draw_ui_row(
                                        r,
                                        vp,
                                        output_start,
                                        2,
                                        &panels::truncate_to_cells(
                                            line,
                                            vp.cols.saturating_sub(4) as usize,
                                        ),
                                        UI_OUTPUT,
                                        PANEL_TEXT,
                                    );
                                }
                            }
                            if more && capacity > 1 {
                                Self::draw_ui_row(
                                    r,
                                    vp,
                                    output_start.saturating_add(body_capacity as u32),
                                    2,
                                    if output_truncated {
                                        "... PREVIEW TRUNCATED"
                                    } else {
                                        "... MORE OUTPUT"
                                    },
                                    UI_META,
                                    if output_truncated {
                                        PANEL_RED
                                    } else {
                                        PANEL_MUTED
                                    },
                                );
                            }
                        }
                    } else {
                        Self::draw_ui_row(
                            r,
                            vp,
                            output_start,
                            2,
                            "OUTPUT UNAVAILABLE",
                            UI_OUTPUT,
                            PANEL_RED,
                        );
                    }
                }
            } else if content < layout.footer_row {
                Self::draw_ui_row(
                    r,
                    vp,
                    content,
                    2,
                    "SELECT AN OBSERVED COMMAND",
                    UI_COMMAND,
                    PANEL_SECONDARY,
                );
            }
        }

        let provenance_row = layout.footer_row;
        if provenance_row < vp.rows {
            Self::draw_evidence_divider(r, vp, provenance_row, PANEL_BORDER);
            Self::draw_ui_row(r, vp, provenance_row, 2, "PROVENANCE", UI_META, PANEL_MUTED);
            let provenance = selected
                .map(|command| format!("RECORDED / SESSION {}", command.session))
                .unwrap_or_else(|| "NO RECORDED COMMAND SELECTED".to_string());
            let hint_col = panels::inspector_evidence_hint_col(vp.cols);
            let provenance_width = hint_col
                .map(|col| col.saturating_sub(14) as usize)
                .unwrap_or_else(|| vp.cols.saturating_sub(14) as usize)
                .max(1);
            Self::draw_ui_row(
                r,
                vp,
                provenance_row,
                13,
                &panels::truncate_to_cells(&provenance, provenance_width),
                UI_META,
                PANEL_SECONDARY,
            );
            if let Some(hint_col) = hint_col {
                Self::draw_ui_row(
                    r,
                    vp,
                    provenance_row,
                    hint_col,
                    panels::INSPECTOR_EVIDENCE_HINT,
                    UI_META,
                    PANEL_MUTED,
                );
            }
        }
    }

    /// Render the Inspector as an evidence detail surface. The command index
    /// remains a compact navigation aid for the existing P3-A1 keyboard and
    /// mouse contract, while the selected command and bounded output own the
    /// visual weight of the panel.
    #[allow(clippy::too_many_arguments)]
    fn draw_inspector(
        r: &mut Renderer,
        vp: zet_gpu::renderer::Viewport,
        snapshot: Option<Arc<panels::InspectorSnapshot>>,
        agent_snapshot: Option<zet_agent_observe::AgentObservationSnapshot>,
        agent_list_offset: usize,
        selected_id: Option<i64>,
        output: Option<&str>,
        output_truncated: bool,
        hovered_row: Option<u32>,
        focused: bool,
        view: panels::InspectorView,
        expanded: bool,
        agent_expanded: bool,
        agent_detail_offset: usize,
        agent_evidence_open: bool,
        agent_evidence: Option<&panels::AgentRecordedEvidence>,
        agent_evidence_offset: usize,
        evidence_has_refs: bool,
    ) {
        use zet_gpu::renderer::{
            PANEL_AMBER, PANEL_BG, PANEL_BORDER, PANEL_BORDER_STRONG, PANEL_CYAN, PANEL_INSET,
            PANEL_MUTED, PANEL_RAISED, PANEL_RED, PANEL_SECONDARY, PANEL_TEAL, PANEL_TEXT,
            PANEL_VIOLET,
        };
        let timeline = view == panels::InspectorView::Timeline;
        let agents = view == panels::InspectorView::Agents;
        let (cw, ch) = r.cell_px();
        let origin_x = vp.x.saturating_mul(cw);
        let origin_y = vp.y.saturating_mul(ch);
        let height_px = vp.rows.saturating_mul(ch);
        r.draw_fill(vp, PANEL_BG);
        r.draw_chamfered_panel_px(
            origin_x.saturating_add(3),
            origin_y.saturating_add(2),
            vp.cols.saturating_mul(cw).saturating_sub(6),
            height_px.saturating_sub(4),
            10,
            PANEL_BG,
            PANEL_BORDER,
        );
        r.draw_rect_px(origin_x, origin_y, 1, height_px, PANEL_BORDER_STRONG);

        let (title, descriptor, descriptor_ink) = if agents {
            ("AGENT ACTIVITY", "LAUNCH CANDIDATES ONLY", PANEL_AMBER)
        } else if timeline {
            (
                "OBSERVED WORK TIMELINE",
                "CROSS-SESSION / OBSERVED",
                PANEL_SECONDARY,
            )
        } else {
            (
                "CONTEXTUAL INSPECTOR",
                "SESSION-SCOPED / OBSERVED",
                PANEL_SECONDARY,
            )
        };
        let header = panels::inspector_header_layout(vp.cols, ch, title, descriptor);
        let mark_x = origin_x.saturating_add(header.mark_left_px);
        let mark_y = origin_y.saturating_add(header.mark_top_px);
        let mark_size = header.mark_size_px;
        r.draw_aperture_mark_px(mark_x, mark_y, mark_size, PANEL_CYAN);

        let title_x = origin_x.saturating_add(header.title_left_px);
        let title_baseline = origin_y as f32 + header.title_baseline_px;
        let title_max_width = vp
            .cols
            .saturating_mul(cw)
            .saturating_sub(header.title_left_px);
        r.draw_ui_text_px(
            title_x as f32,
            title_baseline,
            title,
            UI_HEADER,
            PANEL_TEXT,
            Some(title_max_width),
        );
        Self::draw_ui_row(r, vp, 1, 2, "VIEW", UI_META, PANEL_MUTED);

        r.draw_rect_px(
            origin_x.saturating_add(cw.saturating_mul(2)),
            origin_y.saturating_add(ch.saturating_mul(3).saturating_sub(2)),
            vp.cols
                .saturating_mul(cw)
                .saturating_sub(cw.saturating_mul(4)),
            1,
            PANEL_BORDER_STRONG,
        );

        let (tab_start, tab_end) = if agents {
            (25u32, 33u32)
        } else if timeline {
            (16u32, 25u32)
        } else {
            (8u32, 16u32)
        };
        let tab_end = tab_end.min(vp.cols);
        let tab_x = origin_x
            .saturating_add(tab_start.saturating_mul(cw))
            .saturating_add(2);
        let tab_y = origin_y
            .saturating_add(ch.saturating_mul(2))
            .saturating_add(2);
        let tab_w = tab_end
            .saturating_sub(tab_start)
            .saturating_mul(cw)
            .saturating_sub(4);
        let tab_h = ch.saturating_sub(4);
        if tab_w > 4 && tab_h > 4 {
            r.draw_chamfered_panel_px(
                tab_x,
                tab_y,
                tab_w,
                tab_h,
                4,
                PANEL_RAISED,
                PANEL_BORDER_STRONG,
            );
            r.draw_rect_px(
                tab_x,
                tab_y.saturating_add(tab_h.saturating_sub(2)),
                tab_w,
                2,
                PANEL_CYAN,
            );
        }

        Self::draw_ui_row(
            r,
            vp,
            2,
            8,
            "SESSION",
            UI_META,
            if timeline || agents {
                PANEL_MUTED
            } else {
                PANEL_CYAN
            },
        );
        Self::draw_ui_row(
            r,
            vp,
            2,
            16,
            "TIMELINE",
            UI_META,
            if timeline { PANEL_CYAN } else { PANEL_MUTED },
        );
        Self::draw_ui_row(
            r,
            vp,
            2,
            25,
            "AGENTS",
            UI_META,
            if agents { PANEL_CYAN } else { PANEL_MUTED },
        );

        if let Some(descriptor_col) = header.descriptor_col {
            Self::draw_ui_row(
                r,
                vp,
                1,
                descriptor_col,
                descriptor,
                UI_META,
                descriptor_ink,
            );
        }

        if agent_evidence_open {
            let evidence_layout = panels::agent_evidence_layout_with_refs(
                vp.rows,
                vp.cols,
                agent_evidence,
                agent_evidence_offset,
                evidence_has_refs,
            );
            for evidence_row in &evidence_layout.rows {
                if evidence_row.row >= vp.rows {
                    continue;
                }
                let (font, ink) = match evidence_row.kind {
                    panels::AgentEvidenceRowKind::Title => (UI_HEADER, PANEL_TEXT),
                    panels::AgentEvidenceRowKind::Command => (UI_BODY, PANEL_TEXT),
                    panels::AgentEvidenceRowKind::Session
                    | panels::AgentEvidenceRowKind::Exit
                    | panels::AgentEvidenceRowKind::Duration
                    | panels::AgentEvidenceRowKind::Cwd => (UI_META, PANEL_SECONDARY),
                    panels::AgentEvidenceRowKind::Output => (UI_BODY, PANEL_MUTED),
                    panels::AgentEvidenceRowKind::EmptyOutput
                    | panels::AgentEvidenceRowKind::Unavailable => (UI_META, PANEL_MUTED),
                    panels::AgentEvidenceRowKind::More => (UI_META, PANEL_MUTED),
                    panels::AgentEvidenceRowKind::Truncated => (UI_META, PANEL_RED),
                    panels::AgentEvidenceRowKind::Footer => (UI_META, PANEL_MUTED),
                    panels::AgentEvidenceRowKind::Notice => (UI_META, PANEL_SECONDARY),
                };
                Self::draw_ui_row(r, vp, evidence_row.row, 2, &evidence_row.text, font, ink);
            }
            return;
        }

        if agents {
            Self::draw_agents_inspector(
                r,
                vp,
                agent_snapshot,
                agent_list_offset,
                selected_id,
                hovered_row,
                focused,
                agent_expanded,
                agent_detail_offset,
                agent_evidence_open,
                agent_evidence,
                agent_evidence_offset,
            );
            return;
        }

        let Some(snapshot) = snapshot else {
            if vp.rows > 3 {
                Self::draw_instrument_surface(
                    r,
                    vp,
                    3,
                    vp.rows.saturating_sub(4),
                    PANEL_INSET,
                    PANEL_BORDER,
                    7,
                );
                Self::draw_ui_row(r, vp, 4, 2, "NO ACTIVE SESSION", UI_SECTION, PANEL_MUTED);
                Self::draw_ui_row(
                    r,
                    vp,
                    6,
                    2,
                    "Open a terminal session to",
                    UI_BODY,
                    PANEL_SECONDARY,
                );
                Self::draw_ui_row(
                    r,
                    vp,
                    7,
                    2,
                    "observe recorded evidence.",
                    UI_BODY,
                    PANEL_SECONDARY,
                );
            }
            return;
        };

        let displayed_commands = if timeline {
            &snapshot.timeline
        } else {
            &snapshot.commands
        };

        if timeline {
            Self::draw_timeline_inspector(
                r,
                vp,
                displayed_commands,
                snapshot.timeline_availability,
                selected_id,
                output,
                output_truncated,
                expanded,
                hovered_row,
                focused,
            );
            return;
        }

        if agent_evidence_open {
            let evidence_layout = panels::agent_evidence_layout_with_refs(
                vp.rows,
                vp.cols,
                agent_evidence,
                agent_evidence_offset,
                evidence_has_refs,
            );
            for evidence_row in &evidence_layout.rows {
                if evidence_row.row >= vp.rows {
                    continue;
                }
                let (font, ink) = match evidence_row.kind {
                    panels::AgentEvidenceRowKind::Title => (UI_HEADER, PANEL_TEXT),
                    panels::AgentEvidenceRowKind::Command => (UI_BODY, PANEL_TEXT),
                    panels::AgentEvidenceRowKind::Session
                    | panels::AgentEvidenceRowKind::Exit
                    | panels::AgentEvidenceRowKind::Duration
                    | panels::AgentEvidenceRowKind::Cwd => (UI_META, PANEL_SECONDARY),
                    panels::AgentEvidenceRowKind::Output => (UI_BODY, PANEL_MUTED),
                    panels::AgentEvidenceRowKind::EmptyOutput
                    | panels::AgentEvidenceRowKind::Unavailable => (UI_META, PANEL_MUTED),
                    panels::AgentEvidenceRowKind::More => (UI_META, PANEL_MUTED),
                    panels::AgentEvidenceRowKind::Truncated => (UI_META, PANEL_RED),
                    panels::AgentEvidenceRowKind::Footer => (UI_META, PANEL_MUTED),
                    panels::AgentEvidenceRowKind::Notice => (UI_META, PANEL_SECONDARY),
                };
                Self::draw_ui_row(r, vp, evidence_row.row, 2, &evidence_row.text, font, ink);
            }
            return;
        }

        if agents {
            Self::draw_agents_inspector(
                r,
                vp,
                agent_snapshot,
                agent_list_offset,
                selected_id,
                hovered_row,
                focused,
                agent_expanded,
                agent_detail_offset,
                agent_evidence_open,
                agent_evidence,
                agent_evidence_offset,
            );
            return;
        }

        // Session overview: real state only, kept separate from the command
        // ledger so the Inspector has a different job from the Mission Rail.
        if vp.rows > 5 {
            Self::draw_instrument_surface(r, vp, 3, 4, PANEL_RAISED, PANEL_BORDER_STRONG, 7);
            r.draw_rect_px(
                origin_x.saturating_add(8),
                origin_y
                    .saturating_add(ch.saturating_mul(3))
                    .saturating_add(8),
                2,
                ch.saturating_mul(4).saturating_sub(16),
                PANEL_CYAN,
            );
            let state_ink = match snapshot.state.as_str() {
                "exited" => PANEL_RED,
                "running" => PANEL_TEAL,
                _ => PANEL_CYAN,
            };
            Self::draw_ui_row(r, vp, 3, 2, "SESSION", UI_META, PANEL_MUTED);
            Self::draw_ui_row(
                r,
                vp,
                3,
                10.min(vp.cols.saturating_sub(1)),
                &format!("{:02}", snapshot.active.saturating_add(1)),
                UI_VALUE,
                PANEL_TEXT,
            );
            let state_label = snapshot.state.to_uppercase();
            let chip_style = UI_META;
            let chip_text_w = r.measure_ui_text_px(&state_label, chip_style);
            let chip_w = chip_text_w.saturating_add(18);
            let chip_h = ch.saturating_sub(6);
            let chip_x = origin_x
                .saturating_add(vp.cols.saturating_mul(cw))
                .saturating_sub(chip_w)
                .saturating_sub(8);
            let chip_y = origin_y
                .saturating_add(ch.saturating_mul(3))
                .saturating_add(3);
            if chip_w > 18 && chip_h > 6 {
                r.draw_chamfered_panel_px(
                    chip_x,
                    chip_y,
                    chip_w,
                    chip_h,
                    4,
                    PANEL_INSET,
                    state_ink,
                );
                r.draw_ui_text_px(
                    chip_x.saturating_add(8) as f32,
                    chip_y as f32
                        + (chip_h.saturating_sub(chip_style.line_height_px as u32) as f32 * 0.5)
                        + chip_style.baseline_offset(),
                    &state_label,
                    chip_style,
                    state_ink,
                    Some(chip_w.saturating_sub(12)),
                );
            }
            Self::draw_ui_row(r, vp, 4, 2, "CWD", UI_META, PANEL_MUTED);
            Self::draw_ui_row(
                r,
                vp,
                4,
                8.min(vp.cols.saturating_sub(1)),
                &panels::truncate_left_to_cells(&snapshot.cwd, vp.cols.saturating_sub(9) as usize),
                UI_BODY,
                PANEL_SECONDARY,
            );
            Self::draw_ui_row(r, vp, 5, 2, "LAST EXIT", UI_META, PANEL_MUTED);
            let exit_ink = if snapshot.exit == "0" {
                PANEL_TEAL
            } else if snapshot.exit == "—" {
                PANEL_MUTED
            } else {
                PANEL_RED
            };
            Self::draw_ui_row(
                r,
                vp,
                5,
                13.min(vp.cols.saturating_sub(1)),
                &snapshot.exit,
                UI_VALUE,
                exit_ink,
            );
            let observed = format!("{} OBSERVED", snapshot.commands.len());
            let observed_col = vp
                .cols
                .saturating_sub(panels::text_cells(&observed) as u32 + 2);
            if observed_col > 16 {
                Self::draw_ui_row(r, vp, 5, observed_col, &observed, UI_META, PANEL_MUTED);
            }
        }

        let detail_start = panels::inspector_detail_start(displayed_commands.len());
        let activity_header = panels::INSPECTOR_ACTIVITY_START.saturating_sub(1);
        if activity_header < vp.rows {
            Self::draw_ui_row(
                r,
                vp,
                activity_header,
                2,
                "EVIDENCE INDEX",
                UI_SECTION,
                PANEL_VIOLET,
            );
            let count = displayed_commands.len().to_string();
            let count_col = vp
                .cols
                .saturating_sub(panels::text_cells(&count) as u32 + 2);
            if count_col > 2 {
                Self::draw_ui_row(
                    r,
                    vp,
                    activity_header,
                    count_col,
                    &count,
                    UI_META,
                    PANEL_MUTED,
                );
            }
            let spine_y = origin_y
                .saturating_add(activity_header.saturating_add(1).saturating_mul(ch))
                .saturating_add(ch / 2);
            let spine_end = origin_y
                .saturating_add(detail_start.saturating_mul(ch))
                .saturating_sub(ch / 2);
            if spine_end > spine_y {
                r.draw_rect_px(
                    origin_x.saturating_add(14),
                    spine_y,
                    1,
                    spine_end.saturating_sub(spine_y),
                    PANEL_BORDER_STRONG,
                );
            }
        }

        if displayed_commands.is_empty() {
            if panels::INSPECTOR_ACTIVITY_START < vp.rows {
                Self::draw_ui_row(
                    r,
                    vp,
                    panels::INSPECTOR_ACTIVITY_START,
                    2,
                    if timeline {
                        "NO OBSERVED WORK"
                    } else {
                        "NO RECORDED COMMANDS"
                    },
                    UI_BODY,
                    PANEL_MUTED,
                );
            }
        } else {
            for (index, command) in displayed_commands.iter().enumerate() {
                let row = panels::inspector_command_row(index);
                if row >= vp.rows {
                    break;
                }
                let failed =
                    panels::status_tone(command.exit_status) == panels::StatusTone::Failure;
                let selected = selected_id == Some(command.id);
                let hovered = hovered_row == Some(row);
                if selected || hovered {
                    Self::draw_panel_card(r, vp, row, 1, PANEL_RAISED, PANEL_BORDER_STRONG);
                }
                r.draw_status_dot_px(
                    origin_x.saturating_add(14),
                    origin_y
                        .saturating_add(row.saturating_mul(ch))
                        .saturating_add(ch / 2),
                    if selected { 4 } else { 2 },
                    panels::status_color(panels::status_tone(command.exit_status)),
                    None,
                );
                if selected {
                    r.draw_rect_px(
                        origin_x.saturating_add(5),
                        origin_y
                            .saturating_add(row.saturating_mul(ch))
                            .saturating_add(5),
                        2,
                        ch.saturating_sub(10),
                        if failed { PANEL_RED } else { PANEL_CYAN },
                    );
                }
                Self::draw_ui_row(
                    r,
                    vp,
                    row,
                    2,
                    &format!("{:02}", index + 1),
                    UI_META,
                    if selected { PANEL_CYAN } else { PANEL_MUTED },
                );
                Self::draw_command_summary_row(
                    r,
                    vp,
                    row,
                    5,
                    2,
                    command,
                    if selected {
                        PANEL_TEXT
                    } else {
                        PANEL_SECONDARY
                    },
                    panels::status_color(panels::status_tone(command.exit_status)),
                );
            }
        }

        let detail = detail_start;
        if detail >= vp.rows {
            return;
        }
        Self::draw_ui_row(
            r,
            vp,
            detail,
            2,
            "SELECTED COMMAND",
            UI_SECTION,
            PANEL_VIOLET,
        );
        let card_row = detail.saturating_add(1);
        let card_rows = vp.rows.saturating_sub(card_row);
        if card_rows == 0 {
            return;
        }
        let selected =
            selected_id.and_then(|id| displayed_commands.iter().find(|cmd| cmd.id == id));
        let failed = selected.is_some_and(|command| {
            panels::status_tone(command.exit_status) == panels::StatusTone::Failure
        });
        Self::draw_instrument_surface(
            r,
            vp,
            card_row,
            card_rows,
            PANEL_RAISED,
            if selected.is_some() {
                PANEL_BORDER_STRONG
            } else {
                PANEL_BORDER
            },
            10,
        );
        if selected.is_some() {
            Self::draw_evidence_divider(r, vp, card_row + 2, PANEL_BORDER);
            Self::draw_evidence_command_header(r, vp, card_row + 1, failed, focused);
            if failed {
                let card_x = vp.x.saturating_mul(cw).saturating_add(5);
                let card_y =
                    vp.y.saturating_add(card_row)
                        .saturating_mul(ch)
                        .saturating_add(7);
                r.draw_rect_px(
                    card_x,
                    card_y,
                    3,
                    card_rows.saturating_mul(ch).saturating_sub(14).max(2),
                    PANEL_RED,
                );
            }
        }
        let Some(command) = selected else {
            if card_rows > 2 {
                r.draw_rect_px(
                    origin_x.saturating_add(10),
                    origin_y
                        .saturating_add(card_row.saturating_add(1).saturating_mul(ch))
                        .saturating_add(4),
                    2,
                    ch.saturating_mul(card_rows.saturating_sub(1))
                        .saturating_sub(8),
                    PANEL_VIOLET,
                );
                Self::draw_ui_row(
                    r,
                    vp,
                    card_row + 1,
                    3,
                    if displayed_commands.is_empty() {
                        "NO OBSERVED EVIDENCE"
                    } else {
                        "SELECT A RECORDED COMMAND"
                    },
                    UI_COMMAND,
                    PANEL_TEXT,
                );
                let (line1, line2) = if displayed_commands.is_empty() {
                    (
                        "Run a command in this session.",
                        "Recorded output will appear here.",
                    )
                } else {
                    (
                        "Choose an observed row above.",
                        "Result and output appear here.",
                    )
                };
                if card_row + 3 < vp.rows {
                    Self::draw_ui_row(r, vp, card_row + 3, 3, line1, UI_BODY, PANEL_SECONDARY);
                }
                if card_row + 4 < vp.rows {
                    Self::draw_ui_row(r, vp, card_row + 4, 3, line2, UI_BODY, PANEL_MUTED);
                }
            }
            return;
        };

        if card_rows > 1 {
            Self::draw_ui_row(r, vp, card_row + 1, 2, "$", UI_COMMAND, PANEL_CYAN);
            Self::draw_ui_row(
                r,
                vp,
                card_row + 1,
                4,
                &command.labeled_command(vp.cols.saturating_sub(4) as usize),
                UI_COMMAND,
                PANEL_TEXT,
            );
        }
        // The evidence groups are inset from the selected-command surface.
        // Their rows are deliberately separated so dividers never share a
        // baseline with a value, and each group remains visually legible on
        // the narrowest supported Inspector.
        let observed_heading = card_row.saturating_add(2);
        let observed_exit = card_row.saturating_add(4);
        let observed_duration = card_row.saturating_add(5);
        if observed_heading.saturating_add(4) <= vp.rows {
            Self::draw_instrument_surface(r, vp, observed_heading, 4, PANEL_INSET, PANEL_BORDER, 6);
            Self::draw_evidence_group_heading(
                r,
                vp,
                observed_heading,
                "OBSERVED RESULT",
                PANEL_VIOLET,
            );
        }
        if observed_exit < vp.rows {
            Self::draw_ui_row(r, vp, observed_exit, 2, "EXIT", UI_META, PANEL_MUTED);
            Self::draw_ui_row(
                r,
                vp,
                observed_exit,
                8,
                &command.exit_status.to_string(),
                UI_VALUE,
                panels::status_color(panels::status_tone(command.exit_status)),
            );
            r.draw_status_dot_px(
                vp.x.saturating_mul(cw).saturating_add(cw.saturating_mul(6)),
                vp.y.saturating_add(observed_exit)
                    .saturating_mul(ch)
                    .saturating_add(ch / 2),
                3,
                panels::status_color(panels::status_tone(command.exit_status)),
                None,
            );
        }
        if observed_duration < vp.rows {
            Self::draw_ui_row(
                r,
                vp,
                observed_duration,
                2,
                "DURATION",
                UI_META,
                PANEL_MUTED,
            );
            Self::draw_ui_row(
                r,
                vp,
                observed_duration,
                12,
                &command.duration,
                UI_VALUE,
                PANEL_SECONDARY,
            );
        }
        let context_heading = card_row.saturating_add(7);
        let context_cwd = card_row.saturating_add(9);
        let context_branch = card_row.saturating_add(10);
        let context_session = card_row.saturating_add(11);
        if context_heading.saturating_add(6) <= vp.rows {
            Self::draw_instrument_surface(r, vp, context_heading, 6, PANEL_INSET, PANEL_BORDER, 6);
            Self::draw_evidence_group_heading(
                r,
                vp,
                context_heading,
                "RECORDED CONTEXT",
                PANEL_VIOLET,
            );
        }
        if context_cwd < vp.rows {
            Self::draw_ui_row(r, vp, context_cwd, 2, "CWD", UI_META, PANEL_MUTED);
            Self::draw_ui_row(
                r,
                vp,
                context_cwd,
                8,
                &panels::truncate_to_cells(&command.cwd, vp.cols.saturating_sub(9) as usize),
                UI_BODY,
                PANEL_SECONDARY,
            );
        }
        if context_branch < vp.rows {
            Self::draw_ui_row(r, vp, context_branch, 2, "BRANCH", UI_META, PANEL_MUTED);
            let branch = command.git_branch.to_string();
            Self::draw_ui_row(
                r,
                vp,
                context_branch,
                8,
                &panels::truncate_to_cells(&branch, vp.cols.saturating_sub(9) as usize),
                UI_BODY,
                PANEL_SECONDARY,
            );
        }
        if context_session < vp.rows {
            Self::draw_ui_row(r, vp, context_session, 2, "SESSION", UI_META, PANEL_MUTED);
            Self::draw_ui_row(
                r,
                vp,
                context_session,
                10,
                &panels::truncate_to_cells(&command.session, vp.cols.saturating_sub(11) as usize),
                UI_BODY,
                PANEL_SECONDARY,
            );
            Self::draw_evidence_divider(r, vp, context_session.saturating_add(1), PANEL_BORDER);
        }

        // The output well is deliberately bounded by the remaining card
        // height. It carries no synthetic line count or timestamp.
        let output_label = card_row.saturating_add(14);
        let provenance_row = vp.rows.saturating_sub(2);
        if output_label < provenance_row {
            Self::draw_ui_row(
                r,
                vp,
                output_label,
                2,
                "RECORDED OUTPUT",
                UI_SECTION,
                PANEL_VIOLET,
            );
            let output_row = output_label.saturating_add(1);
            let output_rows = provenance_row.saturating_sub(output_row);
            if output_rows > 0 {
                Self::draw_instrument_surface(
                    r,
                    vp,
                    output_row,
                    output_rows,
                    PANEL_BG,
                    PANEL_BORDER,
                    5,
                );
                Self::draw_evidence_divider(r, vp, output_row, PANEL_BORDER_STRONG);
                if let Some(text) = output {
                    if text.is_empty() {
                        Self::draw_ui_row(
                            r,
                            vp,
                            output_row + 1,
                            3,
                            "EMPTY OUTPUT",
                            UI_OUTPUT,
                            PANEL_MUTED,
                        );
                    } else {
                        let max_lines = output_rows.saturating_sub(2) as usize;
                        let mut rendered = 0usize;
                        for line in text.lines().take(max_lines) {
                            let row = output_row + 1 + rendered as u32;
                            Self::draw_ui_row(
                                r,
                                vp,
                                row,
                                3,
                                &panels::truncate_to_cells(
                                    line,
                                    vp.cols.saturating_sub(7) as usize,
                                ),
                                UI_OUTPUT,
                                PANEL_TEXT,
                            );
                            rendered += 1;
                        }
                        if rendered == 0 {
                            Self::draw_ui_row(
                                r,
                                vp,
                                output_row + 1,
                                3,
                                "EMPTY OUTPUT",
                                UI_OUTPUT,
                                PANEL_MUTED,
                            );
                        }
                        if output_truncated && rendered + 1 < max_lines {
                            Self::draw_ui_row(
                                r,
                                vp,
                                output_row + 1 + rendered as u32,
                                3,
                                "PREVIEW TRUNCATED",
                                UI_META,
                                PANEL_AMBER,
                            );
                        }
                    }
                } else {
                    Self::draw_ui_row(
                        r,
                        vp,
                        output_row + 1,
                        3,
                        "OUTPUT UNAVAILABLE",
                        UI_OUTPUT,
                        PANEL_AMBER,
                    );
                }
            }
        }
        if provenance_row < vp.rows {
            r.draw_fill(
                zet_gpu::renderer::Viewport {
                    x: vp.x,
                    y: vp.y + provenance_row,
                    cols: vp.cols,
                    rows: 1,
                },
                PANEL_INSET,
            );
            Self::draw_evidence_divider(r, vp, provenance_row, PANEL_BORDER);
            Self::draw_ui_row(r, vp, provenance_row, 2, "PROVENANCE", UI_META, PANEL_MUTED);
            let provenance = selected
                .map(|command| format!("RECORDED / SESSION {}", command.session))
                .unwrap_or_else(|| "NO RECORDED COMMAND SELECTED".to_string());
            let hint_col = panels::inspector_evidence_hint_col(vp.cols);
            let provenance_width = hint_col
                .map(|col| col.saturating_sub(14) as usize)
                .unwrap_or_else(|| vp.cols.saturating_sub(14) as usize)
                .max(1);
            Self::draw_ui_row(
                r,
                vp,
                provenance_row,
                13,
                &panels::truncate_to_cells(&provenance, provenance_width),
                UI_META,
                PANEL_SECONDARY,
            );
            if let Some(hint_col) = hint_col {
                Self::draw_ui_row(
                    r,
                    vp,
                    provenance_row,
                    hint_col,
                    panels::INSPECTOR_EVIDENCE_HINT,
                    UI_META,
                    PANEL_MUTED,
                );
            }
        }
    }

    fn aperture_header_layout(
        width_px: u32,
        ch: u32,
        brand_width: u32,
        mode_width: u32,
    ) -> (u32, u32, u32) {
        let mark_size = ch.saturating_mul(2).saturating_sub(8).max(18);
        let brand_x = 18u32.saturating_add(mark_size).saturating_add(14);
        let descriptor_x = brand_x.saturating_add(brand_width).saturating_add(30);
        let mode_x = width_px.saturating_sub(mode_width).saturating_sub(18);
        let descriptor_max_width = mode_x.saturating_sub(descriptor_x).saturating_sub(18);
        (descriptor_x, descriptor_max_width, mode_x)
    }

    /// Integrated Aperture header. It is a real pixel-composed band rather
    /// than a one-row terminal banner: the identity, descriptor, datum seam,
    /// and tab surface share a precise architectural frame while the live
    /// terminal begins below it on an untouched cell grid.
    fn draw_app_chrome(r: &mut Renderer, cols: u32, rail_cols: u32, bar_rows: usize, mode: &str) {
        if cols == 0 || bar_rows == 0 {
            return;
        }
        use zet_gpu::renderer::{
            PANEL_BG, PANEL_BORDER, PANEL_BORDER_STRONG, PANEL_CYAN, PANEL_TEXT, PANEL_VIOLET,
            TABBAR_BG,
        };
        let band = zet_gpu::renderer::Viewport {
            x: 0,
            y: 0,
            cols,
            rows: bar_rows as u32,
        };
        r.draw_fill(band, PANEL_BG);
        let (cw, ch) = r.cell_px();
        let width_px = cols.saturating_mul(cw);
        let band_h = (bar_rows as u32).saturating_mul(ch);
        let rail_px = rail_cols.saturating_mul(cw);

        // Header depth: a near-black identity deck above a quieter tab datum.
        r.draw_rect_px(0, 0, width_px, ch.saturating_mul(2), TABBAR_BG);
        r.draw_rect_px(
            0,
            ch.saturating_mul(2).saturating_sub(1),
            width_px,
            1,
            PANEL_BORDER,
        );
        r.draw_rect_px(0, band_h.saturating_sub(2), rail_px, 2, PANEL_CYAN);
        // A short cyan datum carries the identity into the terminal seam.
        r.draw_rect_px(
            rail_px,
            band_h.saturating_sub(2),
            32.min(width_px.saturating_sub(rail_px)),
            2,
            PANEL_CYAN,
        );

        // Distinctive native geometry plus independent typography. The
        // descriptor is a product identity, not an invented operational
        // metric or an inert control.
        let mark_size = ch.saturating_mul(2).saturating_sub(8).max(18);
        r.draw_aperture_crystal_mark_px(18, 8, mark_size, mark_size);
        let brand_x = 18u32.saturating_add(mark_size).saturating_add(14);
        let mode_width = r.measure_ui_text_px(mode, UI_META).saturating_add(22);
        let mode_x = width_px.saturating_sub(mode_width).saturating_sub(18);

        let brand_width = r.draw_ui_text_px(
            brand_x as f32,
            8.0 + UI_BRAND.baseline_offset(),
            "ZET",
            UI_BRAND,
            PANEL_TEXT,
            Some(100),
        );
        // Place the Aperture descriptor beside the wordmark with a measured
        // gap, rather than stacking it beneath the wordmark. Keep it inside
        // the two-row identity deck and clear of the mode control.
        let (descriptor_x, descriptor_max_width, _) =
            Self::aperture_header_layout(width_px, ch, brand_width, mode_width);
        r.draw_ui_text_px(
            descriptor_x as f32,
            8.0 + UI_BRAND.baseline_offset(),
            "APERTURE / OUTCOME-AWARE TERMINAL",
            UI_HEADER,
            PANEL_VIOLET,
            Some(descriptor_max_width),
        );

        r.draw_chamfered_panel_px(mode_x, 14, mode_width, 26, 5, PANEL_BG, PANEL_BORDER_STRONG);
        r.draw_ui_text_px(
            mode_x.saturating_add(10) as f32,
            18.0 + UI_META.baseline_offset(),
            mode,
            UI_META,
            PANEL_CYAN,
            Some(mode_width.saturating_sub(14)),
        );
    }

    fn draw_ui_tabbar(
        r: &mut Renderer,
        labels: &[String],
        active: usize,
        cols: usize,
        rail_cols: usize,
        row: usize,
    ) {
        use zet_gpu::renderer::{PANEL_SECONDARY, PANEL_TEXT};
        let segments = zet_gpu::selection::tabbar_segments(cols, rail_cols, labels.len().max(1));
        let (cw, ch) = r.cell_px();
        let cw_usize = cw as usize;
        let style = UI_HEADER;
        let baseline = row as f32 * ch as f32
            + ((ch as f32 - style.line_height_px).max(0.0) * 0.5)
            + style.baseline_offset();
        for (index, &(start, end)) in segments.iter().enumerate() {
            let Some(label) = labels.get(index) else {
                continue;
            };
            let ink = if index == active {
                PANEL_TEXT
            } else {
                PANEL_SECONDARY
            };
            let width = end
                .saturating_sub(start)
                .saturating_sub(2)
                .saturating_mul(cw_usize) as u32;
            if width == 0 {
                continue;
            }
            r.draw_ui_text_px(
                start.saturating_add(1).saturating_mul(cw_usize) as f32,
                baseline,
                label,
                style,
                ink,
                Some(width),
            );
        }
    }

    /// Short per-tab labels: index + cwd tail, truncated to segment.
    fn tab_labels(&self) -> Vec<String> {
        let n = self.tabs.len().max(1);
        let seg_w = (self.cols / n).max(4);
        self.tabs
            .iter()
            .enumerate()
            .map(|(k, tab)| {
                let cwd = shell_cwd(&tab.session);
                let tail = cwd.rsplit('/').next().unwrap_or(&cwd);
                let name: String = tail
                    .chars()
                    .rev()
                    .take(seg_w - 4)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                if k == self.active {
                    format!(" LIVING TERMINAL · {} {name}", k + 1)
                } else {
                    format!(" SESSION {} {name}", k + 1)
                }
            })
            .collect()
    }

    /// Open a fresh shell tab and switch to it.
    fn new_tab(&mut self) {
        let Some(wake) = self.wake.clone() else {
            return;
        };
        // Same engine as the tabs already open; a tab never downgrades to a
        // different engine than the one this session resolved.
        let kind = self
            .tabs
            .first()
            .map(|tab| tab.engine.kind())
            .unwrap_or(EngineKind::ZetTerm);
        let tab = match Tab::spawn(&self.prog, self.hook.clone(), wake, kind) {
            Ok(tab) => tab,
            Err(e) => {
                eprintln!("zet: {e}");
                self.engine_error.get_or_insert(e.to_string());
                return;
            }
        };
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        #[cfg(feature = "ghostty-vt")]
        self.ghostty_search_active_tab_changed();
        self.rail_sel = self.active;
        self.inspector_cache.mark_dirty();
        self.inspector_sel = None;
        self.inspector_sel_id = None;
        self.inspector_output = None;
        self.inspector_output_id = None;
        self.inspector_output_truncated = false;
        self.inspector_expanded_id = None;
        if let Some(renderer) = &self.renderer {
            let (fg, bg) = renderer.default_colors();
            if let Some(tab) = self.tabs.last_mut() {
                tab.term.set_default_colors(fg, bg);
            }
        }
        // New grid + bar toggle may shrink every tab: refit all.
        self.fit_all();
        self.needs_draw = true;
        self.retitle();
    }

    /// Close the active tab: the session is shut down (kill + wait,
    /// no zombies) before the tab drops. The last tab closes the
    /// window instead of stranding it.
    fn finalize_tab_for_closure(&mut self, idx: usize) {
        if idx >= self.tabs.len() || self.tabs[idx].finalized {
            return;
        }
        // Idempotence guard before any side effect: repeated closure must
        // not duplicate observations, loss counters, or incomplete reports.
        self.tabs[idx].finalized = true;

        // Cwd must be read before the child is reaped. The producer is
        // stopped first so the reader thread can reach EOF and drop its
        // sender; only that disconnection proves delivery is complete.
        let cwd = shell_cwd(&self.tabs[idx].session);
        if !self.tabs[idx].dead {
            if let Some(session) = self.tabs[idx].session.as_mut() {
                session.shutdown();
            }
        }
        // Bounded final drain: feed whatever the reader queued through the
        // real parser, in arrival order, without collecting the channel.
        let rx = self.tabs[idx].rx.take();
        let tab = &mut self.tabs[idx];
        let drain = {
            let engine = &mut tab.engine;
            let term = &mut tab.term;
            match rx {
                Some(rx) => finalize::drain_receiver_bounded(&rx, engine, term),
                None => finalize::DrainReport::no_receiver(),
            }
        };

        let session_id = self.tabs[idx]
            .recorder
            .as_ref()
            .map(|rec| rec.session().to_string());
        let mut recorder = self.tabs[idx].recorder.take();
        let mut recorded = Vec::new();
        let mut dropped = 0;
        let mut failed_persists = 0;
        if let Some(rec) = recorder.as_mut() {
            rec.pump(&mut self.tabs[idx].term, &cwd);
            if drain.outcome == finalize::DrainOutcome::FeedFailed {
                rec.finalize_pending_as_unknown(&mut self.tabs[idx].term);
            }
            recorded = rec.drain_recorded();
            dropped = rec.recorded_dropped();
            // Consume only failures not already forwarded by pump_tab.
            failed_persists = rec.drain_persistence_failures();
        }
        self.agent_observations
            .record_persistence_failures(failed_persists);
        let store = recorder.as_ref().map(|rec| rec.store());
        // Exactly one incomplete-delivery observation per finalized tab:
        // an absent recorder means no recording pipeline, and a live/late
        // receiver means bytes may still be in flight.
        let mut delivery_complete = drain.is_complete() && session_id.is_some();
        if let Some(session_id) = session_id {
            if let Ok(session) = zet_agent_observe::SessionRef::new(session_id) {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                if let Some(store) = store {
                    for block_id in recorded {
                        self.agent_observations.observe_recorded_command(
                            store,
                            session.clone(),
                            block_id,
                            now_ms,
                        );
                    }
                } else {
                    delivery_complete = false;
                }
                self.agent_observations
                    .record_recorder_dropped(session.clone(), dropped);
                self.agent_observations.retire_session(&session);
            } else {
                delivery_complete = false;
            }
        }
        if !delivery_complete {
            self.agent_observations.record_delivery_incomplete();
        }
        // recorder dropped here
        drop(recorder);
    }

    /// Finalize every tab before an application-level exit. Used by window
    /// close, shell-death exit, and last-tab close so all paths agree.
    fn finalize_all_tabs_for_exit(&mut self) {
        for i in (0..self.tabs.len()).rev() {
            self.finalize_tab_for_closure(i);
        }
    }

    fn close_tab(&mut self, event_loop: &ActiveEventLoop) {
        if self.tabs.len() <= 1 {
            self.finalize_all_tabs_for_exit();
            event_loop.exit();
            return;
        }
        self.finalize_tab_for_closure(self.active);
        self.remove_active_tab();
    }

    /// Remove the already-finalized active tab and focus the neighbor.
    fn remove_active_tab(&mut self) {
        let tab = self.tabs.remove(self.active);
        drop(tab);
        self.active = self.active.min(self.tabs.len() - 1);
        self.rail_sel = self.active;
        self.inspector_cache.mark_dirty();
        self.inspector_sel = None;
        self.inspector_sel_id = None;
        self.inspector_output = None;
        self.inspector_output_id = None;
        self.inspector_output_truncated = false;
        self.inspector_expanded_id = None;
        // Bar may vanish: remaining grids grow back.
        self.fit_all();
        #[cfg(feature = "ghostty-vt")]
        self.ghostty_search_active_tab_changed();
        self.needs_draw = true;
        self.retitle();
    }

    /// Cycle tabs (dir = +1 next, -1 previous). No-op solo.
    fn cycle_tab(&mut self, dir: isize) {
        if self.tabs.len() <= 1 {
            return;
        }
        #[cfg(feature = "ghostty-vt")]
        let previous = self.active;
        let n = self.tabs.len() as isize;
        self.active = (self.active as isize + dir).rem_euclid(n) as usize;
        #[cfg(feature = "ghostty-vt")]
        if previous != self.active {
            self.ghostty_search_active_tab_changed();
        }
        self.rail_sel = self.active;
        self.inspector_cache.mark_dirty();
        self.inspector_sel = None;
        self.inspector_sel_id = None;
        self.inspector_output = None;
        self.inspector_output_id = None;
        self.inspector_output_truncated = false;
        self.inspector_expanded_id = None;
        self.needs_draw = true;
        self.retitle();
    }

    /// Model spec for this NL/agent request: explicit env (launch config)
    /// first, then the persisted `zet inline` choice (re-read every time
    /// so no restart is needed), then the startup value, then a fresh
    /// local probe in case the server started since launch.
    fn resolve_spec(&self) -> Option<String> {
        let path = zet_models::keys::inline_spec_path();
        if let Some(spec) = zet_models::keys::resolve_inline_spec(
            self.env_spec.clone(),
            &path,
            self.startup_spec.clone(),
        ) {
            return Some(spec);
        }
        zet_models::keys::autodetect_local().inspect(|s| eprintln!("zet: inline model {s}"))
    }

    /// Auto-route: known first words run instantly; anything else goes
    /// to the model (translate → preview). Empty/assignment-only lines
    /// run (they're shell business, not language). `zet` itself always
    /// runs: real subcommands execute, the wake-word case is peeled off
    /// earlier by zet_fallback, and anything left is CLI business.
    fn route_direct(&self, line: &str) -> bool {
        match zet_pty::first_word(line) {
            None => true,
            Some(w) => w == "zet" || self.known.contains(&w) || zet_pty::is_shell_word(&w),
        }
    }

    /// Specs fail LOUD, not silent: a bad/stale spec notices with the
    /// reason (spec text + provider names only — never key material)
    /// instead of dissolving into `(no command)`.
    fn check_spec(spec: &str) -> Result<(), String> {
        with_keychains(|chains| {
            zet_models::keys::resolve_provider(spec, chains)
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    /// Kick off an NL-to-command request on a thread; the answer swaps the
    /// line when it lands (polled in update_ghost). Wake-word requests
    /// (`wake=true`) run their answer instead of previewing it (unless
    /// T3). Returns false with no model configured.
    fn start_nl_request(&mut self, nl: String, wake: bool) -> bool {
        let spec = match self.resolve_spec() {
            Some(s) => s,
            None => {
                self.tabs[self.active].ghost.notify(
                    nl,
                    "(no model: `zet inline <spec>` or ZET_INLINE_SPEC)".to_string(),
                );
                return false;
            }
        };
        if let Err(e) = Self::check_spec(&spec) {
            self.tabs[self.active].ghost.notify(nl, format!("({e})"));
            return false;
        }
        let (tx, rx) = mpsc::channel();
        self.tabs[self.active].nl_rx = Some(rx);
        self.tabs[self.active].nl_wake = wake;
        // M1 for NL too: the request sees recent blocks + cwd + repo
        // state, so "fix this" needs no explaining. Gathered here (main
        // thread, needs the recorder), moved into the worker.
        let cwd = shell_cwd(&self.tabs[self.active].session);
        let context = self.tabs[self.active]
            .recorder
            .as_ref()
            .and_then(|r| r.blocks().ok())
            .map(|blocks| {
                let git = zet_context::git_state(std::path::Path::new(&cwd));
                zet_context::gather(&blocks, &cwd, git, zet_context::DEFAULT_BUDGET).render()
            });
        std::thread::spawn(move || {
            // check_spec passed, so the client builds; a race (key
            // deleted between) reports instead of going silent.
            let answer: Result<Option<String>, String> = match build_suggester(&spec) {
                None => Err("model unavailable".to_string()),
                Some(m) => m
                    .suggest_nl(&nl, context.as_deref())
                    .map_err(|e| e.to_string()),
            };
            let _ = tx.send(answer);
        });
        true
    }

    /// Start an agent turn on a thread: each approved step is typed
    /// visibly into the PTY and completed from its recorded block.
    /// Entering agent mode pre-consents T0-T2; T3 is never approved.
    /// `plan` is the approved step list (planner loop, phase two).
    fn start_agent(&mut self, goal: String, plan: Option<Vec<String>>) {
        let spec = match self.resolve_spec() {
            Some(s) => s,
            None => {
                self.tabs[self.active].goal_mode = false;
                self.retitle();
                self.tabs[self.active].ghost.notify(
                    goal,
                    "(no model: `zet inline <spec>` or ZET_INLINE_SPEC)".to_string(),
                );
                return;
            }
        };
        if let Err(e) = Self::check_spec(&spec) {
            self.tabs[self.active].goal_mode = false;
            self.retitle();
            self.tabs[self.active].ghost.notify(goal, format!("({e})"));
            return;
        }
        let cwd = shell_cwd(&self.tabs[self.active].session);
        let in_repo = zet_agent::detect_repo(std::path::Path::new(&cwd));
        // M1: the turn sees what the user sees — recent blocks (scrubbed,
        // budgeted), cwd, repo state. Best effort: failures degrade to
        // no-context rather than blocking the turn.
        let context = self.tabs[self.active]
            .recorder
            .as_ref()
            .and_then(|r| r.blocks().ok())
            .map(|blocks| {
                let git = zet_context::git_state(std::path::Path::new(&cwd));
                zet_context::gather(&blocks, &cwd, git, zet_context::DEFAULT_BUDGET).render()
            });
        let (req_tx, req_rx) = mpsc::channel::<String>();
        let (res_tx, res_rx) = mpsc::channel::<ExecRes>();
        let (done_tx, done_rx) = mpsc::channel::<Option<AgentDone>>();
        self.tabs[self.active].exec_req_rx = Some(req_rx);
        self.tabs[self.active].exec_res_tx = Some(res_tx);
        self.tabs[self.active].agent_rx = Some(done_rx);
        self.tabs[self.active].goal_mode = false;
        self.tabs[self.active].agent_busy = true;
        self.retitle();
        let shell_name = self.shell_name.clone();
        std::thread::spawn(move || {
            let done = build_client(&spec).map(|client| {
                let mut agent = zet_agent::Agent::new(client, AgentMode, in_repo, 8)
                    .with_workdir(cwd.clone().into())
                    .with_executor(PtyExec {
                        req: req_tx,
                        res: res_rx,
                        shell: shell_name,
                    });
                if let Some(context) = context {
                    agent = agent.with_context(context);
                }
                if let Some(plan) = plan {
                    agent = agent.with_plan(plan);
                }
                let summary = agent
                    .run(&goal)
                    .unwrap_or_else(|e| format!("agent error: {e}"));
                (summary, agent.journal)
            });
            let _ = done_tx.send(done);
        });
    }

    /// Planner loop, phase one: draft the step list on a thread. Trivial
    /// goals (0-1 steps) run immediately; real plans wait for one Enter.
    fn start_plan(&mut self, goal: String) {
        let spec = match self.resolve_spec() {
            Some(s) => s,
            None => {
                self.tabs[self.active].goal_mode = false;
                self.retitle();
                self.tabs[self.active].ghost.notify(
                    goal,
                    "(no model: `zet inline <spec>` or ZET_INLINE_SPEC)".to_string(),
                );
                return;
            }
        };
        if let Err(e) = Self::check_spec(&spec) {
            self.tabs[self.active].goal_mode = false;
            self.retitle();
            self.tabs[self.active].ghost.notify(goal, format!("({e})"));
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.tabs[self.active].plan_rx = Some(rx);
        self.retitle();
        std::thread::spawn(move || {
            // Fail closed: a broken model must never skip the gate into
            // an instant ungated run. Errors surface as notices.
            let steps = match build_client(&spec) {
                None => Err("model unavailable".to_string()),
                Some(client) => zet_agent::draft_plan(&client, &goal).map_err(|e| e.to_string()),
            };
            let _ = tx.send((goal, steps));
        });
    }

    /// Collect a drafted plan: trivial runs now, the rest waits for one
    /// Enter (Esc drops it). Single lane with agent turns: a running
    /// turn blocks planning like everything else.
    fn poll_plan(&mut self) {
        for i in 0..self.tabs.len() {
            self.poll_plan_at(i);
        }
    }

    fn poll_plan_at(&mut self, i: usize) {
        let Some(rx) = &self.tabs[i].plan_rx else {
            return;
        };
        let (goal, ready) = match rx.try_recv() {
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.tabs[i].plan_rx = None;
                return;
            }
            Ok(ready) => ready,
        };
        self.tabs[i].plan_rx = None;
        match ready {
            Err(e) => {
                self.tabs[i]
                    .ghost
                    .notify(goal, format!("(plan failed: {e})"));
            }
            Ok(steps) => {
                if steps.len() <= 1 {
                    // Trivial: no gate worth holding. The Enter-time goal
                    // runs (not whatever was typed during the draft).
                    self.start_agent(goal, None);
                } else {
                    let mut text = String::from("plan:");
                    for (i, step) in steps.iter().enumerate() {
                        text.push_str(&format!("\n{}. {}", i + 1, step));
                    }
                    text.push_str("\n(Enter: run it, Esc: drop it)");
                    self.tabs[i].ghost.notify(goal.clone(), text);
                    self.tabs[i].pending_plan = Some((goal, steps));
                }
            }
        }
    }

    /// Collect a finished agent turn: journal kept, summary as a sticky
    /// notice on the fresh prompt, modes cleared. A dead worker unlocks
    /// input with a failure notice instead of holding the lock forever.
    fn poll_agent_done(&mut self) {
        for i in 0..self.tabs.len() {
            self.poll_agent_done_at(i);
        }
    }

    fn poll_agent_done_at(&mut self, i: usize) {
        let Some(rx) = &self.tabs[i].agent_rx else {
            return;
        };
        match rx.try_recv() {
            Err(std::sync::mpsc::TryRecvError::Empty) => (),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.tabs[i].agent_rx = None;
                self.tabs[i].agent_busy = false;
                self.tabs[i].exec_req_rx = None;
                self.tabs[i].exec_res_tx = None;
                self.tabs[i].exec_pending = None;
                self.retitle();
                let input = self.text_at(i).unwrap_or_default();
                self.tabs[i]
                    .ghost
                    .notify(input, "(agent failed: worker gone)".to_string());
            }
            Ok(done) => {
                self.tabs[i].agent_rx = None;
                self.tabs[i].agent_busy = false;
                self.tabs[i].exec_req_rx = None;
                self.tabs[i].exec_res_tx = None;
                self.tabs[i].exec_pending = None;
                self.retitle();
                let (input, text) = match done {
                    Some((summary, journal)) => {
                        // Best effort: the turn survives the window via `zet journal`.
                        let _ =
                            zet_agent::append_journal(&zet_agent::journal_path_default(), &journal);
                        self.tabs[i].last_journal = journal;
                        let first: String = summary
                            .lines()
                            .next()
                            .unwrap_or("done")
                            .chars()
                            .take(120)
                            .collect();
                        (
                            self.text_at(i).unwrap_or_default(),
                            format!("agent: {first}"),
                        )
                    }
                    None => (
                        self.text_at(i).unwrap_or_default(),
                        "(agent: no model — check spec/key)".to_string(),
                    ),
                };
                self.tabs[i].ghost.notify(input, text);
            }
        }
    }

    /// Perf probe (ZET_PERF=1 only): first-frame age, key-to-render
    /// latency, frame counter. Zero cost when disabled (early return).
    fn note_frame(&mut self) {
        let Some(t0) = self.perf_t0 else {
            return;
        };
        self.perf_frames += 1;
        if self.perf_frames == 1 {
            zet_gpu::perf_mark("first_frame");
            eprintln!("perf: first_frame_ms={}", t0.elapsed().as_millis());
        }
        if let Some(first_output) = self.tabs[self.active].term.take_first_output_time() {
            if first_output >= t0 {
                eprintln!(
                    "perf: first_output_from_origin_ms={}",
                    first_output.duration_since(t0).as_millis()
                );
            } else {
                eprintln!("perf: first_output_before_origin=true");
            }
            eprintln!(
                "perf: first_output_to_frame_ms={}",
                first_output.elapsed().as_millis()
            );
        }
        if let Some(tin) = self.perf_input.take() {
            eprintln!("perf: input_latency_us={}", tin.elapsed().as_micros());
        }
        if self.perf_frames.is_multiple_of(120) {
            eprintln!("perf: frames={}", self.perf_frames);
        }
    }

    /// Compatibility entry for callers/tests that only have logical keys.
    /// The real window event path always calls [`Self::handle_key_event`]
    /// with winit's physical key, repeat bit and current modifiers.
    #[cfg(test)]
    pub fn handle_key_parts(
        &mut self,
        logical: winit::keyboard::Key,
        text: Option<&str>,
        pressed: bool,
        mods: winit::keyboard::ModifiersState,
        event_loop: Option<&ActiveEventLoop>,
    ) {
        self.handle_key_event(
            winit::keyboard::PhysicalKey::Unidentified(
                winit::keyboard::NativeKeyCode::Unidentified,
            ),
            logical,
            text,
            pressed,
            self.key_repeat,
            mods,
            event_loop,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn handle_key_event(
        &mut self,
        physical: winit::keyboard::PhysicalKey,
        logical: winit::keyboard::Key,
        text: Option<&str>,
        pressed: bool,
        repeat: bool,
        mods: winit::keyboard::ModifiersState,
        event_loop: Option<&ActiveEventLoop>,
    ) {
        // Any key gets a prompt frame; the heartbeat covers the rest.
        self.needs_draw = true;
        // The native New Mission editor owns the keyboard completely:
        // nothing typed here can reach the PTY.
        if self.mission.input.is_some() {
            if !pressed {
                return;
            }
            let ctrl_c = mods.contains(ModifiersState::CONTROL)
                && matches!(&logical, Key::Character(s) if s.eq_ignore_ascii_case("c"));
            if ctrl_c || matches!(&logical, Key::Named(NamedKey::Escape)) {
                self.mission.cancel_input();
                return;
            }
            match &logical {
                Key::Named(NamedKey::Enter) => {
                    self.mission.create_from_input();
                }
                Key::Named(NamedKey::Backspace) => {
                    if let Some(buf) = self.mission.input.as_mut() {
                        buf.pop();
                    }
                }
                Key::Character(ch)
                    if !mods.contains(ModifiersState::CONTROL)
                        && !mods.contains(ModifiersState::ALT)
                        && !mods.contains(ModifiersState::SUPER) =>
                {
                    if let Some(buf) = self.mission.input.as_mut() {
                        buf.push_str(ch);
                    }
                }
                _ => {}
            }
            return;
        }
        // Rail mode switch: Ctrl+Shift+N. Kept out of the PTY path.
        if is_mission_mode(&logical, pressed, &mods) {
            self.toggle_mission_mode();
            return;
        }
        // Typing into the terminal retires the decorative identity before
        // the key is forwarded, so it can never overlap shell input.
        if pressed && self.focus == Focus::Terminal {
            self.welcome.dismiss();
        }
        // Typing returns to live (the cursor is there, not in history).
        // Search mode keeps its revealed view (snap would fight it).
        if pressed
            && self.focus == Focus::Terminal
            && !self.tabs[self.active].search.on
            && !self.tabs[self.active].engine.is_ghostty()
        {
            self.tabs[self.active].term.snap_to_bottom();
        }
        if pressed && self.perf_t0.is_some() {
            self.perf_input = Some(std::time::Instant::now());
        }
        // Panel focus owns the keyboard: typing never leaks to
        // the PTY while the rail is focused.
        if self.focus != Focus::Terminal {
            if !pressed {
                return;
            }
            if is_rail_toggle(&logical, pressed, &mods) {
                self.toggle_rail();
                return;
            }
            if is_inspector_toggle(&logical, pressed, &mods) {
                self.toggle_inspector();
                return;
            }
            if matches!(&logical, Key::Named(NamedKey::Tab)) {
                self.focus = match self.focus {
                    Focus::Rail if self.layout.inspector => Focus::Inspector,
                    Focus::Inspector => Focus::Terminal,
                    _ => Focus::Terminal,
                };
                self.needs_draw = true;
                return;
            }
            if self.mission.mode {
                match &logical {
                    Key::Named(NamedKey::ArrowUp) if self.focus == Focus::Rail => {
                        self.move_mission_selection(-1);
                        return;
                    }
                    Key::Named(NamedKey::ArrowDown) if self.focus == Focus::Rail => {
                        self.move_mission_selection(1);
                        return;
                    }
                    Key::Named(NamedKey::Enter) if self.focus == Focus::Rail => {
                        self.mission.reload_links();
                        self.focus = Focus::Inspector;
                        self.needs_draw = true;
                        return;
                    }
                    Key::Character(ch) if self.focus == Focus::Rail && (ch == "n" || ch == "N") => {
                        self.mission.begin_input();
                        self.needs_draw = true;
                        return;
                    }
                    Key::Named(NamedKey::ArrowUp) if self.focus == Focus::Inspector => {
                        self.mission.link_sel = self.mission.link_sel.saturating_sub(1);
                        if self.mission.link_sel < self.mission.link_scroll {
                            self.mission.link_scroll = self.mission.link_sel;
                        }
                        self.needs_draw = true;
                        return;
                    }
                    Key::Named(NamedKey::ArrowDown) if self.focus == Focus::Inspector => {
                        if !self.mission.links.is_empty() {
                            self.mission.link_sel =
                                (self.mission.link_sel + 1).min(self.mission.links.len() - 1);
                            let visible = self.mission_evidence_visible_rows().max(1);
                            if self.mission.link_sel
                                >= self.mission.link_scroll.saturating_add(visible)
                            {
                                self.mission.link_scroll = self
                                    .mission
                                    .link_sel
                                    .saturating_add(1)
                                    .saturating_sub(visible);
                            }
                        }
                        self.needs_draw = true;
                        return;
                    }
                    Key::Character(ch)
                        if self.focus == Focus::Inspector && (ch == "d" || ch == "D") =>
                    {
                        self.unlink_selected_link();
                        return;
                    }
                    _ => {}
                }
            }
            if !self.mission.mode
                && matches!(self.focus, Focus::Inspector | Focus::Rail)
                && matches!(&logical, Key::Character(ch) if ch == "m" || ch == "M")
            {
                self.link_selected_command();
                return;
            }
            match &logical {
                Key::Named(NamedKey::Escape) => {
                    if self.agent_evidence_open {
                        self.agent_evidence_open = false;
                        self.agent_evidence = None;
                        self.needs_draw = true;
                        return;
                    }
                    self.focus = Focus::Terminal;
                    self.clear_inspector_selection();
                }
                Key::Character(ch)
                    if self.focus == Focus::Inspector && (ch == "t" || ch == "T") =>
                {
                    let view = if self.inspector_view == panels::InspectorView::Timeline {
                        panels::InspectorView::Session
                    } else {
                        panels::InspectorView::Timeline
                    };
                    self.set_inspector_view(view);
                }
                Key::Character(ch)
                    if self.focus == Focus::Inspector && (ch == "a" || ch == "A") =>
                {
                    let view = if self.inspector_view == panels::InspectorView::Agents {
                        panels::InspectorView::Session
                    } else {
                        panels::InspectorView::Agents
                    };
                    self.set_inspector_view(view);
                }
                Key::Character(ch)
                    if self.focus == Focus::Inspector && (ch == "e" || ch == "E") =>
                {
                    if !self.agent_evidence_open {
                        if self.inspector_view == panels::InspectorView::Agents {
                            self.open_agent_recorded_evidence();
                        } else {
                            self.open_command_recorded_evidence();
                        }
                        self.needs_draw = true;
                    }
                }
                Key::Character(ch)
                    if self.focus == Focus::Inspector
                        && self.agent_evidence_open
                        && (ch == "r" || ch == "R") =>
                {
                    self.check_next_reference();
                    self.needs_draw = true;
                }
                Key::Named(NamedKey::ArrowUp) => {
                    if self.focus == Focus::Rail && !self.tabs.is_empty() {
                        self.rail_sel = self.rail_sel.saturating_sub(1);
                    }
                    if self.focus == Focus::Inspector {
                        if self.agent_evidence_open {
                            self.scroll_agent_evidence(-1);
                        } else if self.inspector_view == panels::InspectorView::Agents
                            && self.agent_detail_expanded
                        {
                            self.agent_detail_offset = self.agent_detail_offset.saturating_sub(1);
                            self.needs_draw = true;
                        } else if self.inspector_view == panels::InspectorView::Agents {
                            self.move_agent_inspector_selection(-1);
                        } else {
                            self.move_inspector_selection(-1);
                        }
                    }
                }
                Key::Named(NamedKey::ArrowDown) => {
                    if self.focus == Focus::Rail && !self.tabs.is_empty() {
                        self.rail_sel = (self.rail_sel + 1).min(self.tabs.len() - 1);
                    }
                    if self.focus == Focus::Inspector {
                        if self.agent_evidence_open {
                            self.scroll_agent_evidence(1);
                        } else if self.inspector_view == panels::InspectorView::Agents
                            && self.agent_detail_expanded
                        {
                            self.agent_detail_offset = self.agent_detail_offset.saturating_add(1);
                            self.needs_draw = true;
                        } else if self.inspector_view == panels::InspectorView::Agents {
                            self.move_agent_inspector_selection(1);
                        } else {
                            self.move_inspector_selection(1);
                        }
                    }
                }
                Key::Named(NamedKey::Enter) if self.focus == Focus::Inspector => {
                    self.inspector_enter();
                }
                Key::Named(NamedKey::Enter)
                    if self.focus == Focus::Rail && self.rail_sel < self.tabs.len() =>
                {
                    #[cfg(feature = "ghostty-vt")]
                    let previous = self.active;
                    self.active = self.rail_sel;
                    #[cfg(feature = "ghostty-vt")]
                    if previous != self.active {
                        self.ghostty_search_active_tab_changed();
                    }
                    self.inspector_cache.mark_dirty();
                    self.clear_inspector_selection();
                    self.focus = Focus::Terminal;
                    self.retitle();
                }
                _ => {}
            }
            let ctrl_c = mods.contains(ModifiersState::CONTROL)
                && matches!(&logical, Key::Character(s) if s.eq_ignore_ascii_case("c"));
            if ctrl_c {
                // A safe route back to the terminal; the byte is
                // then translated and sent normally below, preserving
                // the emergency-cancellation behavior.
                self.focus = Focus::Terminal;
                self.clear_inspector_selection();
            } else {
                self.needs_draw = true;
                return;
            }
        }
        // Agent running: input locked (its steps own the line).
        // Copy is local, not shell input: reading the grid never
        // disturbs the turn, so it stays available while busy.
        // Ctrl+C still reaches the shell: the emergency brake that
        // cancels the agent's running command (D fires, step ends).
        if self.tabs[self.active].agent_busy {
            if is_copy(&logical, pressed, &mods) {
                self.copy_selection();
                return;
            }
            // Select-all is local grid reading: safe while busy.
            if is_select_all(&logical, pressed, &mods) {
                self.select_all();
                return;
            }
            let ghostty_mode = self.tabs[self.active].engine.is_ghostty();
            if is_busy_emergency_ctrl_c(ghostty_mode, &physical, &logical, pressed, &mods) {
                if let Some(bytes) = encode_pty_key(
                    &mut self.tabs[self.active].engine,
                    &physical,
                    &logical,
                    text,
                    pressed,
                    repeat,
                    &mods,
                ) {
                    if let Some(s) = &mut self.tabs[self.active].session {
                        if let Err(e) = s.write_all(&bytes) {
                            eprintln!("zet: PTY input write failed: {e}");
                        }
                    }
                }
            }
            return;
        }
        // Paste first: Ctrl+Shift+V would otherwise type a SYN byte.
        if is_paste(&logical, pressed, &mods) {
            self.paste_from_clipboard();
            return;
        }
        // Copy: Ctrl+Shift+C copies the mouse selection (never ETX).
        if is_copy(&logical, pressed, &mods) {
            self.copy_selection();
            return;
        }
        // Select all: Ctrl+Shift+A highlights scrollback + grid.
        // (Bare Ctrl+A stays readline's line-start.)
        if is_select_all(&logical, pressed, &mods) {
            self.select_all();
            return;
        }
        // Tabs: new/close/cycle never reach the shell.
        if is_new_tab(&logical, pressed, &mods) {
            self.new_tab();
            return;
        }
        if is_close_tab(&logical, pressed, &mods) {
            if let Some(event_loop) = event_loop {
                self.close_tab(event_loop);
            }
            return;
        }
        if let Some(dir) = is_cycle_tab(&logical, pressed, &mods) {
            self.cycle_tab(dir);
            return;
        }
        // Mission Rail toggle (Ctrl+Shift+M).
        if is_rail_toggle(&logical, pressed, &mods) {
            self.toggle_rail();
            return;
        }
        // Contextual Inspector toggle (Ctrl+Shift+I).
        if is_inspector_toggle(&logical, pressed, &mods) {
            self.toggle_inspector();
            return;
        }
        // Scrollback find: typing goes to the query, never the PTY.
        if is_search(&logical, pressed, &mods) && !self.tabs[self.active].search.on {
            #[cfg(feature = "ghostty-vt")]
            if self.tabs[self.active].engine.is_ghostty() {
                self.ghostty_search_enter();
                return;
            }
            self.tabs[self.active].search.on = true;
            self.tabs[self.active].search.query.clear();
            self.research();
            return;
        }
        if self.tabs[self.active].search.on {
            #[cfg(feature = "ghostty-vt")]
            if self.tabs[self.active].engine.is_ghostty() {
                if !pressed {
                    return;
                }
                let shift = mods.contains(ModifiersState::SHIFT);
                match &logical {
                    Key::Named(NamedKey::Escape) => self.search_exit(),
                    Key::Named(NamedKey::Enter) => {
                        self.search_step(if shift { -1 } else { 1 });
                    }
                    Key::Named(NamedKey::Backspace) => {
                        let mut proposed = self.tabs[self.active].search.query.clone();
                        proposed.pop();
                        self.ghostty_search_apply_query(proposed, std::time::Instant::now());
                    }
                    Key::Character(_) if !mods.contains(ModifiersState::CONTROL) => {
                        if let Some(text) = text {
                            let mut proposed = self.tabs[self.active].search.query.clone();
                            proposed.push_str(text);
                            self.ghostty_search_apply_query(proposed, std::time::Instant::now());
                        }
                    }
                    Key::Character(_) => {}
                    _ => {}
                }
                return;
            }
            if !pressed {
                return;
            }
            let shift = mods.contains(ModifiersState::SHIFT);
            match &logical {
                Key::Named(NamedKey::Escape) => self.search_exit(),
                Key::Named(NamedKey::Enter) => self.search_step(if shift { -1 } else { 1 }),
                Key::Named(NamedKey::Backspace) => {
                    self.tabs[self.active].search.query.pop();
                    self.research();
                }
                Key::Character(_) => {
                    let ctrl = mods.contains(ModifiersState::CONTROL);
                    if !ctrl {
                        if let Some(text) = text {
                            self.tabs[self.active].search.query.push_str(text);
                            self.research();
                        }
                    }
                }
                _ => {}
            }
            return;
        }
        // Agent goal mode toggle: Ctrl+G would otherwise type BEL.
        if is_agent_toggle(&logical, pressed, &mods) {
            self.tabs[self.active].goal_mode = !self.tabs[self.active].goal_mode;
            self.tabs[self.active].ghost.reset();
            self.tabs[self.active].nl_rx = None;
            self.tabs[self.active].nl_wake = false;
            // Leaving goal mode abandons any draft, or it could
            // land and launch after the mode is gone.
            self.tabs[self.active].plan_rx = None;
            self.tabs[self.active].pending_plan = None;
            self.retitle();
            return;
        }
        let is_tab = pressed && matches!(&logical, Key::Named(NamedKey::Tab));
        let is_enter = pressed && matches!(&logical, Key::Named(NamedKey::Enter));
        let is_esc = pressed && matches!(&logical, Key::Named(NamedKey::Escape));
        // F12: one-key undo of the last checkpointed agent step.
        // (While busy the early gate above already swallowed this.)
        // Runs on a thread: git in a giant repo must not hitch frames.
        if pressed && matches!(&logical, Key::Named(NamedKey::F12)) {
            let input = self.current_text().unwrap_or_default();
            if self.tabs[self.active].undo_rx.is_some() {
                // Never swallow silently: a stuck undo used to eat
                // every later F12 with zero feedback.
                self.tabs[self.active]
                    .ghost
                    .notify(input, "(undo already running)".to_string());
                return;
            }
            let cp = self.tabs[self.active]
                .last_journal
                .iter()
                .rev()
                .find_map(|e| e.checkpoint.clone());
            match cp {
                None => {
                    self.tabs[self.active]
                        .ghost
                        .notify(input, "(nothing to undo)".to_string());
                }
                Some(cp) => {
                    let cwd = shell_cwd(&self.tabs[self.active].session);
                    let (tx, rx) = mpsc::channel();
                    self.tabs[self.active].undo_rx = Some(rx);
                    std::thread::spawn(move || {
                        // Wrong-repo use fails closed: reset --hard
                        // with an unknown SHA errors, touching nothing.
                        let res = zet_agent::undo_checkpoint(std::path::Path::new(&cwd), &Some(cp))
                            .map_err(|e| e.to_string());
                        let _ = tx.send(res);
                    });
                }
            }
            return;
        }
        // Tab accepts only a completable history ghost; notices
        // ("…", hints) fall through to the shell untouched.
        if is_tab {
            if let Some(suffix) = self.tabs[self.active].ghost.accept() {
                if let Some(s) = &mut self.tabs[self.active].session {
                    let _ = s.write_all(suffix.as_bytes());
                }
                return;
            }
        }
        // Escape clears ghost / cancels an in-flight answer / exits
        // goal mode; swallowed only when it did something.
        if is_esc {
            let was_pending = self.tabs[self.active].nl_rx.is_some();
            let was_goal = self.tabs[self.active].goal_mode;
            let had_fix = self.tabs[self.active].pending_fix.take().is_some();
            let swallowed = self.tabs[self.active].ghost.cancel();
            if was_pending || was_goal {
                self.tabs[self.active].ghost.dismiss_current();
            }
            self.tabs[self.active].nl_rx = None;
            self.tabs[self.active].nl_wake = false;
            self.tabs[self.active].plan_rx = None;
            self.tabs[self.active].pending_plan = None;
            if self.tabs[self.active].goal_mode {
                self.tabs[self.active].goal_mode = false;
                self.retitle();
            }
            if swallowed || was_pending || was_goal || had_fix {
                return;
            }
        }
        // Enter in goal mode starts an agent turn on the line.
        // With a pending plan, this Enter is the once-and-done
        // approval: the agreed steps run under normal policy.
        // The stored goal runs (approval was for it, not for
        // whatever was typed since).
        if is_enter && self.tabs[self.active].goal_mode {
            let input = self.current_text().unwrap_or_default();
            if !input.trim().is_empty() {
                if let Some((goal, plan)) = self.tabs[self.active].pending_plan.take() {
                    self.start_agent(goal, Some(plan));
                } else {
                    self.start_plan(input);
                }
            }
            return;
        }
        // Modeless routing: `zet <words>` translates the rest;
        // known commands run; unknown first words translate
        // (preview swaps in, never runs blind). The line stays
        // put when there's no model (notice shown).
        if is_enter && self.tabs[self.active].nl_rx.is_none() {
            let input = self.current_text().unwrap_or_default();
            if !input.trim().is_empty() {
                if let Some(rest) = zet_pty::zet_fallback(&input) {
                    // Wake word: an order, not a question.
                    self.start_nl_request(rest, true);
                    return;
                }
                if !self.route_direct(&input) {
                    self.start_nl_request(input, false);
                    return;
                }
            }
        }
        // Enter while an NL answer is in flight: wait for it.
        if is_enter && self.tabs[self.active].nl_rx.is_some() {
            return;
        }
        let ghostty_mode = self.tabs[self.active].engine.is_ghostty();
        let bytes_opt = encode_pty_key(
            &mut self.tabs[self.active].engine,
            &physical,
            &logical,
            text,
            pressed,
            repeat,
            &mods,
        );
        if let Some(bytes) = bytes_opt {
            // Typing clears the mouse selection.
            if pressed {
                self.tabs[self.active].selection = None;
                #[cfg(feature = "ghostty-vt")]
                if ghostty_mode {
                    let result = self.tabs[self.active].engine.clear_selection();
                    if let Err(e) = result {
                        eprintln!("zet: ghostty selection clear failed: {e}");
                    }
                }
            }
            // zet-term keeps its line-discipline erase substitution; Ghostty
            // bytes are the sole encoding authority and are sent unchanged.
            let bytes = apply_erase_character(ghostty_mode, bytes, self.tabs[self.active].erase);
            if let Some(s) = &mut self.tabs[self.active].session {
                if let Err(e) = s.write_all(&bytes) {
                    eprintln!("zet: PTY input write failed: {e}");
                }
            }
            // Settle-probe stamps (ZET_PERF=1 only): Enter on a
            // non-empty line starts the clock; Ctrl+C voids it
            // (aborted typing records no block). NL/goal/agent
            // paths return before here, so this is human shell
            // commands only.
            if self.perf_t0.is_some() {
                if bytes.as_slice() == b"\r" {
                    if self.current_text().is_some_and(|t| !t.trim().is_empty()) {
                        self.cmd_t0 = Some(std::time::Instant::now());
                    }
                } else if bytes.as_slice() == b"\x03" {
                    self.cmd_t0 = None;
                }
            }
        }
    }

    /// Actual terminal viewport pixel geometry from the renderer and layout.
    #[cfg(feature = "ghostty-vt")]
    fn terminal_mouse_geometry(&self) -> Option<crate::ghostty::MouseGeometry> {
        let cell_px = self.renderer.as_ref().map(|r| r.cell_px());
        #[cfg(test)]
        let cell_px = cell_px.or(self.test_cell_px);
        let (cw, ch) = cell_px?;
        let vp = self.frame_layout().term;
        crate::ghostty::MouseGeometry::from_cell_viewport(vp.x, vp.y, vp.cols, vp.rows, cw, ch)
    }

    #[cfg(feature = "ghostty-vt")]
    fn write_mouse_bytes(&mut self, bytes: &[u8]) {
        if let Some(s) = &mut self.tabs[self.active].session {
            if let Err(e) = s.write_all(bytes) {
                eprintln!("zet: PTY mouse write failed: {e}");
            }
        }
    }

    /// Refresh the active tab's Ghostty frame immediately after an explicit
    /// viewport change. A failed update clears the frame so a stale surface is
    /// never presented as the successful scroll result.
    #[cfg(feature = "ghostty-vt")]
    fn refresh_active_ghostty_frame(&mut self) {
        if self.engine_error.is_some() || self.tabs[self.active].engine_error.is_some() {
            return;
        }
        let (frame, background, cursor_shape, frame_error) = {
            let tab = &mut self.tabs[self.active];
            match tab.engine.frame_rich_snapshot_with_background() {
                Ok(Some((frame, background, cursor_shape))) => {
                    (Some(frame), Some(background), Some(cursor_shape), None)
                }
                Ok(None) => (None, None, None, None),
                Err(e) => (None, None, None, Some(e.to_string())),
            }
        };
        self.tabs[self.active].ghostty_frame = frame;
        self.tabs[self.active].ghostty_background = background;
        self.tabs[self.active].ghostty_cursor_shape =
            cursor_shape.unwrap_or(zet_gpu::renderer::GhosttyCursorShape::Block);
        if let Some(err) = frame_error {
            Self::stop_tab_engine_session(&mut self.tabs[self.active], err, true);
        }
    }

    /// Historical local mouse handling: panel/tab focus, selection, copy.
    fn handle_local_mouse_input(&mut self, state: ElementState, button: MouseButton) {
        let ghostty = self
            .tabs
            .get(self.active)
            .is_some_and(|tab| tab.engine.is_ghostty());
        match (button, state) {
            // Left-drag selects; click without drag clears.
            (MouseButton::Left, ElementState::Pressed) => {
                if ghostty {
                    // Observer selection is never used in Ghostty mode.
                    self.tabs[self.active].selection = None;
                    self.tabs[self.active].selecting = false;
                }
                if let Some((x, y)) = self.mouse_px {
                    let cell_px = self.renderer.as_ref().map(|r| r.cell_px());
                    #[cfg(all(test, feature = "ghostty-vt"))]
                    let cell_px = cell_px.or(self.test_cell_px);
                    let (cw, ch) = cell_px.unwrap_or((1, 1));
                    self.handle_mouse_click(x, y, cw, ch);
                }
            }
            (MouseButton::Left, ElementState::Released) => {
                if ghostty {
                    let was_selecting = self.tabs[self.active].selecting;
                    self.tabs[self.active].selecting = false;
                    self.tabs[self.active].selection = None;
                    #[cfg(feature = "ghostty-vt")]
                    if was_selecting {
                        let position = self.mouse_px;
                        let geometry = self.terminal_mouse_geometry();
                        let result = {
                            let tab = &mut self.tabs[self.active];
                            tab.engine.end_selection(position, geometry)
                        };
                        if let Err(e) = result {
                            eprintln!("zet: ghostty selection release failed: {e}");
                        } else {
                            // Select-to-copy: only an active native selection
                            // reaches the clipboard; click-without-drag has no
                            // selection after the press cleared it.
                            self.copy_selection();
                        }
                    }
                    #[cfg(not(feature = "ghostty-vt"))]
                    let _ = was_selecting;
                    return;
                }
                self.tabs[self.active].selecting = false;
                if self.tabs[self.active]
                    .selection
                    .is_some_and(|s| s.is_empty())
                {
                    self.tabs[self.active].selection = None;
                } else if self.tabs[self.active].selection.is_some() {
                    // Select-to-copy: a finished drag lands in the
                    // clipboard with confirmation, no second gesture.
                    self.copy_selection();
                }
            }
            // Right-click copies the selection (terminal convention).
            (MouseButton::Right, ElementState::Pressed) => {
                if ghostty {
                    self.tabs[self.active].selection = None;
                    self.copy_selection();
                    return;
                }
                self.copy_selection();
            }
            _ => {}
        }
    }

    fn handle_mouse_input_event(&mut self, state: ElementState, button: MouseButton) {
        if self.mission_overlay_owns_pointer() {
            return;
        }
        self.needs_draw = true;
        // Clicking inside the live terminal is interaction: retire the
        // identity before selection or PTY routing runs.
        if state == ElementState::Pressed && self.mouse_cell().is_some() {
            self.welcome.dismiss();
        }
        #[cfg(feature = "ghostty-vt")]
        if self
            .tabs
            .get(self.active)
            .is_some_and(|t| t.engine.is_ghostty())
        {
            self.handle_ghostty_mouse_input(state, button);
            return;
        }
        self.handle_local_mouse_input(state, button);
    }

    #[cfg(feature = "ghostty-vt")]
    fn handle_ghostty_mouse_input(&mut self, state: ElementState, button: MouseButton) {
        let was_app_button = self.mouse_pressed.contains(&button);
        if state == ElementState::Released {
            self.mouse_pressed.retain(|b| *b != button);
        }
        let geometry = self.terminal_mouse_geometry();
        let position = self.mouse_px;
        let inside = match (geometry, position) {
            (Some(geometry), Some((x, y))) => geometry.local_point(x, y).is_some(),
            _ => false,
        };
        // ZET chrome (tab bar, rail, inspector, overlay) always owns presses
        // that begin outside the terminal, even while the app captures the
        // terminal area. The captured button is cleared on release before any
        // routing. When the authoritative tracking query succeeds and tracking
        // remains active, an out-of-viewport captured release is forwarded to
        // the encoder so the TUI cannot keep a stuck button; protocol bytes
        // are still emitted only when the active mode/format permits them,
        // and outside position alone does not suppress a mode-eligible
        // release. If the tracking query errors or tracking is disabled, the
        // captured button is cleared without protocol output.
        if state == ElementState::Pressed && !inside {
            if !was_app_button {
                self.handle_local_mouse_input(state, button);
            }
            return;
        }
        if state == ElementState::Released && !inside && !was_app_button {
            self.handle_local_mouse_input(state, button);
            return;
        }
        let (Some(geometry), Some((x, y))) = (geometry, position) else {
            if !was_app_button {
                self.handle_local_mouse_input(state, button);
            }
            return;
        };
        let tracking = match self.tabs[self.active].engine.mouse_tracking_active() {
            Ok(tracking) => tracking,
            Err(e) => {
                eprintln!("zet: ghostty mouse mode query failed: {e}");
                return;
            }
        };
        if !tracking {
            if !was_app_button {
                self.handle_local_mouse_input(state, button);
            }
            return;
        }
        if state == ElementState::Pressed {
            if !self.mouse_pressed.contains(&button) {
                self.mouse_pressed.push(button);
            }
            if button == MouseButton::Left {
                self.focus = Focus::Terminal;
                self.needs_draw = true;
            }
        }
        let action = match state {
            ElementState::Pressed => crate::ghostty::MouseAction::Press,
            ElementState::Released => crate::ghostty::MouseAction::Release,
        };
        let any_button_pressed = !self.mouse_pressed.is_empty();
        let mapped = ghostty_mouse_button(button);
        let mods = self.mods;
        let result = self.tabs[self.active]
            .engine
            .encode_mouse(crate::ghostty::MouseInput {
                action,
                button: Some(mapped),
                mods,
                x,
                y,
                geometry,
                any_button_pressed,
            });
        match result {
            Ok(Some(bytes)) if !bytes.is_empty() => self.write_mouse_bytes(&bytes),
            Ok(_) => {}
            Err(e) => eprintln!("zet: ghostty mouse encode error: {e}"),
        }
    }

    #[cfg(feature = "ghostty-vt")]
    fn handle_ghostty_cursor_moved(&mut self) {
        let Some((x, y)) = self.mouse_px else {
            return;
        };
        let Some(geometry) = self.terminal_mouse_geometry() else {
            return;
        };
        let tracking = match self.tabs[self.active].engine.mouse_tracking_active() {
            Ok(tracking) => tracking,
            Err(e) => {
                eprintln!("zet: ghostty mouse mode query failed: {e}");
                return;
            }
        };
        if !tracking {
            // Observer selection is never extended in Ghostty mode. A local
            // drag (press routed to ZET because the app did not own it)
            // updates only the terminal-owned Ghostty selection.
            self.tabs[self.active].selection = None;
            if self.tabs[self.active].selecting {
                let result = {
                    let tab = &mut self.tabs[self.active];
                    tab.engine.update_selection(x, y, geometry)
                };
                match result {
                    Ok(()) => self.refresh_active_ghostty_frame(),
                    Err(e) => {
                        self.tabs[self.active].selecting = false;
                        eprintln!("zet: ghostty selection update failed: {e}");
                    }
                }
            }
            return;
        }
        // Pass out-of-viewport coordinates to the pinned encoder so captured
        // drags keep reporting on motion-capable modes; the encoder drops
        // out-of-viewport motion when no button is held.
        let button = self
            .mouse_pressed
            .first()
            .copied()
            .map(ghostty_mouse_button);
        let any_button_pressed = !self.mouse_pressed.is_empty();
        let mods = self.mods;
        let result = self.tabs[self.active]
            .engine
            .encode_mouse(crate::ghostty::MouseInput {
                action: crate::ghostty::MouseAction::Motion,
                button,
                mods,
                x,
                y,
                geometry,
                any_button_pressed,
            });
        match result {
            Ok(Some(bytes)) if !bytes.is_empty() => self.write_mouse_bytes(&bytes),
            Ok(_) => {}
            Err(e) => eprintln!("zet: ghostty mouse encode error: {e}"),
        }
    }

    fn handle_cursor_moved_event(&mut self, position: winit::dpi::PhysicalPosition<f64>) {
        if self.mission_overlay_owns_pointer() {
            return;
        }
        let previous = self.mouse_px;
        self.mouse_px = Some((position.x, position.y));
        if previous != self.mouse_px {
            self.needs_draw = true;
        }
        #[cfg(feature = "ghostty-vt")]
        if self
            .tabs
            .get(self.active)
            .is_some_and(|t| t.engine.is_ghostty())
        {
            self.handle_ghostty_cursor_moved();
            return;
        }
        if self.tabs[self.active].selecting {
            if let Some(cell) = self.mouse_cell() {
                if let Some(sel) = &mut self.tabs[self.active].selection {
                    sel.active = zet_gpu::selection::CellPos {
                        col: cell.col,
                        row: cell.row,
                    };
                    self.needs_draw = true;
                }
            }
        }
    }

    #[cfg(feature = "ghostty-vt")]
    fn handle_ghostty_mouse_wheel(&mut self, lines: isize) {
        if lines == 0 {
            return;
        }
        let Some((x, y)) = self.mouse_px else {
            return;
        };
        let Some(geometry) = self.terminal_mouse_geometry() else {
            return;
        };
        if geometry.local_point(x, y).is_none() {
            return;
        }
        let tracking = match self.tabs[self.active].engine.mouse_tracking_active() {
            Ok(tracking) => tracking,
            Err(e) => {
                eprintln!("zet: ghostty mouse mode query failed: {e}");
                return;
            }
        };
        if !tracking {
            let alt = {
                let tab = &self.tabs[self.active];
                match tab.engine.alt_active(&tab.term) {
                    Ok(alt) => alt,
                    Err(e) => {
                        eprintln!("zet: ghostty alternate-screen query failed: {e}");
                        return;
                    }
                }
            };
            // Non-tracking wheel clears selection on both screens before any
            // return or scroll.
            self.tabs[self.active].selection = None;
            self.tabs[self.active].selecting = false;
            let result = self.tabs[self.active].engine.clear_selection();
            if let Err(e) = result {
                eprintln!("zet: ghostty selection clear failed: {e}");
                return;
            }
            if alt {
                // The alternate screen has no scrollback: fail closed rather
                // than scrolling Ghostty history or the passive observer.
                self.refresh_active_ghostty_frame();
                return;
            }
            let delta = ghostty_scroll_delta(lines);
            match self.tabs[self.active].engine.scroll_viewport(delta) {
                Ok(()) => {
                    #[cfg(feature = "ghostty-vt")]
                    self.ghostty_search_terminal_mutated(self.active);
                    self.refresh_active_ghostty_frame();
                }
                Err(e) => eprintln!("zet: ghostty viewport scroll failed: {e}"),
            }
            return;
        }
        let count = lines.saturating_abs().min(10) as usize;
        let button = if lines > 0 {
            crate::ghostty::MouseButton::Four
        } else {
            crate::ghostty::MouseButton::Five
        };
        let mods = self.mods;
        let any_button_pressed = !self.mouse_pressed.is_empty();
        let mut out = Vec::new();
        for _ in 0..count {
            match self.tabs[self.active]
                .engine
                .encode_mouse(crate::ghostty::MouseInput {
                    action: crate::ghostty::MouseAction::Press,
                    button: Some(button),
                    mods,
                    x,
                    y,
                    geometry,
                    any_button_pressed,
                }) {
                Ok(Some(bytes)) => out.extend_from_slice(&bytes),
                Ok(None) => {}
                Err(e) => {
                    eprintln!("zet: ghostty mouse encode error: {e}");
                    return;
                }
            }
        }
        if !out.is_empty() {
            self.write_mouse_bytes(&out);
        }
    }

    fn handle_mouse_wheel_event(&mut self, delta: MouseScrollDelta) {
        if self.mission_overlay_owns_pointer() {
            return;
        }
        self.needs_draw = true;
        // Wheel interaction over the terminal retires the identity
        // before scrollback or mouse protocol handling changes the
        // view underneath it.
        if self.terminal_mouse_cell().is_some() {
            self.welcome.dismiss();
        }
        // Wheel notch: 3 lines (LineDelta) or ~1 line per 20px.
        let lines = match delta {
            MouseScrollDelta::LineDelta(_, y) => (y * 3.0).round() as isize,
            MouseScrollDelta::PixelDelta(p) => (p.y / 20.0).round() as isize,
        };
        #[cfg(feature = "ghostty-vt")]
        if self
            .tabs
            .get(self.active)
            .is_some_and(|t| t.engine.is_ghostty())
        {
            self.handle_ghostty_mouse_wheel(lines);
            return;
        }
        let action = {
            let tab = &self.tabs[self.active];
            match tab.engine.mouse_state(&tab.term) {
                Some((mouse_mode, mouse_sgr, alt_active)) => mouse_report::wheel_action(
                    mouse_mode,
                    mouse_sgr,
                    alt_active,
                    lines,
                    self.terminal_mouse_cell(),
                ),
                // Ghostty mode never reaches this legacy tuple path.
                None => mouse_report::WheelAction::Scroll(lines),
            }
        };
        match action {
            mouse_report::WheelAction::Report(events) => {
                if let Some(s) = &mut self.tabs[self.active].session {
                    for bytes in events {
                        let _ = s.write_all(&bytes);
                    }
                }
            }
            mouse_report::WheelAction::AltArrows { up, count } => {
                if let Some(s) = &mut self.tabs[self.active].session {
                    let seq: &[u8] = if up { b"\x1b[A" } else { b"\x1b[B" };
                    for _ in 0..count {
                        let _ = s.write_all(seq);
                    }
                }
            }
            mouse_report::WheelAction::Scroll(lines) => {
                // Scrollback selection belongs to the previous view.
                self.tabs[self.active].selection = None;
                self.tabs[self.active].selecting = false;
                if lines > 0 {
                    self.tabs[self.active].term.scroll_view_up(lines as usize);
                } else {
                    self.tabs[self.active]
                        .term
                        .scroll_view_down(lines.saturating_abs() as usize);
                }
            }
            mouse_report::WheelAction::Ignore => {}
        }
    }
}

/// Keychain search order, shared by spec validation and client builds
/// so the two can never drift apart (env first, OS keychain second).
fn with_keychains<T>(f: impl FnOnce(&[&dyn zet_models::keys::Keychain]) -> T) -> T {
    use zet_models::keys::{EnvKeychain, SystemKeychain};
    let env = EnvKeychain;
    let sys = SystemKeychain;
    let chains: [&dyn zet_models::keys::Keychain; 2] = [&env, &sys];
    f(&chains)
}

/// Build a concrete (Send) model suggester from a spec string.
fn build_suggester(
    spec: &str,
) -> Option<zet_suggest::ModelSuggester<zet_models::Metered<zet_models::Client>>> {
    build_client(spec).map(zet_suggest::ModelSuggester::new)
}

/// Concrete model client for agent turns (Send; built per request).
/// The opencode: provider yields the Go gateway client (session
/// headers + chat/responses fallback); everything else is OpenAI-shape.
/// Metered: every call logs estimated tokens to ~/.zet/usage.jsonl.
fn build_client(spec: &str) -> Option<zet_models::Metered<zet_models::Client>> {
    use zet_models::Provider;
    let provider = with_keychains(|chains| zet_models::keys::resolve_provider(spec, chains).ok())?;
    let client = match provider {
        Provider::Go { api_key, model } => zet_models::Client::Go(zet_models::go::GoClient::new(
            zet_models::go::GO_BASE_URL.to_string(),
            api_key,
            model,
        )),
        Provider::OpenAICompat {
            base_url,
            api_key,
            model,
        } => zet_models::Client::OpenAI(zet_models::openai::OpenAICompat::new(
            base_url, api_key, model,
        )),
        Provider::Local { endpoint, model } => zet_models::Client::OpenAI(
            zet_models::openai::OpenAICompat::new(endpoint, String::new(), model),
        ),
    };
    Some(zet_models::Metered::new(
        client,
        spec,
        zet_models::metered::default_log(),
    ))
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let window = Arc::new(
            event_loop
                .create_window(self.initial_window_attributes())
                .unwrap(),
        );
        let mut renderer = pollster::block_on(Renderer::new(window.clone())).unwrap();
        renderer.set_perf_enabled(self.perf_t0.is_some());
        let (cw, ch) = renderer.cell_px();
        let size = window.inner_size();
        let cols = ((size.width / cw).max(20) as usize).min(500);
        let rows = ((size.height / ch).max(10) as usize).min(200);
        self.cols = cols;
        self.rows = rows;
        // fit_all shrinks grids by the tab-bar row when tabbed.
        self.fit_all();
        self.window = Some(window);
        self.renderer = Some(renderer);
        if let Some(renderer) = &self.renderer {
            let (fg, bg) = renderer.default_colors();
            for tab in &mut self.tabs {
                tab.term.set_default_colors(fg, bg);
            }
        }
        // Heartbeat re-armed every about_to_wait; this initial value only
        // covers the first idle gap (events and the PTY proxy wake sooner).
        event_loop.set_control_flow(ControlFlow::WaitUntil(std::time::Instant::now() + FRAME));
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: ()) {
        // PTY reader thread has bytes: prompt frame, coalesced by the flag.
        self.needs_draw = true;
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // A goal handed to us on the command line (`zet "fix the test"`)
        // starts as soon as the shell reports its first prompt.
        if self.pending_goal.is_some() && self.shell_reported_prompt() {
            if let Some(goal) = self.pending_goal.take() {
                self.start_agent(goal, None);
            }
        }
        let now = std::time::Instant::now();
        #[cfg(feature = "ghostty-vt")]
        self.service_ghostty_search_at(now);
        // Requesting unconditionally here would keep a redraw permanently
        // pending and the loop would never sleep — the original spin.
        // Accounting precedence: a pending needs_draw request wins over the
        // heartbeat when both are due.
        let heartbeat_due = now >= self.last_frame + FRAME;
        if let Some(kind) = perf_activity::redraw_request_kind(self.needs_draw, heartbeat_due) {
            if let Some(w) = &self.window {
                w.request_redraw();
                if let Some(r) = &mut self.renderer {
                    match kind {
                        perf_activity::RedrawRequestKind::NeedsDraw => r.note_needs_draw_request(),
                        perf_activity::RedrawRequestKind::HeartbeatOnly => {
                            r.note_heartbeat_only_request()
                        }
                    }
                }
            }
        }
        let wake = self.last_frame + FRAME;
        #[cfg(feature = "ghostty-vt")]
        let wake = match self.ghostty_search_deadline() {
            Some(deadline) => wake.min(deadline),
            None => wake,
        };
        event_loop.set_control_flow(ControlFlow::WaitUntil(wake));
    }

    /// Safety net for any winit shutdown path not named above. Explicit
    /// paths finalize first; the idempotence guard makes this a no-op then.
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.finalize_all_tabs_for_exit();
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _id: winit::window::WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => {
                self.finalize_all_tabs_for_exit();
                event_loop.exit();
            }
            WindowEvent::ModifiersChanged(m) => {
                self.mods = m.state();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                self.key_repeat = event.repeat;
                self.handle_key_event(
                    event.physical_key,
                    event.logical_key.clone(),
                    event.text.as_deref(),
                    event.state == ElementState::Pressed,
                    event.repeat,
                    self.mods,
                    Some(event_loop),
                );
            }

            WindowEvent::Resized(size) => {
                self.needs_draw = true;
                self.welcome.release_placement();
                if let Some(r) = &mut self.renderer {
                    let (cw, ch) = r.cell_px();
                    r.resize(size.width, size.height);
                    let cols = ((size.width / cw).max(20) as usize).min(500);
                    let rows = ((size.height / ch).max(10) as usize).min(200);
                    self.cols = cols;
                    self.rows = rows;
                    // fit_all shrinks grids by the tab-bar row when tabbed.
                    self.fit_all();
                }
            }
            WindowEvent::RedrawRequested => {
                self.pump();
                if self.tabs[self.active].dead {
                    // Shell death is an application exit like any other:
                    // finalize every tab through the same idempotent path
                    // before leaving the event loop.
                    self.finalize_all_tabs_for_exit();
                    event_loop.exit();
                    return;
                }
                // Drag-select autoscroll: holding the mouse past the
                // top/bottom edge walks the view each frame so the
                // selection reaches off-screen text. Ghostty mode has no
                // authoritative selection yet, so never scroll its observer.
                if self.tabs[self.active].selecting && !self.tabs[self.active].engine.is_ghostty() {
                    if let (Some((_, my)), Some(r)) = (self.mouse_px, self.renderer.as_ref()) {
                        let (_, ch) = r.cell_px();
                        let view_h = self.rows as f64 * ch.max(1) as f64;
                        let lines =
                            zet_gpu::selection::drag_scroll_lines(my, view_h, ch.max(1) as f64);
                        if lines != 0 {
                            let before = self.tabs[self.active].term.view_offset();
                            if lines > 0 {
                                self.tabs[self.active].term.scroll_view_up(lines as usize);
                            } else {
                                self.tabs[self.active]
                                    .term
                                    .scroll_view_down((-lines) as usize);
                            }
                            if let Some(cell) = self.mouse_cell() {
                                if let Some(sel) = &mut self.tabs[self.active].selection {
                                    let next = zet_gpu::selection::CellPos {
                                        col: cell.col,
                                        row: cell.row,
                                    };
                                    if sel.active != next {
                                        sel.active = next;
                                        self.needs_draw = true;
                                    }
                                }
                            }
                            if self.tabs[self.active].term.view_offset() != before {
                                self.needs_draw = true;
                            }
                        }
                    }
                }
                // Snapshot draw params before borrowing the renderer:
                // bar offset, labels, selection are Copy/owned.
                let (bar, cols, active) = (self.bar_rows(), self.cols, self.active);
                let labels = self.tab_labels();
                let sel = if self.tabs[self.active].engine.is_ghostty() {
                    None
                } else {
                    self.tabs[self.active].selection
                };
                let ghost = self.tabs[self.active].ghost.visible().map(|g| {
                    let (cx, cy) = self.tabs[self.active].term.cursor();
                    (cx, cy, g.to_string())
                });
                // Search hits snapshot (owned; renderer borrows below).
                let search = self.search_highlights();
                let rail_cols = self.rail_cols();
                self.refresh_chrome();
                self.refresh_inspector();
                let vp = self.frame_layout().term;
                let gpu_vp = zet_gpu::renderer::Viewport {
                    x: vp.x,
                    y: vp.y,
                    cols: vp.cols,
                    rows: vp.rows,
                };
                #[cfg(feature = "ghostty-vt")]
                let ghostty_search_overlay = self.ghostty_search_render_overlay(gpu_vp);
                #[cfg(feature = "ghostty-vt")]
                let search_status = if self.engine_error.is_none() {
                    self.ghostty_search_status_text()
                } else {
                    None
                };
                let rail_snapshot = if rail_cols > 0 {
                    self.chrome.snapshot_handle()
                } else {
                    None
                };
                let rail_hover_row = self.hovered_rail_row();
                let inspector_vp_layout = self.frame_layout().inspector;
                let inspector_hover_row = self.hovered_inspector_row();
                let inspector_cols = inspector_vp_layout.map_or(0, |vp| vp.cols as usize);
                let inspector_snapshot = self.inspector_cache.snapshot_handle();
                let inspector_output = self.inspector_output.as_deref();
                let inspector_expanded = self.inspector_expanded();
                // Plan before borrowing the renderer. The identity is planned
                // from the terminal grid, and in Ghostty mode that grid is only
                // an observer, so the identity would decorate the wrong
                // surface; skip it there rather than mislead.
                let welcome = if self.tabs[self.active].engine.is_ghostty() {
                    None
                } else {
                    self.welcome
                        .present(&self.tabs[self.active].term, gpu_vp.cols, gpu_vp.rows)
                        .cloned()
                };
                let perf_stage_enabled = self.perf_t0.is_some();
                let stage_redraw_id = perf_stage_enabled.then(perf_stage::next_redraw_id);
                let stage_total_start =
                    perf_stage::enabled_timestamp(perf_stage_enabled, std::time::Instant::now);
                let stage_engine =
                    perf_stage_enabled.then(|| self.tabs[self.active].engine.kind().as_str());
                if let (Some(r), Some(_)) = (&mut self.renderer, &self.window) {
                    let stage_terminal_start =
                        perf_stage::enabled_timestamp(perf_stage_enabled, std::time::Instant::now);
                    if let Some(err) = self
                        .engine_error
                        .clone()
                        .or_else(|| self.tabs[self.active].engine_error.clone())
                    {
                        // Explicit failure surface. The legacy grid is never
                        // painted as if the selected engine were running.
                        Self::draw_engine_error(r, gpu_vp, &err);
                    } else {
                        #[cfg(feature = "ghostty-vt")]
                        if self.tabs[self.active].engine.is_ghostty() {
                            match &self.tabs[self.active].ghostty_frame {
                                Some(frame) => {
                                    let background = self.tabs[self.active]
                                        .ghostty_background
                                        .unwrap_or(zet_gpu::renderer::GHOSTTY_DEFAULT_BG);
                                    let cursor_shape = self.tabs[self.active].ghostty_cursor_shape;
                                    r.draw_ghostty_rich_frame_with_search_background_and_cursor_shape(
                                        frame,
                                        gpu_vp,
                                        ghostty_search_overlay.as_ref(),
                                        background,
                                        cursor_shape,
                                    );
                                }
                                None => r.draw_fill(gpu_vp, zet_gpu::renderer::RAIL_BG),
                            }
                        } else {
                            r.draw_terminal_in(&self.tabs[self.active].term, gpu_vp, sel);
                        }
                        #[cfg(not(feature = "ghostty-vt"))]
                        r.draw_terminal_in(&self.tabs[self.active].term, gpu_vp, sel);
                    }
                    let stage_terminal_end =
                        perf_stage::enabled_timestamp(perf_stage_enabled, std::time::Instant::now);
                    if self.focus == Focus::Terminal {
                        let (cw, ch) = r.cell_px();
                        let tx = gpu_vp.x.saturating_mul(cw);
                        let ty = gpu_vp.y.saturating_mul(ch);
                        let tw = gpu_vp.cols.saturating_mul(cw);
                        let th = gpu_vp.rows.saturating_mul(ch);
                        let glow = zet_gpu::renderer::PANEL_VIOLET;
                        r.draw_rect_px(tx, ty, 2, th, glow);
                        r.draw_rect_px(tx.saturating_add(tw.saturating_sub(2)), ty, 2, th, glow);
                        r.draw_rect_px(tx, ty, tw, 2, glow);
                        r.draw_rect_px(tx, ty.saturating_add(th.saturating_sub(2)), tw, 2, glow);
                    }
                    if let Some(presentation) = &welcome {
                        welcome::draw(r, gpu_vp, presentation);
                    }
                    if rail_cols > 0 {
                        let rail_vp = zet_gpu::renderer::Viewport {
                            x: 0,
                            y: bar as u32,
                            cols: rail_cols as u32,
                            rows: (self.rows.saturating_sub(bar)) as u32,
                        };
                        r.draw_fill(rail_vp, zet_gpu::renderer::RAIL_BG);
                        if self.mission.mode {
                            Self::draw_mission_rail(
                                r,
                                rail_vp,
                                &self.mission,
                                self.focus == Focus::Rail,
                            );
                        } else if let Some(snapshot) = rail_snapshot.as_ref() {
                            Self::draw_rail(
                                r,
                                rail_vp,
                                snapshot,
                                self.rail_sel,
                                self.inspector_sel_id,
                                rail_hover_row,
                                self.focus == Focus::Rail,
                            );
                        }
                    }
                    // Draw the evidence instrument after terminal and rail
                    // surfaces so its seams stay crisp without touching PTY
                    // cells or changing the established hit-test contract.
                    if inspector_cols > 0 {
                        if let Some(insp_layout_vp) = inspector_vp_layout {
                            let insp_vp = zet_gpu::renderer::Viewport {
                                x: insp_layout_vp.x,
                                y: insp_layout_vp.y,
                                cols: insp_layout_vp.cols,
                                rows: insp_layout_vp.rows,
                            };
                            let agent_snapshot =
                                if self.inspector_view == panels::InspectorView::Agents {
                                    let snap = self.agent_observations.snapshot(
                                        std::time::SystemTime::now()
                                            .duration_since(std::time::UNIX_EPOCH)
                                            .map(|d| d.as_millis() as u64)
                                            .unwrap_or(0),
                                    );
                                    let count = snap.observations.len();
                                    if self.agent_list_offset > count {
                                        self.agent_list_offset = 0;
                                    }
                                    // Rebind stale selection by stable key.
                                    if let Some(key) = &self.agent_inspector_key {
                                        if let Some(pos) =
                                            snap.observations.iter().position(|o| o.key() == *key)
                                        {
                                            self.agent_inspector_sel = Some(pos);
                                            self.agent_inspector_sel_id = Some(key.id.0);
                                        } else {
                                            self.agent_inspector_sel = None;
                                            self.agent_inspector_sel_id = None;
                                            self.agent_inspector_key = None;
                                        }
                                    }
                                    Some(snap)
                                } else {
                                    None
                                };
                            if self.mission.mode {
                                Self::draw_mission_inspector(
                                    r,
                                    insp_vp,
                                    &self.mission,
                                    self.focus == Focus::Inspector,
                                );
                            } else {
                                Self::draw_inspector(
                                    r,
                                    insp_vp,
                                    inspector_snapshot,
                                    agent_snapshot,
                                    self.agent_list_offset,
                                    if self.inspector_view == panels::InspectorView::Agents {
                                        self.agent_inspector_sel_id.map(|x| x as i64)
                                    } else {
                                        self.inspector_sel_id
                                    },
                                    inspector_output,
                                    self.inspector_output_truncated,
                                    inspector_hover_row,
                                    self.focus == Focus::Inspector,
                                    self.inspector_view,
                                    inspector_expanded,
                                    self.agent_detail_expanded,
                                    self.agent_detail_offset,
                                    self.agent_evidence_open,
                                    self.agent_evidence.as_ref(),
                                    self.agent_evidence_offset,
                                    !self.evidence_refs.is_empty(),
                                );
                            }
                            if self.focus == Focus::Inspector {
                                let (cw, ch) = r.cell_px();
                                let fx = insp_vp.x.saturating_mul(cw).saturating_add(3);
                                let fy = insp_vp.y.saturating_mul(ch).saturating_add(2);
                                let fw = insp_vp.cols.saturating_mul(cw).saturating_sub(6);
                                let fh = insp_vp.rows.saturating_mul(ch).saturating_sub(4);
                                r.draw_rect_px(fx, fy, 2, fh, zet_gpu::renderer::PANEL_CYAN);
                                r.draw_rect_px(
                                    fx.saturating_add(fw.saturating_sub(2)),
                                    fy,
                                    2,
                                    fh,
                                    zet_gpu::renderer::PANEL_CYAN,
                                );
                                r.draw_rect_px(fx, fy, fw, 2, zet_gpu::renderer::PANEL_CYAN);
                                r.draw_rect_px(
                                    fx,
                                    fy.saturating_add(fh.saturating_sub(2)),
                                    fw,
                                    2,
                                    zet_gpu::renderer::PANEL_CYAN,
                                );
                            }
                        }
                    }
                    if let Some(input) = &self.mission.input {
                        Self::draw_mission_overlay(
                            r,
                            gpu_vp,
                            input,
                            self.mission.input_error.as_deref(),
                        );
                    }
                    if bar > 0 {
                        let chrome_mode = if inspector_cols > 0 {
                            "MISSION CONTROL"
                        } else if rail_cols > 0 {
                            "WORKSPACE"
                        } else {
                            "TERMINAL FOCUS"
                        };
                        Self::draw_app_chrome(r, cols as u32, rail_cols as u32, bar, chrome_mode);
                        r.draw_tabbar_surface_at(active, labels.len(), cols, rail_cols, bar - 1);
                        Self::draw_ui_tabbar(r, &labels, active, cols, rail_cols, bar - 1);
                    }
                    if let Some((cx, cy, g)) = ghost {
                        r.draw_ghost(gpu_vp, cy, cx, &g);
                    }
                    if let Some((hits, cur)) = &search {
                        r.draw_search(&self.tabs[self.active].term, hits, *cur, gpu_vp);
                    }
                    #[cfg(feature = "ghostty-vt")]
                    if let Some(status) = &search_status {
                        r.draw_search_status(gpu_vp, status);
                    }
                    let stage_total_end =
                        perf_stage::enabled_timestamp(perf_stage_enabled, std::time::Instant::now);
                    if self.perf_t0.is_some() {
                        let render_t0 = std::time::Instant::now();
                        r.render();
                        eprintln!("perf: render_submit_us={}", render_t0.elapsed().as_micros());
                    } else {
                        r.render();
                    }
                    if let (
                        Some(redraw_id),
                        Some(total_start),
                        Some(terminal_start),
                        Some(terminal_end),
                        Some(total_end),
                        Some(stage_engine),
                    ) = (
                        stage_redraw_id,
                        stage_total_start,
                        stage_terminal_start,
                        stage_terminal_end,
                        stage_total_end,
                        stage_engine,
                    ) {
                        #[cfg(feature = "ghostty-vt")]
                        let has_ghostty_frame = self.tabs[self.active].ghostty_frame.is_some();
                        #[cfg(not(feature = "ghostty-vt"))]
                        let has_ghostty_frame = false;
                        let outcome = perf_stage::classify_outcome(
                            self.engine_error.is_some(),
                            self.tabs[self.active].engine.is_ghostty(),
                            has_ghostty_frame,
                        );
                        let durations = perf_stage::stage_durations(
                            total_start,
                            terminal_start,
                            terminal_end,
                            total_end,
                        );
                        eprintln!(
                            "{}",
                            (perf_stage::StageRecord {
                                redraw_id,
                                engine: stage_engine,
                                outcome,
                                durations,
                            })
                            .format()
                        );
                    }
                    self.last_frame = std::time::Instant::now();
                    self.needs_draw = false;
                    self.note_frame();
                }
                // No re-arm here: about_to_wait drives the heartbeat.
            }
            WindowEvent::MouseInput { state, button, .. } => {
                self.handle_mouse_input_event(state, button);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                self.handle_mouse_wheel_event(delta);
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.handle_cursor_moved_event(position);
            }
            _ => {}
        }
    }
}

/// Open the window and run the event loop until the window closes.
///
/// `goal` is the turn to start once the shell is up: `None` opens the
/// window exactly as before (the human types), `Some(goal)` starts that
/// agent turn as soon as the active tab reaches its first prompt.
pub fn run(goal: Option<String>) -> std::io::Result<()> {
    zet_gpu::perf_mark("main");
    // Resolve the live engine once, before anything is spawned: an explicit
    // request this build cannot honour fails here with a clear message
    // instead of opening a window under a false engine identity.
    let engine_kind = crate::terminal_engine::select_from_env().map_err(std::io::Error::other)?;
    let (prog, hook) = shell_program();
    let shell_name = prog.clone();
    // Establish the instrumentation origin before shell/session startup.
    // ZET_PERF is read once here; terminal instances receive the resulting
    // enabled flag explicitly.
    let perf_enabled = std::env::var_os("ZET_PERF").is_some();
    let perf_t0 = perf_enabled.then(|| {
        zet_gpu::perf_mark("perf_t0_init");
        std::time::Instant::now()
    });
    let event_loop = EventLoop::new().map_err(io_error)?;
    // Wake the loop the moment PTY bytes land: output renders instantly
    // instead of waiting for the heartbeat.
    let proxy = event_loop.create_proxy();
    let mut tab = Tab::spawn(&prog, hook.clone(), proxy.clone(), engine_kind)
        .map_err(std::io::Error::other)?;
    tab.term.set_perf_enabled(perf_enabled);
    // Model for plain-language input: explicit ZET_INLINE_SPEC (launch config)
    // wins; else the persisted `zet inline` choice re-read per request;
    // else zero-config local when ollama serves a preferred model.
    let env_spec = std::env::var("ZET_INLINE_SPEC").ok();
    let startup_spec = match &env_spec {
        Some(_) => None,
        None => {
            zet_models::keys::autodetect_local().inspect(|s| eprintln!("zet: inline model {s}"))
        }
    };
    let mut app = App {
        window: None,
        renderer: None,
        tabs: vec![tab],
        active: 0,
        shell_name,
        prog: prog.clone(),
        hook: hook.clone(),
        wake: Some(proxy),
        mods: ModifiersState::empty(),
        key_repeat: false,
        cols: 80,
        rows: 24,
        layout: crate::window::layout::LayoutMode::TerminalFocus.layout(),
        focus: Focus::Terminal,
        rail_sel: 0,
        chrome: panels::ChromeCache::new(),
        inspector_sel: None,
        inspector_sel_id: None,
        inspector_view: panels::InspectorView::Session,
        inspector_output: None,
        inspector_output_id: None,
        inspector_output_truncated: false,
        inspector_expanded_id: None,
        inspector_cache: panels::InspectorCache::new(),
        agent_observations: zet_agent_observe::AgentObservationStore::new(256),
        agent_inspector_sel: None,
        agent_inspector_sel_id: None,
        agent_inspector_key: None,
        agent_list_offset: 0,
        agent_detail_expanded: false,
        agent_detail_offset: 0,
        agent_evidence_open: false,
        agent_evidence: None,
        agent_evidence_offset: 0,
        evidence_refs: Vec::new(),
        evidence_ref_baselines: Vec::new(),
        evidence_ref_index: 0,
        evidence_ref_cwd: None,
        evidence_ref_root: None,
        evidence_ref_notice: None,
        #[cfg(test)]
        chrome_query_count: 0,
        #[cfg(test)]
        chrome_build_count: 0,
        env_spec,
        startup_spec,
        known: zet_pty::KnownCommands::from_env(),
        mouse_px: None,
        #[cfg(feature = "ghostty-vt")]
        mouse_pressed: Vec::new(),
        #[cfg(all(test, feature = "ghostty-vt"))]
        test_cell_px: None,
        last_frame: std::time::Instant::now(),
        needs_draw: true,
        perf_t0,
        perf_input: None,
        perf_frames: 0,
        cmd_t0: None,
        perf_blocks: 0,
        pending_goal: goal,
        welcome: welcome::WelcomeIdentity::new(welcome::WelcomeIdentity::disabled_from_env()),
        mission: MissionState::open_default(),
        engine_error: None,
    };
    event_loop.run_app(&mut app).map_err(io_error)
}

/// Wrap an engine failure into terminal-width lines: a truthful headline
/// followed by the reason, never truncating the reason away.
fn engine_error_lines(message: &str, cols: u32) -> Vec<String> {
    if cols == 0 {
        return Vec::new();
    }
    let width = cols as usize;
    let mut lines = Vec::new();
    wrap_into("ZET terminal engine failed", width, &mut lines);
    wrap_into(message, width, &mut lines);
    lines
}

/// Greedy word wrap for plain ASCII diagnostics, hard-splitting a token that
/// is wider than the line.
fn wrap_into(text: &str, width: usize, out: &mut Vec<String>) {
    let mut line = String::new();
    for word in text.split_whitespace() {
        let mut word = word;
        while word.chars().count() > width {
            if !line.is_empty() {
                out.push(std::mem::take(&mut line));
            }
            let head: String = word.chars().take(width).collect();
            let rest = &word[head.len()..];
            out.push(head);
            word = rest;
        }
        if line.is_empty() {
            line.push_str(word);
        } else if line.chars().count() + 1 + word.chars().count() <= width {
            line.push(' ');
            line.push_str(word);
        } else {
            out.push(std::mem::take(&mut line));
            line.push_str(word);
        }
    }
    if !line.is_empty() {
        out.push(line);
    }
}

/// winit errors are plain IO failures for us: the window could not be
/// opened, or the event loop failed.
fn io_error(e: winit::error::EventLoopError) -> std::io::Error {
    std::io::Error::other(e)
}

#[cfg(test)]
mod tests {
    use super::setup_lines;
    use std::time::{Duration, Instant};

    use zet_pty::Session;

    /// The engine-failure surface names the engine and keeps the reason on
    /// screen, wrapped to the terminal width.
    #[test]
    fn engine_failure_lines_name_the_engine_and_keep_the_reason() {
        let lines = super::engine_error_lines(
            "ghostty engine stopped (ghostty_terminal_resize failed: -2); \
             zet has no silent fallback to zet-term",
            80,
        );
        assert_eq!(lines[0], "ZET terminal engine failed");
        let joined = lines[1..].join(" ");
        assert!(
            joined.contains("ghostty_terminal_resize failed: -2"),
            "{joined}"
        );
        assert!(
            lines.iter().all(|line| line.chars().count() <= 80),
            "{lines:?}"
        );
        assert!(lines.iter().all(|line| !line.trim().is_empty()));
    }

    /// A viewport too small for the text still yields bounded, non-empty
    /// lines instead of a panic or an unreadable overflow.
    #[test]
    fn engine_failure_lines_respect_the_viewport() {
        assert!(super::engine_error_lines("boom", 0).is_empty());
        let lines = super::engine_error_lines("averylongunbrokentoken", 5);
        assert_eq!(lines[0], "ZET");
        assert_eq!(lines[1], "termi");
        assert!(lines.iter().any(|line| line == "avery"), "{lines:?}");
        assert!(lines.iter().all(|line| line.chars().count() <= 5));
    }

    /// A shell like the window's: `env TERM=… <shell> -i`.
    fn spawn_shell() -> Session {
        Session::spawn(
            "env",
            &["TERM=xterm-256color", "bash", "--norc", "-i"],
            80,
            24,
        )
        .unwrap()
    }

    /// Run the shell to completion and return everything it wrote.
    fn drain_to_exit(s: &mut Session) -> String {
        let mut out = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if s.try_exit().unwrap().is_some() {
                s.wait_with_output(&mut out).unwrap();
                break;
            }
            if Instant::now() > deadline {
                panic!("bash did not exit in time");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        String::from_utf8_lossy(&out).to_string()
    }

    /// Type `setup` into a fresh shell, ask it for `ZET_SESSION`, and
    /// return what it says.
    ///
    /// The value is printed inside brackets (`GOT=[…]`) so the answer
    /// cannot be confused with the shell's echo of the command line it
    /// was asked to run — the echo carries the literal `$ZET_SESSION`,
    /// and is filtered out by looking only at lines whose bracket holds
    /// no `$`.
    fn session_id_seen_by_shell(setup: &str) -> String {
        let mut s = spawn_shell();
        s.write_all(setup.as_bytes()).unwrap();
        s.write_all(b"printf 'GOT=[%s]\\n' \"$ZET_SESSION\"\nexit\n")
            .unwrap();

        let text = drain_to_exit(&mut s);
        text.lines()
            .filter_map(|l| {
                let start = l.find("GOT=[")? + "GOT=[".len();
                let rest = &l[start..];
                let end = rest.find(']')?;
                Some(rest[..end].to_string())
            })
            // The shell's own echo of the command: `$ZET_SESSION` unexpanded.
            .rfind(|v| !v.contains('$'))
            .unwrap_or_else(|| panic!("no session id echoed by the shell: {text}"))
    }

    /// The window's own setup bytes, typed into a real shell: the
    /// exported session id comes back, unchanged. This is the whole
    /// contract of `ZET_SESSION` — if the export line were malformed,
    /// every `zet blocks` inside the window would read the wrong
    /// session.
    #[test]
    fn the_exported_session_id_reaches_the_shell() {
        let setup = setup_lines("1712345678-4242", None);
        assert_eq!(session_id_seen_by_shell(&setup), "1712345678-4242");
    }

    /// With the hook in the setup (as the window really does it), the
    /// session id still survives: the hook line does not reset the
    /// environment.
    #[test]
    fn the_session_id_survives_the_hook_line() {
        let hook = format!(
            "{}/../../shell/zet-integration.bash",
            env!("CARGO_MANIFEST_DIR")
        );
        let setup = setup_lines("1712345678-4242", Some(&hook));
        assert_eq!(session_id_seen_by_shell(&setup), "1712345678-4242");
    }

    /// The export is what makes it inherited: a child process sees the
    /// session id too, which is how `zet blocks` inside the shell finds
    /// the session.
    #[test]
    fn a_child_process_inherits_the_session_id() {
        let mut s = spawn_shell();
        s.write_all(setup_lines("1712345678-4242", None).as_bytes())
            .unwrap();
        s.write_all(b"sh -c 'printf CHILD=[%s]\\n \"$ZET_SESSION\"'\nexit\n")
            .unwrap();

        let text = drain_to_exit(&mut s);
        assert!(
            text.contains("CHILD=[1712345678-4242]"),
            "child did not inherit the session id: {text}"
        );
    }

    #[test]
    fn pty_reader_backpressures_and_resumes_losslessly() {
        use std::io::Read;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        struct GatedReader {
            permits: std::sync::mpsc::Receiver<()>,
            reads: Arc<AtomicUsize>,
        }

        impl Read for GatedReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.permits.recv().map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "permits closed")
                })?;
                let idx = self.reads.fetch_add(1, Ordering::SeqCst);
                let n = 4096usize.min(buf.len());
                for byte in &mut buf[..n] {
                    *byte = 0;
                }
                if n >= 8 {
                    buf[..8].copy_from_slice(&(idx as u64).to_le_bytes());
                }
                Ok(n)
            }
        }

        let (permit_tx, permit_rx) = std::sync::mpsc::channel();
        let reads = Arc::new(AtomicUsize::new(0));
        let reader = GatedReader {
            permits: permit_rx,
            reads: reads.clone(),
        };

        let (tx, rx) = super::pty_output_queue();
        let (wake_tx, wake_rx) = std::sync::mpsc::channel::<usize>();
        super::spawn_pty_reader(Box::new(reader), tx, move |n, _at| {
            let _ = wake_tx.send(n);
        });

        for _ in 0..256usize {
            permit_tx.send(()).unwrap();
        }
        for _ in 0..256usize {
            wake_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
        }

        permit_tx.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while reads.load(Ordering::SeqCst) < 257 {
            assert!(
                std::time::Instant::now() < deadline,
                "257th read did not complete"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        match wake_rx.recv_timeout(std::time::Duration::from_millis(500)) {
            Ok(_) => panic!(
                "expected wake count to remain 256 while receiver is not drained \
                 (baseline unbounded sender reaches 257)"
            ),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("wake channel disconnected")
            }
        }

        let mut received: Vec<Vec<u8>> = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while received.len() < 257 {
            match rx.recv_timeout(std::time::Duration::from_millis(100)) {
                Ok((chunk, _observed)) => received.push(chunk),
                Err(_) => {
                    if std::time::Instant::now() >= deadline {
                        break;
                    }
                }
            }
        }
        assert_eq!(received.len(), 257, "expected all 257 chunks after drain");
        for (index, chunk) in received.iter().enumerate() {
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&chunk[..8]);
            assert_eq!(
                u64::from_le_bytes(bytes) as usize,
                index,
                "chunk order/loss/duplication at {index}"
            );
        }
        wake_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 257);

        drop(permit_tx);
    }
}

#[cfg(test)]
mod layout_fit_tests {
    use super::App;
    use super::Tab;
    #[cfg(feature = "ghostty-vt")]
    use winit::event::{ElementState, MouseButton, MouseScrollDelta};
    use zet_blocks::Store;

    #[cfg(feature = "ghostty-vt")]
    type FeedSender = std::sync::mpsc::Sender<(Vec<u8>, std::time::Instant)>;

    fn make_test_tab() -> Tab {
        Tab {
            session: None,
            term: zet_term::Terminal::new(80, 24),
            shell_state: zet_pty::shell::ShellState::new(),
            session_id: 0,
            rx: None,
            dead: false,
            finalized: false,
            engine_error: None,
            test_feed_error_chunk: None,
            test_resize_error: false,
            test_resize_reply_write_error: false,
            test_frame_error: false,
            erase: 127,
            recorder: None,
            ghost: zet_suggest::Ghost::new(zet_blocks::Store::open_in_memory().unwrap()),
            selection: None,
            selecting: false,
            pending_fix: None,
            nl_rx: None,
            nl_wake: false,
            goal_mode: false,
            agent_busy: false,
            agent_rx: None,
            plan_rx: None,
            pending_plan: None,
            exec_req_rx: None,
            exec_res_tx: None,
            exec_pending: None,
            last_journal: Vec::new(),
            undo_rx: None,
            was_alt: false,
            search: super::SearchState {
                on: false,
                query: String::new(),
                matches: Vec::new(),
                current: 0,
                #[cfg(feature = "ghostty-vt")]
                ghostty: super::GhosttySearchState::default(),
            },
            engine: super::TerminalEngine::ZetTerm,
            #[cfg(feature = "ghostty-vt")]
            ghostty_frame: None,
            #[cfg(feature = "ghostty-vt")]
            ghostty_background: None,
            #[cfg(feature = "ghostty-vt")]
            ghostty_cursor_shape: zet_gpu::renderer::GhosttyCursorShape::Block,
        }
    }

    fn make_test_app(cols: usize, rows: usize, layout: crate::window::layout::Layout) -> App {
        App {
            window: None,
            renderer: None,
            tabs: vec![make_test_tab()],
            active: 0,
            shell_name: "bash".to_string(),
            prog: "bash".to_string(),
            hook: None,
            wake: None,
            mods: winit::keyboard::ModifiersState::empty(),
            key_repeat: false,
            cols,
            rows,
            layout,
            focus: super::Focus::Terminal,
            rail_sel: 0,
            chrome: super::panels::ChromeCache::new(),
            inspector_sel: None,
            inspector_sel_id: None,
            inspector_view: super::panels::InspectorView::Session,
            inspector_output: None,
            inspector_output_id: None,
            inspector_output_truncated: false,
            inspector_expanded_id: None,
            inspector_cache: super::panels::InspectorCache::new(),
            agent_observations: zet_agent_observe::AgentObservationStore::new(256),
            agent_inspector_sel: None,
            agent_inspector_sel_id: None,
            agent_inspector_key: None,
            agent_list_offset: 0,
            agent_detail_expanded: false,
            agent_detail_offset: 0,
            agent_evidence_open: false,
            agent_evidence: None,
            agent_evidence_offset: 0,
            evidence_refs: Vec::new(),
            evidence_ref_baselines: Vec::new(),
            evidence_ref_index: 0,
            evidence_ref_cwd: None,
            evidence_ref_root: None,
            evidence_ref_notice: None,
            #[cfg(test)]
            chrome_query_count: 0,
            #[cfg(test)]
            chrome_build_count: 0,
            env_spec: None,
            startup_spec: None,
            known: zet_pty::KnownCommands::from_env(),
            mouse_px: None,
            #[cfg(feature = "ghostty-vt")]
            mouse_pressed: Vec::new(),
            #[cfg(all(test, feature = "ghostty-vt"))]
            test_cell_px: None,
            last_frame: std::time::Instant::now(),
            needs_draw: true,
            perf_t0: None,
            perf_input: None,
            perf_frames: 0,
            cmd_t0: None,
            perf_blocks: 0,
            pending_goal: None,
            welcome: super::welcome::WelcomeIdentity::new(false),
            mission: super::MissionState::default(),
            engine_error: None,
        }
    }

    struct TempDir {
        path: std::path::PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path =
                std::env::temp_dir().join(format!("zet-f4-{tag}-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn db(&self) -> std::path::PathBuf {
            self.path.join("blocks.sqlite")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// A real file-backed store whose blocks table rejects every insert.
    fn failing_append_store(temp: &TempDir) -> Store {
        let db = temp.db();
        drop(Store::open(db.to_str().unwrap()).unwrap());
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER zet_f4_fail_append
             BEFORE INSERT ON blocks
             BEGIN SELECT RAISE(ABORT, 'injected append failure'); END;",
        )
        .unwrap();
        drop(conn);
        Store::open(db.to_str().unwrap()).unwrap()
    }

    fn recorder_tab(
        store: Store,
        session: &str,
    ) -> (
        Tab,
        std::sync::mpsc::SyncSender<(Vec<u8>, std::time::Instant)>,
    ) {
        let (tx, rx) = super::pty_output_queue();
        let mut tab = make_test_tab();
        tab.recorder = Some(zet_blocks::Recorder::new(store, session));
        tab.rx = Some(rx);
        (tab, tx)
    }

    fn app_with_tabs(tabs: Vec<Tab>) -> App {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::Workspace.layout(),
        );
        app.tabs = tabs;
        app.active = 0;
        app
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn frame_extraction_failure_stops_only_affected_session() {
        let mut failed = make_test_tab();
        failed.engine = super::TerminalEngine::init(super::EngineKind::Ghostty).unwrap();
        failed.session = Some(zet_pty::Session::spawn("sleep", &["30"], 80, 24).unwrap());
        failed.test_frame_error = true;

        let mut healthy = make_test_tab();
        healthy.session = Some(zet_pty::Session::spawn("sleep", &["30"], 80, 24).unwrap());
        let mut app = app_with_tabs(vec![failed, healthy]);
        app.active = 1;

        let failed_tab_triggers_exit = app.pump_tab(0);
        let global_error = app.engine_error.is_some();
        let affected_error = app.tabs[0].engine_error.is_some();
        let affected_dead = app.tabs[0].dead;
        let affected_session_stopped = app.tabs[0]
            .session
            .as_mut()
            .unwrap()
            .try_exit()
            .unwrap()
            .is_some();
        let healthy_error = app.tabs[1].engine_error.is_some();
        let healthy_running = app.tabs[1]
            .session
            .as_mut()
            .unwrap()
            .try_exit()
            .unwrap()
            .is_none();
        app.finalize_tab_for_closure(0);
        app.finalize_tab_for_closure(1);

        assert!(affected_error, "failed tab must surface its frame error");
        assert!(affected_session_stopped, "failed tab PTY must stop");
        assert!(!affected_dead, "engine failure is not shell death");
        assert!(!global_error, "frame failure must not poison the app");
        assert!(!healthy_error, "healthy tab must remain usable");
        assert!(healthy_running, "healthy tab PTY must remain running");
        assert!(
            !failed_tab_triggers_exit,
            "failed tab must not trigger application exit"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn explicit_frame_refresh_failure_stops_only_affected_session() {
        let mut failed = make_test_tab();
        failed.engine = super::TerminalEngine::init(super::EngineKind::Ghostty).unwrap();
        failed.session = Some(zet_pty::Session::spawn("sleep", &["30"], 80, 24).unwrap());
        match &mut failed.engine {
            super::TerminalEngine::Ghostty(ghostty) => ghostty.fail_next_terminal_background(),
            _ => unreachable!("test tab engine is Ghostty"),
        }

        let mut healthy = make_test_tab();
        healthy.session = Some(zet_pty::Session::spawn("sleep", &["30"], 80, 24).unwrap());
        let mut app = app_with_tabs(vec![failed, healthy]);
        app.refresh_active_ghostty_frame();

        let global_error = app.engine_error.is_some();
        let affected_error = app.tabs[0].engine_error.is_some();
        let affected_dead = app.tabs[0].dead;
        let affected_stopped = app.tabs[0]
            .session
            .as_mut()
            .unwrap()
            .try_exit()
            .unwrap()
            .is_some();
        let healthy_error = app.tabs[1].engine_error.is_some();
        let healthy_running = app.tabs[1]
            .session
            .as_mut()
            .unwrap()
            .try_exit()
            .unwrap()
            .is_none();
        app.finalize_tab_for_closure(0);
        app.finalize_tab_for_closure(1);

        assert!(affected_error, "failed tab must surface its frame error");
        assert!(affected_stopped, "failed tab PTY must stop");
        assert!(!affected_dead, "engine failure is not shell death");
        assert!(
            !global_error,
            "explicit frame failure must not poison the app"
        );
        assert!(!healthy_error, "healthy tab must remain usable");
        assert!(healthy_running, "healthy tab PTY must remain running");
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn explicit_frame_failure_cancels_ghostty_search_work() {
        let (mut app, _tx) = s2c5_ghostty_search_app(80, 24, b"alpha\r\nalpha");
        app.pump_tab(0);
        s2c5_enter_and_type(&mut app, "alpha");
        let deadline = app.tabs[0]
            .search
            .ghostty
            .next_turn
            .expect("query must schedule its first turn");
        assert!(app.ghostty_search_deadline().is_some());

        s2c5_with_ghostty(&mut app, |ghostty| ghostty.fail_next_terminal_background());
        app.refresh_active_ghostty_frame();
        assert!(app.tabs[0].engine_error.is_some());
        assert!(
            app.ghostty_search_deadline().is_none(),
            "tab-local frame failure must cancel the Ghostty search deadline"
        );

        let before = s2c5_ffi_counts(&app);
        app.service_ghostty_search_at(deadline);
        assert_eq!(
            s2c5_ffi_counts(&app),
            before,
            "failed tab must not run a scheduled Ghostty search turn"
        );
        app.ghostty_search_terminal_mutated(0);
        assert!(app.tabs[0].search.ghostty.next_turn.is_none());
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn explicit_frame_failure_blocks_ghostty_search_navigation() {
        let (mut app, _tx) = s2c5_ghostty_search_app(80, 24, b"alpha\r\nalpha");
        app.pump_tab(0);
        s2c5_enter_and_type(&mut app, "alpha");
        s2c5_drive_search_to_complete(&mut app);
        assert!(app.tabs[0]
            .search
            .ghostty
            .progress
            .is_some_and(|progress| progress.total_matches > 0));

        s2c5_with_ghostty(&mut app, |ghostty| ghostty.fail_next_terminal_background());
        app.refresh_active_ghostty_frame();
        assert!(app.tabs[0].engine_error.is_some());
        let before = s2c5_ffi_counts(&app);

        app.ghostty_search_navigate(1, std::time::Instant::now());
        assert_eq!(
            s2c5_ffi_counts(&app),
            before,
            "tab-local frame failure must block further Ghostty search navigation"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn app_global_engine_error_blocks_ghostty_search_navigation() {
        let (mut app, _tx) = s2c5_ghostty_search_app(80, 24, b"alpha\r\nalpha");
        app.pump_tab(0);
        s2c5_enter_and_type(&mut app, "alpha");
        s2c5_drive_search_to_complete(&mut app);
        assert!(app.tabs[0]
            .search
            .ghostty
            .progress
            .is_some_and(|progress| progress.total_matches > 0));
        app.engine_error = Some("injected app-global engine error".to_string());
        let before = s2c5_ffi_counts(&app);

        app.ghostty_search_navigate(1, std::time::Instant::now());
        assert_eq!(
            s2c5_ffi_counts(&app),
            before,
            "app-global engine failure must block Ghostty search navigation"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn app_global_engine_error_blocks_explicit_ghostty_frame_refresh() {
        let (mut app, _tx) = s2c5_ghostty_search_app(80, 24, b"alpha");
        app.pump_tab(0);
        s2c5_with_ghostty(&mut app, |ghostty| ghostty.fail_next_terminal_background());
        app.engine_error = Some("injected app-global engine error".to_string());

        app.refresh_active_ghostty_frame();
        assert!(
            app.tabs[0].engine_error.is_none(),
            "global failure must prevent explicit refresh from touching the tab engine"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn fit_all_resize_reply_failure_isolated_from_other_tabs() {
        let mut failed = make_test_tab();
        failed.engine = super::TerminalEngine::init(super::EngineKind::Ghostty).unwrap();
        failed.session = Some(zet_pty::Session::spawn("sleep", &["30"], 80, 24).unwrap());
        failed.test_resize_reply_write_error = true;
        let mut observer = zet_term::Terminal::new(80, 24);
        failed
            .engine
            .feed(
                &[0x1b, b'[', b'?', b'2', b'0', b'4', b'8', b'h'],
                &mut observer,
            )
            .unwrap();

        let mut healthy = make_test_tab();
        healthy.session = Some(zet_pty::Session::spawn("sleep", &["30"], 80, 24).unwrap());
        let mut app = app_with_tabs(vec![failed, healthy]);
        app.active = 1;
        app.fit_all();

        let global_error = app.engine_error.is_some();
        let affected_error = app.tabs[0].engine_error.is_some();
        let affected_dead = app.tabs[0].dead;
        let healthy_error = app.tabs[1].engine_error.is_some();
        let healthy_dead = app.tabs[1].dead;
        let healthy_running = app.tabs[1]
            .session
            .as_mut()
            .unwrap()
            .try_exit()
            .unwrap()
            .is_none();
        let failed_tab_triggers_exit = app.pump_tab(0);
        app.finalize_tab_for_closure(0);
        app.finalize_tab_for_closure(1);
        assert!(!global_error, "resize failure must not poison the app");
        assert!(affected_error);
        assert!(!affected_dead, "an engine failure is not shell death");
        assert!(!healthy_error);
        assert!(!healthy_dead);
        assert!(healthy_running, "unaffected PTY must remain operational");
        assert!(
            !failed_tab_triggers_exit,
            "failed tab must not trigger app exit"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn fit_all_engine_resize_failure_stops_only_affected_session() {
        let mut failed = make_test_tab();
        failed.engine = super::TerminalEngine::init(super::EngineKind::Ghostty).unwrap();
        failed.session = Some(zet_pty::Session::spawn("sleep", &["30"], 80, 24).unwrap());
        failed.test_resize_error = true;

        let mut healthy = make_test_tab();
        healthy.session = Some(zet_pty::Session::spawn("sleep", &["30"], 80, 24).unwrap());
        let mut app = app_with_tabs(vec![failed, healthy]);
        app.active = 1;
        app.fit_all();

        let global_error = app.engine_error.is_some();
        let affected_error = app.tabs[0].engine_error.is_some();
        let affected_dead = app.tabs[0].dead;
        let healthy_error = app.tabs[1].engine_error.is_some();
        let healthy_running = app.tabs[1]
            .session
            .as_mut()
            .unwrap()
            .try_exit()
            .unwrap()
            .is_none();
        app.finalize_tab_for_closure(0);
        app.finalize_tab_for_closure(1);
        assert!(!global_error, "resize failure must not poison the app");
        assert!(affected_error);
        assert!(!affected_dead, "an engine failure is not shell death");
        assert!(!healthy_error);
        assert!(healthy_running, "unaffected PTY must remain operational");
    }

    #[test]
    fn generic_feed_failure_stops_only_affected_session_and_records_unknown() {
        let store = Store::open_in_memory().unwrap();
        let (mut affected, affected_tx) = recorder_tab(store, "generic-feed-failure");
        affected.session = Some(zet_pty::Session::spawn("sleep", &["30"], 80, 24).unwrap());
        affected.test_feed_error_chunk = Some(2);
        affected_tx
            .send((
                b"$ \x1b]133;B\x07echo previous\x1b]133;C\x07\r\nprevious output\r\n\x1b]133;D;0\x07".to_vec(),
                std::time::Instant::now(),
            ))
            .unwrap();
        affected_tx
            .send((
                b"$ \x1b]133;B\x07echo pending\x1b]133;C\x07\r\n".to_vec(),
                std::time::Instant::now(),
            ))
            .unwrap();
        affected_tx
            .send((b"feed-failure-trigger".to_vec(), std::time::Instant::now()))
            .unwrap();
        affected_tx
            .send((b"must-not-be-fed".to_vec(), std::time::Instant::now()))
            .unwrap();

        let (other_tx, other_rx) = super::pty_output_queue();
        let mut other = make_test_tab();
        other.session = Some(zet_pty::Session::spawn("sleep", &["30"], 80, 24).unwrap());
        other.rx = Some(other_rx);
        other_tx
            .send((b"unaffected-second-tab".to_vec(), std::time::Instant::now()))
            .unwrap();
        drop(affected_tx);
        drop(other_tx);

        let mut app = app_with_tabs(vec![affected, other]);
        app.pump_tab(0);
        app.pump_tab(1);

        let affected_exited = app.tabs[0]
            .session
            .as_mut()
            .unwrap()
            .try_exit()
            .unwrap()
            .is_some();
        let unaffected_exited = app.tabs[1]
            .session
            .as_mut()
            .unwrap()
            .try_exit()
            .unwrap()
            .is_some();
        let blocks = app.tabs[0]
            .recorder
            .as_ref()
            .unwrap()
            .store()
            .list("generic-feed-failure")
            .unwrap();
        let affected_error = app.tabs[0].engine_error.clone().unwrap_or_default();
        let affected_receiver_dropped = app.tabs[0].rx.is_none();
        let rejected_chunk_was_rendered = (0..app.tabs[0].term.rows())
            .any(|row| app.tabs[0].term.line_text(row).contains("must-not-be-fed"))
            || (0..app.tabs[0].term.scrollback_len()).any(|row| {
                app.tabs[0]
                    .term
                    .scrollback_line(row)
                    .is_some_and(|line| line.contains("must-not-be-fed"))
            });
        let affected_chunk_was_skipped = !rejected_chunk_was_rendered;
        let unaffected_output = app.tabs[1].term.line_text(0);
        let global_error = app.engine_error.clone();
        app.finalize_tab_for_closure(0);
        app.finalize_tab_for_closure(1);

        assert!(affected_exited, "failed session child must be reaped");
        assert!(
            affected_receiver_dropped,
            "failed session receiver must be dropped"
        );
        assert!(affected_error.contains("injected non-overflow feed failure"));
        assert!(
            affected_chunk_was_skipped,
            "chunks after failure must not be fed"
        );
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].command, "echo previous");
        assert_eq!(blocks[0].output, "previous output");
        assert!(matches!(
            blocks[0].exit_status,
            zet_blocks::ExitStatus::Known(0)
        ));
        assert_eq!(blocks[1].command, "echo pending");
        assert_eq!(blocks[1].exit_status, zet_blocks::ExitStatus::Unknown);
        assert!(!unaffected_exited, "unaffected PTY must remain operational");
        assert!(
            unaffected_output.contains("unaffected-second-tab"),
            "unaffected terminal must continue consuming output: {unaffected_output:?}"
        );
        assert!(global_error.is_none(), "global error must remain clear");
    }

    const OSC_BLOCK: &[u8] =
        b"$ \x1b]133;B\x07opencode run\x1b]133;C\x07\r\nstarted\r\n\x1b]133;D;0\x07";

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn ghostty_reply_overflow_stops_only_affected_session() {
        use super::EngineKind;

        let (affected_tx, affected_rx) = super::pty_output_queue();
        let mut affected = make_test_tab();
        affected.engine = super::TerminalEngine::init(EngineKind::Ghostty).unwrap();
        affected.session = Some(zet_pty::Session::spawn("sleep", &["30"], 80, 24).unwrap());
        affected.rx = Some(affected_rx);
        let mut overflow = Vec::with_capacity(2 * 4097);
        for _ in 0..4097 {
            overflow.extend_from_slice(b"\x1bZ");
        }
        affected_tx
            .send((overflow, std::time::Instant::now()))
            .unwrap();

        let (other_tx, other_rx) = super::pty_output_queue();
        let mut other = make_test_tab();
        other.session = Some(zet_pty::Session::spawn("sleep", &["30"], 80, 24).unwrap());
        other.rx = Some(other_rx);
        other_tx
            .send((b"unaffected-second-tab".to_vec(), std::time::Instant::now()))
            .unwrap();
        drop(affected_tx);
        drop(other_tx);

        let mut app = app_with_tabs(vec![affected, other]);
        app.pump_tab(0);
        app.pump_tab(1);

        let affected_exited = app.tabs[0]
            .session
            .as_mut()
            .unwrap()
            .try_exit()
            .unwrap()
            .is_some();
        let unaffected_exited = app.tabs[1]
            .session
            .as_mut()
            .unwrap()
            .try_exit()
            .unwrap()
            .is_some();
        let unaffected_output = app.tabs[1].term.line_text(0);
        let global_error = app.engine_error.clone();
        app.finalize_tab_for_closure(0);
        app.finalize_tab_for_closure(1);

        assert!(
            affected_exited,
            "reply overflow must stop and reap only the affected PTY"
        );
        assert!(!unaffected_exited, "unaffected PTY must remain operational");
        assert!(
            unaffected_output.contains("unaffected-second-tab"),
            "unaffected terminal must continue consuming output: {unaffected_output:?}"
        );
        assert!(
            global_error.is_none(),
            "one failed tab must not poison the app-global terminal error: {global_error:?}"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn ghostty_feed_failure_preserves_prior_block_and_records_unknown_command() {
        use super::EngineKind;

        let store = zet_blocks::Store::open_in_memory().unwrap();
        let (mut tab, tx) = recorder_tab(store, "overflow-evidence");
        tab.engine = super::TerminalEngine::init(EngineKind::Ghostty).unwrap();
        let mut stream = b"$ \x1b]133;B\x07echo previous\x1b]133;C\x07\r\nprevious output\r\n\x1b]133;D;0\x07$ \x1b]133;B\x07echo pending\x1b]133;C\x07\r\n".to_vec();
        for _ in 0..4097 {
            stream.extend_from_slice(b"\x1bZ");
        }
        tx.send((stream, std::time::Instant::now())).unwrap();
        drop(tx);

        let mut app = app_with_tabs(vec![tab]);
        app.pump_tab(0);
        let blocks = app.tabs[0]
            .recorder
            .as_ref()
            .unwrap()
            .store()
            .list("overflow-evidence")
            .unwrap();

        assert_eq!(
            blocks.len(),
            2,
            "completed and interrupted evidence must remain"
        );
        assert_eq!(blocks[0].command, "echo previous");
        assert_eq!(blocks[0].output, "previous output");
        assert!(matches!(
            blocks[0].exit_status,
            zet_blocks::ExitStatus::Known(0)
        ));
        assert_eq!(blocks[1].command, "echo pending");
        assert_eq!(blocks[1].exit_status, zet_blocks::ExitStatus::Unknown);
    }

    #[test]
    fn reply_batch_write_error_is_returned_once_without_retry() {
        let replies = vec![b"first".to_vec(), b"second".to_vec()];
        let calls = std::cell::Cell::new(0usize);
        let submitted = std::cell::RefCell::new(Vec::new());
        let result = super::submit_reply_batch(&replies, |bytes| {
            calls.set(calls.get() + 1);
            submitted.borrow_mut().extend_from_slice(bytes);
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "injected partial write failure",
            ))
        });

        assert_eq!(
            calls.get(),
            1,
            "the complete batch must have one submission"
        );
        assert_eq!(*submitted.borrow(), b"firstsecond");
        assert!(
            result.is_err(),
            "a partially consumed write must not be hidden"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn ghostty_shutdown_drain_failure_records_unknown_command() {
        use super::EngineKind;

        let temp = TempDir::new("shutdown-overflow-evidence");
        let store = zet_blocks::Store::open(temp.db().to_str().unwrap()).unwrap();
        let (mut tab, tx) = recorder_tab(store, "shutdown-overflow-evidence");
        tab.engine = super::TerminalEngine::init(EngineKind::Ghostty).unwrap();
        let mut stream = b"$ \x1b]133;B\x07echo interrupted\x1b]133;C\x07\r\n".to_vec();
        for _ in 0..4097 {
            stream.extend_from_slice(b"\x1bZ");
        }
        tx.send((stream, std::time::Instant::now())).unwrap();
        drop(tx);

        let mut app = app_with_tabs(vec![tab]);
        app.finalize_tab_for_closure(0);
        let reopened = zet_blocks::Store::open(temp.db().to_str().unwrap()).unwrap();
        let blocks = reopened.list("shutdown-overflow-evidence").unwrap();

        assert_eq!(
            blocks.len(),
            1,
            "interrupted executed command must be retained"
        );
        assert_eq!(blocks[0].command, "echo interrupted");
        assert_eq!(blocks[0].exit_status, zet_blocks::ExitStatus::Unknown);
    }

    #[test]
    fn finalize_tab_for_closure_is_safe_without_recorder() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        app.finalize_tab_for_closure(0);
        assert_eq!(app.tabs.len(), 1);
    }

    #[test]
    fn mission_mode_forces_rail_and_inspector() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
        );
        app.toggle_mission_mode();
        assert!(app.mission.mode);
        assert!(app.layout.rail);
        assert!(app.layout.inspector);
        assert_eq!(app.focus, super::Focus::Rail);
    }

    #[test]
    fn mission_selection_uses_stable_ids() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
        );
        app.mission.missions = vec![
            zet_blocks::Mission {
                id: 10,
                title: "A".to_string(),
                description: String::new(),
                created_at: 0,
                updated_at: 0,
            },
            zet_blocks::Mission {
                id: 20,
                title: "B".to_string(),
                description: String::new(),
                created_at: 0,
                updated_at: 0,
            },
        ];
        app.mission.selected_id = Some(10);
        app.move_mission_selection(1);
        assert_eq!(app.mission.selected_id, Some(20));
        app.move_mission_selection(-1);
        assert_eq!(app.mission.selected_id, Some(10));
    }

    #[test]
    fn mission_overlay_blocks_background_mouse() {
        let mut app = make_test_app(
            160,
            50,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        app.mission.missions = vec![zet_blocks::Mission {
            id: 10,
            title: "A".to_string(),
            description: String::new(),
            created_at: 0,
            updated_at: 0,
        }];
        app.mission.selected_id = Some(10);
        app.mission.input = Some("Draft".to_string());
        let before = (
            app.mission.selected_id,
            app.active,
            app.focus,
            app.layout,
            app.mission.input.clone(),
        );
        app.handle_mouse_click(5.0, 5.0, 8, 16);
        assert_eq!(
            (
                app.mission.selected_id,
                app.active,
                app.focus,
                app.layout,
                app.mission.input.clone()
            ),
            before
        );
    }

    #[test]
    fn mission_mode_restores_previous_layout() {
        let mut app = make_test_app(
            160,
            50,
            crate::window::layout::LayoutMode::Workspace.layout(),
        );
        assert!(app.layout.rail);
        assert!(!app.layout.inspector);
        app.toggle_mission_mode();
        assert!(app.layout.inspector);
        app.toggle_mission_mode();
        assert!(app.layout.rail);
        assert!(!app.layout.inspector);
    }

    #[test]
    fn mission_evidence_rows_are_bounded_to_the_viewport() {
        assert_eq!(super::mission_evidence_visible_rows_for(6), 0);
        assert_eq!(super::mission_evidence_visible_rows_for(10), 1);
        assert_eq!(super::mission_evidence_visible_rows_for(20), 4);
    }

    #[test]
    fn mission_rail_painted_rows_and_hit_targets_agree() {
        let layout = super::mission_rail_layout(20);
        assert_eq!(layout.new_action, 3);
        assert_eq!(layout.list_start, 4);
        assert_eq!(
            super::mission_rail_target(layout, 3, 2, 0),
            super::MissionRailTarget::NewMission
        );
        assert_eq!(
            super::mission_rail_target(layout, 4, 2, 0),
            super::MissionRailTarget::Mission(0)
        );
        assert_eq!(
            super::mission_rail_target(layout, 5, 2, 0),
            super::MissionRailTarget::Mission(1)
        );
        assert_eq!(
            super::mission_rail_target(layout, 4, 0, 0),
            super::MissionRailTarget::None
        );
        assert_eq!(
            super::mission_rail_target(layout, 4, 3, 1),
            super::MissionRailTarget::Mission(1)
        );
        assert_eq!(
            super::mission_rail_target(layout, 2, 2, 0),
            super::MissionRailTarget::None
        );
        assert_eq!(
            super::mission_rail_target(layout, layout.footer, 2, 0),
            super::MissionRailTarget::None
        );

        let narrow = super::mission_rail_layout(5);
        assert_eq!(narrow.new_action, 3);
        assert_eq!(narrow.list_start, 4);
        assert_eq!(narrow.list_rows, 0);
        assert_eq!(
            super::mission_rail_target(narrow, 4, 2, 0),
            super::MissionRailTarget::None
        );
        assert_eq!(
            super::mission_rail_target(narrow, 3, 0, 0),
            super::MissionRailTarget::NewMission
        );
    }

    #[test]
    fn mission_overlay_owns_all_pointer_paths() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        assert!(!app.mission_overlay_owns_pointer());
        app.mission.input = Some("Draft".to_string());
        assert!(app.mission_overlay_owns_pointer());
    }

    #[test]
    fn fit_all_uses_resolved_viewport() {
        let mut app = make_test_app(
            104,
            24,
            crate::window::layout::LayoutMode::Workspace.layout(),
        );
        app.fit_all();
        assert_eq!(app.tabs[0].term.cols(), 82);
        assert_eq!(app.tabs[0].term.rows(), 21);

        app.tabs.push(make_test_tab());
        app.fit_all();
        assert_eq!(app.tabs[0].term.cols(), 82);
        assert_eq!(app.tabs[0].term.rows(), 21);
        assert_eq!(app.tabs[1].term.cols(), 82);
        assert_eq!(app.tabs[1].term.rows(), 21);

        app.tabs.pop();
        app.fit_all();
        assert_eq!(app.tabs[0].term.rows(), 21);
    }

    #[test]
    fn fit_all_terminal_focus_uses_full_window() {
        let mut app = make_test_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
        );
        app.fit_all();
        assert_eq!(app.tabs[0].term.cols(), 80);
        assert_eq!(app.tabs[0].term.rows(), 24);
    }

    #[test]
    fn fit_all_resizes_real_sessions_and_preserves_tabs() {
        let first = zet_pty::Session::spawn("sleep", &["30"], 80, 24).unwrap();
        let second = zet_pty::Session::spawn("sleep", &["30"], 80, 24).unwrap();

        let mut app = make_test_app(
            104,
            24,
            crate::window::layout::LayoutMode::Workspace.layout(),
        );
        app.tabs = vec![make_test_tab(), make_test_tab()];
        app.tabs[0].session = Some(first);
        app.tabs[1].session = Some(second);

        app.fit_all();
        for tab in &mut app.tabs {
            assert_eq!((tab.term.cols(), tab.term.rows()), (82, 21));
            if let Some(session) = &mut tab.session {
                assert_eq!(session.size().unwrap(), (82, 21));
            }
        }

        let mut removed = app.tabs.pop().unwrap();
        if let Some(session) = &mut removed.session {
            session.shutdown();
        }

        app.fit_all();
        assert_eq!(app.tabs[0].term.cols(), 82);
        assert_eq!(app.tabs[0].term.rows(), 21);
        if let Some(session) = &mut app.tabs[0].session {
            assert_eq!(session.size().unwrap(), (82, 21));
            session.shutdown();
        }
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn fit_all_writes_ghostty_resize_reply_to_pty() {
        use std::io::Read;

        let session =
            zet_pty::Session::spawn("sh", &["-c", "stty raw -echo; cat"], 80, 24).unwrap();
        let mut reader = session.clone_reader().unwrap();
        let mut app = make_test_app(
            104,
            24,
            crate::window::layout::LayoutMode::Workspace.layout(),
        );
        app.tabs = vec![make_test_tab()];
        app.tabs[0].session = Some(session);
        app.tabs[0].engine = super::TerminalEngine::init(super::EngineKind::Ghostty).unwrap();
        let mut observer = zet_term::Terminal::new(80, 24);
        app.tabs[0]
            .engine
            .feed(
                &[0x1b, b'[', b'?', b'2', b'0', b'4', b'8', b'h'],
                &mut observer,
            )
            .unwrap();

        app.fit_all();

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut bytes = [0u8; 128];
            let result = reader.read(&mut bytes).map(|n| bytes[..n].to_vec());
            let _ = tx.send(result);
        });
        let received = rx.recv_timeout(std::time::Duration::from_millis(250));
        if let Some(session) = &mut app.tabs[0].session {
            session.shutdown();
        }
        let reply = received
            .expect("resize reply should reach the PTY child")
            .unwrap();
        assert!(
            reply.starts_with(&[0x1b, b'[', b'4', b'8', b';', b'2', b'1', b';', b'8', b'2', b';']),
            "reply={reply:?}"
        );
    }

    #[test]
    fn fit_all_caps_pty_dimensions() {
        let session = zet_pty::Session::spawn("sleep", &["30"], 80, 24).unwrap();
        let mut app = make_test_app(
            40000,
            1,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
        );
        app.tabs = vec![make_test_tab()];
        app.tabs[0].session = Some(session);

        app.fit_all();
        assert_eq!(app.tabs[0].term.cols(), 40000);
        assert_eq!(app.tabs[0].term.rows(), 1);
        if let Some(session) = &mut app.tabs[0].session {
            assert_eq!(session.size().unwrap(), (32767, 1));
            session.shutdown();
        }
    }

    #[test]
    fn chrome_cache_hidden_rail_does_not_query() {
        let mut app = make_test_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        let recorder = zet_blocks::Recorder::new(store, "session-a");
        app.tabs[0].recorder = Some(recorder);
        let now = std::time::Instant::now();

        app.refresh_chrome_at(now);
        assert_eq!(app.chrome_query_count, 0);
        assert_eq!(app.chrome_build_count, 0);
        assert!(app.chrome.snapshot().is_none());
    }

    #[test]
    fn chrome_cache_visible_first_refresh_builds_once() {
        let mut app = make_test_app(
            80,
            24,
            crate::window::layout::LayoutMode::Workspace.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        let recorder = zet_blocks::Recorder::new(store, "session-a");
        app.tabs[0].recorder = Some(recorder);
        let now = std::time::Instant::now();

        app.refresh_chrome_at(now);
        assert_eq!(app.chrome_query_count, 1);
        assert_eq!(app.chrome_build_count, 1);
        assert!(app.chrome.snapshot().is_some());

        app.refresh_chrome_at(now);
        assert_eq!(app.chrome_query_count, 1);
        assert_eq!(app.chrome_build_count, 1);
    }

    #[test]
    fn chrome_cache_unchanged_poll_does_not_rebuild() {
        let mut app = make_test_app(
            80,
            24,
            crate::window::layout::LayoutMode::Workspace.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        let recorder = zet_blocks::Recorder::new(store, "session-a");
        app.tabs[0].recorder = Some(recorder);
        let now = std::time::Instant::now();

        app.refresh_chrome_at(now);
        let later = now + std::time::Duration::from_millis(250);
        app.refresh_chrome_at(later);
        assert_eq!(app.chrome_query_count, 2);
        assert_eq!(app.chrome_build_count, 1);
    }

    #[test]
    fn chrome_cache_new_command_rebuilds() {
        let mut app = make_test_app(
            80,
            24,
            crate::window::layout::LayoutMode::Workspace.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        let recorder = zet_blocks::Recorder::new(store, "session-a");
        app.tabs[0].recorder = Some(recorder);
        let now = std::time::Instant::now();

        app.refresh_chrome_at(now);
        assert_eq!(app.chrome_query_count, 1);
        assert_eq!(app.chrome_build_count, 1);
        assert_eq!(app.chrome.snapshot().unwrap().commands.len(), 0);

        app.tabs[0]
            .recorder
            .as_ref()
            .unwrap()
            .store()
            .append(&zet_blocks::Block {
                id: 0,
                session: "session-a".to_string(),
                command: "echo hi".to_string(),
                output: "hi".to_string(),
                exit_status: zet_blocks::ExitStatus::Known(0),
                cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                duration: zet_blocks::Duration::Observed(1),
            })
            .unwrap();

        let later = now + std::time::Duration::from_millis(250);
        app.refresh_chrome_at(later);
        assert_eq!(app.chrome_query_count, 2);
        assert_eq!(app.chrome_build_count, 2);
        assert_eq!(app.chrome.snapshot().unwrap().commands.len(), 1);
    }

    #[test]
    fn chrome_cache_active_tab_switch_rebuilds() {
        let mut app = make_test_app(
            80,
            24,
            crate::window::layout::LayoutMode::Workspace.layout(),
        );
        let store_a = zet_blocks::Store::open_in_memory().unwrap();
        store_a
            .append(&zet_blocks::Block {
                id: 0,
                session: "session-a".to_string(),
                command: "echo a".to_string(),
                output: "a".to_string(),
                exit_status: zet_blocks::ExitStatus::Known(0),
                cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                duration: zet_blocks::Duration::Observed(1),
            })
            .unwrap();
        let store_b = zet_blocks::Store::open_in_memory().unwrap();
        store_b
            .append(&zet_blocks::Block {
                id: 0,
                session: "session-b".to_string(),
                command: "echo b".to_string(),
                output: "b".to_string(),
                exit_status: zet_blocks::ExitStatus::Known(0),
                cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                duration: zet_blocks::Duration::Observed(1),
            })
            .unwrap();
        let mut tab_a = make_test_tab();
        tab_a.recorder = Some(zet_blocks::Recorder::new(store_a, "session-a"));
        let mut tab_b = make_test_tab();
        tab_b.recorder = Some(zet_blocks::Recorder::new(store_b, "session-b"));
        app.tabs = vec![tab_a, tab_b];
        app.active = 0;
        let now = std::time::Instant::now();
        app.refresh_chrome_at(now);
        assert_eq!(app.chrome.snapshot().unwrap().commands[0].command, "echo a");

        app.active = 1;
        let later = now + std::time::Duration::from_millis(250);
        app.refresh_chrome_at(later);
        assert_eq!(app.chrome.snapshot().unwrap().commands[0].command, "echo b");
    }

    #[test]
    fn chrome_cache_dirty_rebuilds() {
        let mut app = make_test_app(
            80,
            24,
            crate::window::layout::LayoutMode::Workspace.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        let recorder = zet_blocks::Recorder::new(store, "session-a");
        app.tabs[0].recorder = Some(recorder);
        let now = std::time::Instant::now();
        app.refresh_chrome_at(now);
        app.chrome.mark_dirty();
        let later = now + std::time::Duration::from_millis(250);
        app.refresh_chrome_at(later);
        assert_eq!(app.chrome_build_count, 2);
    }

    #[test]
    fn production_key_dispatch_keeps_rail_focus_safe() {
        let mut app = make_test_app(
            80,
            24,
            crate::window::layout::LayoutMode::Workspace.layout(),
        );
        app.layout.rail = true;
        app.focus = super::Focus::Rail;
        app.rail_sel = 0;

        let mut mods = winit::keyboard::ModifiersState::empty();
        mods.insert(winit::keyboard::ModifiersState::CONTROL);
        mods.insert(winit::keyboard::ModifiersState::SHIFT);
        app.handle_key_parts(
            winit::keyboard::Key::Character("m".into()),
            None,
            true,
            mods,
            None,
        );
        assert!(!app.layout.rail);

        app.layout.rail = true;
        app.focus = super::Focus::Rail;
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Escape),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.focus, super::Focus::Terminal);

        app.focus = super::Focus::Rail;
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::ArrowDown),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.rail_sel, 0); // one tab

        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Enter),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.focus, super::Focus::Terminal);

        app.focus = super::Focus::Rail;
        let mut ctrl = winit::keyboard::ModifiersState::empty();
        ctrl.insert(winit::keyboard::ModifiersState::CONTROL);
        app.handle_key_parts(
            winit::keyboard::Key::Character("c".into()),
            None,
            true,
            ctrl,
            None,
        );
        assert_eq!(app.focus, super::Focus::Terminal);

        app.focus = super::Focus::Rail;
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Escape),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.focus, super::Focus::Terminal);

        app.focus = super::Focus::Terminal;
        app.layout.rail = false;
        let mut toggle_mods = winit::keyboard::ModifiersState::empty();
        toggle_mods.insert(winit::keyboard::ModifiersState::CONTROL);
        toggle_mods.insert(winit::keyboard::ModifiersState::SHIFT);
        app.handle_key_parts(
            winit::keyboard::Key::Character("m".into()),
            None,
            true,
            toggle_mods,
            None,
        );
        assert!(app.layout.rail);
        assert_eq!(app.focus, super::Focus::Terminal);

        app.focus = super::Focus::Rail;
        app.handle_key_parts(
            winit::keyboard::Key::Character("x".into()),
            Some("x"),
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.focus, super::Focus::Rail);
    }

    #[test]
    fn production_mouse_clicks_respect_rail_and_tabs() {
        let mut app = make_test_app(
            104,
            24,
            crate::window::layout::LayoutMode::Workspace.layout(),
        );
        app.tabs.push(make_test_tab());
        app.mouse_px = Some((10.0, 200.0));
        app.handle_mouse_click(10.0, 200.0, 10, 20);
        assert_eq!(app.focus, super::Focus::Rail);
        assert_eq!(app.rail_sel, 1);

        app.mouse_px = Some((300.0, 80.0));
        app.handle_mouse_click(300.0, 80.0, 10, 20);
        assert_eq!(app.focus, super::Focus::Terminal);
        assert!(app.tabs[app.active].selection.is_some());

        app.mouse_px = Some((0.0, 0.0));
        let tabs_before = app.active;
        app.handle_mouse_click(0.0, 0.0, 10, 20);
        assert_eq!(app.active, tabs_before);
    }

    #[test]
    fn tab_bar_clicks_reject_rail_and_activate_valid_tabs() {
        let mut app = make_test_app(
            104,
            24,
            crate::window::layout::LayoutMode::Workspace.layout(),
        );
        app.tabs.push(make_test_tab());
        app.active = 1;

        // Rail-area clicks never switch tabs.
        app.handle_mouse_click(10.0, 40.0, 10, 20);
        assert_eq!(app.active, 1);

        // The first valid tab segment is tab 0.
        app.handle_mouse_click(240.0, 40.0, 10, 20);
        assert_eq!(app.active, 0);

        // The second valid tab segment is tab 1.
        app.handle_mouse_click(640.0, 40.0, 10, 20);
        assert_eq!(app.active, 1);

        // Outside the window cannot switch tabs.
        app.handle_mouse_click(1040.0, 40.0, 10, 20);
        assert_eq!(app.active, 1);

        // A click above the window cannot switch tabs.
        app.handle_mouse_click(240.0, -1.0, 10, 20);
        assert_eq!(app.active, 1);

        // Zero-rail behavior remains unchanged.
        let mut zero_rail = make_test_app(
            104,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
        );
        zero_rail.tabs.push(make_test_tab());
        zero_rail.active = 1;
        zero_rail.handle_mouse_click(30.0, 40.0, 10, 20);
        assert_eq!(zero_rail.active, 0);
    }

    #[test]
    fn rail_session_rows_select_correct_sessions() {
        let mut app = make_test_app(
            104,
            24,
            crate::window::layout::LayoutMode::Workspace.layout(),
        );
        app.tabs.push(make_test_tab());
        app.layout.rail = true;
        app.focus = super::Focus::Terminal;
        app.rail_sel = 0;

        app.handle_mouse_click(10.0, 120.0, 10, 20);
        assert_eq!(app.focus, super::Focus::Rail);
        assert_eq!(app.rail_sel, 0);
        assert_eq!(app.active, 0);

        app.handle_mouse_click(10.0, 200.0, 10, 20);
        assert_eq!(app.rail_sel, 1);
        assert_eq!(app.active, 0);

        app.handle_mouse_click(10.0, 60.0, 10, 20);
        assert_eq!(app.rail_sel, 1);

        app.handle_mouse_click(10.0, 240.0, 10, 20);
        assert_eq!(app.rail_sel, 1);

        app.handle_mouse_click(-1.0, 100.0, 10, 20);
        assert_eq!(app.rail_sel, 1);
    }

    #[test]
    fn rail_keyboard_dispatch_is_safe() {
        let mut app = make_test_app(
            80,
            24,
            crate::window::layout::LayoutMode::Workspace.layout(),
        );
        app.tabs.push(make_test_tab());
        app.layout.rail = true;
        app.focus = super::Focus::Rail;
        app.rail_sel = 0;

        let mut mods = winit::keyboard::ModifiersState::empty();
        mods.insert(winit::keyboard::ModifiersState::CONTROL);
        mods.insert(winit::keyboard::ModifiersState::SHIFT);
        app.handle_key_parts(
            winit::keyboard::Key::Character("m".into()),
            None,
            true,
            mods,
            None,
        );
        assert!(!app.layout.rail);
        assert_eq!(app.focus, super::Focus::Terminal);

        app.layout.rail = true;
        app.focus = super::Focus::Rail;
        app.rail_sel = 1;
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::ArrowUp),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.rail_sel, 0);
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::ArrowDown),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.rail_sel, 1);

        app.rail_sel = 1;
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Enter),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.active, 1);
        assert_eq!(app.focus, super::Focus::Terminal);

        app.focus = super::Focus::Rail;
        let mut ctrl = winit::keyboard::ModifiersState::empty();
        ctrl.insert(winit::keyboard::ModifiersState::CONTROL);
        app.handle_key_parts(
            winit::keyboard::Key::Character("c".into()),
            None,
            true,
            ctrl,
            None,
        );
        assert_eq!(app.focus, super::Focus::Terminal);

        app.focus = super::Focus::Rail;
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Escape),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.focus, super::Focus::Terminal);

        app.focus = super::Focus::Terminal;
        app.layout.rail = false;
        let mut toggle_mods = winit::keyboard::ModifiersState::empty();
        toggle_mods.insert(winit::keyboard::ModifiersState::CONTROL);
        toggle_mods.insert(winit::keyboard::ModifiersState::SHIFT);
        app.handle_key_parts(
            winit::keyboard::Key::Character("m".into()),
            None,
            true,
            toggle_mods,
            None,
        );
        assert!(app.layout.rail);
        assert_eq!(app.focus, super::Focus::Terminal);

        app.focus = super::Focus::Rail;
        app.handle_key_parts(
            winit::keyboard::Key::Character("x".into()),
            Some("x"),
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.focus, super::Focus::Rail);
    }

    #[test]
    fn rail_snapshot_keeps_full_command_for_width_budgeting() {
        let mut app = make_test_app(
            104,
            24,
            crate::window::layout::LayoutMode::Workspace.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        let command = "echo hello-from-zet-audit-with-a-much-longer-suffix";
        store
            .append(&zet_blocks::Block {
                id: 0,
                session: "session-a".to_string(),
                command: command.to_string(),
                output: String::new(),
                exit_status: zet_blocks::ExitStatus::Known(0),
                cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                duration: zet_blocks::Duration::Observed(14),
            })
            .unwrap();
        let mut tab = make_test_tab();
        tab.recorder = Some(zet_blocks::Recorder::new(store, "session-a"));
        app.tabs = vec![tab];

        let snapshot = app.build_rail_snapshot();
        assert_eq!(snapshot.commands[0].command, command);
        let row = super::panels::format_command_row(
            &snapshot.commands[0].command,
            &snapshot.commands[0].exit_status.to_string(),
            &snapshot.commands[0].duration,
            24,
        );
        assert!(row.ends_with("0 14ms"), "{row:?}");
        assert!(row.contains('…'), "{row:?}");
        assert!(
            super::panels::text_cells(&row) <= 24,
            "{row:?} exceeds the 24-column rail"
        );
    }

    #[test]
    fn build_rail_snapshot_scrubs_legacy_command_and_branch() {
        let temp = TempDir::new("rail-legacy");
        let db = temp.db();
        let store = Store::open(db.to_str().unwrap()).unwrap();
        let conn = rusqlite::Connection::open(&db).unwrap();
        // Bypass write-time scrubbing to reproduce pre-existing history.
        let command = "echo sk-fakecommand00000000";
        let branch = "topic/ghp_fakebranch00000000";
        conn.execute(
            "INSERT INTO blocks (session, command, git_branch, cwd)
             VALUES ('rail', ?1, ?2, '/project'), ('rail', 'git status', 'main', '/project')",
            (command, branch),
        )
        .unwrap();

        let mut app = make_test_app(
            80,
            24,
            crate::window::layout::LayoutMode::Workspace.layout(),
        );
        let mut tab = make_test_tab();
        tab.recorder = Some(zet_blocks::Recorder::new(store, "rail"));
        app.tabs = vec![tab];
        let snapshot = app.build_rail_snapshot();
        assert_eq!(snapshot.commands.len(), 2);
        let legacy = &snapshot.commands[0];
        assert!(legacy
            .summary(80)
            .starts_with("[command unknown] echo [REDACTED]"));
        assert!(legacy.command == "echo [REDACTED]");
        assert!(legacy.git_branch.to_string() == "legacy/unverified: topic/[REDACTED]");
        assert_eq!(legacy.cwd, "legacy/unverified: /project");
        assert_eq!((legacy.session.as_str(), legacy.id), ("rail", 1));
        assert_eq!(snapshot.commands[1].command, "git status");
        assert_eq!(
            snapshot.commands[1].git_branch,
            zet_blocks::GitBranch::Legacy("main".into())
        );

        let unchanged: bool = conn
            .query_row(
                "SELECT command = ?1 AND git_branch = ?2 FROM blocks WHERE id = 1",
                (command, branch),
                |row| row.get(0),
            )
            .unwrap();
        assert!(unchanged);
    }

    #[test]
    fn build_rail_snapshot_limits_and_isolates_commands() {
        let mut app = make_test_app(
            80,
            24,
            crate::window::layout::LayoutMode::Workspace.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        for i in 0..12 {
            store
                .append(&zet_blocks::Block {
                    id: 0,
                    session: "session-a".to_string(),
                    command: format!("cmd {i}"),
                    output: "output".to_string(),
                    exit_status: zet_blocks::ExitStatus::Known(i),
                    cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                    command_provenance: zet_blocks::CommandProvenance::Unknown,
                    git_branch: zet_blocks::GitBranch::Unknown,
                    duration: zet_blocks::Duration::Observed(i as u64),
                })
                .unwrap();
        }
        let other_store = zet_blocks::Store::open_in_memory().unwrap();
        other_store
            .append(&zet_blocks::Block {
                id: 0,
                session: "session-b".to_string(),
                command: "other command".to_string(),
                output: "other".to_string(),
                exit_status: zet_blocks::ExitStatus::Known(7),
                cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                duration: zet_blocks::Duration::Observed(9),
            })
            .unwrap();

        let mut tab_a = make_test_tab();
        tab_a.recorder = Some(zet_blocks::Recorder::new(store, "session-a"));
        let mut tab_b = make_test_tab();
        tab_b.recorder = Some(zet_blocks::Recorder::new(other_store, "session-b"));
        app.tabs = vec![tab_a, tab_b];
        app.active = 0;

        let snapshot = app.build_rail_snapshot();
        assert_eq!(snapshot.commands.len(), 8);
        assert!(snapshot.commands[0].command.contains("cmd 4"));
        assert!(snapshot.commands[7].command.contains("cmd 11"));
        assert!(snapshot
            .commands
            .iter()
            .all(|command| !command.command.contains("other")));

        app.active = 1;
        let snapshot = app.build_rail_snapshot();
        assert_eq!(snapshot.commands.len(), 1);
        assert!(snapshot.commands[0].command.contains("other command"));
    }

    #[test]
    fn inspector_click_focuses_inspector_without_terminal_selection() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        app.handle_mouse_click(1000.0, 100.0, 10, 20);
        assert_eq!(app.focus, super::Focus::Inspector);
        assert!(app.tabs[0].selection.is_none());
        assert!(!app.tabs[0].selecting);
    }

    #[test]
    fn terminal_click_restores_terminal_focus() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        app.focus = super::Focus::Inspector;
        app.handle_mouse_click(300.0, 100.0, 10, 20);
        assert_eq!(app.focus, super::Focus::Terminal);
    }

    #[test]
    fn inspector_escape_returns_to_terminal() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        app.focus = super::Focus::Inspector;
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Escape),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.focus, super::Focus::Terminal);
    }

    #[test]
    fn inspector_toggle_is_independent_of_rail() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
        );
        app.layout.rail = true;
        app.toggle_inspector();
        assert!(app.layout.inspector);
        assert!(app.layout.rail);
        app.toggle_inspector();
        assert!(!app.layout.inspector);
        assert!(app.layout.rail);
    }

    #[test]
    fn inspector_narrow_layout_does_not_strand_focus() {
        let mut app = make_test_app(
            40,
            24,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        app.focus = super::Focus::Inspector;
        app.refresh_inspector();
        assert_eq!(app.focus, super::Focus::Terminal);
        assert!(app.frame_layout().inspector.is_none());
    }

    #[test]
    fn inspector_session_label_is_not_duplicated() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        app.refresh_inspector();
        let snapshot = app.inspector_cache.snapshot().unwrap();
        assert_eq!(snapshot.session, "1");
    }

    #[test]
    fn inspector_click_selects_only_real_visible_rows() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        for i in 0..2 {
            store
                .append(&zet_blocks::Block {
                    id: 0,
                    session: "session-a".to_string(),
                    command: format!("echo {i}"),
                    output: String::new(),
                    exit_status: zet_blocks::ExitStatus::Known(0),
                    cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                    command_provenance: zet_blocks::CommandProvenance::Unknown,
                    git_branch: zet_blocks::GitBranch::Unknown,
                    duration: zet_blocks::Duration::Observed(1),
                })
                .unwrap();
        }
        app.tabs[0].recorder = Some(zet_blocks::Recorder::new(store, "session-a"));
        app.refresh_inspector();

        // Row 1 is the view switch, row 2 a session fact, row 6 the section
        // label: none of them are command targets.
        for row in [1u32, 2, 6] {
            app.inspector_sel = Some(4);
            app.handle_mouse_click(900.0, f64::from(3 + row) * 20.0 + 10.0, 10, 20);
            assert_eq!(app.focus, super::Focus::Inspector);
            assert_eq!(app.inspector_sel, None, "row {row} selected a command");
        }
        app.handle_mouse_click(900.0, f64::from(3 + 7) * 20.0 + 10.0, 10, 20);
        assert_eq!(app.inspector_sel, Some(4));
        assert_eq!(app.inspector_sel_id, Some(1));
        app.handle_mouse_click(900.0, f64::from(3 + 8) * 20.0 + 10.0, 10, 20);
        assert_eq!(app.inspector_sel, Some(5));
        assert_eq!(app.inspector_sel_id, Some(2));
        // The detail card starts after the list and is not selectable.
        app.handle_mouse_click(900.0, f64::from(3 + 10) * 20.0 + 10.0, 10, 20);
        assert_eq!(app.inspector_sel, None);
        assert_eq!(app.focus, super::Focus::Inspector);
    }

    #[test]
    fn inspector_arrow_navigation_stays_bounded() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        for i in 0..2 {
            store
                .append(&zet_blocks::Block {
                    id: 0,
                    session: "session-a".to_string(),
                    command: format!("echo {i}"),
                    output: String::new(),
                    exit_status: zet_blocks::ExitStatus::Known(0),
                    cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                    command_provenance: zet_blocks::CommandProvenance::Unknown,
                    git_branch: zet_blocks::GitBranch::Unknown,
                    duration: zet_blocks::Duration::Observed(1),
                })
                .unwrap();
        }
        app.tabs[0].recorder = Some(zet_blocks::Recorder::new(store, "session-a"));
        app.refresh_inspector();
        app.focus = super::Focus::Inspector;
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::ArrowDown),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.inspector_sel, Some(4));
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::ArrowDown),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.inspector_sel, Some(5));
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::ArrowDown),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.inspector_sel, Some(4));
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::ArrowUp),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.inspector_sel, Some(5));
    }

    #[test]
    fn inspector_navigation_does_not_snap_scrollback() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        app.tabs[0].term.scroll_view_up(5);
        let before = app.tabs[0].term.view_offset();
        app.focus = super::Focus::Inspector;
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::ArrowDown),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.tabs[0].term.view_offset(), before);
    }

    #[test]
    fn inspector_ctrl_c_returns_to_terminal() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        app.focus = super::Focus::Inspector;
        app.inspector_sel = Some(2);
        app.handle_key_parts(
            winit::keyboard::Key::Character("c".into()),
            Some("c"),
            true,
            winit::keyboard::ModifiersState::CONTROL,
            None,
        );
        assert_eq!(app.focus, super::Focus::Terminal);
        assert_eq!(app.inspector_sel, None);
    }

    #[test]
    fn inspector_tab_change_resets_selection() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        app.tabs.push(make_test_tab());
        app.focus = super::Focus::Inspector;
        app.inspector_sel = Some(2);
        app.active = 1;
        app.refresh_inspector();
        assert_eq!(app.focus, super::Focus::Inspector);
        assert_eq!(app.inspector_sel, None);
        assert_eq!(app.inspector_cache.snapshot().unwrap().active, 1);
    }

    #[test]
    fn inspector_selection_follows_recorded_command_identity() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        let mut ids = Vec::new();
        for i in 0..9 {
            let id = store
                .append(&zet_blocks::Block {
                    id: 0,
                    session: "session-a".to_string(),
                    command: format!("echo {i}"),
                    output: String::new(),
                    exit_status: zet_blocks::ExitStatus::Known(0),
                    cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                    command_provenance: zet_blocks::CommandProvenance::Unknown,
                    git_branch: zet_blocks::GitBranch::Unknown,
                    duration: zet_blocks::Duration::Observed(1),
                })
                .unwrap();
            ids.push(id);
        }
        let recorder = zet_blocks::Recorder::new(store, "session-a");
        app.tabs[0].recorder = Some(recorder);
        app.refresh_inspector();
        assert_eq!(app.inspector_cache.snapshot().unwrap().commands.len(), 8);

        // Select the command whose identity should survive a bounded-list shift.
        let selected_id = ids[5];
        let initial_index = app
            .inspector_cache
            .snapshot()
            .unwrap()
            .commands
            .iter()
            .position(|command| command.id == selected_id)
            .unwrap()
            + 4;
        app.focus = super::Focus::Inspector;
        app.inspector_sel = Some(initial_index);
        app.inspector_sel_id = Some(selected_id);

        // Append a ninth... actually tenth command, evicting the oldest.
        app.tabs[0]
            .recorder
            .as_ref()
            .unwrap()
            .store()
            .append(&zet_blocks::Block {
                id: 0,
                session: "session-a".to_string(),
                command: "echo 9".to_string(),
                output: String::new(),
                exit_status: zet_blocks::ExitStatus::Known(0),
                cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                duration: zet_blocks::Duration::Observed(1),
            })
            .unwrap();

        let later = std::time::Instant::now() + std::time::Duration::from_millis(250);
        app.refresh_inspector_at(later);
        let snapshot = app.inspector_cache.snapshot().unwrap();
        let new_index = snapshot
            .commands
            .iter()
            .position(|command| command.id == selected_id)
            .map(|pos| pos + 4);
        assert_eq!(app.inspector_sel, new_index);
        assert_eq!(app.inspector_sel_id, Some(selected_id));
    }

    #[test]
    fn inspector_selection_clears_when_selected_command_evicted() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        let mut ids = Vec::new();
        for i in 0..9 {
            let id = store
                .append(&zet_blocks::Block {
                    id: 0,
                    session: "session-a".to_string(),
                    command: format!("echo {i}"),
                    output: String::new(),
                    exit_status: zet_blocks::ExitStatus::Known(0),
                    cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                    command_provenance: zet_blocks::CommandProvenance::Unknown,
                    git_branch: zet_blocks::GitBranch::Unknown,
                    duration: zet_blocks::Duration::Observed(1),
                })
                .unwrap();
            ids.push(id);
        }
        let recorder = zet_blocks::Recorder::new(store, "session-a");
        app.tabs[0].recorder = Some(recorder);
        app.refresh_inspector();

        let evicted_id = ids[0];
        // echo 0 is already evicted from the bounded list; force selection to
        // an identity that cannot be present.
        app.focus = super::Focus::Inspector;
        app.inspector_sel = Some(4);
        app.inspector_sel_id = Some(evicted_id);

        let later = std::time::Instant::now() + std::time::Duration::from_millis(250);
        app.refresh_inspector_at(later);
        assert_eq!(app.inspector_sel, None);
        assert_eq!(app.inspector_sel_id, None);
    }

    #[test]
    fn inspector_selected_command_exposes_recorded_output() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        let id = store
            .append(&zet_blocks::Block {
                id: 0,
                session: "session-a".to_string(),
                command: "echo hi".to_string(),
                output: "hi\n".to_string(),
                exit_status: zet_blocks::ExitStatus::Known(0),
                cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                duration: zet_blocks::Duration::Observed(1),
            })
            .unwrap();
        let recorder = zet_blocks::Recorder::new(store, "session-a");
        app.tabs[0].recorder = Some(recorder);
        app.refresh_inspector();
        app.focus = super::Focus::Inspector;
        app.inspector_sel = Some(4);
        app.inspector_sel_id = Some(id);
        let later = std::time::Instant::now() + std::time::Duration::from_millis(250);
        app.refresh_inspector_at(later);
        assert_eq!(app.inspector_output_id, Some(id));
        assert_eq!(app.inspector_output.as_deref(), Some("hi\n"));
    }

    #[test]
    fn inspector_selected_silent_command_exposes_empty_recorded_output() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        let id = store
            .append(&zet_blocks::Block {
                id: 0,
                session: "session-a".to_string(),
                command: "false".to_string(),
                output: String::new(),
                exit_status: zet_blocks::ExitStatus::Known(1),
                cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                duration: zet_blocks::Duration::Observed(1),
            })
            .unwrap();
        let recorder = zet_blocks::Recorder::new(store, "session-a");
        app.tabs[0].recorder = Some(recorder);
        app.refresh_inspector();
        app.focus = super::Focus::Inspector;
        app.inspector_sel = Some(4);
        app.inspector_sel_id = Some(id);
        let later = std::time::Instant::now() + std::time::Duration::from_millis(250);
        app.refresh_inspector_at(later);

        assert_eq!(app.inspector_output_id, Some(id));
        assert_eq!(app.inspector_output.as_deref(), Some(""));
        assert!(!app.inspector_output_truncated);
    }

    #[test]
    fn inspector_output_clears_on_session_replacement() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        let id = store
            .append(&zet_blocks::Block {
                id: 0,
                session: "session-a".to_string(),
                command: "echo hi".to_string(),
                output: "hi".to_string(),
                exit_status: zet_blocks::ExitStatus::Known(0),
                cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                duration: zet_blocks::Duration::Observed(1),
            })
            .unwrap();
        let recorder = zet_blocks::Recorder::new(store, "session-a");
        app.tabs[0].recorder = Some(recorder);
        app.tabs[0].session_id = 10;
        app.refresh_inspector();
        app.inspector_sel = Some(4);
        app.inspector_sel_id = Some(id);
        app.inspector_output = Some("hi".to_string());
        app.inspector_output_id = Some(id);

        app.tabs[0].session_id = 20;
        app.refresh_inspector();
        assert_eq!(app.inspector_output, None);
        assert_eq!(app.inspector_output_id, None);
    }

    #[test]
    fn inspector_switching_commands_does_not_show_stale_output() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        let _first = store
            .append(&zet_blocks::Block {
                id: 0,
                session: "session-a".to_string(),
                command: "echo first".to_string(),
                output: "first output".to_string(),
                exit_status: zet_blocks::ExitStatus::Known(0),
                cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                duration: zet_blocks::Duration::Observed(1),
            })
            .unwrap();
        let second = store
            .append(&zet_blocks::Block {
                id: 0,
                session: "session-a".to_string(),
                command: "echo second".to_string(),
                output: "second output".to_string(),
                exit_status: zet_blocks::ExitStatus::Known(0),
                cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                duration: zet_blocks::Duration::Observed(1),
            })
            .unwrap();
        let recorder = zet_blocks::Recorder::new(store, "session-a");
        app.tabs[0].recorder = Some(recorder);
        app.refresh_inspector();

        let now = std::time::Instant::now();
        app.refresh_inspector_at(now);
        app.inspector_sel = Some(4);
        app.inspector_sel_id = Some(_first);
        app.inspector_output = None;
        app.inspector_output_id = None;
        app.sync_inspector_output();
        assert_eq!(app.inspector_output.as_deref(), Some("first output"));

        // Switch without advancing the 250 ms poll interval.
        app.inspector_sel = Some(5);
        app.inspector_sel_id = Some(second);
        app.inspector_output = None;
        app.inspector_output_id = None;
        app.sync_inspector_output();
        assert_eq!(app.inspector_output.as_deref(), Some("second output"));
        assert_ne!(app.inspector_output.as_deref(), Some("first output"));
    }

    #[test]
    fn inspector_timeline_shows_cross_session_observed_work() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        store
            .append(&zet_blocks::Block {
                id: 0,
                session: "session-a".to_string(),
                command: "echo a".to_string(),
                output: "a".to_string(),
                exit_status: zet_blocks::ExitStatus::Known(1),
                cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                duration: zet_blocks::Duration::Observed(2),
            })
            .unwrap();
        store
            .append(&zet_blocks::Block {
                id: 0,
                session: "session-b".to_string(),
                command: "echo b".to_string(),
                output: "b".to_string(),
                exit_status: zet_blocks::ExitStatus::Known(0),
                cwd: zet_blocks::Cwd::Unknown,
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                duration: zet_blocks::Duration::Observed(3),
            })
            .unwrap();
        let recorder = zet_blocks::Recorder::new(store, "session-a");
        app.tabs[0].recorder = Some(recorder);
        app.refresh_inspector();
        let snapshot = app.inspector_cache.snapshot().unwrap();
        assert_eq!(snapshot.timeline.len(), 2);
        assert_eq!(snapshot.timeline[0].session, "session-a");
        assert_eq!(snapshot.timeline[1].session, "session-b");
        assert_eq!(snapshot.timeline[0].cwd, "legacy/unverified: /tmp");
        assert_eq!(snapshot.timeline[1].cwd, "unknown");
        assert_eq!(snapshot.commands[0].cwd, "legacy/unverified: /tmp");
        assert_eq!(
            snapshot.timeline[0].exit_status,
            zet_blocks::ExitStatus::Known(1)
        );
        assert_eq!(
            snapshot.timeline[1].exit_status,
            zet_blocks::ExitStatus::Known(0)
        );
    }

    #[test]
    fn inspector_timeline_toggle_clears_selection_and_output() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        app.inspector_view = super::panels::InspectorView::Session;
        app.inspector_sel = Some(4);
        app.inspector_sel_id = Some(1);
        app.inspector_output = Some("old".to_string());
        app.inspector_output_id = Some(1);
        app.inspector_output_truncated = true;
        app.inspector_expanded_id = Some(1);

        app.set_inspector_view(super::panels::InspectorView::Timeline);

        assert_eq!(app.inspector_view, super::panels::InspectorView::Timeline);
        assert_eq!(app.inspector_sel, None);
        assert_eq!(app.inspector_sel_id, None);
        assert_eq!(app.inspector_output, None);
        assert_eq!(app.inspector_expanded_id, None);
    }

    #[test]
    fn inspector_timeline_output_uses_selected_entry_session() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        let _first = store
            .append(&zet_blocks::Block {
                id: 0,
                session: "session-a".to_string(),
                command: "echo a".to_string(),
                output: "output a".to_string(),
                exit_status: zet_blocks::ExitStatus::Known(0),
                cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                duration: zet_blocks::Duration::Observed(1),
            })
            .unwrap();
        let second = store
            .append(&zet_blocks::Block {
                id: 0,
                session: "session-b".to_string(),
                command: "echo b".to_string(),
                output: "output b".to_string(),
                exit_status: zet_blocks::ExitStatus::Known(0),
                cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                duration: zet_blocks::Duration::Observed(1),
            })
            .unwrap();
        let recorder = zet_blocks::Recorder::new(store, "session-a");
        app.tabs[0].recorder = Some(recorder);
        app.inspector_view = super::panels::InspectorView::Timeline;
        app.refresh_inspector();
        app.inspector_sel = Some(5);
        app.inspector_sel_id = Some(second);
        app.inspector_output = None;
        app.inspector_output_id = None;
        app.inspector_output_truncated = false;
        app.sync_inspector_output();
        assert_eq!(app.inspector_output.as_deref(), Some("output b"));
    }

    #[test]
    fn inspector_background_timeline_change_marks_cache_dirty() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        store
            .append(&zet_blocks::Block {
                id: 0,
                session: "session-a".to_string(),
                command: "echo a".to_string(),
                output: "a".to_string(),
                exit_status: zet_blocks::ExitStatus::Known(0),
                cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                duration: zet_blocks::Duration::Observed(1),
            })
            .unwrap();
        let recorder = zet_blocks::Recorder::new(store, "session-a");
        app.tabs[0].recorder = Some(recorder);
        app.refresh_inspector();
        assert_eq!(app.inspector_cache.last_timeline_max_id, Some(1));

        app.tabs[0]
            .recorder
            .as_ref()
            .unwrap()
            .store()
            .append(&zet_blocks::Block {
                id: 0,
                session: "session-b".to_string(),
                command: "echo b".to_string(),
                output: "b".to_string(),
                exit_status: zet_blocks::ExitStatus::Known(0),
                cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                duration: zet_blocks::Duration::Observed(1),
            })
            .unwrap();

        let later = std::time::Instant::now() + std::time::Duration::from_millis(250);
        app.refresh_inspector_at(later);
        assert!(
            app.inspector_cache.dirty
                || app.inspector_cache.snapshot().unwrap().timeline.len() == 2
        );
    }

    #[test]
    fn inspector_timeline_selection_survives_unchanged_refresh() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        let id = store
            .append(&zet_blocks::Block {
                id: 0,
                session: "session-a".to_string(),
                command: "echo a".to_string(),
                output: "a".to_string(),
                exit_status: zet_blocks::ExitStatus::Known(0),
                cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                duration: zet_blocks::Duration::Observed(1),
            })
            .unwrap();
        let recorder = zet_blocks::Recorder::new(store, "session-a");
        app.tabs[0].recorder = Some(recorder);
        app.inspector_view = super::panels::InspectorView::Timeline;
        app.refresh_inspector();
        app.inspector_sel = Some(4);
        app.inspector_sel_id = Some(id);
        app.inspector_output = Some("a".to_string());
        app.inspector_output_id = Some(id);

        let now = std::time::Instant::now() + std::time::Duration::from_millis(250);
        app.refresh_inspector_at(now);
        assert_eq!(app.inspector_sel, Some(4));
        assert_eq!(app.inspector_sel_id, Some(id));
        assert_eq!(app.inspector_output.as_deref(), Some("a"));
    }

    #[test]
    fn inspector_timeline_toggle_changes_view_and_clears_stale_state() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        app.inspector_view = super::panels::InspectorView::Session;
        app.inspector_sel = Some(4);
        app.inspector_sel_id = Some(7);
        app.inspector_output = Some("old".to_string());
        app.inspector_output_id = Some(7);
        app.inspector_output_truncated = true;
        app.inspector_expanded_id = Some(7);

        // Exercise the production toggle path used by T and the mouse.
        app.set_inspector_view(super::panels::InspectorView::Timeline);

        assert_eq!(app.inspector_view, super::panels::InspectorView::Timeline);
        assert_eq!(app.inspector_sel, None);
        assert_eq!(app.inspector_sel_id, None);
        assert_eq!(app.inspector_output, None);
        assert_eq!(app.inspector_output_id, None);
        assert_eq!(app.inspector_expanded_id, None);

        app.inspector_sel = Some(4);
        app.inspector_sel_id = Some(7);
        app.inspector_output = Some("old".to_string());
        app.inspector_expanded_id = Some(7);
        app.set_inspector_view(super::panels::InspectorView::Session);
        assert_eq!(app.inspector_view, super::panels::InspectorView::Session);
        assert_eq!(app.inspector_sel, None);
        assert_eq!(app.inspector_output, None);
        assert_eq!(app.inspector_expanded_id, None);
    }

    #[test]
    fn timeline_session_badges_are_collision_resistant() {
        let rows = vec![
            super::panels::CommandRow {
                id: 1,
                session: "shared-prefix-a".to_string(),
                command: "echo a".to_string(),
                exit_status: zet_blocks::ExitStatus::Known(0),
                duration: "1ms".to_string(),
                cwd: "/tmp".to_string(),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                provenance: super::panels::Provenance::Observed,
            },
            super::panels::CommandRow {
                id: 2,
                session: "shared-prefix-b".to_string(),
                command: "echo b".to_string(),
                exit_status: zet_blocks::ExitStatus::Known(0),
                duration: "1ms".to_string(),
                cwd: "/tmp".to_string(),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                provenance: super::panels::Provenance::Observed,
            },
            super::panels::CommandRow {
                id: 3,
                session: "shared-prefix-a".to_string(),
                command: "echo c".to_string(),
                exit_status: zet_blocks::ExitStatus::Known(0),
                duration: "1ms".to_string(),
                cwd: "/tmp".to_string(),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                provenance: super::panels::Provenance::Observed,
            },
        ];
        let badges = super::panels::timeline_session_badges(&rows);
        assert_eq!(badges, vec!["S1", "S2", "S1"]);
    }

    #[test]
    fn timeline_keyboard_selection_uses_displayed_entries_and_their_session_output() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        let first = store
            .append(&zet_blocks::Block {
                id: 0,
                session: "session-a".to_string(),
                command: "echo a".to_string(),
                output: "output a".to_string(),
                exit_status: zet_blocks::ExitStatus::Known(1),
                cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                duration: zet_blocks::Duration::Observed(2),
            })
            .unwrap();
        let second = store
            .append(&zet_blocks::Block {
                id: 0,
                session: "session-b".to_string(),
                command: "echo b".to_string(),
                output: "output b".to_string(),
                exit_status: zet_blocks::ExitStatus::Known(0),
                cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                duration: zet_blocks::Duration::Observed(3),
            })
            .unwrap();
        app.tabs[0].recorder = Some(zet_blocks::Recorder::new(store, "session-a"));
        app.inspector_view = super::panels::InspectorView::Timeline;
        app.refresh_inspector();
        app.focus = super::Focus::Inspector;

        let down = || winit::keyboard::Key::Named(winit::keyboard::NamedKey::ArrowDown);
        app.handle_key_parts(
            down(),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.inspector_sel, Some(4));
        assert_eq!(app.inspector_sel_id, Some(first));
        assert_eq!(app.inspector_output.as_deref(), Some("output a"));

        app.handle_key_parts(
            down(),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.inspector_sel, Some(5));
        assert_eq!(app.inspector_sel_id, Some(second));
        assert_eq!(app.inspector_output.as_deref(), Some("output b"));
        assert_eq!(
            app.inspector_cache
                .snapshot()
                .unwrap()
                .timeline
                .iter()
                .find(|row| row.id == second)
                .unwrap()
                .session,
            "session-b"
        );

        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::ArrowUp),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.inspector_sel_id, Some(first));
        assert_eq!(app.inspector_output.as_deref(), Some("output a"));
    }

    #[test]
    fn timeline_enter_expands_and_collapses_the_selected_preview() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        let mut ids = Vec::new();
        for i in 0..8 {
            ids.push(
                store
                    .append(&zet_blocks::Block {
                        id: 0,
                        session: if i % 2 == 0 {
                            "session-a".to_string()
                        } else {
                            "session-b".to_string()
                        },
                        command: format!("echo {i}"),
                        output: format!("line {i}\nsecond {i}\nthird {i}"),
                        exit_status: zet_blocks::ExitStatus::Known(0),
                        cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                        command_provenance: zet_blocks::CommandProvenance::Unknown,
                        git_branch: zet_blocks::GitBranch::Unknown,
                        duration: zet_blocks::Duration::Observed(1),
                    })
                    .unwrap(),
            );
        }
        app.tabs[0].recorder = Some(zet_blocks::Recorder::new(store, "session-a"));
        app.inspector_view = super::panels::InspectorView::Timeline;
        app.refresh_inspector();
        app.focus = super::Focus::Inspector;

        // Enter with no selection inspects the first visible event.
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Enter),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.inspector_sel_id, Some(ids[0]));
        assert!(!app.inspector_expanded());

        let rows = app.frame_layout().inspector.unwrap().rows;
        let compact = super::panels::timeline_layout(rows, 8, false);
        let expanded = super::panels::timeline_layout(rows, 8, true);
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Enter),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.inspector_expanded_id, Some(ids[0]));
        assert!(app.inspector_expanded());
        assert!(expanded.preview_rows > compact.preview_rows);
        assert!(expanded.visible_commands <= compact.visible_commands);

        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Enter),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.inspector_expanded_id, None);
        assert!(!app.inspector_expanded());
        assert_eq!(app.inspector_sel_id, Some(ids[0]));
        assert_eq!(
            app.inspector_output.as_deref(),
            Some("line 0\nsecond 0\nthird 0")
        );
    }

    #[test]
    fn timeline_short_window_mouse_and_keyboard_only_reach_visible_entries() {
        let mut app = make_test_app(
            120,
            13,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        let mut ids = Vec::new();
        for i in 0..8 {
            ids.push(
                store
                    .append(&zet_blocks::Block {
                        id: 0,
                        session: "session-a".to_string(),
                        command: format!("echo {i}"),
                        output: String::new(),
                        exit_status: zet_blocks::ExitStatus::Known(0),
                        cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                        command_provenance: zet_blocks::CommandProvenance::Unknown,
                        git_branch: zet_blocks::GitBranch::Unknown,
                        duration: zet_blocks::Duration::Observed(1),
                    })
                    .unwrap(),
            );
        }
        app.tabs[0].recorder = Some(zet_blocks::Recorder::new(store, "session-a"));
        app.inspector_view = super::panels::InspectorView::Timeline;
        app.refresh_inspector();
        let rows = app.frame_layout().inspector.unwrap().rows;
        let layout = super::panels::timeline_layout(rows, 8, false);
        assert!(layout.visible_commands < 8);
        assert_eq!(layout.preview_start, None);
        assert_eq!(app.inspector_visible_count(), layout.visible_commands);

        // Mouse targets exist only on drawn event rows.
        app.handle_mouse_click(900.0, 60.0 + 20.0 * 7.0 + 10.0, 10, 20);
        assert_eq!(app.inspector_sel, Some(4));
        app.handle_mouse_click(900.0, 60.0 + 20.0 * 9.0 + 10.0, 10, 20);
        assert_eq!(app.inspector_sel, None);
        for hidden_row in [layout.list_end, layout.footer_row] {
            assert_eq!(
                super::panels::inspector_selection_at_row(
                    super::panels::InspectorView::Timeline,
                    hidden_row,
                    8,
                    rows,
                    false,
                ),
                None
            );
        }

        // Keyboard wraps inside the same visible set.
        app.focus = super::Focus::Inspector;
        app.inspector_sel = Some(super::panels::inspector_selection_for_command(0));
        app.inspector_sel_id = Some(ids[0]);
        for _ in 0..layout.visible_commands {
            app.handle_key_parts(
                winit::keyboard::Key::Named(winit::keyboard::NamedKey::ArrowDown),
                None,
                true,
                winit::keyboard::ModifiersState::empty(),
                None,
            );
        }
        assert_eq!(
            app.inspector_sel,
            Some(super::panels::inspector_selection_for_command(0))
        );
        assert_eq!(app.inspector_sel_id, Some(ids[0]));
        for _ in 0..3 {
            app.handle_key_parts(
                winit::keyboard::Key::Named(winit::keyboard::NamedKey::ArrowDown),
                None,
                true,
                winit::keyboard::ModifiersState::empty(),
                None,
            );
        }
        assert_eq!(app.inspector_sel_id, Some(ids[layout.visible_commands - 1]));
        assert!(!ids[layout.visible_commands..].contains(&app.inspector_sel_id.unwrap()));
    }

    #[test]
    fn timeline_preview_and_footer_clicks_are_not_command_targets() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        let store = zet_blocks::Store::open_in_memory().unwrap();
        for i in 0..8 {
            store
                .append(&zet_blocks::Block {
                    id: 0,
                    session: "session-a".to_string(),
                    command: format!("echo {i}"),
                    output: String::new(),
                    exit_status: zet_blocks::ExitStatus::Known(0),
                    cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
                    command_provenance: zet_blocks::CommandProvenance::Unknown,
                    git_branch: zet_blocks::GitBranch::Unknown,
                    duration: zet_blocks::Duration::Observed(1),
                })
                .unwrap();
        }
        app.tabs[0].recorder = Some(zet_blocks::Recorder::new(store, "session-a"));
        app.inspector_view = super::panels::InspectorView::Timeline;
        app.refresh_inspector();
        app.inspector_sel = Some(4);
        app.inspector_sel_id = Some(1);
        let rows = app.frame_layout().inspector.unwrap().rows;
        let layout = super::panels::timeline_layout(rows, 8, false);
        let preview_start = layout.preview_start.unwrap();
        app.handle_mouse_click(900.0, 60.0 + 20.0 * f64::from(preview_start) + 10.0, 10, 20);
        assert_eq!(app.inspector_sel, None);
        assert_eq!(app.inspector_sel_id, None);
        app.inspector_sel = Some(4);
        app.inspector_sel_id = Some(1);
        app.handle_mouse_click(
            900.0,
            60.0 + 20.0 * f64::from(layout.footer_row) + 10.0,
            10,
            20,
        );
        assert_eq!(app.inspector_sel, None);
        assert_eq!(app.inspector_output, None);
    }

    #[test]
    fn timeline_reports_empty_history_separately_from_unreadable_recording() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        app.refresh_inspector();
        let unavailable = app.inspector_cache.snapshot().unwrap();
        assert!(unavailable.timeline.is_empty());
        assert_eq!(
            unavailable.timeline_availability,
            super::panels::TimelineAvailability::Unavailable
        );
        assert_eq!(
            unavailable.timeline_availability.empty_message(),
            "RECORDING UNAVAILABLE"
        );

        let store = zet_blocks::Store::open_in_memory().unwrap();
        app.tabs[0].recorder = Some(zet_blocks::Recorder::new(store, "session-a"));
        app.inspector_cache.mark_dirty();
        app.refresh_inspector();
        let empty = app.inspector_cache.snapshot().unwrap();
        assert!(empty.timeline.is_empty());
        assert_eq!(
            empty.timeline_availability,
            super::panels::TimelineAvailability::Recorded
        );
        assert_eq!(
            empty.timeline_availability.empty_message(),
            "NO OBSERVED WORK"
        );
    }

    #[test]
    fn timeline_mode_switch_preserves_terminal_geometry_and_input_ownership() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        let before = app.frame_layout();
        app.focus = super::Focus::Inspector;
        app.handle_key_parts(
            winit::keyboard::Key::Character("t".into()),
            Some("t"),
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.inspector_view, super::panels::InspectorView::Timeline);
        let after = app.frame_layout();
        assert_eq!(after.term, before.term);
        assert_eq!(after.inspector, before.inspector);
        assert_eq!(after.rail, before.rail);
        app.handle_key_parts(
            winit::keyboard::Key::Character("x".into()),
            Some("x"),
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.focus, super::Focus::Inspector);
    }

    #[test]
    fn inspector_rebuilds_for_same_index_session_replacement() {
        let mut app = make_test_app(
            120,
            40,
            crate::window::layout::LayoutMode::MissionControl.layout(),
        );
        app.tabs[0].session_id = 10;
        app.refresh_inspector();
        app.inspector_sel = Some(2);
        assert_eq!(app.inspector_cache.last_session_id, Some(10));

        app.tabs[0].session_id = 20;
        app.refresh_inspector();
        assert_eq!(app.inspector_cache.last_session_id, Some(20));
        assert_eq!(app.inspector_sel, None);
        assert!(app.inspector_cache.snapshot().is_some());
    }

    #[test]
    fn real_osc133_markers_through_pty_receiver_persist_block() {
        let temp = TempDir::new("osc-persist");
        let store = Store::open(temp.db().to_str().unwrap()).unwrap();
        let (tab, tx) = recorder_tab(store, "session-osc");
        let mut app = app_with_tabs(vec![tab]);

        tx.send((OSC_BLOCK.to_vec(), std::time::Instant::now()))
            .unwrap();
        drop(tx);
        app.pump_tab(0);

        let rec = app.tabs[0].recorder.as_ref().expect("recorder");
        let blocks = rec.blocks().unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].command, "opencode run");
        assert_eq!(blocks[0].output, "started");
        assert_eq!(blocks[0].exit_status, zet_blocks::ExitStatus::Known(0));
        assert_eq!(blocks[0].session, "session-osc");

        let session = zet_agent_observe::SessionRef::new("session-osc").unwrap();
        let observations = app.agent_observations.for_session(&session);
        assert_eq!(observations.len(), 1);
        assert_eq!(
            observations[0].source(),
            zet_agent_observe::EvidenceSource::RecordedCommand
        );
    }

    #[test]
    fn closing_tab_delivers_block_id_to_agent_observations() {
        let temp = TempDir::new("close-observation");
        let db = temp.db();
        let store = Store::open(db.to_str().unwrap()).unwrap();
        let (tab, tx) = recorder_tab(store, "session-close");
        let mut app = app_with_tabs(vec![tab]);

        tx.send((OSC_BLOCK.to_vec(), std::time::Instant::now()))
            .unwrap();
        drop(tx);
        app.finalize_tab_for_closure(0);

        let session = zet_agent_observe::SessionRef::new("session-close").unwrap();
        let observations = app.agent_observations.for_session(&session);
        assert_eq!(observations.len(), 1);
        let dto = observations[0].to_dto();
        assert_eq!(
            dto.source,
            zet_agent_observe::EvidenceSource::RecordedCommand
        );
        let block_id = dto.command.expect("persisted block id");
        assert!(block_id > 0);

        // The recorder/store are released by finalization; the persisted
        // identity the observation carries must resolve in the real store.
        let reopened = Store::open(db.to_str().unwrap()).unwrap();
        let block = reopened.get(block_id).unwrap();
        assert_eq!(block.command, "opencode run");
        assert_eq!(block.session, "session-close");
        assert_eq!(app.agent_observations.recorded_delivery_incomplete(), 0);
    }

    #[test]
    fn one_failed_append_counts_once_across_pumps_and_finalization() {
        let temp = TempDir::new("failed-append");
        let store = failing_append_store(&temp);
        let (tab, tx) = recorder_tab(store, "session-fail");
        let mut app = app_with_tabs(vec![tab]);

        tx.send((OSC_BLOCK.to_vec(), std::time::Instant::now()))
            .unwrap();
        drop(tx);
        for _ in 0..300 {
            app.pump_tab(0);
        }

        assert_eq!(
            app.tabs[0]
                .recorder
                .as_ref()
                .unwrap()
                .recorded_failed_persists(),
            1
        );
        assert_eq!(app.agent_observations.recorded_persistence_failures(), 1);
        assert_eq!(app.agent_observations.recorded_dropped(), 0);
        assert_eq!(app.agent_observations.recorded_delivery_incomplete(), 0);

        app.finalize_tab_for_closure(0);
        assert_eq!(app.agent_observations.recorded_persistence_failures(), 1);
        assert_eq!(app.agent_observations.recorded_dropped(), 0);
        assert_eq!(app.agent_observations.recorded_delivery_incomplete(), 0);
    }

    #[test]
    fn shell_death_exit_finalizes_all_tabs_through_shared_path() {
        let (tab_a, tx_a) = recorder_tab(Store::open_in_memory().unwrap(), "session-death-a");
        let (tab_b, tx_b) = recorder_tab(Store::open_in_memory().unwrap(), "session-death-b");
        let mut app = app_with_tabs(vec![tab_a, tab_b]);

        tx_a.send((OSC_BLOCK.to_vec(), std::time::Instant::now()))
            .unwrap();
        tx_b.send((OSC_BLOCK.to_vec(), std::time::Instant::now()))
            .unwrap();
        drop(tx_a);
        drop(tx_b);
        app.tabs[0].dead = true;

        app.finalize_all_tabs_for_exit();

        for id in ["session-death-a", "session-death-b"] {
            assert!(app.tabs.iter().all(|tab| tab.finalized));
            let session = zet_agent_observe::SessionRef::new(id).unwrap();
            let observations = app.agent_observations.for_session(&session);
            assert_eq!(observations.len(), 1, "missing observation for {id}");
            assert!(observations[0].to_dto().command.is_some());
        }
        assert_eq!(app.agent_observations.recorded_delivery_incomplete(), 0);
    }

    #[test]
    fn multiple_tabs_close_without_losing_session_attribution() {
        let (tab_a, tx_a) = recorder_tab(Store::open_in_memory().unwrap(), "session-attrib-a");
        let (tab_b, tx_b) = recorder_tab(Store::open_in_memory().unwrap(), "session-attrib-b");
        let mut app = app_with_tabs(vec![tab_a, tab_b]);

        tx_a.send((
            b"$ \x1b]133;B\x07opencode run a\x1b]133;C\x07\r\nok\r\n\x1b]133;D;0\x07".to_vec(),
            std::time::Instant::now(),
        ))
        .unwrap();
        tx_b.send((
            b"$ \x1b]133;B\x07claude run b\x1b]133;C\x07\r\nok\r\n\x1b]133;D;0\x07".to_vec(),
            std::time::Instant::now(),
        ))
        .unwrap();
        drop(tx_a);
        drop(tx_b);

        app.finalize_all_tabs_for_exit();

        for (id, name) in [
            ("session-attrib-a", "opencode"),
            ("session-attrib-b", "claude"),
        ] {
            let session = zet_agent_observe::SessionRef::new(id).unwrap();
            let observations = app.agent_observations.for_session(&session);
            assert_eq!(observations.len(), 1, "missing observation for {id}");
            let dto = observations[0].to_dto();
            assert_eq!(dto.session, id);
            assert_eq!(dto.command_name.as_deref(), Some(name));
            assert!(dto.command.is_some());
        }
        assert_eq!(app.agent_observations.recorded_delivery_incomplete(), 0);
    }

    #[test]
    fn repeated_finalization_is_idempotent() {
        let (tab, tx) = recorder_tab(Store::open_in_memory().unwrap(), "session-idem");
        let mut app = app_with_tabs(vec![tab]);
        tx.send((OSC_BLOCK.to_vec(), std::time::Instant::now()))
            .unwrap();
        drop(tx);

        let session = zet_agent_observe::SessionRef::new("session-idem").unwrap();
        let counters = |app: &App| {
            (
                app.agent_observations.len(),
                app.agent_observations.for_session(&session).len(),
                app.agent_observations.recorded_dropped(),
                app.agent_observations.recorded_persistence_failures(),
                app.agent_observations.recorded_delivery_incomplete(),
            )
        };

        app.finalize_tab_for_closure(0);
        let first = counters(&app);
        assert_eq!(first, (1, 1, 0, 0, 0));

        for _ in 0..3 {
            app.finalize_tab_for_closure(0);
            app.finalize_all_tabs_for_exit();
        }
        assert_eq!(counters(&app), first);
    }

    #[test]
    fn late_bytes_before_close_are_fed_and_delivery_is_complete() {
        let temp = TempDir::new("late-bytes");
        let db = temp.db();
        let store = Store::open(db.to_str().unwrap()).unwrap();
        let (tab, tx) = recorder_tab(store, "session-late");
        let mut app = app_with_tabs(vec![tab]);

        // The prompt/input marker lands on an ordinary pump; the rest of
        // the command arrives only after that pump, right before closure.
        tx.send((b"$ \x1b]133;B\x07".to_vec(), std::time::Instant::now()))
            .unwrap();
        app.pump_tab(0);
        assert_eq!(app.tabs[0].recorder.as_ref().unwrap().block_count(), 0);

        tx.send((
            b"opencode run\x1b]133;C\x07\r\nlate\r\n\x1b]133;D;0\x07".to_vec(),
            std::time::Instant::now(),
        ))
        .unwrap();
        drop(tx);
        app.finalize_tab_for_closure(0);

        let session = zet_agent_observe::SessionRef::new("session-late").unwrap();
        let observations = app.agent_observations.for_session(&session);
        assert_eq!(observations.len(), 1);
        let block_id = observations[0].to_dto().command.expect("block id");
        let reopened = Store::open(db.to_str().unwrap()).unwrap();
        assert_eq!(reopened.get(block_id).unwrap().output, "late");
        assert_eq!(app.agent_observations.recorded_delivery_incomplete(), 0);
    }

    #[cfg(unix)]
    fn check_pty_final_drain(parts: &[&str]) {
        use crate::terminal_engine::{EngineKind, TerminalEngine};
        use std::time::{Duration, Instant};

        let temp = TempDir::new("pty-duration");
        let db = temp.db();
        let store = Store::open(db.to_str().unwrap()).unwrap();
        let (mut tab, tx) = recorder_tab(store, "pty-duration");
        #[cfg(feature = "ghostty-vt")]
        let kind = EngineKind::Ghostty;
        #[cfg(not(feature = "ghostty-vt"))]
        let kind = EngineKind::ZetTerm;
        tab.engine = TerminalEngine::init(kind).unwrap();

        // Each newline releases exactly one more fragment. Disable echo
        // and output translation so byte counts identify marker boundaries.
        let script = r#"stty -echo -opost || exit 1
            for part do
                printf '%s' "$part"
                shift
                if [ "$#" -gt 0 ]; then read -r gate || exit 1; fi
            done"#;
        let mut args = vec![
            "-i",
            "PATH=/usr/bin:/bin",
            "/bin/sh",
            "-c",
            script,
            "fixture",
        ];
        args.extend_from_slice(parts);
        let mut session =
            zet_pty::Session::spawn_with_cwd("/usr/bin/env", &args, 80, 24, Some(&temp.path))
                .unwrap();
        let reader = session.clone_reader().unwrap();
        // Queue the entire single-write fixture before starting the reader.
        if parts.len() == 1 {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(status) = session.try_exit().unwrap() {
                    assert_eq!(status, 0);
                    tab.dead = true;
                    break;
                }
                assert!(Instant::now() < deadline, "fixture did not exit");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let (wake, notices) = std::sync::mpsc::channel();
        super::spawn_pty_reader(reader, tx, move |n, at| {
            let _ = wake.send((n, at));
        });

        // Observe only enqueue metadata. Leave the real receiver untouched
        // until closure, even if the kernel splits a fragment across reads.
        let mut ends = Vec::new();
        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                // Unequal gaps distinguish marker prefixes from terminators.
                std::thread::sleep(Duration::from_millis(if i == 1 { 25 } else { 10 }));
                session.write_all(b"\n").unwrap();
            }
            let mut remaining = part.len();
            loop {
                let (n, at) = notices.recv_timeout(Duration::from_secs(5)).unwrap();
                remaining = remaining.checked_sub(n).unwrap();
                if parts.len() == 1 {
                    assert_eq!(remaining, 0, "fixture must fit in one PTY read");
                }
                if remaining == 0 {
                    ends.push(at);
                    break;
                }
            }
        }
        let expected = match ends.as_slice() {
            [_] => zet_blocks::Duration::Unknown,
            [_, start, _, done] => {
                let elapsed = done.duration_since(*start);
                assert!(elapsed >= Duration::from_millis(10));
                zet_blocks::Duration::Observed(elapsed.as_millis() as u64)
            }
            _ => unreachable!(),
        };
        tab.session = Some(session);
        let mut app = app_with_tabs(vec![tab]);
        std::thread::sleep(Duration::from_millis(30));
        assert!(Instant::now().duration_since(*ends.last().unwrap()) >= Duration::from_millis(30));
        app.finalize_tab_for_closure(0);
        assert_eq!(app.tabs[0].engine.kind(), kind);
        assert_eq!(app.agent_observations.recorded_delivery_incomplete(), 0);
        let id = zet_agent_observe::SessionRef::new("pty-duration").unwrap();
        let observations = app.agent_observations.for_session(&id);
        assert_eq!(observations.len(), 1);
        let block_id = observations[0].to_dto().command.unwrap();
        let block = Store::open(db.to_str().unwrap())
            .unwrap()
            .get(block_id)
            .unwrap();
        assert_eq!(block.output, "started");
        assert_eq!(block.duration, expected);
    }

    #[cfg(unix)]
    #[test]
    fn pty_final_drain_fragmented_markers_use_terminating_reads() {
        check_pty_final_drain(&[
            "$ \x1b]133;B\x07opencode run\x1b]133;C",
            "\x07",
            "\r\nstarted\r\n\x1b]133;D;0",
            "\x07",
        ]);
    }

    #[cfg(unix)]
    #[test]
    fn pty_final_drain_same_read_is_unknown() {
        check_pty_final_drain(&[std::str::from_utf8(OSC_BLOCK).unwrap()]);
    }

    #[test]
    fn final_drain_preserves_distinct_read_timestamps() {
        let temp = TempDir::new("final-drain-distinct");
        let db = temp.db();
        let store = Store::open(db.to_str().unwrap()).unwrap();
        let (tab, tx) = recorder_tab(store, "session-final-distinct");
        let mut app = app_with_tabs(vec![tab]);

        // Input marker is pumped live; exec and done arrive later in separate
        // reads with distinct observed instants.
        tx.send((b"$ \x1b]133;B\x07".to_vec(), std::time::Instant::now()))
            .unwrap();
        app.pump_tab(0);
        assert_eq!(app.tabs[0].recorder.as_ref().unwrap().block_count(), 0);

        let exec_at = std::time::Instant::now();
        let done_at = exec_at + std::time::Duration::from_millis(12);
        tx.send((b"opencode run\x1b]133;C\x07\r\nlate\r\n".to_vec(), exec_at))
            .unwrap();
        tx.send((b"\x1b]133;D;0\x07".to_vec(), done_at)).unwrap();
        drop(tx);
        app.finalize_tab_for_closure(0);

        let session = zet_agent_observe::SessionRef::new("session-final-distinct").unwrap();
        let observations = app.agent_observations.for_session(&session);
        assert_eq!(observations.len(), 1);
        let block_id = observations[0].to_dto().command.expect("block id");
        let reopened = Store::open(db.to_str().unwrap()).unwrap();
        let block = reopened.get(block_id).unwrap();
        assert_eq!(block.output, "late");
        assert_eq!(block.duration, zet_blocks::Duration::Observed(12));
        assert_eq!(app.agent_observations.recorded_delivery_incomplete(), 0);
    }

    #[test]
    fn final_drain_same_read_timestamp_stays_unknown() {
        let temp = TempDir::new("final-drain-same-read");
        let db = temp.db();
        let store = Store::open(db.to_str().unwrap()).unwrap();
        let (tab, tx) = recorder_tab(store, "session-final-same-read");
        let mut app = app_with_tabs(vec![tab]);

        tx.send((b"$ \x1b]133;B\x07".to_vec(), std::time::Instant::now()))
            .unwrap();
        app.pump_tab(0);

        let same_at = std::time::Instant::now();
        tx.send((
            b"opencode run\x1b]133;C\x07\r\nlate\r\n\x1b]133;D;0\x07".to_vec(),
            same_at,
        ))
        .unwrap();
        drop(tx);
        app.finalize_tab_for_closure(0);

        let session = zet_agent_observe::SessionRef::new("session-final-same-read").unwrap();
        let observations = app.agent_observations.for_session(&session);
        assert_eq!(observations.len(), 1);
        let block_id = observations[0].to_dto().command.expect("block id");
        let reopened = Store::open(db.to_str().unwrap()).unwrap();
        assert_eq!(
            reopened.get(block_id).unwrap().duration,
            zet_blocks::Duration::Unknown
        );
        assert_eq!(app.agent_observations.recorded_delivery_incomplete(), 0);
    }

    #[test]
    fn live_receiver_at_close_reports_incomplete_delivery() {
        let (tab, tx) = recorder_tab(Store::open_in_memory().unwrap(), "session-live");
        let mut app = app_with_tabs(vec![tab]);
        tx.send((OSC_BLOCK.to_vec(), std::time::Instant::now()))
            .unwrap();

        // Keep the producer side alive: an empty try_recv is not EOF.
        app.finalize_tab_for_closure(0);
        let session = zet_agent_observe::SessionRef::new("session-live").unwrap();
        assert_eq!(app.agent_observations.for_session(&session).len(), 1);
        assert_eq!(app.agent_observations.recorded_delivery_incomplete(), 1);

        // The idempotence guard also prevents a second false report.
        app.finalize_tab_for_closure(0);
        assert_eq!(app.agent_observations.recorded_delivery_incomplete(), 1);
        drop(tx);
    }

    #[test]
    fn deep_live_receiver_stays_bounded_and_incomplete() {
        let (tab, tx) = recorder_tab(Store::open_in_memory().unwrap(), "session-deep");
        let mut app = app_with_tabs(vec![tab]);
        tx.send((OSC_BLOCK.to_vec(), std::time::Instant::now()))
            .unwrap();
        for _ in 0..200 {
            tx.send((vec![b'x'; 4096], std::time::Instant::now()))
                .unwrap();
        }

        app.finalize_tab_for_closure(0);

        // The completed block was still recorded; the unread tail is
        // represented as incomplete delivery rather than silently lost.
        let session = zet_agent_observe::SessionRef::new("session-deep").unwrap();
        assert_eq!(app.agent_observations.for_session(&session).len(), 1);
        assert_eq!(app.agent_observations.recorded_delivery_incomplete(), 1);
        drop(tx);
    }

    const PTY_SENTINEL: &[u8] = b"\x1b]9999;ZET-END\x07";

    /// A real PTY whose child echoes raw input back, then exits only after the
    /// test sends `PTY_SENTINEL`. Capturing the reader to EOF proves the exact
    /// complete byte stream (no unobserved trailing writes).
    struct PtyProbe {
        output: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        reader: Option<std::thread::JoinHandle<()>>,
    }

    impl PtyProbe {
        fn spawn() -> (zet_pty::Session, Self) {
            let mut session = zet_pty::Session::spawn(
                "sh",
                &["-c", "stty raw -echo; printf READY; exec cat"],
                80,
                24,
            )
            .unwrap();
            let mut reader = session.clone_reader().unwrap();
            let output = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = std::sync::Arc::clone(&output);
            let handle = std::thread::spawn(move || {
                let mut buf = [0u8; 256];
                loop {
                    match std::io::Read::read(&mut *reader, &mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => sink.lock().unwrap().extend_from_slice(&buf[..n]),
                    }
                }
            });
            let start = std::time::Instant::now();
            loop {
                if output.lock().unwrap().starts_with(b"READY") {
                    break;
                }
                if start.elapsed() > std::time::Duration::from_secs(3) {
                    session.shutdown();
                    let _ = handle.join();
                    panic!(
                        "capture shell did not become ready: {:?}",
                        output.lock().unwrap()
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            (
                session,
                Self {
                    output,
                    reader: Some(handle),
                },
            )
        }

        fn finish(mut self, session: &mut zet_pty::Session) -> Vec<u8> {
            session.write_all(PTY_SENTINEL).unwrap();
            let start = std::time::Instant::now();
            loop {
                let echoed = {
                    let out = self.output.lock().unwrap();
                    out.windows(PTY_SENTINEL.len()).any(|w| w == PTY_SENTINEL)
                };
                if echoed {
                    break;
                }
                if start.elapsed() > std::time::Duration::from_secs(3) {
                    session.shutdown();
                    if let Some(h) = self.reader.take() {
                        let _ = h.join();
                    }
                    panic!(
                        "PTY sentinel was not echoed: {:?}",
                        self.output.lock().unwrap()
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            session.shutdown();
            if let Some(h) = self.reader.take() {
                h.join().unwrap();
            }
            let out = self.output.lock().unwrap().clone();
            let rest = out
                .strip_prefix(b"READY")
                .unwrap_or_else(|| panic!("capture missing READY: {out:?}"));
            rest.strip_suffix(PTY_SENTINEL)
                .unwrap_or_else(|| panic!("capture missing sentinel suffix: {out:?}"))
                .to_vec()
        }
    }

    fn busy_app_with_pty(engine: super::TerminalEngine, session: zet_pty::Session) -> App {
        let mut app = make_test_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
        );
        let mut tab = make_test_tab();
        tab.session = Some(session);
        tab.engine = engine;
        tab.agent_busy = true;
        app.tabs = vec![tab];
        app.active = 0;
        app.focus = super::Focus::Terminal;
        app
    }

    fn send_busy_ctrl_c(app: &mut App) {
        app.handle_key_event(
            winit::keyboard::PhysicalKey::Code(winit::keyboard::KeyCode::KeyC),
            winit::keyboard::Key::Character("c".into()),
            Some("c"),
            true,
            false,
            winit::keyboard::ModifiersState::CONTROL,
            None,
        );
    }

    #[cfg(feature = "ghostty-vt")]
    fn ghostty_kitty_engine() -> super::TerminalEngine {
        let mut engine = super::TerminalEngine::init(super::EngineKind::Ghostty).unwrap();
        let mut observer = zet_term::Terminal::new(80, 24);
        engine.feed(b"\x1b[>3u", &mut observer).unwrap();
        engine
    }

    #[test]
    fn busy_legacy_ctrl_c_writes_exact_etx_once_to_real_pty() {
        let engine = super::TerminalEngine::init(super::EngineKind::ZetTerm).unwrap();
        let (session, probe) = PtyProbe::spawn();
        let mut app = busy_app_with_pty(engine, session);

        send_busy_ctrl_c(&mut app);

        let mut session = app.tabs[0].session.take().unwrap();
        let captured = probe.finish(&mut session);
        assert_eq!(
            captured,
            vec![0x03],
            "legacy Ctrl+C must keep sending one exact ETX byte"
        );
    }

    #[test]
    fn busy_legacy_blocked_keys_write_no_bytes_to_real_pty() {
        use winit::keyboard::{Key, KeyCode, ModifiersState, PhysicalKey};

        let engine = super::TerminalEngine::init(super::EngineKind::ZetTerm).unwrap();
        let (session, probe) = PtyProbe::spawn();
        let mut app = busy_app_with_pty(engine, session);
        let control = ModifiersState::CONTROL;
        let control_shift = ModifiersState::CONTROL | ModifiersState::SHIFT;
        let control_alt = ModifiersState::CONTROL | ModifiersState::ALT;
        let control_super = ModifiersState::CONTROL | ModifiersState::SUPER;
        let key_c = PhysicalKey::Code(KeyCode::KeyC);
        let logical_c = || Key::Character("c".into());
        let logical_a = || Key::Character("a".into());

        app.handle_key_event(
            key_c,
            logical_c(),
            Some("c"),
            true,
            false,
            control_shift,
            None,
        );
        app.handle_key_event(
            key_c,
            logical_c(),
            Some("c"),
            true,
            false,
            control_alt,
            None,
        );
        app.handle_key_event(
            key_c,
            logical_c(),
            Some("c"),
            true,
            false,
            control_super,
            None,
        );
        app.handle_key_event(key_c, logical_c(), Some("c"), false, false, control, None);
        app.handle_key_event(key_c, logical_a(), Some("a"), true, false, control, None);
        app.handle_key_event(
            key_c,
            logical_c(),
            Some("c"),
            true,
            false,
            ModifiersState::empty(),
            None,
        );

        let mut session = app.tabs[0].session.take().unwrap();
        let captured = probe.finish(&mut session);
        assert!(
            captured.is_empty(),
            "legacy busy blocked keys must write no PTY bytes: {captured:?}"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn busy_ghostty_kitty_ctrl_c_writes_observed_encoding_unchanged_to_real_pty() {
        use winit::keyboard::{Key, KeyCode, ModifiersState, PhysicalKey};

        let mut observed_engine = ghostty_kitty_engine();
        let observed = super::encode_pty_key(
            &mut observed_engine,
            &PhysicalKey::Code(KeyCode::KeyC),
            &Key::Character("c".into()),
            Some("c"),
            true,
            false,
            &ModifiersState::CONTROL,
        )
        .expect("pinned Kitty-mode Ctrl+C must produce an encoding");
        assert!(
            !observed.is_empty(),
            "pinned Kitty-mode Ctrl+C encoding must not be empty"
        );
        assert_ne!(
            observed,
            vec![0x03],
            "this test requires the pinned non-ETX Kitty encoding: {observed:?}"
        );

        let (session, probe) = PtyProbe::spawn();
        let mut app = busy_app_with_pty(ghostty_kitty_engine(), session);
        send_busy_ctrl_c(&mut app);

        let mut session = app.tabs[0].session.take().unwrap();
        let captured = probe.finish(&mut session);
        assert_eq!(
            captured, observed,
            "busy Ctrl+C must write the authority encoder bytes unchanged exactly once"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn busy_ghostty_default_mode_ctrl_c_keeps_etx_to_real_pty() {
        let engine = super::TerminalEngine::init(super::EngineKind::Ghostty).unwrap();
        let (session, probe) = PtyProbe::spawn();
        let mut app = busy_app_with_pty(engine, session);

        send_busy_ctrl_c(&mut app);

        let mut session = app.tabs[0].session.take().unwrap();
        let captured = probe.finish(&mut session);
        assert_eq!(captured, vec![0x03]);
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn busy_ghostty_blocked_and_mismatched_keys_write_no_bytes_to_real_pty() {
        use winit::keyboard::{Key, KeyCode, ModifiersState, NativeKeyCode, PhysicalKey};

        let (session, probe) = PtyProbe::spawn();
        let mut app = busy_app_with_pty(ghostty_kitty_engine(), session);
        let control = ModifiersState::CONTROL;
        let control_shift = ModifiersState::CONTROL | ModifiersState::SHIFT;
        let control_alt = ModifiersState::CONTROL | ModifiersState::ALT;
        let control_super = ModifiersState::CONTROL | ModifiersState::SUPER;
        let key_c = PhysicalKey::Code(KeyCode::KeyC);
        let key_a = PhysicalKey::Code(KeyCode::KeyA);
        let logical_c = || Key::Character("c".into());
        let logical_a = || Key::Character("a".into());

        // Ctrl+Shift+C is a local shortcut, never shell input; observer-backed
        // copy is never used in Ghostty mode and drops the stale selection.
        app.tabs[0].selection = Some(zet_gpu::selection::Selection::new((0, 0), (0, 0)));
        app.handle_key_event(
            key_c,
            logical_c(),
            Some("c"),
            true,
            false,
            control_shift,
            None,
        );
        assert!(app.tabs[0].selection.is_none());

        // Shift/Alt/Super variants and release never authorize or write.
        app.handle_key_event(
            key_c,
            logical_c(),
            Some("c"),
            true,
            false,
            control_alt,
            None,
        );
        app.handle_key_event(
            key_c,
            logical_c(),
            Some("c"),
            true,
            false,
            control_super,
            None,
        );
        app.handle_key_event(key_c, logical_c(), Some("c"), false, false, control, None);

        // Other keys, mismatched physical/logical identities, and an
        // unidentified physical key never authorize (no inference).
        app.handle_key_event(key_a, logical_a(), Some("a"), true, false, control, None);
        app.handle_key_event(
            key_c,
            logical_c(),
            Some("c"),
            true,
            false,
            ModifiersState::empty(),
            None,
        );
        app.handle_key_event(key_a, logical_c(), Some("c"), true, false, control, None);
        app.handle_key_event(key_c, logical_a(), Some("a"), true, false, control, None);
        app.handle_key_event(
            PhysicalKey::Unidentified(NativeKeyCode::Unidentified),
            logical_c(),
            Some("c"),
            true,
            false,
            control,
            None,
        );

        // Kitty-mode NoOutput cases: no text and C0 text filtered by valid_key_text.
        app.handle_key_event(key_c, logical_c(), None, true, false, control, None);
        app.handle_key_event(key_c, logical_c(), Some("\x03"), true, false, control, None);

        let mut session = app.tabs[0].session.take().unwrap();
        let captured = probe.finish(&mut session);
        assert!(
            captured.is_empty(),
            "blocked/mismatched/NoOutput busy keys must write no PTY bytes: {captured:?}"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn busy_ghostty_encoding_error_writes_no_bytes_and_no_synthesized_etx() {
        let (session, probe) = PtyProbe::spawn();
        let mut app = busy_app_with_pty(ghostty_kitty_engine(), session);
        match &mut app.tabs[0].engine {
            super::TerminalEngine::Ghostty(ghostty) => ghostty.fail_next_key_after_new(),
            _ => panic!("expected Ghostty engine"),
        }

        send_busy_ctrl_c(&mut app);

        let mut session = app.tabs[0].session.take().unwrap();
        let captured = probe.finish(&mut session);
        assert!(
            captured.is_empty(),
            "encoder failure must fail closed with no fallback ETX: {captured:?}"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn busy_ghostty_missing_session_fails_closed_without_panic() {
        let mut app = make_test_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
        );
        let mut tab = make_test_tab();
        tab.engine = ghostty_kitty_engine();
        tab.agent_busy = true;
        app.tabs = vec![tab];

        send_busy_ctrl_c(&mut app);
        assert!(app.tabs[0].session.is_none());
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn busy_ghostty_mission_input_and_panel_focus_keep_ownership() {
        use winit::keyboard::{Key, KeyCode, ModifiersState, PhysicalKey};

        // Mission editor owns the keyboard: Ctrl+C cancels input, never PTY.
        let (session, probe) = PtyProbe::spawn();
        let mut app = busy_app_with_pty(ghostty_kitty_engine(), session);
        app.mission.input = Some("draft".to_string());
        send_busy_ctrl_c(&mut app);
        assert!(app.mission.input.is_none());
        let mut session = app.tabs[0].session.take().unwrap();
        let captured = probe.finish(&mut session);
        assert!(
            captured.is_empty(),
            "mission editor Ctrl+C must not reach the PTY: {captured:?}"
        );

        // Panel focus owns ordinary keys; its Ctrl+C route back to the
        // terminal still reaches the busy emergency path.
        let mut observed_engine = ghostty_kitty_engine();
        let observed = super::encode_pty_key(
            &mut observed_engine,
            &PhysicalKey::Code(KeyCode::KeyC),
            &Key::Character("c".into()),
            Some("c"),
            true,
            false,
            &ModifiersState::CONTROL,
        )
        .unwrap();

        let (session, probe) = PtyProbe::spawn();
        let mut app = busy_app_with_pty(ghostty_kitty_engine(), session);
        app.focus = super::Focus::Inspector;
        app.handle_key_event(
            PhysicalKey::Code(KeyCode::KeyA),
            Key::Character("a".into()),
            Some("a"),
            true,
            false,
            ModifiersState::empty(),
            None,
        );
        assert_eq!(app.focus, super::Focus::Inspector);
        send_busy_ctrl_c(&mut app);
        assert_eq!(app.focus, super::Focus::Terminal);
        let mut session = app.tabs[0].session.take().unwrap();
        let captured = probe.finish(&mut session);
        assert_eq!(captured, observed);
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn ghostty_key_path_writes_exact_bytes_to_real_pty_once_in_order() {
        use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};

        let mut app = make_test_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
        );
        let (session, probe) = PtyProbe::spawn();
        let mut tab = make_test_tab();
        tab.session = Some(session);
        tab.engine = super::TerminalEngine::init(super::EngineKind::Ghostty).unwrap();
        app.tabs = vec![tab];
        app.active = 0;

        let mods = ModifiersState::empty();
        // F13 must produce Ghostty's CSI 25~ (legacy translate would drop it);
        // KeyA then produces 'a'. Logical keys deliberately disagree with the
        // physical keys to prove physical identity is the authority.
        app.handle_key_event(
            PhysicalKey::Code(KeyCode::F13),
            Key::Character("a".into()),
            None,
            true,
            false,
            mods,
            None,
        );
        app.handle_key_event(
            PhysicalKey::Code(KeyCode::KeyA),
            Key::Named(NamedKey::F1),
            Some("a"),
            true,
            false,
            mods,
            None,
        );

        let mut session = app.tabs[0].session.take().unwrap();
        let captured = probe.finish(&mut session);
        assert_eq!(
            captured,
            b"\x1b[25~a".to_vec(),
            "complete PTY stream to EOF must be exactly one ordered write"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    fn s2b_ghostty_mouse_app(
        cols: usize,
        rows: usize,
        layout: crate::window::layout::Layout,
        cell_px: (u32, u32),
        session: Option<zet_pty::Session>,
        feed: &[u8],
    ) -> App {
        let mut app = make_test_app(cols, rows, layout);
        let mut tab = make_test_tab();
        tab.engine = super::TerminalEngine::init(super::EngineKind::Ghostty).unwrap();
        if !feed.is_empty() {
            tab.engine.feed(feed, &mut tab.term).unwrap();
        }
        tab.session = session;
        app.tabs = vec![tab];
        app.active = 0;
        app.test_cell_px = Some(cell_px);
        app
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2b_ghostty_mouse_writes_exact_bytes_once_and_keeps_local_shortcuts() {
        use winit::dpi::PhysicalPosition;
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let (session, probe) = PtyProbe::spawn();
        let mut app = s2b_ghostty_mouse_app(
            104,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            Some(session),
            b"\x1b[?1000h\x1b[?1006h",
        );
        app.focus = super::Focus::Inspector;
        // Cell (1, 2) in terminal space (0-indexed): click inside cell.
        let x = cw as f64 + 1.0;
        let y = 2.0 * ch as f64 + 1.0;
        app.handle_cursor_moved_event(PhysicalPosition::new(x, y));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        assert_eq!(app.focus, super::Focus::Terminal);
        assert!(
            app.tabs[0].selection.is_none(),
            "app-captured click must not start local selection"
        );
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        // Right-click is also app-owned while tracking is active (no local copy).
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Right);
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Right);
        app.handle_mouse_wheel_event(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
            0.0, 20.0,
        )));
        // Ctrl+Shift+C stays a ZET local shortcut and emits no PTY bytes.
        app.tabs[0].selection = Some(zet_gpu::selection::Selection::new((0, 0), (0, 0)));
        app.handle_key_event(
            winit::keyboard::PhysicalKey::Code(winit::keyboard::KeyCode::KeyC),
            winit::keyboard::Key::Character("c".into()),
            Some("c"),
            true,
            false,
            winit::keyboard::ModifiersState::CONTROL | winit::keyboard::ModifiersState::SHIFT,
            None,
        );

        let mut session = app.tabs[0].session.take().unwrap();
        let captured = probe.finish(&mut session);
        assert_eq!(
            captured,
            b"\x1b[<0;2;3M\x1b[<0;2;3m\x1b[<2;2;3M\x1b[<2;2;3m\x1b[<64;2;3M".to_vec(),
            "exact mouse bytes once each in order; local copy writes nothing"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2b_ghostty_disabled_out_of_viewport_and_error_write_nothing_without_observer_selection() {
        use winit::dpi::PhysicalPosition;
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let (session, probe) = PtyProbe::spawn();
        let mut app = s2b_ghostty_mouse_app(
            104,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            Some(session),
            b"",
        );
        let x = cw as f64 + 1.0;
        let y = ch as f64 + 1.0;
        app.handle_cursor_moved_event(PhysicalPosition::new(x, y));
        // Tracking disabled: button events stay local and write no PTY bytes;
        // a local press starts a native Ghostty gesture, never observer text.
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        assert!(
            app.tabs[0].selection.is_none(),
            "Ghostty mode must not start observer-backed selection"
        );
        assert!(
            app.tabs[0].selecting,
            "Ghostty local press owns a native selection gesture"
        );
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        assert!(
            app.tabs[0].selection.is_none(),
            "Ghostty mode must not retain observer-backed selection"
        );
        app.handle_mouse_wheel_event(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
            0.0, 20.0,
        )));
        let mut session = app.tabs[0].session.take().unwrap();
        let captured = probe.finish(&mut session);
        assert!(
            captured.is_empty(),
            "disabled Ghostty mouse modes must write no PTY bytes: {captured:?}"
        );

        // Tracking enabled but pointer in ZET rail (out of terminal viewport):
        // panel handling owns the click and no PTY bytes are emitted.
        let (session, probe) = PtyProbe::spawn();
        let mut app = s2b_ghostty_mouse_app(
            104,
            24,
            crate::window::layout::LayoutMode::Workspace.layout(),
            (1, 1),
            Some(session),
            b"\x1b[?1003h\x1b[?1006h",
        );
        app.handle_cursor_moved_event(PhysicalPosition::new(10.0, 10.0));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        assert_eq!(app.focus, super::Focus::Rail);
        assert!(app.tabs[0].selection.is_none());
        let mut session = app.tabs[0].session.take().unwrap();
        let captured = probe.finish(&mut session);
        assert!(
            captured.is_empty(),
            "out-of-viewport/rail click must not reach the PTY: {captured:?}"
        );

        // FFI encode error fails closed with no PTY bytes and no local selection.
        let (session, probe) = PtyProbe::spawn();
        let mut app = s2b_ghostty_mouse_app(
            104,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            Some(session),
            b"\x1b[?1003h\x1b[?1006h",
        );
        app.mouse_px = Some((x, y));
        if let super::TerminalEngine::Ghostty(ghostty) = &app.tabs[0].engine {
            ghostty.fail_next_mouse_encode();
        }
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        assert!(app.tabs[0].selection.is_none());
        let mut session = app.tabs[0].session.take().unwrap();
        let captured = probe.finish(&mut session);
        assert!(
            captured.is_empty(),
            "Ghostty mouse encode error must fail closed: {captured:?}"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2b_ghostty_window_mouse_uses_viewport_origin_last_cell_and_resize() {
        use winit::dpi::PhysicalPosition;
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let (session, probe) = PtyProbe::spawn();
        let mut app = s2b_ghostty_mouse_app(
            104,
            24,
            crate::window::layout::LayoutMode::Workspace.layout(),
            (cw, ch),
            Some(session),
            b"\x1b[?1000h\x1b[?1006h",
        );
        let vp = app.frame_layout().term;
        assert!(
            vp.x > 0 && vp.y > 0,
            "workspace terminal has nonzero origin"
        );
        let first_x = vp.x as f64 * cw as f64;
        let first_y = vp.y as f64 * ch as f64;
        let last_x = (vp.x + vp.cols - 1) as f64 * cw as f64 + (cw - 1) as f64;
        let last_y = (vp.y + vp.rows - 1) as f64 * ch as f64 + (ch - 1) as f64;
        app.handle_cursor_moved_event(PhysicalPosition::new(first_x, first_y));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        app.handle_cursor_moved_event(PhysicalPosition::new(last_x, last_y));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        // Above the terminal viewport (chrome bar) and left of it (rail):
        app.handle_cursor_moved_event(PhysicalPosition::new(first_x, first_y - 1.0));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        app.handle_cursor_moved_event(PhysicalPosition::new(first_x - 1.0, first_y + 1.0));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        // Resize geometry: update window cell dimensions to a smaller viewport.
        app.cols = 80;
        app.rows = 20;
        let resized = app.frame_layout().term;
        let resized_last_x = (resized.x + resized.cols - 1) as f64 * cw as f64 + (cw - 1) as f64;
        let resized_last_y = (resized.y + resized.rows - 1) as f64 * ch as f64 + (ch - 1) as f64;
        app.handle_cursor_moved_event(PhysicalPosition::new(resized_last_x, resized_last_y));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);

        let mut expected = Vec::new();
        expected.extend_from_slice(b"\x1b[<0;1;1M");
        expected.extend_from_slice(b"\x1b[<0;1;1m");
        expected.extend_from_slice(format!("\x1b[<0;{};{}M", vp.cols, vp.rows).as_bytes());
        expected.extend_from_slice(format!("\x1b[<0;{};{}m", vp.cols, vp.rows).as_bytes());
        expected
            .extend_from_slice(format!("\x1b[<0;{};{}M", resized.cols, resized.rows).as_bytes());
        expected
            .extend_from_slice(format!("\x1b[<0;{};{}m", resized.cols, resized.rows).as_bytes());
        let mut session = app.tabs[0].session.take().unwrap();
        let captured = probe.finish(&mut session);
        assert_eq!(
            captured, expected,
            "viewport origin/last cell/resize translation and out-of-viewport silence"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2b_ghostty_drag_and_motion_window_path_writes_exact_bytes() {
        use winit::dpi::PhysicalPosition;
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let (session, probe) = PtyProbe::spawn();
        let mut app = s2b_ghostty_mouse_app(
            104,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            Some(session),
            b"\x1b[?1003h\x1b[?1006h",
        );
        // First cell (0,0) direct position avoids an extra pre-press motion.
        app.mouse_px = Some((1.0, 1.0));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        // Drag into cell (2,1) reports motion with left button held.
        app.handle_cursor_moved_event(PhysicalPosition::new(
            2.0 * cw as f64 + 1.0,
            ch as f64 + 1.0,
        ));
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        let mut session = app.tabs[0].session.take().unwrap();
        let captured = probe.finish(&mut session);
        assert_eq!(
            captured,
            b"\x1b[<0;1;1M\x1b[<32;3;2M\x1b[<0;3;2m".to_vec(),
            "press, dragged motion and release each write exactly once"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2b_ghostty_mouse_overlay_suppresses_all_pointer_paths() {
        use winit::dpi::PhysicalPosition;
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let (session, probe) = PtyProbe::spawn();
        let mut app = s2b_ghostty_mouse_app(
            104,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            Some(session),
            b"\x1b[?1003h\x1b[?1006h",
        );
        app.mouse_px = Some((cw as f64 + 1.0, ch as f64 + 1.0));
        let before = app.mouse_px;
        app.mission.begin_input();
        app.handle_cursor_moved_event(PhysicalPosition::new(500.0, 500.0));
        assert_eq!(app.mouse_px, before, "overlay owns pointer movement");
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        app.handle_mouse_wheel_event(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
            0.0, 20.0,
        )));
        assert!(app.tabs[0].selection.is_none());

        let mut session = app.tabs[0].session.take().unwrap();
        let captured = probe.finish(&mut session);
        assert!(
            captured.is_empty(),
            "mission overlay must suppress background mouse PTY paths: {captured:?}"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    fn s2b_frame_rows(app: &App) -> Vec<String> {
        let Some(frame) = &app.tabs[0].ghostty_frame else {
            return Vec::new();
        };
        (0..frame.rows)
            .map(|y| {
                (0..frame.cols)
                    .map(|x| frame.cell(x, y).map(|cell| cell.ch).unwrap_or(' '))
                    .collect()
            })
            .collect()
    }

    #[cfg(feature = "ghostty-vt")]
    fn s2b_frame_has(app: &App, needle: &str) -> bool {
        s2b_frame_rows(app).iter().any(|row| row.contains(needle))
    }

    #[cfg(feature = "ghostty-vt")]
    fn s2b_frame_has_tab(app: &App, index: usize, needle: &str) -> bool {
        let Some(frame) = &app.tabs[index].ghostty_frame else {
            return false;
        };
        (0..frame.rows).any(|y| {
            (0..frame.cols)
                .map(|x| frame.cell(x, y).map(|cell| cell.ch).unwrap_or(' '))
                .collect::<String>()
                .contains(needle)
        })
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2b_ghostty_drag_and_release_outside_viewport_keep_capture_and_clear_button() {
        use winit::dpi::PhysicalPosition;
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let (session, probe) = PtyProbe::spawn();
        let mut app = s2b_ghostty_mouse_app(
            104,
            24,
            crate::window::layout::LayoutMode::Workspace.layout(),
            (cw, ch),
            Some(session),
            b"\x1b[?1003h\x1b[?1006h",
        );
        let vp = app.frame_layout().term;
        assert!(vp.x > 0 && vp.y > 0);
        let start_x = (vp.x + 1) as f64 * cw as f64 + 1.0;
        let start_y = (vp.y + 1) as f64 * ch as f64 + 1.0;
        app.mouse_px = Some((start_x, start_y));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        // Drag out past the right edge of the terminal viewport.
        let outside_x = (vp.x + vp.cols) as f64 * cw as f64 + cw as f64;
        app.handle_cursor_moved_event(PhysicalPosition::new(outside_x, start_y));
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        assert!(
            app.mouse_pressed.is_empty(),
            "release outside must clear app mouse capture"
        );
        assert!(app.tabs[0].selection.is_none());
        // Any-event motion after release must be buttonless, not stuck-left.
        let inside_x = (vp.x + 2) as f64 * cw as f64 + 1.0;
        let inside_y = (vp.y + 2) as f64 * ch as f64 + 1.0;
        app.handle_cursor_moved_event(PhysicalPosition::new(inside_x, inside_y));
        let mut session = app.tabs[0].session.take().unwrap();
        let captured = probe.finish(&mut session);
        let expected = format!(
            "\x1b[<0;2;2M\x1b[<32;{};2M\x1b[<0;{};2m\x1b[<35;3;3M",
            vp.cols, vp.cols
        );
        assert_eq!(
            captured,
            expected.into_bytes(),
            "press, out-of-viewport drag, out-of-viewport release, and buttonless follow-up motion"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2b_ghostty_wheel_alt_query_failure_fails_closed_without_observer_scroll() {
        use winit::dpi::PhysicalPosition;
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let (session, probe) = PtyProbe::spawn();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            Some(session),
            b"",
        );
        for i in 0..100 {
            app.tabs[0].term.feed(format!("line {i}\r\n").as_bytes());
        }
        let before = app.tabs[0].term.view_offset();
        assert!(app.tabs[0].term.scrollback_len() > before);
        app.mouse_px = Some((cw as f64 + 1.0, ch as f64 + 1.0));
        if let super::TerminalEngine::Ghostty(ghostty) = &app.tabs[0].engine {
            ghostty.fail_next_active_screen_query();
        }
        app.handle_mouse_wheel_event(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
            0.0, 20.0,
        )));
        assert_eq!(
            app.tabs[0].term.view_offset(),
            before,
            "unconfirmed alternate-screen query must fail closed, not scroll observer"
        );
        // The next query succeeds as primary and proves this fixture scrolls.
        app.handle_mouse_wheel_event(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
            0.0, 20.0,
        )));
        assert_eq!(
            app.tabs[0].term.view_offset(),
            before,
            "Ghostty wheel handling must never scroll the observer"
        );
        let mut session = app.tabs[0].session.take().unwrap();
        let captured = probe.finish(&mut session);
        assert!(
            captured.is_empty(),
            "wheel without tracking or alt arrows must not write PTY: {captured:?}"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    fn s2c_lines(n: usize) -> Vec<u8> {
        (0..n)
            .map(|i| format!("L{i:02}"))
            .collect::<Vec<_>>()
            .join("\r\n")
            .into_bytes()
    }

    #[cfg(feature = "ghostty-vt")]
    fn s2c_point_inside(app: &App, cw: u32, ch: u32) -> (f64, f64) {
        let vp = app.frame_layout().term;
        (
            (vp.x as f64 * cw as f64) + 1.0,
            (vp.y as f64 * ch as f64) + 1.0,
        )
    }

    #[cfg(feature = "ghostty-vt")]
    fn s2c_frame_top(app: &App) -> String {
        s2b_frame_rows(app)
            .first()
            .map(|row| row.trim_end().to_string())
            .unwrap_or_default()
    }

    #[cfg(feature = "ghostty-vt")]
    fn s2c_observer_snapshot(app: &App) -> (usize, Vec<String>) {
        let term = &app.tabs[0].term;
        let rows = (0..term.rows())
            .map(|y| term.visible_line_text(y))
            .collect();
        (term.view_offset(), rows)
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c_ghostty_primary_wheel_scrolls_authoritative_viewport_without_observer() {
        use winit::dpi::PhysicalPosition;
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            &s2c_lines(60),
        );
        // Deliberately diverge the passive observer's text and viewport.
        app.tabs[0].term.feed(b"\r\nOBSERVER_ONLY");
        app.tabs[0].term.scroll_view_up(7);
        app.pump_tab(0);
        let observer_before = s2c_observer_snapshot(&app);
        assert_eq!(s2c_frame_top(&app), "L36");
        assert!(s2b_frame_has(&app, "L59"));
        assert!(!s2b_frame_has(&app, "OBSERVER_ONLY"));

        let (x, y) = s2c_point_inside(&app, cw, ch);
        app.mouse_px = Some((x, y));

        // Positive winit y is wheel-up: three rows back into Ghostty history.
        app.handle_mouse_wheel_event(MouseScrollDelta::LineDelta(0.0, 1.0));
        assert_eq!(s2c_frame_top(&app), "L33");
        assert!(s2b_frame_has(&app, "L56"));
        assert!(!s2b_frame_has(&app, "L59"));
        assert_eq!(
            s2c_observer_snapshot(&app),
            observer_before,
            "observer viewport/text must remain untouched"
        );

        app.handle_mouse_wheel_event(MouseScrollDelta::LineDelta(0.0, -1.0));
        assert_eq!(s2c_frame_top(&app), "L36");
        assert!(s2b_frame_has(&app, "L59"));
        assert_eq!(s2c_observer_snapshot(&app), observer_before);

        app.handle_mouse_wheel_event(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
            0.0, 20.0,
        )));
        assert_eq!(s2c_frame_top(&app), "L35");
        app.handle_mouse_wheel_event(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
            0.0, -20.0,
        )));
        assert_eq!(s2c_frame_top(&app), "L36");
        assert_eq!(s2c_observer_snapshot(&app), observer_before);
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c_ghostty_primary_wheel_clamps_top_bottom_and_returns_to_live() {
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            &s2c_lines(60),
        );
        app.pump_tab(0);
        let (x, y) = s2c_point_inside(&app, cw, ch);
        app.mouse_px = Some((x, y));
        let observer_before = s2c_observer_snapshot(&app);

        app.handle_mouse_wheel_event(MouseScrollDelta::LineDelta(0.0, 1000.0));
        assert_eq!(s2c_frame_top(&app), "L00");
        assert!(s2b_frame_has(&app, "L23"));
        assert!(!s2b_frame_has(&app, "L24"));
        app.handle_mouse_wheel_event(MouseScrollDelta::LineDelta(0.0, 1000.0));
        assert_eq!(s2c_frame_top(&app), "L00");

        app.handle_mouse_wheel_event(MouseScrollDelta::LineDelta(0.0, -1000.0));
        assert_eq!(s2c_frame_top(&app), "L36");
        assert!(s2b_frame_has(&app, "L59"));
        app.handle_mouse_wheel_event(MouseScrollDelta::LineDelta(0.0, -1000.0));
        assert_eq!(s2c_frame_top(&app), "L36");

        // Back at live output, new PTY lines follow the active area.
        {
            let tab = &mut app.tabs[0];
            tab.engine.feed(b"\r\nL60", &mut tab.term).unwrap();
        }
        app.pump_tab(0);
        assert_eq!(s2c_frame_top(&app), "L37");
        assert!(s2b_frame_has(&app, "L60"));
        assert_eq!(
            app.tabs[0].term.view_offset(),
            observer_before.0,
            "PTY output must not move the observer viewport either"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c_ghostty_alt_screen_and_query_errors_fail_closed() {
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            &s2c_lines(60),
        );
        app.pump_tab(0);
        let (x, y) = s2c_point_inside(&app, cw, ch);
        app.mouse_px = Some((x, y));
        let frame_before = s2b_frame_rows(&app);
        let observer_before = s2c_observer_snapshot(&app);

        // Authoritative alternate-screen query failure: no state moves.
        if let super::TerminalEngine::Ghostty(ghostty) = &app.tabs[0].engine {
            ghostty.fail_next_active_screen_query();
        }
        app.handle_mouse_wheel_event(MouseScrollDelta::LineDelta(0.0, 1.0));
        assert_eq!(s2b_frame_rows(&app), frame_before);
        assert_eq!(s2c_observer_snapshot(&app), observer_before);

        // Authoritative tracking query failure: no state moves either.
        if let super::TerminalEngine::Ghostty(ghostty) = &app.tabs[0].engine {
            ghostty.fail_next_mouse_tracking_query();
        }
        app.handle_mouse_wheel_event(MouseScrollDelta::LineDelta(0.0, 1.0));
        assert_eq!(s2b_frame_rows(&app), frame_before);
        assert_eq!(s2c_observer_snapshot(&app), observer_before);

        // Confirmed alternate screen: no Ghostty history or observer scroll.
        {
            let tab = &mut app.tabs[0];
            tab.engine
                .feed(b"\x1b[?1049hALT_SCREEN\r\nALT_2", &mut tab.term)
                .unwrap();
        }
        app.pump_tab(0);
        assert!(app.tabs[0].was_alt);
        let alt_frame_before = s2b_frame_rows(&app);
        let alt_observer_before = s2c_observer_snapshot(&app);
        app.handle_mouse_wheel_event(MouseScrollDelta::LineDelta(0.0, 1.0));
        app.handle_mouse_wheel_event(MouseScrollDelta::LineDelta(0.0, -1.0));
        assert_eq!(s2b_frame_rows(&app), alt_frame_before);
        assert_eq!(s2c_observer_snapshot(&app), alt_observer_before);
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c_ghostty_wheel_invalid_geometry_and_outside_viewport_fail_closed() {
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            &s2c_lines(60),
        );
        app.pump_tab(0);
        let frame_before = s2b_frame_rows(&app);
        let observer_before = s2c_observer_snapshot(&app);
        app.mouse_px = Some((1.0, 1.0));

        app.test_cell_px = Some((0, 0));
        app.handle_mouse_wheel_event(MouseScrollDelta::LineDelta(0.0, 1.0));
        assert_eq!(s2b_frame_rows(&app), frame_before);
        assert_eq!(s2c_observer_snapshot(&app), observer_before);

        app.test_cell_px = Some((cw, ch));
        app.mouse_px = Some((f64::INFINITY, 1.0));
        app.handle_mouse_wheel_event(MouseScrollDelta::LineDelta(0.0, 1.0));
        app.mouse_px = Some((1_000_000.0, 1_000_000.0));
        app.handle_mouse_wheel_event(MouseScrollDelta::LineDelta(0.0, 1.0));
        assert_eq!(s2b_frame_rows(&app), frame_before);
        assert_eq!(s2c_observer_snapshot(&app), observer_before);
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c_ghostty_scroll_error_fails_closed_without_moving_or_observer_scroll() {
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            &s2c_lines(60),
        );
        app.pump_tab(0);
        let (x, y) = s2c_point_inside(&app, cw, ch);
        app.mouse_px = Some((x, y));
        let frame_before = s2b_frame_rows(&app);
        let observer_before = s2c_observer_snapshot(&app);
        if let super::TerminalEngine::Ghostty(ghostty) = &app.tabs[0].engine {
            ghostty.fail_next_scroll_viewport();
        }
        app.handle_mouse_wheel_event(MouseScrollDelta::LineDelta(0.0, 1.0));
        assert_eq!(
            s2b_frame_rows(&app),
            frame_before,
            "failed Ghostty scroll must not claim a new frame"
        );
        assert_eq!(s2c_observer_snapshot(&app), observer_before);
        // The next scroll succeeds and refreshes the authoritative frame.
        app.handle_mouse_wheel_event(MouseScrollDelta::LineDelta(0.0, 1.0));
        assert_eq!(s2c_frame_top(&app), "L33");
        assert_eq!(s2c_observer_snapshot(&app), observer_before);
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c2_ghostty_mouse_selection_is_native_and_never_uses_observer() {
        use winit::dpi::PhysicalPosition;
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            &s2c_lines(60),
        );
        app.pump_tab(0);
        let frame_before = s2b_frame_rows(&app);
        let observer_before = s2c_observer_snapshot(&app);
        let (x, y) = s2c_point_inside(&app, cw, ch);
        app.mouse_px = Some((x, y));

        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        assert!(
            app.tabs[0].selection.is_none(),
            "Ghostty native selection must not populate observer selection"
        );
        assert!(
            app.tabs[0].selecting,
            "local Ghostty press owns the native selection gesture"
        );
        app.handle_cursor_moved_event(PhysicalPosition::new(x + cw as f64, y));
        assert!(
            app.tabs[0].selection.is_none(),
            "Ghostty local drag must not populate observer selection"
        );
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        assert!(app.tabs[0].selection.is_none());
        assert!(!app.tabs[0].selecting);
        assert_eq!(s2b_frame_rows(&app), frame_before);
        assert_eq!(s2c_observer_snapshot(&app), observer_before);
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c_ghostty_copy_does_not_use_or_retain_observer_selection() {
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            &s2c_lines(60),
        );
        app.pump_tab(0);
        app.tabs[0].selection = Some(zet_gpu::selection::Selection::new((0, 0), (5, 0)));
        app.tabs[0].ghost.reset();
        let observer_before = s2c_observer_snapshot(&app);
        app.handle_key_parts(
            winit::keyboard::Key::Character("c".into()),
            None,
            true,
            winit::keyboard::ModifiersState::CONTROL | winit::keyboard::ModifiersState::SHIFT,
            None,
        );
        assert!(
            app.tabs[0].selection.is_none(),
            "Ghostty copy must not consume an observer selection"
        );
        assert!(
            app.tabs[0].ghost.visible().is_none(),
            "Ghostty copy must not attempt clipboard reporting from observer text"
        );
        assert_eq!(s2c_observer_snapshot(&app), observer_before);

        // Right-click copy path is equally unavailable and drops stale state.
        app.tabs[0].selection = Some(zet_gpu::selection::Selection::new((0, 0), (5, 0)));
        app.tabs[0].ghost.reset();
        let (x, y) = s2c_point_inside(&app, cw, ch);
        app.mouse_px = Some((x, y));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Right);
        assert!(app.tabs[0].selection.is_none());
        assert!(app.tabs[0].ghost.visible().is_none());
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c_ghostty_select_all_and_search_do_not_use_observer() {
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            &s2c_lines(60),
        );
        app.pump_tab(0);
        let frame_before = s2b_frame_rows(&app);
        let observer_before = s2c_observer_snapshot(&app);
        let ctrl_shift =
            winit::keyboard::ModifiersState::CONTROL | winit::keyboard::ModifiersState::SHIFT;
        app.handle_key_parts(
            winit::keyboard::Key::Character("a".into()),
            None,
            true,
            ctrl_shift,
            None,
        );
        assert!(
            app.tabs[0].selection.is_none(),
            "Ghostty select-all must not build an observer selection"
        );
        app.handle_key_parts(
            winit::keyboard::Key::Character("f".into()),
            None,
            true,
            ctrl_shift,
            None,
        );
        assert!(
            app.tabs[0].search.on,
            "S2C5 Ctrl+Shift+F enters Ghostty-native find"
        );
        assert!(app.tabs[0].ghost.visible().is_none());
        for ch in ["L", "0", "0"] {
            app.handle_key_parts(
                winit::keyboard::Key::Character(ch.into()),
                Some(ch),
                true,
                winit::keyboard::ModifiersState::empty(),
                None,
            );
        }
        assert_eq!(app.tabs[0].search.query, "L00");
        assert!(
            app.tabs[0].search.matches.is_empty(),
            "observer search matches are never populated in Ghostty mode"
        );
        assert!(app.tabs[0].search.ghostty.next_turn.is_some());
        assert_eq!(s2b_frame_rows(&app), frame_before);
        assert_eq!(
            s2c_observer_snapshot(&app),
            observer_before,
            "observer scrollback must not be searched or revealed"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c_ghostty_search_highlights_never_present_observer_matches() {
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            &s2c_lines(60),
        );
        app.pump_tab(0);
        // Even if stale observer-backed search state exists, Ghostty rendering
        // must not present those matches as Ghostty highlights.
        app.tabs[0].search.on = true;
        app.tabs[0].search.query = "L00".to_string();
        app.tabs[0].search.matches = app.tabs[0].term.search_matches("L00");
        assert!(!app.tabs[0].search.matches.is_empty());
        assert!(
            app.search_highlights().is_none(),
            "Ghostty mode must not present observer-backed search highlights"
        );

        let mut legacy = make_test_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
        );
        legacy.tabs[0].term.feed(&s2c_lines(60));
        legacy.tabs[0].search.on = true;
        legacy.tabs[0].search.query = "L00".to_string();
        legacy.tabs[0].search.matches = legacy.tabs[0].term.search_matches("L00");
        assert!(!legacy.tabs[0].search.matches.is_empty());
        assert!(
            legacy.search_highlights().is_some(),
            "zet-term search highlights remain available"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    fn s2c5_ffi_counts(app: &App) -> (usize, usize) {
        match &app.tabs[app.active].engine {
            super::TerminalEngine::Ghostty(ghostty) => ghostty.search_ffi_call_counts(),
            _ => panic!("fixture must be Ghostty"),
        }
    }

    #[cfg(feature = "ghostty-vt")]
    fn s2c5_ffi_counts_at(app: &App, index: usize) -> (usize, usize) {
        match &app.tabs[index].engine {
            super::TerminalEngine::Ghostty(ghostty) => ghostty.search_ffi_call_counts(),
            _ => panic!("fixture must be Ghostty"),
        }
    }

    #[cfg(feature = "ghostty-vt")]
    fn s2c5_select_calls(app: &App) -> usize {
        match &app.tabs[app.active].engine {
            super::TerminalEngine::Ghostty(ghostty) => ghostty.search_select_calls(),
            _ => panic!("fixture must be Ghostty"),
        }
    }

    #[cfg(feature = "ghostty-vt")]
    fn s2c5_ghostty_search_app(
        cols: usize,
        rows: usize,
        feed: &[u8],
    ) -> (App, std::sync::mpsc::Sender<(Vec<u8>, std::time::Instant)>) {
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let mut app = s2b_ghostty_mouse_app(
            cols,
            rows,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            feed,
        );
        let (tx, rx) = std::sync::mpsc::channel();
        app.tabs[0].rx = Some(rx);
        (app, tx)
    }

    #[cfg(feature = "ghostty-vt")]
    fn s2c5_enter_and_type(app: &mut App, query: &str) {
        let ctrl_shift =
            winit::keyboard::ModifiersState::CONTROL | winit::keyboard::ModifiersState::SHIFT;
        app.handle_key_parts(
            winit::keyboard::Key::Character("f".into()),
            None,
            true,
            ctrl_shift,
            None,
        );
        assert!(app.tabs[app.active].search.on);
        for ch in query.chars() {
            let text = ch.to_string();
            app.handle_key_parts(
                winit::keyboard::Key::Character(text.clone().into()),
                Some(&text),
                true,
                winit::keyboard::ModifiersState::empty(),
                None,
            );
        }
    }

    #[cfg(feature = "ghostty-vt")]
    fn s2c5_drive_search_to_complete(app: &mut App) {
        let active = app.active;
        for _ in 0..64 {
            if app.tabs[active]
                .search
                .ghostty
                .progress
                .is_some_and(|progress| {
                    !progress.stale && progress.status == crate::ghostty::SearchStatus::Complete
                })
            {
                return;
            }
            let deadline = app.tabs[active]
                .search
                .ghostty
                .next_turn
                .expect("incomplete search must schedule a continuation");
            let before = s2c5_ffi_counts_at(app, active);
            app.service_ghostty_search_at(deadline - std::time::Duration::from_millis(1));
            assert_eq!(
                s2c5_ffi_counts_at(app, active),
                before,
                "search turn must not run before its deadline"
            );
            app.service_ghostty_search_at(deadline);
            let after = s2c5_ffi_counts_at(app, active);
            let ops = (after.0 - before.0) + (after.1 - before.1);
            assert!(ops <= 2, "scheduled turn used {ops} feed/tick operations");
            if app.tabs[active]
                .search
                .ghostty
                .progress
                .is_some_and(|progress| {
                    !progress.stale && progress.status == crate::ghostty::SearchStatus::Complete
                })
            {
                return;
            }
            assert_eq!(
                app.tabs[active].search.ghostty.next_turn,
                Some(deadline + std::time::Duration::from_millis(16)),
                "incomplete search continuation is paced at 16 ms"
            );
        }
        panic!("search did not become fresh complete within bounded turns");
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c5_ghostty_fresh_query_selects_once_and_exposes_owned_viewport_overlay() {
        use zet_gpu::renderer::ViewportSearchSpan;
        let (mut app, tx) = s2c5_ghostty_search_app(80, 24, &s2c_lines(60));
        app.pump_tab(0);
        s2c5_enter_and_type(&mut app, "L59");
        assert_eq!(
            app.ghostty_search_status_text().as_deref(),
            Some("search: L59 (searching)")
        );
        assert!(app.tabs[0].search.ghostty.overlay.is_none());

        let mut saw_incomplete = false;
        for _ in 0..64 {
            let deadline = app.tabs[0]
                .search
                .ghostty
                .next_turn
                .expect("nonempty query schedules continuation");
            let before = s2c5_ffi_counts(&app);
            app.service_ghostty_search_at(deadline - std::time::Duration::from_millis(1));
            assert_eq!(
                s2c5_ffi_counts(&app),
                before,
                "turn must wait for the 16 ms deadline"
            );
            app.service_ghostty_search_at(deadline);
            let after = s2c5_ffi_counts(&app);
            let ops = (after.0 - before.0) + (after.1 - before.1);
            assert!(ops <= 2, "scheduled turn used {ops} feed/tick operations");
            let complete = app.tabs[0].search.ghostty.progress.is_some_and(|progress| {
                !progress.stale && progress.status == crate::ghostty::SearchStatus::Complete
            });
            if complete {
                break;
            }
            saw_incomplete = true;
            assert_eq!(
                app.ghostty_search_status_text().as_deref(),
                Some("search: L59 (searching)"),
                "incomplete progress must not claim no-match"
            );
            assert!(app.tabs[0].search.ghostty.overlay.is_none());
            assert_eq!(
                app.tabs[0].search.ghostty.next_turn,
                Some(deadline + std::time::Duration::from_millis(16)),
                "continuation is paced at 16 ms"
            );
        }
        assert!(saw_incomplete);
        let progress = app.tabs[0].search.ghostty.progress.expect("fresh progress");
        assert_eq!(progress.status, crate::ghostty::SearchStatus::Complete);
        assert_eq!(progress.total_matches, 1);
        assert_eq!(progress.selected_index, Some(0));
        assert!(!progress.stale);
        assert_eq!(s2c5_select_calls(&app), 1, "first result selected once");
        assert_eq!(
            app.ghostty_search_status_text().as_deref(),
            Some("search: L59 (1/1)")
        );
        assert!(
            app.tabs[0].search.ghostty.next_turn.is_none(),
            "complete search must cancel the scheduler"
        );
        let expected = ViewportSearchSpan {
            row: 23,
            start_col: 0,
            end_col: 2,
        };
        let overlay = app.tabs[0]
            .search
            .ghostty
            .overlay
            .as_ref()
            .expect("fresh owned overlay");
        assert_eq!(overlay.matches, vec![expected]);
        assert_eq!(overlay.selected, vec![expected]);
        assert_eq!(app.tabs[0].search.ghostty.overlay_dims, Some((80, 24)));

        // Complete searches do not spin.
        let settled_counts = s2c5_ffi_counts(&app);
        app.service_ghostty_search_at(
            std::time::Instant::now() + std::time::Duration::from_secs(1),
        );
        assert_eq!(s2c5_ffi_counts(&app), settled_counts);

        // New terminal output invalidates the overlay and refreshes without
        // re-running the automatic first-result selection.
        tx.send((b"\r\nL59 extra".to_vec(), std::time::Instant::now()))
            .unwrap();
        app.pump_tab(0);
        assert!(app.tabs[0].search.ghostty.overlay.is_none());
        assert!(app.tabs[0].search.ghostty.progress.is_none());
        assert_eq!(
            app.ghostty_search_status_text().as_deref(),
            Some("search: L59 (searching)")
        );
        assert!(app.tabs[0].search.ghostty.next_turn.is_some());
        s2c5_drive_search_to_complete(&mut app);
        assert_eq!(
            s2c5_select_calls(&app),
            1,
            "later feeds must not repeat the automatic first selection"
        );
        let progress = app.tabs[0]
            .search
            .ghostty
            .progress
            .expect("refreshed progress");
        assert_eq!(progress.total_matches, 2);
        let idx = progress.selected_index.expect("selection survives refresh");
        assert_eq!(
            app.ghostty_search_status_text(),
            Some(format!("search: L59 ({}/2)", idx + 1))
        );
        let overlay = app.tabs[0]
            .search
            .ghostty
            .overlay
            .as_ref()
            .expect("refreshed overlay");
        assert!(
            overlay.matches.len() >= 2,
            "both visible matches must be presented"
        );
        assert!(app.tabs[0].search.ghostty.next_turn.is_none());
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c5_ghostty_status_distinguishes_no_match_from_incomplete_and_stale_zero() {
        let (mut app, tx) = s2c5_ghostty_search_app(80, 24, &s2c_lines(60));
        app.pump_tab(0);
        s2c5_enter_and_type(&mut app, "absent");
        assert_eq!(
            app.ghostty_search_status_text().as_deref(),
            Some("search: absent (searching)")
        );
        s2c5_drive_search_to_complete(&mut app);
        let progress = app.tabs[0].search.ghostty.progress.expect("fresh progress");
        assert_eq!(progress.status, crate::ghostty::SearchStatus::Complete);
        assert_eq!(progress.total_matches, 0);
        assert_eq!(
            app.ghostty_search_status_text().as_deref(),
            Some("search: absent (no match)"),
            "no-match is shown only for fresh complete zero"
        );
        let overlay = app.tabs[0]
            .search
            .ghostty
            .overlay
            .as_ref()
            .expect("fresh empty overlay");
        assert!(overlay.matches.is_empty() && overlay.selected.is_empty());

        // A stale or incomplete zero count reports searching, never no-match.
        app.tabs[0].search.ghostty.progress = Some(crate::ghostty::SearchProgress {
            status: crate::ghostty::SearchStatus::Running,
            total_matches: 0,
            selected_index: None,
            stale: false,
        });
        assert_eq!(
            app.ghostty_search_status_text().as_deref(),
            Some("search: absent (searching)")
        );
        app.tabs[0].search.ghostty.progress = Some(crate::ghostty::SearchProgress {
            status: crate::ghostty::SearchStatus::Complete,
            total_matches: 0,
            selected_index: None,
            stale: true,
        });
        assert_eq!(
            app.ghostty_search_status_text().as_deref(),
            Some("search: absent (searching)")
        );

        // Terminal output makes a previously fresh zero stale -> searching.
        app.tabs[0].search.ghostty.progress = Some(progress);
        tx.send((b"\r\nnew output".to_vec(), std::time::Instant::now()))
            .unwrap();
        app.pump_tab(0);
        assert_eq!(
            app.ghostty_search_status_text().as_deref(),
            Some("search: absent (searching)")
        );
        s2c5_drive_search_to_complete(&mut app);
        assert_eq!(
            app.ghostty_search_status_text().as_deref(),
            Some("search: absent (no match)")
        );

        // Empty find query has its own prompt, never no-match.
        app.ghostty_search_exit();
        s2c5_enter_and_type(&mut app, "");
        assert_eq!(
            app.ghostty_search_status_text().as_deref(),
            Some("search: (type to find)")
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c5_ghostty_empty_query_setter_failure_is_visible() {
        let (mut app, _tx) = s2c5_ghostty_search_app(80, 24, b"alpha");
        s2c5_with_ghostty(&mut app, |ghostty| ghostty.fail_next_search_set());

        s2c5_enter_and_type(&mut app, "");

        assert_eq!(
            app.tabs[0].search.ghostty.notice,
            Some(super::GhosttySearchNotice::Failed)
        );
        assert_eq!(
            app.ghostty_search_status_text().as_deref(),
            Some("search: failed"),
            "the empty-query prompt must not mask a failed native setter"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c5_ghostty_oversized_proposal_is_visible_for_empty_query() {
        let (mut app, _tx) = s2c5_ghostty_search_app(80, 24, b"alpha");
        s2c5_enter_and_type(&mut app, "");
        let oversized = "a".repeat(crate::ghostty::MAX_SEARCH_NEEDLE_BYTES + 1);

        assert!(!app.ghostty_search_apply_query(oversized, std::time::Instant::now()));
        assert!(app.tabs[0].search.query.is_empty());
        assert_eq!(
            app.tabs[0].search.ghostty.notice,
            Some(super::GhosttySearchNotice::QueryTooLong)
        );
        assert_eq!(
            app.ghostty_search_status_text().as_deref(),
            Some("search: query too long"),
            "the empty-query prompt must not mask an oversized proposal"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c5_ghostty_navigation_directions_and_wrap() {
        let (mut app, _tx) =
            s2c5_ghostty_search_app(80, 24, b"alpha one\r\nalpha two\r\nalpha three");
        app.pump_tab(0);
        s2c5_enter_and_type(&mut app, "alpha");
        s2c5_drive_search_to_complete(&mut app);
        assert_eq!(
            app.tabs[0].search.ghostty.progress.unwrap().selected_index,
            Some(0)
        );
        assert_eq!(
            app.ghostty_search_status_text().as_deref(),
            Some("search: alpha (1/3)")
        );
        let press = |app: &mut App, shift: bool| {
            let mut mods = winit::keyboard::ModifiersState::empty();
            if shift {
                mods |= winit::keyboard::ModifiersState::SHIFT;
            }
            app.handle_key_parts(
                winit::keyboard::Key::Named(winit::keyboard::NamedKey::Enter),
                None,
                true,
                mods,
                None,
            );
        };
        for (shift, expected_index, expected_status) in [
            (false, 1, "search: alpha (2/3)"),
            (false, 2, "search: alpha (3/3)"),
            (false, 0, "search: alpha (1/3)"),
            (true, 2, "search: alpha (3/3)"),
            (true, 1, "search: alpha (2/3)"),
            (true, 0, "search: alpha (1/3)"),
        ] {
            press(&mut app, shift);
            let progress = app.tabs[0].search.ghostty.progress.unwrap();
            assert_eq!(
                progress.selected_index,
                Some(expected_index),
                "shift={shift}"
            );
            assert_eq!(
                app.ghostty_search_status_text().as_deref(),
                Some(expected_status),
                "shift={shift}"
            );
            let overlay = app.tabs[0]
                .search
                .ghostty
                .overlay
                .as_ref()
                .expect("navigation refreshes overlay");
            assert!(
                !overlay.selected.is_empty(),
                "selected match must remain highlighted after navigation"
            );
            assert_eq!(
                overlay.selected,
                vec![zet_gpu::renderer::ViewportSearchSpan {
                    row: 2 - expected_index as u16,
                    start_col: 0,
                    end_col: 4,
                }],
                "selected highlight must follow the navigated match (shift={shift})"
            );
            assert!(
                overlay.matches.len() >= overlay.selected.len(),
                "visible matches remain present"
            );
            assert!(overlay
                .matches
                .iter()
                .any(|span| overlay.selected.contains(span)));
        }
        assert!(app.tabs[0].search.ghostty.next_turn.is_none());
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c5_ghostty_navigation_refreshes_authoritative_frame_and_overlay() {
        use zet_gpu::renderer::ViewportSearchSpan;
        let content = (0..120)
            .map(|row| {
                if row == 0 || row == 119 {
                    format!("alpha {row}")
                } else {
                    format!("line {row}")
                }
            })
            .collect::<Vec<_>>()
            .join("\r\n")
            .into_bytes();
        let (mut app, _tx) = s2c5_ghostty_search_app(80, 24, &content);
        app.pump_tab(0);
        s2c5_enter_and_type(&mut app, "alpha");
        s2c5_drive_search_to_complete(&mut app);
        let progress = app.tabs[0].search.ghostty.progress.unwrap();
        assert_eq!(progress.total_matches, 2);
        assert_eq!(progress.selected_index, Some(0));
        assert!(s2b_frame_has(&app, "alpha 119"));
        assert!(!s2b_frame_has(&app, "alpha 0"));
        assert_eq!(
            app.ghostty_search_status_text().as_deref(),
            Some("search: alpha (1/2)")
        );

        // Enter selects the older off-screen match and refreshes frame+overlay.
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Enter),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(
            app.tabs[0].search.ghostty.progress.unwrap().selected_index,
            Some(1)
        );
        assert!(s2b_frame_has(&app, "alpha 0"));
        assert!(!s2b_frame_has(&app, "alpha 119"));
        assert_eq!(
            app.ghostty_search_status_text().as_deref(),
            Some("search: alpha (2/2)")
        );
        let top = ViewportSearchSpan {
            row: 0,
            start_col: 0,
            end_col: 4,
        };
        let overlay = app.tabs[0].search.ghostty.overlay.as_ref().unwrap();
        assert!(overlay.matches.contains(&top));
        assert_eq!(overlay.selected, vec![top]);

        // Enter again wraps to the newest match and refreshes back.
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Enter),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(
            app.tabs[0].search.ghostty.progress.unwrap().selected_index,
            Some(0)
        );
        assert!(s2b_frame_has(&app, "alpha 119"));
        assert_eq!(
            app.ghostty_search_status_text().as_deref(),
            Some("search: alpha (1/2)")
        );
        let bottom = ViewportSearchSpan {
            row: 23,
            start_col: 0,
            end_col: 4,
        };
        let overlay = app.tabs[0].search.ghostty.overlay.as_ref().unwrap();
        assert!(overlay.matches.contains(&bottom));
        assert_eq!(overlay.selected, vec![bottom]);
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c5_ghostty_find_navigation_and_exit_preserve_native_copy_selection() {
        use winit::dpi::PhysicalPosition;
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            b"hello world\r\nL50\r\nL51\r\nL52\r\nL53\r\nL59",
        );
        app.pump_tab(0);
        let vp = app.frame_layout().term;
        let x = |col: usize, frac: f64| -> f64 { (vp.x as f64 + col as f64 + frac) * cw as f64 };
        let y = (vp.y as f64 + 0.5) * ch as f64;
        let ctrl_shift =
            winit::keyboard::ModifiersState::CONTROL | winit::keyboard::ModifiersState::SHIFT;
        let copy = |app: &mut App| {
            app.handle_key_parts(
                winit::keyboard::Key::Character("c".into()),
                Some("c"),
                true,
                ctrl_shift,
                None,
            );
            super::test_clipboard()
        };

        // Establish the exact S2C2 native selection with a local drag.
        app.handle_cursor_moved_event(PhysicalPosition::new(x(0, 0.2), y));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        app.handle_cursor_moved_event(PhysicalPosition::new(x(4, 0.8), y));
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        super::reset_test_clipboard(Some("SENTINEL"));
        assert_eq!(copy(&mut app), Some("hello".to_string()));
        assert!(
            app.tabs[0]
                .ghostty_frame
                .as_ref()
                .unwrap()
                .cell(0, 0)
                .unwrap()
                .selected
        );

        super::reset_test_clipboard(Some("SENTINEL"));
        app.tabs[0].ghost.reset();
        s2c5_enter_and_type(&mut app, "L5");
        s2c5_drive_search_to_complete(&mut app);
        assert_eq!(super::test_clipboard(), Some("SENTINEL".to_string()));
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Enter),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(super::test_clipboard(), Some("SENTINEL".to_string()));
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Enter),
            None,
            true,
            winit::keyboard::ModifiersState::SHIFT,
            None,
        );
        assert_eq!(super::test_clipboard(), Some("SENTINEL".to_string()));
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Escape),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert!(!app.tabs[0].search.on);
        assert_eq!(super::test_clipboard(), Some("SENTINEL".to_string()));
        assert!(
            app.tabs[0].ghost.visible().is_none(),
            "find/navigation/exit must not use the ghost notice"
        );
        assert!(
            app.tabs[0]
                .ghostty_frame
                .as_ref()
                .unwrap()
                .cell(0, 0)
                .unwrap()
                .selected,
            "find/navigation/exit must not mutate the native selection styling"
        );
        assert_eq!(
            copy(&mut app),
            Some("hello".to_string()),
            "S2C2 native selection copy survives find/navigation/exit exactly"
        );
        assert!(app.tabs[0].selection.is_none());
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c5_ghostty_find_keys_never_write_to_the_pty() {
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let (session, probe) = PtyProbe::spawn();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            Some(session),
            b"alpha one\r\nalpha two\r\nalpha three",
        );
        app.pump_tab(0);
        s2c5_enter_and_type(&mut app, "alpha");
        s2c5_drive_search_to_complete(&mut app);
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Backspace),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Enter),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Enter),
            None,
            true,
            winit::keyboard::ModifiersState::SHIFT,
            None,
        );
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Escape),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        let mut session = app.tabs[0].session.take().unwrap();
        let captured = probe.finish(&mut session);
        assert!(
            captured.is_empty(),
            "find entry/typing/backspace/navigation/exit must never reach the PTY: {captured:?}"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    fn s2c5_with_ghostty(app: &mut App, f: impl FnOnce(&mut crate::ghostty::GhosttyTerminal)) {
        match &mut app.tabs[app.active].engine {
            super::TerminalEngine::Ghostty(ghostty) => f(ghostty),
            _ => panic!("fixture must be Ghostty"),
        }
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn ghostty_frame_background_tracks_osc11_and_clears_on_frame_error() {
        let (mut app, _tx) = s2c5_ghostty_search_app(80, 24, b"alpha");
        app.pump_tab(0);
        assert_eq!(
            app.tabs[0].ghostty_background,
            Some(zet_gpu::quad::Rgba::from_hex(0x080C14))
        );

        s2c5_with_ghostty(&mut app, |ghostty| {
            ghostty.feed(b"\x1b]11;rgb:11/22/33\x1b\\");
        });
        app.pump_tab(0);
        assert_eq!(
            app.tabs[0].ghostty_background,
            Some(zet_gpu::quad::Rgba::from_hex(0x112233))
        );

        s2c5_with_ghostty(&mut app, |ghostty| {
            ghostty.feed(b"\x1b]111\x1b\\");
        });
        app.pump_tab(0);
        assert_eq!(
            app.tabs[0].ghostty_background,
            Some(zet_gpu::quad::Rgba::from_hex(0x080C14))
        );

        s2c5_with_ghostty(&mut app, |ghostty| ghostty.fail_next_terminal_background());
        app.pump_tab(0);
        assert!(app.tabs[0].engine_error.is_some());
        assert!(app.tabs[0].ghostty_frame.is_none());
        assert!(app.tabs[0].ghostty_background.is_none());
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn ghostty_window_frame_carries_rich_clusters_and_wide_physical_cells() {
        let (mut app, _tx) = s2c5_ghostty_search_app(8, 3, "e\u{301}界".as_bytes());
        app.pump_tab(0);
        let frame = app.tabs[0]
            .ghostty_frame
            .as_ref()
            .expect("Ghostty rich frame");
        let combined = frame.cell(0, 0).unwrap();
        assert_eq!(
            combined.grapheme.codepoints().collect::<Vec<_>>(),
            vec!['e' as u32, 0x301]
        );
        assert_eq!(combined.wide, zet_gpu::renderer::GhosttyCellWide::Narrow);
        let lead = frame.cell(1, 0).unwrap();
        assert_eq!(lead.ch, '界');
        assert_eq!(lead.wide, zet_gpu::renderer::GhosttyCellWide::Wide);
        let tail = frame.cell(2, 0).unwrap();
        assert!(tail.grapheme.is_empty());
        assert_eq!(tail.wide, zet_gpu::renderer::GhosttyCellWide::SpacerTail);
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn ghostty_cursor_shape_tracks_snapshot_and_resets_to_block_on_error() {
        use zet_gpu::renderer::GhosttyCursorShape;

        let (mut app, _tx) = s2c5_ghostty_search_app(8, 3, b"alpha");
        app.pump_tab(0);
        assert_eq!(app.tabs[0].ghostty_cursor_shape, GhosttyCursorShape::Block);

        s2c5_with_ghostty(&mut app, |ghostty| ghostty.feed(b"\x1b[4 q"));
        app.pump_tab(0);
        assert_eq!(
            app.tabs[0].ghostty_cursor_shape,
            GhosttyCursorShape::Underline,
            "window sidecar must transport the DECSCUSR shape from the snapshot"
        );

        s2c5_with_ghostty(&mut app, |ghostty| ghostty.feed(b"\x1b[5 q"));
        app.refresh_active_ghostty_frame();
        assert_eq!(
            app.tabs[0].ghostty_cursor_shape,
            GhosttyCursorShape::Bar,
            "explicit frame refresh must update the shape sidecar too"
        );

        s2c5_with_ghostty(&mut app, |ghostty| ghostty.fail_next_terminal_background());
        app.pump_tab(0);
        assert!(app.tabs[0].engine_error.is_some());
        assert!(app.tabs[0].ghostty_frame.is_none());
        assert_eq!(
            app.tabs[0].ghostty_cursor_shape,
            GhosttyCursorShape::Block,
            "a failed snapshot must not leave a stale shape sidecar"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn ghostty_rich_grapheme_limit_failure_clears_window_state() {
        let (mut app, _tx) = s2c5_ghostty_search_app(80, 24, b"alpha");
        app.pump_tab(0);
        assert!(app.tabs[0].ghostty_frame.is_some());
        s2c5_with_ghostty(&mut app, |ghostty| {
            ghostty.fail_next_rich_grapheme_out_of_space();
        });
        app.pump_tab(0);
        let err = app.tabs[0].engine_error.as_ref().expect("grapheme failure");
        assert!(err.contains("graphemes_buf"), "{err}");
        assert!(err.contains("65 elements"), "{err}");
        assert!(app.tabs[0].ghostty_frame.is_none());
        assert!(app.tabs[0].ghostty_background.is_none());
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn ghostty_frame_resolved_color_errors_clear_window_state() {
        for (seam, expected_op) in [
            ("foreground", "ghostty_terminal_get(color_foreground)"),
            ("reverse mode", "ghostty_terminal_get(mode)"),
            (
                "row cell fg",
                "ghostty_render_state_row_cells_get(fg_color)",
            ),
            (
                "row cell bg",
                "ghostty_render_state_row_cells_get(bg_color)",
            ),
        ] {
            let (mut app, _tx) = s2c5_ghostty_search_app(80, 24, b"alpha");
            app.pump_tab(0);
            assert!(app.tabs[0].ghostty_frame.is_some(), "{seam}: initial frame");
            assert!(
                app.tabs[0].ghostty_background.is_some(),
                "{seam}: initial background"
            );
            assert!(app.engine_error.is_none(), "{seam}: initial error state");

            s2c5_with_ghostty(&mut app, |ghostty| match seam {
                "foreground" => ghostty.fail_next_terminal_foreground(),
                "reverse mode" => ghostty.fail_next_mode_query(),
                "row cell fg" => ghostty.fail_next_row_cell_fg_color(),
                "row cell bg" => ghostty.fail_next_row_cell_bg_color(),
                _ => unreachable!(),
            });
            app.pump_tab(0);

            let err = app.tabs[0]
                .engine_error
                .as_ref()
                .unwrap_or_else(|| panic!("{seam}: resolved color failure must fail closed"));
            assert!(err.contains(expected_op), "{seam}: {err}");
            assert!(
                app.tabs[0].ghostty_frame.is_none(),
                "{seam}: stale frame must be cleared"
            );
            assert!(
                app.tabs[0].ghostty_background.is_none(),
                "{seam}: stale background must be cleared"
            );
        }
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c5_ghostty_query_limit_is_utf8_bytes_and_rejects_before_ffi() {
        let (mut app, _tx) = s2c5_ghostty_search_app(80, 24, b"alpha");
        let ctrl_shift =
            winit::keyboard::ModifiersState::CONTROL | winit::keyboard::ModifiersState::SHIFT;
        app.handle_key_parts(
            winit::keyboard::Key::Character("f".into()),
            None,
            true,
            ctrl_shift,
            None,
        );
        let at_limit = "é".repeat(crate::ghostty::MAX_SEARCH_NEEDLE_BYTES / 2);
        assert_eq!(
            at_limit.len(),
            crate::ghostty::MAX_SEARCH_NEEDLE_BYTES,
            "UTF-8 multi-byte query is exactly at the byte limit"
        );
        app.handle_key_parts(
            winit::keyboard::Key::Character("é".into()),
            Some(&at_limit),
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.tabs[0].search.query, at_limit);
        assert_eq!(app.tabs[0].search.ghostty.notice, None);
        assert!(app.tabs[0].search.ghostty.next_turn.is_some());

        // One more ASCII byte exceeds the limit and must be rejected before
        // mutating the accepted query or touching the fallible FFI setter.
        s2c5_with_ghostty(&mut app, |ghostty| ghostty.fail_next_search_set());
        app.handle_key_parts(
            winit::keyboard::Key::Character("a".into()),
            Some("a"),
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(
            app.tabs[0].search.query, at_limit,
            "oversized edit must not be accepted"
        );
        assert_eq!(
            app.tabs[0].search.ghostty.notice,
            Some(super::GhosttySearchNotice::QueryTooLong)
        );
        assert!(app.tabs[0].search.ghostty.overlay.is_none());
        assert!(app.tabs[0].search.ghostty.progress.is_none());
        assert!(app.tabs[0].search.ghostty.next_turn.is_none());
        let status = app.ghostty_search_status_text().unwrap();
        assert_eq!(status, "search: query too long");
        assert!(status.len() < 64 && !status.contains('é'));

        // The untouched setter-failure seam proves no FFI call happened for
        // the oversized edit; the next valid edit consumes it and fails closed.
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Backspace),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.tabs[0].search.query.len(), at_limit.len() - 2);
        assert_eq!(
            app.tabs[0].search.ghostty.notice,
            Some(super::GhosttySearchNotice::Failed)
        );
        let status = app.ghostty_search_status_text().unwrap();
        assert_eq!(status, "search: failed");
        assert!(!status.contains('é'));
        assert!(app.tabs[0].search.ghostty.next_turn.is_none());
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c5_ghostty_adapter_failures_fail_closed_with_content_free_notice_and_cancel() {
        let ctrl_shift =
            winit::keyboard::ModifiersState::CONTROL | winit::keyboard::ModifiersState::SHIFT;
        let enter_find = |app: &mut App| {
            app.handle_key_parts(
                winit::keyboard::Key::Character("f".into()),
                None,
                true,
                ctrl_shift,
                None,
            );
        };
        let type_query = |app: &mut App, query: &str| {
            for ch in query.chars() {
                let text = ch.to_string();
                app.handle_key_parts(
                    winit::keyboard::Key::Character(text.clone().into()),
                    Some(&text),
                    true,
                    winit::keyboard::ModifiersState::empty(),
                    None,
                );
            }
        };
        let assert_failed_closed = |app: &App, secret: &str| {
            assert_eq!(
                app.tabs[0].search.ghostty.notice,
                Some(super::GhosttySearchNotice::Failed)
            );
            let status = app.ghostty_search_status_text().unwrap();
            assert_eq!(status, "search: failed");
            assert!(!status.contains(secret), "status leaked query: {status:?}");
            assert!(app.tabs[0].search.ghostty.overlay.is_none());
            assert!(app.tabs[0].search.ghostty.progress.is_none());
            assert!(app.tabs[0].search.ghostty.next_turn.is_none());
        };
        let no_spin = |app: &mut App| {
            let before = s2c5_ffi_counts(app);
            app.service_ghostty_search_at(
                std::time::Instant::now() + std::time::Duration::from_secs(1),
            );
            assert_eq!(s2c5_ffi_counts(app), before, "failed search must not spin");
        };

        // Setter failure: the changed query invalidates state and fails closed.
        let (mut app, _tx) = s2c5_ghostty_search_app(80, 24, b"alpha");
        enter_find(&mut app);
        type_query(&mut app, "alph");
        s2c5_with_ghostty(&mut app, |ghostty| ghostty.fail_next_search_set());
        type_query(&mut app, "a");
        assert_eq!(app.tabs[0].search.query, "alpha");
        assert_failed_closed(&app, "alpha");
        no_spin(&mut app);

        // Feed failure on the first scheduled turn.
        let (mut app, _tx) = s2c5_ghostty_search_app(80, 24, b"alpha\r\nalpha");
        enter_find(&mut app);
        type_query(&mut app, "alpha");
        let deadline = app.tabs[0].search.ghostty.next_turn.unwrap();
        s2c5_with_ghostty(&mut app, |ghostty| ghostty.fail_next_search_feed());
        app.service_ghostty_search_at(deadline);
        assert_failed_closed(&app, "alpha");
        no_spin(&mut app);

        // Tick failure after a successful feed.
        let (mut app, _tx) = s2c5_ghostty_search_app(80, 24, b"alpha\r\nalpha\r\nalpha");
        enter_find(&mut app);
        type_query(&mut app, "alpha");
        let deadline = app.tabs[0].search.ghostty.next_turn.unwrap();
        app.service_ghostty_search_at(deadline);
        let progress = app.tabs[0].search.ghostty.progress.unwrap();
        assert_ne!(progress.status, crate::ghostty::SearchStatus::Complete);
        let deadline = app.tabs[0].search.ghostty.next_turn.unwrap();
        s2c5_with_ghostty(&mut app, |ghostty| ghostty.fail_next_search_tick());
        app.service_ghostty_search_at(deadline);
        assert_failed_closed(&app, "alpha");
        no_spin(&mut app);

        // Auto-selection failure when the new query first becomes fresh.
        let (mut app, _tx) = s2c5_ghostty_search_app(80, 24, b"alpha\r\nalpha\r\nalpha");
        enter_find(&mut app);
        type_query(&mut app, "alpha");
        s2c5_with_ghostty(&mut app, |ghostty| ghostty.fail_next_search_select());
        for _ in 0..16 {
            if app.tabs[0].search.ghostty.notice.is_some() {
                break;
            }
            let deadline = app.tabs[0]
                .search
                .ghostty
                .next_turn
                .expect("pending search turn");
            app.service_ghostty_search_at(deadline);
        }
        assert_failed_closed(&app, "alpha");
        no_spin(&mut app);

        // Explicit navigation failure and scalar-get failure also fail closed.
        let (mut app, _tx) = s2c5_ghostty_search_app(80, 24, b"alpha\r\nalpha");
        enter_find(&mut app);
        type_query(&mut app, "alpha");
        s2c5_drive_search_to_complete(&mut app);
        s2c5_with_ghostty(&mut app, |ghostty| ghostty.fail_next_search_select());
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Enter),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_failed_closed(&app, "alpha");
        no_spin(&mut app);

        let (mut app, _tx) = s2c5_ghostty_search_app(80, 24, b"alpha\r\nalpha");
        enter_find(&mut app);
        type_query(&mut app, "alpha");
        s2c5_drive_search_to_complete(&mut app);
        s2c5_with_ghostty(&mut app, |ghostty| ghostty.fail_next_search_get());
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Enter),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_failed_closed(&app, "alpha");
        no_spin(&mut app);
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c5_ghostty_terminal_mutations_discard_and_refresh_overlay() {
        let (mut app, tx) = s2c5_ghostty_search_app(80, 24, &s2c_lines(60));
        app.pump_tab(0);
        s2c5_enter_and_type(&mut app, "L5");
        s2c5_drive_search_to_complete(&mut app);
        let primary_matches = app.tabs[0].search.ghostty.progress.unwrap().total_matches;
        assert!(primary_matches >= 2);
        assert!(app.tabs[0].search.ghostty.overlay.is_some());

        // Wheel scroll moves the authoritative viewport; observer untouched.
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let observer_before = s2c_observer_snapshot(&app);
        let (x, y) = s2c_point_inside(&app, cw, ch);
        app.mouse_px = Some((x, y));
        app.handle_mouse_wheel_event(MouseScrollDelta::LineDelta(0.0, 1.0));
        assert_eq!(s2c_frame_top(&app), "L33");
        assert_eq!(s2c_observer_snapshot(&app), observer_before);
        assert!(app.tabs[0].search.ghostty.overlay.is_none());
        assert!(app.tabs[0].search.ghostty.progress.is_none());
        assert_eq!(
            app.ghostty_search_status_text().as_deref(),
            Some("search: L5 (searching)")
        );
        assert!(app.tabs[0].search.ghostty.next_turn.is_some());
        s2c5_drive_search_to_complete(&mut app);
        let scrolled = app.tabs[0]
            .search
            .ghostty
            .overlay
            .as_ref()
            .expect("fresh overlay after scroll");
        assert!(!scrolled.matches.is_empty());
        assert!(scrolled.matches.iter().all(|span| span.row < 24));
        assert!(
            scrolled.selected.len() <= 1,
            "selected highlight is only present while the selected match is visible"
        );
        assert!(scrolled
            .selected
            .iter()
            .all(|span| scrolled.matches.contains(span)));

        // Return to live output before testing PTY mutation invalidation.
        app.mouse_px = Some((x, y));
        app.handle_mouse_wheel_event(MouseScrollDelta::LineDelta(0.0, -1.0));
        assert_eq!(s2c_frame_top(&app), "L36");
        assert!(app.tabs[0].search.ghostty.overlay.is_none());
        s2c5_drive_search_to_complete(&mut app);
        assert!(app.tabs[0].search.ghostty.overlay.is_some());

        // PTY output invalidates synchronously in pump and refreshes on schedule.
        tx.send((b"\r\nL57 extra".to_vec(), std::time::Instant::now()))
            .unwrap();
        app.pump_tab(0);
        assert!(s2b_frame_has(&app, "L57 extra"));
        assert!(app.tabs[0].search.ghostty.overlay.is_none());
        assert!(app.tabs[0].search.ghostty.progress.is_none());
        assert_eq!(
            app.ghostty_search_status_text().as_deref(),
            Some("search: L5 (searching)")
        );
        assert!(app.tabs[0].search.ghostty.next_turn.is_some());
        s2c5_drive_search_to_complete(&mut app);
        assert!(app.tabs[0].search.ghostty.overlay.is_some());

        // Layout resize invalidates old spans and refreshes to the new dimensions.
        app.toggle_rail();
        assert!(app.tabs[0].search.ghostty.overlay.is_none());
        assert!(app.tabs[0].search.ghostty.progress.is_none());
        assert!(app.tabs[0].search.ghostty.next_turn.is_some());
        app.pump_tab(0);
        let vp = app.frame_layout().term;
        let frame = app.tabs[0].ghostty_frame.as_ref().expect("resized frame");
        assert_eq!(
            (frame.cols, frame.rows),
            (vp.cols as usize, vp.rows as usize)
        );
        s2c5_drive_search_to_complete(&mut app);
        assert_eq!(
            app.tabs[0].search.ghostty.overlay_dims,
            Some((vp.cols as u16, vp.rows as u16))
        );
        assert!(app.tabs[0].search.ghostty.overlay.is_some());
        let before_alt_matches = app.tabs[0].search.ghostty.progress.unwrap().total_matches;

        // Alternate screen switch discards/refreshes scoped results and returns
        // to the retained primary results without combining screens.
        tx.send((
            b"\x1b[?1049hALT L5\r\nL5 alt".to_vec(),
            std::time::Instant::now(),
        ))
        .unwrap();
        app.pump_tab(0);
        assert!(app.tabs[0].was_alt);
        assert!(app.tabs[0].search.ghostty.overlay.is_none());
        assert!(app.tabs[0].search.ghostty.progress.is_none());
        assert!(app.tabs[0].search.ghostty.next_turn.is_some());
        s2c5_drive_search_to_complete(&mut app);
        assert_eq!(
            app.tabs[0].search.ghostty.progress.unwrap().total_matches,
            2
        );
        assert!(app.tabs[0].search.ghostty.overlay.is_some());
        tx.send((b"\x1b[?1049l".to_vec(), std::time::Instant::now()))
            .unwrap();
        app.pump_tab(0);
        assert!(!app.tabs[0].was_alt);
        assert!(app.tabs[0].search.ghostty.overlay.is_none());
        s2c5_drive_search_to_complete(&mut app);
        assert_eq!(
            app.tabs[0].search.ghostty.progress.unwrap().total_matches,
            before_alt_matches,
            "returning to primary restores retained primary results"
        );

        // A frame/layout dimension mismatch discards overlays.
        if let Some(frame) = app.tabs[0].ghostty_frame.as_mut() {
            frame.cols += 1;
        }
        assert!(!app.extract_ghostty_search_overlay(0).unwrap());
        assert!(app.tabs[0].search.ghostty.overlay.is_none());
    }

    #[cfg(feature = "ghostty-vt")]
    fn s2c5_ghostty_two_tabs_app(feed0: &[u8], feed1: &[u8]) -> (App, FeedSender, FeedSender) {
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            feed0,
        );
        let mut tab = make_test_tab();
        tab.engine = super::TerminalEngine::init(super::EngineKind::Ghostty).unwrap();
        if !feed1.is_empty() {
            tab.engine.feed(feed1, &mut tab.term).unwrap();
        }
        let (tx0, rx0) = std::sync::mpsc::channel();
        let (tx1, rx1) = std::sync::mpsc::channel();
        app.tabs[0].rx = Some(rx0);
        tab.rx = Some(rx1);
        app.tabs.push(tab);
        app.fit_all();
        app.pump_tab(0);
        app.pump_tab(1);
        (app, tx0, tx1)
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c5_ghostty_search_only_schedules_active_tab_and_cancels_on_background() {
        let (mut app, _tx0, tx1) = s2c5_ghostty_two_tabs_app(&s2c_lines(40), &s2c_lines(40));
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.active, 0);

        // Pending search on the active tab is cancelled when it goes background.
        s2c5_enter_and_type(&mut app, "L5");
        assert!(app.tabs[0].search.ghostty.next_turn.is_some());
        let tab0_before = s2c5_ffi_counts_at(&app, 0);
        app.cycle_tab(1);
        assert_eq!(app.active, 1);
        assert!(app.tabs[0].search.on, "find session stays per-tab");
        assert_eq!(app.tabs[0].search.query, "L5");
        assert!(app.tabs[0].search.ghostty.overlay.is_none());
        assert!(app.tabs[0].search.ghostty.progress.is_none());
        assert!(app.tabs[0].search.ghostty.next_turn.is_none());
        assert!(app.tabs[1].search.ghostty.next_turn.is_none());
        let tab1_before = s2c5_ffi_counts_at(&app, 1);
        app.service_ghostty_search_at(
            std::time::Instant::now() + std::time::Duration::from_secs(1),
        );
        assert_eq!(
            s2c5_ffi_counts_at(&app, 0),
            tab0_before,
            "background tab must not advance while inactive"
        );
        assert_eq!(s2c5_ffi_counts_at(&app, 1), tab1_before);

        // Search the second tab actively.
        s2c5_enter_and_type(&mut app, "L5");
        s2c5_drive_search_to_complete(&mut app);
        let tab1_done = s2c5_ffi_counts_at(&app, 1);
        assert!(app.tabs[1].search.ghostty.overlay.is_some());

        // Returning to tab 0 cancels tab 1 and refreshes tab 0 on activation.
        app.cycle_tab(1);
        assert_eq!(app.active, 0);
        assert!(app.tabs[1].search.ghostty.overlay.is_none());
        assert!(app.tabs[1].search.ghostty.progress.is_none());
        assert!(app.tabs[1].search.ghostty.next_turn.is_none());
        assert!(app.tabs[0].search.ghostty.overlay.is_none());
        assert!(app.tabs[0].search.ghostty.progress.is_none());
        assert!(app.tabs[0].search.ghostty.next_turn.is_some());
        s2c5_drive_search_to_complete(&mut app);
        assert!(app.tabs[0].search.ghostty.overlay.is_some());
        assert_eq!(
            s2c5_ffi_counts_at(&app, 1),
            tab1_done,
            "inactive tab 1 must not perform search work"
        );

        // Background PTY output invalidates but never schedules the inactive tab.
        tx1.send((b"\r\nL50 background".to_vec(), std::time::Instant::now()))
            .unwrap();
        app.pump_tab(1);
        assert!(app.tabs[1].search.on);
        assert!(app.tabs[1].search.ghostty.overlay.is_none());
        assert!(app.tabs[1].search.ghostty.progress.is_none());
        assert!(app.tabs[1].search.ghostty.next_turn.is_none());
        assert_eq!(
            s2c5_ffi_counts_at(&app, 1),
            tab1_done,
            "background output must not run search FFI off the active tab"
        );

        // Reactivating tab 1 refreshes against the mutated authoritative screen.
        let tab0_done = s2c5_ffi_counts_at(&app, 0);
        app.cycle_tab(1);
        assert_eq!(app.active, 1);
        assert!(app.tabs[0].search.ghostty.overlay.is_none());
        assert!(app.tabs[0].search.ghostty.next_turn.is_none());
        assert!(app.tabs[1].search.ghostty.overlay.is_none());
        assert!(app.tabs[1].search.ghostty.next_turn.is_some());
        s2c5_drive_search_to_complete(&mut app);
        assert!(app.tabs[1].search.ghostty.overlay.is_some());
        assert!(s2b_frame_has_tab(&app, 1, "L50 background"));
        assert_eq!(s2c5_ffi_counts_at(&app, 0), tab0_done);

        // Closing the active searched tab drops its state and activates/
        // refreshes the remaining tab; no stale schedule survives.
        app.finalize_tab_for_closure(1);
        app.remove_active_tab();
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.active, 0);
        assert!(app.tabs[0].search.on);
        assert!(app.tabs[0].search.ghostty.overlay.is_none());
        assert!(app.tabs[0].search.ghostty.progress.is_none());
        assert!(app.tabs[0].search.ghostty.next_turn.is_some());
        app.pump_tab(0);
        s2c5_drive_search_to_complete(&mut app);
        assert!(app.tabs[0].search.ghostty.overlay.is_some());
        assert!(app.tabs[0].search.ghostty.next_turn.is_none());
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c5_ghostty_search_cancel_on_empty_exit_and_never_spins() {
        let (mut app, _tx) = s2c5_ghostty_search_app(80, 24, &s2c_lines(60));
        app.pump_tab(0);
        s2c5_enter_and_type(&mut app, "L5");
        assert!(app.tabs[0].search.ghostty.next_turn.is_some());
        for _ in 0..2 {
            app.handle_key_parts(
                winit::keyboard::Key::Named(winit::keyboard::NamedKey::Backspace),
                None,
                true,
                winit::keyboard::ModifiersState::empty(),
                None,
            );
        }
        assert_eq!(app.tabs[0].search.query, "");
        assert!(app.tabs[0].search.ghostty.next_turn.is_none());
        assert!(app.tabs[0].search.ghostty.progress.is_none());
        assert!(app.tabs[0].search.ghostty.overlay.is_none());
        assert_eq!(
            app.ghostty_search_status_text().as_deref(),
            Some("search: (type to find)")
        );
        let before = s2c5_ffi_counts(&app);
        app.service_ghostty_search_at(
            std::time::Instant::now() + std::time::Duration::from_secs(1),
        );
        assert_eq!(s2c5_ffi_counts(&app), before);

        // A scheduled query exits cleanly and does not continue afterward.
        s2c5_enter_and_type(&mut app, "L5");
        assert!(app.tabs[0].search.ghostty.next_turn.is_some());
        let deadline = app.tabs[0].search.ghostty.next_turn.unwrap();
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Escape),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert!(!app.tabs[0].search.on);
        assert!(app.tabs[0].search.ghostty.next_turn.is_none());
        assert!(app.tabs[0].search.ghostty.progress.is_none());
        assert!(app.tabs[0].search.ghostty.overlay.is_none());
        assert!(app.tabs[0].search.ghostty.notice.is_none());
        assert_eq!(app.ghostty_search_status_text(), None);
        let before = s2c5_ffi_counts(&app);
        app.service_ghostty_search_at(deadline);
        app.service_ghostty_search_at(
            std::time::Instant::now() + std::time::Duration::from_secs(1),
        );
        assert_eq!(
            s2c5_ffi_counts(&app),
            before,
            "exited search must not perform any scheduled FFI work"
        );
        // Re-enter starts empty again with no stale query/search work.
        s2c5_enter_and_type(&mut app, "");
        assert_eq!(app.tabs[0].search.query, "");
        assert!(app.tabs[0].search.ghostty.next_turn.is_none());
        assert!(app.tabs[0].search.ghostty.overlay.is_none());
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c5_ghostty_render_snapshot_discards_mismatch_stale_and_error() {
        let (mut app, _tx) = s2c5_ghostty_search_app(80, 24, &s2c_lines(60));
        app.pump_tab(0);
        s2c5_enter_and_type(&mut app, "L5");
        s2c5_drive_search_to_complete(&mut app);
        let vp = app.frame_layout().term;
        let gpu_vp = zet_gpu::renderer::Viewport {
            x: vp.x,
            y: vp.y,
            cols: vp.cols,
            rows: vp.rows,
        };
        assert!(app.ghostty_search_deadline().is_none());
        let overlay = app
            .ghostty_search_render_overlay(gpu_vp)
            .expect("fresh matching overlay reaches the renderer");
        assert_eq!(Some(&overlay), app.tabs[0].search.ghostty.overlay.as_ref());

        // Viewport mismatch discards spans and schedules a paced refresh.
        let wrong = zet_gpu::renderer::Viewport {
            cols: gpu_vp.cols.saturating_add(1),
            ..gpu_vp
        };
        assert!(app.ghostty_search_render_overlay(wrong).is_none());
        assert!(app.tabs[0].search.ghostty.overlay.is_none());
        assert!(app.tabs[0].search.ghostty.progress.is_none());
        assert_eq!(
            app.ghostty_search_deadline(),
            app.tabs[0].search.ghostty.next_turn
        );
        assert!(app.ghostty_search_deadline().is_some());
        s2c5_drive_search_to_complete(&mut app);
        assert!(app.ghostty_search_render_overlay(gpu_vp).is_some());

        // Authoritative frame dimension mismatch also discards overlays.
        app.tabs[0].ghostty_frame.as_mut().unwrap().rows += 1;
        assert!(app.ghostty_search_render_overlay(gpu_vp).is_none());
        assert!(app.tabs[0].search.ghostty.overlay.is_none());
        assert!(app.tabs[0].search.ghostty.next_turn.is_some());
        app.pump_tab(0);
        s2c5_drive_search_to_complete(&mut app);
        assert!(app.ghostty_search_render_overlay(gpu_vp).is_some());

        // Stale progress never reaches the renderer.
        app.tabs[0].search.ghostty.progress.as_mut().unwrap().stale = true;
        assert!(app.ghostty_search_render_overlay(gpu_vp).is_none());
        assert!(app.tabs[0].search.ghostty.overlay.is_none());

        // Adapter/engine errors discard overlays and render a content-free notice.
        let (mut app, _tx) = s2c5_ghostty_search_app(80, 24, b"alpha\r\nalpha");
        app.pump_tab(0);
        s2c5_enter_and_type(&mut app, "alpha");
        let deadline = app.tabs[0].search.ghostty.next_turn.unwrap();
        s2c5_with_ghostty(&mut app, |ghostty| ghostty.fail_next_search_feed());
        app.service_ghostty_search_at(deadline);
        let vp = app.frame_layout().term;
        let gpu_vp = zet_gpu::renderer::Viewport {
            x: vp.x,
            y: vp.y,
            cols: vp.cols,
            rows: vp.rows,
        };
        assert!(app.ghostty_search_render_overlay(gpu_vp).is_none());
        assert_eq!(
            app.ghostty_search_status_text().as_deref(),
            Some("search: failed")
        );
        app.engine_error = Some("engine failed".to_string());
        assert!(app.ghostty_search_render_overlay(gpu_vp).is_none());
        assert!(app.tabs[0].search.ghostty.overlay.is_none());
        assert!(app.ghostty_search_deadline().is_none());
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c5_ghostty_status_text_is_bounded_and_independent_of_observer_cursor() {
        let (mut app, _tx) = s2c5_ghostty_search_app(80, 24, &s2c_lines(60));
        app.pump_tab(0);
        let observer_before = s2c_observer_snapshot(&app);
        let ctrl_shift =
            winit::keyboard::ModifiersState::CONTROL | winit::keyboard::ModifiersState::SHIFT;
        app.handle_key_parts(
            winit::keyboard::Key::Character("f".into()),
            None,
            true,
            ctrl_shift,
            None,
        );
        let long = "x".repeat(100);
        app.handle_key_parts(
            winit::keyboard::Key::Character("x".into()),
            Some(&long),
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        let status = app.ghostty_search_status_text().unwrap();
        assert_eq!(status, format!("search: {}... (searching)", "x".repeat(48)));
        assert!(status.len() < 80, "status strip preview is bounded");
        assert!(!status.contains(&long));
        assert_eq!(s2c_observer_snapshot(&app), observer_before);
        assert!(app.tabs[0].ghost.visible().is_none());
        assert_eq!(
            app.ghostty_search_deadline(),
            app.tabs[0].search.ghostty.next_turn
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c5_ghostty_find_entry_and_query_edit_keep_observer_and_ghost_isolated() {
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            &s2c_lines(60),
        );
        app.pump_tab(0);
        app.tabs[0].term.feed(b"\r\nOBSERVER_ONLY");
        app.tabs[0].ghost.reset();
        let frame_before = s2b_frame_rows(&app);
        let observer_before = s2c_observer_snapshot(&app);
        let ctrl_shift =
            winit::keyboard::ModifiersState::CONTROL | winit::keyboard::ModifiersState::SHIFT;
        app.handle_key_parts(
            winit::keyboard::Key::Character("f".into()),
            None,
            true,
            ctrl_shift,
            None,
        );
        assert!(app.tabs[0].search.on, "Ctrl+Shift+F enters Ghostty find");
        assert_eq!(app.tabs[0].search.query, "");
        assert!(app.tabs[0].search.matches.is_empty());
        assert!(
            app.tabs[0].ghost.visible().is_none(),
            "find status must never use the ghost notice"
        );
        for ch in ["L", "5", "9"] {
            app.handle_key_parts(
                winit::keyboard::Key::Character(ch.into()),
                Some(ch),
                true,
                winit::keyboard::ModifiersState::empty(),
                None,
            );
        }
        assert_eq!(app.tabs[0].search.query, "L59");
        assert!(
            app.tabs[0].search.matches.is_empty(),
            "observer search matches are never populated in Ghostty mode"
        );
        assert_eq!(
            s2c_observer_snapshot(&app),
            observer_before,
            "find editing must not touch the passive observer"
        );
        assert_eq!(s2b_frame_rows(&app), frame_before);
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Backspace),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert_eq!(app.tabs[0].search.query, "L5");
        app.handle_key_parts(
            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Escape),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert!(!app.tabs[0].search.on);
        assert!(app.tabs[0].search.matches.is_empty());
        assert!(app.tabs[0].ghost.visible().is_none());
        assert_eq!(s2c_observer_snapshot(&app), observer_before);
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c2_ghostty_local_drag_forward_and_reverse_copy_same_selection() {
        use winit::dpi::PhysicalPosition;
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            b"hello world\r\nsecond line",
        );
        let vp = app.frame_layout().term;
        let x = |col: usize, frac: f64| -> f64 { (vp.x as f64 + col as f64 + frac) * cw as f64 };
        let y = (vp.y as f64 + 0.5) * ch as f64;
        let ctrl_shift =
            winit::keyboard::ModifiersState::CONTROL | winit::keyboard::ModifiersState::SHIFT;
        let copy = |app: &mut App| {
            super::reset_test_clipboard(None);
            app.handle_key_parts(
                winit::keyboard::Key::Character("c".into()),
                Some("c"),
                true,
                ctrl_shift,
                None,
            );
            super::test_clipboard()
        };

        // Forward drag: cell 0 (click left of midpoint) to cell 4 (right).
        app.handle_cursor_moved_event(PhysicalPosition::new(x(0, 0.2), y));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        app.handle_cursor_moved_event(PhysicalPosition::new(x(4, 0.8), y));
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        assert_eq!(
            copy(&mut app),
            Some("hello".to_string()),
            "forward Ghostty drag must select and copy exact formatter text"
        );

        // Reverse drag: cell 4 (click right of midpoint) to cell 0 (left).
        app.handle_cursor_moved_event(PhysicalPosition::new(x(4, 0.8), y));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        app.handle_cursor_moved_event(PhysicalPosition::new(x(0, 0.2), y));
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        assert_eq!(
            copy(&mut app),
            Some("hello".to_string()),
            "reverse Ghostty drag must select the same text as forward"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c2_ghostty_click_without_drag_clears_selection_without_copy() {
        use winit::dpi::PhysicalPosition;
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let (session, probe) = PtyProbe::spawn();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            Some(session),
            b"hello world\r\nsecond line",
        );
        let vp = app.frame_layout().term;
        let x = |col: usize, frac: f64| -> f64 { (vp.x as f64 + col as f64 + frac) * cw as f64 };
        let y = (vp.y as f64 + 0.5) * ch as f64;
        super::reset_test_clipboard(Some("SENTINEL"));
        app.handle_cursor_moved_event(PhysicalPosition::new(x(0, 0.2), y));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        app.handle_cursor_moved_event(PhysicalPosition::new(x(4, 0.8), y));
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        assert_eq!(
            super::test_clipboard(),
            Some("hello".to_string()),
            "the setup drag must copy its exact selection"
        );
        assert!(super::test_clipboard_owner_active());

        let frame = app.tabs[0].ghostty_frame.as_ref().expect("Ghostty frame");
        assert!(
            (0..5).all(|col| frame.cell(col, 0).is_some_and(|cell| cell.selected)),
            "drag should select exactly the requested visible cells"
        );
        assert!(!frame.cell(5, 0).is_some_and(|cell| cell.selected));

        super::reset_test_clipboard(Some("SENTINEL"));
        app.handle_cursor_moved_event(PhysicalPosition::new(x(10, 0.5), y));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        assert_eq!(
            super::test_clipboard(),
            Some("SENTINEL".to_string()),
            "click without drag must not copy or alter clipboard"
        );
        let frame = app.tabs[0].ghostty_frame.as_ref().expect("Ghostty frame");
        assert!(
            (0..frame.rows).all(|row| {
                (0..frame.cols).all(|col| !frame.cell(col, row).is_some_and(|cell| cell.selected))
            }),
            "click without drag must clear all native selection cells"
        );
        let mut session = app.tabs[0].session.take().expect("click-test PTY session");
        assert!(
            probe.finish(&mut session).is_empty(),
            "local select and click-to-deselect must not send command input"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c2_ghostty_boundary_click_clears_native_selection_without_copy() {
        use winit::dpi::PhysicalPosition;
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            b"hello world\r\nsecond line",
        );
        let vp = app.frame_layout().term;
        let x = |col: usize, frac: f64| -> f64 { (vp.x as f64 + col as f64 + frac) * cw as f64 };
        let y = (vp.y as f64 + 0.5) * ch as f64;
        let ctrl_shift =
            winit::keyboard::ModifiersState::CONTROL | winit::keyboard::ModifiersState::SHIFT;
        let copy = |app: &mut App| {
            super::reset_test_clipboard(None);
            app.handle_key_parts(
                winit::keyboard::Key::Character("c".into()),
                Some("c"),
                true,
                ctrl_shift,
                None,
            );
            super::test_clipboard()
        };
        let select_hello = |app: &mut App| {
            app.handle_cursor_moved_event(PhysicalPosition::new(x(0, 0.2), y));
            app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
            app.handle_cursor_moved_event(PhysicalPosition::new(x(4, 0.8), y));
            app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        };
        let right_edge_x = (vp.x as f64 + vp.cols as f64) * cw as f64;
        let bottom_edge_y = (vp.y as f64 + vp.rows as f64) * ch as f64;
        for (label, edge_x, edge_y) in [
            ("right", right_edge_x, y),
            ("bottom", x(10, 0.5), bottom_edge_y),
        ] {
            select_hello(&mut app);
            assert_eq!(
                copy(&mut app),
                Some("hello".to_string()),
                "normal inside-viewport selection must copy before {label}-edge click"
            );

            super::reset_test_clipboard(Some("SENTINEL"));
            app.handle_cursor_moved_event(PhysicalPosition::new(edge_x, edge_y));
            app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
            assert!(
                !app.tabs[0].selecting,
                "{label}-edge press must not start a real selection gesture"
            );
            app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
            assert_eq!(
                super::test_clipboard(),
                Some("SENTINEL".to_string()),
                "{label}-edge click must not copy the previous native selection"
            );
            assert_eq!(
                copy(&mut app),
                None,
                "{label}-edge click must clear the previous native selection"
            );
        }

        // An ordinary inside-viewport drag still selects and copies afterward.
        select_hello(&mut app);
        assert_eq!(
            copy(&mut app),
            Some("hello".to_string()),
            "normal inside-viewport selection must still work after boundary clicks"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c2_ghostty_alt_screen_untracked_wheel_clears_selection_without_scroll() {
        use winit::dpi::PhysicalPosition;
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            &s2c_lines(60),
        );
        app.pump_tab(0);
        {
            let tab = &mut app.tabs[0];
            tab.engine
                .feed(
                    b"\x1b[?1049h\x1b[Hhello world\r\nsecond line",
                    &mut tab.term,
                )
                .unwrap();
        }
        app.pump_tab(0);
        assert!(
            app.tabs[0].was_alt,
            "fixture must be on the alternate screen"
        );

        let vp = app.frame_layout().term;
        let x = |col: usize, frac: f64| -> f64 { (vp.x as f64 + col as f64 + frac) * cw as f64 };
        let y = (vp.y as f64 + 0.5) * ch as f64;
        let ctrl_shift =
            winit::keyboard::ModifiersState::CONTROL | winit::keyboard::ModifiersState::SHIFT;
        let copy = |app: &mut App| {
            super::reset_test_clipboard(None);
            app.handle_key_parts(
                winit::keyboard::Key::Character("c".into()),
                Some("c"),
                true,
                ctrl_shift,
                None,
            );
            super::test_clipboard()
        };

        // Establish a native Ghostty selection on the alternate screen.
        app.handle_cursor_moved_event(PhysicalPosition::new(x(0, 0.2), y));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        app.handle_cursor_moved_event(PhysicalPosition::new(x(4, 0.8), y));
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        assert_eq!(
            copy(&mut app),
            Some("hello".to_string()),
            "alternate-screen drag must establish a copyable native selection"
        );
        assert!(
            app.tabs[0]
                .ghostty_frame
                .as_ref()
                .unwrap()
                .cell(0, 0)
                .unwrap()
                .bg
                .is_some(),
            "fixture selection must be rendered before the wheel"
        );

        // Seed stale observer selection state too; wheel must clear both.
        app.tabs[0].selection = Some(zet_gpu::selection::Selection::new((0, 0), (2, 0)));
        app.tabs[0].selecting = true;
        app.mouse_px = Some((x(10, 0.5), y));
        let frame_before = s2b_frame_rows(&app);
        let observer_before = s2c_observer_snapshot(&app);
        super::reset_test_clipboard(Some("SENTINEL"));

        // Tracking is off by default; this is a non-tracking alternate-screen wheel.
        app.handle_mouse_wheel_event(MouseScrollDelta::LineDelta(0.0, 1.0));

        assert_eq!(
            s2b_frame_rows(&app),
            frame_before,
            "alternate-screen wheel must not scroll the Ghostty viewport"
        );
        assert_eq!(
            s2c_observer_snapshot(&app),
            observer_before,
            "alternate-screen wheel must not scroll the observer/history"
        );
        assert_eq!(
            super::test_clipboard(),
            Some("SENTINEL".to_string()),
            "alternate-screen wheel must not copy the previous selection"
        );
        assert_eq!(
            copy(&mut app),
            None,
            "alternate-screen wheel must clear the native selection"
        );
        assert!(
            app.tabs[0]
                .ghostty_frame
                .as_ref()
                .unwrap()
                .cell(0, 0)
                .unwrap()
                .bg
                .is_none(),
            "cleared selection highlight must not remain in the Ghostty frame"
        );
        assert!(!app.tabs[0].selecting, "wheel must clear selecting state");
        assert!(
            app.tabs[0].selection.is_none(),
            "wheel must clear stale observer selection"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c2_ghostty_select_all_copies_scrollback_plus_active_screen() {
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            &s2c_lines(60),
        );
        app.pump_tab(0);
        let expected = (0..60)
            .map(|i| format!("L{i:02}"))
            .collect::<Vec<_>>()
            .join("\n");

        super::reset_test_clipboard(Some("SENTINEL"));
        let ctrl_shift =
            winit::keyboard::ModifiersState::CONTROL | winit::keyboard::ModifiersState::SHIFT;
        app.handle_key_parts(
            winit::keyboard::Key::Character("a".into()),
            Some("a"),
            true,
            ctrl_shift,
            None,
        );
        app.handle_key_parts(
            winit::keyboard::Key::Character("c".into()),
            Some("c"),
            true,
            ctrl_shift,
            None,
        );
        assert_eq!(
            super::test_clipboard(),
            Some(expected),
            "Ghostty select-all must select scrollback plus active screen via terminal APIs"
        );
        assert!(
            app.tabs[0].selection.is_none(),
            "observer selection must stay unused in Ghostty mode"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c2_ghostty_copy_matches_unwrapped_formatter_output_not_observer() {
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let line = format!("{}!", "0123456789".repeat(8));
        assert_eq!(line.chars().count(), 81);
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            line.as_bytes(),
        );
        // Deliberately diverge the passive observer with unrelated text.
        app.tabs[0].term.feed(b"OBSERVER_ONLY");
        app.pump_tab(0);

        super::reset_test_clipboard(Some("SENTINEL"));
        let ctrl_shift =
            winit::keyboard::ModifiersState::CONTROL | winit::keyboard::ModifiersState::SHIFT;
        app.handle_key_parts(
            winit::keyboard::Key::Character("a".into()),
            Some("a"),
            true,
            ctrl_shift,
            None,
        );
        app.handle_key_parts(
            winit::keyboard::Key::Character("c".into()),
            Some("c"),
            true,
            ctrl_shift,
            None,
        );
        let copied = super::test_clipboard().expect("Ghostty copy must write clipboard");
        assert_eq!(
            copied, line,
            "copied bytes must equal the Ghostty plain formatter output with unwrap+trim"
        );
        assert!(
            !copied.contains("OBSERVER"),
            "copied output must never come from the zet-term observer"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c3_ghostty_local_drag_copies_wide_unicode_and_wrapped_text() {
        use winit::dpi::PhysicalPosition;
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let ctrl_shift =
            winit::keyboard::ModifiersState::CONTROL | winit::keyboard::ModifiersState::SHIFT;

        // (1) Wide CJK + combining + emoji selection via the real drag path.
        let wide = "A界e\u{0301}😀Z";
        let mut app = s2b_ghostty_mouse_app(
            16,
            8,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            wide.as_bytes(),
        );
        // Deliberately diverge the passive observer to prove isolation.
        app.tabs[0].term.feed(b"OBSERVER_ONLY");
        app.pump_tab(0);
        let vp = app.frame_layout().term;
        let x = |col: usize, frac: f64| -> f64 { (vp.x as f64 + col as f64 + frac) * cw as f64 };
        let y = (vp.y as f64 + 0.5) * ch as f64;
        let copy = |app: &mut App| {
            super::reset_test_clipboard(None);
            app.handle_key_parts(
                winit::keyboard::Key::Character("c".into()),
                Some("c"),
                true,
                ctrl_shift,
                None,
            );
            super::test_clipboard()
        };

        app.handle_cursor_moved_event(PhysicalPosition::new(x(0, 0.2), y));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        app.handle_cursor_moved_event(PhysicalPosition::new(x(6, 0.8), y));
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        let copied = copy(&mut app).expect("wide/emoji/combining selection copy");
        assert_eq!(copied, wide);
        assert_eq!(copied.as_bytes(), wide.as_bytes());
        assert!(!copied.contains("OBSERVER"));

        // (3) Wide-glyph end-cell and reversed drag through the window path.
        let mut app = s2b_ghostty_mouse_app(
            16,
            8,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            "A界B".as_bytes(),
        );
        let vp = app.frame_layout().term;
        let x = |col: usize, frac: f64| -> f64 { (vp.x as f64 + col as f64 + frac) * cw as f64 };
        let y = (vp.y as f64 + 0.5) * ch as f64;
        let copy = |app: &mut App| {
            super::reset_test_clipboard(None);
            app.handle_key_parts(
                winit::keyboard::Key::Character("c".into()),
                Some("c"),
                true,
                ctrl_shift,
                None,
            );
            super::test_clipboard()
        };
        app.handle_cursor_moved_event(PhysicalPosition::new(x(0, 0.2), y));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        app.handle_cursor_moved_event(PhysicalPosition::new(x(2, 0.8), y));
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        assert_eq!(copy(&mut app), Some("A界".to_string()));

        app.handle_cursor_moved_event(PhysicalPosition::new(x(3, 0.8), y));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        app.handle_cursor_moved_event(PhysicalPosition::new(x(2, 0.2), y));
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        assert_eq!(
            copy(&mut app),
            Some("界B".to_string()),
            "reverse window drag ending on wide tail must include the glyph"
        );

        // (2) Soft wrap vs explicit newline through the window drag path.
        let cols = app.frame_layout().term.cols as usize;
        let wrapped_line = format!("{}end", "x".repeat(cols));
        let mut wrapped = s2b_ghostty_mouse_app(
            cols,
            8,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            wrapped_line.as_bytes(),
        );
        let vp = wrapped.frame_layout().term;
        let x = |col: usize, frac: f64| -> f64 { (vp.x as f64 + col as f64 + frac) * cw as f64 };
        let y = |row: usize| -> f64 { (vp.y as f64 + row as f64 + 0.5) * ch as f64 };
        wrapped.handle_cursor_moved_event(PhysicalPosition::new(x(0, 0.2), y(0)));
        wrapped.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        wrapped.handle_cursor_moved_event(PhysicalPosition::new(x(2, 0.8), y(1)));
        wrapped.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        assert_eq!(
            copy(&mut wrapped),
            Some(wrapped_line.clone()),
            "soft-wrapped selection must copy one unwrapped line"
        );

        let explicit_line = format!("{}\r\nend", "x".repeat(cols));
        let explicit_expected = format!("{}\nend", "x".repeat(cols));
        let mut explicit = s2b_ghostty_mouse_app(
            cols,
            8,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            explicit_line.as_bytes(),
        );
        let vp = explicit.frame_layout().term;
        let x = |col: usize, frac: f64| -> f64 { (vp.x as f64 + col as f64 + frac) * cw as f64 };
        let y = |row: usize| -> f64 { (vp.y as f64 + row as f64 + 0.5) * ch as f64 };
        explicit.handle_cursor_moved_event(PhysicalPosition::new(x(0, 0.2), y(0)));
        explicit.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        explicit.handle_cursor_moved_event(PhysicalPosition::new(x(2, 0.8), y(1)));
        explicit.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        assert_eq!(
            copy(&mut explicit),
            Some(explicit_expected),
            "explicit newline selection must preserve the newline"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c2_ghostty_stale_observer_selection_cannot_render_or_copy() {
        use winit::dpi::PhysicalPosition;
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            b"hello world\r\nsecond line",
        );
        app.tabs[0].term.feed(b"OBSERVER_TEXT\r\nOBSERVER_ROW");
        app.pump_tab(0);
        let vp = app.frame_layout().term;
        let x = |col: usize, frac: f64| -> f64 { (vp.x as f64 + col as f64 + frac) * cw as f64 };
        let y = (vp.y as f64 + 0.5) * ch as f64;

        app.tabs[0].selection = Some(zet_gpu::selection::Selection::new((0, 0), (8, 0)));
        app.pump_tab(0);
        let frame = app.tabs[0].ghostty_frame.as_ref().expect("frame");
        assert!(
            frame.cell(0, 0).unwrap().bg.is_none(),
            "stale observer selection must not render into the Ghostty frame"
        );

        app.handle_cursor_moved_event(PhysicalPosition::new(x(0, 0.2), y));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        app.handle_cursor_moved_event(PhysicalPosition::new(x(4, 0.8), y));
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        let frame = app.tabs[0].ghostty_frame.as_ref().expect("frame");
        assert!(
            frame.cell(0, 0).unwrap().bg.is_some() && frame.cell(4, 0).unwrap().bg.is_some(),
            "native Ghostty selection must render selected cells"
        );
        assert!(
            frame.cell(5, 0).unwrap().bg.is_none(),
            "native selection must not extend into unselected cells"
        );

        // Stale observer state arriving later still cannot be copied.
        app.tabs[0].selection = Some(zet_gpu::selection::Selection::new((0, 0), (8, 0)));
        super::reset_test_clipboard(Some("SENTINEL"));
        let ctrl_shift =
            winit::keyboard::ModifiersState::CONTROL | winit::keyboard::ModifiersState::SHIFT;
        app.handle_key_parts(
            winit::keyboard::Key::Character("c".into()),
            Some("c"),
            true,
            ctrl_shift,
            None,
        );
        assert_eq!(
            super::test_clipboard(),
            Some("hello".to_string()),
            "copy must use the native Ghostty selection, never observer state"
        );
        assert!(
            app.tabs[0].selection.is_none(),
            "stale observer selection must be dropped in Ghostty mode"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c2_ghostty_copy_ffi_or_formatter_failure_leaves_clipboard_untouched() {
        use winit::dpi::PhysicalPosition;
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            b"hello world\r\nsecond line",
        );
        let vp = app.frame_layout().term;
        let x = |col: usize, frac: f64| -> f64 { (vp.x as f64 + col as f64 + frac) * cw as f64 };
        let y = (vp.y as f64 + 0.5) * ch as f64;

        // Establish a known native selection with drag + auto-copy.
        app.handle_cursor_moved_event(PhysicalPosition::new(x(0, 0.2), y));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        app.handle_cursor_moved_event(PhysicalPosition::new(x(4, 0.8), y));
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);
        super::reset_test_clipboard(Some("SENTINEL"));

        // Formatter preflight failure must fail closed before clipboard write.
        if let super::TerminalEngine::Ghostty(ghostty) = &app.tabs[0].engine {
            ghostty.fail_next_formatter_format();
        }
        app.tabs[0].ghost.reset();
        app.handle_key_parts(
            winit::keyboard::Key::Character("c".into()),
            Some("c"),
            true,
            winit::keyboard::ModifiersState::CONTROL | winit::keyboard::ModifiersState::SHIFT,
            None,
        );
        assert_eq!(
            super::test_clipboard(),
            Some("SENTINEL".to_string()),
            "formatter failure must not alter clipboard"
        );
        let notice = app.tabs[0].ghost.visible().unwrap_or("").to_string();
        assert!(
            notice.contains("copy failed") && !notice.contains("hello"),
            "copy failure notice must be content-free: {notice:?}"
        );

        // Selection query FFI failure must fail closed likewise.
        if let super::TerminalEngine::Ghostty(ghostty) = &app.tabs[0].engine {
            ghostty.fail_next_selection_get();
        }
        app.tabs[0].ghost.reset();
        app.handle_key_parts(
            winit::keyboard::Key::Character("c".into()),
            Some("c"),
            true,
            winit::keyboard::ModifiersState::CONTROL | winit::keyboard::ModifiersState::SHIFT,
            None,
        );
        assert_eq!(
            super::test_clipboard(),
            Some("SENTINEL".to_string()),
            "selection query failure must not alter clipboard"
        );
        let notice = app.tabs[0].ghost.visible().unwrap_or("").to_string();
        assert!(
            notice.contains("copy failed") && !notice.contains("hello"),
            "FFI failure notice must be content-free: {notice:?}"
        );

        // Clipboard write failure keeps existing notice behavior.
        super::fail_next_clipboard_write("denied");
        app.tabs[0].ghost.reset();
        app.handle_key_parts(
            winit::keyboard::Key::Character("c".into()),
            Some("c"),
            true,
            winit::keyboard::ModifiersState::CONTROL | winit::keyboard::ModifiersState::SHIFT,
            None,
        );
        assert_eq!(
            super::test_clipboard(),
            Some("SENTINEL".to_string()),
            "clipboard write failure must leave prior clipboard value"
        );
        let notice = app.tabs[0].ghost.visible().unwrap_or("").to_string();
        assert!(
            notice.contains("copy failed: denied") && !notice.contains("hello"),
            "clipboard failure notice must be content-free: {notice:?}"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c2_ghostty_copy_success_requires_matching_clipboard_readback() {
        use winit::dpi::PhysicalPosition;
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            None,
            b"hello world\r\nsecond line",
        );
        let vp = app.frame_layout().term;
        let x = |col: usize, frac: f64| -> f64 { (vp.x as f64 + col as f64 + frac) * cw as f64 };
        let y = (vp.y as f64 + 0.5) * ch as f64;
        app.handle_cursor_moved_event(PhysicalPosition::new(x(0, 0.2), y));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        app.handle_cursor_moved_event(PhysicalPosition::new(x(4, 0.8), y));
        app.handle_mouse_input_event(ElementState::Released, MouseButton::Left);

        super::reset_test_clipboard(Some("SENTINEL"));
        super::next_test_clipboard_write_leaves_stale_text("SENTINEL");
        app.tabs[0].ghost.reset();
        app.handle_key_parts(
            winit::keyboard::Key::Character("c".into()),
            Some("c"),
            true,
            winit::keyboard::ModifiersState::CONTROL | winit::keyboard::ModifiersState::SHIFT,
            None,
        );

        assert_eq!(super::test_clipboard(), Some("SENTINEL".to_string()));
        assert!(
            super::test_clipboard_owner_active(),
            "clipboard owner must remain alive after the write/readback attempt"
        );
        let notice = app.tabs[0].ghost.visible().unwrap_or("");
        assert!(
            notice.contains("copy failed") && !notice.contains("copied 1 line"),
            "copy notice must reflect stale clipboard readback, not report success: {notice:?}"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c_ghostty_tracked_wheel_keeps_exact_protocol_bytes_without_scrolling() {
        use winit::dpi::PhysicalPosition;
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let (session, probe) = PtyProbe::spawn();
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            Some(session),
            b"",
        );
        {
            let tab = &mut app.tabs[0];
            tab.engine.feed(&s2c_lines(60), &mut tab.term).unwrap();
            tab.engine
                .feed(b"\x1b[?1000h\x1b[?1006h", &mut tab.term)
                .unwrap();
        }
        app.pump_tab(0);
        let frame_before = s2b_frame_rows(&app);
        let observer_before = s2c_observer_snapshot(&app);
        app.mouse_px = Some((cw as f64 + 1.0, 2.0 * ch as f64 + 1.0));
        app.handle_mouse_wheel_event(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
            0.0, 20.0,
        )));
        assert_eq!(s2b_frame_rows(&app), frame_before);
        assert_eq!(s2c_observer_snapshot(&app), observer_before);
        let mut session = app.tabs[0].session.take().unwrap();
        let captured = probe.finish(&mut session);
        assert_eq!(
            captured,
            b"\x1b[<64;2;3M".to_vec(),
            "tracked wheel must keep the exact S2B report without scrolling"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn s2c_legacy_zet_term_wheel_selection_and_search_remain_available() {
        use winit::dpi::PhysicalPosition;
        let mut app = make_test_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
        );
        app.tabs[0].term.feed(&s2c_lines(60));
        app.mouse_px = Some((1.0, 1.0));
        app.handle_mouse_wheel_event(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
            0.0, 20.0,
        )));
        assert_eq!(app.tabs[0].term.view_offset(), 1);
        app.handle_mouse_wheel_event(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
            0.0, -20.0,
        )));
        assert_eq!(app.tabs[0].term.view_offset(), 0);

        let ctrl_shift =
            winit::keyboard::ModifiersState::CONTROL | winit::keyboard::ModifiersState::SHIFT;
        app.handle_key_parts(
            winit::keyboard::Key::Character("a".into()),
            None,
            true,
            ctrl_shift,
            None,
        );
        assert!(
            app.tabs[0].selection.is_some(),
            "zet-term select-all remains"
        );
        app.handle_key_parts(
            winit::keyboard::Key::Character("f".into()),
            None,
            true,
            ctrl_shift,
            None,
        );
        assert!(app.tabs[0].search.on, "zet-term search remains");
        for ch in ["L", "5", "9"] {
            app.handle_key_parts(
                winit::keyboard::Key::Character(ch.into()),
                Some(ch),
                true,
                winit::keyboard::ModifiersState::empty(),
                None,
            );
        }
        assert!(
            !app.tabs[0].search.matches.is_empty(),
            "zet-term search matches observer grid"
        );
    }

    #[cfg(all(feature = "ghostty-vt", unix))]
    #[test]
    #[ignore = "spawned by s2b_ghostty_tui_pty_fixture"]
    fn s2b_tui_fixture_child() {
        use std::io::{Read, Write};
        use std::os::unix::io::AsFd as _;
        let stdin = std::io::stdin();
        let fd = stdin.as_fd();
        let orig = nix::sys::termios::tcgetattr(fd).unwrap();
        let mut raw = orig.clone();
        nix::sys::termios::cfmakeraw(&mut raw);
        nix::sys::termios::tcsetattr(fd, nix::sys::termios::SetArg::TCSANOW, &raw).unwrap();
        let result = std::panic::catch_unwind(|| {
            let mut out = std::io::stdout().lock();
            out.write_all(b"\x1b[?1049h\x1b[?1000h\x1b[?1006h\x1b[2J\x1b[HTUI_READY\r\n")
                .unwrap();
            out.flush().unwrap();
            let mut input = std::io::stdin().lock();
            let mut got = Vec::new();
            let mut one = [0u8; 1];
            while got.len() < 64 {
                let n = input.read(&mut one).unwrap();
                if n == 0 {
                    break;
                }
                got.push(one[0]);
                if one[0] == b'M' || one[0] == b'm' {
                    break;
                }
            }
            let hex: String = got.iter().map(|b| format!("{b:02x}")).collect();
            out.write_all(
                format!("\x1b[?1006l\x1b[?1000l\x1b[?1049l\x1b[2J\x1b[HZET_TUI_ACK={hex}\r\n")
                    .as_bytes(),
            )
            .unwrap();
            out.flush().unwrap();
            assert_eq!(
                got, b"\x1b[<0;2;2M",
                "fixture received unexpected mouse report: {hex}"
            );
        });
        let _ = nix::sys::termios::tcsetattr(fd, nix::sys::termios::SetArg::TCSANOW, &orig);
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    #[cfg(all(feature = "ghostty-vt", unix))]
    #[test]
    fn s2b_ghostty_tui_pty_fixture_negotiates_and_confirms_app_mouse_event() {
        use std::io::Read;
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        let exe = std::env::current_exe().unwrap();
        let session = zet_pty::Session::spawn(
            exe.to_str().unwrap(),
            &[
                "--ignored",
                "s2b_tui_fixture_child",
                "--nocapture",
                "--test-threads=1",
            ],
            80,
            24,
        )
        .unwrap();
        let mut reader = session.clone_reader().unwrap();
        let output = Arc::new(Mutex::new(Vec::<u8>::new()));
        let sink = Arc::clone(&output);
        let (tx, rx) = std::sync::mpsc::channel::<(Vec<u8>, std::time::Instant)>();
        let reader_thread = std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        sink.lock().unwrap().extend_from_slice(&buf[..n]);
                        if tx
                            .send((buf[..n].to_vec(), std::time::Instant::now()))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });
        let mut app = s2b_ghostty_mouse_app(
            80,
            24,
            crate::window::layout::LayoutMode::TerminalFocus.layout(),
            (cw, ch),
            Some(session),
            b"",
        );
        app.tabs[0].rx = Some(rx);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            app.pump_tab(0);
            if s2b_frame_has(&app, "TUI_READY") {
                break;
            }
            if Instant::now() >= deadline {
                if let Some(mut s) = app.tabs[0].session.take() {
                    s.shutdown();
                }
                let _ = reader_thread.join();
                panic!(
                    "TUI fixture did not negotiate ready screen: {:?}",
                    String::from_utf8_lossy(&output.lock().unwrap())
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            app.tabs[0].was_alt,
            "TUI fixture must activate the alternate screen"
        );
        assert!(
            app.tabs[0].engine.mouse_tracking_active().unwrap(),
            "TUI fixture must negotiate mouse tracking"
        );
        let negotiated = output.lock().unwrap().clone();
        assert!(
            negotiated
                .windows(b"\x1b[?1000h\x1b[?1006h".len())
                .any(|w| w == b"\x1b[?1000h\x1b[?1006h"),
            "TUI fixture must emit real mouse-mode sequences"
        );
        app.mouse_px = Some((cw as f64 + 1.0, ch as f64 + 1.0));
        app.handle_mouse_input_event(ElementState::Pressed, MouseButton::Left);
        let expected_report = b"\x1b[<0;2;2M";
        let expected_hex: String = expected_report.iter().map(|b| format!("{b:02x}")).collect();
        let ack = format!("ZET_TUI_ACK={expected_hex}");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            app.pump_tab(0);
            if s2b_frame_has(&app, &ack) {
                break;
            }
            if Instant::now() >= deadline {
                if let Some(mut s) = app.tabs[0].session.take() {
                    s.shutdown();
                }
                let _ = reader_thread.join();
                panic!(
                    "TUI fixture did not confirm mouse report {ack}: {:?}",
                    String::from_utf8_lossy(&output.lock().unwrap())
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !app.tabs[0].engine.mouse_tracking_active().unwrap(),
            "fixture answer disabled mouse tracking"
        );
        assert!(!app.tabs[0].was_alt, "fixture answer left alternate screen");
        assert!(
            output
                .lock()
                .unwrap()
                .windows(ack.len())
                .any(|w| w == ack.as_bytes()),
            "fixture confirmed the exact app-routed report"
        );
        if let Some(mut session) = app.tabs[0].session.take() {
            session.shutdown();
        }
        let _ = reader_thread.join();
    }
}

#[test]
fn aperture_header_descriptor_is_measured_and_clear_of_mode_control() {
    let (descriptor_x, descriptor_max_width, mode_x) =
        App::aperture_header_layout(1920, 22, 24, 102);
    assert!(descriptor_x > 18 + 24 + 14 + 24 + 14);
    assert!(descriptor_max_width > 0);
    assert!(mode_x > descriptor_x);
    // The descriptor is constrained before the mode control.
    assert!(descriptor_x + descriptor_max_width + 18 <= mode_x);
}

#[test]
fn aperture_header_descriptor_uses_real_glyph_metrics() {
    use zet_gpu::presentation::{UI_BRAND, UI_HEADER};
    use zet_gpu::text::Shaper;

    let mut shaper = Shaper::new(16.0);
    let (_cw, ch) = shaper.cell_px();

    let brand_width: u32 = "ZET"
        .chars()
        .map(|c| {
            let glyph = shaper.rasterize_ui_glyph(
                c,
                UI_BRAND.size_px,
                UI_BRAND.line_height_px,
                UI_BRAND.weight,
                UI_BRAND.family,
            );
            (glyph.advance.max(0.0) + UI_BRAND.tracking_px).round() as u32
        })
        .sum();
    let mode_width = ("WORKSPACE".chars().count() as u32)
        .saturating_mul(8)
        .saturating_add(22);

    for width_px in [440u32, 1320u32] {
        let (descriptor_x, descriptor_max_width, mode_x) =
            App::aperture_header_layout(width_px, ch, brand_width, mode_width);

        // Brand ink extents.
        let mut brand_left = u32::MAX;
        let mut brand_right = 0u32;
        let mut brand_top = u32::MAX;
        let mut brand_bottom = 0u32;
        let brand_x = 18u32 + ch.saturating_mul(2).saturating_sub(8).max(18) + 14;
        let brand_baseline = 8.0 + UI_BRAND.baseline_offset();
        let mut pen = 0.0f32;
        for c in "ZET".chars() {
            let glyph = shaper.rasterize_ui_glyph(
                c,
                UI_BRAND.size_px,
                UI_BRAND.line_height_px,
                UI_BRAND.weight,
                UI_BRAND.family,
            );
            let left = brand_x as i32 + pen as i32 + glyph.offset_x;
            let right = left + glyph.width as i32;
            let top = (brand_baseline + glyph.offset_y as f32).round() as i32;
            let bottom = top + glyph.height as i32;
            brand_left = brand_left.min(left as u32);
            brand_right = brand_right.max(right as u32);
            brand_top = brand_top.min(top as u32);
            brand_bottom = brand_bottom.max(bottom as u32);
            pen += glyph.advance.max(0.0) + UI_BRAND.tracking_px;
        }

        // Descriptor ink extents, clipped to the allocated budget.
        let mut descriptor_left = u32::MAX;
        let mut descriptor_right = 0u32;
        let mut descriptor_top = u32::MAX;
        let mut descriptor_bottom = 0u32;
        let descriptor_baseline = 8.0 + UI_BRAND.baseline_offset();
        let mut pen = 0.0f32;
        for c in "APERTURE / OUTCOME-AWARE TERMINAL".chars() {
            if pen >= descriptor_max_width as f32 {
                break;
            }
            let glyph = shaper.rasterize_ui_glyph(
                c,
                UI_HEADER.size_px,
                UI_HEADER.line_height_px,
                UI_HEADER.weight,
                UI_HEADER.family,
            );
            let left = descriptor_x as i32 + pen as i32 + glyph.offset_x;
            let right = left + glyph.width as i32;
            let top = (descriptor_baseline + glyph.offset_y as f32).round() as i32;
            let bottom = top + glyph.height as i32;
            descriptor_left = descriptor_left.min(left as u32);
            descriptor_right = descriptor_right.max(right as u32);
            descriptor_top = descriptor_top.min(top as u32);
            descriptor_bottom = descriptor_bottom.max(bottom as u32);
            pen += glyph.advance.max(0.0) + UI_HEADER.tracking_px;
        }

        assert!(brand_right + 14 <= descriptor_left);
        assert!(descriptor_bottom <= ch.saturating_mul(2));
        assert!(descriptor_right < mode_x);
        assert!(mode_x > descriptor_x);
    }

    // Zero-width budget is safe and produces no descriptor ink.
    let (descriptor_x, descriptor_max_width, _) = App::aperture_header_layout(100, 22, 24, 102);
    assert_eq!(descriptor_max_width, 0);
    assert!(descriptor_x > 0);
}

#[cfg(test)]
mod p2b_signature_tests {
    use super::App;
    use super::Tab;

    fn make_test_tab() -> Tab {
        Tab {
            session: None,
            term: zet_term::Terminal::new(80, 24),
            shell_state: zet_pty::shell::ShellState::new(),
            session_id: 0,
            rx: None,
            dead: false,
            finalized: false,
            engine_error: None,
            test_feed_error_chunk: None,
            test_resize_error: false,
            test_resize_reply_write_error: false,
            test_frame_error: false,
            erase: 127,
            recorder: None,
            ghost: zet_suggest::Ghost::new(zet_blocks::Store::open_in_memory().unwrap()),
            selection: None,
            selecting: false,
            pending_fix: None,
            nl_rx: None,
            nl_wake: false,
            goal_mode: false,
            agent_busy: false,
            agent_rx: None,
            plan_rx: None,
            pending_plan: None,
            exec_req_rx: None,
            exec_res_tx: None,
            exec_pending: None,
            last_journal: Vec::new(),
            undo_rx: None,
            was_alt: false,
            search: super::SearchState {
                on: false,
                query: String::new(),
                matches: Vec::new(),
                current: 0,
                #[cfg(feature = "ghostty-vt")]
                ghostty: super::GhosttySearchState::default(),
            },
            engine: super::TerminalEngine::ZetTerm,
            #[cfg(feature = "ghostty-vt")]
            ghostty_frame: None,
            #[cfg(feature = "ghostty-vt")]
            ghostty_background: None,
            #[cfg(feature = "ghostty-vt")]
            ghostty_cursor_shape: zet_gpu::renderer::GhosttyCursorShape::Block,
        }
    }

    fn make_test_app(cols: usize, rows: usize) -> App {
        App {
            window: None,
            renderer: None,
            tabs: vec![make_test_tab()],
            active: 0,
            shell_name: "bash".to_string(),
            prog: "bash".to_string(),
            hook: None,
            wake: None,
            mods: winit::keyboard::ModifiersState::empty(),
            key_repeat: false,
            cols,
            rows,
            layout: crate::window::layout::LayoutMode::TerminalFocus.layout(),
            focus: super::Focus::Terminal,
            rail_sel: 0,
            chrome: super::panels::ChromeCache::new(),
            inspector_sel: None,
            inspector_sel_id: None,
            inspector_view: super::panels::InspectorView::Session,
            inspector_output: None,
            inspector_output_id: None,
            inspector_output_truncated: false,
            inspector_expanded_id: None,
            inspector_cache: super::panels::InspectorCache::new(),
            agent_observations: zet_agent_observe::AgentObservationStore::new(256),
            agent_inspector_sel: None,
            agent_inspector_sel_id: None,
            agent_inspector_key: None,
            agent_list_offset: 0,
            agent_detail_expanded: false,
            agent_detail_offset: 0,
            agent_evidence_open: false,
            agent_evidence: None,
            agent_evidence_offset: 0,
            evidence_refs: Vec::new(),
            evidence_ref_baselines: Vec::new(),
            evidence_ref_index: 0,
            evidence_ref_cwd: None,
            evidence_ref_root: None,
            evidence_ref_notice: None,
            #[cfg(test)]
            chrome_query_count: 0,
            #[cfg(test)]
            chrome_build_count: 0,
            env_spec: None,
            startup_spec: None,
            known: zet_pty::KnownCommands::from_env(),
            mouse_px: None,
            #[cfg(feature = "ghostty-vt")]
            mouse_pressed: Vec::new(),
            #[cfg(all(test, feature = "ghostty-vt"))]
            test_cell_px: None,
            last_frame: std::time::Instant::now(),
            needs_draw: true,
            perf_t0: None,
            perf_input: None,
            perf_frames: 0,
            cmd_t0: None,
            perf_blocks: 0,
            pending_goal: None,
            welcome: super::welcome::WelcomeIdentity::new(false),
            mission: super::MissionState::default(),
            engine_error: None,
        }
    }

    #[test]
    fn welcome_survives_shell_prompt_and_dismisses_on_terminal_key() {
        let mut app = make_test_app(80, 24);
        app.tabs[0]
            .term
            .feed(b"\x1b]0;zet\x07\x1b[?2004h\x1b[2J\x1b[Huser@host:~$ ");
        assert!(app.welcome.present(&app.tabs[0].term, 80, 24).is_some());
        assert!(!app.welcome.dismissed());

        app.handle_key_parts(
            winit::keyboard::Key::Character("l".into()),
            Some("l"),
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
        assert!(app.welcome.dismissed());
        assert!(app.welcome.present(&app.tabs[0].term, 80, 24).is_none());
    }

    #[test]
    fn disabled_welcome_stays_hidden_after_shell_startup() {
        let mut app = make_test_app(80, 24);
        app.welcome = super::welcome::WelcomeIdentity::new(true);
        app.tabs[0].term.feed(b"\x1b[2J\x1b[H$ ");
        assert!(app.welcome.present(&app.tabs[0].term, 80, 24).is_none());
        assert!(!app.welcome.dismissed());
    }

    #[test]
    fn pty_output_does_not_dismiss_until_it_reaches_the_reserved_region() {
        let mut app = make_test_app(80, 24);
        app.tabs[0]
            .term
            .feed(b"\x1b]0;zet\x07\x1b[?2004h\x1b[2J\x1b[H$ ");
        let rect = app
            .welcome
            .present(&app.tabs[0].term, 80, 24)
            .expect("identity")
            .rect;
        let (tx, rx) = std::sync::mpsc::channel();
        app.tabs[0].rx = Some(rx);

        // Ordinary shell output outside the reserved region keeps it alive.
        tx.send((b"\x1b[?25h\x1b[2K$ ".to_vec(), std::time::Instant::now()))
            .unwrap();
        app.pump_tab(0);
        assert!(!app.welcome.dismissed());
        assert!(app.welcome.present(&app.tabs[0].term, 80, 24).is_some());
        tx.send((
            format!(
                "{}[{};{}H#{}[1;1H",
                char::from(27),
                rect.row.saturating_add(1),
                rect.col.saturating_add(1),
                char::from(27)
            )
            .into_bytes(),
            std::time::Instant::now(),
        ))
        .unwrap();
        app.pump_tab(0);
        assert!(app.welcome.present(&app.tabs[0].term, 80, 24).is_none());
        assert!(app.welcome.dismissed());
    }

    #[test]
    fn initial_window_attributes_use_authoritative_title_for_dead_tab() {
        let mut app = make_test_app(80, 24);
        app.tabs[0].dead = true;
        let attrs = app.initial_window_attributes();
        assert_eq!(attrs.title, "ZET — bash (exited)");
        assert_eq!(attrs.title, app.title());
    }

    #[test]
    fn initial_window_attributes_use_authoritative_title_for_completed_tab() {
        let mut app = make_test_app(80, 24);
        app.tabs[0].shell_state.observe(&zet_term::Event::Osc {
            code: 133,
            body: "D;7".to_string(),
        });
        let attrs = app.initial_window_attributes();
        assert_eq!(attrs.title, "ZET — bash (exit 7)");
        assert_eq!(attrs.title, app.title());
    }
}

#[cfg(test)]
mod p4a3_r3_acceptance {
    use super::panels::InspectorView;
    use super::{panels, App, Focus, MissionState, Tab};
    use winit::keyboard::{Key, NamedKey};
    use zet_blocks::{Block, Recorder, Store};

    fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    fn make_tab() -> Tab {
        Tab {
            session: None,
            term: zet_term::Terminal::new(80, 24),
            shell_state: zet_pty::shell::ShellState::new(),
            session_id: 0,
            rx: None,
            dead: false,
            finalized: false,
            engine_error: None,
            test_feed_error_chunk: None,
            test_resize_error: false,
            test_resize_reply_write_error: false,
            test_frame_error: false,
            erase: 127,
            recorder: None,
            ghost: zet_suggest::Ghost::new(Store::open_in_memory().unwrap()),
            selection: None,
            selecting: false,
            pending_fix: None,
            nl_rx: None,
            nl_wake: false,
            goal_mode: false,
            agent_busy: false,
            agent_rx: None,
            plan_rx: None,
            pending_plan: None,
            exec_req_rx: None,
            exec_res_tx: None,
            exec_pending: None,
            last_journal: Vec::new(),
            undo_rx: None,
            was_alt: false,
            search: super::SearchState {
                on: false,
                query: String::new(),
                matches: Vec::new(),
                current: 0,
                #[cfg(feature = "ghostty-vt")]
                ghostty: super::GhosttySearchState::default(),
            },
            engine: super::TerminalEngine::ZetTerm,
            #[cfg(feature = "ghostty-vt")]
            ghostty_frame: None,
            #[cfg(feature = "ghostty-vt")]
            ghostty_background: None,
            #[cfg(feature = "ghostty-vt")]
            ghostty_cursor_shape: zet_gpu::renderer::GhosttyCursorShape::Block,
        }
    }

    fn make_app(cols: usize, rows: usize) -> App {
        App {
            window: None,
            renderer: None,
            tabs: vec![make_tab()],
            active: 0,
            shell_name: "bash".to_string(),
            prog: "bash".to_string(),
            hook: None,
            wake: None,
            mods: winit::keyboard::ModifiersState::empty(),
            key_repeat: false,
            cols,
            rows,
            layout: crate::window::layout::LayoutMode::MissionControl.layout(),
            focus: Focus::Inspector,
            rail_sel: 0,
            chrome: panels::ChromeCache::new(),
            inspector_sel: None,
            inspector_sel_id: None,
            inspector_view: InspectorView::Agents,
            inspector_output: None,
            inspector_output_id: None,
            inspector_output_truncated: false,
            inspector_expanded_id: None,
            inspector_cache: panels::InspectorCache::new(),
            agent_observations: zet_agent_observe::AgentObservationStore::new(256),
            agent_inspector_sel: None,
            agent_inspector_sel_id: None,
            agent_inspector_key: None,
            agent_list_offset: 0,
            agent_detail_expanded: false,
            agent_detail_offset: 0,
            agent_evidence_open: false,
            agent_evidence: None,
            agent_evidence_offset: 0,
            evidence_refs: Vec::new(),
            evidence_ref_baselines: Vec::new(),
            evidence_ref_index: 0,
            evidence_ref_cwd: None,
            evidence_ref_root: None,
            evidence_ref_notice: None,
            chrome_query_count: 0,
            chrome_build_count: 0,
            env_spec: None,
            startup_spec: None,
            known: zet_pty::KnownCommands::from_env(),
            mouse_px: None,
            #[cfg(feature = "ghostty-vt")]
            mouse_pressed: Vec::new(),
            #[cfg(all(test, feature = "ghostty-vt"))]
            test_cell_px: None,
            last_frame: std::time::Instant::now(),
            needs_draw: true,
            perf_t0: None,
            perf_input: None,
            perf_frames: 0,
            cmd_t0: None,
            perf_blocks: 0,
            pending_goal: None,
            welcome: super::welcome::WelcomeIdentity::new(false),
            mission: super::MissionState::default(),
            engine_error: None,
        }
    }

    fn append_block(
        store: &Store,
        session: &str,
        command: &str,
        output: &str,
        exit: i32,
        ms: u64,
    ) -> i64 {
        store
            .append(&Block {
                id: 0,
                session: session.to_string(),
                command: command.to_string(),
                output: output.to_string(),
                exit_status: zet_blocks::ExitStatus::Known(exit),
                cwd: zet_blocks::Cwd::Legacy("/tmp/work".to_string()),
                command_provenance: zet_blocks::CommandProvenance::Unknown,
                git_branch: zet_blocks::GitBranch::Unknown,
                duration: zet_blocks::Duration::Observed(ms),
            })
            .unwrap()
    }

    fn observe(app: &mut App, store: &Store, session: &str, block_id: i64) {
        app.agent_observations
            .observe_recorded_command(
                store,
                zet_agent_observe::SessionRef::new(session).unwrap(),
                block_id,
                now(),
            )
            .expect("observation recorded");
    }

    fn select_index(app: &mut App, index: usize) {
        let n = app.agent_observations.len();
        assert!(index < n, "index {index} out of {n} observations");
        let snap = app.agent_observations.snapshot(now());
        let obs = &snap.observations[index];
        app.agent_inspector_sel = Some(index);
        app.agent_inspector_sel_id = Some(obs.id().0);
        app.agent_inspector_key = Some(obs.key());
    }

    fn press(app: &mut App, key: NamedKey) {
        app.handle_key_parts(
            Key::Named(key),
            None,
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
    }

    fn press_character(app: &mut App, ch: &str) {
        app.handle_key_parts(
            Key::Character(ch.into()),
            Some(ch),
            true,
            winit::keyboard::ModifiersState::empty(),
            None,
        );
    }

    fn press_escape(app: &mut App) {
        press(app, NamedKey::Escape);
    }
    fn press_enter(app: &mut App) {
        press(app, NamedKey::Enter);
    }
    fn press_arrow_down(app: &mut App) {
        press(app, NamedKey::ArrowDown);
    }
    fn press_arrow_up(app: &mut App) {
        press(app, NamedKey::ArrowUp);
    }
    fn press_e(app: &mut App) {
        press_character(app, "e");
    }
    fn app_with_n_recorded(n: usize, session: &str) -> App {
        let store = Store::open_in_memory().unwrap();
        let mut app = make_app(120, 40);
        for i in 0..n {
            let id = append_block(
                &store,
                session,
                &format!("opencode cmd{i:0>2} out-marker-{i}"),
                &format!("output of {i}"),
                (i % 5) as i32,
                (i as u64 + 1) * 10,
            );
            observe(&mut app, &store, session, id);
        }
        app.tabs[0].recorder = Some(Recorder::new(store, session));
        app
    }

    fn evidence(output: Option<&str>, output_truncated: bool) -> panels::AgentRecordedEvidence {
        panels::AgentRecordedEvidence {
            command: "opencode recorded command".to_string(),
            session: "session-a".to_string(),
            exit: "0".to_string(),
            duration: "12ms".to_string(),
            cwd: "/tmp".to_string(),
            command_provenance: zet_blocks::CommandProvenance::Unknown,
            git_branch: zet_blocks::GitBranch::Unknown,
            output: output.map(str::to_string),
            output_truncated,
            available: true,
            unavailable_reason: None,
        }
    }

    #[test]
    fn agent_evidence_qualifies_branch_in_metadata() {
        let mut ev = evidence(None, false);
        ev.git_branch = zet_blocks::GitBranch::Legacy("topic/ghp_fakebranch00000000".into());
        let layout = panels::agent_evidence_layout(30, 100, Some(&ev), 0);
        let row = layout.row(panels::AgentEvidenceRowKind::Duration).unwrap();
        assert!(
            row.text
                .ends_with("[branch legacy/unverified: topic/[REDACTED]]"),
            "{}",
            row.text
        );
    }

    fn evidence_layout(
        vp_rows: u32,
        output: Option<&str>,
        output_truncated: bool,
        offset: usize,
    ) -> panels::AgentEvidenceLayout {
        let ev = evidence(output, output_truncated);
        panels::agent_evidence_layout(vp_rows, 32, Some(&ev), offset)
    }

    // ---------- R2-B1: overlay interaction isolation ----------

    #[test]
    fn r2_b1_click_inside_evidence_preserves_selection() {
        let mut app = app_with_n_recorded(8, "session-a");
        select_index(&mut app, 7);
        let sel = app.agent_inspector_sel;
        let sel_id = app.agent_inspector_sel_id;
        let key = app.agent_inspector_key.clone();
        press_e(&mut app);
        assert!(app.agent_evidence_open);

        let vp = app.frame_layout().inspector.expect("inspector viewport");
        let (cw, ch) = (10u32, 20u32);
        let x = (vp.x as f64 + 0.5) * cw as f64;
        let y = (vp.y as f64 + 10.5) * ch as f64; // inside the evidence text area
        app.handle_mouse_click(x, y, cw, ch);

        assert!(app.agent_evidence_open, "overlay must stay open");
        assert_eq!(app.agent_inspector_sel, sel, "selection must not change");
        assert_eq!(app.agent_inspector_sel_id, sel_id);
        assert_eq!(app.agent_inspector_key, key);
        assert!(app.agent_evidence.is_some(), "evidence must stay displayed");
    }

    #[test]
    fn r2_b1_blind_click_empty_zone_preserves_selection() {
        let mut app = app_with_n_recorded(3, "session-a");
        select_index(&mut app, 2);
        let sel_id = app.agent_inspector_sel_id;
        press_e(&mut app);

        let vp = app.frame_layout().inspector.expect("inspector viewport");
        let (cw, ch) = (10u32, 20u32);
        let x = (vp.x as f64 + 0.5) * cw as f64;
        let y = (vp.y as f64 + (vp.rows as f64 - 4.0)) * ch as f64;
        app.handle_mouse_click(x, y, cw, ch);

        assert_eq!(app.agent_inspector_sel_id, sel_id, "selection must survive");
        assert!(app.agent_evidence_open && app.agent_evidence.is_some());
    }

    #[test]
    fn r2_b1_arrows_scroll_output_only_not_selection() {
        let store = Store::open_in_memory().unwrap();
        let mut app = make_app(120, 40);
        let long: String = (0..40).map(|i| format!("row {i}\n")).collect();
        let id = append_block(&store, "session-a", "opencode long", &long, 0, 5);
        observe(&mut app, &store, "session-a", id);
        app.tabs[0].recorder = Some(Recorder::new(store, "session-a"));
        select_index(&mut app, 0);
        let sel = app.agent_inspector_sel;
        let sel_id = app.agent_inspector_sel_id;
        press_e(&mut app);
        for _ in 0..3 {
            press_arrow_down(&mut app);
        }
        assert_eq!(app.agent_evidence_offset, 3, "output scroll moves");
        assert_eq!(
            app.agent_inspector_sel, sel,
            "selection untouched by ArrowDown under overlay"
        );
        assert_eq!(app.agent_inspector_sel_id, sel_id);
        for _ in 0..5 {
            press_arrow_up(&mut app);
        }
        assert_eq!(app.agent_evidence_offset, 0, "saturates at 0");
        assert_eq!(app.agent_inspector_sel, sel);
    }

    #[test]
    fn r2_b1_escape_restores_observation_and_list_offset() {
        let mut app = app_with_n_recorded(8, "session-a");
        select_index(&mut app, 7);
        let sel = app.agent_inspector_sel;
        let sel_id = app.agent_inspector_sel_id;
        let key = app.agent_inspector_key.clone();
        let list_offset = app.agent_list_offset;
        press_e(&mut app);
        assert!(app.agent_evidence_open);
        press_arrow_down(&mut app);
        press_arrow_down(&mut app);
        press_escape(&mut app);

        assert!(!app.agent_evidence_open);
        assert!(app.agent_evidence.is_none());
        assert_eq!(app.agent_inspector_sel, sel);
        assert_eq!(app.agent_inspector_sel_id, sel_id);
        assert_eq!(app.agent_inspector_key, key);
        assert_eq!(app.agent_list_offset, list_offset, "list offset restored");
        assert_eq!(app.focus, Focus::Inspector);
    }

    /// DESIRED (brief R2-B1): while evidence is open, Enter must not silently
    /// flip the hidden observation-detail state. Production source
    /// (mod.rs:1466-1475) toggles agent_detail_expanded unconditionally.
    #[test]
    fn r2_b1_enter_must_not_toggle_hidden_details_under_overlay() {
        let mut app = app_with_n_recorded(8, "session-a");
        select_index(&mut app, 7);
        press_e(&mut app);
        assert!(app.agent_evidence_open);
        assert!(!app.agent_detail_expanded, "precondition: detail closed");

        press_enter(&mut app);
        assert!(
            app.agent_evidence_open,
            "Enter must not close the evidence surface"
        );
        assert!(
            !app.agent_detail_expanded,
            "Enter while evidence is open must not mutate the hidden AGENTS detail state"
        );
        press_escape(&mut app);
        assert!(
            !app.agent_detail_expanded,
            "Escape must not reveal an unintended detail expansion"
        );
    }

    #[test]
    fn r2_b1_e_key_preserves_original_evidence_under_overlay() {
        let mut app = app_with_n_recorded(8, "session-a");
        select_index(&mut app, 6);
        press_e(&mut app);
        let first = app.agent_evidence.clone().unwrap();
        for _ in 0..4 {
            press_arrow_down(&mut app);
        }
        let offset = app.agent_evidence_offset;
        press_e(&mut app);
        assert_eq!(
            app.agent_evidence.as_ref(),
            Some(&first),
            "E must not replace the original evidence"
        );
        assert_eq!(
            app.agent_evidence_offset, offset,
            "E must not reset an active evidence viewport"
        );
        press_escape(&mut app);
        assert_eq!(app.agent_inspector_sel, Some(6));
    }

    #[test]
    fn r2_b1_view_switch_clicks_clear_evidence_honestly() {
        let mut app = app_with_n_recorded(8, "session-a");
        select_index(&mut app, 7);
        press_e(&mut app);
        assert!(app.agent_evidence_open);

        let vp = app.frame_layout().inspector.expect("inspector viewport");
        let (cw, ch) = (10u32, 20u32);
        let top = vp.y as f64 * ch as f64;
        // Row 1 (view selector) columns: SESSION 8..16, TIMELINE 16..25, AGENTS 25..33.
        for (col_range, view_name) in [
            (12usize, "SESSION"),
            (20usize, "TIMELINE"),
            (29usize, "AGENTS"),
        ] {
            let x = (vp.x as f64 + col_range as f64) * cw as f64 + 5.0;
            let y = top + 2.5 * ch as f64;
            app.handle_mouse_click(x, y, cw, ch);
            assert!(
                !app.agent_evidence_open && app.agent_evidence.is_none(),
                "view switch to {view_name} must clear the overlay"
            );
            // return to agents for the next iteration
            if app.inspector_view != InspectorView::Agents {
                app.set_inspector_view(InspectorView::Agents);
            }
        }
    }

    #[test]
    fn r2_b1_keyboard_view_switches_clear_evidence() {
        let mut app = app_with_n_recorded(8, "session-a");
        select_index(&mut app, 7);
        press_e(&mut app);
        press_character(&mut app, "t"); // Agents -> Timeline
        assert!(!app.agent_evidence_open);
        assert_eq!(app.inspector_view, InspectorView::Timeline);
        press_character(&mut app, "a"); // Timeline -> Agents
        assert!(!app.agent_evidence_open && app.agent_evidence.is_none());
        assert_eq!(app.inspector_view, InspectorView::Agents);
    }

    /// Witness: with the selection cleared (the draw-time key rebind clears it
    /// after eviction), Enter follows the accepted P4-A2 semantics: auto-select
    /// then expand details — a visible replacement, not a stale overlay.
    #[test]
    fn r2_b1_evicted_selection_enter_expands_details_witness() {
        let mut app = app_with_n_recorded(4, "session-a");
        select_index(&mut app, 3);
        app.agent_inspector_sel = None;
        app.agent_inspector_sel_id = None;
        app.agent_inspector_key = None;
        press_enter(&mut app);
        assert!(app.agent_detail_expanded, "P4-A2 semantics reached");
        assert!(
            app.agent_inspector_sel.is_some(),
            "a concrete observation is now selected and its truthful details are shown"
        );
    }

    // ---------- R2-B2: readable recorded output ----------

    #[test]
    fn r2_b2_offset_bounded_scroll_is_desired() {
        let store = Store::open_in_memory().unwrap();
        let mut app = make_app(120, 40);
        let long: String = (0..40).map(|i| format!("row {i}\n")).collect();
        let id = append_block(&store, "session-a", "opencode long output", &long, 0, 5);
        observe(&mut app, &store, "session-a", id);
        app.tabs[0].recorder = Some(Recorder::new(store, "session-a"));
        select_index(&mut app, 0);
        press_e(&mut app);
        let vp = app.frame_layout().inspector.expect("inspector viewport");
        let max = panels::agent_evidence_layout(vp.rows, vp.cols, app.agent_evidence.as_ref(), 0)
            .max_offset;
        for _ in 0..60 {
            press_arrow_down(&mut app);
        }
        assert_eq!(
            app.agent_evidence_offset, max,
            "ArrowDown must clamp at the last valid window"
        );
        let at_bottom = panels::agent_evidence_layout(
            vp.rows,
            vp.cols,
            app.agent_evidence.as_ref(),
            app.agent_evidence_offset,
        );
        assert!(
            at_bottom.rows.iter().any(|row| row.kind == panels::AgentEvidenceRowKind::Output && row.text == "row 39"),
            "the final output line must be reachable"
        );
        for _ in 0..=max {
            press_arrow_up(&mut app);
        }
        assert_eq!(
            app.agent_evidence_offset, 0,
            "bounded reverse navigation reaches the top"
        );
    }

    /// DESIRED: the +N MORE indicator must appear whenever output lines were
    /// dropped from view (brief risk B). The mirror mirrors the production
    /// arithmetic; the sweep asserts the actual renderer behaviour.
    #[test]
    fn r2_b2_plus_more_indicator_must_appear_when_lines_are_dropped() {
        let mut failures: Vec<String> = Vec::new();
        for vp_rows in 12u32..=60 {
            for total in 1usize..=60 {
                let text: String = (0..total).map(|i| format!("line {i}\n")).collect();
                let layout = evidence_layout(vp_rows, Some(&text), false, 0);
                if layout.hidden_output_lines > 0 && !layout.more_visible {
                    failures.push(format!(
                        "vp_rows={vp_rows}: {}/{} lines painted, +N MORE not rendered",
                        layout.visible_output_lines, total
                    ));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "R3-B1: +N MORE must appear whenever output remains outside the viewport; {} failures, first: {}",
            failures.len(),
            failures.first().map(String::as_str).unwrap_or("")
        );
    }

    /// DESIRED (brief risk A): OUTPUT TRUNCATED must appear whenever the
    /// 4096-byte preview cut content off — not only when spare rows remain.
    #[test]
    fn r2_b2_truncated_indicator_must_appear_when_preview_cut() {
        let mut failures: Vec<String> = Vec::new();
        for vp_rows in 12u32..=60 {
            for total in 1usize..=60 {
                let text: String = (0..total)
                    .map(|i| format!("line {i} of a truncated build log\n"))
                    .collect();
                let layout = evidence_layout(vp_rows, Some(&text), true, 0);
                if !layout.truncated_visible {
                    failures.push(format!(
                        "vp_rows={vp_rows}: output fills viewport ({}/{} painted) and OUTPUT TRUNCATED is not rendered",
                        layout.visible_output_lines, total
                    ));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "R3-B1: OUTPUT TRUNCATED must remain visible whenever the recorder preview was cut; {} failures, first: {}",
            failures.len(),
            failures.first().map(String::as_str).unwrap_or("")
        );
    }

    #[test]
    fn r2_b2_standard_120x24_viewport_hides_both_indicators() {
        let vp = crate::window::layout::resolve(
            120,
            24,
            crate::window::layout::LayoutMode::MissionControl.layout(),
            3,
        )
        .inspector
        .expect("standard Mission Control Inspector");
        assert_eq!(vp.rows, 21, "precondition: standard 120x24 Inspector rows");
        assert_eq!(vp.cols, 32, "precondition: standard Inspector columns");
        let text: String = (0..40).map(|i| format!("row {i}\n")).collect();
        let ev = evidence(Some(&text), true);
        let layout = panels::agent_evidence_layout(vp.rows, vp.cols, Some(&ev), 0);
        assert!(layout.visible_output_lines < 40);
        assert!(layout.more_visible, "120x24: +N MORE must be visible");
        assert!(
            layout.truncated_visible,
            "120x24: OUTPUT TRUNCATED must be visible"
        );
        assert_eq!(layout.footer_row, Some(19));
        assert_eq!(
            layout
                .row(panels::AgentEvidenceRowKind::Footer)
                .map(|row| row.row),
            Some(19)
        );
    }

    #[test]
    fn r2_b2_single_long_line_readable_through_wrapping() {
        let text = "x".repeat(4096);
        let wrapped = panels::wrap_output_to_cells(&text, 28);
        assert!(
            wrapped.len() > 1,
            "a long line must wrap rather than silently lose its tail"
        );
        assert_eq!(
            wrapped.concat(),
            text,
            "wrapping must preserve every character"
        );
        let layout = evidence_layout(40, Some(&text), true, 0);
        assert!(
            layout.truncated_visible,
            "single-line truncated output still shows the indicator"
        );
        let bottom = evidence_layout(40, Some(&text), true, layout.max_offset);
        assert!(
            bottom
                .rows
                .iter()
                .any(|row| row.kind == panels::AgentEvidenceRowKind::Output
                    && row.text.ends_with('x')),
            "the final wrapped line must be reachable by scrolling"
        );
    }

    #[test]
    fn r2_b2_empty_string_output_gets_no_too_short_row() {
        let layout = evidence_layout(40, Some(""), false, 0);
        assert!(layout.empty_output_visible);
        assert_eq!(
            layout
                .row(panels::AgentEvidenceRowKind::EmptyOutput)
                .map(|row| row.text.as_str()),
            Some("EMPTY OUTPUT")
        );
        assert!(
            !layout
                .rows
                .iter()
                .any(|row| row.kind == panels::AgentEvidenceRowKind::Output),
            "zero-byte output must not paint a blank output row"
        );
    }

    #[test]
    fn r2_b2_footer_must_not_overwrite_fields_at_min_rows() {
        for rows in 7u32..=30 {
            let layout = evidence_layout(rows, Some("output line\n"), false, 0);
            let mut seen = std::collections::BTreeSet::new();
            for row in &layout.rows {
                assert!(
                    row.row < rows,
                    "row {} outside {rows}-row viewport",
                    row.row
                );
                assert!(
                    seen.insert(row.row),
                    "duplicate paint row {} at {rows} rows",
                    row.row
                );
            }
            assert_eq!(layout.footer_row, Some(rows - 2));
            if rows >= 8 {
                assert!(layout.row(panels::AgentEvidenceRowKind::Footer).is_some());
            }
        }
        let layout = evidence_layout(10, Some("output line\n"), false, 0);
        assert_eq!(layout.footer_row, Some(8));
        assert!(
            layout.row(panels::AgentEvidenceRowKind::Duration).is_none(),
            "DURATION must be omitted before it can collide with the footer"
        );
    }

    /// Discoverability (brief R2-B3 concern): production layout sweep for the
    /// row-1 col-34 hint "ENTER DETAILS  E EVIDENCE  ESC CLOSE".
    #[test]
    fn r2_b3_shortcut_hint_discoverability_sweep() {
        for cols in [32u32, 40, 60, 100, 120, 140, 160, 200, 240] {
            let (col, hint) = panels::agent_shortcut_hint(cols);
            assert!(
                col + panels::text_cells(hint) as u32 <= cols,
                "{cols}-col Inspector clips hint {hint:?} at col {col}"
            );
        }
        let (col, hint) = panels::agent_shortcut_hint(32);
        assert_eq!(col, 2);
        assert_eq!(hint, "ENTER DETAIL  E EVIDENCE");
    }

    // ---------- R2-B3: observation detail restoration ----------

    #[test]
    fn r2_b3_enter_expands_then_collapses_detail_card() {
        let mut app = app_with_n_recorded(5, "session-a");
        select_index(&mut app, 2);
        press_enter(&mut app);
        assert!(
            app.agent_detail_expanded,
            "Enter expands the accepted detail card"
        );
        assert!(
            !app.agent_evidence_open,
            "Enter no longer opens the evidence overlay"
        );
        press_enter(&mut app);
        assert!(
            !app.agent_detail_expanded,
            "Enter collapses the same details"
        );
    }

    #[test]
    fn r2_b3_detail_lines_carries_provenance_and_unknowns() {
        let store = Store::open_in_memory().unwrap();
        let mut app = make_app(120, 40);
        let id = append_block(
            &store,
            "session-a",
            "opencode cmd recorded ref check",
            "out",
            0,
            9,
        );
        observe(&mut app, &store, "session-a", id);

        let recorded_lines =
            panels::agent_detail_lines(&app.agent_observations.snapshot(now()).observations[0]);
        let recorded = recorded_lines.join("\n");
        for token in [
            "LAUNCH CANDIDATE",
            "SOURCE: RECORDED COMMAND",
            "SESSION: session-a",
            "AVAILABILITY",
            "STRENGTH",
            "RECORDED COMMAND REF",
            "RUNNING: UNKNOWN",
            "COMPLETE: UNKNOWN",
            "AUTHORIZED: UNKNOWN",
            "FILE MODIFICATIONS: UNKNOWN",
            "CONFLICT: UNKNOWN",
        ] {
            assert!(
                recorded.contains(token),
                "detail card should contain {token}"
            );
        }
        assert!(
            recorded.contains("RETAINED COMMAND NAME: opencode"),
            "the retained (first) command name is labeled as retained, not as invented full command text"
        );

        // CommandText candidate
        app.agent_observations
            .observe_command(
                zet_agent_observe::SessionRef::new("session-b").unwrap(),
                "opencode summarize the recorded command first",
                now(),
            )
            .unwrap();
        let snap = app.agent_observations.snapshot(now());
        let text_obs = snap
            .observations
            .iter()
            .find(|o| o.session().as_str() == "session-b")
            .unwrap();
        let text_lines = panels::agent_detail_lines(text_obs).join("\n");
        assert!(text_lines.contains("LAUNCH CANDIDATE"));
        assert!(text_lines.contains("SOURCE: COMMAND TEXT"));
        assert!(
            text_lines.contains("RETAINED COMMAND NAME: opencode"),
            "CommandText candidates must expose the retained command NAME"
        );
        assert!(
            !text_lines.contains("RECORDED COMMAND REF"),
            "CommandText must not claim a persisted reference"
        );
        assert!(
            !text_lines.contains("COMMAND: opencode summarize the recorded command first"),
            "the invented full command text must not be presented as recorded evidence"
        );
    }

    #[test]
    fn r2_b3_e_opens_evidence_and_escape_returns() {
        let mut app = app_with_n_recorded(5, "session-a");
        select_index(&mut app, 4);
        press_e(&mut app);
        assert!(app.agent_evidence_open);
        let ev = app.agent_evidence.as_ref().unwrap();
        assert!(ev.available && ev.command.contains("cmd04"));
        press_escape(&mut app);
        assert!(!app.agent_evidence_open);
        assert_eq!(app.agent_inspector_sel, Some(4));
        // Enter from here expands the observation details (not evidence):
        press_enter(&mut app);
        assert!(app.agent_detail_expanded);
    }

    #[test]
    fn r2_b3_e_on_command_text_reports_not_persisted() {
        let mut app = make_app(120, 40);
        app.agent_observations
            .observe_command(
                zet_agent_observe::SessionRef::new("session-a").unwrap(),
                "opencode summarize things",
                now(),
            )
            .unwrap();
        select_index(&mut app, 0);
        press_e(&mut app);
        let ev = app.agent_evidence.as_ref().unwrap();
        assert!(!ev.available);
        assert!(
            ev.unavailable_reason
                .as_deref()
                .unwrap_or_default()
                .contains("No persisted recorded-command reference"),
            "explicit not-persisted state required, got {:?}",
            ev.unavailable_reason
        );
    }

    // ---------- §5: preserve previous integrity repairs ----------

    #[test]
    fn b1_colliding_ids_serve_the_observation_session_not_the_active_tab() {
        let store_a = Store::open_in_memory().unwrap();
        let store_b = Store::open_in_memory().unwrap();
        let id_a = append_block(
            &store_a,
            "session-a",
            "opencode run from-a",
            "a output",
            3,
            111,
        );
        let _id_b = append_block(
            &store_b,
            "session-b",
            "opencode run from-b",
            "b output",
            9,
            999,
        );
        assert_eq!(id_a, 1);

        let mut app = make_app(120, 40);
        observe(&mut app, &store_a, "session-a", id_a);
        let mut tab_a = make_tab();
        let mut tab_b = make_tab();
        tab_a.recorder = Some(Recorder::new(store_a, "session-a"));
        tab_b.recorder = Some(Recorder::new(store_b, "session-b"));
        app.tabs = vec![tab_a, tab_b];
        app.active = 1;

        select_index(&mut app, 0);
        press_e(&mut app);
        assert!(app.agent_evidence_open);
        let ev = app.agent_evidence.as_ref().expect("evidence computed");
        assert!(ev.available);
        assert_eq!(ev.session, "session-a");
        assert_eq!(ev.command, "opencode run from-a");
        assert_eq!(ev.exit, "3");
        assert_eq!(ev.duration, "111ms");
    }

    #[test]
    fn b1_no_matching_session_recorder_never_substitutes_evidence() {
        let store_a = Store::open_in_memory().unwrap();
        let store_b = Store::open_in_memory().unwrap();
        let id_a = append_block(&store_a, "session-a", "opencode run from-a", "a", 0, 5);
        let _ = append_block(&store_b, "session-b", "opencode evicted from-b", "b", 0, 5);

        let mut app = make_app(120, 40);
        observe(&mut app, &store_a, "session-a", id_a);
        app.tabs[0].recorder = Some(Recorder::new(store_b, "session-b"));
        select_index(&mut app, 0);
        press_e(&mut app);
        let ev = app.agent_evidence.as_ref().unwrap();
        assert!(!ev.available);
        assert!(ev
            .unavailable_reason
            .as_deref()
            .unwrap_or_default()
            .contains("unavailable"));
    }

    #[test]
    fn b1_missing_block_truthfully_unavailable() {
        let store_a = Store::open_in_memory().unwrap();
        let id_a = append_block(&store_a, "session-a", "opencode run from-a", "a", 0, 5);
        let mut app = make_app(120, 40);
        observe(&mut app, &store_a, "session-a", id_a);
        app.tabs[0].recorder = Some(Recorder::new(store_a, "session-a"));
        select_index(&mut app, 0);
        let empty_store = Store::open_in_memory().unwrap();
        app.tabs[0].recorder = Some(Recorder::new(empty_store, "session-a"));
        press_e(&mut app);
        let ev = app.agent_evidence.as_ref().unwrap();
        assert!(!ev.available && ev.unavailable_reason.is_some());
    }

    #[test]
    fn b3_older_than_recent_eight_is_reachable_and_accurate() {
        let store = Store::open_in_memory().unwrap();
        let mut app = make_app(120, 40);
        for i in 0..12 {
            let id = append_block(
                &store,
                "session-a",
                &format!("opencode cmd{i:0>2} out-marker-{i}"),
                &format!("output of {i}"),
                i % 5,
                (i as u64 + 1) * 10,
            );
            if id == 1 {
                observe(&mut app, &store, "session-a", id);
            }
        }
        app.tabs[0].recorder = Some(Recorder::new(store, "session-a"));
        let timeline = app.tabs[0]
            .recorder
            .as_ref()
            .unwrap()
            .store()
            .timeline(8)
            .unwrap();
        assert_eq!(timeline.len(), 8);
        assert!(timeline.iter().all(|b| b.id != 1));
        select_index(&mut app, 0);
        press_e(&mut app);
        let ev = app.agent_evidence.as_ref().expect("evidence present");
        assert!(ev.available);
        assert_eq!(ev.command, "opencode cmd00 out-marker-0");
        assert_eq!(ev.exit, "0");
        assert_eq!(ev.duration, "10ms");
        assert_eq!(ev.output.as_deref(), Some("output of 0"));
    }

    // ---------- Integrity ----------

    #[test]
    fn security_scrub_covers_new_evidence_surface() {
        let store = Store::open_in_memory().unwrap();
        let mut app = make_app(120, 40);
        let id = append_block(
            &store,
            "session-a",
            "opencode run with sk-abcdef1234567890abcdef",
            "token sk-abcdef1234567890abcdef in output",
            0,
            7,
        );
        observe(&mut app, &store, "session-a", id);
        app.tabs[0].recorder = Some(Recorder::new(store, "session-a"));
        select_index(&mut app, 0);
        press_e(&mut app);
        let ev = app.agent_evidence.as_ref().unwrap();
        assert!(ev.available);
        assert!(!ev.command.contains("abcdef1234567890"));
        let out = ev.output.as_deref().unwrap_or_default();
        assert!(!out.contains("abcdef1234567890"));
    }

    // ---------- R3 layout, status and bounds ----------

    #[test]
    fn r3_b6_e_under_overlay_cannot_replace_the_originating_observation() {
        let mut app = app_with_n_recorded(8, "session-a");
        select_index(&mut app, 6);
        press_e(&mut app);
        let original = app.agent_evidence.clone().unwrap();
        // Even if hidden selection state is disturbed, E must not swap the
        // visible evidence for an unrelated observation.
        app.agent_inspector_sel = Some(0);
        app.agent_inspector_sel_id = Some(1);
        press_e(&mut app);
        assert_eq!(
            app.agent_evidence.as_ref(),
            Some(&original),
            "E under an open evidence surface must not replace its origin"
        );
    }

    #[test]
    fn r3_b1_multiline_output_paints_multiple_rows() {
        let text: String = (0..40).map(|i| format!("line {i}\n")).collect();
        let layout = evidence_layout(21, Some(&text), true, 0);
        let output_rows = layout
            .rows
            .iter()
            .filter(|row| row.kind == panels::AgentEvidenceRowKind::Output)
            .count();
        assert!(
            output_rows > 1,
            "multiline output must not collapse to one row"
        );
        assert_eq!(output_rows, layout.output_capacity);
        assert!(layout.more_visible && layout.truncated_visible);
    }

    #[test]
    fn r3_b1_fully_occupied_output_keeps_status_and_footer() {
        let text: String = (0..80).map(|i| format!("line {i}\n")).collect();
        let layout = evidence_layout(21, Some(&text), true, 0);
        let output_rows = layout
            .rows
            .iter()
            .filter(|row| row.kind == panels::AgentEvidenceRowKind::Output)
            .count();
        assert_eq!(output_rows, layout.output_capacity);
        let status = layout
            .row(panels::AgentEvidenceRowKind::Truncated)
            .expect("truncation status row");
        assert!(status.text.contains("OUTPUT TRUNCATED"));
        assert!(status.text.contains("MORE"));
        let footer = layout
            .row(panels::AgentEvidenceRowKind::Footer)
            .expect("footer row");
        assert_eq!(footer.row, 19);
        assert!(footer.text.contains("ESC RETURN"));
        assert!(footer.text.contains("UP/DOWN"));
    }

    #[test]
    fn r3_b3_tiny_viewports_never_overlap_status_or_footer() {
        let text: String = (0..40).map(|i| format!("line {i}\n")).collect();
        for rows in 7u32..=12 {
            let layout = evidence_layout(rows, Some(&text), true, 0);
            let mut seen = std::collections::BTreeSet::new();
            for row in &layout.rows {
                assert!(
                    row.row < rows,
                    "row {} outside {rows}-row viewport",
                    row.row
                );
                assert!(
                    seen.insert(row.row),
                    "overlap at row {} in {rows}-row viewport",
                    row.row
                );
            }
            assert_eq!(layout.footer_row, Some(rows - 2));
            assert!(
                layout.truncated_visible,
                "truncation must survive at {rows} rows"
            );
            assert!(
                layout
                    .row(panels::AgentEvidenceRowKind::Footer)
                    .is_some_and(|row| row.row == rows - 2),
                "footer must survive at {rows} rows"
            );
        }
    }

    #[test]
    fn r3_b4_empty_and_unavailable_output_are_distinct() {
        let empty = evidence_layout(40, Some(""), false, 0);
        assert!(empty.empty_output_visible);
        assert_eq!(
            empty
                .row(panels::AgentEvidenceRowKind::EmptyOutput)
                .map(|row| row.text.as_str()),
            Some("EMPTY OUTPUT")
        );

        let unavailable = evidence_layout(40, None, false, 0);
        assert!(!unavailable.empty_output_visible);
        assert_eq!(
            unavailable
                .row(panels::AgentEvidenceRowKind::Unavailable)
                .map(|row| row.text.as_str()),
            Some("OUTPUT UNAVAILABLE")
        );
    }

    #[test]
    fn r3_b2_scroll_bounds_after_shrink() {
        let store = Store::open_in_memory().unwrap();
        let mut app = make_app(120, 40);
        let long: String = (0..80).map(|i| format!("row {i}\n")).collect();
        let id = append_block(&store, "session-a", "opencode very long", &long, 0, 5);
        observe(&mut app, &store, "session-a", id);
        app.tabs[0].recorder = Some(Recorder::new(store, "session-a"));
        select_index(&mut app, 0);
        press_e(&mut app);
        for _ in 0..100 {
            press_arrow_down(&mut app);
        }
        let old = app.agent_evidence_offset;
        assert!(old > 0);
        app.rows = 60;
        press_arrow_down(&mut app);
        let vp = app.frame_layout().inspector.unwrap();
        let max = panels::agent_evidence_layout(vp.rows, vp.cols, app.agent_evidence.as_ref(), 0)
            .max_offset;
        assert!(
            max < old,
            "precondition: taller Inspector reduces max offset"
        );
        assert!(
            app.agent_evidence_offset <= max,
            "offset {} must clamp to new max {} after resize",
            app.agent_evidence_offset,
            max
        );
    }

    #[test]
    fn r3_b7_layout_rows_are_the_paint_plan() {
        let text: String = (0..12).map(|i| format!("line {i}\n")).collect();
        let layout = evidence_layout(21, Some(&text), true, 0);
        let status = layout
            .row(panels::AgentEvidenceRowKind::Truncated)
            .expect("status");
        let footer = layout
            .row(panels::AgentEvidenceRowKind::Footer)
            .expect("footer");
        assert!(status.row < footer.row);
        assert!(layout.rows.iter().all(|row| row.row < 21 && row.row >= 4));
        assert_eq!(
            layout.rows.last().map(|row| row.kind),
            Some(panels::AgentEvidenceRowKind::Footer)
        );
    }

    #[test]
    fn inspector_header_title_has_positive_top_padding() {
        use zet_gpu::presentation::UI_HEADER;
        use zet_gpu::text::Shaper;

        let mut shaper = Shaper::new(16.0);
        let (_cw, ch) = shaper.cell_px();
        let layout = panels::inspector_header_layout(
            80,
            ch,
            "OBSERVED WORK TIMELINE",
            "CROSS-SESSION / OBSERVED",
        );

        let mut top = i32::MAX;
        let mut bottom = i32::MIN;
        for c in "OBSERVED WORK TIMELINE".chars() {
            let glyph = shaper.rasterize_ui_glyph(
                c,
                UI_HEADER.size_px,
                UI_HEADER.line_height_px,
                UI_HEADER.weight,
                UI_HEADER.family,
            );
            let glyph_top = (layout.title_baseline_px + glyph.offset_y as f32).round() as i32;
            let glyph_bottom = glyph_top + glyph.height as i32;
            top = top.min(glyph_top);
            bottom = bottom.max(glyph_bottom);
        }

        assert!(top >= 5, "title top padding must be positive: {top}");
        assert!(
            bottom <= ch as i32,
            "title must not overflow its row: {bottom} > {ch}"
        );
        assert!(
            layout.mark_left_px as i32 + layout.mark_size_px as i32 + 12
                <= layout.title_left_px as i32,
            "mark and title must stay separated"
        );
    }
    #[test]
    fn mission_state_create_and_cancel() {
        let store = zet_blocks::Store::open_in_memory().unwrap();
        let mut state = MissionState {
            store: Some(store),
            ..MissionState::default()
        };
        state.begin_input();
        state.input = Some("Test Mission".to_string());
        assert!(state.create_from_input());
        assert_eq!(state.missions.len(), 1);
        assert_eq!(state.missions[0].title, "Test Mission");
        assert!(state.input.is_none());
        assert!(!state.create_from_input());
        state.begin_input();
        state.input = Some("Cancelled".to_string());
        state.cancel_input();
        assert_eq!(state.missions.len(), 1);
    }

    #[test]
    fn mission_state_rejects_blank_title() {
        let store = zet_blocks::Store::open_in_memory().unwrap();
        let mut state = MissionState {
            store: Some(store),
            ..MissionState::default()
        };
        state.begin_input();
        state.input = Some("   \u{001b}  ".to_string());
        assert!(!state.create_from_input());
        assert!(state.input_error.is_some());
        assert!(state.missions.is_empty());
    }

    #[test]
    fn mission_state_link_and_unlink_preserves_command() {
        let store = zet_blocks::Store::open_in_memory().unwrap();
        let mission_id = store.create_mission("M", "").unwrap();
        let block = zet_blocks::Block {
            id: 0,
            session: "s1".to_string(),
            command: "echo hi".to_string(),
            output: "hi\n".to_string(),
            exit_status: zet_blocks::ExitStatus::Known(0),
            cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
            command_provenance: zet_blocks::CommandProvenance::Unknown,
            git_branch: zet_blocks::GitBranch::Legacy("topic".into()),
            duration: zet_blocks::Duration::Observed(3),
        };
        let block_id = store.append(&block).unwrap();
        let mut state = MissionState {
            store: Some(store),
            ..MissionState::default()
        };
        state.reload_missions();
        state.select(mission_id);
        assert!(state.links.is_empty());
        let store = state.store.as_ref().unwrap();
        assert!(store
            .link_command(mission_id, block_id, "s1", "user")
            .unwrap());
        state.reload_links();
        assert_eq!(state.links.len(), 1);
        assert!(state.links[0].available);
        assert_eq!(
            state.links[0].git_branch.to_string(),
            "legacy/unverified: topic"
        );
        assert_eq!(state.links[0].command.as_deref(), Some("echo hi"));
        let store = state.store.as_ref().unwrap();
        assert!(store.unlink_command(mission_id, block_id, "s1").unwrap());
        state.reload_links();
        assert!(state.links.is_empty());
        assert!(state
            .store
            .as_ref()
            .unwrap()
            .mission_command_block(block_id, "s1")
            .unwrap()
            .is_some());
    }

    #[test]
    fn mission_state_persists_across_reopen() {
        let path = std::env::temp_dir().join(format!(
            "zet-mission-ui-persist-{}.sqlite",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let mission_id = {
            let store = zet_blocks::Store::open(path.to_str().unwrap()).unwrap();
            let mut state = MissionState {
                store: Some(store),
                ..MissionState::default()
            };
            state.begin_input();
            state.input = Some("Persisted".to_string());
            assert!(state.create_from_input());
            state.selected_id.unwrap()
        };
        let store = zet_blocks::Store::open(path.to_str().unwrap()).unwrap();
        let mut state = MissionState {
            store: Some(store),
            ..MissionState::default()
        };
        state.reload_missions();
        assert!(state.missions.iter().any(|m| m.id == mission_id));
        let _ = std::fs::remove_file(&path);
    }
    #[test]
    fn mission_display_strips_control_sequences() {
        assert_eq!(App::mission_safe_text("a\u{001b}[31mb"), "a[31mb");
        assert_eq!(App::mission_safe_text("plain UTF-8 ✓"), "plain UTF-8 ✓");
    }
}

#[cfg(all(test, feature = "ghostty-vt"))]
mod s2a_window_tests {
    use super::{apply_erase_character, encode_pty_key};
    use crate::terminal_engine::{EngineKind, TerminalEngine};
    use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, NativeKeyCode, PhysicalKey};

    fn key(code: KeyCode) -> PhysicalKey {
        PhysicalKey::Code(code)
    }

    #[test]
    fn legacy_engine_keeps_translate_and_erase_substitution() {
        let mut engine = TerminalEngine::init(EngineKind::ZetTerm).unwrap();
        let empty = ModifiersState::empty();
        let enter = encode_pty_key(
            &mut engine,
            &PhysicalKey::Unidentified(NativeKeyCode::Unidentified),
            &Key::Named(NamedKey::Enter),
            None,
            true,
            false,
            &empty,
        );
        assert_eq!(enter, Some(b"\r".to_vec()));

        let backspace = encode_pty_key(
            &mut engine,
            &key(KeyCode::Backspace),
            &Key::Named(NamedKey::Backspace),
            Some("\x7f"),
            true,
            false,
            &empty,
        );
        assert_eq!(backspace, Some(vec![0x7f]));
        let rewritten = apply_erase_character(engine.is_ghostty(), backspace.unwrap(), 0x08);
        assert_eq!(rewritten, vec![0x08]);
    }

    #[test]
    fn ghostty_bytes_survive_erase_rewrite_unchanged() {
        let mut engine = TerminalEngine::init(EngineKind::Ghostty).unwrap();
        let empty = ModifiersState::empty();
        let backspace = encode_pty_key(
            &mut engine,
            &key(KeyCode::Backspace),
            &Key::Character("x".into()),
            None,
            true,
            false,
            &empty,
        );
        assert_eq!(backspace, Some(vec![0x7f]));
        let kept = apply_erase_character(engine.is_ghostty(), backspace.unwrap(), 0x08);
        assert_eq!(kept, vec![0x7f], "Ghostty-encoded bytes are authoritative");
    }

    #[test]
    fn ghostty_engine_never_uses_legacy_fallback_for_unknown_or_mapped_keys() {
        let mut engine = TerminalEngine::init(EngineKind::Ghostty).unwrap();
        let empty = ModifiersState::empty();
        let unknown = PhysicalKey::Unidentified(NativeKeyCode::Unidentified);
        let enter = Key::Named(NamedKey::Enter);
        assert_eq!(
            encode_pty_key(&mut engine, &unknown, &enter, None, true, false, &empty),
            None,
            "unknown physical Enter must not fall back to legacy carriage return"
        );
        assert_eq!(
            zet_gpu::input::translate(&enter, None, true, &empty),
            Some(b"\r".to_vec())
        );

        let f13 = encode_pty_key(
            &mut engine,
            &key(KeyCode::F13),
            &Key::Character("a".into()),
            None,
            true,
            false,
            &empty,
        );
        assert_eq!(
            f13,
            Some(vec![0x1b, b'[', b'2', b'5', b'~']),
            "physical F13 bytes come from Ghostty, not legacy translation"
        );
        assert_eq!(
            zet_gpu::input::translate(&Key::Character("a".into()), None, true, &empty),
            None
        );
    }
}

#[cfg(test)]
mod p3b3_startup_reported_prompt_red {
    use super::{App, Tab};
    use zet_pty::shell::ShellState;
    use zet_term::Event;

    fn make_tab() -> Tab {
        Tab {
            session: None,
            term: zet_term::Terminal::new(80, 24),
            shell_state: ShellState::new(),
            session_id: 0,
            rx: None,
            dead: false,
            finalized: false,
            engine_error: None,
            test_feed_error_chunk: None,
            test_resize_error: false,
            test_resize_reply_write_error: false,
            test_frame_error: false,
            erase: 127,
            recorder: None,
            ghost: zet_suggest::Ghost::new(zet_blocks::Store::open_in_memory().unwrap()),
            selection: None,
            selecting: false,
            pending_fix: None,
            nl_rx: None,
            nl_wake: false,
            goal_mode: false,
            agent_busy: false,
            agent_rx: None,
            plan_rx: None,
            pending_plan: None,
            exec_req_rx: None,
            exec_res_tx: None,
            exec_pending: None,
            last_journal: Vec::new(),
            undo_rx: None,
            was_alt: false,
            search: super::SearchState {
                on: false,
                query: String::new(),
                matches: Vec::new(),
                current: 0,
                #[cfg(feature = "ghostty-vt")]
                ghostty: super::GhosttySearchState::default(),
            },
            engine: super::TerminalEngine::ZetTerm,
            #[cfg(feature = "ghostty-vt")]
            ghostty_frame: None,
            #[cfg(feature = "ghostty-vt")]
            ghostty_background: None,
            #[cfg(feature = "ghostty-vt")]
            ghostty_cursor_shape: zet_gpu::renderer::GhosttyCursorShape::Block,
        }
    }

    fn make_app(tab: Tab) -> App {
        App {
            window: None,
            renderer: None,
            tabs: vec![tab],
            active: 0,
            shell_name: "bash".to_string(),
            prog: "bash".to_string(),
            hook: None,
            wake: None,
            mods: winit::keyboard::ModifiersState::empty(),
            key_repeat: false,
            cols: 80,
            rows: 24,
            layout: crate::window::layout::LayoutMode::TerminalFocus.layout(),
            focus: super::Focus::Terminal,
            rail_sel: 0,
            chrome: super::panels::ChromeCache::new(),
            inspector_sel: None,
            inspector_sel_id: None,
            inspector_view: super::panels::InspectorView::Session,
            inspector_output: None,
            inspector_output_id: None,
            inspector_output_truncated: false,
            inspector_expanded_id: None,
            inspector_cache: super::panels::InspectorCache::new(),
            agent_observations: zet_agent_observe::AgentObservationStore::new(256),
            agent_inspector_sel: None,
            agent_inspector_sel_id: None,
            agent_inspector_key: None,
            agent_list_offset: 0,
            agent_detail_expanded: false,
            agent_detail_offset: 0,
            agent_evidence_open: false,
            agent_evidence: None,
            agent_evidence_offset: 0,
            evidence_refs: Vec::new(),
            evidence_ref_baselines: Vec::new(),
            evidence_ref_index: 0,
            evidence_ref_cwd: None,
            evidence_ref_root: None,
            evidence_ref_notice: None,
            #[cfg(test)]
            chrome_query_count: 0,
            #[cfg(test)]
            chrome_build_count: 0,
            env_spec: None,
            startup_spec: None,
            known: zet_pty::KnownCommands::from_env(),
            mouse_px: None,
            #[cfg(feature = "ghostty-vt")]
            mouse_pressed: Vec::new(),
            #[cfg(all(test, feature = "ghostty-vt"))]
            test_cell_px: None,
            last_frame: std::time::Instant::now(),
            needs_draw: true,
            perf_t0: None,
            perf_input: None,
            perf_frames: 0,
            cmd_t0: None,
            perf_blocks: 0,
            pending_goal: Some("goal".to_string()),
            welcome: super::welcome::WelcomeIdentity::new(true),
            mission: super::MissionState::default(),
            engine_error: None,
        }
    }

    fn observe(tab: &mut Tab, bodies: &[&str]) {
        for body in bodies {
            tab.shell_state.observe(&Event::Osc {
                code: 133,
                body: (*body).to_string(),
            });
        }
    }

    #[test]
    fn pending_goal_eligible_after_synthetic_d_a_b() {
        let mut tab = make_tab();
        observe(&mut tab, &["D;0", "A", "B"]);
        let app = make_app(tab);
        assert!(app.shell_reported_prompt(), "D/A/B must be ready");
    }

    #[test]
    fn pending_goal_not_eligible_after_c() {
        let mut tab = make_tab();
        observe(&mut tab, &["D;0", "A", "B", "C"]);
        let app = make_app(tab);
        assert!(!app.shell_reported_prompt(), "C must not be ready");
    }

    #[test]
    fn pending_goal_not_eligible_for_unobserved_prompt() {
        let tab = make_tab();
        let app = make_app(tab);
        assert!(
            !app.shell_reported_prompt(),
            "unobserved prompt must not be ready"
        );
    }

    #[test]
    fn pending_goal_not_eligible_for_dead_tab() {
        let mut tab = make_tab();
        observe(&mut tab, &["D;0", "A", "B"]);
        tab.dead = true;
        let app = make_app(tab);
        assert!(!app.shell_reported_prompt(), "dead tab must not be ready");
    }

    #[test]
    fn frontend_phase_distinguishes_input_from_ready_prompt() {
        let mut tab = make_tab();
        observe(&mut tab, &["D;0", "A", "B"]);
        assert_eq!(tab.shell_state.phase(), zet_pty::shell::Phase::Input);
        assert!(tab.shell_state.reported_prompt());
        let app = make_app(tab);
        assert!(app.shell_reported_prompt());
    }

    #[test]
    fn pending_goal_eligible_after_real_bash_d_a_b() {
        use zet_pty::shell::ShellState;
        use zet_pty::Session;
        use zet_term::Terminal;

        let hook = format!(
            "{}/../../shell/zet-integration.bash",
            env!("CARGO_MANIFEST_DIR")
        );
        let mut s = Session::spawn("bash", &["--norc", "-i"], 80, 24).unwrap();
        let mut reader = s.clone_reader().unwrap();
        s.write_all(format!("source {hook}\n").as_bytes()).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(1));
        let handle = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = reader.read_to_end(&mut buf);
            buf
        });
        std::thread::sleep(std::time::Duration::from_secs(2));
        s.shutdown();
        let out = handle.join().unwrap();

        let mut term = Terminal::new(80, 24);
        let mut engine = crate::terminal_engine::TerminalEngine::ZetTerm;
        let _ = engine.feed(&out, &mut term);
        let events = term.drain_events();
        let mut shell_state = ShellState::new();
        for e in &events {
            shell_state.observe(e);
        }

        let mut saw_d = false;
        let mut saw_a = false;
        let mut saw_b = false;
        for e in &events {
            if let zet_term::Event::Osc { code: 133, body } = e {
                if body.starts_with("D") {
                    saw_d = true;
                }
                if body == "A" {
                    saw_a = true;
                }
                if body == "B" {
                    saw_b = true;
                }
            }
        }
        assert!(
            saw_d && saw_a && saw_b,
            "missing D/A/B stream; events={events:?}"
        );
        assert!(shell_state.ready(), "shell not ready after D/A/B");

        let mut tab = make_tab();
        tab.shell_state = shell_state;
        tab.dead = false;
        let app = make_app(tab);
        assert!(
            app.shell_reported_prompt(),
            "real bash D/A/B must be eligible"
        );
    }

    #[test]
    fn pending_goal_eligible_after_real_zsh_d_a_b() {
        use std::io::Read;
        use std::process::Command;
        if Command::new("zsh").arg("--version").output().is_err() {
            eprintln!("skipping: zsh not installed");
            return;
        }
        use std::time::Duration;
        use zet_pty::shell::ShellState;
        use zet_pty::Session;
        use zet_term::Terminal;

        let hook = format!(
            "{}/../../shell/zet-integration.zsh",
            env!("CARGO_MANIFEST_DIR")
        );
        let zdotdir = std::env::temp_dir().join(format!(
            "zet-zsh-real-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&zdotdir);
        std::fs::create_dir_all(&zdotdir).unwrap();
        std::fs::write(zdotdir.join(".zshrc"), format!("source {hook}\n")).unwrap();
        let zdotdir_arg = format!("ZDOTDIR={}", zdotdir.display());

        let mut s = Session::spawn("env", &[&zdotdir_arg, "zsh", "-d", "-i"], 80, 24).unwrap();
        s.write_all(b"true\n").unwrap();

        let mut reader = s.clone_reader().unwrap();
        let handle = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = reader.read_to_end(&mut buf);
            buf
        });
        std::thread::sleep(Duration::from_secs(2));
        s.shutdown();
        let out = handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&zdotdir);

        let mut term = Terminal::new(80, 24);
        let mut engine = crate::terminal_engine::TerminalEngine::ZetTerm;
        let _ = engine.feed(&out, &mut term);
        let events = term.drain_events();
        let mut shell_state = ShellState::new();
        for e in &events {
            shell_state.observe(e);
        }

        let mut saw_d = false;
        let mut saw_a = false;
        let mut saw_b = false;
        for e in &events {
            if let zet_term::Event::Osc { code: 133, body } = e {
                if body.starts_with("D") {
                    saw_d = true;
                }
                if body == "A" {
                    saw_a = true;
                }
                if body == "B" {
                    saw_b = true;
                }
            }
        }
        assert!(
            saw_d && saw_a && saw_b,
            "missing D/A/B stream; events={events:?}"
        );
        assert!(shell_state.ready(), "shell not ready after D/A/B");

        let mut tab = make_tab();
        tab.shell_state = shell_state;
        tab.dead = false;
        let app = make_app(tab);
        assert!(
            app.shell_reported_prompt(),
            "real zsh D/A/B must be eligible"
        );
    }
}

#[cfg(test)]
mod p3b3_title_precedence_red {
    use super::window_title;
    use zet_pty::shell::ShellState;
    use zet_term::Event;

    fn state_with(body: &str) -> ShellState {
        let mut st = ShellState::new();
        st.observe(&Event::Osc {
            code: 133,
            body: body.to_string(),
        });
        st
    }

    #[test]
    fn dead_with_prior_known_nonzero_title_is_exited() {
        let st = state_with("D;7");
        assert_eq!(
            window_title("bash", true, false, false, 1, 0, &st),
            "ZET — bash (exited)"
        );
    }

    #[test]
    fn dead_with_prior_unknown_title_is_exited() {
        let st = state_with("D");
        assert_eq!(
            window_title("bash", true, false, false, 1, 0, &st),
            "ZET — bash (exited)"
        );
    }

    #[test]
    fn dead_with_no_marker_title_is_exited() {
        let st = ShellState::new();
        assert_eq!(
            window_title("bash", true, false, false, 1, 0, &st),
            "ZET — bash (exited)"
        );
    }

    #[test]
    fn alive_known_nonzero_title_carries_exit() {
        let st = state_with("D;7");
        assert_eq!(
            window_title("bash", false, false, false, 1, 0, &st),
            "ZET — bash (exit 7)"
        );
    }

    #[test]
    fn alive_codeless_completion_title_is_plain() {
        let st = state_with("D");
        assert_eq!(
            window_title("bash", false, false, false, 1, 0, &st),
            "ZET — bash"
        );
    }

    #[test]
    fn after_new_command_clears_title_is_plain() {
        let mut st = state_with("D;7");
        st.observe(&Event::Osc {
            code: 133,
            body: "B".to_string(),
        });
        assert_eq!(
            window_title("bash", false, false, false, 1, 0, &st),
            "ZET — bash"
        );
    }

    #[test]
    fn process_death_is_not_shell_completion() {
        let st = state_with("D;0");
        // Death must not be treated as a successful D result.
        assert_eq!(
            window_title("bash", true, false, false, 1, 0, &st),
            "ZET — bash (exited)"
        );
        assert_ne!(
            window_title("bash", true, false, false, 1, 0, &st),
            "ZET — bash (exit 0)"
        );
    }
}

#[cfg(test)]
mod p3b3_unsupported_shell_fallback_red {
    #[test]
    fn unsupported_shell_has_explicit_no_hook_fallback() {
        let (prog, hook) = super::shell_program_for(Some("/bin/sh"));
        assert_eq!(prog, "/bin/sh");
        assert!(hook.is_none(), "unsupported shell must not imply a hook");
    }
}
