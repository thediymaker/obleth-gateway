//! Serializable account of one `auto` routing decision.
//!
//! The same shape is returned by the admin simulate endpoint and written into
//! the `auto_route` span, so the dashboard renders a hypothetical and a real
//! decision with one component, and a real decision can be replayed through the
//! simulator unchanged.

use serde::Serialize;
use utoipa::ToSchema;

use super::IntentSource;

/// One candidate that survived every hard filter, with the score components
/// that produced its rank. Emitted in the router's own descending-score order.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ScoredCandidate {
    pub model: String,
    /// Strength on the request's tier domains (see [`RouteExplain::tier_domains`]).
    pub level: u8,
    /// Share of the model's cap still free; below zero while requests queue
    /// for it.
    pub spare: f64,
    pub cost_score: f64,
    /// Estimated dollars for this request on this model (unit prices times
    /// the prompt estimate and the model's observed average completion
    /// length). What `cost_score` normalizes over — surfacing it is what lets
    /// an operator see that a "cheap" model writes 25k tokens per answer.
    pub est_cost: f64,
    /// Fraction of the request's intent tags this model carries. Always `0.0`
    /// when the request had no tags, matching the router's neutral path where
    /// the tag term is skipped entirely rather than scored as a miss.
    pub tag_score: f64,
    pub bias: f64,
    pub score: f64,
    pub chosen: bool,
}

/// Candidates dropped by one hard filter, collapsed under that filter's name.
/// Collapsing keeps the payload small enough to ride the span without a
/// per-model row for the boring majority.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct Rejection {
    pub reason: &'static str,
    pub models: Vec<String>,
}

/// How one intent-classifier call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ClassifierOutcome {
    /// The brain answered at least one of its questions.
    Answered,
    /// No answer within `classifier_timeout_ms`; the heuristics decided.
    TimedOut,
    /// The call failed, or the brain's first tokens were not answer labels;
    /// the heuristics decided.
    Failed,
}

/// One intent-classifier call, as a routing decision reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct ClassifierRun {
    pub outcome: ClassifierOutcome,
    /// How long the call took, in milliseconds; for a timeout, how long it
    /// was waited for. For a cached result, the original call's.
    pub ms: u32,
    /// The `classifier_timeout_ms` the call ran under.
    pub timeout_ms: u64,
    /// The result came from the classifier's cache rather than a new call:
    /// answers are kept 5 minutes, failures 30 seconds.
    pub cached: bool,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RouteExplain {
    pub chosen: Option<String>,
    pub difficulty: u8,
    pub difficulty_source: IntentSource,
    pub tags: Vec<String>,
    pub tag_source: IntentSource,
    /// Milliseconds spent in the intent classifier. Only the call sites know
    /// the real timing, so `explain_selection` always emits `0`; the data
    /// plane overwrites it before the span is recorded, and the simulate
    /// endpoint when it asked the classifier.
    pub classifier_ms: u32,
    /// What became of the classifier call, when one was made: answered, timed
    /// out or failed, how long it took and the timeout it ran under. Absent
    /// when the classifier was not asked (off, unconfigured, a blank prompt,
    /// or a request routed on the heuristics by policy).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classifier: Option<ClassifierRun>,
    /// Domains the tier filter reasoned over: the request's intent tags, or the
    /// single synthetic `*` domain when it had none. Empty only when tiering was
    /// off and nothing needed it.
    pub tier_domains: Vec<String>,
    /// Minimum strength a candidate needed on `tier_domains` to survive stage 2.
    /// Always `0` when `weights.difficulty_enabled` is false — that is "tiering
    /// was off", not "every model qualified at level 0".
    pub tier_floor: u8,
    /// True when the request asked for a level no surviving candidate holds, so
    /// the floor clamped down to the best available. Always `false` when
    /// `weights.difficulty_enabled` is false.
    pub tier_floor_clamped: bool,
    pub weights: WeightsView,
    pub temperature: f64,
    /// The uniform draw in `[0,1)` this decision was made with, echoed so the
    /// decision can be reproduced exactly.
    ///
    /// Ignored (and irrelevant) at `temperature == 0`, where the pick is the
    /// exact argmax. Above it the draw is what chose between rows, so without
    /// it two runs of the same inputs are not comparable: a caller diffing two
    /// decisions — the routing tuner shows saved-weights vs. edited-weights side
    /// by side — must pin one draw across both, or sampling noise shows up as if
    /// it were an effect of the edit.
    pub uniform: f64,
    /// True when the softmax draw landed on a row other than the first.
    ///
    /// Rows are ordered by descending score, ties broken by name, and this
    /// field is index-based: when the leading scores tie, a draw that moves the
    /// pick off the head of the list reports `true` even though the winner is
    /// also an argmax. Read it as "sampling changed which row was taken", not
    /// as "a lower-scoring model won".
    pub sampled: bool,
    pub scored: Vec<ScoredCandidate>,
    pub rejected: Vec<Rejection>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct WeightsView {
    pub capacity: f64,
    pub cost: f64,
    pub tag: f64,
    pub soft_cap: f64,
    pub difficulty_enabled: bool,
    /// Requests are served from the lowest tier that meets them.
    pub right_size: bool,
}
