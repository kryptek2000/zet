use zet_blocks::{Cwd, Recorder, Store};
use zet_term::Terminal;

fn feed_pump(t: &mut Terminal, rec: &mut Recorder, bytes: &[u8]) {
    t.feed(bytes);
    rec.pump(t, "/tmp");
}

fn recorder() -> (Terminal, Recorder) {
    let store = Store::open_in_memory().unwrap();
    let rec = Recorder::new(store, "s1");
    (Terminal::new(40, 10), rec)
}

#[test]
fn x_markers_feed_vocab_not_blocks() {
    let (mut t, mut rec) = recorder();
    feed_pump(&mut t, &mut rec, b"\x1b]133;X;ll gco\x07");
    assert_eq!(
        rec.drain_cmd_names(),
        vec!["ll".to_string(), "gco".to_string()]
    );
    // Drained once; and no block was recorded.
    assert!(rec.drain_cmd_names().is_empty());
    assert!(rec.blocks().unwrap().is_empty());
}

#[test]
fn failed_blocks_drain_for_fix_offers() {
    let (mut t, mut rec) = recorder();
    assert_eq!(rec.drain_failed(), None);
    feed_pump(
        &mut t,
        &mut rec,
        b"$ \x1b]133;B\x07ls pictures/\x1b]133;C\x07\r\nls: cannot access 'pictures/'\x1b]133;D;2\x07",
    );
    let (cmd, cwd, output, exit) = rec.drain_failed().expect("failed block");
    assert_eq!(cmd, "ls pictures/");
    assert_eq!(cwd, Cwd::ProcessAtPump("/tmp".into()));
    assert!(output.contains("cannot access"), "{output}");
    assert_eq!(exit, 2);
    // Drained once.
    assert_eq!(rec.drain_failed(), None);
}

#[test]
fn records_command_with_output_and_exit() {
    let (mut t, mut rec) = recorder();
    feed_pump(&mut t, &mut rec, b"$ ");
    feed_pump(&mut t, &mut rec, b"\x1b]133;B\x07");
    feed_pump(&mut t, &mut rec, b"echo hi");
    feed_pump(&mut t, &mut rec, b"\x1b]133;C\x07");
    feed_pump(&mut t, &mut rec, b"\r\nhi\r\n");
    feed_pump(&mut t, &mut rec, b"\x1b]133;D;2\x07");
    let blocks = rec.blocks().unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].command, "echo hi");
    assert_eq!(blocks[0].exit_status, zet_blocks::ExitStatus::Known(2));
    assert_eq!(blocks[0].output, "hi");
    assert_eq!(blocks[0].cwd, Cwd::ProcessAtPump("/tmp".into()));
    assert_eq!(blocks[0].session, "s1");
}

#[test]
fn empty_prompt_produces_no_block() {
    let (mut t, mut rec) = recorder();
    feed_pump(&mut t, &mut rec, b"$ ");
    feed_pump(&mut t, &mut rec, b"\x1b]133;B\x07");
    feed_pump(&mut t, &mut rec, b"\x1b]133;C\x07");
    feed_pump(&mut t, &mut rec, b"\r\n");
    feed_pump(&mut t, &mut rec, b"\x1b]133;D;0\x07");
    assert!(rec.blocks().unwrap().is_empty());
}

#[test]
fn scrolled_output_is_captured_whole() {
    let store = Store::open_in_memory().unwrap();
    let mut rec = Recorder::new(store, "s1");
    let mut t = Terminal::new(40, 4);
    feed_pump(&mut t, &mut rec, b"$ ");
    feed_pump(&mut t, &mut rec, b"\x1b]133;B\x07");
    feed_pump(&mut t, &mut rec, b"seq 1 6");
    feed_pump(&mut t, &mut rec, b"\x1b]133;C\x07");
    feed_pump(&mut t, &mut rec, b"\r\n1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n");
    feed_pump(&mut t, &mut rec, b"\x1b]133;D;0\x07");
    let blocks = rec.blocks().unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].command, "seq 1 6");
    assert_eq!(blocks[0].output, "1\n2\n3\n4\n5\n6");
}

#[test]
fn cwd_provenance_single_completion_retains_pump_context() {
    let (mut t, mut rec) = recorder();
    t.feed(b"$ \x1b]133;B\x07pwd\r\n\x1b]133;C\x07\x1b]133;D;0\x07");
    rec.pump(&mut t, "/synthetic/final");
    let blocks = rec.blocks().unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].command, "pwd");
    // Retention alone does not establish a completion-time observation.
    assert_eq!(blocks[0].cwd, Cwd::ProcessAtPump("/synthetic/final".into()));
}

#[test]
fn cwd_provenance_unavailable_shell_cwd_stays_unknown() {
    let (mut t, mut rec) = recorder();
    t.feed(b"$ \x1b]133;B\x07pwd\r\n\x1b]133;C\x07\x1b]133;D;0\x07");
    rec.pump(&mut t, ""); // shell_cwd fallback when /proc is unavailable.
    let blocks = rec.blocks().unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].cwd, Cwd::Unknown);
}

#[test]
fn cwd_provenance_two_completions_in_one_pump_have_unknown_cwds() {
    let (mut t, mut rec) = recorder();
    t.feed(
        b"$ \x1b]133;B\x07cd first\r\n\x1b]133;C\x07\x1b]133;D;0\x07\
          $ \x1b]133;B\x07cd ../final\r\n\x1b]133;C\x07\x1b]133;D;0\x07",
    );
    rec.pump(&mut t, "/synthetic/final");
    let blocks = rec.blocks().unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].command, "cd first");
    assert_eq!(blocks[1].command, "cd ../final");
    assert_eq!(
        [&blocks[0].cwd, &blocks[1].cwd],
        [&Cwd::Unknown, &Cwd::Unknown],
        "one pump-wide CWD cannot establish either completion-time CWD"
    );
}

#[test]
fn two_commands_make_two_blocks() {
    let (mut t, mut rec) = recorder();
    for (cmd, out) in [("echo a", "a"), ("echo b", "b")] {
        feed_pump(&mut t, &mut rec, b"$ ");
        feed_pump(&mut t, &mut rec, b"\x1b]133;B\x07");
        feed_pump(&mut t, &mut rec, cmd.as_bytes());
        feed_pump(&mut t, &mut rec, b"\x1b]133;C\x07");
        let mut bytes = vec![b'\r', b'\n'];
        bytes.extend_from_slice(out.as_bytes());
        bytes.extend_from_slice(b"\r\n");
        feed_pump(&mut t, &mut rec, &bytes);
        feed_pump(&mut t, &mut rec, b"\x1b]133;D;0\x07");
    }
    let blocks = rec.blocks().unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].command, "echo a");
    assert_eq!(blocks[1].command, "echo b");
}

#[test]
fn one_feed_one_pump_is_enough() {
    // Markers snapshot positions at parse time: even a single feed with
    // scrolls inside, drained once, records the right block.
    let (mut t, mut rec) = recorder();
    t.feed(b"$ \x1b]133;B\x07echo hi\x1b]133;C\x07\r\nhi\r\n\x1b]133;D;0\x07");
    rec.pump(&mut t, "/tmp");
    let blocks = rec.blocks().unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].command, "echo hi");
    assert_eq!(blocks[0].output, "hi");
    assert_eq!(blocks[0].exit_status, zet_blocks::ExitStatus::Known(0));
}

#[test]
fn same_row_output_without_newline() {
    // `printf hi`: no trailing newline, D fires on the command row itself.
    // The tail strips the exact prompt+command prefix (no prompt leak).
    let (mut t, mut rec) = recorder();
    t.feed(b"$ \x1b]133;B\x07printf hi\x1b]133;C\x07hi\x1b]133;D;0\x07$ ");
    rec.pump(&mut t, "/tmp");
    let blocks = rec.blocks().unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].command, "printf hi");
    assert_eq!(blocks[0].output, "hi");
}

#[test]
fn next_prompt_does_not_leak_into_output() {
    // The prompt printed after D lands on D's row: lazy reads must use the
    // parse-time snapshot, not current grid content.
    let (mut t, mut rec) = recorder();
    t.feed(b"$ \x1b]133;B\x07echo hi\x1b]133;C\x07\r\nhi\r\n\x1b]133;D;0\x07$ next");
    rec.pump(&mut t, "/tmp");
    let blocks = rec.blocks().unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].output, "hi");
}

#[test]
fn current_input_tracks_typing_until_exec() {
    let (mut t, mut rec) = recorder();
    assert_eq!(rec.current_input(&t), None);
    feed_pump(&mut t, &mut rec, b"$ ");
    feed_pump(&mut t, &mut rec, b"\x1b]133;B\x07");
    feed_pump(&mut t, &mut rec, b"ec");
    let (text, col, _row) = rec.current_input(&t).expect("typing visible");
    assert_eq!(text, "ec");
    assert_eq!(col, 2);
    feed_pump(&mut t, &mut rec, b"ho");
    assert_eq!(
        rec.current_input(&t).map(|(t, _, _)| t).as_deref(),
        Some("echo")
    );
    // Executing hides the ghost source; done clears it.
    feed_pump(&mut t, &mut rec, b"\r\n\x1b]133;C\x07");
    assert_eq!(rec.current_input(&t), None);
    feed_pump(&mut t, &mut rec, b"echo\r\n\x1b]133;D;0\x07");
}

#[test]
fn replay_reports_unknown_exit_for_bare_d() {
    let (mut t, mut rec) = recorder();
    t.feed(b"$ \x1b]133;B\x07echo hi\x1b]133;C\x07\r\nhi\r\n\x1b]133;D\x07");
    rec.pump(&mut t, "/tmp");
    let replay = rec.store().replay("s1").unwrap();
    assert!(
        replay.contains("[exit unknown"),
        "expected unknown exit, got: {replay}"
    );
    assert!(
        !replay.contains("[exit 0"),
        "unexpected success exit, got: {replay}"
    );
}

// ---------------------------------------------------------------------------
// Boundary ambiguity: command sections come from B/C/D protocol order. These
// tests use synthetic marker streams (live Bash/Zsh hook paths are covered
// separately in zet-pty); they assert observable recorded blocks, not parser
// internals.
// ---------------------------------------------------------------------------

#[test]
fn boundary_missing_c_does_not_record_block() {
    let (mut t, mut rec) = recorder();
    t.feed(b"$ \x1b]133;B\x07echo hi\r\nhi\r\n\x1b]133;D;0\x07");
    rec.pump(&mut t, "/tmp");
    assert!(
        rec.blocks().unwrap().is_empty(),
        "a D without a preceding C must not create a block"
    );
}

#[test]
fn boundary_missing_c_does_not_misattribute_following_command() {
    let (mut t, mut rec) = recorder();
    // First command never receives C; second is a complete, valid command.
    t.feed(b"$ \x1b]133;B\x07echo first\r\nfirst\r\n\x1b]133;D;0\x07");
    t.feed(b"$ \x1b]133;B\x07echo second\x1b]133;C\x07\r\nsecond\r\n\x1b]133;D;0\x07");
    rec.pump(&mut t, "/tmp");
    let blocks = rec.blocks().unwrap();
    assert_eq!(blocks.len(), 1, "blocks: {blocks:?}");
    assert_eq!(blocks[0].command, "echo second");
    assert_eq!(blocks[0].output, "second");
    assert_eq!(blocks[0].exit_status, zet_blocks::ExitStatus::Known(0));
}

#[test]
fn boundary_duplicate_c_records_one_block() {
    let (mut t, mut rec) = recorder();
    t.feed(b"$ \x1b]133;B\x07echo hi\x1b]133;C\x07\x1b]133;C\x07\r\nhi\r\n\x1b]133;D;0\x07");
    rec.pump(&mut t, "/tmp");
    let blocks = rec.blocks().unwrap();
    assert_eq!(blocks.len(), 1, "blocks: {blocks:?}");
    assert_eq!(blocks[0].command, "echo hi");
    assert_eq!(blocks[0].output, "hi");
}

#[test]
fn boundary_duplicate_d_does_not_duplicate_block() {
    let (mut t, mut rec) = recorder();
    t.feed(b"$ \x1b]133;B\x07echo hi\x1b]133;C\x07\r\nhi\r\n\x1b]133;D;0\x07\x1b]133;D;9\x07");
    rec.pump(&mut t, "/tmp");
    let blocks = rec.blocks().unwrap();
    assert_eq!(blocks.len(), 1, "blocks: {blocks:?}");
    assert_eq!(blocks[0].exit_status, zet_blocks::ExitStatus::Known(0));
}

#[test]
fn boundary_interrupted_missing_d_does_not_leak_into_next_command() {
    let (mut t, mut rec) = recorder();
    // First command is interrupted (no D); a full second command follows.
    t.feed(
        b"$ \x1b]133;B\x07echo first\x1b]133;C\x07\r\nout1\r\n\
          $ \x1b]133;B\x07echo second\x1b]133;C\x07\r\nout2\r\n\x1b]133;D;0\x07",
    );
    rec.pump(&mut t, "/tmp");
    let blocks = rec.blocks().unwrap();
    assert_eq!(blocks.len(), 1, "blocks: {blocks:?}");
    assert_eq!(blocks[0].command, "echo second");
    assert_eq!(blocks[0].output, "out2");
}

#[test]
fn boundary_out_of_order_d_before_c_records_nothing() {
    let (mut t, mut rec) = recorder();
    t.feed(b"$ \x1b]133;B\x07echo hi\x1b]133;D;0\x07\x1b]133;C\x07\r\nhi\r\n");
    rec.pump(&mut t, "/tmp");
    assert!(
        rec.blocks().unwrap().is_empty(),
        "a D that arrives before C must not create a block"
    );
}

#[test]
fn boundary_d_absent_exit_records_unknown_not_success() {
    let (mut t, mut rec) = recorder();
    t.feed(b"$ \x1b]133;B\x07echo hi\x1b]133;C\x07\r\nhi\r\n\x1b]133;D\x07");
    rec.pump(&mut t, "/tmp");
    let blocks = rec.blocks().unwrap();
    assert_eq!(blocks.len(), 1, "blocks: {blocks:?}");
    assert_eq!(blocks[0].exit_status, zet_blocks::ExitStatus::Unknown);
    assert!(!blocks[0].exit_status.is_reported_success());
    let replay = rec.store().replay("s1").unwrap();
    assert!(replay.contains("[exit unknown"), "replay: {replay}");
}

#[test]
fn boundary_d_malformed_exit_records_unknown() {
    let (mut t, mut rec) = recorder();
    t.feed(b"$ \x1b]133;B\x07echo hi\x1b]133;C\x07\r\nhi\r\n\x1b]133;D;not-a-number\x07");
    rec.pump(&mut t, "/tmp");
    let blocks = rec.blocks().unwrap();
    assert_eq!(blocks.len(), 1, "blocks: {blocks:?}");
    assert_eq!(blocks[0].exit_status, zet_blocks::ExitStatus::Unknown);
}

#[test]
fn boundary_adjacent_sessions_stay_isolated() {
    let store = Store::open_in_memory().unwrap();
    let mut rec_a = Recorder::new(store, "session-a");
    // Need a second store because Recorder owns Store; use separate stores.
    let store_b = Store::open_in_memory().unwrap();
    let mut rec_b = Recorder::new(store_b, "session-b");
    let mut ta = Terminal::new(40, 10);
    let mut tb = Terminal::new(40, 10);
    ta.feed(b"$ \x1b]133;B\x07echo a\x1b]133;C\x07\r\na\r\n\x1b]133;D;0\x07");
    tb.feed(b"$ \x1b]133;B\x07echo b\x1b]133;C\x07\r\nb\r\n\x1b]133;D;1\x07");
    rec_a.pump(&mut ta, "/tmp");
    rec_b.pump(&mut tb, "/tmp");
    assert_eq!(rec_a.blocks().unwrap().len(), 1);
    assert_eq!(rec_b.blocks().unwrap().len(), 1);
    assert_eq!(rec_a.blocks().unwrap()[0].command, "echo a");
    assert_eq!(rec_b.blocks().unwrap()[0].command, "echo b");
    assert!(rec_a.store().list("session-b").unwrap().is_empty());
    assert!(rec_b.store().list("session-a").unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// Recorder duration: observational timing must not be claimed for untimed or
// coalesced marker feeds. RED: current implementation reports elapsed pump
// time as a confident numeric duration.
// ---------------------------------------------------------------------------

#[test]
fn duration_coalesced_markers_do_not_claim_numeric_duration() {
    let (mut t, mut rec) = recorder();
    // B, C and D all arrive in one read; there is no distinct observed
    // boundary interval to measure.
    t.feed(b"$ \x1b]133;B\x07echo hi\x1b]133;C\x07\r\nhi\r\n\x1b]133;D;0\x07");
    rec.pump(&mut t, "/tmp");
    let replay = rec.store().replay("s1").unwrap();
    assert!(
        !replay.contains("0ms"),
        "coalesced feed fabricated a zero duration: {replay}"
    );
    assert!(
        replay.contains("unknown"),
        "coalesced feed did not report unknown timing: {replay}"
    );
}

#[test]
fn duration_fragmented_marker_feed_does_not_claim_exact_duration() {
    let (mut t, mut rec) = recorder();
    // The terminating byte of D arrives in a later read than C.
    t.feed(b"$ \x1b]133;B\x07echo hi\x1b]133;C\x07\r\nhi\r\n");
    rec.pump(&mut t, "/tmp");
    t.feed(b"\x1b]133;D;0\x07");
    rec.pump(&mut t, "/tmp");
    let replay = rec.store().replay("s1").unwrap();
    assert!(
        replay.contains("unknown"),
        "fragmented feed did not report unknown timing: {replay}"
    );
}

#[test]
fn duration_distinct_read_observations_are_observed() {
    use std::time::{Duration, Instant};
    let (mut t, mut rec) = recorder();
    let start = Instant::now();
    t.feed_observed(
        b"$ \x1b]133;B\x07echo hi\x1b]133;C\x07\r\nhi\r\n",
        Some(start),
    );
    rec.pump(&mut t, "/tmp");
    let end = start + Duration::from_millis(7);
    t.feed_observed(b"\x1b]133;D;0\x07", Some(end));
    rec.pump(&mut t, "/tmp");
    let blocks = rec.blocks().unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].duration, zet_blocks::Duration::Observed(7));
}

#[test]
fn duration_same_read_observation_is_unknown() {
    use std::time::Instant;
    let (mut t, mut rec) = recorder();
    let now = Instant::now();
    t.feed_observed(
        b"$ \x1b]133;B\x07echo hi\x1b]133;C\x07\r\nhi\r\n\x1b]133;D;0\x07",
        Some(now),
    );
    rec.pump(&mut t, "/tmp");
    let blocks = rec.blocks().unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].duration, zet_blocks::Duration::Unknown);
}

#[test]
fn duration_untimed_feed_is_unknown() {
    let (mut t, mut rec) = recorder();
    t.feed(b"$ \x1b]133;B\x07echo hi\x1b]133;C\x07\r\nhi\r\n");
    rec.pump(&mut t, "/tmp");
    t.feed(b"\x1b]133;D;0\x07");
    rec.pump(&mut t, "/tmp");
    let blocks = rec.blocks().unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].duration, zet_blocks::Duration::Unknown);
}

#[test]
fn duration_clock_regression_is_unknown() {
    use std::time::Instant;
    let (mut t, mut rec) = recorder();
    let start = Instant::now();
    t.feed_observed(
        b"$ \x1b]133;B\x07echo hi\x1b]133;C\x07\r\nhi\r\n",
        Some(start),
    );
    rec.pump(&mut t, "/tmp");
    // end not strictly after start
    t.feed_observed(b"\x1b]133;D;0\x07", Some(start));
    rec.pump(&mut t, "/tmp");
    let blocks = rec.blocks().unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].duration, zet_blocks::Duration::Unknown);
}

#[test]
fn cwd_provenance_labels_process_sample_and_unknown_in_history_and_failure() {
    for (sample, expected) in [("/sample", "process at pump: /sample"), ("", "unknown")] {
        let (mut t, mut rec) = recorder();
        t.feed(b"$ \x1b]133;B\x07false\r\n\x1b]133;C\x07\x1b]133;D;1\x07");
        rec.pump(&mut t, sample);
        assert_eq!(rec.blocks().unwrap()[0].cwd.to_string(), expected);
        assert_eq!(rec.recent_commands(1).unwrap()[0].cwd.to_string(), expected);
        assert_eq!(rec.drain_failed().unwrap().1.to_string(), expected);
    }
}

#[test]
fn cwd_provenance_stray_done_also_invalidates_sample_and_branch() {
    let (mut t, mut rec) = recorder();
    t.feed(b"$ \x1b]133;B\x07false\r\n\x1b]133;C\x07\x1b]133;D;1\x07\x1b]133;D;0\x07");
    rec.pump(&mut t, env!("CARGO_MANIFEST_DIR"));
    let block = &rec.blocks().unwrap()[0];
    assert_eq!(block.git_branch, zet_blocks::GitBranch::Unknown);
    assert_eq!(block.cwd.to_string(), "unknown");
    assert_eq!(rec.drain_failed().unwrap().1.to_string(), "unknown");
    assert_eq!(
        zet_blocks::git_branch(&zet_blocks::Cwd::Unknown),
        zet_blocks::GitBranch::Unknown
    );
}

#[test]
fn reconstructed_command_survives_metadata_and_detail_reads() {
    let (mut term, mut rec) = recorder();
    feed_pump(
        &mut term,
        &mut rec,
        b"$ \x1b]133;B\x07echo $HOME\r\n\x1b]133;C\x07\x1b]133;D;0\x07",
    );
    let store = rec.store();
    for block in [
        rec.blocks().unwrap().remove(0),
        rec.recent_commands(1).unwrap().remove(0),
        store.timeline(1).unwrap().remove(0),
        store.recent(1).unwrap().remove(0),
        store.get(1).unwrap(),
        store.mission_command_block(1, "s1").unwrap().unwrap(),
    ] {
        assert_eq!(
            block.command_provenance,
            zet_blocks::CommandProvenance::Reconstructed
        );
        assert_eq!(block.command, "echo $HOME");
    }
    assert!(store
        .replay("s1")
        .unwrap()
        .starts_with("[command reconstructed] $ echo $HOME"));
}
