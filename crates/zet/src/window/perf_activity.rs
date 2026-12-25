#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RedrawRequestKind {
    NeedsDraw,
    HeartbeatOnly,
}

/// Classify an actual `request_redraw()` call. Precedence: `needs_draw` wins
/// when both a requested draw and the heartbeat are due, so heartbeat-only
/// counts never include a frame that also had a real state change pending.
pub(super) fn redraw_request_kind(
    needs_draw: bool,
    heartbeat_due: bool,
) -> Option<RedrawRequestKind> {
    if needs_draw {
        Some(RedrawRequestKind::NeedsDraw)
    } else if heartbeat_due {
        Some(RedrawRequestKind::HeartbeatOnly)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redraw_request_precedence_prefers_needs_draw_over_heartbeat() {
        assert_eq!(
            redraw_request_kind(true, true),
            Some(RedrawRequestKind::NeedsDraw)
        );
        assert_eq!(
            redraw_request_kind(true, false),
            Some(RedrawRequestKind::NeedsDraw)
        );
        assert_eq!(
            redraw_request_kind(false, true),
            Some(RedrawRequestKind::HeartbeatOnly)
        );
        assert_eq!(redraw_request_kind(false, false), None);
    }
}
