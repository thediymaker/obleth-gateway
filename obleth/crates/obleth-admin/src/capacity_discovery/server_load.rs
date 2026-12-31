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
//!
//! It never holds back more than the gateway did without it: a server whose
//! metrics cannot be read (a network policy, a timeout, not vLLM) counts as
//! having every sequence free, and a model none of whose servers answer is
//! not limited at all. Servers that cannot be read are reported (see
//! [`ModelServers`]), so a reading that quietly does nothing is seen.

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

/// Why a server port could not be chosen: shown as the reason its servers
/// were not read.
pub(crate) const NO_METRICS_PORT: &str =
    "no port to read: the Service has none, or several and none named serve or http";

/// The metrics address of every serving endpoint of a Service, from its
/// slices: each pod once, at the slice's port named `serve` or `http`, else
/// its only port. Also the serving pods whose port could not be chosen.
pub(crate) fn metrics_urls(slices: &[EndpointSlice]) -> (Vec<String>, usize) {
    let mut seen = std::collections::HashSet::new();
    let mut urls = Vec::new();
    let mut no_port = 0;
    for slice in slices {
        let port = slice.metrics_port();
        for e in slice.endpoints.iter().filter(|e| e.is_serving()) {
            let Some(addr) = e.addresses.first() else {
                continue;
            };
            if !seen.insert(e.key().unwrap_or_else(|| addr.clone())) {
                continue;
            }
            let Some(port) = port else {
                no_port += 1;
                continue;
            };
            let host = if addr.contains(':') {
                format!("[{addr}]")
            } else {
                addr.clone()
            };
            urls.push(format!("http://{host}:{port}/metrics"));
        }
    }
    (urls, no_port)
}

/// A model's room from its servers' readings, at `per_replica` requests a
/// server: what every server read can still start, and whether at least
/// half of them have a queue. A server that could not be read counts as
/// having all `per_replica` free, as it would without server load, and
/// takes no part in whether the model is queueing. `None` when no server
/// could be read, which holds nothing back.
pub(crate) fn model_load(
    readings: &[Option<ServerReading>],
    per_replica: usize,
) -> Option<ServerLoad> {
    let read: Vec<&ServerReading> = readings.iter().flatten().collect();
    if read.is_empty() {
        return None;
    }
    let unread = readings.len() - read.len();
    // Queueing as a whole when at least half its servers are: a request
    // that ends then most likely gives its place to a server's own queue.
    // One busy server among many does not make the model so; that server
    // already adds no room.
    let queued = read.iter().filter(|r| r.waiting > 0).count();
    let each = model_kv_each(&read);
    Some(ServerLoad {
        room: read
            .iter()
            .map(|r| r.room(per_replica, each))
            .sum::<usize>()
            + unread * per_replica,
        queueing: queued * 2 >= read.len(),
    })
}

/// Why one server's metrics could not be read.
#[derive(Debug, Clone, PartialEq)]
enum NotRead {
    /// It took no connection.
    Refused,
    /// It answered, and has no vLLM metrics to give.
    NotVllm(String),
    Failed(String),
}

impl std::fmt::Display for NotRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotRead::Refused => f.write_str("could not connect"),
            NotRead::NotVllm(why) | NotRead::Failed(why) => f.write_str(why),
        }
    }
}

/// Read one server's metrics, or say why they could not be read.
async fn read(http: &reqwest::Client, url: &str) -> Result<ServerReading, NotRead> {
    let response = http
        .get(url)
        .timeout(READ_TIMEOUT)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                NotRead::Failed(format!("no answer within {}s", READ_TIMEOUT.as_secs()))
            } else if e.is_connect() {
                NotRead::Refused
            } else {
                NotRead::Failed("the request failed".to_string())
            }
        })?;
    let status = response.status();
    if !status.is_success() {
        let why = format!("answered HTTP {}", status.as_u16());
        return Err(match status {
            reqwest::StatusCode::NOT_FOUND => NotRead::NotVllm(why),
            _ => NotRead::Failed(why),
        });
    }
    let text = response
        .text()
        .await
        .map_err(|_| NotRead::Failed("the answer was cut off".to_string()))?;
    parse_reading(&text)
        .ok_or_else(|| NotRead::NotVllm("no vLLM metrics in its answer".to_string()))
}

/// How a model's servers that could not be read are reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unread {
    /// Some were read and some were not.
    Some,
    /// None was read.
    All,
    /// None was read, and one that answered has no vLLM metrics: a server of
    /// another kind, which nothing is wrong with.
    NotVllm,
}

/// What reading one model's servers gave.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ModelServers {
    /// What the servers can still start; `None` when none could be read,
    /// which holds nothing back (see [`model_load`]).
    pub(crate) load: Option<ServerLoad>,
    /// Servers whose metrics were read.
    pub(crate) read: usize,
    /// Serving servers whose metrics could not be read.
    pub(crate) unread: usize,
    /// Of those, the ones that took no connection.
    pub(crate) refused: usize,
    /// Of those, the ones that answered without vLLM metrics.
    pub(crate) not_vllm: usize,
    /// Why, for the first of them: the same for all of them in practice.
    pub(crate) reason: Option<String>,
}

impl ModelServers {
    /// How to report the servers that were not read; `None` when all were.
    pub(crate) fn report(&self) -> Option<Unread> {
        match (self.read, self.unread) {
            (_, 0) => None,
            (0, _) if self.not_vllm > 0 => Some(Unread::NotVllm),
            (0, _) => Some(Unread::All),
            _ => Some(Unread::Some),
        }
    }
}

/// One model to read: its name, requests a server takes, its servers'
/// metrics addresses, and serving servers with no address to read.
pub(crate) struct ModelToRead {
    pub(crate) model: String,
    pub(crate) per_replica: usize,
    pub(crate) urls: Vec<String>,
    pub(crate) no_port: usize,
}

/// Read every model's servers, a few at a time, and work out each model's
/// room. Every model is in the answer, with what could and could not be read.
pub(crate) async fn read_models(
    http: &reqwest::Client,
    models: Vec<ModelToRead>,
) -> std::collections::HashMap<String, ModelServers> {
    let jobs: Vec<(usize, String)> = models
        .iter()
        .enumerate()
        .flat_map(|(i, m)| m.urls.iter().map(move |u| (i, u.clone())))
        .collect();
    let results: Vec<(usize, String, Result<ServerReading, NotRead>)> = stream::iter(jobs)
        .map(|(i, url)| async move {
            let reading = read(http, &url).await;
            (i, url, reading)
        })
        .buffer_unordered(READS_AT_ONCE)
        .collect()
        .await;
    let mut per_model: Vec<Vec<(String, Result<ServerReading, NotRead>)>> =
        vec![Vec::new(); models.len()];
    for (i, url, reading) in results {
        per_model[i].push((url, reading));
    }
    models
        .into_iter()
        .zip(per_model)
        .map(|(m, mut results)| {
            // In address order, so the reason given is the same pass to pass.
            results.sort_by(|a, b| a.0.cmp(&b.0));
            let mut readings: Vec<Option<ServerReading>> = Vec::new();
            let mut reason = None;
            let (mut refused, mut not_vllm) = (0, 0);
            for (url, r) in results {
                match r {
                    Ok(reading) => readings.push(Some(reading)),
                    Err(why) => {
                        match why {
                            NotRead::Refused => refused += 1,
                            NotRead::NotVllm(_) => not_vllm += 1,
                            NotRead::Failed(_) => {}
                        }
                        let host = url
                            .strip_prefix("http://")
                            .and_then(|u| u.strip_suffix("/metrics"))
                            .unwrap_or(&url)
                            .to_string();
                        reason.get_or_insert(format!("{host}: {why}"));
                        readings.push(None);
                    }
                }
            }
            if m.no_port > 0 {
                reason.get_or_insert(NO_METRICS_PORT.to_string());
                readings.extend(std::iter::repeat_n(None, m.no_port));
            }
            let read = readings.iter().flatten().count();
            let servers = ModelServers {
                load: model_load(&readings, m.per_replica),
                read,
                unread: readings.len() - read,
                refused,
                not_vllm,
                reason,
            };
            (m.model, servers)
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
        // The third server could not be read: it counts as all 32 free, as
        // without server load, and is not counted as queueing.
        let readings = [Some(reading(20, 0, 0.05)), Some(reading(22, 9, 0.98)), None];
        assert_eq!(
            model_load(&readings, 32),
            Some(ServerLoad {
                room: 44,
                queueing: true
            })
        );
        // One server read out of ten, and that one full: the other nine are
        // not held back.
        let mut one_of_ten = vec![None; 9];
        one_of_ten.push(Some(reading(32, 4, 0.99)));
        assert_eq!(
            model_load(&one_of_ten, 32),
            Some(ServerLoad {
                room: 9 * 32,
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
            (
                vec![
                    "http://10.0.0.1:8000/metrics".to_string(),
                    "http://[fd00::4]:8000/metrics".to_string(),
                ],
                1
            )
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

        let to_read = |model: &str, per_replica, urls: Vec<String>, no_port| ModelToRead {
            model: model.into(),
            per_replica,
            urls,
            no_port,
        };
        // A port nothing listens on: refused at once.
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        let rooms = read_models(
            &reqwest::Client::new(),
            vec![
                to_read("busy", 32, vec![url("idle"), url("full")], 0),
                to_read(
                    "one-down",
                    32,
                    vec![url("idle"), format!("http://{closed}/metrics")],
                    0,
                ),
                to_read("not-vllm", 8, vec![url("other")], 0),
                to_read("missing", 8, vec![url("gone")], 0),
                to_read("no-port", 8, vec![], 3),
                to_read("no-servers", 8, vec![], 0),
            ],
        )
        .await;
        let get = |m: &str| rooms[m].clone();
        assert_eq!(
            get("busy"),
            ModelServers {
                load: Some(ServerLoad {
                    room: 28,
                    queueing: true
                }),
                read: 2,
                unread: 0,
                refused: 0,
                not_vllm: 0,
                reason: None,
            }
        );
        // The server that refuses counts as all 32 free.
        let one_down = get("one-down");
        assert_eq!(
            one_down.load,
            Some(ServerLoad {
                room: 28 + 32,
                queueing: false
            })
        );
        assert_eq!((one_down.read, one_down.unread), (1, 1));
        assert_eq!((one_down.refused, one_down.not_vllm), (1, 0));
        assert_eq!(one_down.report(), Some(Unread::Some));
        assert_eq!(
            one_down.reason,
            Some(format!("{closed}: could not connect"))
        );
        assert_eq!(get("busy").report(), None);
        assert_eq!(get("not-vllm").report(), Some(Unread::NotVllm));
        assert_eq!(get("missing").report(), Some(Unread::NotVllm));
        assert_eq!(get("no-port").report(), Some(Unread::All));
        assert_eq!(get("no-servers").report(), None);
        // None read: nothing held back, and why is said.
        let not_vllm = get("not-vllm");
        assert_eq!(
            (not_vllm.load, not_vllm.read, not_vllm.unread),
            (None, 0, 1)
        );
        assert!(not_vllm
            .reason
            .unwrap()
            .ends_with(": no vLLM metrics in its answer"));
        assert!(get("missing")
            .reason
            .unwrap()
            .ends_with(": answered HTTP 404"));
        assert_eq!(
            get("no-port"),
            ModelServers {
                load: None,
                read: 0,
                unread: 3,
                refused: 0,
                not_vllm: 0,
                reason: Some(NO_METRICS_PORT.to_string()),
            }
        );
        assert_eq!(
            get("no-servers"),
            ModelServers {
                load: None,
                read: 0,
                unread: 0,
                refused: 0,
                not_vllm: 0,
                reason: None,
            }
        );
    }
}
