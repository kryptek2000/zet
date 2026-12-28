// RED regressions for public placeholder exposure. Test-only.

use zet_blocks::{Block, Store};

#[test]
fn unknown_exit_does_not_expose_internal_placeholder() {
    let store = Store::open_in_memory().unwrap();
    let id = store
        .append(&Block {
            id: 0,
            session: "s1".to_string(),
            command: "echo hi".to_string(),
            output: "hi\n".to_string(),
            exit_status: zet_blocks::ExitStatus::Unknown,
            cwd: zet_blocks::Cwd::Legacy("/tmp".to_string()),
            command_provenance: zet_blocks::CommandProvenance::Unknown,
            git_branch: zet_blocks::GitBranch::Unknown,
            duration: zet_blocks::Duration::Observed(3),
        })
        .unwrap();
    let got = store.get(id).unwrap();
    assert!(
        got.exit_status.is_unknown(),
        "unknown exit did not stay unknown"
    );
    assert!(
        got.exit_status.code().is_none(),
        "unknown exit exposed a numeric code"
    );
    assert!(
        !got.exit_status.is_reported_success(),
        "unknown exit classified as success"
    );
}
