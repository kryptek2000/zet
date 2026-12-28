//! One authority for a tab's live PTY stream.
//!
//! ## Authority boundary (P3-B3-A4-S1-F1)
//!
//! A tab has exactly one live terminal engine. `zet-term` is the default and
//! the only engine a default build can run. `libghostty-vt` is an
//! experimental engine that must be requested explicitly by name
//! ([`ENGINE_ENV`]) and only exists in a build with the `ghostty-vt` feature.
//!
//! | Concern | `zet-term` mode | `ghostty` mode |
//! |---|---|---|
//! | PTY chunk consumption | `zet-term` | `libghostty-vt` |
//! | Query responses written to the PTY | `zet-term` | `libghostty-vt` (via its write-PTY callback) |
//! | Rendered frame | `zet-term` grid | Ghostty render state |
//! | Primary-screen wheel scrolling | `zet-term` scrollback | Ghostty `ghostty_terminal_scroll_viewport` |
//! | Recorder / shell state | `zet-term` | `zet-term`, as a passive observer |
//! | Selection and clipboard copy | `zet-term` grid selection | Ghostty terminal-owned selection via pinned selection gesture/formatter APIs; observer selection/copy text is never used or presented |
//! | Search, search highlights | `zet-term` | UI still temporarily unavailable: observer-backed search is never used or presented; a private S2C4 Ghostty search adapter exists but is not wired to UI |
//!
//! In `ghostty` mode the `zet-term` grid still receives every chunk because
//! the command recorder and shell-state machine read OSC 133 markers and row
//! text from it, but its query responses are discarded: only one engine may
//! answer the program on the other end of the PTY. Selection is resolved once
//! per tab and never changes at runtime, so a run can never be half one engine
//! and half the other. Scrollback navigation uses Ghostty's authoritative
//! viewport, selection and clipboard copy use the terminal-owned Ghostty
//! selection and formatter, and observer-backed search interactions are
//! withheld until Ghostty-native replacements land; `zet-term` retains its
//! grid behavior.
//!
//! An explicit `ghostty` request that cannot be honoured is an error. It is
//! never silently demoted to `zet-term`.

use zet_gpu::renderer::{GhosttyCursorShape, GhosttyFrame, GhosttyRichFrame};
use zet_term::Terminal;

#[cfg(feature = "ghostty-vt")]
use crate::ghostty::{
    GhosttyError, GhosttyTerminal, SearchMatchSpans, SearchProgress, SearchSnapshot, SearchStatus,
};

/// Environment variable that selects the tab's live terminal engine.
pub const ENGINE_ENV: &str = "ZET_TERMINAL_ENGINE";

/// The default engine: the in-tree `zet-term` grid.
pub const ZET_TERM: &str = "zet-term";

/// The experimental engine: `libghostty-vt`.
pub const GHOSTTY: &str = "ghostty";

/// A terminal engine this build can run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineKind {
    ZetTerm,
    Ghostty,
}

impl EngineKind {
    /// The exact token accepted by [`ENGINE_ENV`].
    pub fn as_str(self) -> &'static str {
        match self {
            EngineKind::ZetTerm => ZET_TERM,
            EngineKind::Ghostty => GHOSTTY,
        }
    }
}

/// Why an engine could not be selected or kept running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineError {
    /// `ZET_TERMINAL_ENGINE` names something this build does not know.
    UnknownSelection(String),
    /// `ghostty` was requested but this binary was built without the feature.
    FeatureDisabled,
    /// The Ghostty engine could not be created.
    Init(String),
    /// A running Ghostty engine failed; there is no legacy fallback.
    Runtime(String),
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EngineError::UnknownSelection(value) => write!(
                f,
                "unknown {ENGINE_ENV}={value:?}: want {ZET_TERM:?} or {GHOSTTY:?}"
            ),
            EngineError::FeatureDisabled => write!(
                f,
                "{ENGINE_ENV}={GHOSTTY:?} needs a binary built with --features ghostty-vt"
            ),
            EngineError::Init(why) => write!(f, "ghostty engine did not start: {why}"),
            EngineError::Runtime(why) => write!(
                f,
                "ghostty engine stopped ({why}); zet has no silent fallback to {ZET_TERM}"
            ),
        }
    }
}

impl std::error::Error for EngineError {}

/// Resolve an explicit selection value. `None` and the empty string mean the
/// default engine, so an unset variable can never be mistaken for a request.
pub fn parse_selection(value: Option<&str>) -> Result<EngineKind, EngineError> {
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(EngineKind::ZetTerm),
        Some(ZET_TERM) => Ok(EngineKind::ZetTerm),
        Some(GHOSTTY) => Ok(EngineKind::Ghostty),
        Some(other) => Err(EngineError::UnknownSelection(other.to_string())),
    }
}

fn parse_env_value(value: Result<String, std::env::VarError>) -> Result<EngineKind, EngineError> {
    match value {
        Ok(value) => parse_selection(Some(&value)),
        Err(std::env::VarError::NotPresent) => parse_selection(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(EngineError::UnknownSelection(
            "<non-UTF-8 value>".to_string(),
        )),
    }
}

/// Read [`ENGINE_ENV`] from the process environment.
pub fn select_from_env() -> Result<EngineKind, EngineError> {
    parse_env_value(std::env::var(ENGINE_ENV))
}

/// The running engine of one tab.
#[derive(Debug)]
pub enum TerminalEngine {
    /// `zet-term` is the only engine: it renders and answers queries.
    ZetTerm,
    /// Ghostty owns the terminal state, the rendered frame, and every query
    /// response. The `zet-term` grid is a passive observer (see the module
    /// docs), never a responder.
    #[cfg(feature = "ghostty-vt")]
    Ghostty(GhosttyTerminal),
}

impl TerminalEngine {
    /// Build the engine a selection names, or fail loudly.
    pub fn init(kind: EngineKind) -> Result<Self, EngineError> {
        match kind {
            EngineKind::ZetTerm => Ok(TerminalEngine::ZetTerm),
            EngineKind::Ghostty => {
                #[cfg(feature = "ghostty-vt")]
                {
                    init_ghostty_with(|| GhosttyTerminal::new(80, 24))
                }
                #[cfg(not(feature = "ghostty-vt"))]
                {
                    Err(EngineError::FeatureDisabled)
                }
            }
        }
    }

    /// The engine in use.
    pub fn kind(&self) -> EngineKind {
        match self {
            TerminalEngine::ZetTerm => EngineKind::ZetTerm,
            #[cfg(feature = "ghostty-vt")]
            TerminalEngine::Ghostty(_) => EngineKind::Ghostty,
        }
    }

    /// Whether Ghostty owns this tab's terminal state.
    pub fn is_ghostty(&self) -> bool {
        self.kind() == EngineKind::Ghostty
    }

    /// Feed one PTY chunk, returning the byte strings that must be written
    /// back to the PTY, in the order the terminal produced them.
    pub fn feed(
        &mut self,
        chunk: &[u8],
        observer: &mut Terminal,
    ) -> Result<Vec<Vec<u8>>, EngineError> {
        self.feed_with_observation(chunk, observer, None)
    }

    pub fn feed_with_observation(
        &mut self,
        chunk: &[u8],
        observer: &mut Terminal,
        observed: Option<std::time::Instant>,
    ) -> Result<Vec<Vec<u8>>, EngineError> {
        match self {
            TerminalEngine::ZetTerm => {
                observer.feed_observed(chunk, observed);
                Ok(observer.drain_responses())
            }
            #[cfg(feature = "ghostty-vt")]
            TerminalEngine::Ghostty(ghostty) => {
                observer.feed_observed(chunk, observed);
                let _ = observer.drain_responses();
                ghostty.feed(chunk);
                let overflowed = ghostty.reply_overflowed();
                let replies = ghostty.take_replies();
                if overflowed {
                    return Err(EngineError::Runtime(
                        "ghostty per-feed reply budget exceeded".to_string(),
                    ));
                }
                Ok(replies)
            }
        }
    }

    /// Resize the engine. The `zet-term` observer is resized by the caller
    /// for both modes; this only touches the authoritative engine.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), EngineError> {
        match self {
            TerminalEngine::ZetTerm => {
                // The caller resizes the observer grid itself; this engine
                // has no second surface to keep in step.
                let _ = (cols, rows);
                Ok(())
            }
            #[cfg(feature = "ghostty-vt")]
            TerminalEngine::Ghostty(ghostty) => ghostty
                .resize(cols, rows)
                .map_err(|e: GhosttyError| EngineError::Runtime(e.to_string())),
        }
    }

    /// Take replies generated by a non-feed operation such as resize.
    pub fn take_replies(&mut self) -> Result<Vec<Vec<u8>>, EngineError> {
        match self {
            TerminalEngine::ZetTerm => Ok(Vec::new()),
            #[cfg(feature = "ghostty-vt")]
            TerminalEngine::Ghostty(ghostty) => {
                let overflowed = ghostty.reply_overflowed();
                let replies = ghostty.take_replies();
                if overflowed {
                    return Err(EngineError::Runtime(
                        "ghostty per-operation reply budget exceeded".to_string(),
                    ));
                }
                Ok(replies)
            }
        }
    }

    /// Ghostty mode has no authoritative bracketed-paste query yet. Fail
    /// closed for multiline clipboard input rather than executing pasted lines.
    pub fn allows_paste(&self, text: &str) -> bool {
        match self {
            TerminalEngine::ZetTerm => {
                let _ = text;
                true
            }
            #[cfg(feature = "ghostty-vt")]
            TerminalEngine::Ghostty(ghostty) => {
                if text.contains(['\n', '\r']) {
                    ghostty.try_bracketed_paste_mode().unwrap_or(false)
                } else {
                    true
                }
            }
        }
    }
    /// Terminal-mode-dependent input state must come from the authority.
    /// Ghostty mode deliberately disables mode-sensitive legacy input until
    /// the corresponding Ghostty queries are implemented.
    #[cfg(feature = "ghostty-vt")]
    pub fn paste_encode(
        &mut self,
        text: &str,
        bracketed: bool,
    ) -> Result<Vec<u8>, crate::ghostty::GhosttyError> {
        match self {
            TerminalEngine::ZetTerm => Ok(zet_gpu::input::paste_wrapped(text, bracketed)),
            TerminalEngine::Ghostty(ghostty) => ghostty.paste_encode(text, bracketed),
        }
    }

    /// Produce the authoritative paste bytes for this engine, or `Ok(None)`
    /// when multiline paste must be rejected because authoritative mode 2004
    /// is off. Any mode-query or paste-encoder error is returned so callers
    /// fail closed instead of guessing a bracketed state.
    #[cfg(feature = "ghostty-vt")]
    pub fn try_paste(
        &self,
        text: &str,
        observer: &Terminal,
    ) -> Result<Option<Vec<u8>>, crate::ghostty::GhosttyError> {
        match self {
            TerminalEngine::ZetTerm => Ok(Some(zet_gpu::input::paste_wrapped(
                text,
                observer.bracketed_paste(),
            ))),
            TerminalEngine::Ghostty(ghostty) => {
                let bracketed = ghostty.try_bracketed_paste_mode()?;
                if text.contains(['\n', '\r']) && !bracketed {
                    return Ok(None);
                }
                ghostty.paste_encode(text, bracketed).map(Some)
            }
        }
    }

    pub fn bracketed_paste(&self, observer: &Terminal) -> bool {
        match self {
            TerminalEngine::ZetTerm => observer.bracketed_paste(),
            #[cfg(feature = "ghostty-vt")]
            TerminalEngine::Ghostty(ghostty) => ghostty.bracketed_paste_mode(),
        }
    }

    /// Encode a key event through the authority. Ghostty uses its key
    /// encoder; zet-term callers continue to use the shared translator.
    #[cfg(feature = "ghostty-vt")]
    pub fn encode_key(
        &mut self,
        logical: &winit::keyboard::Key,
        physical: &winit::keyboard::PhysicalKey,
        text: Option<&str>,
        pressed: bool,
        repeat: bool,
        mods: &winit::keyboard::ModifiersState,
    ) -> Result<crate::ghostty::KeyEncodeOutcome, crate::ghostty::GhosttyError> {
        let _ = logical;
        match self {
            TerminalEngine::ZetTerm => Ok(crate::ghostty::KeyEncodeOutcome::NoOutput),
            TerminalEngine::Ghostty(ghostty) => {
                ghostty.encode_key(physical, text, pressed, repeat, mods)
            }
        }
    }

    /// Return mouse-reporting state only for the legacy `zet-term` tuple.
    /// `None` means the caller must not synthesize legacy PTY input; Ghostty
    /// authoritative reporting goes through [`Self::encode_mouse`] instead of
    /// guessing a mode/format tuple from lossy queries.
    pub fn mouse_state(&self, observer: &Terminal) -> Option<(u16, bool, bool)> {
        match self {
            TerminalEngine::ZetTerm => Some((
                observer.mouse_mode(),
                observer.mouse_sgr(),
                observer.alt_active(),
            )),
            #[cfg(feature = "ghostty-vt")]
            TerminalEngine::Ghostty(_) => None,
        }
    }

    /// Whether the active screen is the alternate screen, queried from the
    /// authoritative engine. Ghostty query failure is returned as an error
    /// (unknown state), never mapped to the primary screen.
    pub fn alt_active(&self, observer: &Terminal) -> Result<bool, EngineError> {
        match self {
            TerminalEngine::ZetTerm => Ok(observer.alt_active()),
            #[cfg(feature = "ghostty-vt")]
            TerminalEngine::Ghostty(ghostty) => ghostty
                .active_screen_alternate()
                .map_err(|e: GhosttyError| EngineError::Runtime(e.to_string())),
        }
    }

    /// Encode a mouse event through the Ghostty authority. `zet-term` has no
    /// Ghostty mouse encoder and yields no bytes; callers only use this path
    /// when [`Self::is_ghostty`] is true.
    #[cfg(feature = "ghostty-vt")]
    pub fn encode_mouse(
        &mut self,
        input: crate::ghostty::MouseInput,
    ) -> Result<Option<Vec<u8>>, crate::ghostty::GhosttyError> {
        match self {
            TerminalEngine::ZetTerm => Ok(None),
            TerminalEngine::Ghostty(ghostty) => ghostty.encode_mouse(input),
        }
    }

    /// Scroll the authoritative Ghostty viewport by a signed row delta.
    /// `zet-term` keeps its own observer scrolling in the window path; callers
    /// only use this for Ghostty mode. FFI errors propagate so callers fail
    /// closed instead of synthesizing a fallback scroll.
    #[cfg(feature = "ghostty-vt")]
    pub fn scroll_viewport(&mut self, delta: isize) -> Result<(), crate::ghostty::GhosttyError> {
        match self {
            TerminalEngine::ZetTerm => Ok(()),
            TerminalEngine::Ghostty(ghostty) => ghostty.scroll_viewport(delta),
        }
    }

    /// Begin a Ghostty-owned selection gesture from a viewport-local pointer.
    /// `Ok(false)` means no gesture started and any stale selection was cleared.
    #[cfg(feature = "ghostty-vt")]
    pub(crate) fn begin_selection(
        &mut self,
        x: f64,
        y: f64,
        geometry: crate::ghostty::MouseGeometry,
    ) -> Result<bool, crate::ghostty::GhosttyError> {
        match self {
            TerminalEngine::ZetTerm => Ok(false),
            TerminalEngine::Ghostty(ghostty) => ghostty.begin_selection(x, y, geometry),
        }
    }

    /// Extend the authoritative Ghostty selection gesture.
    #[cfg(feature = "ghostty-vt")]
    pub(crate) fn update_selection(
        &mut self,
        x: f64,
        y: f64,
        geometry: crate::ghostty::MouseGeometry,
    ) -> Result<(), crate::ghostty::GhosttyError> {
        match self {
            TerminalEngine::ZetTerm => Ok(()),
            TerminalEngine::Ghostty(ghostty) => ghostty.update_selection(x, y, geometry),
        }
    }

    /// Finish the authoritative Ghostty selection gesture.
    #[cfg(feature = "ghostty-vt")]
    pub(crate) fn end_selection(
        &mut self,
        position: Option<(f64, f64)>,
        geometry: Option<crate::ghostty::MouseGeometry>,
    ) -> Result<(), crate::ghostty::GhosttyError> {
        match self {
            TerminalEngine::ZetTerm => Ok(()),
            TerminalEngine::Ghostty(ghostty) => ghostty.end_selection(position, geometry),
        }
    }

    /// Clear the authoritative Ghostty selection and reset gesture state.
    #[cfg(feature = "ghostty-vt")]
    pub(crate) fn clear_selection(&mut self) -> Result<(), crate::ghostty::GhosttyError> {
        match self {
            TerminalEngine::ZetTerm => Ok(()),
            TerminalEngine::Ghostty(ghostty) => ghostty.clear_selection(),
        }
    }

    /// Select all content on the authoritative Ghostty screen/scrollback.
    #[cfg(feature = "ghostty-vt")]
    pub(crate) fn select_all(&mut self) -> Result<(), crate::ghostty::GhosttyError> {
        match self {
            TerminalEngine::ZetTerm => Ok(()),
            TerminalEngine::Ghostty(ghostty) => ghostty.select_all(),
        }
    }

    /// Format the active Ghostty selection for clipboard copy.
    #[cfg(feature = "ghostty-vt")]
    pub(crate) fn copy_selection_text(
        &mut self,
    ) -> Result<Option<String>, crate::ghostty::GhosttyError> {
        match self {
            TerminalEngine::ZetTerm => Ok(None),
            TerminalEngine::Ghostty(ghostty) => ghostty.copy_selection_text(),
        }
    }

    /// Query the Ghostty authority for mouse tracking state.
    #[cfg(feature = "ghostty-vt")]
    pub fn mouse_tracking_active(&self) -> Result<bool, crate::ghostty::GhosttyError> {
        match self {
            TerminalEngine::ZetTerm => Ok(false),
            TerminalEngine::Ghostty(ghostty) => ghostty.mouse_tracking_active(),
        }
    }
    /// The authoritative frame, when the engine renders one.
    pub fn frame(&mut self) -> Result<Option<GhosttyFrame>, EngineError> {
        match self {
            TerminalEngine::ZetTerm => Ok(None),
            #[cfg(feature = "ghostty-vt")]
            TerminalEngine::Ghostty(ghostty) => ghostty
                .frame()
                .map(Some)
                .map_err(|e: GhosttyError| EngineError::Runtime(e.to_string())),
        }
    }

    /// The authoritative frame together with its current default/override
    /// background when the engine owns one. `zet-term` keeps its own theme
    /// rendering and returns `None`; Ghostty returns the terminal background
    /// decoded to linear light alongside the same frame snapshot.
    pub fn frame_with_background(
        &mut self,
    ) -> Result<Option<(GhosttyFrame, zet_gpu::quad::Rgba)>, EngineError> {
        match self {
            TerminalEngine::ZetTerm => Ok(None),
            #[cfg(feature = "ghostty-vt")]
            TerminalEngine::Ghostty(ghostty) => ghostty
                .frame_with_background()
                .map(Some)
                .map_err(|e: GhosttyError| EngineError::Runtime(e.to_string())),
        }
    }

    /// Physical-cell rich frame with full grapheme clusters and wide tags.
    /// `zet-term` has no second surface and returns `None`; only the
    /// experimental Ghostty engine supplies this snapshot. This legacy method
    /// stays a two-value wrapper; shape-aware callers use
    /// [`Self::frame_rich_snapshot_with_background`].
    pub fn frame_rich_with_background(
        &mut self,
    ) -> Result<Option<(GhosttyRichFrame, zet_gpu::quad::Rgba)>, EngineError> {
        Ok(self
            .frame_rich_snapshot_with_background()?
            .map(|(frame, background, _shape)| (frame, background)))
    }

    /// Additive rich snapshot carrying the cursor shape atomically with the
    /// frame and background. `zet-term` returns `None`; only the experimental
    /// Ghostty engine supplies this snapshot.
    pub fn frame_rich_snapshot_with_background(
        &mut self,
    ) -> Result<Option<(GhosttyRichFrame, zet_gpu::quad::Rgba, GhosttyCursorShape)>, EngineError>
    {
        match self {
            TerminalEngine::ZetTerm => Ok(None),
            #[cfg(feature = "ghostty-vt")]
            TerminalEngine::Ghostty(ghostty) => ghostty
                .frame_rich_snapshot_with_background()
                .map(Some)
                .map_err(|e: GhosttyError| EngineError::Runtime(e.to_string())),
        }
    }
}

/// S2C4 adapter-only search forwarding. The window keeps its Ghostty-mode
/// suppression until a separately approved UI slice; these wrappers only make
/// the private Ghostty search adapter reachable through the engine for
/// ownership tests and that later wiring. Default `zet-term` behavior is
/// unchanged (no Ghostty search is created or consulted).
#[cfg(feature = "ghostty-vt")]
#[allow(dead_code)]
impl TerminalEngine {
    pub(crate) fn search_set_needle(&mut self, needle: &str) -> Result<(), GhosttyError> {
        match self {
            TerminalEngine::ZetTerm => Ok(()),
            TerminalEngine::Ghostty(ghostty) => ghostty.search_set_needle(needle),
        }
    }

    pub(crate) fn search_feed(&mut self) -> Result<Option<SearchStatus>, GhosttyError> {
        match self {
            TerminalEngine::ZetTerm => Ok(None),
            TerminalEngine::Ghostty(ghostty) => ghostty.search_feed().map(Some),
        }
    }

    pub(crate) fn search_tick(&mut self) -> Result<Option<SearchStatus>, GhosttyError> {
        match self {
            TerminalEngine::ZetTerm => Ok(None),
            TerminalEngine::Ghostty(ghostty) => ghostty.search_tick().map(Some),
        }
    }

    pub(crate) fn search_step(
        &mut self,
        budget: usize,
    ) -> Result<Option<SearchProgress>, GhosttyError> {
        match self {
            TerminalEngine::ZetTerm => Ok(None),
            TerminalEngine::Ghostty(ghostty) => ghostty.search_step(budget).map(Some),
        }
    }

    pub(crate) fn search_progress(&mut self) -> Result<Option<SearchProgress>, GhosttyError> {
        match self {
            TerminalEngine::ZetTerm => Ok(None),
            TerminalEngine::Ghostty(ghostty) => ghostty.search_progress().map(Some),
        }
    }

    pub(crate) fn search_select_next(&mut self) -> Result<Option<usize>, GhosttyError> {
        match self {
            TerminalEngine::ZetTerm => Ok(None),
            TerminalEngine::Ghostty(ghostty) => ghostty.search_select_next(),
        }
    }

    pub(crate) fn search_select_prev(&mut self) -> Result<Option<usize>, GhosttyError> {
        match self {
            TerminalEngine::ZetTerm => Ok(None),
            TerminalEngine::Ghostty(ghostty) => ghostty.search_select_prev(),
        }
    }

    pub(crate) fn search_selected_span(
        &mut self,
        cols: u16,
        rows: u16,
    ) -> Result<SearchSnapshot<Option<SearchMatchSpans>>, GhosttyError> {
        match self {
            TerminalEngine::ZetTerm => Ok(SearchSnapshot::Stale),
            TerminalEngine::Ghostty(ghostty) => ghostty.search_selected_span(cols, rows),
        }
    }

    pub(crate) fn search_viewport_spans(
        &mut self,
        cols: u16,
        rows: u16,
    ) -> Result<SearchSnapshot<Vec<SearchMatchSpans>>, GhosttyError> {
        match self {
            TerminalEngine::ZetTerm => Ok(SearchSnapshot::Stale),
            TerminalEngine::Ghostty(ghostty) => ghostty.search_viewport_spans(cols, rows),
        }
    }
}

#[cfg(feature = "ghostty-vt")]
fn init_ghostty_with<F>(ghostty: F) -> Result<TerminalEngine, EngineError>
where
    F: FnOnce() -> Result<GhosttyTerminal, GhosttyError>,
{
    ghostty()
        .map(TerminalEngine::Ghostty)
        .map_err(|e| EngineError::Init(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt;

    #[cfg(feature = "ghostty-vt")]
    fn press_mouse_input(
        action: crate::ghostty::MouseAction,
        button: crate::ghostty::MouseButton,
        mods: winit::keyboard::ModifiersState,
        geometry: crate::ghostty::MouseGeometry,
    ) -> crate::ghostty::MouseInput {
        crate::ghostty::MouseInput {
            action,
            button: Some(button),
            mods,
            x: 0.0,
            y: 0.0,
            geometry,
            any_button_pressed: true,
        }
    }

    /// The default (unset) selection is the in-tree engine.
    #[test]
    fn unset_selection_is_zet_term() {
        assert_eq!(parse_selection(None).unwrap(), EngineKind::ZetTerm);
    }

    /// An empty value is "unset", not a request for anything else.
    #[test]
    fn empty_selection_is_zet_term() {
        assert_eq!(parse_selection(Some("")).unwrap(), EngineKind::ZetTerm);
        assert_eq!(parse_selection(Some("  ")).unwrap(), EngineKind::ZetTerm);
    }

    #[test]
    fn explicit_zet_term_is_accepted() {
        assert_eq!(
            parse_selection(Some(ZET_TERM)).unwrap(),
            EngineKind::ZetTerm
        );
    }

    #[test]
    fn explicit_ghostty_is_accepted_by_the_parser() {
        assert_eq!(parse_selection(Some(GHOSTTY)).unwrap(), EngineKind::Ghostty);
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_selection_fails_loudly() {
        let err = parse_env_value(Err(std::env::VarError::NotUnicode(
            std::ffi::OsString::from_vec(vec![0xff]),
        )))
        .unwrap_err();
        assert!(matches!(err, EngineError::UnknownSelection(_)));
        assert!(err.to_string().contains("non-UTF-8"), "{err}");
    }
    /// A typo must not quietly mean "default".
    #[test]
    fn unknown_selection_fails_loudly() {
        let err = parse_selection(Some("ghosttyy")).unwrap_err();
        assert_eq!(err, EngineError::UnknownSelection("ghosttyy".to_string()));
        let text = err.to_string();
        assert!(text.contains("ghosttyy"), "{text}");
        assert!(text.contains(ENGINE_ENV), "{text}");
    }

    /// Without the feature there is no Ghostty to fall back from *or* to:
    /// asking for it is an error, never a legacy run.
    #[cfg(not(feature = "ghostty-vt"))]
    #[test]
    fn ghostty_without_the_feature_fails_loudly() {
        let err = TerminalEngine::init(EngineKind::Ghostty).unwrap_err();
        assert_eq!(err, EngineError::FeatureDisabled);
        assert!(err.to_string().contains("ghostty-vt"), "{err}");
    }

    /// The default engine keeps the historical response routing: a zet-term
    /// query is answered by zet-term.
    #[test]
    fn default_engine_answers_from_zet_term() {
        let mut engine = TerminalEngine::init(EngineKind::ZetTerm).unwrap();
        let mut observer = Terminal::new(80, 24);
        let replies = engine.feed(b"\x1b[5n", &mut observer).unwrap();
        assert_eq!(replies, vec![b"\x1b[0n".to_vec()]);
        // Drained by the engine: the caller never sees a second copy.
        assert!(observer.drain_responses().is_empty());
    }

    /// One authority: in default mode there is no second engine and no frame.
    #[test]
    fn default_engine_has_no_ghostty_side() {
        let mut engine = TerminalEngine::init(EngineKind::ZetTerm).unwrap();
        assert_eq!(engine.kind(), EngineKind::ZetTerm);
        assert!(!engine.is_ghostty());
        assert!(engine.frame().unwrap().is_none());
        assert!(engine.resize(120, 40).is_ok());
    }

    /// The rich frame path is Ghostty-only; zet-term keeps its own grid path.
    #[test]
    fn rich_frame_engine_method_keeps_default_boundary_and_exposes_clusters() {
        let mut legacy = TerminalEngine::init(EngineKind::ZetTerm).unwrap();
        assert!(legacy.frame_rich_with_background().unwrap().is_none());
        #[cfg(feature = "ghostty-vt")]
        {
            let mut engine = init_ghostty_with(|| GhosttyTerminal::new(6, 2)).unwrap();
            let mut observer = Terminal::new(6, 2);
            engine.feed("e\u{301}界".as_bytes(), &mut observer).unwrap();
            let (frame, background) = engine
                .frame_rich_with_background()
                .unwrap()
                .expect("Ghostty rich frame");
            assert_eq!(background, zet_gpu::quad::Rgba::from_hex(0x080C14));
            let combined = frame.cell(0, 0).unwrap();
            assert_eq!(
                combined.grapheme.codepoints().collect::<Vec<_>>(),
                vec!['e' as u32, 0x301]
            );
            let lead = frame.cell(1, 0).unwrap();
            assert_eq!(lead.wide, crate::ghostty::GhosttyCellWide::Wide);
            assert_eq!(lead.ch, '界');
            let tail = frame.cell(2, 0).unwrap();
            assert_eq!(tail.wide, crate::ghostty::GhosttyCellWide::SpacerTail);
        }
    }

    /// A Ghostty engine that fails to start must surface the failure. The
    /// tempting `.ok()` demotion is exactly the defect this guards.
    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn ghostty_init_failure_never_falls_back_to_zet_term() {
        let err = init_ghostty_with(|| Err(GhosttyError::InvalidDimensions { cols: 0, rows: 24 }))
            .unwrap_err();
        assert!(matches!(err, EngineError::Init(_)), "{err:?}");
        assert!(err.to_string().contains("did not start"), "{err}");
    }

    /// In Ghostty mode the same query is answered by Ghostty only, and the
    /// observer's would-be response is discarded.
    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn ghostty_is_the_only_responder() {
        let mut engine = init_ghostty_with(|| GhosttyTerminal::new(80, 24)).unwrap();
        assert!(engine.is_ghostty());
        let mut observer = Terminal::new(80, 24);
        // DA1: zet-term has no answer for it, Ghostty does.
        let replies = engine.feed(b"\x1b[c", &mut observer).unwrap();
        assert!(!replies.is_empty(), "Ghostty answered nothing");
        assert!(
            replies[0].starts_with(b"\x1b[?"),
            "unexpected DA reply {:?}",
            replies[0]
        );
        assert!(
            observer.drain_responses().is_empty(),
            "the observer must never answer in Ghostty mode"
        );
        assert!(engine.frame().unwrap().is_some());
    }

    /// The observer still receives the bytes the recorder and shell state
    /// depend on, even though it is not authoritative.
    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn ghostty_mode_keeps_the_recorder_observer_fed() {
        let mut engine = init_ghostty_with(|| GhosttyTerminal::new(80, 24)).unwrap();
        let mut observer = Terminal::new(80, 24);
        engine.feed(b"recorded", &mut observer).unwrap();
        assert!(
            observer.line_text(0).trim_end().ends_with("recorded"),
            "observer lost the stream: {:?}",
            observer.line_text(0)
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn ghostty_alt_screen_authority_tracks_ghostty_not_observer() {
        let mut engine = init_ghostty_with(|| GhosttyTerminal::new(80, 24)).unwrap();
        let mut observer = Terminal::new(80, 24);
        assert!(!engine.alt_active(&observer).unwrap());

        engine.feed(b"\x1b[?1049h", &mut observer).unwrap();
        // A fresh observer is not on the alternate screen; Ghostty is.
        let legacy_disabled = Terminal::new(80, 24);
        assert!(!legacy_disabled.alt_active());
        assert!(
            engine.alt_active(&legacy_disabled).unwrap(),
            "Ghostty alternate screen must be authoritative, not the passive observer"
        );

        engine.feed(b"\x1b[?1049l", &mut observer).unwrap();
        let legacy_still_off = Terminal::new(80, 24);
        assert!(!engine.alt_active(&legacy_still_off).unwrap());
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn ghostty_alt_screen_query_failure_is_explicit_unknown_not_primary() {
        let mut engine = init_ghostty_with(|| GhosttyTerminal::new(80, 24)).unwrap();
        let mut observer = Terminal::new(80, 24);
        engine.feed(b"\x1b[?1049h", &mut observer).unwrap();
        if let TerminalEngine::Ghostty(ghostty) = &engine {
            ghostty.fail_next_active_screen_query();
        }
        let err = engine.alt_active(&observer).unwrap_err();
        assert!(matches!(err, EngineError::Runtime(_)), "{err:?}");
        assert!(
            err.to_string()
                .contains("ghostty_terminal_get(active_screen)"),
            "error must identify the failed authoritative query: {err}"
        );
        assert!(
            engine.alt_active(&observer).unwrap(),
            "the next query still reports the authoritative alternate screen"
        );
        let legacy = TerminalEngine::init(EngineKind::ZetTerm).unwrap();
        let legacy_observer = Terminal::new(80, 24);
        assert!(!legacy.alt_active(&legacy_observer).unwrap());
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn ghostty_mouse_is_observer_independent_and_never_falls_back() {
        use crate::ghostty::{MouseAction, MouseButton, MouseGeometry};

        let empty = winit::keyboard::ModifiersState::empty();
        let geom = MouseGeometry::from_cell_viewport(0, 0, 80, 24, 10, 20).unwrap();
        let mut engine = init_ghostty_with(|| GhosttyTerminal::new(80, 24)).unwrap();
        let mut observer = Terminal::new(80, 24);
        // Observer has legacy mouse modes; Ghostty has none: no PTY bytes.
        observer.feed(b"\x1b[?1000h\x1b[?1006h");
        assert!(observer.mouse_mode() != 0 && observer.mouse_sgr());
        assert!(!engine.mouse_tracking_active().unwrap());
        assert_eq!(
            engine
                .encode_mouse(press_mouse_input(
                    MouseAction::Press,
                    MouseButton::Left,
                    empty,
                    geom
                ))
                .unwrap(),
            None
        );

        // Ghostty has tracking; a fresh observer has none: Ghostty bytes win.
        engine
            .feed(b"\x1b[?1000h\x1b[?1006h", &mut observer)
            .unwrap();
        let fresh_observer = Terminal::new(80, 24);
        assert!(fresh_observer.mouse_mode() == 0);
        assert!(engine.mouse_tracking_active().unwrap());
        assert_eq!(
            engine
                .encode_mouse(press_mouse_input(
                    MouseAction::Press,
                    MouseButton::Left,
                    empty,
                    geom
                ))
                .unwrap(),
            Some(b"\x1b[<0;1;1M".to_vec())
        );

        // FFI error fails closed with an error and no legacy mouse_report bytes.
        if let TerminalEngine::Ghostty(ghostty) = &engine {
            ghostty.fail_next_mouse_encode();
        }
        let err = engine
            .encode_mouse(press_mouse_input(
                MouseAction::Press,
                MouseButton::Left,
                empty,
                geom,
            ))
            .unwrap_err();
        assert!(
            matches!(
                err,
                crate::ghostty::GhosttyError::Result {
                    op: "ghostty_mouse_encoder_encode",
                    ..
                }
            ),
            "{err:?}"
        );
        // Alt-screen query error is explicit/unknown, never primary.
        if let TerminalEngine::Ghostty(ghostty) = &engine {
            ghostty.fail_next_active_screen_query();
        }
        let err = engine.alt_active(&observer).unwrap_err();
        assert!(
            err.to_string()
                .contains("ghostty_terminal_get(active_screen)"),
            "{err}"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn default_engine_mouse_api_yields_no_ghostty_bytes_and_keeps_legacy_tuple() {
        use crate::ghostty::{MouseAction, MouseButton, MouseGeometry};

        let mut engine = TerminalEngine::init(EngineKind::ZetTerm).unwrap();
        let mut observer = Terminal::new(80, 24);
        let empty = winit::keyboard::ModifiersState::empty();
        let geom = MouseGeometry::from_cell_viewport(0, 0, 80, 24, 10, 20).unwrap();
        assert!(!engine.mouse_tracking_active().unwrap());
        assert_eq!(
            engine
                .encode_mouse(press_mouse_input(
                    MouseAction::Press,
                    MouseButton::Left,
                    empty,
                    geom
                ))
                .unwrap(),
            None
        );
        assert!(!engine.alt_active(&observer).unwrap());
        observer.feed(b"\x1b[?1049h\x1b[?1000h\x1b[?1006h");
        assert!(engine.alt_active(&observer).unwrap());
        assert_eq!(engine.mouse_state(&observer), Some((1000, true, true)));
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn ghostty_mode_does_not_derive_input_modes_from_observer() {
        let engine = init_ghostty_with(|| GhosttyTerminal::new(80, 24)).unwrap();
        let observer = Terminal::new(80, 24);
        assert!(!engine.bracketed_paste(&observer));
        assert!(engine.allows_paste("single line"));
        assert!(!engine.allows_paste("one\ntwo"));
        assert!(!engine.allows_paste("one\rtwo"));
        assert!(engine.mouse_state(&observer).is_none());
        assert!(!engine.alt_active(&observer).unwrap());
    }
    /// A runtime engine failure is reported as such; it is not a silent
    /// switch back to the legacy engine.
    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn ghostty_runtime_failure_is_reported() {
        let mut engine = init_ghostty_with(|| GhosttyTerminal::new(80, 24)).unwrap();
        let err = engine.resize(0, 24).unwrap_err();
        assert!(matches!(err, EngineError::Runtime(_)), "{err:?}");
        assert!(err.to_string().contains("no silent fallback"), "{err}");
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn ghostty_key_encoding_uses_physical_identity_and_no_legacy_fallback() {
        use crate::ghostty::KeyEncodeOutcome;
        use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, NativeKeyCode, PhysicalKey};

        let mut engine = init_ghostty_with(|| GhosttyTerminal::new(80, 24)).unwrap();
        let mods = ModifiersState::empty();

        // Logical says F1, physical says A, text is "a": physical/text win.
        let out = engine
            .encode_key(
                &Key::Named(NamedKey::F1),
                &PhysicalKey::Code(KeyCode::KeyA),
                Some("a"),
                true,
                false,
                &mods,
            )
            .unwrap();
        assert_eq!(out, KeyEncodeOutcome::Encoded(b"a".to_vec()));

        // Logical says A with no text, physical says F13: F13 bytes.
        let out = engine
            .encode_key(
                &Key::Character("a".into()),
                &PhysicalKey::Code(KeyCode::F13),
                None,
                true,
                false,
                &mods,
            )
            .unwrap();
        assert_eq!(
            out,
            KeyEncodeOutcome::Encoded(vec![0x1b, b'[', b'2', b'5', b'~'])
        );

        // Unknown physical key + logical Enter + no text: no bytes, never
        // the legacy translator's carriage return.
        let unknown = PhysicalKey::Unidentified(NativeKeyCode::Unidentified);
        let logical_enter = Key::Named(NamedKey::Enter);
        let out = engine
            .encode_key(&logical_enter, &unknown, None, true, false, &mods)
            .unwrap();
        assert_eq!(out, KeyEncodeOutcome::NoOutput);
        assert_eq!(
            zet_gpu::input::translate(&logical_enter, None, true, &mods),
            Some(b"\r".to_vec())
        );

        // Unknown physical + valid Unicode text is still sent as text.
        let out = engine
            .encode_key(&logical_enter, &unknown, Some("é"), true, false, &mods)
            .unwrap();
        assert_eq!(out, KeyEncodeOutcome::Encoded("é".as_bytes().to_vec()));
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn ghostty_key_bytes_are_ordered_without_duplicates_or_errors() {
        use crate::ghostty::KeyEncodeOutcome;
        use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};

        let mut engine = init_ghostty_with(|| GhosttyTerminal::new(80, 24)).unwrap();
        let mods = ModifiersState::empty();
        let mut bytes = Vec::new();
        let sequence = [
            (
                PhysicalKey::Code(KeyCode::F13),
                Key::Character("a".into()),
                None,
            ),
            (
                PhysicalKey::Code(KeyCode::KeyA),
                Key::Named(NamedKey::F1),
                Some("a"),
            ),
            (
                PhysicalKey::Code(KeyCode::Enter),
                Key::Character("x".into()),
                None,
            ),
        ];
        for (physical, logical, text) in sequence {
            match engine
                .encode_key(&logical, &physical, text, true, false, &mods)
                .unwrap()
            {
                KeyEncodeOutcome::Encoded(next) => bytes.extend(next),
                KeyEncodeOutcome::NoOutput => {}
            }
        }
        let mut expected = vec![0x1b, b'[', b'2', b'5', b'~'];
        expected.extend_from_slice(b"a\r");
        assert_eq!(bytes, expected);
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn ghostty_multiline_paste_requires_mode_2004_and_fails_closed() {
        use crate::ghostty::GhosttyError;

        let mut engine = init_ghostty_with(|| GhosttyTerminal::new(80, 24)).unwrap();
        let mut observer = Terminal::new(80, 24);

        assert_eq!(engine.try_paste("one\ntwo", &observer).unwrap(), None);
        assert!(!engine.allows_paste("one\ntwo"));
        assert_eq!(
            engine.try_paste("single", &observer).unwrap(),
            Some(b"single".to_vec())
        );
        assert_eq!(
            engine.try_paste("one\rtwo", &observer).unwrap(),
            None,
            "CR-only multiline paste is rejected while bracketed mode is off"
        );

        engine.feed(b"\x1b[?2004h", &mut observer).unwrap();
        assert!(engine.allows_paste("one\ntwo"));
        let mut expected = vec![0x1b, b'[', b'2', b'0', b'0', b'~'];
        expected.extend_from_slice(b"one\ntwo");
        expected.extend_from_slice(b"\x1b[201~");
        assert_eq!(
            engine.try_paste("one\ntwo", &observer).unwrap(),
            Some(expected)
        );
        assert!(
            observer.drain_responses().is_empty(),
            "observer is never the paste authority"
        );

        if let TerminalEngine::Ghostty(ghostty) = &engine {
            ghostty.fail_next_mode_query();
        }
        let err = engine.try_paste("single", &observer).unwrap_err();
        assert!(
            matches!(
                err,
                GhosttyError::Result {
                    op: "ghostty_terminal_get(mode)",
                    ..
                }
            ),
            "{err:?}"
        );
        if let TerminalEngine::Ghostty(ghostty) = &engine {
            ghostty.fail_next_mode_query();
        }
        assert!(
            !engine.allows_paste("one\ntwo"),
            "mode query error fails closed for multiline paste"
        );
        if let TerminalEngine::Ghostty(ghostty) = &engine {
            ghostty.fail_next_paste_encode();
        }
        let err = engine.try_paste("single", &observer).unwrap_err();
        assert!(
            matches!(
                err,
                GhosttyError::Result {
                    op: "ghostty_paste_encode",
                    ..
                }
            ),
            "{err:?}"
        );
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn default_engine_keeps_legacy_paste_and_returns_no_ghostty_key_bytes() {
        let engine = TerminalEngine::init(EngineKind::ZetTerm).unwrap();
        let mut observer = Terminal::new(80, 24);
        assert!(engine.allows_paste("one\ntwo"));
        assert_eq!(
            engine.try_paste("one\ntwo", &observer).unwrap(),
            Some(b"one\rtwo".to_vec())
        );
        observer.feed(b"\x1b[?2004h");
        let mut expected = vec![0x1b, b'[', b'2', b'0', b'0', b'~'];
        expected.extend_from_slice(b"one\rtwo");
        expected.extend_from_slice(b"\x1b[201~");
        assert_eq!(
            engine.try_paste("one\ntwo", &observer).unwrap(),
            Some(expected)
        );
        assert!(engine.mouse_state(&observer).is_some());
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn ghostty_engine_search_adapter_ownership_and_default_boundary() {
        use crate::ghostty::{SearchSnapshot, SearchStatus};

        let mut legacy = TerminalEngine::init(EngineKind::ZetTerm).unwrap();
        assert!(legacy.search_progress().unwrap().is_none());
        legacy.search_set_needle("alpha").unwrap();
        assert!(legacy.search_feed().unwrap().is_none());
        assert!(legacy.search_tick().unwrap().is_none());
        assert!(legacy.search_step(4).unwrap().is_none());
        assert!(legacy.search_select_next().unwrap().is_none());
        assert!(legacy.search_select_prev().unwrap().is_none());
        assert_eq!(
            legacy.search_selected_span(80, 24).unwrap(),
            SearchSnapshot::Stale
        );
        assert_eq!(
            legacy.search_viewport_spans(80, 24).unwrap(),
            SearchSnapshot::Stale
        );

        let mut engine = init_ghostty_with(|| GhosttyTerminal::new(20, 4)).unwrap();
        let mut observer = Terminal::new(20, 4);
        engine
            .feed(b"alpha one\r\nalpha two", &mut observer)
            .unwrap();
        engine.search_set_needle("alpha").unwrap();
        let progress = engine.search_step(8).unwrap().expect("Ghostty search");
        assert_eq!(progress.status, SearchStatus::Complete);
        assert_eq!(progress.total_matches, 2);
        assert!(!progress.stale);

        assert_eq!(engine.search_feed().unwrap(), Some(SearchStatus::Complete));
        assert_eq!(engine.search_tick().unwrap(), Some(SearchStatus::Complete));
        assert_eq!(engine.search_select_next().unwrap(), Some(0));
        assert!(matches!(
            engine.search_selected_span(20, 4).unwrap(),
            SearchSnapshot::Fresh(Some(_))
        ));
        assert!(matches!(
            engine.search_viewport_spans(20, 4).unwrap(),
            SearchSnapshot::Fresh(_)
        ));

        engine.feed(b"\r\nalpha three", &mut observer).unwrap();
        let stale = engine.search_progress().unwrap().expect("Ghostty progress");
        assert!(stale.stale);
        assert_eq!(
            engine.search_selected_span(20, 4).unwrap(),
            SearchSnapshot::Stale
        );
        assert_eq!(engine.search_select_prev().unwrap(), Some(0));
    }

    /// Ghostty per-feed reply-budget overflow propagates as an engine error
    /// without exposing a reply vector.
    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn ghostty_per_feed_reply_budget_overflow_returns_error_without_replies() {
        let mut engine = init_ghostty_with(|| GhosttyTerminal::new(80, 24)).unwrap();
        let mut observer = Terminal::new(80, 24);
        // DECID (`ESC Z`) is the shortest verified query that elicits a reply;
        // 4,097 copies overflow the 4,096-callback per-feed budget while the
        // aggregate reply bytes stay below the 64 KiB per-feed byte budget.
        let query = b"\x1bZ";
        let mut chunk = Vec::with_capacity(query.len() * 4097);
        for _ in 0..4097usize {
            chunk.extend_from_slice(query);
        }
        match engine.feed(&chunk, &mut observer) {
            Ok(replies) => {
                let count = replies.len();
                let bytes: usize = replies.iter().map(|r| r.len()).sum();
                assert!(
                    count > 4096,
                    "baseline trigger did not overflow callback budget: count={count}"
                );
                assert!(
                    bytes < 64 * 1024,
                    "baseline trigger exceeded byte budget: bytes={bytes}"
                );
                panic!(
                    "expected TerminalEngine::feed to return Err on reply-budget overflow, \
                     got Ok({count} replies, {bytes} bytes)"
                );
            }
            Err(crate::terminal_engine::EngineError::Runtime(reason)) => {
                assert!(
                    reason.contains("per-feed reply budget exceeded"),
                    "unexpected engine error for valid overflow trigger: {reason}"
                );
            }
            Err(other) => panic!("unexpected error for reply-budget overflow: {other}"),
        }
    }
}
