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
    let used = up.used.load(Ordering::SeqCst);
    let usage = json!({
        "prompt_tokens": used - 1, "completion_tokens": 1, "total_tokens": used,
    });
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

/// A gateway, a model `m` and a tenant limited to [`LIMIT`] tokens a minute.
async fn run(used: u64) -> Option<Run> {
    let gw = gateway().await?;
    let up = Arc::new(Upstream::default());
    up.used.store(used, Ordering::SeqCst);
    let app = Router::new()
        .route("/v1/chat/completions", post(answer))
        .route("/v1/embeddings", post(answer))
        .with_state(up.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    gw.register(route("m", &base, Default::default())).await;
    let mut key = crate::boons::test_support::test_key();
    key.key_id = Uuid::new_v4();
    key.tenant_id = Uuid::new_v4();
    key.tokens_per_minute = LIMIT;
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
            // An embedding's input is not in the estimate; `max_tokens` is.
            json!({"model": "m", "input": "hi", "max_tokens": 131_072}),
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
/// leaves during it pays the estimate, as before, which here is a whole debt.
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
    run.assert_bucket(-LIMIT).await;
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
