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
//! | Recorder / shell state | `zet-term` | `zet-term`, as a passive observer |
//!
//! In `ghostty` mode the `zet-term` grid still receives every chunk because
//! the command recorder and shell-state machine read OSC 133 markers and row
//! text from it, but its query responses are discarded: only one engine may
//! answer the program on the other end of the PTY. Selection is resolved once
//! per tab and never changes at runtime, so a run can never be half one engine
//! and half the other.
//!
//! An explicit `ghostty` request that cannot be honoured is an error. It is
//! never silently demoted to `zet-term`.

use zet_gpu::renderer::GhosttyFrame;
use zet_term::Terminal;

#[cfg(feature = "ghostty-vt")]
use crate::ghostty::{GhosttyError, GhosttyTerminal};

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
        match self {
            TerminalEngine::ZetTerm => {
                observer.feed(chunk);
                Ok(observer.drain_responses())
            }
            #[cfg(feature = "ghostty-vt")]
            TerminalEngine::Ghostty(ghostty) => {
                // Passive observer: same bytes, recorder + shell state only.
                observer.feed(chunk);
                let _ = observer.drain_responses();
                ghostty.feed(chunk);
                Ok(ghostty.take_replies())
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
                    ghostty.bracketed_paste_mode()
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
        text: Option<&str>,
        pressed: bool,
        repeat: bool,
        mods: &winit::keyboard::ModifiersState,
    ) -> Result<crate::ghostty::KeyEncodeOutcome, crate::ghostty::GhosttyError> {
        match self {
            TerminalEngine::ZetTerm => Ok(crate::ghostty::KeyEncodeOutcome::NoOutput),
            TerminalEngine::Ghostty(ghostty) => {
                ghostty.encode_key(logical, text, pressed, repeat, mods)
            }
        }
    }

    /// Return mouse-reporting state only when this engine can authoritatively
    /// provide it. `None` means the caller must not synthesize PTY input.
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

    pub fn alt_active(&self, observer: &Terminal) -> bool {
        match self {
            TerminalEngine::ZetTerm => observer.alt_active(),
            #[cfg(feature = "ghostty-vt")]
            TerminalEngine::Ghostty(_) => false,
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
    fn ghostty_mode_does_not_derive_input_modes_from_observer() {
        let engine = init_ghostty_with(|| GhosttyTerminal::new(80, 24)).unwrap();
        let observer = Terminal::new(80, 24);
        assert!(!engine.bracketed_paste(&observer));
        assert!(engine.allows_paste("single line"));
        assert!(!engine.allows_paste("one\ntwo"));
        assert!(!engine.allows_paste("one\rtwo"));
        assert!(engine.mouse_state(&observer).is_none());
        assert!(!engine.alt_active(&observer));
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
}
