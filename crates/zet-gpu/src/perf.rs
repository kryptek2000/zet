use std::collections::HashMap;
use std::hash::Hash;
use std::time::{Duration, Instant};

pub(crate) const OBSERVATION_WINDOW: Duration = Duration::from_secs(5);
/// Upper edges (ms) for mutually exclusive inter-submission interval buckets:
/// [0,4), [4,8), [8,16), [16,32), [32,64), [64,128), [128,256), [256,inf).
pub(crate) const SUBMIT_INTERVAL_BUCKET_EDGES_MS: [u64; 7] = [4, 8, 16, 32, 64, 128, 256];
pub(crate) const SUBMIT_INTERVAL_BUCKETS: usize = SUBMIT_INTERVAL_BUCKET_EDGES_MS.len() + 1;
const INTERVAL_BUCKET_LABELS: [&str; 8] = [
    "submit_interval_0_4ms",
    "submit_interval_4_8ms",
    "submit_interval_8_16ms",
    "submit_interval_16_32ms",
    "submit_interval_32_64ms",
    "submit_interval_64_128ms",
    "submit_interval_128_256ms",
    "submit_interval_256ms_plus",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CacheKind {
    TerminalGlyphSlot,
    UiScalar,
    UiCluster,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AcquisitionOutcome {
    Acquired,
    Error,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PerfCounts {
    pub(crate) term_glyph_hits: u64,
    pub(crate) term_glyph_misses: u64,
    pub(crate) ui_scalar_hits: u64,
    pub(crate) ui_scalar_misses: u64,
    pub(crate) ui_cluster_hits: u64,
    pub(crate) ui_cluster_misses: u64,
    pub(crate) term_atlas_resets: u64,
    pub(crate) term_texture_bytes: u64,
    pub(crate) ui_texture_bytes: u64,
    pub(crate) term_vertex_bytes: u64,
    pub(crate) ui_vertex_bytes: u64,
    pub(crate) redraw_attempts: u64,
    pub(crate) acquisitions: u64,
    pub(crate) submissions: u64,
    pub(crate) acquisition_errors: u64,
    pub(crate) needs_draw_requests: u64,
    pub(crate) heartbeat_only_requests: u64,
    pub(crate) submit_interval_buckets: [u64; SUBMIT_INTERVAL_BUCKETS],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PerfWindow {
    pub(crate) window_ms: u64,
    pub(crate) counts: PerfCounts,
}

impl PerfWindow {
    pub(crate) fn format(&self) -> String {
        let c = &self.counts;
        let mut out = format!(
            "perf: window window_ms={} term_glyph_hits={} term_glyph_misses={} \
             ui_scalar_hits={} ui_scalar_misses={} ui_cluster_hits={} \
             ui_cluster_misses={} term_atlas_resets={} term_texture_bytes={} \
             ui_texture_bytes={} term_vertex_bytes={} ui_vertex_bytes={} \
             redraw_attempts={} acquisitions={} submissions={} \
             acquisition_errors={} needs_draw_requests={} \
             heartbeat_only_requests={}",
            self.window_ms,
            c.term_glyph_hits,
            c.term_glyph_misses,
            c.ui_scalar_hits,
            c.ui_scalar_misses,
            c.ui_cluster_hits,
            c.ui_cluster_misses,
            c.term_atlas_resets,
            c.term_texture_bytes,
            c.ui_texture_bytes,
            c.term_vertex_bytes,
            c.ui_vertex_bytes,
            c.redraw_attempts,
            c.acquisitions,
            c.submissions,
            c.acquisition_errors,
            c.needs_draw_requests,
            c.heartbeat_only_requests,
        );
        for (label, count) in INTERVAL_BUCKET_LABELS
            .iter()
            .zip(c.submit_interval_buckets.iter())
        {
            out.push(' ');
            out.push_str(label);
            out.push('=');
            out.push_str(&count.to_string());
        }
        out
    }
}

#[derive(Debug)]
pub(crate) struct PerfAccount {
    counts: PerfCounts,
    window_start: Option<Instant>,
    last_submission: Option<Instant>,
}

impl PerfAccount {
    pub(crate) fn new() -> Self {
        Self {
            counts: PerfCounts::default(),
            window_start: None,
            last_submission: None,
        }
    }

    pub(crate) fn record_cache_hit(&mut self, kind: CacheKind) {
        match kind {
            CacheKind::TerminalGlyphSlot => self.counts.term_glyph_hits += 1,
            CacheKind::UiScalar => self.counts.ui_scalar_hits += 1,
            CacheKind::UiCluster => self.counts.ui_cluster_hits += 1,
        }
    }

    pub(crate) fn record_cache_miss(&mut self, kind: CacheKind) {
        match kind {
            CacheKind::TerminalGlyphSlot => self.counts.term_glyph_misses += 1,
            CacheKind::UiScalar => self.counts.ui_scalar_misses += 1,
            CacheKind::UiCluster => self.counts.ui_cluster_misses += 1,
        }
    }

    pub(crate) fn record_terminal_atlas_reset(&mut self) {
        self.counts.term_atlas_resets += 1;
    }

    pub(crate) fn record_terminal_texture_payload(&mut self, payload: &[u8]) {
        self.counts.term_texture_bytes = self
            .counts
            .term_texture_bytes
            .saturating_add(payload.len() as u64);
    }

    pub(crate) fn record_ui_texture_payload(&mut self, payload: &[u8]) {
        self.counts.ui_texture_bytes = self
            .counts
            .ui_texture_bytes
            .saturating_add(payload.len() as u64);
    }

    pub(crate) fn record_vertex_uploads(&mut self, terminal_vertices: usize, ui_vertices: usize) {
        if terminal_vertices > 0 {
            self.counts.term_vertex_bytes = self
                .counts
                .term_vertex_bytes
                .saturating_add(vertex_payload_bytes(terminal_vertices));
        }
        if ui_vertices > 0 {
            self.counts.ui_vertex_bytes = self
                .counts
                .ui_vertex_bytes
                .saturating_add(vertex_payload_bytes(ui_vertices));
        }
    }

    pub(crate) fn record_acquisition(&mut self, outcome: AcquisitionOutcome) {
        match outcome {
            AcquisitionOutcome::Acquired => self.counts.acquisitions += 1,
            AcquisitionOutcome::Error => self.counts.acquisition_errors += 1,
        }
    }

    pub(crate) fn record_submission(&mut self, now: Instant) {
        self.counts.submissions += 1;
        if let Some(previous) = self.last_submission {
            let elapsed = now.saturating_duration_since(previous);
            let bucket = submit_interval_bucket(elapsed);
            self.counts.submit_interval_buckets[bucket] += 1;
        }
        self.last_submission = Some(now);
    }

    pub(crate) fn record_needs_draw_request(&mut self) {
        self.counts.needs_draw_requests += 1;
    }

    pub(crate) fn record_heartbeat_only_request(&mut self) {
        self.counts.heartbeat_only_requests += 1;
    }

    /// Account one completed redraw attempt and close the observation window
    /// when this activity lands at or after `window_start + 5s`. The closing
    /// redraw is included in the completed window; the next window starts at
    /// this activity. No timer or wake-up drives this; it only runs on an
    /// existing redraw.
    pub(crate) fn finish_redraw(&mut self, now: Instant) -> Option<PerfWindow> {
        self.counts.redraw_attempts += 1;
        let Some(start) = self.window_start else {
            self.window_start = Some(now);
            return None;
        };
        let elapsed = now.saturating_duration_since(start);
        if elapsed < OBSERVATION_WINDOW {
            return None;
        }
        let window_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        let counts = self.counts;
        self.counts = PerfCounts::default();
        self.window_start = Some(now);
        Some(PerfWindow { window_ms, counts })
    }

    #[cfg(test)]
    pub(crate) fn counts(&self) -> PerfCounts {
        self.counts
    }
}

pub(crate) fn enabled_instant(enabled: bool, clock: impl FnOnce() -> Instant) -> Option<Instant> {
    enabled.then(clock)
}

pub(crate) fn account_if_enabled(enabled: bool) -> Option<PerfAccount> {
    enabled.then(PerfAccount::new)
}

pub(crate) fn acquisition_outcome(result: &wgpu::CurrentSurfaceTexture) -> AcquisitionOutcome {
    match result {
        wgpu::CurrentSurfaceTexture::Success(_) | wgpu::CurrentSurfaceTexture::Suboptimal(_) => {
            AcquisitionOutcome::Acquired
        }
        wgpu::CurrentSurfaceTexture::Timeout
        | wgpu::CurrentSurfaceTexture::Occluded
        | wgpu::CurrentSurfaceTexture::Outdated
        | wgpu::CurrentSurfaceTexture::Lost
        | wgpu::CurrentSurfaceTexture::Validation => AcquisitionOutcome::Error,
    }
}

pub(crate) fn submit_interval_bucket(elapsed: Duration) -> usize {
    let mut bucket = 0;
    for edge in SUBMIT_INTERVAL_BUCKET_EDGES_MS {
        if elapsed >= Duration::from_millis(edge) {
            bucket += 1;
        } else {
            break;
        }
    }
    bucket
}

pub(crate) fn vertex_payload_bytes(vertices: usize) -> u64 {
    (vertices as u64).saturating_mul(std::mem::size_of::<crate::quad::Vertex>() as u64)
}

pub(crate) fn lookup_cached<K: Eq + Hash, V: Copy>(
    cache: &HashMap<K, V>,
    key: &K,
    perf: Option<&mut PerfAccount>,
    kind: CacheKind,
) -> Option<V> {
    let value = cache.get(key).copied();
    if let Some(perf) = perf {
        if value.is_some() {
            perf.record_cache_hit(kind);
        } else {
            perf.record_cache_miss(kind);
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn cache_counters_are_separate_for_terminal_ui_scalar_and_ui_cluster() {
        let mut perf = PerfAccount::new();
        perf.record_cache_hit(CacheKind::TerminalGlyphSlot);
        perf.record_cache_miss(CacheKind::TerminalGlyphSlot);
        perf.record_cache_miss(CacheKind::TerminalGlyphSlot);
        perf.record_cache_hit(CacheKind::UiScalar);
        perf.record_cache_hit(CacheKind::UiScalar);
        perf.record_cache_miss(CacheKind::UiScalar);
        perf.record_cache_hit(CacheKind::UiCluster);
        perf.record_cache_miss(CacheKind::UiCluster);
        perf.record_cache_miss(CacheKind::UiCluster);
        perf.record_cache_miss(CacheKind::UiCluster);
        perf.record_terminal_atlas_reset();

        let counts = perf.counts();
        assert_eq!(counts.term_glyph_hits, 1);
        assert_eq!(counts.term_glyph_misses, 2);
        assert_eq!(counts.ui_scalar_hits, 2);
        assert_eq!(counts.ui_scalar_misses, 1);
        assert_eq!(counts.ui_cluster_hits, 1);
        assert_eq!(counts.ui_cluster_misses, 3);
        assert_eq!(counts.term_atlas_resets, 1);
    }

    #[test]
    fn texture_and_vertex_payload_bytes_are_exact() {
        let mut perf = PerfAccount::new();
        let terminal_payload = vec![0u8; 12 * 8 * 4];
        let ui_payload = vec![0u8; 6 * 5 * 4];
        perf.record_terminal_texture_payload(&terminal_payload);
        perf.record_terminal_texture_payload(&terminal_payload[..8]);
        perf.record_ui_texture_payload(&ui_payload);

        let counts = perf.counts();
        assert_eq!(counts.term_texture_bytes, 392);
        assert_eq!(counts.ui_texture_bytes, 120);

        perf.record_vertex_uploads(3, 2);
        let counts = perf.counts();
        assert_eq!(counts.term_vertex_bytes, 3 * 32);
        assert_eq!(counts.ui_vertex_bytes, 2 * 32);
        assert_eq!(vertex_payload_bytes(0), 0);
        assert_eq!(vertex_payload_bytes(1), 32);
        assert_eq!(vertex_payload_bytes(7), 7 * 32);
    }

    #[test]
    fn zero_vertex_uploads_record_no_vertex_bytes() {
        let mut perf = PerfAccount::new();
        perf.record_vertex_uploads(0, 0);
        let counts = perf.counts();
        assert_eq!(counts.term_vertex_bytes, 0);
        assert_eq!(counts.ui_vertex_bytes, 0);

        perf.record_vertex_uploads(0, 4);
        let counts = perf.counts();
        assert_eq!(counts.term_vertex_bytes, 0);
        assert_eq!(counts.ui_vertex_bytes, 4 * 32);

        perf.record_vertex_uploads(2, 0);
        let counts = perf.counts();
        assert_eq!(counts.term_vertex_bytes, 2 * 32);
        assert_eq!(counts.ui_vertex_bytes, 4 * 32);
    }

    #[test]
    fn failed_acquisition_counts_an_error_not_submission_or_interval() {
        for result in [
            wgpu::CurrentSurfaceTexture::Timeout,
            wgpu::CurrentSurfaceTexture::Occluded,
            wgpu::CurrentSurfaceTexture::Outdated,
            wgpu::CurrentSurfaceTexture::Lost,
            wgpu::CurrentSurfaceTexture::Validation,
        ] {
            assert_eq!(acquisition_outcome(&result), AcquisitionOutcome::Error);
        }

        let mut perf = PerfAccount::new();
        perf.record_acquisition(AcquisitionOutcome::Acquired);
        perf.record_acquisition(AcquisitionOutcome::Error);
        perf.record_acquisition(AcquisitionOutcome::Error);
        let counts = perf.counts();
        assert_eq!(counts.acquisitions, 1);
        assert_eq!(counts.acquisition_errors, 2);
        assert_eq!(counts.submissions, 0);
        assert_eq!(counts.submit_interval_buckets, [0; SUBMIT_INTERVAL_BUCKETS]);
    }

    #[test]
    fn submit_interval_buckets_cover_exact_boundaries() {
        assert_eq!(submit_interval_bucket(Duration::ZERO), 0);
        assert_eq!(submit_interval_bucket(Duration::from_nanos(3_999_000)), 0);
        assert_eq!(submit_interval_bucket(Duration::from_millis(4)), 1);
        assert_eq!(submit_interval_bucket(Duration::from_nanos(7_999_000)), 1);
        assert_eq!(submit_interval_bucket(Duration::from_millis(8)), 2);
        assert_eq!(submit_interval_bucket(Duration::from_millis(16)), 3);
        assert_eq!(submit_interval_bucket(Duration::from_millis(32)), 4);
        assert_eq!(submit_interval_bucket(Duration::from_millis(64)), 5);
        assert_eq!(submit_interval_bucket(Duration::from_millis(128)), 6);
        assert_eq!(submit_interval_bucket(Duration::from_millis(256)), 7);
        assert_eq!(submit_interval_bucket(Duration::from_secs(10)), 7);
    }

    #[test]
    fn submission_intervals_are_between_consecutive_submission_calls() {
        let t0 = Instant::now();
        let mut perf = PerfAccount::new();
        perf.record_submission(t0);
        let counts = perf.counts();
        assert_eq!(counts.submissions, 1);
        assert_eq!(counts.submit_interval_buckets, [0; SUBMIT_INTERVAL_BUCKETS]);

        perf.record_submission(t0 + Duration::from_millis(4));
        perf.record_submission(t0 + Duration::from_millis(6));
        perf.record_submission(t0 + Duration::from_millis(262));
        let counts = perf.counts();
        assert_eq!(counts.submissions, 4);
        assert_eq!(counts.submit_interval_buckets[1], 1);
        assert_eq!(counts.submit_interval_buckets[0], 1);
        assert_eq!(counts.submit_interval_buckets[7], 1);
        assert_eq!(counts.submit_interval_buckets.iter().sum::<u64>(), 3);
    }

    #[test]
    fn redraw_requests_keep_needs_draw_and_heartbeat_only_separate() {
        let mut perf = PerfAccount::new();
        perf.record_needs_draw_request();
        perf.record_needs_draw_request();
        perf.record_heartbeat_only_request();
        let counts = perf.counts();
        assert_eq!(counts.needs_draw_requests, 2);
        assert_eq!(counts.heartbeat_only_requests, 1);
    }

    #[test]
    fn five_second_window_emits_once_on_activity_and_resets_counts() {
        let t0 = Instant::now();
        let mut perf = PerfAccount::new();
        perf.record_cache_hit(CacheKind::UiScalar);

        assert_eq!(perf.finish_redraw(t0), None);
        assert_eq!(perf.finish_redraw(t0 + Duration::from_millis(4_999)), None);
        assert_eq!(
            perf.finish_redraw(t0 + OBSERVATION_WINDOW),
            Some(PerfWindow {
                window_ms: 5_000,
                counts: PerfCounts {
                    ui_scalar_hits: 1,
                    redraw_attempts: 3,
                    ..PerfCounts::default()
                },
            })
        );
        assert_eq!(perf.counts().redraw_attempts, 0);

        assert_eq!(perf.finish_redraw(t0 + Duration::from_millis(9_999)), None);
        assert_eq!(
            perf.finish_redraw(t0 + Duration::from_millis(10_000)),
            Some(PerfWindow {
                window_ms: 5_000,
                counts: PerfCounts {
                    redraw_attempts: 2,
                    ..PerfCounts::default()
                },
            })
        );
    }

    #[test]
    fn window_waits_for_existing_activity_and_handles_long_gaps() {
        let t0 = Instant::now();
        let mut perf = PerfAccount::new();
        assert_eq!(perf.finish_redraw(t0), None);
        assert_eq!(
            perf.finish_redraw(t0 + Duration::from_secs(12)),
            Some(PerfWindow {
                window_ms: 12_000,
                counts: PerfCounts {
                    redraw_attempts: 2,
                    ..PerfCounts::default()
                },
            })
        );
        assert_eq!(perf.finish_redraw(t0 + Duration::from_millis(12_500)), None);
    }

    #[test]
    fn aggregate_format_is_fixed_size_numeric_and_content_free() {
        let t0 = Instant::now();
        let mut perf = PerfAccount::new();
        perf.record_cache_hit(CacheKind::TerminalGlyphSlot);
        perf.record_terminal_texture_payload(&[1, 2, 3, 4]);
        perf.record_vertex_uploads(1, 0);
        perf.record_needs_draw_request();
        assert_eq!(perf.finish_redraw(t0), None);
        let window = perf.finish_redraw(t0 + OBSERVATION_WINDOW);
        assert!(window.is_some(), "completed window emits aggregate");
        let window = window.unwrap();
        let line = window.format();
        let mut parts = line.split_whitespace();
        assert_eq!(parts.next(), Some("perf:"));
        assert_eq!(parts.next(), Some("window"));
        let mut keys = Vec::new();
        for part in parts {
            let (key, value) = part.split_once('=').expect("key=value field");
            value.parse::<u64>().expect("numeric field");
            keys.push(key);
        }
        assert_eq!(
            keys,
            [
                "window_ms",
                "term_glyph_hits",
                "term_glyph_misses",
                "ui_scalar_hits",
                "ui_scalar_misses",
                "ui_cluster_hits",
                "ui_cluster_misses",
                "term_atlas_resets",
                "term_texture_bytes",
                "ui_texture_bytes",
                "term_vertex_bytes",
                "ui_vertex_bytes",
                "redraw_attempts",
                "acquisitions",
                "submissions",
                "acquisition_errors",
                "needs_draw_requests",
                "heartbeat_only_requests",
                "submit_interval_0_4ms",
                "submit_interval_4_8ms",
                "submit_interval_8_16ms",
                "submit_interval_16_32ms",
                "submit_interval_32_64ms",
                "submit_interval_64_128ms",
                "submit_interval_128_256ms",
                "submit_interval_256ms_plus",
            ]
        );
        assert!(line.contains("term_glyph_hits=1"));
        assert!(line.contains("term_texture_bytes=4"));
        assert!(line.contains("term_vertex_bytes=32"));
        assert!(line.contains("redraw_attempts=2"));
        assert!(line.contains("needs_draw_requests=1"));
        assert!(!line.contains("PRIVATE_TERMINAL_CONTENT"));
    }

    #[test]
    fn disabled_perf_does_not_read_clock_count_or_build_an_account() {
        let clock_called = AtomicBool::new(false);
        assert!(enabled_instant(false, || {
            clock_called.store(true, Ordering::SeqCst);
            Instant::now()
        })
        .is_none());
        assert!(!clock_called.load(Ordering::SeqCst));

        let clock_called = AtomicBool::new(false);
        assert!(enabled_instant(true, || {
            clock_called.store(true, Ordering::SeqCst);
            Instant::now()
        })
        .is_some());
        assert!(clock_called.load(Ordering::SeqCst));

        let mut disabled = account_if_enabled(false);
        assert!(disabled.is_none());
        assert!(account_if_enabled(true).is_some());
        assert!(lookup_cached(
            &HashMap::<char, u32>::from([('a', 7)]),
            &'a',
            disabled.as_mut(),
            CacheKind::TerminalGlyphSlot
        )
        .is_some());
        assert!(lookup_cached(
            &HashMap::<char, u32>::from([('a', 7)]),
            &'b',
            disabled.as_mut(),
            CacheKind::TerminalGlyphSlot
        )
        .is_none());
    }
}
