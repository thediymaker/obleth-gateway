//! What a `kubernetes`-source model's servers can still start, read from
//! each ready server's vLLM metrics on every discovery pass.
//!
//! Slots are the gateway's own count: replicas times the operator's
//! per-replica concurrency. A server can hold fewer: long prompts fill its KV
//! cache first, and vLLM then queues further requests itself, where they wait
//! on that one server while others are idle, and their time limit already
//! runs. Background work, which fills every free slot, is the work that ends
//! up there. So the gateway reads what each server is running and queueing,
//! and background work starts only in the room the servers really have (see
//! [`obleth_fairshare::FairShare::set_server_room`]). Interactive requests
//! are not held back by it.

use std::time::Duration;

use futures::stream::{self, StreamExt};
use obleth_fairshare::ServerLoad;

use super::kube::EndpointSlice;

/// How long one server may take to answer its metrics.
const READ_TIMEOUT: Duration = Duration::from_secs(3);
/// Servers read at once, across every model: with a few hundred servers and
/// none answering, a pass still ends within a few timeouts.
const READS_AT_ONCE: usize = 64;
/// A server whose KV cache is this full starts no new request in practice:
/// vLLM queues it until a running one ends.
const KV_FULL: f64 = 0.95;

/// One server's load, from its metrics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ServerReading {
    pub(crate) running: usize,
    pub(crate) waiting: usize,
    /// KV cache in use, 0 to 1; `None` when the server does not report it.
    pub(crate) kv_cache: Option<f64>,
}

impl ServerReading {
    /// The share of its KV cache one of this server's running requests
    /// takes on average; `None` when it runs nothing or reports no cache.
    fn kv_each(&self) -> Option<f64> {
        match self.kv_cache {
            Some(kv) if self.running > 0 && kv > 0.0 => Some(kv / self.running as f64),
            _ => None,
        }
    }

    /// Requests this server can still start, at `per_replica` at once: none
    /// while it queues or its KV cache is full, else its free sequences, and
    /// no more of them than its KV cache has room for when each takes what
    /// its running requests take on average. Sixteen requests of long
    /// prompts at 80% of the cache leave room for three more, whatever the
    /// sequences free. A server that runs nothing has no average of its own
    /// and takes `model_each`, the model's other servers' average: beside
    /// servers whose cache ten requests fill, an idle one has room for ten,
    /// not for every sequence.
    pub(crate) fn room(&self, per_replica: usize, model_each: Option<f64>) -> usize {
        if self.waiting > 0 {
            return 0;
        }
        let free = per_replica.saturating_sub(self.running);
        let Some(kv) = self.kv_cache else {
            return free;
        };
        if kv >= KV_FULL {
            return 0;
        }
        match self.kv_each().or(model_each) {
            // The quotient of two decimals often lands a hair under a whole
            // number: 0.05 / 0.05 must count as one.
            Some(each) => free.min(((KV_FULL - kv) / each + 1e-9) as usize),
            None => free,
        }
    }
}

/// The share of a server's KV cache one request of a model takes on average,
/// over every server that runs any: what an idle server's room is counted
/// at. `None` when no server runs a request and reports its cache.
fn model_kv_each(read: &[&ServerReading]) -> Option<f64> {
    let (kv, running) = read
        .iter()
        .filter(|r| r.kv_each().is_some())
        .fold((0.0, 0usize), |(kv, n), r| {
            (kv + r.kv_cache.unwrap_or(0.0), n + r.running)
        });
    (running > 0).then(|| kv / running as f64)
}

/// A server's load from its Prometheus text metrics: vLLM's
/// `vllm:num_requests_running` and `vllm:num_requests_waiting` summed over
/// its engines, and its fullest `vllm:kv_cache_usage_perc` (or the older
/// `vllm:gpu_cache_usage_perc`). `None` for a server that is not vLLM.
pub(crate) fn parse_reading(text: &str) -> Option<ServerReading> {
    let (mut running, mut waiting, mut kv_cache) = (None::<f64>, None::<f64>, None::<f64>);
    for line in text.lines() {
        if line.starts_with('#') {
            continue;
        }
        let Some((name, rest)) = line.split_once('{').or_else(|| line.split_once(' ')) else {
            continue;
        };
        let Some(value) = rest
            .rsplit_once(' ')
            .map_or(rest, |(_, v)| v)
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
        else {
            continue;
        };
        match name {
            "vllm:num_requests_running" => *running.get_or_insert(0.0) += value,
            "vllm:num_requests_waiting" => *waiting.get_or_insert(0.0) += value,
            "vllm:kv_cache_usage_perc" | "vllm:gpu_cache_usage_perc" => {
                kv_cache = Some(kv_cache.map_or(value, |kv| kv.max(value)));
            }
            _ => {}
        }
    }
    Some(ServerReading {
        running: running? as usize,
        waiting: waiting? as usize,
        kv_cache,
    })
}

/// The metrics address of every serving endpoint of a Service, from its
/// slices: each pod once, at the slice's port named `serve` or `http`, else
/// its only port.
pub(crate) fn metrics_urls(slices: &[EndpointSlice]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut urls = Vec::new();
    for slice in slices {
        let Some(port) = slice.metrics_port() else {
            continue;
        };
        for e in slice.endpoints.iter().filter(|e| e.is_serving()) {
            let Some(addr) = e.addresses.first() else {
                continue;
            };
            if !seen.insert(e.key().unwrap_or_else(|| addr.clone())) {
                continue;
            }
            let host = if addr.contains(':') {
                format!("[{addr}]")
            } else {
                addr.clone()
            };
            urls.push(format!("http://{host}:{port}/metrics"));
        }
    }
    urls
}

/// A model's room from its servers' readings, at `per_replica` requests a
/// server: what every server read can still start, and whether at least
/// half of them have a queue. A server that could not be read adds none.
/// `None` when no server could be read, which holds nothing back.
pub(crate) fn model_load(
    readings: &[Option<ServerReading>],
    per_replica: usize,
) -> Option<ServerLoad> {
    let read: Vec<&ServerReading> = readings.iter().flatten().collect();
    if read.is_empty() {
        return None;
    }
    // Queueing as a whole when at least half its servers are: a request
    // that ends then most likely gives its place to a server's own queue.
    // One busy server among many does not make the model so; that server
    // already adds no room.
    let queued = read.iter().filter(|r| r.waiting > 0).count();
    let each = model_kv_each(&read);
    Some(ServerLoad {
        room: read.iter().map(|r| r.room(per_replica, each)).sum(),
        queueing: queued * 2 >= read.len(),
    })
}

/// Read one server's metrics.
async fn read(http: &reqwest::Client, url: &str) -> Option<ServerReading> {
    let response = http
        .get(url)
        .timeout(READ_TIMEOUT)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    parse_reading(&response.text().await.ok()?)
}

/// Read every model's servers, `(model, per_replica, metrics urls)`, a few at
/// a time, and work out each model's room. A model none of whose servers
/// answered is left out.
pub(crate) async fn read_models(
    http: &reqwest::Client,
    models: Vec<(String, usize, Vec<String>)>,
) -> std::collections::HashMap<String, ServerLoad> {
    let jobs: Vec<(usize, String)> = models
        .iter()
        .enumerate()
        .flat_map(|(i, (_, _, urls))| urls.iter().map(move |u| (i, u.clone())))
        .collect();
    let results: Vec<(usize, Option<ServerReading>)> = stream::iter(jobs)
        .map(|(i, url)| async move { (i, read(http, &url).await) })
        .buffer_unordered(READS_AT_ONCE)
        .collect()
        .await;
    let mut per_model: Vec<Vec<Option<ServerReading>>> = vec![Vec::new(); models.len()];
    for (i, reading) in results {
        per_model[i].push(reading);
    }
    models
        .into_iter()
        .zip(per_model)
        .filter_map(|((name, per_replica, _), readings)| {
            model_load(&readings, per_replica).map(|load| (name, load))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics(running: f64, waiting: f64, kv: f64) -> String {
        format!(
            "# HELP vllm:num_requests_running Number of requests in model execution batches.\n\
             # TYPE vllm:num_requests_running gauge\n\
             vllm:num_requests_running{{engine=\"0\",model_name=\"m\"}} {running}\n\
             vllm:num_requests_waiting{{engine=\"0\",model_name=\"m\"}} {waiting}\n\
             vllm:num_requests_waiting_by_reason{{engine=\"0\",model_name=\"m\",reason=\"capacity\"}} 99.0\n\
             vllm:kv_cache_usage_perc{{engine=\"0\",model_name=\"m\"}} {kv}\n\
             vllm:prompt_tokens_total{{engine=\"0\",model_name=\"m\"}} 1.5e+07\n"
        )
    }

    fn reading(running: usize, waiting: usize, kv: f64) -> ServerReading {
        ServerReading {
            running,
            waiting,
            kv_cache: Some(kv),
        }
    }

    #[test]
    fn a_vllm_servers_metrics_are_read() {
        assert_eq!(
            parse_reading(&metrics(5.0, 2.0, 0.652)),
            Some(reading(5, 2, 0.652))
        );
        // Engines are summed, and the fullest cache counts.
        let two = format!("{}{}", metrics(3.0, 0.0, 0.2), metrics(4.0, 1.0, 0.7));
        assert_eq!(parse_reading(&two), Some(reading(7, 1, 0.7)));
        // The older cache gauge, and a server that reports none.
        let old = "vllm:num_requests_running 1\nvllm:num_requests_waiting 0\n\
                   vllm:gpu_cache_usage_perc 0.5\n";
        assert_eq!(parse_reading(old), Some(reading(1, 0, 0.5)));
        let bare = "vllm:num_requests_running 1\nvllm:num_requests_waiting 0\n";
        assert_eq!(parse_reading(bare).unwrap().kv_cache, None);
        // Not vLLM: no reading.
        assert_eq!(parse_reading("http_requests_total 4\n"), None);
        assert_eq!(parse_reading(""), None);
    }

    #[test]
    fn a_servers_room_is_its_free_sequences_within_its_kv_cache() {
        // Short requests: the sequences decide.
        assert_eq!(reading(20, 0, 0.05).room(32, None), 12);
        assert_eq!(reading(0, 0, 0.0).room(32, None), 32);
        assert_eq!(reading(40, 0, 0.1).room(32, None), 0);
        // Long prompts: 18 requests fill 90% of the cache, so one more fits,
        // not the 14 sequences free.
        assert_eq!(reading(18, 0, 0.9).room(32, None), 1);
        assert_eq!(reading(16, 0, 0.8).room(32, None), 3);
        // A full cache or a queue: none.
        assert_eq!(reading(10, 0, 0.97).room(32, None), 0);
        assert_eq!(reading(10, 1, 0.2).room(32, None), 0);
        // No cache gauge: the sequences decide.
        let bare = ServerReading {
            running: 10,
            waiting: 0,
            kv_cache: None,
        };
        assert_eq!(bare.room(32, None), 22);
    }

    #[test]
    fn an_idle_servers_room_is_counted_at_the_models_request_size() {
        // The model's requests take a tenth of a cache each: an idle server
        // has room for nine within 95%, not for its 32 sequences.
        assert_eq!(reading(0, 0, 0.0).room(32, Some(0.1)), 9);
        // A server that runs requests keeps its own average.
        assert_eq!(reading(16, 0, 0.8).room(32, Some(0.1)), 3);
        // Short requests: the sequences decide.
        assert_eq!(reading(0, 0, 0.0).room(32, Some(0.001)), 32);
        // Two full servers queueing, eight to ten long requests each, and
        // four that have just started: 8 each, not 32.
        let burst = [
            Some(reading(8, 20, 0.97)),
            Some(reading(10, 17, 0.98)),
            Some(reading(0, 0, 0.0)),
            Some(reading(0, 0, 0.0)),
            Some(reading(0, 0, 0.0)),
            Some(reading(0, 0, 0.0)),
        ];
        assert_eq!(
            model_load(&burst, 32),
            Some(ServerLoad {
                room: 32,
                queueing: false
            })
        );
    }

    #[test]
    fn a_models_room_adds_up_the_servers_that_answered() {
        let readings = [Some(reading(20, 0, 0.05)), Some(reading(22, 9, 0.98)), None];
        assert_eq!(
            model_load(&readings, 32),
            Some(ServerLoad {
                room: 12,
                queueing: true
            })
        );
        // One server queueing among three: the model is not.
        let mostly_free = [
            Some(reading(20, 0, 0.05)),
            Some(reading(4, 0, 0.05)),
            Some(reading(22, 9, 0.98)),
        ];
        assert_eq!(
            model_load(&mostly_free, 32),
            Some(ServerLoad {
                room: 40,
                queueing: false
            })
        );
        assert_eq!(
            model_load(&[Some(reading(0, 0, 0.0))], 32),
            Some(ServerLoad {
                room: 32,
                queueing: false
            })
        );
        // No server answered: no reading, nothing held back.
        assert_eq!(model_load(&[None, None], 32), None);
        assert_eq!(model_load(&[], 32), None);
    }

    fn slices(json: serde_json::Value) -> Vec<EndpointSlice> {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn metrics_urls_name_each_serving_pod_once() {
        let s = slices(serde_json::json!([
            {
                "ports": [{"name": "metrics", "port": 9090}, {"name": "serve", "port": 8000}],
                "endpoints": [
                    {"addresses": ["10.0.0.1"], "targetRef": {"uid": "a"}},
                    {"addresses": ["10.0.0.2"], "conditions": {"ready": false}, "targetRef": {"uid": "b"}},
                    {"addresses": ["10.0.0.3"], "conditions": {"terminating": true}, "targetRef": {"uid": "c"}},
                ],
            },
            {
                // The same pod in a second slice, and an IPv6 one.
                "ports": [{"port": 8000}],
                "endpoints": [
                    {"addresses": ["10.0.0.1"], "targetRef": {"uid": "a"}},
                    {"addresses": ["fd00::4"], "targetRef": {"uid": "d"}},
                ],
            },
            // Two ports and neither named serve or http: not guessed.
            {
                "ports": [{"name": "a", "port": 1}, {"name": "b", "port": 2}],
                "endpoints": [{"addresses": ["10.0.0.9"], "targetRef": {"uid": "e"}}],
            },
            {"ports": null, "endpoints": null},
        ]));
        assert_eq!(
            metrics_urls(&s),
            vec![
                "http://10.0.0.1:8000/metrics".to_string(),
                "http://[fd00::4]:8000/metrics".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn models_are_read_from_their_servers() {
        use axum::routing::get;
        let app = axum::Router::new()
            .route("/idle/metrics", get(|| async { metrics(4.0, 0.0, 0.1) }))
            .route("/full/metrics", get(|| async { metrics(21.0, 12.0, 0.99) }))
            .route("/other/metrics", get(|| async { "up 1\n" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let url = |path: &str| format!("http://{addr}/{path}/metrics");

        let rooms = read_models(
            &reqwest::Client::new(),
            vec![
                (
                    "busy".into(),
                    32,
                    vec![url("idle"), url("full"), url("gone")],
                ),
                ("not-vllm".into(), 8, vec![url("other")]),
                ("no-servers".into(), 8, vec![]),
            ],
        )
        .await;
        assert_eq!(
            rooms,
            std::collections::HashMap::from([(
                "busy".to_string(),
                ServerLoad {
                    room: 28,
                    queueing: true
                }
            )])
        );
    }
}
