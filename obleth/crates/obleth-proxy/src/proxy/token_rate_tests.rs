//! The tokens-per-minute limit through the whole pipeline: a request takes its
//! estimate from the tenant's bucket when it is admitted, and when it ends the
//! bucket is short of what it used, however it ended. Needs Postgres and Redis
//! (`OBLETH_TEST_DATABASE_URL`, `OBLETH_TEST_REDIS_URL`); skipped without them.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::reasoning::pipeline::{gateway, route, Gateway};

const LIMIT: i64 = 1_000;

/// A model server that says each request used `used` tokens.
#[derive(Default)]
struct Upstream {
    used: AtomicU64,
    /// Requests that reached it.
    seen: AtomicU32,
    /// How many of the next requests answer 500.
    failures: AtomicU32,
    /// Never answer.
    hang: AtomicBool,
    /// Report no usage.
    silent: AtomicBool,
    /// Answer this instead.
    answer: std::sync::Mutex<Option<String>>,
    /// Delete this Redis key when a request arrives.
    delete: std::sync::Mutex<Option<String>>,
    /// Redis runs what it is sent, but its answers wait, until a request
    /// arrives here (see [`slow_redis`]).
    redis_stalls: Arc<AtomicBool>,
}

async fn answer(State(up): State<Arc<Upstream>>, Json(body): Json<Value>) -> Response<Body> {
    up.seen.fetch_add(1, Ordering::SeqCst);
    up.redis_stalls.store(false, Ordering::SeqCst);
    let delete = up.delete.lock().unwrap().take();
    if let Some(key) = delete {
        let _: () = redis::cmd("DEL")
            .arg(key)
            .query_async(&mut raw_redis().await)
            .await
            .unwrap();
    }
    if up.hang.load(Ordering::SeqCst) {
        std::future::pending::<()>().await;
    }
    let failing = up
        .failures
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
    if failing.is_ok() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if let Some(answer) = up.answer.lock().unwrap().clone() {
        return ([(header::CONTENT_TYPE, "application/json")], answer).into_response();
    }
    let used = up.used.load(Ordering::SeqCst);
    let usage = json!({
        "prompt_tokens": used - 1, "completion_tokens": 1, "total_tokens": used,
    });
    if up.silent.load(Ordering::SeqCst) {
        return Json(json!({"object": "list", "data": [{"index": 0}]})).into_response();
    }
    if body.get("input").is_some() {
        return Json(json!({
            "object": "list",
            "data": [{"object": "embedding", "index": 0, "embedding": [0.5]}],
            "usage": {"prompt_tokens": used, "total_tokens": used},
        }))
        .into_response();
    }
    if body["stream"] == true {
        let events = [
            json!({"choices": [{"index": 0, "delta": {"content": "ok"}}]}),
            json!({"choices": [], "usage": usage}),
        ];
        let text = events.map(|e| format!("data: {e}\n\n")).concat() + "data: [DONE]\n\n";
        return ([(header::CONTENT_TYPE, "text/event-stream")], text).into_response();
    }
    Json(json!({
        "id": "c1",
        "object": "chat.completion",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "ok"},
            "finish_reason": "stop",
        }],
        "usage": usage,
    }))
    .into_response()
}

async fn raw_redis() -> redis::aio::MultiplexedConnection {
    let url = std::env::var("OBLETH_TEST_REDIS_URL").expect("checked by `gateway`");
    let client = redis::Client::open(url).unwrap();
    client.get_multiplexed_async_connection().await.unwrap()
}

struct Run {
    gw: Gateway,
    up: Arc<Upstream>,
    base: String,
    secret: String,
    tenant: Uuid,
}

/// A new key of a new tenant limited to [`LIMIT`] tokens a minute.
fn limited_key() -> ResolvedKey {
    let mut key = crate::boons::test_support::test_key();
    key.key_id = Uuid::new_v4();
    key.tenant_id = Uuid::new_v4();
    key.tokens_per_minute = LIMIT;
    key
}

/// A gateway, a model `m` and a tenant limited to [`LIMIT`] tokens a minute.
async fn run(used: u64) -> Option<Run> {
    let gw = gateway().await?;
    let up = Arc::new(Upstream::default());
    up.used.store(used, Ordering::SeqCst);
    let app = Router::new()
        .route("/v1/chat/completions", post(answer))
        .route("/v1/completions", post(answer))
        .route("/v1/embeddings", post(answer))
        .route("/v1/images/generations", post(answer))
        .route("/v1/rerank", post(answer))
        .route("/v1/score", post(answer))
        .route("/v1/moderations", post(answer))
        .route("/v1/classify", post(answer))
        .route("/v1/pooling", post(answer))
        .route("/v1/audio/speech", post(answer))
        .with_state(up.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    gw.register(route("m", &base, Default::default())).await;
    let key = limited_key();
    let (tenant, secret) = (key.tenant_id, format!("sk-rate-{}", Uuid::new_v4()));
    let hash = obleth_config::hash_api_key(&secret);
    gw.state.key_cache.insert(hash, Arc::new(key)).await;
    Some(Run {
        gw,
        up,
        base,
        secret,
        tenant,
    })
}

/// A chat whose estimate is far above [`LIMIT`]: `max_tokens` is counted up to
/// 8,192.
fn large_chat() -> Value {
    json!({
        "model": "m",
        "messages": [{"role": "user", "content": "hi"}],
        "max_tokens": 131_072,
    })
}

impl Run {
    async fn send(&self, uri: &str, body: &Value) -> Response<Body> {
        let req = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {}", self.secret))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        proxy_handler(State(self.gw.state.clone()), req).await
    }

    /// Send, read the whole answer (a request settles before its answer
    /// ends), and return both.
    async fn post(&self, uri: &str, body: &Value) -> (StatusCode, String) {
        let resp = self.send(uri, body).await;
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await;
        let text = String::from_utf8(bytes.unwrap().to_vec()).unwrap();
        (status, text)
    }

    /// What the tenant's bucket holds. Settling nothing changes nothing.
    async fn bucket(&self) -> i64 {
        let redis = &self.gw.state.redis;
        redis
            .settle_bucket(&self.tenant, LIMIT, LIMIT, 0, 0)
            .await
            .unwrap()
    }

    /// Assert the bucket holds `tokens`, give or take five seconds of refill,
    /// waiting for a settlement that runs in the background.
    async fn assert_bucket(&self, tokens: i64) {
        let mut left = i64::MIN;
        for _ in 0..200 {
            left = self.bucket().await;
            if (tokens..=tokens + 83).contains(&left) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the bucket holds {left}, not {tokens}");
    }
}

/// The leak: an estimate above the limit gave back more than it had taken, so
/// a large `max_tokens` switched the limit off and all of these were admitted.
#[tokio::test]
async fn a_large_max_tokens_does_not_switch_the_limit_off() {
    let mut stream = large_chat();
    stream["stream"] = json!(true);
    let bodies = [
        ("/v1/chat/completions", "chat", large_chat()),
        ("/v1/chat/completions", "chat", stream),
        (
            "/v1/embeddings",
            "embedding",
            // An embedding has no output: what makes it large is its input.
            json!({"model": "m", "input": "word ".repeat(10_000)}),
        ),
    ];
    for (uri, model_type, body) in bodies {
        let Some(run) = run(900).await else { return };
        let mut m = route("m", &run.base, Default::default());
        m.model_type = model_type.into();
        run.gw.register(m).await;
        for n in 0..10 {
            let (status, text) = run.post(uri, &body).await;
            if n == 0 {
                assert_eq!(status, StatusCode::OK, "a full bucket admits it: {text}");
                run.assert_bucket(100).await;
            } else {
                assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{uri} {n}: {text}");
                assert!(text.contains("token budget exceeded"), "{text}");
            }
        }
        assert_eq!(run.up.seen.load(Ordering::SeqCst), 1, "{uri}");
        // The tenant pays for the 900 it used: a small chat still fits.
        if model_type == "chat" {
            let mut small = large_chat();
            small["max_tokens"] = json!(10);
            let (status, text) = run.post(uri, &small).await;
            assert_eq!(status, StatusCode::OK, "{text}");
        }
    }
}

/// The gaps: `n`, a list of prompts and what is to be embedded were not in the
/// estimate, so requests worth many times the limit were admitted at once.
/// While one runs, the bucket is short of all it asks for.
#[tokio::test]
async fn a_request_takes_what_it_asks_for() {
    let words = |tokens: usize| "abcd".repeat(tokens);
    let hi = json!([{"role": "user", "content": "hi"}]);
    let cases = [
        // The prompt is 5 tokens.
        (
            "/v1/chat/completions",
            json!({"messages": hi, "max_tokens": 200, "n": 3}),
            605,
        ),
        (
            "/v1/chat/completions",
            json!({"messages": hi, "max_tokens": 300, "n": 100}),
            30_005,
        ),
        // No output cap: a guess of 512, as before.
        ("/v1/chat/completions", json!({"messages": hi}), 517),
        (
            "/v1/completions",
            json!({"prompt": vec![words(50); 8], "max_tokens": 10, "best_of": 2}),
            400 + 8 * 2 * 10,
        ),
        (
            "/v1/completions",
            json!({"prompt": vec![words(1000); 50], "max_tokens": 1}),
            50_050,
        ),
        (
            "/v1/completions",
            json!({"prompt": "abcd", "suffix": words(600), "max_tokens": 1}),
            602,
        ),
        // The file an agent wrote is in the arguments of its call.
        (
            "/v1/chat/completions",
            json!({"messages": [hi[0], {"role": "assistant", "tool_calls": [
                {"function": {"name": "write", "arguments": words(600)}}]}], "max_tokens": 1}),
            // The call's name and frame are 9 or 10.
            5 + 4 + 600 + 10 + 1,
        ),
        ("/v1/embeddings", json!({"input": words(600)}), 600),
        (
            "/v1/embeddings",
            json!({"input": vec![vec![7; 200]; 3]}),
            600,
        ),
        ("/v1/embeddings", json!({"input": words(40_000)}), 40_000),
        // The query is read with each document.
        (
            "/v1/rerank",
            json!({"query": words(20), "documents": vec![words(100); 5]}),
            600,
        ),
        (
            "/v1/score",
            json!({"text_1": words(20), "text_2": vec![words(100); 5]}),
            600,
        ),
        ("/v1/moderations", json!({"input": words(600)}), 600),
        ("/v1/classify", json!({"input": vec![words(300); 2]}), 600),
        ("/v1/pooling", json!({"input": words(40_000)}), 40_000),
    ];
    for (uri, mut body, estimate) in cases {
        let Some(run) = run(1).await else { return };
        run.up.hang.store(true, Ordering::SeqCst);
        body["model"] = json!("m");
        let mut first = std::pin::pin!(run.send(uri, &body));
        while run.up.seen.load(Ordering::SeqCst) == 0 {
            let gone = tokio::time::timeout(Duration::from_millis(10), &mut first).await;
            assert!(gone.is_err(), "{uri}: the upstream never answers");
        }
        // One above the limit leaves a debt of at most the limit.
        run.assert_bucket((LIMIT - estimate).max(-LIMIT)).await;
        run.up.hang.store(false, Ordering::SeqCst);
        let (status, text) = run.post(uri, &body).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{uri}: {text}");
        assert_eq!(run.up.seen.load(Ordering::SeqCst), 1);
    }
}

/// Where the model server reports no usage, an embedding or a rerank is billed
/// its input and no output. An image or a speech request is billed what it always was,
/// its prompt and one guess: `n` pictures and the text to speak are paid for
/// by the picture and the character, not in tokens.
#[tokio::test]
async fn an_unreported_usage_is_billed_by_the_kind_of_request() {
    let words = |tokens: usize| "abcd".repeat(tokens);
    let cases = [
        (
            "/v1/embeddings",
            "embedding",
            json!({"input": vec![words(100); 3]}),
            300,
        ),
        (
            "/v1/rerank",
            "rerank",
            json!({"query": words(20), "documents": vec![words(100); 5]}),
            600,
        ),
        (
            "/v1/images/generations",
            "image",
            json!({"prompt": words(10), "n": 10}),
            10 + 512,
        ),
        (
            "/v1/audio/speech",
            "audio_speech",
            json!({"input": words(5_000)}),
            512,
        ),
    ];
    for (uri, model_type, mut body, billed) in cases {
        let Some(run) = run(1).await else { return };
        run.up.silent.store(true, Ordering::SeqCst);
        let mut m = route("m", &run.base, Default::default());
        m.model_type = model_type.into();
        run.gw.register(m).await;
        body["model"] = json!("m");
        let (status, text) = run.post(uri, &body).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {text}");
        run.assert_bucket(LIMIT - billed).await;
    }
}

/// A rerank costs what its server states for the whole request, wherever in the
/// answer that is, and otherwise what was sent of it, up to what the model's
/// window lets it read. The count of a single result is not the request's.
#[tokio::test]
async fn a_rerank_is_billed_what_was_read_of_it() {
    let words = |tokens: usize| "abcd".repeat(tokens);
    let result = |i: usize| {
        json!({"index": i, "document": {"text": words(300)}, "relevance_score": 0.5,
               "meta_info": {"prompt_tokens": 5}})
    };
    let results = json!((0..20).map(result).collect::<Vec<_>>()).to_string();
    let vllm = format!(
        r#"{{"id":"r","model":"m","usage":{{"prompt_tokens":700,"total_tokens":700}},"results":{results}}}"#
    );
    let older = format!(r#"{{"id":"r","usage":{{"total_tokens":700}},"results":{results}}}"#);
    for (answer, window, billed) in [
        (vllm, 8_192, 700),
        (older, 8_192, 700),
        // SGLang's list, and a server that cuts each pair to 40 tokens.
        (results.clone(), 8_192, 20 * 45),
        (results, 40, 20 * 40),
    ] {
        let Some(run) = run(1).await else { return };
        *run.up.answer.lock().unwrap() = Some(answer);
        let mut m = route("m", &run.base, Default::default());
        m.model_type = "rerank".into();
        m.context_window = window;
        run.gw.register(m).await;
        let body = json!({"model": "m", "query": words(5), "documents": vec![words(40); 20]});
        let (status, text) = run.post("/v1/rerank", &body).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        run.assert_bucket(LIMIT - billed).await;
    }
}

/// Each prompt of a list has a context window of its own: Auto does not take
/// the list for one prompt that is too long for the model.
#[tokio::test]
async fn auto_fits_the_longest_prompt_of_a_list() {
    let Some(run) = run(1).await else { return };
    let mut m = route("m", &run.base, Default::default());
    m.context_window = 500;
    run.gw
        .state
        .model_registry
        .store(vec![crate::router::Candidate {
            model: Arc::new(m),
            healthy: true,
            levels: Vec::new(),
        }]);
    let list = |tokens: usize, prompts: usize| {
        let prompt = vec!["abcd".repeat(tokens); prompts];
        json!({"model": "auto", "prompt": prompt, "max_tokens": 1})
    };
    let (status, text) = run.post("/v1/completions", &list(600, 1)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{text}");
    let (status, text) = run.post("/v1/completions", &list(100, 9)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
}

/// A request larger than a whole term budget is not refused for good: it is
/// admitted while some of the budget is left and nothing else holds it.
#[tokio::test]
async fn a_request_larger_than_a_term_budget_is_admitted_once() {
    let Some(run) = run(5_000).await else { return };
    let mut key = limited_key();
    key.tokens_per_minute = 0;
    key.key_budget_tokens = Some(1_000);
    let hash = obleth_config::hash_api_key(&run.secret);
    run.gw.state.key_cache.insert(hash, Arc::new(key)).await;
    let body = json!({"model": "m", "input": vec!["abcd".repeat(500); 10]});

    run.up.hang.store(true, Ordering::SeqCst);
    {
        let mut first = std::pin::pin!(run.send("/v1/embeddings", &body));
        while run.up.seen.load(Ordering::SeqCst) == 0 {
            let gone = tokio::time::timeout(Duration::from_millis(10), &mut first).await;
            assert!(gone.is_err(), "the upstream never answers");
        }
        run.up.hang.store(false, Ordering::SeqCst);
        let (status, text) = run.post("/v1/embeddings", &body).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{text}");
        assert!(text.contains("held by requests in flight"), "{text}");
    }
    // Its client left and pays for the prompt, which spends the budget.
    for _ in 0..200 {
        let (status, text) = run.post("/v1/embeddings", &body).await;
        if status == StatusCode::FORBIDDEN {
            assert!(text.contains("term budget exhausted"), "{text}");
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the budget is still held");
}

/// A request that used nothing gets back all it took, and one tried twice
/// settles once.
#[tokio::test]
async fn a_failed_request_costs_nothing_and_a_retried_one_is_settled_once() {
    let Some(run) = run(900).await else { return };
    run.up.failures.store(5, Ordering::SeqCst);
    for _ in 0..5 {
        let (status, text) = run.post("/v1/chat/completions", &large_chat()).await;
        assert!(status.is_server_error(), "{status} {text}");
        run.assert_bucket(LIMIT).await;
    }
    let mut m = route("m", &run.base, Default::default());
    m.max_retries = 1;
    m.retry_backoff_ms = 1;
    run.gw.register(m).await;
    run.up.failures.store(1, Ordering::SeqCst);
    let (status, text) = run.post("/v1/chat/completions", &large_chat()).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(run.up.seen.load(Ordering::SeqCst), 7);
    run.assert_bucket(100).await;
}

/// A client that leaves before the answer pays for its prompt; one that
/// leaves during it pays what the answer had come to, not its estimate.
#[tokio::test]
async fn a_client_that_leaves_settles_against_what_was_taken() {
    let Some(run) = run(900).await else { return };
    run.up.hang.store(true, Ordering::SeqCst);
    let mut body = large_chat();
    body["messages"][0]["content"] = json!("word ".repeat(160));
    let request = run.send("/v1/chat/completions", &body);
    let gone = tokio::time::timeout(Duration::from_secs(1), request).await;
    assert!(gone.is_err(), "the upstream never answers");
    assert_eq!(run.up.seen.load(Ordering::SeqCst), 1);
    // The refill of that second comes on top; the prompt is about 200.
    let mut left = i64::MIN;
    for _ in 0..200 {
        left = run.bucket().await;
        if left > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!((780..=900).contains(&left), "{left}");

    let Some(run) = self::run(900).await else {
        return;
    };
    let mut body = large_chat();
    body["stream"] = json!(true);
    let resp = run.send("/v1/chat/completions", &body).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let mut stream = resp.into_body().into_data_stream();
    assert!(stream.next().await.is_some());
    drop(stream);
    run.assert_bucket(100).await;
}

/// Failing open, a request Redis could not take a reservation for took
/// nothing. It gives nothing back, and is charged what it used.
#[tokio::test]
async fn a_request_admitted_without_a_reservation_gives_nothing_back() {
    let Some(mut run) = run(300).await else {
        return;
    };
    run.gw.state.fail_open = true;
    // A value of the wrong type fails the reservation. It is gone again when
    // the request settles, against a new bucket, which is full.
    let key = format!("obleth:budget:{}", run.tenant);
    let _: () = redis::cmd("SET")
        .arg(&key)
        .arg("x")
        .query_async(&mut raw_redis().await)
        .await
        .unwrap();
    *run.up.delete.lock().unwrap() = Some(key);
    let (status, text) = run.post("/v1/chat/completions", &large_chat()).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    run.assert_bucket(LIMIT - 300).await;
}

/// A Redis store behind a relay that holds its answers back while `stalls`.
async fn slow_redis(stalls: Arc<AtomicBool>) -> obleth_redis::RedisStore {
    let url = std::env::var("OBLETH_TEST_REDIS_URL").expect("checked by `gateway`");
    let info = url.strip_prefix("redis://").expect("a redis:// URL");
    let (auth, address) = match info.rsplit_once('@') {
        Some((auth, address)) => (format!("{auth}@"), address.to_owned()),
        None => (String::new(), info.to_owned()),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((inbound, _)) = listener.accept().await {
            let outbound = tokio::net::TcpStream::connect(&address).await.unwrap();
            let (mut from_gateway, mut to_gateway) = inbound.into_split();
            let (mut from_redis, mut to_redis) = outbound.into_split();
            tokio::spawn(async move { tokio::io::copy(&mut from_gateway, &mut to_redis).await });
            let stalls = stalls.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n @ 1..) = from_redis.read(&mut buf).await {
                    while stalls.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    if to_gateway.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    obleth_redis::RedisStore::connect(&format!("redis://{auth}127.0.0.1:{port}"))
        .await
        .expect("connect through the relay")
}

/// Failing open, a reservation Redis made but answered too late is given back
/// like any other: a slow Redis does not leave a tenant in debt.
#[tokio::test]
async fn a_reservation_answered_too_late_is_given_back() {
    let Some(mut run) = run(300).await else {
        return;
    };
    run.gw.state.fail_open = true;
    run.gw.state.redis = slow_redis(run.up.redis_stalls.clone()).await;
    let mut small = large_chat();
    small["max_tokens"] = json!(500);
    for body in [small, large_chat()] {
        // From a full bucket each time.
        let _: () = redis::cmd("DEL")
            .arg(format!("obleth:budget:{}", run.tenant))
            .query_async(&mut raw_redis().await)
            .await
            .unwrap();
        run.up.redis_stalls.store(true, Ordering::SeqCst);
        let (status, text) = run.post("/v1/chat/completions", &body).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        run.assert_bucket(LIMIT - 300).await;
    }
}

/// An answer from the response cache reserves nothing and settles nothing.
#[tokio::test]
async fn a_cached_answer_leaves_the_bucket_alone() {
    let Some(run) = run(900).await else { return };
    let mut m = route("m", &run.base, Default::default());
    m.model_name = format!("m-{}", run.tenant);
    m.cache_enabled = true;
    m.cache_ttl_secs = 60;
    let mut body = large_chat();
    body["model"] = json!(m.model_name.clone());
    run.gw.register(m).await;
    for _ in 0..5 {
        let (status, text) = run.post("/v1/chat/completions", &body).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        run.assert_bucket(100).await;
    }
    assert_eq!(run.up.seen.load(Ordering::SeqCst), 1);
}
