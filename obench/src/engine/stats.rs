use std::collections::BTreeMap;

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

/// Most samples of each kind kept for percentiles (memory guard); every
/// sample is still counted, and stall counting is never capped.
pub const SAMPLE_CAP: usize = 100_000;
/// An inter-chunk gap at or above this is a mid-stream stall.
pub const STALL_GAP_MS: u64 = 1_000;

#[derive(Clone, Debug, Default)]
pub struct RequestOutcome {
    pub status: u16,
    pub ttfb_ms: u64,
    pub total_ms: u64,
    pub in_tokens: u64,
    pub out_tokens: u64,
    pub usage_estimated: bool,
    pub gaps_ms: Vec<u64>,
    /// Why a 200 answer did not arrive whole (see `load::incomplete`); such a
    /// request counts as an error, not a success.
    pub incomplete: Option<&'static str>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    Pass,
    Fail(Vec<String>),
}

#[derive(Default)]
pub struct Stats {
    pub ok: u64,
    pub rejected: u64,
    pub error: u64,
    /// Answers that came with a 200 but not whole, by cause; each is also
    /// counted in `error`.
    pub incomplete: BTreeMap<&'static str, u64>,
    pub ttfb: Reservoir<u64>,
    pub total: Reservoir<u64>,
    pub statuses: BTreeMap<u16, u64>,
    pub in_tokens: u64,
    pub out_tokens: u64,
    pub any_estimated: bool,
    /// True if a sample window saw zero completions while load was active.
    pub stalled: bool,
    pub gaps: Reservoir<u64>,
    pub stall_events: u64,
    /// Per-request decode speed (out tokens / decode second), 200s only.
    pub decode_tps: Reservoir<f64>,
}

/// A uniform random sample of at most `cap` of the values pushed (Vitter's
/// algorithm R): once full, the n-th value replaces a kept one with
/// probability cap/n, so a long run's percentiles weigh its late traffic as
/// much as its early traffic, in bounded memory.
#[derive(Clone, Debug)]
pub struct Reservoir<T> {
    kept: Vec<T>,
    seen: u64,
    cap: usize,
    rng: StdRng,
}

impl<T> Default for Reservoir<T> {
    fn default() -> Self {
        Self::with_cap(SAMPLE_CAP)
    }
}

impl<T> Reservoir<T> {
    pub fn with_cap(cap: usize) -> Self {
        Reservoir {
            kept: Vec::new(),
            seen: 0,
            cap,
            // A fixed seed: the same run keeps the same samples.
            rng: StdRng::seed_from_u64(0x0be7c4),
        }
    }

    pub fn push(&mut self, v: T) {
        self.seen += 1;
        if self.kept.len() < self.cap {
            self.kept.push(v);
        } else {
            let slot = self.rng.gen_range(0..self.seen);
            if let Some(kept) = self.kept.get_mut(slot as usize) {
                *kept = v;
            }
        }
    }

    /// Every value pushed, kept or not.
    pub fn seen(&self) -> u64 {
        self.seen
    }

    pub fn kept(&self) -> &[T] {
        &self.kept
    }
}

#[derive(Clone, Debug)]
pub struct Summary {
    pub attempts: u64,
    pub completed: u64,
    pub rejected: u64,
    pub errors: u64,
    /// Of `errors`, answers that came with a 200 but not whole.
    pub incomplete: u64,
    pub error_rate: f64,
    pub req_per_s: f64,
    pub p50_ttfb_ms: u64,
    pub p90_ttfb_ms: u64,
    pub p99_ttfb_ms: u64,
    pub p50_total_ms: u64,
    pub p99_total_ms: u64,
    pub in_tokens: u64,
    pub out_tokens: u64,
    pub any_estimated: bool,
    pub verdict: Verdict,
    pub p50_gap_ms: u64,
    pub p99_gap_ms: u64,
    pub gap_samples: u64,
    pub stall_events: u64,
    /// Aggregate output-token throughput: out_tokens / elapsed wall time.
    pub agg_out_tok_per_s: f64,
    /// Per-stream decode speed percentiles across completed requests.
    pub p50_decode_tps: f64,
    pub p10_decode_tps: f64,
    pub decode_samples: u64,
}

/// Decide whether a sequence of per-tick completed-request counts constitutes a
/// stall. Returns `true` when the gateway should be flagged stalled.
///
/// Rules (pure, no I/O — extracted so the unit test can drive it directly):
/// - `conc > 0` — there must be active workers or the check is vacuous.
/// - `stopped == false` — the stop flag is not set (run is still live).
/// - `consecutive_zeros >= threshold` — at least `threshold` consecutive sample
///   windows have observed zero new completions.
///
/// Threshold is 2: one zero tick might be a legitimately slow request whose
/// response hasn't landed yet; two consecutive zeros (each the sampler interval,
/// default ~10 s) means 20 s of silence with live workers — that is a stall.
pub fn is_stall(consecutive_zeros: u32, threshold: u32, conc: u32, stopped: bool) -> bool {
    !stopped && conc > 0 && consecutive_zeros >= threshold
}

/// Nearest-rank percentile over samples sorted ascending: the smallest
/// sample at or above `p`% of them, the `ceil(p/100 * n)`-th.
fn nearest_rank<T: Copy + Default>(sorted: &[T], p: f64) -> T {
    if sorted.is_empty() {
        return T::default();
    }
    let rank = (p * sorted.len() as f64 / 100.0).ceil() as usize;
    sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
}

/// The counters of a run: cheap to copy out from under the stats lock.
#[derive(Clone, Copy, Debug, Default)]
pub struct Counts {
    pub ok: u64,
    pub rejected: u64,
    pub error: u64,
    pub incomplete: u64,
    pub in_tokens: u64,
    pub out_tokens: u64,
    pub any_estimated: bool,
    pub stalled: bool,
    pub stall_events: u64,
}

/// The latency and speed samples of a run, copied out so they can be sorted
/// without holding the stats lock the load workers need; at most
/// `SAMPLE_CAP` of each, with how many were measured.
#[derive(Clone, Debug, Default)]
pub struct Samples {
    pub ttfb: Vec<u64>,
    pub total: Vec<u64>,
    pub gaps: Vec<u64>,
    pub decode_tps: Vec<f64>,
    pub gaps_seen: u64,
    pub decode_seen: u64,
}

/// The percentiles of one set of samples.
#[derive(Clone, Copy, Debug, Default)]
pub struct Tails {
    pub p50_ttfb_ms: u64,
    pub p90_ttfb_ms: u64,
    pub p99_ttfb_ms: u64,
    pub p50_total_ms: u64,
    pub p99_total_ms: u64,
    pub p50_gap_ms: u64,
    pub p99_gap_ms: u64,
    pub gap_samples: u64,
    pub p50_decode_tps: f64,
    pub p10_decode_tps: f64,
    pub decode_samples: u64,
}

impl Samples {
    /// Sort each vector once and read the percentiles off it.
    pub fn tails(mut self) -> Tails {
        self.ttfb.sort_unstable();
        self.total.sort_unstable();
        self.gaps.sort_unstable();
        // Decode samples are NaN-free by construction (finite tokens over a
        // positive-ms window), so total order holds.
        self.decode_tps
            .sort_by(|a, b| a.partial_cmp(b).expect("decode samples are never NaN"));
        Tails {
            p50_ttfb_ms: nearest_rank(&self.ttfb, 50.0),
            p90_ttfb_ms: nearest_rank(&self.ttfb, 90.0),
            p99_ttfb_ms: nearest_rank(&self.ttfb, 99.0),
            p50_total_ms: nearest_rank(&self.total, 50.0),
            p99_total_ms: nearest_rank(&self.total, 99.0),
            p50_gap_ms: nearest_rank(&self.gaps, 50.0),
            p99_gap_ms: nearest_rank(&self.gaps, 99.0),
            gap_samples: self.gaps_seen,
            p50_decode_tps: nearest_rank(&self.decode_tps, 50.0),
            p10_decode_tps: nearest_rank(&self.decode_tps, 10.0),
            decode_samples: self.decode_seen,
        }
    }
}

impl Stats {
    pub fn record(&mut self, r: &RequestOutcome) {
        *self.statuses.entry(r.status).or_insert(0) += 1;
        if let Some(cause) = r.incomplete {
            self.error += 1;
            *self.incomplete.entry(cause).or_insert(0) += 1;
            self.stall_events += r.gaps_ms.iter().filter(|&&g| g >= STALL_GAP_MS).count() as u64;
            return;
        }
        match r.status {
            200 => {
                self.ok += 1;
                self.ttfb.push(r.ttfb_ms);
                self.total.push(r.total_ms);
                self.in_tokens += r.in_tokens;
                self.out_tokens += r.out_tokens;
                let decode_ms = r.total_ms.saturating_sub(r.ttfb_ms);
                if r.out_tokens > 0 && decode_ms > 0 {
                    self.decode_tps
                        .push(r.out_tokens as f64 * 1000.0 / decode_ms as f64);
                }
                if r.usage_estimated {
                    self.any_estimated = true;
                }
                for &g in &r.gaps_ms {
                    if g >= STALL_GAP_MS {
                        self.stall_events += 1;
                    }
                    self.gaps.push(g);
                }
            }
            429 => self.rejected += 1,
            _ => self.error += 1,
        }
    }

    pub fn counts(&self) -> Counts {
        Counts {
            ok: self.ok,
            rejected: self.rejected,
            error: self.error,
            incomplete: self.incomplete.values().sum(),
            in_tokens: self.in_tokens,
            out_tokens: self.out_tokens,
            any_estimated: self.any_estimated,
            stalled: self.stalled,
            stall_events: self.stall_events,
        }
    }

    pub fn samples(&self) -> Samples {
        Samples {
            ttfb: self.ttfb.kept().to_vec(),
            total: self.total.kept().to_vec(),
            gaps: self.gaps.kept().to_vec(),
            decode_tps: self.decode_tps.kept().to_vec(),
            gaps_seen: self.gaps.seen(),
            decode_seen: self.decode_tps.seen(),
        }
    }

    /// The whole summary in one go: sorts every sample vector, so a live view
    /// should call `counts()` per frame and `samples().tails()` now and then.
    pub fn summarize(&self, elapsed_s: f64, max_error_rate: f64) -> Summary {
        Summary::new(
            self.counts(),
            self.samples().tails(),
            elapsed_s,
            max_error_rate,
        )
    }
}

impl Summary {
    pub fn new(counts: Counts, tails: Tails, elapsed_s: f64, max_error_rate: f64) -> Summary {
        let attempts = counts.ok + counts.rejected + counts.error;
        let error_rate = if attempts > 0 {
            counts.error as f64 / attempts as f64
        } else {
            0.0
        };
        let per_second = |n: u64| {
            if elapsed_s > 0.0 {
                n as f64 / elapsed_s
            } else {
                0.0
            }
        };
        let mut issues = Vec::new();
        if error_rate > max_error_rate {
            issues.push(format!(
                "error rate {:.2}% exceeded threshold {:.2}%",
                error_rate * 100.0,
                max_error_rate * 100.0
            ));
        }
        if counts.stalled {
            issues.push("traffic stalled: a sample window saw zero completions".to_string());
        }
        let verdict = if issues.is_empty() {
            Verdict::Pass
        } else {
            Verdict::Fail(issues)
        };
        Summary {
            attempts,
            completed: counts.ok,
            rejected: counts.rejected,
            errors: counts.error,
            incomplete: counts.incomplete,
            error_rate,
            req_per_s: per_second(counts.ok),
            p50_ttfb_ms: tails.p50_ttfb_ms,
            p90_ttfb_ms: tails.p90_ttfb_ms,
            p99_ttfb_ms: tails.p99_ttfb_ms,
            p50_total_ms: tails.p50_total_ms,
            p99_total_ms: tails.p99_total_ms,
            in_tokens: counts.in_tokens,
            out_tokens: counts.out_tokens,
            any_estimated: counts.any_estimated,
            verdict,
            p50_gap_ms: tails.p50_gap_ms,
            p99_gap_ms: tails.p99_gap_ms,
            gap_samples: tails.gap_samples,
            stall_events: counts.stall_events,
            agg_out_tok_per_s: per_second(counts.out_tokens),
            p50_decode_tps: tails.p50_decode_tps,
            p10_decode_tps: tails.p10_decode_tps,
            decode_samples: tails.decode_samples,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(ttfb: u64, total: u64) -> RequestOutcome {
        RequestOutcome {
            status: 200,
            ttfb_ms: ttfb,
            total_ms: total,
            in_tokens: 10,
            out_tokens: 20,
            usage_estimated: false,
            gaps_ms: Vec::new(),
            incomplete: None,
        }
    }

    #[test]
    fn percentile_nearest_rank() {
        let v = vec![10, 20, 30, 40, 50];
        assert_eq!(nearest_rank(&v, 50.0), 30);
        assert_eq!(nearest_rank(&v, 99.0), 50);
        assert_eq!(nearest_rank::<u64>(&[], 50.0), 0);
        // 1..=100: the p-th percentile is the p-th sample, so p99 is not
        // the maximum.
        let v: Vec<u64> = (1..=100).collect();
        assert_eq!(nearest_rank(&v, 50.0), 50);
        assert_eq!(nearest_rank(&v, 99.0), 99);
        assert_eq!(nearest_rank(&v, 100.0), 100);
        assert_eq!(nearest_rank(&v, 0.0), 1);
    }

    #[test]
    fn a_slow_phase_after_a_long_fast_one_moves_the_tail() {
        let mut s = Stats {
            total: Reservoir::with_cap(1_000),
            ..Default::default()
        };
        for _ in 0..30_000 {
            s.record(&ok(10, 100));
        }
        for _ in 0..10_000 {
            s.record(&ok(10, 5_000));
        }
        // A quarter of the run was slow: its p99 is slow, and the kept
        // samples hold about a quarter of them.
        let sum = s.summarize(1.0, 1.0);
        assert_eq!(sum.p99_total_ms, 5_000);
        assert_eq!(sum.p50_total_ms, 100);
        let slow = s.total.kept().iter().filter(|&&t| t == 5_000).count();
        assert!((150..=350).contains(&slow), "{slow} of 1000 kept are slow");
    }

    #[test]
    fn tails_sort_the_samples_and_counts_plus_tails_make_the_same_summary() {
        let mut s = Stats::default();
        for (ttfb, total) in [(50, 400), (10, 100), (30, 300), (20, 200), (40, 500)] {
            s.record(&ok(ttfb, total));
        }
        let tails = s.samples().tails();
        assert_eq!(tails.p50_ttfb_ms, 30);
        assert_eq!(tails.p99_ttfb_ms, 50);
        assert_eq!(tails.p50_total_ms, 300);
        let whole = s.summarize(2.0, 0.05);
        let parts = Summary::new(s.counts(), tails, 2.0, 0.05);
        assert_eq!(parts.completed, whole.completed);
        assert_eq!(parts.req_per_s, whole.req_per_s);
        assert_eq!(parts.p90_ttfb_ms, whole.p90_ttfb_ms);
        assert_eq!(parts.p50_decode_tps, whole.p50_decode_tps);
        assert_eq!(parts.verdict, whole.verdict);
    }

    #[test]
    fn clean_run_passes() {
        let mut s = Stats::default();
        for _ in 0..100 {
            s.record(&ok(10, 20));
        }
        let sum = s.summarize(10.0, 0.05);
        assert_eq!(sum.verdict, Verdict::Pass);
        assert_eq!(sum.completed, 100);
        assert!((sum.req_per_s - 10.0).abs() < 0.01);
    }

    #[test]
    fn high_error_rate_fails() {
        let mut s = Stats::default();
        for _ in 0..90 {
            s.record(&ok(10, 20));
        }
        for _ in 0..10 {
            s.record(&RequestOutcome {
                status: 500,
                ttfb_ms: 0,
                total_ms: 0,
                in_tokens: 0,
                out_tokens: 0,
                usage_estimated: false,
                gaps_ms: Vec::new(),
                incomplete: None,
            });
        }
        let sum = s.summarize(10.0, 0.05);
        match sum.verdict {
            Verdict::Fail(v) => assert!(v[0].contains("error rate")),
            _ => panic!("expected fail"),
        }
    }

    #[test]
    fn stall_fails_even_with_no_errors() {
        let mut s = Stats::default();
        s.record(&ok(10, 20));
        s.stalled = true;
        let sum = s.summarize(10.0, 0.05);
        assert!(matches!(sum.verdict, Verdict::Fail(_)));
    }

    #[test]
    fn an_incomplete_answer_is_an_error_and_no_sample() {
        let mut s = Stats::default();
        s.record(&ok(10, 20));
        let mut cut = ok(500, 9_000);
        cut.gaps_ms = vec![5, 1_500];
        cut.incomplete = Some("body cut off");
        s.record(&cut);
        let sum = s.summarize(1.0, 1.0);
        assert_eq!((sum.completed, sum.errors, sum.incomplete), (1, 1, 1));
        assert_eq!(s.incomplete.get("body cut off"), Some(&1));
        assert_eq!(sum.p99_total_ms, 20, "its latency is not a success's");
        assert_eq!(sum.out_tokens, 20, "nor its tokens");
        assert_eq!(sum.gap_samples, 0);
        assert_eq!(sum.stall_events, 1, "its stall still counts");
    }

    #[test]
    fn rejected_429_is_not_an_error() {
        let mut s = Stats::default();
        s.record(&RequestOutcome {
            status: 429,
            ttfb_ms: 0,
            total_ms: 0,
            in_tokens: 0,
            out_tokens: 0,
            usage_estimated: false,
            gaps_ms: Vec::new(),
            incomplete: None,
        });
        let sum = s.summarize(1.0, 0.0);
        assert_eq!(sum.errors, 0);
        assert_eq!(sum.rejected, 1);
    }

    #[test]
    fn gaps_aggregate_into_summary() {
        let mut s = Stats::default();
        let mut o = ok(10, 20);
        o.gaps_ms = vec![5, 5, 6, 1200]; // one stall (>= 1000ms)
        s.record(&o);
        let sum = s.summarize(1.0, 0.05);
        assert_eq!(sum.gap_samples, 4);
        assert_eq!(sum.stall_events, 1);
        assert!(sum.p50_gap_ms <= 6);
        assert_eq!(sum.p99_gap_ms, 1200);
    }

    #[test]
    fn no_gaps_yields_zero_gap_summary() {
        let mut s = Stats::default();
        s.record(&ok(10, 20));
        let sum = s.summarize(1.0, 0.05);
        assert_eq!(sum.gap_samples, 0);
        assert_eq!(sum.stall_events, 0);
        assert_eq!(sum.p99_gap_ms, 0);
    }

    #[test]
    fn gap_reservoir_is_capped() {
        let mut s = Stats::default();
        let mut o = ok(10, 20);
        o.gaps_ms = vec![5; SAMPLE_CAP + 100];
        s.record(&o);
        assert_eq!(s.gaps.kept().len(), SAMPLE_CAP);
        assert_eq!(s.gaps.seen(), SAMPLE_CAP as u64 + 100);
        // stall counting is NOT capped
        let mut o2 = ok(10, 20);
        o2.gaps_ms = vec![2000; 3];
        s.record(&o2);
        assert_eq!(s.stall_events, 3);
    }

    // ── stall watchdog decision logic ─────────────────────────────────────────

    #[test]
    fn stall_watchdog_not_triggered_below_threshold() {
        // 1 consecutive zero: below threshold of 2 → not a stall.
        assert!(!is_stall(1, 2, 8, false));
    }

    #[test]
    fn stall_watchdog_triggers_at_threshold() {
        // 2 consecutive zeros with conc > 0 and not stopped → stall.
        assert!(is_stall(2, 2, 8, false));
    }

    #[test]
    fn stall_watchdog_suppressed_when_stopped() {
        // Even 3 zeros: if the stop flag is set the run is winding down — not a stall.
        assert!(!is_stall(3, 2, 8, true));
    }

    #[test]
    fn stall_watchdog_suppressed_when_no_workers() {
        // Zero concurrency means no load is expected — do not flag.
        assert!(!is_stall(5, 2, 0, false));
    }

    #[test]
    fn stall_watchdog_progress_resets_trigger() {
        // Simulate: [0, 0, progress, 0] → consecutive_zeros resets to 1 after
        // progress; threshold=2 means the fourth tick alone is NOT a stall.
        let counts: Vec<u64> = vec![0, 0, 5, 0];
        let threshold = 2u32;
        let mut consecutive_zeros = 0u32;
        let mut last = 0u64;
        let mut stalled = false;
        for &c in &counts {
            if c > last {
                consecutive_zeros = 0;
            } else {
                consecutive_zeros += 1;
            }
            last = c;
            if is_stall(consecutive_zeros, threshold, 4, false) {
                stalled = true;
            }
        }
        // First two zeros fire the stall (consecutive_zeros reaches 2 at tick 2).
        // This test confirms the reset happens when progress arrives (tick 3).
        // After the reset, tick 4 gives consecutive_zeros=1, which is below threshold.
        // But the stall was already set at tick 2 — behaviour matches the spec: once
        // set it stays set. The important thing is consecutive_zeros dropped to 1
        // after progress, not 2 again.
        assert!(stalled, "stall should have been flagged at tick 2");
        assert_eq!(consecutive_zeros, 1, "progress reset the counter");
    }

    #[test]
    fn percentile_f64_nearest_rank() {
        let v = vec![10.0, 20.0, 30.0, 40.0, 50.0];
        assert_eq!(nearest_rank(&v, 50.0), 30.0);
        assert_eq!(nearest_rank(&v, 99.0), 50.0);
        assert_eq!(nearest_rank(&v, 10.0), 10.0);
        assert_eq!(nearest_rank::<f64>(&[], 50.0), 0.0);
    }

    #[test]
    fn decode_tps_computed_from_decode_window() {
        let mut s = Stats::default();
        // 20 out tokens over (600 - 100) = 500 ms of decode → 40 tok/s.
        s.record(&RequestOutcome {
            status: 200,
            ttfb_ms: 100,
            total_ms: 600,
            in_tokens: 10,
            out_tokens: 20,
            usage_estimated: false,
            gaps_ms: Vec::new(),
            incomplete: None,
        });
        let sum = s.summarize(2.0, 0.05);
        assert_eq!(sum.decode_samples, 1);
        assert!((sum.p50_decode_tps - 40.0).abs() < 0.001);
        assert!((sum.p10_decode_tps - 40.0).abs() < 0.001);
        // aggregate: 20 out tokens over 2 s elapsed → 10 tok/s.
        assert!((sum.agg_out_tok_per_s - 10.0).abs() < 0.001);
    }

    #[test]
    fn zero_out_tokens_and_zero_decode_time_yield_no_decode_sample() {
        let mut s = Stats::default();
        // Embeddings-shaped: out_tokens = 0.
        s.record(&RequestOutcome {
            status: 200,
            ttfb_ms: 10,
            total_ms: 20,
            in_tokens: 10,
            out_tokens: 0,
            usage_estimated: false,
            gaps_ms: Vec::new(),
            incomplete: None,
        });
        // Non-streamed single chunk: ttfb == total, decode time 0.
        s.record(&RequestOutcome {
            status: 200,
            ttfb_ms: 20,
            total_ms: 20,
            in_tokens: 10,
            out_tokens: 4,
            usage_estimated: false,
            gaps_ms: Vec::new(),
            incomplete: None,
        });
        let sum = s.summarize(1.0, 0.05);
        assert_eq!(sum.decode_samples, 0);
        assert_eq!(sum.p50_decode_tps, 0.0);
        assert_eq!(sum.p10_decode_tps, 0.0);
        // aggregate still counts the 4 tokens that did arrive.
        assert!((sum.agg_out_tok_per_s - 4.0).abs() < 0.001);
    }

    #[test]
    fn p10_decode_tps_is_slow_tail() {
        let mut s = Stats::default();
        for tps_target in [10u64, 20, 30, 40, 50, 60, 70, 80, 90, 100] {
            // out_tokens = tps_target over exactly 1000 ms of decode.
            s.record(&RequestOutcome {
                status: 200,
                ttfb_ms: 100,
                total_ms: 1100,
                in_tokens: 10,
                out_tokens: tps_target,
                usage_estimated: false,
                gaps_ms: Vec::new(),
                incomplete: None,
            });
        }
        let sum = s.summarize(10.0, 0.05);
        assert_eq!(sum.decode_samples, 10);
        assert!(sum.p10_decode_tps <= sum.p50_decode_tps);
        assert!((sum.p10_decode_tps - 10.0).abs() < 0.001); // nearest-rank: the ceil(0.1*10)=1st → 10
    }
}
