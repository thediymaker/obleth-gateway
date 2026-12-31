//! What a client that leaves an answer is billed, through the whole pipeline
//! and against an upstream whose answer the test writes: the usage the
//! upstream had stated by then, or its prompt and the text it had written.
//! Needs Postgres and Redis (`OBLETH_TEST_DATABASE_URL`,
//! `OBLETH_TEST_REDIS_URL`); skipped without them.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};

use super::*;
use crate::reasoning::pipeline::{gateway, route, Gateway};

const SSE: &str = "text/event-stream";
const JSON: &str = "application/json";

/// One answer of the fake upstream: `chunks`, each sent on its own, and then
/// silence, or the end when `ends`.
#[derive(Clone)]
struct Reply {
    content_type: &'static str,
    chunks: Vec<Bytes>,
    ends: bool,
    /// The connection breaks after them.
    breaks: bool,
}

impl Reply {
    /// A stream of `events` that then goes on without a word.
    fn stream(events: &[Value]) -> Self {
        Self::raw(SSE, events.iter().map(sse).collect())
    }

    fn raw(content_type: &'static str, chunks: Vec<String>) -> Self {
        Self {
            content_type,
            chunks: chunks.into_iter().map(Bytes::from).collect(),
            ends: false,
            breaks: false,
        }
    }

    fn ending(mut self) -> Self {
        self.ends = true;
        self
    }
}

fn sse(event: &Value) -> String {
    format!("data: {event}\n\n")
}

/// A chunk that writes `text`.
fn says(text: &str) -> Value {
    delta(json!({"content": text}))
}

fn delta(delta: Value) -> Value {
    json!({"id": "c1", "object": "chat.completion.chunk",
           "choices": [{"index": 0, "delta": delta, "finish_reason": null}]})
}

#[derive(Default)]
struct Upstream {
    /// The answers to come; the last one is given to every later request.
    replies: Mutex<VecDeque<Reply>>,
    seen: AtomicU32,
    /// Answers whose connection is still open.
    open: Arc<AtomicU32>,
}

struct Open(Arc<AtomicU32>);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn answer(State(up): State<Arc<Upstream>>) -> Response<Body> {
    up.seen.fetch_add(1, Ordering::SeqCst);
    let reply = {
        let mut replies = up.replies.lock().unwrap();
        match replies.len() {
            1 => replies[0].clone(),
            _ => replies.pop_front().expect("a reply"),
        }
    };
    up.open.fetch_add(1, Ordering::SeqCst);
    let open = Open(up.open.clone());
    let body = async_stream::stream! {
        let _open = open;
        for chunk in reply.chunks {
            yield Ok::<_, std::io::Error>(chunk);
            tokio::task::yield_now().await;
        }
        if reply.breaks {
            yield Err(std::io::Error::other("the connection broke"));
        } else if !reply.ends {
            std::future::pending::<()>().await;
        }
    };
    Response::builder()
        .header(header::CONTENT_TYPE, reply.content_type)
        .body(Body::from_stream(body))
        .unwrap()
}

struct Run {
    gw: Gateway,
    up: Arc<Upstream>,
    secret: String,
    tenant: Uuid,
    limit: i64,
}

/// A gateway with a model `m` that gives `replies`, and a tenant limited to
/// `limit` tokens a minute.
async fn run(limit: i64, replies: Vec<Reply>) -> Option<Run> {
    let gw = gateway().await?;
    let up = Arc::new(Upstream {
        replies: Mutex::new(replies.into()),
        ..Default::default()
    });
    let app = Router::new().fallback(post(answer)).with_state(up.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    gw.register(route("m", &base, Default::default())).await;
    let mut key = crate::boons::test_support::test_key();
    key.key_id = Uuid::new_v4();
    key.tenant_id = Uuid::new_v4();
    key.tokens_per_minute = limit;
    let (tenant, secret) = (key.tenant_id, format!("sk-left-{}", Uuid::new_v4()));
    let hash = obleth_config::hash_api_key(&secret);
    gw.state.key_cache.insert(hash, Arc::new(key)).await;
    Some(Run {
        gw,
        up,
        secret,
        tenant,
        limit,
    })
}

fn chat(max_tokens: Option<u32>) -> Value {
    let mut body = json!({
        "model": "m", "stream": true,
        "messages": [{"role": "user", "content": "hi"}],
    });
    if let Some(max) = max_tokens {
        body["max_tokens"] = json!(max);
    }
    body
}

impl Run {
    /// Change the model `m`.
    async fn model(&self, change: impl FnOnce(&mut obleth_config::ResolvedModel)) {
        let mut m = (*self.gw.state.model_cache.get("m").await.unwrap()).clone();
        change(&mut m);
        self.gw.register(m).await;
    }

    async fn send(&self, uri: &str, body: &Value) -> Response<Body> {
        self.send_text(uri, body.to_string()).await
    }

    async fn send_text(&self, uri: &str, body: String) -> Response<Body> {
        let req = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {}", self.secret))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap();
        proxy_handler(State(self.gw.state.clone()), req).await
    }

    /// Send, read until the answer contains `last` and leave.
    async fn leave_after(&self, uri: &str, body: &Value, last: &str) {
        let resp = self.send(uri, body).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let mut stream = resp.into_body().into_data_stream();
        let mut got = String::new();
        while !got.contains(last) {
            let chunk = tokio::time::timeout(Duration::from_secs(10), stream.next())
                .await
                .unwrap_or_else(|_| panic!("no {last:?} in {got}"));
            got.push_str(&String::from_utf8_lossy(&chunk.expect("more").unwrap()));
        }
        drop(stream);
    }

    /// The tenant's ledger rows once there are `want`: the request's own
    /// last, after those of its helpers. The harness has no ClickHouse, so
    /// they are read back from the usage WAL.
    async fn rows(&self, want: usize) -> Vec<Value> {
        let tenant = self.tenant.to_string();
        let mut rows = Vec::new();
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            rows = self.gw.wal_rows();
            rows.retain(|row| row["tenant_id"] == tenant.as_str());
            if rows.len() >= want {
                break;
            }
        }
        assert_eq!(rows.len(), want, "{rows:?}");
        rows.sort_by_key(|row| row["parent_request_id"] == Uuid::nil().to_string());
        rows
    }

    /// The one row of a request whose client left: its input and output
    /// tokens. The upstream is told to stop, and the tenant's bucket is short
    /// of just these tokens.
    async fn left(&self) -> (u64, u64) {
        let row = self.rows(1).await.remove(0);
        self.assert_left(&row).await
    }

    async fn assert_left(&self, row: &Value) -> (u64, u64) {
        assert_eq!(row["status_code"], 499, "{row}");
        assert_eq!(row["error_class"], "client_cancel", "{row}");
        for _ in 0..100 {
            if self.up.open.load(Ordering::SeqCst) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(self.up.open.load(Ordering::SeqCst), 0, "still writing");
        let count = |key: &str| row[key].as_u64().unwrap();
        let used = (count("input_tokens"), count("output_tokens"));
        // The bucket refills by a sixtieth of the limit each second.
        let left = self.bucket().await;
        let full = self.limit - (used.0 + used.1) as i64;
        let refilled = full + self.limit / 12;
        assert!((full..=refilled.min(self.limit)).contains(&left), "{left}");
        used
    }

    async fn bucket(&self) -> i64 {
        let redis = &self.gw.state.redis;
        redis
            .settle_bucket(&self.tenant, self.limit, self.limit, 0, 0)
            .await
            .unwrap()
    }

    /// The gateway behind a real HTTP server, as clients reach it.
    async fn serve(&self) -> String {
        let app = Router::new()
            .fallback(crate::proxy::proxy_handler)
            .with_state(self.gw.state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
    }
}

/// The tenant's limit where a test does not need a certain one: above the
/// largest estimate, so an answer billed the estimate shows in the bucket.
const LIMIT: i64 = 10_000;

const CHAT: &str = "/v1/chat/completions";

/// The prompt of [`chat`] as it is estimated.
fn prompt() -> u64 {
    use obleth_tokenizer::Tokenizer;
    let est = obleth_tokenizer::HeuristicTokenizer::new().estimate_request(&chat(None));
    u64::from(est.input_tokens)
}

/// The gap: a stream without `max_tokens` is admitted on a small guess, and a
/// client that dropped it just before its end paid no more than that, however
/// long the answer was. Thirty in a row, each of about 125,000 tokens.
#[tokio::test]
async fn leaving_just_before_the_end_does_not_get_past_the_limit() {
    let written = 500_000;
    let mut events: Vec<Value> = (0..2_000).map(|_| says(&"word ".repeat(50))).collect();
    events.push(says("THE END"));
    let Some(run) = run(10_000, vec![Reply::stream(&events)]).await else {
        return;
    };
    let base = run.serve().await;
    let http = reqwest::Client::new();
    let (mut admitted, mut received) = (0, 0);
    for n in 0..30 {
        let mut resp = http
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(&run.secret)
            .json(&chat(None))
            .send()
            .await
            .unwrap();
        if resp.status() == StatusCode::TOO_MANY_REQUESTS {
            continue;
        }
        assert_eq!(resp.status(), StatusCode::OK, "{n}");
        admitted += 1;
        let mut tail = String::new();
        while !tail.contains("THE END") {
            let chunk = resp.chunk().await.unwrap().expect("more");
            received += chunk.len();
            tail = String::from_utf8_lossy(&chunk).into_owned();
        }
        drop(resp);
        // Settled in the background once the connection is seen to close: a
        // whole debt, of which this wait pays off little.
        for _ in 0..40 {
            if run.bucket().await < 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    let left = run.bucket().await;
    eprintln!(
        "admitted {admitted} of 30, {received} bytes, about {} tokens, bucket {left}",
        admitted * written / 4
    );
    assert_eq!(admitted, 1);
    assert_eq!(run.up.seen.load(Ordering::SeqCst), 1);
    assert_eq!(run.up.open.load(Ordering::SeqCst), 0, "still writing");
    // The rest are refused; the one that ran is billed all it was sent.
    let rows = run.rows(30).await;
    let ran = rows.iter().find(|row| row["status_code"] == 499);
    assert_eq!(ran.unwrap()["output_tokens"], 125_001);
}

/// The other way round: a client that stops after a few words pays for them,
/// not for the `max_tokens` it had allowed.
#[tokio::test]
async fn leaving_after_a_few_words_costs_a_few_words() {
    let reply = Reply::stream(&[delta(json!({"role": "assistant"})), says("Hello there.")]);
    let Some(run) = run(LIMIT, vec![reply]).await else {
        return;
    };
    run.leave_after(CHAT, &chat(Some(100_000)), "there").await;
    let row = run.rows(1).await.remove(0);
    assert_eq!(run.assert_left(&row).await, (prompt(), 3));
    assert_eq!(row["streamed"], true, "{row}");
}

/// An answer that has started without a word yet costs its prompt.
#[tokio::test]
async fn leaving_before_the_first_word_costs_the_prompt() {
    let reply = Reply::stream(&[delta(json!({"role": "assistant", "content": ""}))]);
    let Some(run) = run(LIMIT, vec![reply]).await else {
        return;
    };
    run.leave_after(CHAT, &chat(Some(8_000)), "assistant").await;
    assert_eq!(run.left().await, (prompt(), 0));
}

/// All the text a model writes counts: of every choice, in tool calls, and
/// reasoning once however many fields repeat it.
#[tokio::test]
async fn every_kind_of_output_counts() {
    let four = "four";
    let choice = |index: u32, text: &str| json!({"index": index, "delta": {"content": text}});
    let reply = Reply::stream(&[
        json!({"choices": [choice(0, four), choice(1, four)]}),
        json!({"choices": [choice(2, four)]}),
        delta(json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"a\":\"b\"}+++"}}]})),
        delta(json!({"reasoning_content": four, "reasoning": four,
                     "reasoning_details": [{"type": "reasoning.text", "text": four}]})),
        delta(json!({"role": "end"})),
    ]);
    let Some(run) = run(LIMIT, vec![reply]).await else {
        return;
    };
    let mut body = chat(Some(8_000));
    body["n"] = json!(3);
    run.leave_after(CHAT, &body, "end").await;
    assert_eq!(run.left().await.1, 3 + 3 + 1);
}

/// An event the network cuts to pieces counts whole.
#[tokio::test]
async fn text_cut_anywhere_counts_whole() {
    let text = "Größe \"in\" \u{1f600}\n".repeat(40);
    let wire = (0..10).map(|_| sse(&says(&text))).collect::<String>() + ": end\n\n";
    let pieces = wire.as_bytes().chunks(3).map(Bytes::copy_from_slice);
    let reply = Reply {
        content_type: SSE,
        chunks: pieces.collect(),
        ends: false,
        breaks: false,
    };
    let Some(run) = run(LIMIT, vec![reply]).await else {
        return;
    };
    run.leave_after(CHAT, &chat(Some(8_000)), ": end\n\n").await;
    let chars = 10 * text.chars().count() as u64;
    assert_eq!(run.left().await, (prompt(), chars / 4));
}

/// Usage the upstream has stated wins over what the gateway counts, with the
/// text written since where it does not state it on every chunk.
#[tokio::test]
async fn usage_stated_on_the_way_is_what_a_client_that_leaves_pays() {
    let with_usage = |text: &str, usage: Value| {
        let mut event = says(text);
        event["usage"] = usage;
        event
    };
    let usage = |input: u32, output: u32| {
        json!({"prompt_tokens": input, "completion_tokens": output,
        "prompt_tokens_details": {"cached_tokens": 5}})
    };
    let hundred = "word ".repeat(20);
    let cases = [
        // On every chunk.
        (
            vec![
                with_usage(&hundred, usage(9, 7)),
                with_usage("end", usage(9, 31)),
            ],
            (9, 31),
        ),
        // Once at the start.
        (
            vec![with_usage("", usage(9, 0)), says(&hundred), says("+end")],
            (9, 26),
        ),
        // Now and then.
        (
            vec![
                says(&hundred),
                with_usage("x", usage(9, 40)),
                says(&hundred),
                says("+end"),
            ],
            (9, 66),
        ),
        // Zeros and nulls until the last chunk, which has not come.
        (
            vec![
                with_usage(
                    &hundred,
                    json!({"prompt_tokens": 0, "completion_tokens": 0}),
                ),
                with_usage("+end", Value::Null),
            ],
            (prompt(), 26),
        ),
    ];
    for (events, billed) in cases {
        let Some(run) = run(LIMIT, vec![Reply::stream(&events)]).await else {
            return;
        };
        let mut body = chat(Some(8_000));
        body["stream_options"] = json!({"include_usage": true});
        run.leave_after(CHAT, &body, "end").await;
        assert_eq!(run.left().await, billed, "{events:?}");
    }
}

/// vLLM states usage on each chunk when the client asks for it, and then only
/// of the one answer the chunk is about: leaving a hundred answers at the last
/// word costs all of them, and a list of prompts all its prompts.
#[tokio::test]
async fn usage_stated_for_one_answer_is_not_the_bill_of_all() {
    let stated = |mut event: Value, input: u32, output: u32| {
        event["usage"] = json!({"prompt_tokens": input, "completion_tokens": output});
        event
    };
    let answers = (0..100).map(|index| {
        let delta = json!({"content": "word ".repeat(80)});
        stated(
            json!({"choices": [{"index": index, "delta": delta}]}),
            9,
            100,
        )
    });
    let answers: Vec<Value> = answers.chain([says("end")]).collect();
    let mut chat = chat(Some(100));
    chat["n"] = json!(100);
    let prompts = (0..20).map(|index| {
        stated(
            json!({"choices": [{"index": index, "text": "yes"}]}),
            100,
            1,
        )
    });
    let prompts: Vec<Value> = prompts
        .chain([json!({"choices": [{"index": 19, "text": "end"}]})])
        .collect();
    let list = json!({"model": "m", "stream": true, "max_tokens": 2,
                      "prompt": vec!["abcd".repeat(100); 20]});
    for (uri, mut body, events, billed) in [
        (CHAT, chat, answers, (9, 10_000)),
        ("/v1/completions", list, prompts, (2_000, 21)),
    ] {
        let Some(run) = run(40_000, vec![Reply::stream(&events)]).await else {
            return;
        };
        body["stream_options"] = json!({"continuous_usage_stats": true});
        run.leave_after(uri, &body, "end").await;
        assert_eq!(run.left().await, billed, "{uri}");
    }
}

/// Words longer than 4 characters do not take the bill of an answer left early
/// past the `max_tokens` it was asked with. A server's own name for the limit,
/// which it may follow instead, leaves the text to be counted.
#[tokio::test]
async fn leaving_never_costs_more_than_the_request_allowed() {
    let words = says(&"incomprehensibilities ".repeat(10));
    for (n_predict, output) in [(None, 40), (Some(8_000), 55)] {
        let Some(run) = run(LIMIT, vec![Reply::stream(&[words.clone(), says("end")])]).await else {
            return;
        };
        let mut body = chat(Some(40));
        if let Some(n) = n_predict {
            body["n_predict"] = json!(n);
        }
        run.leave_after(CHAT, &body, "end").await;
        assert_eq!(run.left().await, (prompt(), output), "{n_predict:?}");
    }
}

/// A client that leaves at `[DONE]`, before the upstream has closed and the
/// request has settled, pays what the upstream reported.
#[tokio::test]
async fn leaving_after_the_last_event_costs_the_reported_usage() {
    let mut reply = Reply::stream(&[
        says("Hello"),
        json!({"choices": [], "usage": {"prompt_tokens": 11, "completion_tokens": 70}}),
    ]);
    reply.chunks.push("data: [DONE]\n\n".into());
    let Some(run) = run(LIMIT, vec![reply]).await else {
        return;
    };
    // The client did not ask for the usage, so it does not see it.
    run.leave_after(CHAT, &chat(Some(8_000)), "[DONE]").await;
    assert_eq!(run.left().await, (11, 70));
}

/// An answer in one piece costs the usage in it once that has arrived, and
/// the text so far until then.
#[tokio::test]
async fn leaving_a_json_answer_costs_what_has_arrived() {
    let whole = json!({
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "word ".repeat(80)}}],
        "usage": {"prompt_tokens": 11, "completion_tokens": 90},
    })
    .to_string();
    let (start, _) = whole.split_at(whole.find("word").unwrap() + 200);
    for (sent, last, billed) in [
        (whole.as_str(), "90", (11, 90)),
        (start, "word", (prompt(), 50)),
    ] {
        let reply = Reply::raw(JSON, vec![sent.into()]);
        let Some(run) = run(LIMIT, vec![reply]).await else {
            return;
        };
        let mut body = chat(Some(8_000));
        body["stream"] = json!(false);
        run.leave_after(CHAT, &body, last).await;
        assert_eq!(run.left().await, billed);
    }
}

/// An answer whose text is not a model's output costs its prompt alone:
/// embeddings, a rerank that repeats its documents, and speech, which has its
/// own price.
#[tokio::test]
async fn an_answer_without_model_text_costs_the_prompt() {
    let embeddings = r#"{"data":[{"object":"embedding","embedding":[0.25,0.5"#;
    let rerank = r#"{"results":[{"index":0,"document":{"text":"one two three four five"#;
    let cases = [
        ("/v1/embeddings", "embedding", JSON, embeddings, "0.5"),
        ("/v1/rerank", "rerank", JSON, rerank, "five"),
        (
            "/v1/audio/speech",
            "audio_speech",
            "audio/mpeg",
            "ID3 \"text\":\"abcd\"",
            "ID3",
        ),
    ];
    for (uri, model_type, content_type, sent, last) in cases {
        let reply = Reply::raw(content_type, vec![sent.into()]);
        let Some(run) = run(LIMIT, vec![reply]).await else {
            return;
        };
        run.model(|m| {
            m.model_type = model_type.into();
            m.cost_per_character = 0.5;
        })
        .await;
        let body = json!({"model": "m", "input": "say it", "query": "q", "documents": ["d"]});
        run.leave_after(uri, &body, last).await;
        let row = run.rows(1).await.remove(0);
        assert_eq!(run.assert_left(&row).await.1, 0, "{uri}");
        let speech = if uri.ends_with("speech") { 3.0 } else { 0.0 };
        assert_eq!(row["cost_usd"], speech, "{uri}");
    }
}

/// A rerank whose answer breaks off costs nothing, though it had begun to
/// repeat the documents: they are not output.
#[tokio::test]
async fn a_rerank_that_breaks_off_has_no_output() {
    let mut reply = Reply::raw(
        JSON,
        vec![r#"{"results":[{"document":{"text":"one two three"#.into()],
    );
    reply.breaks = true;
    let Some(run) = run(LIMIT, vec![reply]).await else {
        return;
    };
    run.model(|m| m.model_type = "rerank".into()).await;
    let body = json!({"model": "m", "query": "q", "documents": ["one two three four"]});
    let resp = run.send("/v1/rerank", &body).await;
    let whole = axum::body::to_bytes(resp.into_body(), usize::MAX).await;
    assert!(whole.is_err(), "the client is told");
    let row = run.rows(1).await.remove(0);
    assert_eq!(row["status_code"], 502);
    assert_eq!(
        (&row["input_tokens"], &row["output_tokens"]),
        (&json!(0), &json!(0))
    );
}

/// Responses and Messages wrap the chat pipeline: leaving them leaves it.
#[tokio::test]
async fn leaving_the_other_surfaces_costs_the_same() {
    let input = json!([{"role": "user", "content": "hi"}]);
    for (uri, body) in [
        (
            "/v1/responses",
            json!({"model": "m", "stream": true, "input": input, "max_output_tokens": 8_000}),
        ),
        (
            "/v1/messages",
            json!({"model": "m", "stream": true, "messages": input, "max_tokens": 8_000}),
        ),
    ] {
        let reply = Reply::stream(&[says(&"word ".repeat(80)), says("end")]);
        let Some(run) = run(LIMIT, vec![reply]).await else {
            return;
        };
        run.leave_after(uri, &body, "end").await;
        assert_eq!(run.left().await, (prompt(), 100), "{uri}");
    }
}

impl Run {
    /// Give the model the gateway's tool loop, armed by the image boon.
    /// Images are `image`'s to make.
    async fn with_tools(&mut self, image: &str) {
        self.gw.state.boons = crate::boons::BoonEngine::new(obleth_config::BoonSettings {
            image_generation: obleth_config::ImageGenerationBoonSettings {
                enabled: true,
                image_model: Some("image".into()),
                ..Default::default()
            },
            ..Default::default()
        });
        self.model(|m| {
            m.boons = vec!["image_generation".into()];
            m.supports_function_calling = true;
        })
        .await;
        let mut m = route("image", image, Default::default());
        m.model_type = "image".into();
        self.gw.register(m).await;
    }
}

/// A turn that writes `text` and calls the image tool.
fn tool_turn(text: &str) -> Vec<Value> {
    vec![
        says(text),
        delta(json!({"tool_calls": [{"index": 0, "id": "t1", "function":
            {"name": "generate_image", "arguments": "{\"prompt\":\"a cat\"}"}}]})),
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 300, "completion_tokens": 40}}),
    ]
}

/// The gateway's own tool loop: a turn that has ended is billed on its own,
/// and a client that leaves pays the one being written besides. Its prompt is
/// the conversation so far, tool results included.
#[tokio::test]
async fn leaving_a_tool_loop_costs_the_turn_being_written() {
    let turns = vec![
        Reply::stream(&tool_turn("Let me draw.")).ending(),
        Reply::stream(&[says(&"word ".repeat(80)), says("end")]),
    ];
    let Some(mut run) = run(LIMIT, turns).await else {
        return;
    };
    // Nothing listens there: the tool's result says so.
    run.with_tools("http://127.0.0.1:1/v1").await;
    run.leave_after(CHAT, &chat(Some(8_000)), "end").await;
    let rows = run.rows(2).await;
    let (turn, own) = (&rows[0], &rows[1]);
    assert_eq!(turn["request_type"], "tool_loop");
    assert_eq!(
        (&turn["input_tokens"], &turn["output_tokens"]),
        (&json!(300), &json!(40))
    );
    let (input, output) = run.assert_left(own).await;
    assert_eq!(output, 100);
    assert!((341..=440).contains(&input), "{input}");
}

/// Between two turns no model writes: the request itself costs nothing more.
#[tokio::test]
async fn leaving_while_a_tool_runs_costs_the_turns_so_far() {
    let turns = vec![Reply::stream(&tool_turn("Let me draw.")).ending()];
    let Some(mut run) = run(LIMIT, turns).await else {
        return;
    };
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let image = format!("http://{}/v1", silent.local_addr().unwrap());
    run.with_tools(&image).await;
    run.leave_after(CHAT, &chat(Some(8_000)), "a cat").await;
    let rows = run.rows(2).await;
    assert_eq!(rows[0]["output_tokens"], 40);
    assert_eq!(run.assert_left(&rows[1]).await, (0, 0));
}

/// The first turn, and the arguments of a call the client does not see yet.
#[tokio::test]
async fn leaving_the_first_turn_of_a_tool_loop_costs_what_it_wrote() {
    let mut events = tool_turn("four");
    events.truncate(2);
    events.push(says("end"));
    let Some(mut run) = run(LIMIT, vec![Reply::stream(&events)]).await else {
        return;
    };
    run.with_tools("http://127.0.0.1:1/v1").await;
    run.leave_after(CHAT, &chat(Some(8_000)), "end").await;
    // "four", 18 characters of arguments and "end".
    let (input, output) = run.left().await;
    assert_eq!(output, 6);
    // The prompt the model read has the tool in it.
    assert!(input > prompt(), "{input}");
}

/// An answer the gateway holds back until it is whole costs a client that
/// does not wait for it what had been written.
#[tokio::test]
async fn leaving_before_a_held_answer_is_sent_costs_what_was_written() {
    let start = r#"{"choices":[{"index":0,"message":{"content":"four four four four "#;
    let Some(mut run) = run(LIMIT, vec![Reply::raw(JSON, vec![start.into()])]).await else {
        return;
    };
    run.gw.state.boons = crate::boons::BoonEngine::new(obleth_config::BoonSettings {
        structured_output: obleth_config::StructuredOutputBoonSettings {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    });
    run.model(|m| m.boons = vec!["structured_output".into()])
        .await;
    let mut body = chat(Some(8_000));
    body["response_format"] = json!({"type": "json_object"});
    let request = run.send(CHAT, &body);
    let gone = tokio::time::timeout(Duration::from_secs(1), request).await;
    assert!(gone.is_err(), "nothing to send yet");
    let row = run.rows(1).await.remove(0);
    assert_eq!(run.assert_left(&row).await.1, 5, "{row}");
    assert_eq!(
        row["error_reason"],
        "client disconnected before the answer was sent"
    );
}

/// A drafter that writes ten words, and a target that agrees with the first
/// `agrees` of them and goes on in its own words. Both then fall silent.
async fn spawn_cascade(agrees: usize) -> String {
    const PREFIX: usize = 22;
    let tokenize = |Json(body): Json<Value>| async move {
        let ids: Vec<usize> = match body["prompt"].as_str() {
            // The conversation, and what closes its empty think block.
            None => (0..PREFIX - 2).collect(),
            Some(text) if text.contains("think") => vec![98, 99],
            Some(text) => (100..100 + text.split_whitespace().count()).collect(),
        };
        Json(json!({"tokens": ids, "token_strs": []}))
    };
    let score = move |Json(body): Json<Value>| async move {
        let ids = body["prompt"].as_array().unwrap().clone();
        let logprob = if ids.len() > PREFIX + agrees {
            -9.0
        } else {
            -0.1
        };
        let rank = if ids.len() > PREFIX + agrees { 9 } else { 1 };
        let picks: Vec<Value> = ids
            .iter()
            .map(|id| json!({id.to_string(): {"rank": rank, "logprob": logprob}}))
            .collect();
        Json(json!({"choices": [{"prompt_logprobs": picks}]}))
    };
    let write = |Json(body): Json<Value>| async move {
        let events = match body["model"] == "drafter-upstream" {
            true => (0..10).map(|n| says(&format!("w{n} "))).collect(),
            false => {
                let thought = "word ".repeat(80);
                let both = json!({"reasoning_content": thought, "reasoning": thought});
                vec![delta(both), says("end")]
            }
        };
        let text: String = events.iter().map(sse).collect();
        let silence = futures_util::stream::pending();
        let start = futures_util::stream::iter([Ok::<_, std::io::Error>(text)]);
        Response::builder()
            .header(header::CONTENT_TYPE, SSE)
            .body(Body::from_stream(start.chain(silence)))
            .unwrap()
    };
    let app = Router::new()
        .route("/tokenize", post(tokenize))
        .route("/v1/completions", post(score))
        .route("/v1/chat/completions", post(write));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// Speculation: the words of the draft that were sent, and what the target
/// has written of the rest once it goes on itself.
#[tokio::test]
async fn leaving_a_speculated_answer_costs_what_was_sent_of_it() {
    // The first five words pass and no more come, or the next five fail and
    // the target continues.
    for (agrees, last, billed, helpers) in [(5, "w4", (22, 5), 0), (5, "end", (22, 105), 2)] {
        let Some(mut run) = run(LIMIT, vec![Reply::stream(&[])]).await else {
            return;
        };
        run.gw.state.boons = crate::boons::BoonEngine::new(obleth_config::BoonSettings {
            speculation: obleth_config::SpeculationBoonSettings {
                enabled: true,
                draft_model: Some("drafter".into()),
                first_chunk_tokens: 5,
                chunk_tokens: 5,
                // Slow enough that a client can leave on the last word.
                pace_ms: 50,
                ..Default::default()
            },
            ..Default::default()
        });
        let base = spawn_cascade(agrees).await;
        run.gw
            .register(route("drafter", &base, Default::default()))
            .await;
        run.model(|m| {
            m.boons = vec!["speculation".into()];
            m.api_base = base.clone();
            m.verify_api_base = base.clone();
        })
        .await;
        run.leave_after(CHAT, &chat(Some(8_000)), last).await;
        let rows = run.rows(1 + helpers).await;
        assert_eq!(run.assert_left(&rows[helpers]).await, billed, "{rows:?}");
    }
}

/// serde_json before 1.0.157 did not count the nesting inside the key it keeps
/// raw JSON under, so one request could run a worker out of stack, which ends
/// the whole process (RUSTSEC-2026-0650).
#[tokio::test]
async fn nesting_hidden_in_raw_json_is_refused() {
    let Some(run) = run(0, vec![]).await else {
        return;
    };
    let mut nested = "1".to_string();
    for _ in 0..400 {
        let text = format!("{}{nested}{}", "[".repeat(120), "]".repeat(120))
            .replace('\\', "\\u005c")
            .replace('"', "\\u0022");
        nested = format!(r#"{{"$serde_json::private::RawValue":"{text}"}}"#);
    }
    let messages = r#"[{"role":"user","content":"hi"}]"#;
    let body = format!(r#"{{"model":"m","messages":{messages},"x":{nested}}}"#);
    let resp = run.send_text(CHAT, body).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}
