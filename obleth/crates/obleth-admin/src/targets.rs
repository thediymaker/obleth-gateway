//! Upstream targets: the ordered endpoints a request is sent to.

use super::*;

/// A model's operator-configured upstream headers as a header map, for every
/// outbound call to that model (the proxied request, helper calls, health
/// probes). Entries were validated when they were written; one that still
/// fails to parse is skipped rather than failing the request.
pub fn upstream_header_map(headers: &obleth_config::UpstreamHeaders) -> reqwest::header::HeaderMap {
    let mut out = reqwest::header::HeaderMap::with_capacity(headers.len());
    for (name, value) in headers {
        if let (Ok(name), Ok(value)) = (
            reqwest::header::HeaderName::from_bytes(name.as_bytes()),
            reqwest::header::HeaderValue::from_str(value),
        ) {
            out.insert(name, value);
        }
    }
    out
}

/// One resolved upstream target: a base URL plus an optional bearer key, and
/// the model's operator-configured upstream headers.
pub struct UpstreamTarget {
    pub base: String,
    pub api_key: Option<String>,
    pub headers: reqwest::header::HeaderMap,
    /// Shares load with the other shared targets: the caller sends each
    /// request to the least busy of them (see
    /// [`obleth_config::serving_upstreams`]).
    pub shared: bool,
    /// The model's own `api_base`, not one of its endpoints.
    pub own_base: bool,
    /// Requests it takes at once, when known: an endpoint's `max_in_flight`,
    /// or the model's `per_replica_max_in_flight`. Unknown for the model's
    /// own `api_base`, which takes the rest of the model's pool.
    pub slots: Option<usize>,
    /// Tokens it holds, when that is less than the model's context window.
    pub context_window: Option<u64>,
}

impl UpstreamTarget {
    /// A target that is addressed on its own, not chosen among a model's
    /// upstreams.
    pub fn single(
        base: String,
        api_key: Option<String>,
        headers: reqwest::header::HeaderMap,
    ) -> Self {
        Self {
            base,
            api_key,
            headers,
            shared: false,
            own_base: false,
            slots: None,
            context_window: None,
        }
    }
}

/// Build the ordered list of upstream targets for a request.
///
/// When the model defines explicit endpoints we route across the ones that are
/// both `enabled` and `healthy`. `failover` orders them by ascending priority
/// (lowest first); `load_balance` orders them by a weighted random shuffle so
/// traffic spreads across clusters in proportion to their weights; `session_hash`
/// pins a session to one endpoint via rendezvous hashing of the session key,
/// with the rest following for failover. When no usable endpoints exist we fall
/// back to the model's own `api_base`/`api_key` (or the global default base),
/// preserving the legacy single-upstream path.
///
/// Endpoints of replicas the provisioner launched are the exception: they
/// come back marked `shared`, together with the model's own `api_base` when
/// it has one, in no particular order. The caller orders shared targets by
/// how busy each is.
pub fn build_targets(
    route: Option<&ResolvedModel>,
    default_base: &str,
    selection_mode: &str,
    session_key: &str,
) -> Vec<UpstreamTarget> {
    let mut targets: Vec<UpstreamTarget> = Vec::new();
    let headers = route
        .map(|r| upstream_header_map(&r.upstream_headers))
        .unwrap_or_default();
    let own_base = |shared: bool, headers| UpstreamTarget {
        base: route
            .map(|r| r.api_base.clone())
            .unwrap_or_else(|| default_base.to_string()),
        api_key: route.and_then(|r| r.api_key.clone()),
        headers,
        shared,
        own_base: true,
        slots: None,
        context_window: None,
    };
    if let Some(r) = route {
        let serving = obleth_config::serving_upstreams(&r.api_base, &r.endpoints);
        let mut eligible = serving.endpoints;
        if !eligible.is_empty() {
            if !serving.shared {
                match selection_mode {
                    "load_balance" => eligible = weighted_order(eligible),
                    "session_hash" => eligible = session_hash_order(eligible, session_key),
                    _ => eligible.sort_by_key(|e| e.priority), // failover (default)
                }
            }
            if serving.base {
                targets.push(own_base(true, headers.clone()));
            }
            for e in eligible {
                targets.push(UpstreamTarget {
                    base: e.api_base.clone(),
                    api_key: e.api_key.clone().or_else(|| r.api_key.clone()),
                    headers: headers.clone(),
                    shared: serving.shared,
                    own_base: false,
                    slots: e.max_in_flight.or(r.per_replica_max_in_flight),
                    context_window: e.context_window,
                });
            }
            return targets;
        }
    }
    targets.push(own_base(false, headers));
    targets
}

/// Order endpoints by weighted random sampling (A-Res): each endpoint gets a
/// key `u^(1/weight)` for a uniform random `u`, and we sort by descending key.
/// Higher-weight endpoints land earlier more often, so the first eligible
/// target is chosen in proportion to weight while the rest stay available for
/// failover.
pub fn weighted_order(
    items: Vec<&obleth_config::ResolvedEndpoint>,
) -> Vec<&obleth_config::ResolvedEndpoint> {
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e37_79b9_7f4a_7c15);
    let mut next = move || {
        seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    let mut keyed: Vec<(f64, &obleth_config::ResolvedEndpoint)> = items
        .into_iter()
        .map(|e| {
            let w = e.weight.max(1) as f64;
            let u = (next() as f64 / u64::MAX as f64).max(1e-12);
            (u.powf(1.0 / w), e)
        })
        .collect();
    keyed.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    keyed.into_iter().map(|(_, e)| e).collect()
}

/// FNV-1a over `session_key\0endpoint_id` — a small, dependency-free, stable
/// hash. Stability matters: the same key must score an endpoint identically on
/// every request so a session keeps landing on the same replica.
fn rendezvous_score(session_key: &str, endpoint_id: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in session_key
        .bytes()
        .chain(std::iter::once(0u8))
        .chain(endpoint_id.bytes())
    {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Order endpoints so a session sticks to one replica: rendezvous (highest-
/// random-weight) hashing scores each endpoint by `hash(session_key, id)`; the
/// highest score is the session's home and goes first, the rest follow for
/// failover. Deterministic for a given key; adding/removing an endpoint
/// reshuffles only minimally. With no session key, falls back to weighted order.
pub fn session_hash_order<'a>(
    items: Vec<&'a obleth_config::ResolvedEndpoint>,
    session_key: &str,
) -> Vec<&'a obleth_config::ResolvedEndpoint> {
    if session_key.is_empty() {
        // No session key on the request, so stickiness is impossible: this falls
        // back to weighted_order, i.e. session_hash behaves like load_balance.
        // Logged (debug, not warn — keyless requests are common and expected) so
        // operators can see why a session_hash model isn't actually sticking.
        tracing::debug!(
            "session_hash selected but request has no session key; falling back to weighted order"
        );
        return weighted_order(items);
    }
    let mut scored: Vec<(u64, &obleth_config::ResolvedEndpoint)> = items
        .into_iter()
        .map(|e| (rendezvous_score(session_key, &e.id), e))
        .collect();
    // Highest score first; tie-break on id for a fully deterministic order.
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.id.cmp(&b.1.id)));
    scored.into_iter().map(|(_, e)| e).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_header_map_holds_the_validated_headers() {
        let headers: obleth_config::UpstreamHeaders =
            [("x-routing-hint".to_string(), "sticky".to_string())].into();
        let map = upstream_header_map(&headers);
        assert_eq!(map.len(), 1);
        assert_eq!(map["x-routing-hint"], "sticky");
    }

    fn route(api_base: &str, endpoints: serde_json::Value) -> ResolvedModel {
        serde_json::from_value(serde_json::json!({
            "model_name": "m",
            "upstream_model": "m",
            "api_base": api_base,
            "api_key": null,
            "admission_weight": 100,
            "per_replica_max_in_flight": 8,
            "enabled": true,
            "cache_enabled": false,
            "cache_ttl_secs": 0,
            "endpoints": endpoints,
        }))
        .expect("route")
    }

    fn endpoint(base: &str, launched: bool) -> serde_json::Value {
        serde_json::json!({
            "id": base, "api_base": base, "priority": 100, "weight": 100,
            "enabled": true, "healthy": true, "launched": launched,
        })
    }

    #[test]
    fn launched_replicas_and_the_models_base_are_shared_targets() {
        let mut replica = endpoint("http://replica/v1", true);
        replica["max_in_flight"] = 16.into();
        replica["context_window"] = 131_072.into();
        let r = route(
            "http://base/v1",
            serde_json::json!([replica, endpoint("http://other/v1", true)]),
        );
        let targets = build_targets(Some(&r), "", "failover", "");
        let seen: Vec<_> = targets
            .iter()
            .map(|t| {
                (
                    t.base.as_str(),
                    t.shared,
                    t.own_base,
                    t.slots,
                    t.context_window,
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                ("http://base/v1", true, true, None, None),
                ("http://replica/v1", true, false, Some(16), Some(131_072)),
                ("http://other/v1", true, false, Some(8), None),
            ]
        );
    }

    #[test]
    fn an_operators_endpoint_keeps_the_selection_mode_and_drops_the_base() {
        let r = route(
            "http://base/v1",
            serde_json::json!([
                endpoint("http://replica/v1", true),
                endpoint("http://mine/v1", false),
            ]),
        );
        let targets = build_targets(Some(&r), "", "failover", "");
        assert!(targets.iter().all(|t| !t.shared && !t.own_base));
        let bases: Vec<_> = targets.iter().map(|t| t.base.as_str()).collect();
        assert_eq!(bases, ["http://replica/v1", "http://mine/v1"]);
    }

    #[test]
    fn a_model_with_no_endpoint_has_its_base_as_the_only_target() {
        let r = route("http://base/v1", serde_json::json!([]));
        let targets = build_targets(Some(&r), "", "failover", "");
        assert_eq!(targets.len(), 1);
        assert!(targets[0].own_base && !targets[0].shared);
    }
}
