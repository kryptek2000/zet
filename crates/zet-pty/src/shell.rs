use zet_term::Event;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Prompt,
    Input,
    Running,
}

pub struct ShellState {
    phase: Phase,
    last_exit: Option<i32>,
    /// Whether a command has completed with an observed completion marker
    /// (`OSC 133/633 D`) and that result is still current. Cleared when a
    /// new command begins (B/C), so stale exit codes never drive titles.
    completed: bool,
    /// Current readiness for a new command/agent injection. Distinct from
    /// `completed`: it stays true through D/A/B, and is cleared only when
    /// a command actually starts running (C) or the shell is unobserved.
    /// D alone is a safe fallback that marks readiness.
    ready: bool,
    /// Cwd reported by an OSC 633 `P;Cwd=…` marker, if any. `None` when
    /// the shell never reported one (then the caller's `/proc` lookup is
    /// the source of truth, as before). Cwd is the one thing a marker can
    /// carry that the prompt text cannot, so it lives here rather than in
    /// the phase machine.
    cwd: Option<String>,
}

impl ShellState {
    pub fn new() -> Self {
        ShellState {
            phase: Phase::Prompt,
            last_exit: None,
            completed: false,
            ready: false,
            cwd: None,
        }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn last_exit(&self) -> Option<i32> {
        self.last_exit
    }

    pub fn completed(&self) -> bool {
        self.completed
    }

    /// Current readiness (distinct from the last command result).
    pub fn ready(&self) -> bool {
        self.ready
    }

    pub fn reported(&self) -> bool {
        self.ready
    }

    pub fn reported_prompt(&self) -> bool {
        self.ready
    }

    pub fn has_reported(&self) -> bool {
        self.ready
    }

    pub fn prompt_reported(&self) -> bool {
        self.ready
    }

    /// Cwd reported by the shell, if it sent `OSC 633 P;Cwd=…`.
    pub fn cwd(&self) -> Option<&str> {
        self.cwd.as_deref()
    }

    pub fn observe(&mut self, event: &Event) {
        // Single-arm match (not let/if-let): exhaustive today, and a
        // compile error here — not silent misbehavior — if Event grows.
        let (code, body) = match event {
            Event::Osc { code, body } => (code, body),
        };
        if *code != 133 && *code != 633 {
            return;
        }
        let (kind, arg) = match body.split_once(';') {
            Some((k, a)) => (k, Some(a)),
            None => (body.as_str(), None),
        };
        match kind {
            "A" => {
                self.phase = Phase::Prompt;
                // A prompt marker does not by itself clear a just-finished
                // command result: D->A preserves the reported exit code.
            }
            "B" => {
                self.phase = Phase::Input;
                // A new command is beginning: stale completion/result no
                // longer describe the current prompt, but the shell stays
                // ready until it actually starts running (C).
                self.completed = false;
                self.last_exit = None;
            }
            "C" => {
                self.phase = Phase::Running;
                self.completed = false;
                self.ready = false;
                self.last_exit = None;
            }
            "D" => {
                self.phase = Phase::Prompt;
                // Consume the first semicolon-delimited field after D.
                // Absent/empty/malformed/overflow => None, resetting any
                // stale verified status (no inferred outcome).
                self.last_exit = arg.and_then(|a| {
                    let field = a.split(';').next().unwrap_or(a);
                    if field.is_empty() {
                        None
                    } else {
                        field.parse::<i32>().ok()
                    }
                });
                // Shell-reported completion is tracked independently of
                // whether a numeric exit code was carried.
                self.completed = true;
                self.ready = true;
            }
            _ => {}
        }
        // OSC 633 carries properties the 133 stream cannot. Only `P;Cwd=`
        // is consumed today; unknown properties are ignored, and a missing
        // Cwd leaves the prior value untouched (one marker can carry several).
        if *code == 633 && kind == "P" {
            if let Some(params) = arg {
                for param in params.split(';') {
                    if let Some(value) = param.strip_prefix("Cwd=") {
                        if !value.is_empty() {
                            self.cwd = Some(value.to_string());
                        }
                    }
                }
            }
        }
    }
}

impl Default for ShellState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zet_term::Event;

    /// OSC 133 `D;code` is already covered by the integration tests; this
    /// pins the 633 Cwd payload that no hook currently emits, so the parser
    /// stays ready and a future emitter cannot silently break the contract.
    #[test]
    fn cwd_is_captured_from_633_marker() {
        let mut st = ShellState::new();
        assert_eq!(st.cwd(), None);

        st.observe(&Event::Osc {
            code: 633,
            body: "P;Cwd=/home/bandit/zet".to_string(),
        });
        assert_eq!(st.cwd(), Some("/home/bandit/zet"));

        // A later marker without Cwd must not clobber the known cwd.
        st.observe(&Event::Osc {
            code: 633,
            body: "P;Foo=bar".to_string(),
        });
        assert_eq!(st.cwd(), Some("/home/bandit/zet"));

        // Cwd updates take effect on the next report.
        st.observe(&Event::Osc {
            code: 633,
            body: "P;Cwd=/tmp;Foo=bar".to_string(),
        });
        assert_eq!(st.cwd(), Some("/tmp"));

        // 133 markers never carry cwd.
        st.observe(&Event::Osc {
            code: 133,
            body: "D;0".to_string(),
        });
        assert_eq!(st.cwd(), Some("/tmp"));
    }

    #[test]
    fn empty_cwd_payload_is_ignored() {
        let mut st = ShellState::new();
        st.observe(&Event::Osc {
            code: 633,
            body: "P;Cwd=".to_string(),
        });
        assert_eq!(st.cwd(), None);
    }

    /// A byte stream shaped like zsh's hook output (which we cannot run here
    /// because zsh is not installed in this environment) drives the same
    /// parser and the same exit-code tracker. This is the closest headless
    /// proof available; the live zsh test in shell_state.rs is gated on the
    /// binary being present.
    #[test]
    fn zsh_shaped_marker_stream_reports_exit_and_cwd() {
        let mut t = zet_term::Terminal::new(80, 24);
        let stream = b"\x1b]133;A\x07\x1b]133;B\x07false\n\x1b]133;C\x07\x1b]133;D;1\x07\
                      \x1b]133;A\x07\x1b]133;B\x07true\n\x1b]133;C\x07\x1b]133;D;0\x07\
                      \x1b]633;P;Cwd=/home/bandit/zet\x07";
        t.feed(stream);
        let mut st = ShellState::new();
        for e in t.drain_events() {
            st.observe(&e);
        }
        assert_eq!(st.last_exit(), Some(0));
        assert_eq!(st.cwd(), Some("/home/bandit/zet"));
        assert_eq!(st.phase(), Phase::Prompt);
    }
}
