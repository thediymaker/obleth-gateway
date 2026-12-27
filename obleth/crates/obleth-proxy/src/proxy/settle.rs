//! Settling a request: the figures it is billed with, the term reservations it
//! releases, the stream accounting that settles relayed replies, and the ledger
//! row `finalize` writes.

use super::*;

/// Frozen `(cost_usd, energy)` for a settled request. Energy follows the
/// time the request was served, so a request that held a slot is charged it
/// even when it produced nothing billable; only the token-priced cost is
/// waived then.
fn settled_figures(
    energy: &crate::energy::EnergyEngine,
    billed: bool,
    cost_usd: f64,
    request_energy: &crate::energy::RequestEnergy,
    total_ms: u32,
    queue_wait_ms: u32,
) -> (f64, crate::energy::EnergyFigures) {
    (
        if billed { cost_usd } else { 0.0 },
        energy.figures(request_energy, total_ms, queue_wait_ms),
    )
}

/// A key-scope term reservation made before the tenant step, not yet owned by
/// the settlement guard. If the request ends while it is armed (a tenant
/// rejection that forgot it, or the client leaving mid-await), `Drop` releases
/// it in the background so it cannot block headroom until the TTL lapses.
pub(crate) struct PendingTermHold {
    state: AppState,
    scope: Uuid,
    period: String,
    reservation: Uuid,
    armed: bool,
}

impl PendingTermHold {
    pub(crate) fn new(state: &AppState, scope: Uuid, period: String, reservation: Uuid) -> Self {
        Self {
            state: state.clone(),
            scope,
            period,
            reservation,
            armed: true,
        }
    }

    /// Release now. The release runs as its own task, so cancelling this
    /// await neither loses it nor lets `Drop` run it a second time.
    pub(crate) async fn release(mut self) {
        self.armed = false;
        let _ = tokio::spawn(self.release_task()).await;
    }

    /// Settlement now owns the reservation.
    pub(crate) fn hand_off(mut self) {
        self.armed = false;
    }

    fn release_task(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let (state, scope, period, reservation) = (
            self.state.clone(),
            self.scope,
            self.period.clone(),
            self.reservation,
        );
        async move { release_term_hold(&state, &scope, Some(&period), &reservation).await }
    }
}

impl Drop for PendingTermHold {
    fn drop(&mut self) {
        if self.armed {
            tokio::spawn(self.release_task());
        }
    }
}

/// One request's usage for one budget scope: the reservation to release, if
/// it holds one, and the tokens and cost to add. It carries an id of its own, so it
/// can be sent again after an answer that never came: Redis applies it once
/// (`RedisStore::term_reconcile_once`), whether or not the first try ran.
#[derive(Clone, Debug)]
pub(crate) struct TermCommit {
    /// `tenant` or `key`, for the log and the counter.
    what: &'static str,
    scope: Uuid,
    period: String,
    reservation: Option<Uuid>,
    used: (i64, f64),
    id: Uuid,
}

/// The waits before each further try of a commit Redis did not answer: about
/// a minute in all, well inside the five minutes Redis remembers a commit.
const COMMIT_RETRY_WAITS: [Duration; 6] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(15),
    Duration::from_secs(30),
];

impl TermCommit {
    pub(crate) fn new(
        what: &'static str,
        scope: Uuid,
        period: &str,
        reservation: Option<Uuid>,
        used: (i64, f64),
    ) -> Self {
        Self {
            what,
            scope,
            period: period.to_owned(),
            reservation,
            used,
            id: Uuid::new_v4(),
        }
    }

    /// Send it. The totals after it, for budget alerts.
    pub(crate) async fn apply(
        &self,
        redis: &obleth_redis::RedisStore,
    ) -> Result<(i64, f64), obleth_redis::RedisError> {
        let (tokens, cost) = self.used;
        match &self.reservation {
            Some(reservation) => {
                redis
                    .term_reconcile_once(
                        &self.scope,
                        &self.period,
                        reservation,
                        tokens,
                        cost,
                        Some(&self.id),
                    )
                    .await
            }
            None => {
                redis
                    .term_usage_add_once(&self.scope, &self.period, tokens, cost, Some(&self.id))
                    .await
            }
        }
    }

    /// Keep trying in the background after a first try Redis did not answer.
    /// The request has been answered and its ledger row is on its way; only
    /// the budget's running total waits on this. A commit given up on leaves
    /// the budget short of this request's usage: it is counted and alerted.
    pub(crate) fn retry(self, state: &AppState, tenant_name: String) {
        let state = state.clone();
        tokio::spawn(async move {
            let outcome = self.retry_with(&state.redis, &COMMIT_RETRY_WAITS).await;
            state.metrics.record_budget_commit(self.what, outcome);
            if outcome == "lost" {
                tracing::error!(
                    scope = self.what,
                    tokens = self.used.0,
                    "term usage commit lost: Redis did not answer for a minute"
                );
                state.alerts.issue(
                    format!("redis_term_usage_lost:{}", self.what),
                    "Usage missing from a budget",
                    format!(
                        "Redis did not take a usage commit for a minute, so the {} budget of tenant `{tenant_name}` is short of {} tokens (${:.4}) that the request log has",
                        self.what, self.used.0, self.used.1
                    ),
                );
            }
        });
    }

    /// `retried` when a later try applied it, `lost` when none did.
    async fn retry_with(
        &self,
        redis: &obleth_redis::RedisStore,
        waits: &[Duration],
    ) -> &'static str {
        for wait in waits {
            tokio::time::sleep(*wait).await;
            match self.apply(redis).await {
                Ok(_) => return "retried",
                Err(e) => {
                    tracing::warn!(error = %e, scope = self.what, "term usage commit failed again")
                }
            }
        }
        "lost"
    }
}

/// Release a term reservation for a request that will never settle (it was
/// rejected by a later admission step). Best effort: a failure only leaves
/// the reservation to lapse on its own.
async fn release_term_hold(
    state: &AppState,
    scope: &Uuid,
    period: Option<&str>,
    reservation: &Uuid,
) {
    let Some(period) = period else {
        return;
    };
    if let Err(e) = state
        .redis
        .term_reconcile(scope, period, reservation, 0, 0.0)
        .await
    {
        tracing::warn!(error = %e, "term reservation release failed");
    }
}

/// How a drained pass-through response settles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DrainedSettlement {
    pub(super) status: u16,
    pub(super) tokens: UpstreamUsage,
    pub(super) billed: bool,
    /// The body may be stored in the response cache.
    pub(super) cacheable: bool,
}

/// Settlement for a response that has finished streaming to the client.
/// `failure` is the status of a failure seen on the way: the stream broke off
/// (502), or the upstream reported an error inside its own 200. A failed
/// response is billed like a broken-off stream, never with the admission
/// estimate (which is `max_tokens` when the client set it), and is never
/// cached. A clean one settles with its reported usage. When the upstream
/// reported none whole, each count it did state (`stated`) stands, the output
/// is otherwise counted from the text streamed, never above the estimate, and
/// the estimate stands in where nothing could be counted.
pub(super) fn drained_settlement(
    status_code: u16,
    failure: Option<u16>,
    usage: Option<UpstreamUsage>,
    stated: StatedCounts,
    streamed_chars: usize,
    est: CostEstimate,
) -> DrainedSettlement {
    match failure {
        Some(status) => {
            let (tokens, billed) = truncated_stream_billing(usage, streamed_chars, est);
            DrainedSettlement {
                status,
                tokens,
                billed,
                cacheable: false,
            }
        }
        None => DrainedSettlement {
            status: status_code,
            tokens: usage.unwrap_or_else(|| {
                let (input, cached) = stated.input.unwrap_or((est.input_tokens, 0));
                let output = stated.output.unwrap_or_else(|| match streamed_chars {
                    0 => est.estimated_output_tokens,
                    chars => obleth_tokenizer::output_tokens_from_chars(chars)
                        .min(est.estimated_output_tokens),
                });
                UpstreamUsage::new(input, output, cached)
            }),
            billed: true,
            cacheable: status_code == 200,
        },
    }
}

/// The usage counts a response stated apart from each other (see
/// `stated_counts`): the prompt's, with its cached part, and the output's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct StatedCounts {
    pub(super) input: Option<(u32, u32)>,
    pub(super) output: Option<u32>,
}

/// Tokens and billing for a stream that failed: the upstream broke it off, or
/// reported an error in it. Reported usage wins; otherwise the text already
/// delivered is estimated the way the admission estimator counts text
/// (`HeuristicTokenizer::count_text`, ~4 characters per token) on top of the
/// prompt estimate. Nothing streamed means nothing generated, so it is
/// unbilled.
fn truncated_stream_billing(
    usage: Option<UpstreamUsage>,
    streamed_chars: usize,
    est: CostEstimate,
) -> (UpstreamUsage, bool) {
    if let Some(tokens) = usage {
        return (tokens, true);
    }
    if streamed_chars == 0 {
        return (UpstreamUsage::default(), false);
    }
    let output = written_tokens(streamed_chars, 0, est.output_limit);
    (UpstreamUsage::uncached(est.input_tokens, output), true)
}

/// Tokens a request settles with: what the upstream reported, or an estimate
/// in its place. `input` is the whole prompt, cached tokens included, so totals
/// and prices keep their meaning; `cached` is the part of it the upstream
/// served from its prefix cache, never more than `input`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct UpstreamUsage {
    pub(crate) input: u32,
    pub(crate) output: u32,
    pub(crate) cached: u32,
}

impl UpstreamUsage {
    pub(crate) fn new(input: u32, output: u32, cached: u32) -> Self {
        Self {
            input,
            output,
            cached: cached.min(input),
        }
    }

    /// What these tokens cost at `rates`, cache reads at their own price.
    pub(crate) fn cost(self, rates: obleth_config::TokenRates) -> f64 {
        rates.cost(self.input, self.cached, self.output)
    }

    /// Usage with no cached prompt tokens: estimates, cancellations and
    /// answers the gateway composed itself.
    pub(crate) const fn uncached(input: u32, output: u32) -> Self {
        Self {
            input,
            output,
            cached: 0,
        }
    }
}

/// The usage of an answer still being written, event by event: the last counts
/// the upstream reported, and the text it has written since.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RunningUsage {
    /// The prompt's count, with its cached part.
    input: Option<(u32, u32)>,
    output: u32,
    /// Characters written since `output` was reported, and the events they
    /// came in.
    chars: usize,
    pieces: usize,
    /// All characters and events, the reported ones included.
    written: (usize, usize),
    /// The answer has more than one choice.
    many: bool,
    /// `output` was reported on an event of one choice.
    of_one: bool,
    /// The most the request lets the answer write, when it says.
    limit: Option<u32>,
}

impl RunningUsage {
    pub(crate) fn limited(limit: Option<u32>) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }

    /// Take in one event: the usage it reports, if any, which covers the
    /// `chars` of text beside it. A 0 is a placeholder some servers send until
    /// they know. `choice` is the index of the choice the event is about.
    pub(crate) fn add(
        &mut self,
        reported: Option<UpstreamUsage>,
        chars: usize,
        choice: Option<u64>,
    ) {
        let reported = reported.unwrap_or_default();
        let piece = usize::from(chars > 0);
        self.written.0 += chars;
        self.written.1 += piece;
        self.many |= choice > Some(0);
        if reported.input > 0 {
            self.input = Some((reported.input, reported.cached));
        }
        if reported.output > 0 {
            self.output = reported.output;
            self.of_one = choice.is_some();
            (self.chars, self.pieces) = (0, 0);
        } else {
            self.chars += chars;
            self.pieces += piece;
        }
    }

    /// The usage so far; `prompt` stands in for a prompt not reported yet.
    pub(crate) fn tokens(&self, prompt: u32) -> UpstreamUsage {
        let (input, cached) = self.input.unwrap_or((prompt, 0));
        let rest = self.limit.map(|limit| limit.saturating_sub(self.output));
        let since = written_tokens(self.chars, self.pieces, rest);
        let stated = self.output.saturating_add(since);
        // Usage on a chunk of one choice is that choice's alone (vLLM's is).
        let output = if self.many && self.of_one {
            stated.max(written_tokens(self.written.0, self.written.1, self.limit))
        } else {
            stated
        };
        UpstreamUsage::new(input, output, cached)
    }
}

/// `prompt_tokens_details.cached_tokens` of an OpenAI-style `usage` object,
/// never more than its `prompt_tokens`. Missing or `null` details count as 0.
pub(crate) fn cached_prompt_tokens(usage: &serde_json::Value) -> u64 {
    let prompt = usage
        .get("prompt_tokens")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    usage
        .pointer("/prompt_tokens_details/cached_tokens")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
        .min(prompt)
}

/// Usage a buffered chat completion reports, if any.
pub(crate) fn completion_body_usage(body: &serde_json::Value) -> Option<UpstreamUsage> {
    reported_usage(body.get("usage")?)
}

/// The counts of one OpenAI-style `usage` object, when they hold together:
/// `prompt_tokens` and `completion_tokens` both whole numbers. An object with
/// no `completion_tokens` at all is input-only usage (embeddings), as long as
/// any `total_tokens` beside it is the prompt alone. Anything else (a `null`
/// or non-numeric count, a total that implies output it does not state) is
/// not usage settlement can trust, and `None` lets the estimate stand in.
pub(crate) fn reported_usage(usage: &serde_json::Value) -> Option<UpstreamUsage> {
    let count = |key: &str| {
        usage
            .get(key)
            .map(|v| v.as_u64().and_then(|n| u32::try_from(n).ok()))
    };
    let input = count("prompt_tokens")??;
    let output = match count("completion_tokens") {
        Some(output) => output?,
        None => match count("total_tokens") {
            None => 0,
            Some(Some(total)) if total == input => 0,
            Some(_) => return None,
        },
    };
    Some(UpstreamUsage::new(
        input,
        output,
        cached_prompt_tokens(usage) as u32,
    ))
}

/// Owned admission snapshot: cancellation bookkeeping must not borrow the body
/// that is being dropped. Prices and periods are the same as normal settlement.
#[derive(Clone)]
pub(crate) struct StreamAccounting {
    pub(crate) state: AppState,
    pub(crate) request_id: Uuid,
    pub(crate) resolved: Arc<ResolvedKey>,
    pub(crate) meta: RequestMeta,
    pub(crate) model: String,
    pub(crate) admission: Admission,
    pub(crate) est: CostEstimate,
    pub(crate) queue_wait_ms: u32,
    pub(crate) request_start: Instant,
    pub(crate) cache_status: String,
    pub(crate) capacity: i64,
    /// What the per-minute bucket gave this request, returned at settlement
    /// against what it used. Not the estimate: the bucket may have given less.
    pub(crate) taken: i64,
    pub(crate) term_period: Option<String>,
    pub(crate) key_term_period: Option<String>,
    pub(crate) rates: obleth_config::TokenRates,
    pub(crate) modality_cost: f64,
    pub(crate) energy: crate::energy::RequestEnergy,
    pub(crate) holds: TermHolds,
    /// Keeps the request's fairshare bill as charged when it fails on the
    /// platform's side (see [`platform_fault`]).
    pub(crate) pardon: obleth_fairshare::Pardon,
}

/// Whether a failure of `class` was the platform's doing, so the slot time
/// the request held is pardoned in fairshare rather than billed to its key:
/// a model server that failed, stalled or could not be reached. A client
/// that left, or sent what the model could not take, keeps its bill.
pub(crate) fn platform_fault(class: obleth_config::ErrorClass) -> bool {
    use obleth_config::ErrorClass::*;
    matches!(class, UpstreamTimeout | UpstreamError | Network | Gateway)
}

impl StreamAccounting {
    /// Record why the request failed, for its ledger row.
    pub(crate) fn fail(&mut self, class: obleth_config::ErrorClass, reason: &str) {
        if platform_fault(class) {
            self.pardon.grant();
        }
        self.meta.failure = Some(obleth_config::Failure::new(class, reason));
    }

    /// Record why a drained stream failed, when it settles as a failure: the
    /// upstream's own message when it gave one, else that the stream broke
    /// off (`cut`) or reported a failure without saying what.
    pub(super) fn fail_stream(&mut self, status: u16, cut: bool, message: Option<&str>) {
        if status < 400 {
            return;
        }
        let reason = message.unwrap_or(if cut {
            "the answer stream broke off"
        } else {
            "the model server reported a failure in its answer"
        });
        self.fail(upstream_failure_class(status), reason);
    }

    /// The energy measured for this request up to now.
    pub(super) fn energy_now(&self) -> crate::energy::EnergyFigures {
        self.state.energy.figures(
            &self.energy,
            self.request_start.elapsed().as_millis() as u32,
            self.queue_wait_ms,
        )
    }

    /// Energy accounting is on, so the usage a client receives carries it.
    pub(super) fn energy_on(&self) -> bool {
        self.state.energy.settings().enabled
    }

    /// A rewriter that adds the measured energy to the usage of an answer of
    /// this content type; None while energy accounting is off.
    pub(super) fn energy_stamp(&self, content_type: &str) -> Option<crate::sse::UsageRewriter> {
        crate::sse::UsageRewriter::new(content_type, false, self.energy_on())
    }

    pub(super) fn monitor(
        &self,
        policy: Option<&obleth_config::GuardrailsPolicy>,
        finished: Option<&Result<serde_json::Value, &'static str>>,
    ) {
        if let (Some(policy), Some(finished)) = (policy, finished) {
            match finished {
                Ok(completion) => crate::boons::guardrails::monitor_output(
                    &self.state,
                    &self.state.boons.settings().guardrails,
                    policy,
                    &self.resolved,
                    &self.meta.session_id,
                    self.request_id,
                    completion,
                ),
                Err(reason) => {
                    tracing::warn!(request_id = %self.request_id, reason, "output monitoring skipped")
                }
            }
        }
    }

    /// Cancellation fallback settling as status 499. What `billed` says is
    /// worked out when the client leaves: `None` before the request has gone to
    /// a model server (nothing run, billed nothing), the prompt alone once it
    /// has (the server read it, and with a non-streaming request may have
    /// written the whole answer before its first byte comes back), and what
    /// the answer has come to once it has started. Runtime shutdown remains
    /// best-effort, just like the asynchronous telemetry sink; a partial
    /// answer is never cached.
    fn on_cancel(
        &self,
        billed: impl FnOnce() -> Option<UpstreamUsage> + Send + 'static,
        reason: &'static str,
    ) -> impl FnOnce() + Send + 'static {
        let mut accounting = self.clone();
        move || {
            let elapsed = accounting.request_start.elapsed().as_millis() as u32;
            accounting.fail(obleth_config::ErrorClass::ClientCancel, reason);
            let (tokens, billed) = match billed() {
                Some(tokens) => (tokens, true),
                None => (UpstreamUsage::default(), false),
            };
            tokio::spawn(accounting.settle_with(tokens, 0, elapsed, 499, None, billed));
        }
    }

    pub(crate) fn unbilled_guard(&self) -> crate::completion::CompletionGuard {
        crate::completion::CompletionGuard::new(self.on_cancel(
            || None,
            "client disconnected before the request reached the model",
        ))
    }

    /// From the moment a request goes to a model server, a client that
    /// disconnects is billed its prompt: the server has read it, and closing
    /// the connection just before the answer would otherwise make the work
    /// free. A request the gateway itself fails or times out is still unbilled.
    pub(crate) fn arm_dispatched(&self, guard: &mut crate::completion::CompletionGuard) {
        let prompt = UpstreamUsage::uncached(self.est.input_tokens, 0);
        guard.rearm(self.on_cancel(
            move || Some(prompt),
            "client disconnected before the model answered",
        ));
    }

    /// While a request waits to be tried again after every upstream so far
    /// refused it: a client that leaves now is billed nothing, as it would be
    /// had it waited for the refusal.
    pub(super) fn arm_refused(&self, guard: &mut crate::completion::CompletionGuard) {
        guard.rearm(self.on_cancel(
            || None,
            "client disconnected while the request waited to be tried again",
        ));
    }

    /// While the answer is sent: a client that leaves is billed what had been
    /// written by then, which `so_far` tells from the prompt's estimate. The
    /// admission estimate does not cap it: a request that names no
    /// `max_tokens` is admitted on a small guess, and leaving just before the
    /// end would be a way to pay no more than that.
    pub(super) fn arm_answering(
        &self,
        guard: &mut crate::completion::CompletionGuard,
        so_far: impl FnOnce(u32) -> UpstreamUsage + Send + 'static,
    ) {
        let prompt = self.est.input_tokens;
        guard.rearm(self.on_cancel(
            move || Some(so_far(prompt)),
            "client disconnected while the answer was being sent",
        ));
    }

    /// While the gateway reads or finishes an answer it sends in one piece:
    /// as [`Self::arm_answering`], though the client has nothing of it yet.
    pub(super) fn arm_buffering(
        &self,
        guard: &mut crate::completion::CompletionGuard,
        so_far: impl FnOnce(u32) -> UpstreamUsage + Send + 'static,
    ) {
        let prompt = self.est.input_tokens;
        guard.rearm(self.on_cancel(
            move || Some(so_far(prompt)),
            "client disconnected before the answer was sent",
        ));
    }

    pub(crate) async fn settle(
        self,
        tokens: UpstreamUsage,
        ttft_ms: u32,
        total_ms: u32,
        status_code: u16,
        cache_put: Option<(String, i64, String, String)>,
    ) {
        self.settle_with(tokens, ttft_ms, total_ms, status_code, cache_put, true)
            .await;
    }

    /// Settle a request that produced nothing billable: zero tokens and
    /// cost, full refund of every reservation (energy is still charged).
    pub(crate) async fn settle_unbilled(self, ttft_ms: u32, total_ms: u32, status_code: u16) {
        self.settle_with(
            UpstreamUsage::default(),
            ttft_ms,
            total_ms,
            status_code,
            None,
            false,
        )
        .await;
    }

    pub(super) async fn settle_with(
        self,
        tokens: UpstreamUsage,
        ttft_ms: u32,
        total_ms: u32,
        status_code: u16,
        cache_put: Option<(String, i64, String, String)>,
        billed: bool,
    ) {
        self.settle_inner(tokens, ttft_ms, total_ms, status_code, cache_put, billed)
            .await;
    }
}

/// End-of-request bookkeeping shared by the streaming pass-through path and
/// the boon interception path: cache store, per-minute budget reconciliation,
/// term-usage commit + budget alerts, and the usage-ledger record.
///
/// `cache_put` carries `(key, ttl, content_type, body)` when the response
/// should be stored for identical future requests; callers gate it on a
/// successful (200) response.
///
/// `holds` names the term reservations made at admission, which are
/// reconciled (released, actual committed) rather than added to. `billed =
/// false` settles a request that produced nothing billable: tokens and cost
/// are frozen at zero (energy is still charged) and the reservations are
/// fully refunded.
impl StreamAccounting {
    async fn settle_inner(
        self,
        tokens: UpstreamUsage,
        ttft_ms: u32,
        total_ms: u32,
        status_code: u16,
        cache_put: Option<(String, i64, String, String)>,
        billed: bool,
    ) {
        let StreamAccounting {
            state,
            request_id,
            resolved,
            meta,
            model,
            admission,
            est,
            queue_wait_ms,
            cache_status,
            capacity,
            taken,
            term_period,
            key_term_period,
            rates,
            modality_cost,
            energy,
            holds,
            ..
        } = self;
        let (state, resolved, meta, model, cache_status) = (
            &state,
            &*resolved,
            &meta,
            model.as_str(),
            cache_status.as_str(),
        );
        let (term_period, key_term_period) = (term_period.as_deref(), key_term_period.as_deref());
        let request_energy = &energy;
        let cache_put = cache_put.as_ref().map(|(key, ttl, content_type, body)| {
            (key.as_str(), *ttl, content_type.as_str(), body.clone())
        });
        let UpstreamUsage {
            input: input_tokens,
            output: output_tokens,
            cached: cached_input_tokens,
        } = tokens;
        // The crash guard counts a strike against every request that was in
        // flight when the model server's engine died.
        if !meta.crash_fp.is_empty()
            && meta
                .failure
                .as_ref()
                .is_some_and(|f| crate::crash_guard::is_engine_death(&f.reason))
        {
            state
                .crash_guard
                .record_death(&state.redis, model, &meta.crash_fp)
                .await;
        }
        // Feed the router's per-request cost estimate: one EWMA sample of how
        // long this model's answers actually run. Successful requests only — an
        // error body's usage says nothing about the model's answering behavior.
        if status_code == 200 && output_tokens > 0 {
            state.output_stats.observe(model, output_tokens as u64);
        }

        // ---- settlement: the request's cost, then its Redis writes ----
        // Frozen request cost: per-token rates (captured at admission) plus any
        // per-request modality surcharge. Computed once and used for both the
        // term-budget commit and the persisted usage ledger so they agree.
        // Frozen energy figures: the request's share of its model's measured
        // power, or the slot share of node power, over serving time (queue wait
        // excluded). Zeros when accounting is off. Frozen like `cost_usd` so
        // later settings edits never rewrite history.
        let (cost_usd, energy) = settled_figures(
            &state.energy,
            billed,
            tokens.cost(rates) + modality_cost,
            request_energy,
            total_ms,
            queue_wait_ms,
        );
        let added = input_tokens.saturating_add(output_tokens) as i64;

        // The response-cache store, the per-minute bucket and the two term
        // commits touch different keys and do not depend on each other, so
        // they go out together instead of as four round trips in a row. Each
        // reports its own failure.
        let store_cached = async {
            // store the full response for identical future requests
            if let Some((ck, ttl, content_type, body)) = cache_put {
                let cached = obleth_config::CachedResponse {
                    status: status_code,
                    content_type: content_type.to_string(),
                    body,
                    input_tokens,
                    output_tokens,
                };
                if let Err(e) = state.redis.cache_put(ck, &cached, ttl).await {
                    tracing::warn!(error = %e, "cache store failed");
                    state.alerts.issue(
                        "redis_cache_store_failed",
                        "Redis response-cache store failed",
                        format!(
                            "tenant `{}` model `{model}` cache ttl `{ttl}`: {e}",
                            resolved.tenant_name
                        ),
                    );
                }
            }
        };
        let reconcile_bucket = async {
            // Settle what the reservation took from the per-minute bucket
            // against what the request used.
            // A zero token rate means the tenant has no per-minute limiter.
            if capacity > 0 {
                if let Err(e) = state
                    .redis
                    .settle_bucket(
                        &resolved.tenant_id,
                        capacity,
                        resolved.tokens_per_minute,
                        taken,
                        input_tokens.saturating_add(output_tokens),
                    )
                    .await
                {
                    tracing::warn!(error = %e, "budget reconcile failed");
                    state.alerts.issue(
                        "redis_budget_reconcile_failed",
                        "Redis budget reconcile failed",
                        format!(
                            "tenant `{}` model `{model}` reserved `{taken}` actual `{}`: {e}",
                            resolved.tenant_name,
                            input_tokens.saturating_add(output_tokens),
                        ),
                    );
                }
            }
        };
        let commit_tenant_term = async {
            if let Some(period) = term_period {
                let commit = TermCommit::new(
                    "tenant",
                    resolved.tenant_id,
                    period,
                    holds.tenant.then_some(holds.reservation),
                    (added, cost_usd),
                );
                match commit.apply(&state.redis).await {
                    Ok((total_tokens, total_cost)) => {
                        maybe_alert_budget(state, resolved, total_tokens, total_cost);
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "term usage commit failed; trying again");
                        state.alerts.issue(
                            "redis_term_usage_failed",
                            "Redis term-usage commit failed",
                            format!("tenant `{}` model `{model}`: {e}", resolved.tenant_name),
                        );
                        commit.retry(state, resolved.tenant_name.clone());
                    }
                }
            }
        };
        let commit_key_term = async {
            if let Some(period) = key_term_period {
                let commit = TermCommit::new(
                    "key",
                    resolved.key_id,
                    period,
                    holds.key.then_some(holds.reservation),
                    (added, cost_usd),
                );
                match commit.apply(&state.redis).await {
                    Ok((total_tokens, total_cost)) => {
                        maybe_alert_key_budget(state, resolved, total_tokens, total_cost);
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "key term usage commit failed; trying again");
                        state.alerts.issue(
                            "redis_key_term_usage_failed",
                            "Redis key term-usage commit failed",
                            format!(
                                "tenant `{}` key `{}` model `{model}`: {e}",
                                resolved.tenant_name, resolved.key_id
                            ),
                        );
                        commit.retry(state, resolved.tenant_name.clone());
                    }
                }
            }
        };
        tokio::join!(
            store_cached,
            reconcile_bucket,
            commit_tenant_term,
            commit_key_term
        );

        finalize(
            state,
            request_id,
            resolved,
            meta,
            model,
            admission,
            est,
            FinalizeOutcome {
                input_tokens,
                output_tokens,
                cached_input_tokens,
                queue_wait_ms,
                ttft_ms,
                total_ms,
                status_code,
                cache_status,
                cost_usd,
                energy,
            },
        );
        state.metrics.total_ms.observe(total_ms as f64);
    }
}

/// The first-token time a request records. A first token is timed only on a
/// reply streamed to the client as it is produced: a buffered reply's first
/// byte arrives with its last, so its "first token" would be its whole
/// duration and skew every latency figure built on it.
fn recorded_ttft(streamed: bool, ttft_ms: u32) -> u32 {
    if streamed {
        ttft_ms
    } else {
        0
    }
}

/// How a request came out, for its ledger row: everything `finalize` records
/// beyond the request's identity. `Default` is a request that produced
/// nothing and cost nothing; a refusal sets its status, time and class.
#[derive(Clone, Debug, Default)]
pub(crate) struct FinalizeOutcome<'a> {
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub cached_input_tokens: u32,
    pub queue_wait_ms: u32,
    pub ttft_ms: u32,
    pub total_ms: u32,
    pub status_code: u16,
    /// `off`, `hit`, `miss` or `bypass`; `off` when caching never applied.
    pub cache_status: &'a str,
    pub cost_usd: f64,
    pub energy: crate::energy::EnergyFigures,
}

/// A request refused before it reached an upstream: its status, when it
/// started (the row's `total_ms` is measured here, so no refusal records a
/// zero), what it had reserved, and the cache status it had reached.
pub(crate) struct Rejection<'a> {
    pub status: StatusCode,
    pub since: Instant,
    pub est: CostEstimate,
    pub cache_status: &'a str,
    pub queue_wait_ms: u32,
}

/// Record one rejected request's ledger row. The class and reason come from
/// `meta.failure` and the status, as for every other row.
pub(crate) fn reject(
    state: &AppState,
    request_id: Uuid,
    resolved: &ResolvedKey,
    meta: &RequestMeta,
    model: &str,
    rejection: Rejection<'_>,
) {
    finalize(
        state,
        request_id,
        resolved,
        meta,
        model,
        Admission::Rejected,
        rejection.est,
        FinalizeOutcome {
            total_ms: rejection.since.elapsed().as_millis() as u32,
            status_code: rejection.status.as_u16(),
            cache_status: rejection.cache_status,
            queue_wait_ms: rejection.queue_wait_ms,
            ..FinalizeOutcome::default()
        },
    );
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn finalize(
    state: &AppState,
    request_id: Uuid,
    resolved: &ResolvedKey,
    meta: &RequestMeta,
    model: &str,
    admission: Admission,
    est: CostEstimate,
    outcome: FinalizeOutcome<'_>,
) {
    let FinalizeOutcome {
        input_tokens,
        output_tokens,
        cached_input_tokens,
        queue_wait_ms,
        ttft_ms,
        total_ms,
        status_code,
        cache_status,
        cost_usd,
        energy,
    } = outcome;
    let ttft_ms = recorded_ttft(meta.streamed, ttft_ms);
    state
        .metrics
        .record_request(admission.as_str(), status_code, input_tokens, output_tokens);
    if ttft_ms > 0 {
        state.metrics.ttft_ms.observe(ttft_ms as f64);
    }
    if resolved.internal {
        return;
    }
    let (error_class, error_reason) =
        obleth_config::ledger_failure(status_code, admission.as_str(), meta.failure.as_ref());
    state.telemetry.record(UsageRecord {
        request_id,
        tenant_id: resolved.tenant_id,
        key_id: resolved.key_id,
        model: model.to_string(),
        admission: admission.as_str().to_string(),
        weight: resolved.weight,
        input_tokens,
        output_tokens,
        cached_input_tokens,
        estimated_tokens: est.total(),
        queue_wait_ms,
        wait_estimate_ms: meta.wait_estimate_ms,
        ttft_ms,
        total_ms,
        status_code,
        cache_status: cache_status.to_string(),
        cost_usd,
        energy_wh: energy.energy_wh,
        energy_cost_usd: energy.energy_cost_usd,
        co2_g: energy.co2_g,
        ts_ms: crate::tracer::now_ms(),
        session_id: meta.session_id.clone(),
        session_id_source: meta.session_id_source.to_string(),
        request_type: meta.request_type.to_string(),
        device_id: meta.device_id.clone(),
        end_user: meta.end_user.clone(),
        // The client request's own row; helper rows carry its id instead.
        parent_request_id: Uuid::nil(),
        model_variant: meta.model_variant.clone(),
        reasoning_effort: meta.reasoning_effort.clone(),
        reasoning_effort_requested: meta.reasoning_effort_requested.clone(),
        model_family: meta.model_family.clone(),
        key_name: resolved.key_name.clone(),
        tenant_name: resolved.tenant_name.clone(),
        streamed: meta.streamed,
        error_class: error_class.to_string(),
        error_reason,
        client_ip: meta.client.ip_string(),
        client_network: meta.client.network(),
        client_country: meta.client.country.clone(),
        user_agent: meta.client.user_agent.clone(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::lifecycle_tests::{content_event, squash};

    /// Slot time a model server failure or stall cost is pardoned; what the
    /// client did is not.
    #[test]
    fn only_the_platforms_failures_pardon_slot_time() {
        use obleth_config::ErrorClass::*;
        for class in [UpstreamTimeout, UpstreamError, Network, Gateway] {
            assert!(platform_fault(class), "{class:?}");
        }
        for class in [ClientInput, ClientCancel, Retired, Limit, Capacity] {
            assert!(!platform_fault(class), "{class:?}");
        }
    }

    #[test]
    fn only_a_streamed_reply_records_a_first_token() {
        assert!(super::relays_event_stream("text/event-stream"));
        assert!(super::relays_event_stream(
            "text/event-stream; charset=utf-8"
        ));
        assert!(!super::relays_event_stream("application/json"));
        assert_eq!(super::recorded_ttft(true, 420), 420);
        // A buffered reply's first byte is its last: no first token.
        assert_eq!(super::recorded_ttft(false, 34_800), 0);
    }

    #[test]
    fn a_stream_cut_off_after_two_deltas_bills_the_delivered_text() {
        let est = CostEstimate {
            input_tokens: 30,
            estimated_output_tokens: 500,
            open_ended: false,
            ..Default::default()
        };
        // Two content deltas reach the client, then the upstream errors with
        // no usage chunk ever sent.
        let chunks = [content_event("Hello, wor"), content_event("ld and more")];
        let streamed: usize = chunks.iter().map(|c| delta_text_chars(c.as_bytes())).sum();
        assert_eq!(streamed, "Hello, world and more".chars().count());
        let usage = extract_usage(&chunks.concat());
        assert_eq!(usage, None);
        let (tokens, billed) = truncated_stream_billing(usage, streamed, est);
        assert!(billed, "delivered text must be billed");
        assert_eq!(
            tokens,
            UpstreamUsage::uncached(30, 5),
            "prompt estimate + ~4 chars per token"
        );

        // Reported usage wins; nothing streamed is nothing billed.
        let reported = UpstreamUsage::new(7, 3, 4);
        assert_eq!(
            truncated_stream_billing(Some(reported), streamed, est),
            (reported, true)
        );
        assert_eq!(
            truncated_stream_billing(None, 0, est),
            (UpstreamUsage::default(), false)
        );
    }

    /// A commit whose first try Redis ran, but whose answer never came, is
    /// sent again by the retry and still counted once. Integration test; runs
    /// only with `OBLETH_TEST_REDIS_URL`.
    #[tokio::test]
    async fn a_retried_commit_is_counted_once() {
        let Ok(url) = std::env::var("OBLETH_TEST_REDIS_URL") else {
            eprintln!("skipping: set OBLETH_TEST_REDIS_URL to run");
            return;
        };
        let redis = obleth_redis::RedisStore::connect(&url)
            .await
            .expect("connect");
        let scope = Uuid::new_v4();
        let gate = |reservation| obleth_redis::TermGate {
            period_key: "l:0",
            budget_tokens: Some(100_000),
            budget_cost_usd: None,
            reservation,
        };
        // A request that named no output cap holds 8,292 and uses 450.
        let held = Uuid::new_v4();
        redis
            .reserve_holding(&scope, 0, 0, 612, Some(gate(held)), 8_292, 0.0)
            .await
            .unwrap();
        let commit = TermCommit::new("key", scope, "l:0", Some(held), (450, 0.0));
        // The first try ran; its answer is taken to be lost.
        assert_eq!(commit.apply(&redis).await.unwrap().0, 450);
        let waits = [Duration::from_millis(1), Duration::from_millis(1)];
        assert_eq!(commit.retry_with(&redis, &waits).await, "retried");
        // Used once, and the hold given back once: the next request sees
        // 450 used and nothing held.
        let next = Uuid::new_v4();
        let outcome = redis
            .reserve_holding(&scope, 0, 0, 612, Some(gate(next)), 8_292, 0.0)
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            obleth_redis::ReserveOutcome::Reserved { .. }
        ));
        let after = TermCommit::new("key", scope, "l:0", Some(next), (0, 0.0));
        assert_eq!(after.apply(&redis).await.unwrap().0, 450);
        // Each settlement has an id of its own, so two requests with the
        // same usage are two commits.
        let a = TermCommit::new("key", scope, "l:0", None, (10, 0.0));
        let b = TermCommit::new("key", scope, "l:0", None, (10, 0.0));
        assert_ne!(a.id, b.id);
        assert_eq!(a.apply(&redis).await.unwrap().0, 460);
        assert_eq!(b.apply(&redis).await.unwrap().0, 470);
    }

    /// A commit Redis never takes is given up after the last wait and
    /// reported as lost, for the counter and the alert.
    #[tokio::test]
    async fn a_commit_redis_never_takes_is_reported_lost() {
        let Ok(url) = std::env::var("OBLETH_TEST_REDIS_URL") else {
            eprintln!("skipping: set OBLETH_TEST_REDIS_URL to run");
            return;
        };
        // A relay that is taken away once the connection is up.
        let info = url.strip_prefix("redis://").expect("a redis:// URL");
        let (auth, address) = info.rsplit_once('@').unwrap_or(("", info));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let target = address.to_owned();
        // Dropped with the relay, the set ends every connection it carries.
        let relay = tokio::spawn(async move {
            let mut links = tokio::task::JoinSet::new();
            while let Ok((mut inbound, _)) = listener.accept().await {
                let target = target.clone();
                links.spawn(async move {
                    if let Ok(mut outbound) = tokio::net::TcpStream::connect(target).await {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                    }
                });
            }
        });
        let at = if auth.is_empty() {
            String::new()
        } else {
            format!("{auth}@")
        };
        let redis = obleth_redis::RedisStore::connect(&format!("redis://{at}127.0.0.1:{port}"))
            .await
            .expect("connect through the relay");
        relay.abort();
        let _ = relay.await;
        let commit = TermCommit::new("tenant", Uuid::new_v4(), "l:0", None, (10, 0.0));
        let waits = [Duration::from_millis(1), Duration::from_millis(1)];
        assert_eq!(commit.retry_with(&redis, &waits).await, "lost");
    }

    /// A commit that fails is tried again in the background, in both scopes,
    /// and both the unchecked admissions and the commits are counted.
    #[test]
    fn a_failed_commit_is_retried_and_counted() {
        let src = squash(include_str!("settle.rs"));
        let src = &src[..src.find("#[cfg(test)]modtests{").expect("the tests")];
        assert_eq!(
            src.matches("commit.retry(state,resolved.tenant_name.clone());")
                .count(),
            2
        );
        assert!(src.contains("state.metrics.record_budget_commit(self.what,outcome);"));
        let reserve = squash(include_str!("../proxy.rs"));
        assert!(reserve.contains("state.metrics.record_unchecked_admission(\"key\");"));
        assert!(reserve.contains("state.metrics.record_unchecked_admission(\"tenant\");"));
        let m = crate::metrics::Metrics::new();
        m.record_unchecked_admission("tenant");
        m.record_budget_commit("key", "lost");
        let text = m.encode();
        assert!(
            text.contains("obleth_unchecked_admissions_total{scope=\"tenant\"} 1"),
            "{text}"
        );
        assert!(
            text.contains("obleth_budget_commits_total{outcome=\"lost\",scope=\"key\"} 1"),
            "{text}"
        );
    }

    #[test]
    fn unbilled_settlement_still_charges_slot_energy() {
        let energy = crate::energy::EnergyEngine::new(obleth_config::EnergySettings {
            enabled: true,
            prometheus_url: "http://prom".into(),
            power_query: "watts".into(),
            model_power_query: String::new(),
            model_power_label: String::new(),
            model_requests_query: String::new(),
            poll_interval_secs: 60,
            energy_cost_per_kwh: 0.10,
            carbon_g_per_kwh: 400.0,
            pue: 1.0,
        });
        energy.store_reading(crate::energy::PowerReading {
            cluster_watts: 409_000.0,
            node_count: 178,
            at_ms: 0,
        });
        // A 503 that produced nothing but held a slot for 2 s.
        let slots = crate::energy::RequestEnergy {
            slots: 8,
            ticket: None,
        };
        let (cost, figures) = settled_figures(&energy, false, 2.5, &slots, 2_000, 0);
        assert_eq!(cost, 0.0, "no billable output, no cost");
        assert!(figures.energy_wh > 0.0, "slot time is still energy");
        let (billed_cost, _) = settled_figures(&energy, true, 2.5, &slots, 2_000, 0);
        assert_eq!(billed_cost, 2.5);
    }

    #[test]
    fn cached_prompt_tokens_settle_at_the_cached_input_price() {
        let cost = |rates, tokens: UpstreamUsage| tokens.cost(rates);
        // 10,000 prompt tokens, 8,000 of them read from the upstream's cache.
        let usage = UpstreamUsage::new(10_000, 100, 8_000);
        let priced = obleth_config::TokenRates::new(0.01, Some(0.001), 0.02);
        assert!((cost(priced, usage) - (2_000.0 * 0.01 + 8_000.0 * 0.001 + 2.0)).abs() < 1e-9);
        // No cached price: every prompt token is billed as plain input.
        let unset = obleth_config::TokenRates::new(0.01, None, 0.02);
        assert!((cost(unset, usage) - (10_000.0 * 0.01 + 2.0)).abs() < 1e-9);
        // A price of zero makes cache reads free.
        let free = obleth_config::TokenRates::new(0.01, Some(0.0), 0.02);
        assert!((cost(free, usage) - (2_000.0 * 0.01 + 2.0)).abs() < 1e-9);
    }

    #[test]
    fn completion_body_usage_reads_openai_usage() {
        let body = serde_json::json!({ "usage": { "prompt_tokens": 4, "completion_tokens": 9 } });
        assert_eq!(
            completion_body_usage(&body),
            Some(UpstreamUsage::uncached(4, 9))
        );
        assert_eq!(completion_body_usage(&serde_json::json!({})), None);
    }

    #[test]
    fn completion_body_usage_reads_cached_prompt_tokens() {
        let usage = |details: serde_json::Value| {
            completion_body_usage(&serde_json::json!({ "usage": {
                "prompt_tokens": 100, "completion_tokens": 9, "prompt_tokens_details": details,
            } }))
        };
        assert_eq!(
            usage(serde_json::json!({ "cached_tokens": 64 })),
            Some(UpstreamUsage::new(100, 9, 64))
        );
        // `null` details, details without the count, and a count above the
        // prompt (clamped) all stay within the prompt.
        assert_eq!(
            usage(serde_json::Value::Null),
            Some(UpstreamUsage::uncached(100, 9))
        );
        assert_eq!(
            usage(serde_json::json!({ "audio_tokens": 0 })),
            Some(UpstreamUsage::uncached(100, 9))
        );
        assert_eq!(
            usage(serde_json::json!({ "cached_tokens": 500 })).map(|u| u.cached),
            Some(100)
        );
        // An embedding reports prompt tokens only.
        assert_eq!(
            completion_body_usage(&serde_json::json!({ "usage": {
                "prompt_tokens": 12, "total_tokens": 12,
                "prompt_tokens_details": { "cached_tokens": 8 },
            } })),
            Some(UpstreamUsage::new(12, 0, 8))
        );
    }

    #[test]
    fn a_failed_stream_settles_for_its_output_and_is_never_cached() {
        let est = CostEstimate {
            input_tokens: 30,
            estimated_output_tokens: 8192,
            open_ended: false,
            ..Default::default()
        };
        // An error event after "Hello, world and more" (21 characters)
        // streamed, with no usage reported: the delivered text is billed.
        let failed = drained_settlement(200, Some(500), None, StatedCounts::default(), 21, est);
        assert_eq!(
            failed,
            DrainedSettlement {
                status: 500,
                tokens: UpstreamUsage::uncached(30, 5),
                billed: true,
                cacheable: false,
            }
        );
        // An error before any output: nothing generated, nothing billed.
        let empty = drained_settlement(200, Some(400), None, StatedCounts::default(), 0, est);
        assert_eq!(
            empty,
            DrainedSettlement {
                status: 400,
                tokens: UpstreamUsage::default(),
                billed: false,
                cacheable: false,
            }
        );
        // Usage the upstream did report (an aborted generation still sends
        // it) wins over the estimate from text.
        let reported = UpstreamUsage::new(12, 7, 4);
        let aborted = drained_settlement(
            200,
            Some(502),
            Some(reported),
            StatedCounts::default(),
            99,
            est,
        );
        assert_eq!((aborted.status, aborted.tokens), (502, reported));
        assert!(aborted.billed && !aborted.cacheable);
        // The admission estimate (here `max_tokens`) is a ceiling, never the
        // output of a failed call.
        for settled in [failed, empty, aborted] {
            assert_ne!(settled.tokens.output, est.estimated_output_tokens);
        }
    }

    #[test]
    fn a_clean_stream_settles_as_it_always_has() {
        let est = CostEstimate {
            input_tokens: 30,
            estimated_output_tokens: 8192,
            open_ended: false,
            ..Default::default()
        };
        let reported = UpstreamUsage::new(12, 7, 4);
        assert_eq!(
            drained_settlement(200, None, Some(reported), StatedCounts::default(), 28, est),
            DrainedSettlement {
                status: 200,
                tokens: reported,
                billed: true,
                cacheable: true,
            }
        );
        // With no usage reported the text streamed is counted, never above
        // the estimate; with none counted the estimate stands in.
        let unreported =
            |stated, chars| drained_settlement(200, None, None, stated, chars, est).tokens;
        let none = StatedCounts::default();
        assert_eq!(unreported(none, 28), UpstreamUsage::uncached(30, 7));
        assert_eq!(unreported(none, 0), UpstreamUsage::uncached(30, 8192));
        assert_eq!(
            unreported(none, 1_000_000),
            UpstreamUsage::uncached(30, 8192)
        );
        // Each count the upstream did state is used.
        let prompt = StatedCounts {
            input: Some((12, 4)),
            output: None,
        };
        assert_eq!(unreported(prompt, 28), UpstreamUsage::new(12, 7, 4));
        let output = StatedCounts {
            input: None,
            output: Some(9),
        };
        assert_eq!(unreported(output, 28), UpstreamUsage::uncached(30, 9));
        // Only a 200 is ever cached.
        assert!(
            !drained_settlement(206, None, Some(reported), StatedCounts::default(), 0, est)
                .cacheable
        );
    }

    /// Settlement samples the completion-length average for 200s only (see
    /// the pipeline tests), so a failure must never settle as one.
    #[test]
    fn every_reported_failure_is_an_error_status_so_it_never_trains_the_average() {
        for payload in [
            serde_json::json!({"error": {"message": "x", "code": 500}}),
            serde_json::json!({"error": {"message": "x", "code": 400}}),
            serde_json::json!({"error": "x"}),
            serde_json::json!({"choices": [{"finish_reason": "abort"}]}),
        ] {
            let failure = crate::upstream_failure::payload_failure(&payload).unwrap();
            assert!((400..=599).contains(&failure.status), "{payload}");
        }
    }

    #[test]
    fn a_dropped_pending_hold_is_released_but_a_handed_off_one_is_not() {
        let full = include_str!("settle.rs");
        let src = squash(&full[..full.find("\nmod tests {").expect("the test module")]);
        let drop_impl = src
            .find("implDropforPendingTermHold{fndrop(&mutself){ifself.armed{tokio::spawn(self.release_task());")
            .is_some();
        assert!(drop_impl, "an armed hold must release itself on drop");
        assert!(src.contains("fnhand_off(mutself){self.armed=false;}"));
    }

    #[test]
    fn usage_of_one_choice_among_several_is_not_the_whole() {
        let mut running = RunningUsage::default();
        for choice in 0..3 {
            let reported = Some(UpstreamUsage::uncached(10, 100));
            running.add(reported, 400, Some(choice));
        }
        assert_eq!(running.tokens(5), UpstreamUsage::uncached(10, 300));
        running.add(Some(UpstreamUsage::uncached(10, 290)), 0, None);
        assert_eq!(running.tokens(5), UpstreamUsage::uncached(10, 290));
    }
}
