//! Who owns a client network, and which addresses are Tor exits, for the
//! key-watch feeds (`key-sources`, `key-rejections`).
//!
//! Both lookups are local: the gateway downloads (or reads) a MaxMind-format
//! ASN database and the Tor exit list on a timer and answers from memory, so
//! no client address ever leaves the cluster. Either source may be unset,
//! and a failed refresh keeps the last good copy.

use std::collections::HashSet;
use std::io::Read;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use chrono::{Datelike, Utc};
use ipnet::IpNet;
use obleth_config::NetworkOwnerSettings;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Largest database or list accepted, after decompression.
const MAX_SOURCE_BYTES: usize = 512 * 1024 * 1024;
/// How long one download may take.
const FETCH_TIMEOUT: Duration = Duration::from_secs(300);
/// How soon a failed load is tried again.
const RETRY_AFTER: Duration = Duration::from_secs(15 * 60);

/// The organization a network belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkOwner {
    pub as_number: Option<u32>,
    pub as_name: Option<String>,
}

/// One lookup's state, for the network settings page.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct SourceStatus {
    /// Whether a source is configured.
    pub configured: bool,
    /// When the copy in use was loaded, unix epoch millis; `null` before the
    /// first good load.
    pub loaded_ms: Option<i64>,
    /// Entries in the copy in use: networks for the owner database, addresses
    /// for the Tor list.
    pub entries: u64,
    /// The last load's error, cleared by the next good one.
    pub error: Option<String>,
}

/// Both lookups' state.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct NetworkOwnersStatus {
    pub owner_db: SourceStatus,
    pub tor_exit_list: SourceStatus,
}

#[derive(Default)]
struct Snapshot {
    owners: Option<Arc<maxminddb::Reader<Vec<u8>>>>,
    tor_exits: Arc<HashSet<IpAddr>>,
    status: NetworkOwnersStatus,
}

/// The loaded lookups, shared by every request; cheap to clone.
#[derive(Clone)]
pub struct NetworkOwners {
    settings: NetworkOwnerSettings,
    snapshot: Arc<ArcSwap<Snapshot>>,
}

/// One database record: GeoLite2 and DB-IP spell it
/// `autonomous_system_number` / `autonomous_system_organization`, ipinfo Lite
/// `asn` ("AS31898") / `as_name`.
#[derive(Deserialize)]
struct AsnRecord<'a> {
    autonomous_system_number: Option<u32>,
    autonomous_system_organization: Option<&'a str>,
    asn: Option<&'a str>,
    as_name: Option<&'a str>,
}

impl NetworkOwners {
    pub fn new(settings: NetworkOwnerSettings) -> Self {
        let mut snapshot = Snapshot::default();
        snapshot.status.owner_db.configured = settings.owner_db.is_some();
        snapshot.status.tor_exit_list.configured = settings.tor_exit_list.is_some();
        NetworkOwners {
            settings,
            snapshot: Arc::new(ArcSwap::from_pointee(snapshot)),
        }
    }

    /// Off: no sources, every lookup answers nothing. For tests and a
    /// standalone admin process.
    pub fn disabled() -> Self {
        Self::new(NetworkOwnerSettings::default())
    }

    pub fn status(&self) -> NetworkOwnersStatus {
        self.snapshot.load().status.clone()
    }

    /// The owner of an address, when the database knows it.
    pub fn owner_of(&self, addr: IpAddr) -> Option<NetworkOwner> {
        let snapshot = self.snapshot.load();
        let reader = snapshot.owners.as_ref()?;
        let record: AsnRecord = reader.lookup(addr).ok()?.decode().ok()??;
        let as_number = record.autonomous_system_number.or_else(|| {
            record
                .asn
                .and_then(|a| a.trim_start_matches(['A', 'S', 'a', 's']).parse().ok())
        });
        let as_name = record
            .autonomous_system_organization
            .or(record.as_name)
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_string);
        (as_number.is_some() || as_name.is_some()).then_some(NetworkOwner { as_number, as_name })
    }

    /// The owner of a network given as CIDR text or a bare address, read at
    /// its first address.
    pub fn owner_of_text(&self, network: &str) -> Option<NetworkOwner> {
        self.owner_of(first_address(network)?)
    }

    pub fn is_tor_exit(&self, addr: IpAddr) -> bool {
        self.snapshot.load().tor_exits.contains(&addr)
    }

    /// How many of `addresses` (text) are Tor exits.
    pub fn tor_exit_count<'a>(&self, addresses: impl IntoIterator<Item = &'a str>) -> u64 {
        let snapshot = self.snapshot.load();
        if snapshot.tor_exits.is_empty() {
            return 0;
        }
        addresses
            .into_iter()
            .filter_map(|a| a.parse::<IpAddr>().ok())
            .filter(|a| snapshot.tor_exits.contains(a))
            .count() as u64
    }

    /// Load each configured source now, then keep refreshing it on its timer.
    pub fn spawn(&self) {
        if let Some(source) = self.settings.owner_db.clone() {
            let this = self.clone();
            let every = self.settings.owner_db_refresh;
            tokio::spawn(async move {
                let http = http_client();
                loop {
                    let wait = match load_owner_db(&http, &source).await {
                        Ok(reader) => {
                            this.store_owners(reader);
                            every
                        }
                        Err(error) => {
                            tracing::warn!(%error, "network-owner database load failed");
                            this.store_error(Which::Owners, error);
                            RETRY_AFTER.min(every)
                        }
                    };
                    tokio::time::sleep(wait).await;
                }
            });
        }
        if let Some(source) = self.settings.tor_exit_list.clone() {
            let this = self.clone();
            let every = self.settings.tor_exit_refresh;
            tokio::spawn(async move {
                let http = http_client();
                loop {
                    let wait = match fetch(&http, &source).await.map(|b| parse_exit_list(&b)) {
                        Ok(exits) if !exits.is_empty() => {
                            this.store_tor(exits);
                            every
                        }
                        Ok(_) => {
                            this.store_error(Which::Tor, "the list holds no addresses".into());
                            RETRY_AFTER.min(every)
                        }
                        Err(error) => {
                            tracing::warn!(%error, "Tor exit list load failed");
                            this.store_error(Which::Tor, error);
                            RETRY_AFTER.min(every)
                        }
                    };
                    tokio::time::sleep(wait).await;
                }
            });
        }
    }

    fn store_owners(&self, reader: maxminddb::Reader<Vec<u8>>) {
        let entries = u64::from(reader.metadata().node_count);
        let reader = Arc::new(reader);
        self.snapshot.rcu(|old| {
            let mut status = old.status.clone();
            status.owner_db = loaded(entries);
            Snapshot {
                owners: Some(reader.clone()),
                tor_exits: old.tor_exits.clone(),
                status,
            }
        });
    }

    fn store_tor(&self, exits: HashSet<IpAddr>) {
        let exits = Arc::new(exits);
        self.snapshot.rcu(|old| {
            let mut status = old.status.clone();
            status.tor_exit_list = loaded(exits.len() as u64);
            Snapshot {
                owners: old.owners.clone(),
                tor_exits: exits.clone(),
                status,
            }
        });
    }

    fn store_error(&self, which: Which, error: String) {
        self.snapshot.rcu(|old| {
            let mut status = old.status.clone();
            match which {
                Which::Owners => status.owner_db.error = Some(error.clone()),
                Which::Tor => status.tor_exit_list.error = Some(error.clone()),
            }
            Snapshot {
                owners: old.owners.clone(),
                tor_exits: old.tor_exits.clone(),
                status,
            }
        });
    }
}

enum Which {
    Owners,
    Tor,
}

fn loaded(entries: u64) -> SourceStatus {
    SourceStatus {
        configured: true,
        loaded_ms: Some(Utc::now().timestamp_millis()),
        entries,
        error: None,
    }
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(FETCH_TIMEOUT)
        .user_agent(concat!("obleth/", env!("CARGO_PKG_VERSION")))
        .build()
        .unwrap_or_default()
}

/// The first address of a CIDR range, or the address itself.
pub fn first_address(network: &str) -> Option<IpAddr> {
    network
        .parse::<IpNet>()
        .map(|n| n.network())
        .or_else(|_| network.parse::<IpAddr>())
        .ok()
}

async fn load_owner_db(
    http: &reqwest::Client,
    source: &str,
) -> Result<maxminddb::Reader<Vec<u8>>, String> {
    let bytes = fetch(http, source).await?;
    maxminddb::Reader::from_source(bytes).map_err(|e| format!("not a MaxMind database: {e}"))
}

/// The source's bytes, gunzipped when they are gzip. A URL with `{year}` or
/// `{month}` tries this month, then last month.
async fn fetch(http: &reqwest::Client, source: &str) -> Result<Vec<u8>, String> {
    let raw = if source.starts_with("http://") || source.starts_with("https://") {
        let mut last_error = String::new();
        let mut body = None;
        for url in dated_urls(source, Utc::now().date_naive()) {
            match download(http, &url).await {
                Ok(bytes) => {
                    body = Some(bytes);
                    break;
                }
                Err(e) => last_error = e,
            }
        }
        body.ok_or(last_error)?
    } else {
        tokio::fs::read(source)
            .await
            .map_err(|e| format!("can't read {source}: {e}"))?
    };
    gunzip_if_needed(raw)
}

async fn download(http: &reqwest::Client, url: &str) -> Result<Vec<u8>, String> {
    let response = http
        .get(url)
        .send()
        .await
        .map_err(|e| format!("{url}: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("{url}: HTTP {}", response.status().as_u16()));
    }
    let bytes = response.bytes().await.map_err(|e| format!("{url}: {e}"))?;
    if bytes.len() > MAX_SOURCE_BYTES {
        return Err(format!("{url}: larger than {MAX_SOURCE_BYTES} bytes"));
    }
    Ok(bytes.to_vec())
}

/// The URLs to try for `source`: with `{year}`/`{month}`, this month's then
/// last month's; otherwise `source` alone.
fn dated_urls(source: &str, today: chrono::NaiveDate) -> Vec<String> {
    if !source.contains("{year}") && !source.contains("{month}") {
        return vec![source.to_string()];
    }
    let last_month = today
        .with_day(1)
        .and_then(|d| d.pred_opt())
        .unwrap_or(today);
    [today, last_month]
        .iter()
        .map(|d| {
            source
                .replace("{year}", &format!("{:04}", d.year()))
                .replace("{month}", &format!("{:02}", d.month()))
        })
        .collect()
}

fn gunzip_if_needed(raw: Vec<u8>) -> Result<Vec<u8>, String> {
    if !raw.starts_with(&[0x1f, 0x8b]) {
        return Ok(raw);
    }
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(raw.as_slice())
        .take(MAX_SOURCE_BYTES as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| format!("not valid gzip: {e}"))?;
    if out.len() > MAX_SOURCE_BYTES {
        return Err(format!("larger than {MAX_SOURCE_BYTES} bytes unpacked"));
    }
    Ok(out)
}

/// Addresses from a Tor exit list: one per line (the bulk exit list), or the
/// `ExitAddress <ip> …` lines of the exit-addresses file. Other lines and `#`
/// comments are skipped.
fn parse_exit_list(bytes: &[u8]) -> HashSet<IpAddr> {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let first = words.next()?;
            let word = if first == "ExitAddress" {
                words.next()?
            } else {
                first
            };
            word.parse().ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_list_reads_both_formats() {
        let list = b"# comment\n185.220.100.254\n\n2001:db8::1\nExitNode ABC\nExitAddress 192.0.2.7 2026-12-05 10:00:00\nnot-an-address\n";
        let exits = parse_exit_list(list);
        assert_eq!(exits.len(), 3);
        assert!(exits.contains(&"185.220.100.254".parse().unwrap()));
        assert!(exits.contains(&"192.0.2.7".parse().unwrap()));
        assert!(exits.contains(&"2001:db8::1".parse().unwrap()));
    }

    #[test]
    fn dated_urls_try_this_month_then_last() {
        let jan = chrono::NaiveDate::from_ymd_opt(2027, 1, 3).unwrap();
        assert_eq!(
            dated_urls("https://x/asn-{year}-{month}.mmdb.gz", jan),
            vec![
                "https://x/asn-2027-01.mmdb.gz",
                "https://x/asn-2026-12.mmdb.gz"
            ]
        );
        assert_eq!(
            dated_urls("https://x/asn.mmdb", jan),
            vec!["https://x/asn.mmdb"]
        );
    }

    #[test]
    fn first_address_reads_cidr_and_plain() {
        assert_eq!(
            first_address("129.146.101.0/24"),
            "129.146.101.0".parse().ok()
        );
        assert_eq!(
            first_address("2a0c:b641:614::/48"),
            "2a0c:b641:614::".parse().ok()
        );
        assert_eq!(first_address("192.0.2.9"), "192.0.2.9".parse().ok());
        assert_eq!(first_address("nonsense"), None);
    }

    #[test]
    fn gzip_is_unpacked_and_plain_passes() {
        use std::io::Write;
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(b"10.0.0.1\n").unwrap();
        let gz = enc.finish().unwrap();
        assert_eq!(gunzip_if_needed(gz).unwrap(), b"10.0.0.1\n");
        assert_eq!(gunzip_if_needed(b"plain".to_vec()).unwrap(), b"plain");
    }

    #[test]
    fn disabled_answers_nothing() {
        let owners = NetworkOwners::disabled();
        let addr: IpAddr = "129.146.101.123".parse().unwrap();
        assert_eq!(owners.owner_of(addr), None);
        assert!(!owners.is_tor_exit(addr));
        assert_eq!(owners.tor_exit_count(["129.146.101.123"]), 0);
        let status = owners.status();
        assert!(!status.owner_db.configured && !status.tor_exit_list.configured);
    }

    #[test]
    fn tor_exits_are_counted_once_loaded() {
        let owners = NetworkOwners::disabled();
        owners.store_tor(parse_exit_list(b"185.220.100.254\n"));
        assert!(owners.is_tor_exit("185.220.100.254".parse().unwrap()));
        assert_eq!(
            owners.tor_exit_count(["185.220.100.254", "185.220.100.1", "junk"]),
            1
        );
        assert_eq!(owners.status().tor_exit_list.entries, 1);
    }
}
