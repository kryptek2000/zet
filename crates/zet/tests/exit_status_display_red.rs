#[test]
fn all_exit_variants_classify_neutrally_except_known_nonzero() {
    use zet::window::panels::{timeline_display_rows, CommandRow, Provenance};
    use zet_blocks::ExitStatus;

    fn command(id: i64, status: ExitStatus) -> CommandRow {
        CommandRow {
            id,
            session: "s1".to_string(),
            command: "echo".to_string(),
            exit_status: status,
            duration: "1ms".to_string(),
            cwd: "/tmp".to_string(),
            command_provenance: zet_blocks::CommandProvenance::Unknown,
            git_branch: zet_blocks::GitBranch::Unknown,
            provenance: Provenance::Observed,
        }
    }

    let rows = vec![
        command(1, ExitStatus::Known(0)),
        command(2, ExitStatus::Known(7)),
        command(3, ExitStatus::Unknown),
        command(4, ExitStatus::Legacy(0)),
        command(5, ExitStatus::Legacy(7)),
    ];
    let models = timeline_display_rows(&rows, 24, false, 32);
    let failed: Vec<bool> = models.iter().map(|m| m.failed).collect();
    assert_eq!(failed, vec![false, true, false, false, false]);

    // Shared helper classification.
    assert_eq!(ExitStatus::Known(0).tone(), zet_blocks::StatusTone::Success);
    assert_eq!(ExitStatus::Known(7).tone(), zet_blocks::StatusTone::Failure);
    assert_eq!(ExitStatus::Unknown.tone(), zet_blocks::StatusTone::Neutral);
    assert_eq!(
        ExitStatus::Legacy(0).tone(),
        zet_blocks::StatusTone::Neutral
    );
    assert_eq!(
        ExitStatus::Legacy(7).tone(),
        zet_blocks::StatusTone::Neutral
    );

    assert!(ExitStatus::Known(0).is_reported_success());
    assert!(!ExitStatus::Known(7).is_reported_success());
    assert!(!ExitStatus::Unknown.is_reported_success());
    assert!(!ExitStatus::Legacy(0).is_reported_success());
    assert!(!ExitStatus::Legacy(7).is_reported_success());
}

#[test]
fn shell_reported_completion_is_independent_of_code() {
    use zet_pty::shell::ShellState;
    use zet_term::Event;

    let mut st = ShellState::new();
    st.observe(&Event::Osc {
        code: 133,
        body: "D".to_string(),
    });
    assert!(st.completed(), "completion not tracked on codeless D");
    assert_eq!(st.last_exit(), None, "unknown code leaked as exit status");
}

#[test]
fn unknown_and_legacy_exits_are_not_timeline_failures() {
    use zet::window::panels::{timeline_display_rows, CommandRow, Provenance};
    use zet_blocks::ExitStatus;

    fn command(id: i64, _exit: &str, status: ExitStatus) -> CommandRow {
        CommandRow {
            id,
            session: "s1".to_string(),
            command: "echo".to_string(),
            exit_status: status,
            duration: "1ms".to_string(),
            cwd: "/tmp".to_string(),
            command_provenance: zet_blocks::CommandProvenance::Unknown,
            git_branch: zet_blocks::GitBranch::Unknown,
            provenance: Provenance::Observed,
        }
    }

    let rows = vec![
        command(1, "unknown", ExitStatus::Unknown),
        command(2, "0 (legacy/unverified)", ExitStatus::Legacy(0)),
    ];
    let models = timeline_display_rows(&rows, 24, false, 32);
    assert!(!models[0].failed, "unknown exit styled as failure");
    assert!(!models[1].failed, "legacy exit styled as failure");
}
