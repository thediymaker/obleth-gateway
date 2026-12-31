//! Which upstream a request goes to, when a model has several that are alike.
//!
//! Replicas the provisioner launched for a model share load with each other
//! and with the model's own `api_base` (see
//! [`obleth_config::serving_upstreams`]). This module counts the requests
//! this gateway process has in flight for each model at each upstream and
//! orders a request's targets by it:
//!
//! - a conversation goes back to the upstream it hashes to, so that server's
//!   prompt cache stays warm, unless that upstream is full or a good deal
//!   busier than the least busy one;
//! - any other request goes to the least busy upstream, measured as requests
//!   in flight over the requests it takes at once;
//! - an upstream that holds fewer tokens than the prompt may need comes after
//!   the ones that hold it.
//!
//! The prompt estimate can run low, and an answer needs room too, so an
//! upstream may still refuse a request for its length. The request then goes
//! on to one that holds more ([`holds_more_after`]).
//!
//! The counts are a model's own: several models may be served behind one
//! address (a router or an ingress in front of them all), and what the others
//! have in flight there says nothing about how busy this model's servers are.
//!
//! The counts are also this process's own. Several gateway replicas each see
//! their share of a model's traffic, and each spreads that share the same way.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use obleth_admin::UpstreamTarget;

/// A prompt estimate runs low on code and non-Latin text, so an upstream is
/// only counted as holding a prompt whose estimate, times this, fits.
const PROMPT_MARGIN_NUM: u64 = 3;
const PROMPT_MARGIN_DEN: u64 = 2;

/// How much busier than the least busy upstream a conversation's own
/// upstream may be, as a share of what it takes at once, and still get the
/// conversation. Keeping the cache warm is not worth more of a queue than
/// this.
const HOME_SLACK: f64 = 0.25;

/// Requests in flight per model and upstream base URL, in this gateway
/// process.
#[derive(Clone, Default)]
pub struct UpstreamLoad {
    in_flight: Arc<Mutex<HashMap<String, HashMap<String, usize>>>>,
}

/// One request counted against a model's upstream until dropped.
pub struct Held {
    load: UpstreamLoad,
    model: String,
    base: String,
}

impl Drop for Held {
    fn drop(&mut self) {
        let Ok(mut map) = self.load.in_flight.lock() else {
            return;
        };
        let Some(bases) = map.get_mut(&self.model) else {
            return;
        };
        if let Some(n) = bases.get_mut(&self.base) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                bases.remove(&self.base);
            }
        }
        if bases.is_empty() {
            map.remove(&self.model);
        }
    }
}

impl UpstreamLoad {
    /// Count one request of `model` against `base` until the returned value
    /// is dropped.
    pub fn hold(&self, model: &str, base: &str) -> Held {
        if let Ok(mut map) = self.in_flight.lock() {
            *map.entry(model.to_string())
                .or_default()
                .entry(base.to_string())
                .or_insert(0) += 1;
        }
        Held {
            load: self.clone(),
            model: model.to_string(),
            base: base.to_string(),
        }
    }

    pub(crate) fn in_flight(&self, model: &str, base: &str) -> usize {
        self.in_flight
            .lock()
            .ok()
            .and_then(|map| map.get(model)?.get(base).copied())
            .unwrap_or(0)
    }

    /// Put the targets of a request for `model` in the order to try them.
    /// `pool` is the model's pool size, from which its own `api_base` takes
    /// what the launched replicas do not; `session` is the conversation,
    /// empty when the request has none; `prompt_tokens` is the prompt's
    /// estimate.
    pub fn order(
        &self,
        model: &str,
        targets: &mut [UpstreamTarget],
        pool: Option<usize>,
        session: &str,
        prompt_tokens: u32,
    ) {
        order_by(
            targets,
            pool,
            session,
            prompt_tokens,
            |base| self.in_flight(model, base),
            &mut time_seeded(),
        );
    }
}

/// A small generator of uniform numbers in (0, 1], seeded from the clock.
fn time_seeded() -> impl FnMut() -> f64 {
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e37_79b9_7f4a_7c15);
    move || {
        seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        unit(z ^ (z >> 31))
    }
}

/// A 64-bit value as a number in (0, 1].
fn unit(z: u64) -> f64 {
    ((z >> 11) as f64 + 1.0) / (1u64 << 53) as f64
}

/// FNV-1a of `session\0base`, as a number in (0, 1]: the same conversation
/// scores an upstream the same on every request.
fn session_score(session: &str, base: &str) -> f64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in session
        .bytes()
        .chain(std::iter::once(0u8))
        .chain(base.bytes())
    {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    // FNV's low bits are its best mixed; fold the high half in.
    unit(h ^ (h >> 32).wrapping_mul(0x9e37_79b9_7f4a_7c15))
}

/// The requests each shared target takes at once. The model's own `api_base`
/// takes what is left of the pool after the launched replicas, at least one.
/// When any share is unknown, every target counts the same.
fn shares(targets: &[&UpstreamTarget], pool: Option<usize>) -> Vec<f64> {
    let launched: Option<usize> = targets
        .iter()
        .filter(|t| !t.own_base)
        .map(|t| t.slots.filter(|s| *s > 0))
        .sum();
    let known: Option<Vec<f64>> = targets
        .iter()
        .map(|t| {
            if t.own_base {
                Some(pool?.saturating_sub(launched?).max(1) as f64)
            } else {
                t.slots.filter(|s| *s > 0).map(|s| s as f64)
            }
        })
        .collect();
    known.unwrap_or_else(|| vec![1.0; targets.len()])
}

fn holds(target: &UpstreamTarget, prompt_tokens: u32) -> bool {
    target.context_window.is_none_or(|window| {
        u64::from(prompt_tokens) * PROMPT_MARGIN_NUM <= window * PROMPT_MARGIN_DEN
    })
}

/// The statuses a model server refuses an over-long request with. A 413
/// says so itself; a 400 only when its message does ([`refused_for_length`]).
pub fn may_refuse_for_length(status: u16) -> bool {
    matches!(status, 400 | 413)
}

/// Bytes of a refusal's body read to tell why it was refused.
const REFUSAL_PEEK: usize = 16 * 1024;

/// Whether an answer of `status` with `body` refuses the request for its
/// length, so that an upstream holding more may still take it. Any other
/// 400 (a bad parameter, say) would be refused there too. A 400 is judged by
/// its error code and message, never by the rest of the body: a validation
/// error can quote the request, and the request can say anything.
pub fn refused_for_length(status: u16, body: &[u8]) -> bool {
    match status {
        413 => true,
        400 => {
            let json = serde_json::from_slice::<serde_json::Value>(body);
            // JSON cut off at the peek: longer than any length refusal is.
            if json.is_err() && body.trim_ascii_start().starts_with(b"{") {
                return false;
            }
            let code = json.ok().is_some_and(|v| {
                [v.pointer("/error/code"), v.get("code")]
                    .into_iter()
                    .flatten()
                    .any(|c| c.as_str() == Some("context_length_exceeded"))
            });
            code || obleth_config::upstream_message(body)
                .is_some_and(|m| crate::proxy::looks_like_context_length_error(&m))
        }
        _ => false,
    }
}

type BodyRest = std::pin::Pin<
    Box<dyn futures_util::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send>,
>;

/// A refusal read far enough to tell why it was refused: its status and
/// headers, and up to [`REFUSAL_PEEK`] bytes of its body.
pub struct Refusal {
    status: reqwest::StatusCode,
    headers: reqwest::header::HeaderMap,
    head: bytes::Bytes,
    /// What the body still had to send: the rest of the stream, or the read
    /// error that ended it.
    rest: Option<BodyRest>,
}

impl Refusal {
    pub async fn read(resp: reqwest::Response) -> Self {
        use futures_util::StreamExt;
        let status = resp.status();
        let headers = resp.headers().clone();
        let mut stream: BodyRest = Box::pin(resp.bytes_stream());
        let mut head = bytes::BytesMut::new();
        let rest = loop {
            if head.len() >= REFUSAL_PEEK {
                break Some(stream);
            }
            match stream.next().await {
                Some(Ok(chunk)) => head.extend_from_slice(&chunk),
                Some(Err(e)) => {
                    break Some(Box::pin(futures_util::stream::iter([Err(e)])) as BodyRest)
                }
                None => break None,
            }
        };
        Self {
            status,
            headers,
            head: head.freeze(),
            rest,
        }
    }

    /// Whether it refuses the request for its length.
    pub fn for_length(&self) -> bool {
        refused_for_length(self.status.as_u16(), &self.head)
    }

    /// The answer whole, to relay as the upstream sent it.
    pub fn into_response(self) -> reqwest::Response {
        let body = match self.rest {
            None => reqwest::Body::from(self.head),
            Some(rest) => {
                let head = futures_util::stream::iter([Ok(self.head)]);
                reqwest::Body::wrap_stream(futures_util::StreamExt::chain(head, rest))
            }
        };
        rebuilt(self.status, self.headers, body)
    }

    /// The answer as far as it was read, to keep while an upstream that holds
    /// more is tried; the upstream's connection is let go.
    pub fn into_read(self) -> reqwest::Response {
        rebuilt(self.status, self.headers, self.head.into())
    }
}

fn rebuilt(
    status: reqwest::StatusCode,
    headers: reqwest::header::HeaderMap,
    body: reqwest::Body,
) -> reqwest::Response {
    let mut answer = http::Response::new(body);
    *answer.status_mut() = status;
    *answer.headers_mut() = headers;
    answer.into()
}

/// Whether a shared target after `at` holds more tokens than the one at
/// `at`, which then is not the one to refuse a request for its length.
pub fn holds_more_after(targets: &[UpstreamTarget], at: usize) -> bool {
    let Some(window) = targets
        .get(at)
        .filter(|t| t.shared)
        .and_then(|t| t.context_window)
    else {
        return false;
    };
    targets[at + 1..]
        .iter()
        .any(|t| t.shared && holds_more_than(t, window))
}

/// Whether `target` holds more than `window` tokens. One that does not say
/// what it holds is taken to: it is the model's own upstream, at the model's
/// full size.
pub fn holds_more_than(target: &UpstreamTarget, window: u64) -> bool {
    target.context_window.is_none_or(|w| w > window)
}

fn order_by(
    targets: &mut [UpstreamTarget],
    pool: Option<usize>,
    session: &str,
    prompt_tokens: u32,
    in_flight: impl Fn(&str) -> usize,
    uniform: &mut impl FnMut() -> f64,
) {
    let shared: Vec<&UpstreamTarget> = targets.iter().filter(|t| t.shared).collect();
    if shared.len() > 1 {
        let shares = shares(&shared, pool);
        // (how busy, a tie-break that favours the larger share, base)
        let mut ranked: Vec<(f64, f64, String)> = shared
            .iter()
            .zip(&shares)
            .map(|(t, share)| {
                let busy = in_flight(&t.base) as f64 / share;
                (busy, uniform().powf(1.0 / share), t.base.clone())
            })
            .collect();
        ranked.sort_by(|a, b| a.0.total_cmp(&b.0).then(b.1.total_cmp(&a.1)));
        // The conversation's own upstream first while it has room: weighted
        // rendezvous hashing, so a larger upstream is home to more of them.
        let least = ranked.first().map_or(0.0, |r| r.0);
        if !session.is_empty() {
            let home = shared
                .iter()
                .zip(&shares)
                .map(|(t, share)| (share / -session_score(session, &t.base).ln(), &t.base))
                .max_by(|a, b| a.0.total_cmp(&b.0))
                .map(|(_, base)| base.clone());
            if let Some(i) = home.and_then(|home| ranked.iter().position(|r| r.2 == home)) {
                if ranked[i].0 < 1.0 && ranked[i].0 <= least + HOME_SLACK {
                    let entry = ranked.remove(i);
                    ranked.insert(0, entry);
                }
            }
        }
        let place = |t: &UpstreamTarget| {
            ranked
                .iter()
                .position(|r| r.2 == t.base)
                .unwrap_or(usize::MAX)
        };
        // Stable: targets that do not share load keep their order, after
        // the shared ones (there are none today: a set is shared or not).
        targets.sort_by_key(|t| if t.shared { place(t) } else { usize::MAX });
    }
    if targets.iter().any(|t| holds(t, prompt_tokens)) {
        targets.sort_by_key(|t| !holds(t, prompt_tokens));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(base: &str, own_base: bool, slots: Option<usize>) -> UpstreamTarget {
        UpstreamTarget {
            base: base.to_string(),
            api_key: None,
            headers: Default::default(),
            shared: true,
            own_base,
            slots,
            context_window: None,
        }
    }

    #[test]
    fn a_request_refused_for_length_goes_on_to_an_upstream_that_holds_more() {
        let sized = |base: &str, window: Option<u64>| UpstreamTarget {
            context_window: window,
            ..target(base, window.is_none(), Some(16))
        };
        let targets = [
            sized("http://small-a", Some(65_536)),
            sized("http://small-b", Some(65_536)),
            sized("http://own", None),
        ];
        assert!(may_refuse_for_length(400) && may_refuse_for_length(413));
        assert!(!may_refuse_for_length(422) && !may_refuse_for_length(429));
        assert!(holds_more_after(&targets, 0));
        assert!(holds_more_after(&targets, 1));
        // The model's own upstream is the last word on a request's length.
        assert!(!holds_more_after(&targets, 2));
        assert!(!holds_more_than(&targets[1], 65_536));
        assert!(holds_more_than(&targets[2], 65_536));
        // Replicas of one size have nowhere larger to send it.
        assert!(!holds_more_after(&targets[..2], 0));
        // Targets that do not share load keep the answer they gave.
        let apart = [
            UpstreamTarget {
                shared: false,
                ..sized("http://small-a", Some(65_536))
            },
            sized("http://own", None),
        ];
        assert!(!holds_more_after(&apart, 0));
    }

    #[test]
    fn only_a_refusal_that_says_so_is_a_length_refusal() {
        for message in [
            r#"{"error":{"message":"This model's maximum context length is 4096 tokens. However, you requested 9000 tokens.","code":400}}"#,
            r#"{"error":{"message":"Too long","code":"context_length_exceeded"}}"#,
            r#"{"error":{"message":"The input (9000 tokens) is longer than the model's context length (4096 tokens)."}}"#,
            r#"{"error":{"message":"too many tokens: 9000 > 4096"}}"#,
            r#"{"error":{"message":"the prompt exceeds the maximum context length"}}"#,
            "This model's maximum context length is 4096 tokens.",
        ] {
            assert!(refused_for_length(400, message.as_bytes()), "{message}");
        }
        for message in [
            r#"{"error":{"message":"temperature must be at most 2","code":400}}"#,
            r#"{"error":{"message":"The model `x` does not exist."}}"#,
            // The caller's words, quoted beside the message or in it.
            r#"{"detail":[{"type":"missing","loc":["body","tools",0],"msg":"Field required","input":{"text":"too many tokens"}}]}"#,
            r#"{"error":{"message":"[{'type': 'missing', 'msg': 'Field required', 'input': {'content': 'the maximum context length is'}}]","code":400}}"#,
            r#"{"error":{"message":"bad tool","param":"context length"}}"#,
            r#"{"error":{"message":"Field required","input":"cut off, too many tokens"#,
            "",
        ] {
            assert!(!refused_for_length(400, message.as_bytes()), "{message}");
        }
        // A 413 needs no words; another status is never one.
        assert!(refused_for_length(413, b""));
        assert!(!refused_for_length(422, b"maximum context length"));
    }

    fn bases(targets: &[UpstreamTarget]) -> Vec<&str> {
        targets.iter().map(|t| t.base.as_str()).collect()
    }

    fn order_with(
        targets: &mut [UpstreamTarget],
        pool: Option<usize>,
        session: &str,
        prompt_tokens: u32,
        load: &[(&str, usize)],
    ) {
        let in_flight = |base: &str| {
            load.iter()
                .find(|(b, _)| *b == base)
                .map(|(_, n)| *n)
                .unwrap_or(0)
        };
        order_by(
            targets,
            pool,
            session,
            prompt_tokens,
            in_flight,
            &mut || 0.5,
        );
    }

    #[test]
    fn a_request_goes_to_the_least_busy_upstream_for_its_size() {
        // The base takes 100 - 16 - 16 = 68: 34 in flight is half full, and
        // so is a replica with 8. A replica with 4 is the least busy.
        let mut targets = vec![
            target("base", true, None),
            target("a", false, Some(16)),
            target("b", false, Some(16)),
        ];
        order_with(
            &mut targets,
            Some(100),
            "",
            0,
            &[("base", 34), ("a", 9), ("b", 4)],
        );
        assert_eq!(bases(&targets), ["b", "base", "a"]);
    }

    #[test]
    fn upstreams_count_alike_when_a_share_is_unknown() {
        let mut targets = vec![target("base", true, None), target("a", false, Some(16))];
        order_with(&mut targets, None, "", 0, &[("base", 3), ("a", 2)]);
        assert_eq!(bases(&targets), ["a", "base"]);
    }

    #[test]
    fn a_conversation_returns_to_its_upstream_while_that_is_not_much_busier() {
        let fresh = || {
            vec![
                target("a", false, Some(4)),
                target("b", false, Some(4)),
                target("c", false, Some(4)),
            ]
        };
        let mut idle = fresh();
        order_with(&mut idle, None, "conversation-1", 0, &[]);
        let home = idle[0].base.clone();
        // A little busier than the others: still first.
        let mut busy = fresh();
        order_with(&mut busy, None, "conversation-1", 0, &[(home.as_str(), 1)]);
        assert_eq!(busy[0].base, home);
        // Half full while the others are idle: the least busy one instead.
        let mut busier = fresh();
        order_with(
            &mut busier,
            None,
            "conversation-1",
            0,
            &[(home.as_str(), 2)],
        );
        assert_ne!(busier[0].base, home);
        // Full: the one with room instead.
        let mut one_free = fresh();
        let other = ["a", "b", "c"].into_iter().find(|b| *b != home).unwrap();
        let load: Vec<(&str, usize)> = ["a", "b", "c"]
            .map(|b| (b, if b == other { 3 } else { 4 }))
            .into();
        order_with(&mut one_free, None, "conversation-1", 0, &load);
        assert_eq!(one_free[0].base, other);
    }

    #[test]
    fn a_larger_upstream_is_home_to_more_conversations() {
        let mut at_base = 0;
        for i in 0..400 {
            let mut targets = vec![target("base", true, None), target("a", false, Some(16))];
            order_with(
                &mut targets,
                Some(160),
                &format!("conversation-{i}"),
                0,
                &[],
            );
            at_base += usize::from(targets[0].base == "base");
        }
        // The base holds 144 of 160: about nine conversations in ten.
        assert!(
            (320..=390).contains(&at_base),
            "{at_base} of 400 at the base"
        );
    }

    #[test]
    fn a_long_prompt_goes_first_to_an_upstream_that_holds_it() {
        let small = |base: &str| UpstreamTarget {
            context_window: Some(131_072),
            ..target(base, false, Some(16))
        };
        let load = [("base", 60)];
        // 60 of 84 at the base: the idle replica is first for a short prompt.
        let mut short = vec![target("base", true, None), small("a")];
        order_with(&mut short, Some(100), "", 80_000, &load);
        assert_eq!(bases(&short), ["a", "base"]);
        // 100,000 estimated tokens may be more than 131,072 real ones.
        let mut long = vec![target("base", true, None), small("a")];
        order_with(&mut long, Some(100), "", 100_000, &load);
        assert_eq!(bases(&long), ["base", "a"]);
    }

    #[test]
    fn targets_that_do_not_share_load_keep_their_order() {
        let fixed = |base: &str| UpstreamTarget {
            shared: false,
            ..target(base, false, None)
        };
        let mut targets = vec![fixed("first"), fixed("second")];
        order_with(&mut targets, Some(10), "s", 0, &[("first", 9)]);
        assert_eq!(bases(&targets), ["first", "second"]);
    }

    #[test]
    fn a_held_request_is_counted_until_it_is_dropped() {
        let load = UpstreamLoad::default();
        let first = load.hold("m", "a");
        let second = load.hold("m", "a");
        assert_eq!(load.in_flight("m", "a"), 2);
        drop(first);
        assert_eq!(load.in_flight("m", "a"), 1);
        drop(second);
        assert_eq!(load.in_flight("m", "a"), 0);
        assert!(load.in_flight.lock().unwrap().is_empty());
    }

    #[test]
    fn another_models_requests_at_the_same_address_do_not_count() {
        // One address in front of every model: the other models' traffic
        // there must not make this model's own servers look busy.
        let load = UpstreamLoad::default();
        let _others: Vec<Held> = (0..500).map(|_| load.hold("other", "base")).collect();
        let _own: Vec<Held> = (0..8).map(|_| load.hold("m", "a")).collect();
        assert_eq!(load.in_flight("m", "base"), 0);
        let mut targets = vec![target("base", true, None), target("a", false, Some(16))];
        load.order("m", &mut targets, Some(112), "", 0);
        assert_eq!(bases(&targets), ["base", "a"]);
    }
}
