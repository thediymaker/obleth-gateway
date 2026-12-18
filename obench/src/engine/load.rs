use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::StreamExt;

use crate::engine::stats::{RequestOutcome, Stats};
use crate::engine::usage;

pub struct LoadClient {
    http: reqwest::Client,
}

#[derive(Clone)]
pub struct ChatRequest {
    pub proxy_base: String,
    pub key: String,
    pub model: String,
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub stream: bool,
}

/// A standalone embeddings request routed to `/v1/embeddings`.
/// `output_tokens` is intentionally absent: embeddings return no completion tokens.
#[derive(Clone)]
pub struct EmbedRequest {
    pub proxy_base: String,
    pub key: String,
    pub model: String,
    pub input_tokens: u32,
}

/// Unified request descriptor. Engine dispatches on the variant; profile/target
/// concepts never leak into the engine layer.
#[derive(Clone)]
pub enum ProxyRequest {
    Chat(ChatRequest),
    Embed(EmbedRequest),
}

#[derive(Clone, Copy)]
pub struct RunConfig {
    pub conc: u32,
    pub duration_s: u64,
    pub warmup_s: u64,
}

impl LoadClient {
    pub fn new(pool_max: usize) -> Self {
        let http = reqwest::Client::builder()
            .pool_max_idle_per_host(pool_max)
            .tcp_nodelay(true)
            .build()
            .expect("reqwest client");
        Self { http }
    }

    /// Dispatch a `ProxyRequest` to the appropriate endpoint.
    pub async fn dispatch(&self, req: &ProxyRequest) -> RequestOutcome {
        match req {
            ProxyRequest::Chat(r) => self.chat(r).await,
            ProxyRequest::Embed(r) => self.embeddings(r).await,
        }
    }

    /// POST `/v1/embeddings`. Records `prompt_tokens`; `out_tokens` is always 0.
    pub async fn embeddings(&self, req: &EmbedRequest) -> RequestOutcome {
        // Pad input to ~input_tokens (~4 chars/token).
        let input = "obench ".repeat((req.input_tokens as usize * 4 / 7).max(1));
        let body = serde_json::json!({
            "model": req.model,
            "input": input,
        });

        let start = Instant::now();
        let send = self
            .http
            .post(format!("{}/v1/embeddings", req.proxy_base))
            .bearer_auth(&req.key)
            .json(&body)
            .send()
            .await;

        let resp = match send {
            Ok(r) => r,
            Err(e) => {
                return RequestOutcome {
                    total_ms: start.elapsed().as_millis() as u64,
                    ..Default::default()
                }
                .with_error(&e.to_string())
            }
        };

        let status = resp.status().as_u16();
        let ttfb_ms = start.elapsed().as_millis() as u64;
        let body = resp.text().await;
        let total_ms = start.elapsed().as_millis() as u64;

        if status != 200 {
            return RequestOutcome {
                status,
                ttfb_ms,
                total_ms,
                ..Default::default()
            };
        }

        let (text, cut) = match body {
            Ok(text) => (text, false),
            Err(_) => (String::new(), true),
        };
        // Parse `usage.prompt_tokens` from the embeddings response.
        let (prompt_tokens, estimated) = parse_embed_usage(&text, req.input_tokens);
        RequestOutcome {
            status,
            ttfb_ms,
            total_ms,
            in_tokens: prompt_tokens,
            out_tokens: 0,
            usage_estimated: estimated,
            gaps_ms: Vec::new(),
            incomplete: incomplete(cut, &embed_reply(&text)),
        }
    }

    pub async fn chat(&self, req: &ChatRequest) -> RequestOutcome {
        // Pad the prompt to ~input_tokens (~4 chars/token).
        let prompt = "obench ".repeat((req.input_tokens as usize * 4 / 7).max(1));
        let mut body = serde_json::json!({
            "model": req.model,
            "messages": [
                { "role": "system", "content": "obench load. Answer concisely." },
                { "role": "user", "content": prompt }
            ],
            "max_tokens": req.output_tokens,
            "stream": req.stream,
        });
        if req.stream {
            body["stream_options"] = serde_json::json!({ "include_usage": true });
        }

        let start = Instant::now();
        let send = self
            .http
            .post(format!("{}/v1/chat/completions", req.proxy_base))
            .bearer_auth(&req.key)
            .json(&body)
            .send()
            .await;

        let resp = match send {
            Ok(r) => r,
            Err(e) => {
                return RequestOutcome {
                    total_ms: start.elapsed().as_millis() as u64,
                    ..Default::default()
                }
                .with_error(&e.to_string())
            }
        };

        let status = resp.status().as_u16();
        let mut cut = false;
        let mut ttfb_ms = 0u64;
        let mut text = String::new();
        let mut sse = usage::SseReader::default();
        let mut gaps_ms: Vec<u64> = Vec::new();
        let mut last_chunk_at: Option<Instant> = None;
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    let now = Instant::now();
                    if ttfb_ms == 0 {
                        ttfb_ms = start.elapsed().as_millis() as u64;
                    } else if req.stream {
                        if let Some(prev) = last_chunk_at {
                            gaps_ms.push(now.duration_since(prev).as_millis() as u64);
                        }
                    }
                    last_chunk_at = Some(now);
                    if req.stream {
                        sse.feed(&bytes);
                    } else {
                        text.push_str(&String::from_utf8_lossy(&bytes));
                    }
                }
                Err(_) => {
                    cut = true;
                    break;
                }
            }
        }
        let total_ms = start.elapsed().as_millis() as u64;
        if ttfb_ms == 0 {
            ttfb_ms = total_ms;
        }

        if status != 200 {
            return RequestOutcome {
                status,
                ttfb_ms,
                total_ms,
                ..Default::default()
            };
        }

        let reply = if req.stream {
            sse.finish()
        } else {
            usage::from_json(&text)
        };
        let (u, estimated) = match reply.usage {
            Some(u) => (u, false),
            None => (usage::estimate(req.input_tokens, reply.content_chars), true),
        };
        RequestOutcome {
            status,
            ttfb_ms,
            total_ms,
            in_tokens: u.prompt_tokens,
            out_tokens: u.completion_tokens,
            usage_estimated: estimated,
            gaps_ms,
            incomplete: incomplete(cut, &reply),
        }
    }
}

/// Why a 200 answer did not arrive whole, if it did not: it carried an
/// error, its body broke off, or it never said it had ended. A missing usage
/// object alone leaves it whole.
fn incomplete(cut: bool, reply: &usage::Reply) -> Option<&'static str> {
    if reply.error {
        Some("error in the answer")
    } else if cut {
        Some("body cut off")
    } else if !reply.ended {
        Some("answer never ended")
    } else {
        None
    }
}

/// Whether an embeddings body arrived whole (it parses) and is an answer,
/// not an error object.
fn embed_reply(body: &str) -> usage::Reply {
    let parsed = serde_json::from_str::<serde_json::Value>(body);
    usage::Reply {
        ended: parsed.is_ok(),
        error: parsed.is_ok_and(|v| v.get("error").is_some()),
        ..Default::default()
    }
}

impl RequestOutcome {
    fn with_error(self, _msg: &str) -> RequestOutcome {
        // status 0 already marks a transport error; msg is for future logging.
        self
    }
}

/// Parse `usage.prompt_tokens` from an embeddings JSON response body.
/// Returns `(prompt_tokens, estimated)`. Falls back to `input_tokens` if parsing fails.
fn parse_embed_usage(body: &str, input_tokens: u32) -> (u64, bool) {
    #[derive(serde::Deserialize)]
    struct EmbedUsage {
        #[serde(default)]
        prompt_tokens: u64,
    }
    #[derive(serde::Deserialize)]
    struct EmbedEnv {
        usage: Option<EmbedUsage>,
    }
    if let Ok(env) = serde_json::from_str::<EmbedEnv>(body) {
        if let Some(u) = env.usage {
            if u.prompt_tokens > 0 {
                return (u.prompt_tokens, false);
            }
        }
    }
    (input_tokens as u64, true)
}

pub async fn run_closed_loop<F>(
    client: Arc<LoadClient>,
    make_req: F,
    cfg: RunConfig,
    stop: Arc<AtomicBool>,
    stats: Arc<Mutex<Stats>>,
) where
    F: Fn() -> ProxyRequest + Send + Sync + 'static,
{
    run_closed_loop_pinned(client, move |_| make_req(), cfg, stop, stats).await
}

/// As [`run_closed_loop`], but the request builder is told which worker is
/// asking, so callers can pin a worker to one tenant instead of re-sampling
/// per request. Pinning is what makes per-tenant offered load independent —
/// see [`crate::engine::fleet::tenant_for_worker`].
pub async fn run_closed_loop_pinned<F>(
    client: Arc<LoadClient>,
    make_req: F,
    cfg: RunConfig,
    stop: Arc<AtomicBool>,
    stats: Arc<Mutex<Stats>>,
) where
    F: Fn(usize) -> ProxyRequest + Send + Sync + 'static,
{
    let make_req = Arc::new(make_req);
    let started = Instant::now();
    let warmup = Duration::from_secs(cfg.warmup_s);
    let deadline = if cfg.duration_s == 0 {
        None
    } else {
        Some(Duration::from_secs(cfg.duration_s + cfg.warmup_s))
    };

    let mut handles = Vec::new();
    for worker in 0..cfg.conc {
        let client = client.clone();
        let make_req = make_req.clone();
        let stop = stop.clone();
        let stats = stats.clone();
        handles.push(tokio::spawn(async move {
            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                if let Some(d) = deadline {
                    if started.elapsed() >= d {
                        break;
                    }
                }
                let req = make_req(worker as usize);
                let outcome = client.dispatch(&req).await;
                if started.elapsed() >= warmup {
                    stats.lock().unwrap().record(&outcome);
                }
            }
        }));
    }
    for h in handles {
        let _ = h.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A server that reads one request and answers it with `response` as
    /// written, then closes the connection.
    async fn stub(response: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            // Headers, then as much body as they announce.
            loop {
                let n = sock.read(&mut buf).await.unwrap();
                req.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&req).to_lowercase();
                if let Some(end) = text.find("\r\n\r\n") {
                    let len = text
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if req.len() >= end + 4 + len {
                        break;
                    }
                }
            }
            sock.write_all(response.as_bytes()).await.unwrap();
            sock.shutdown().await.ok();
        });
        format!("http://{addr}")
    }

    async fn stream_from(response: &'static str) -> RequestOutcome {
        let req = ChatRequest {
            proxy_base: stub(response).await,
            key: "k".into(),
            model: "m".into(),
            input_tokens: 8,
            output_tokens: 8,
            stream: true,
        };
        LoadClient::new(1).chat(&req).await
    }

    #[tokio::test]
    async fn a_stream_cut_off_after_its_200_is_incomplete() {
        let out = stream_from(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n\
             2e\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\r\n",
        )
        .await;
        assert_eq!(out.status, 200);
        assert_eq!(out.incomplete, Some("body cut off"));
    }

    #[tokio::test]
    async fn an_error_event_in_the_stream_is_incomplete() {
        let out = stream_from(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n\
             data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
             data: {\"error\":{\"message\":\"upstream failed\"}}\n\n\
             data: [DONE]\n\n",
        )
        .await;
        assert_eq!(out.incomplete, Some("error in the answer"));
    }

    #[tokio::test]
    async fn a_finished_stream_without_usage_is_whole() {
        let out = stream_from(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n\
             data: {\"choices\":[{\"delta\":{\"content\":\"abcdefgh\"},\"finish_reason\":\"stop\"}]}\n\n\
             data: [DONE]\n\n",
        )
        .await;
        assert_eq!(out.incomplete, None);
        assert!(out.usage_estimated);
        assert_eq!(out.out_tokens, 2);
    }

    #[tokio::test]
    async fn an_embeddings_body_cut_short_is_incomplete() {
        let req = EmbedRequest {
            proxy_base: stub(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 400\r\n\r\n{\"data\":[",
            )
            .await,
            key: "k".into(),
            model: "m".into(),
            input_tokens: 8,
        };
        let out = LoadClient::new(1).embeddings(&req).await;
        assert_eq!(out.status, 200);
        assert_eq!(out.incomplete, Some("body cut off"));
    }

    #[test]
    fn embed_usage_parsed_from_response() {
        let body = r#"{"object":"list","data":[],"model":"obench-embed","usage":{"prompt_tokens":42,"total_tokens":42}}"#;
        let (tokens, estimated) = parse_embed_usage(body, 10);
        assert_eq!(tokens, 42);
        assert!(!estimated);
    }

    #[test]
    fn embed_usage_falls_back_to_input_tokens() {
        // No usage field → fall back to input_tokens estimate.
        let body = r#"{"object":"list","data":[]}"#;
        let (tokens, estimated) = parse_embed_usage(body, 17);
        assert_eq!(tokens, 17);
        assert!(estimated);
    }

    #[test]
    fn embed_usage_falls_back_when_zero() {
        // usage present but prompt_tokens is 0 → treat as missing.
        let body = r#"{"usage":{"prompt_tokens":0,"total_tokens":0}}"#;
        let (tokens, estimated) = parse_embed_usage(body, 5);
        assert_eq!(tokens, 5);
        assert!(estimated);
    }
}
