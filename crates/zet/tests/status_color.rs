use zet::window::panels::{exit_status_color, rail_command_status_ink, status_color, StatusTone};
use zet_blocks::ExitStatus;
use zet_gpu::renderer::{PANEL_CYAN, PANEL_MUTED, PANEL_RED, PANEL_TEAL};

#[test]
fn status_color_known_zero_uses_success_palette() {
    assert_eq!(status_color(StatusTone::Success), PANEL_TEAL);
    assert_eq!(exit_status_color(ExitStatus::Known(0)), PANEL_TEAL);
}

#[test]
fn status_color_known_nonzero_uses_failure_palette() {
    assert_eq!(status_color(StatusTone::Failure), PANEL_RED);
    assert_eq!(exit_status_color(ExitStatus::Known(1)), PANEL_RED);
    assert_eq!(exit_status_color(ExitStatus::Known(-1)), PANEL_RED);
    assert_eq!(exit_status_color(ExitStatus::Known(7)), PANEL_RED);
}

#[test]
fn status_color_unknown_and_all_legacy_use_neutral_palette() {
    assert_eq!(status_color(StatusTone::Neutral), PANEL_MUTED);
    assert_eq!(exit_status_color(ExitStatus::Unknown), PANEL_MUTED);
    assert_eq!(exit_status_color(ExitStatus::Legacy(0)), PANEL_MUTED);
    assert_eq!(exit_status_color(ExitStatus::Legacy(7)), PANEL_MUTED);
    assert_eq!(exit_status_color(ExitStatus::Legacy(-1)), PANEL_MUTED);
}

#[test]
fn rail_command_status_ink_neutral_stays_muted_even_selected() {
    assert_eq!(
        rail_command_status_ink(StatusTone::Neutral, true),
        PANEL_MUTED
    );
    assert_eq!(
        rail_command_status_ink(StatusTone::Neutral, false),
        PANEL_MUTED
    );
}

#[test]
fn rail_command_status_ink_selected_success_stays_focus_cyan() {
    assert_eq!(
        rail_command_status_ink(StatusTone::Success, true),
        PANEL_CYAN
    );
    assert_eq!(
        rail_command_status_ink(StatusTone::Success, false),
        PANEL_TEAL
    );
}

#[test]
fn rail_command_status_ink_failure_is_red() {
    assert_eq!(
        rail_command_status_ink(StatusTone::Failure, true),
        PANEL_RED
    );
    assert_eq!(
        rail_command_status_ink(StatusTone::Failure, false),
        PANEL_RED
    );
}
