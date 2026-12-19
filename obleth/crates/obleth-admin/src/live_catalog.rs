//! The models and endpoints `/fairshare/live` reads to work out capacity and
//! which pools have servers. The dashboard polls that route every 2 s from
//! every open tab; reading (and decrypting) both tables each time was most of
//! its cost. One copy is kept for [`LIVE_CATALOG_TTL`], refreshed by the first
//! request after it ages out while concurrent requests wait for that read.
//! The accelerators each model holds, read from Prometheus, are kept the
//! same way for [`ACCELERATORS_TTL`].

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use obleth_config::{ModelEndpoint, ModelRoute};
use obleth_store::Store;

/// How stale the live view's model list may be. A model enabled, disabled
/// or renamed on another replica shows there within this long; on the
/// replica that made the change, at once (see [`LiveCatalog::invalidate`]).
pub const LIVE_CATALOG_TTL: Duration = Duration::from_secs(15);

/// How stale the accelerators per model may be. A failed read is kept this
/// long too, so a Prometheus that is down costs one wait per period.
pub const ACCELERATORS_TTL: Duration = Duration::from_secs(30);

/// Accelerators per series of the accelerators query, or `None` when the
/// query is not set or its read failed.
pub type Accelerators = Option<Arc<BTreeMap<String, f64>>>;

#[derive(Debug)]
pub struct LiveCatalogSnapshot {
    pub models: Vec<ModelRoute>,
    pub endpoints: Vec<ModelEndpoint>,
}

#[derive(Debug, Default)]
pub struct LiveCatalog {
    cached: tokio::sync::Mutex<Option<(Instant, Arc<LiveCatalogSnapshot>)>>,
    accelerators: tokio::sync::Mutex<Option<(Instant, Accelerators)>>,
}

impl LiveCatalog {
    /// The cached copy while it is younger than the TTL, else a fresh read.
    /// A failed read is returned and nothing is cached.
    pub async fn get(
        &self,
        store: &Store,
    ) -> Result<Arc<LiveCatalogSnapshot>, obleth_store::StoreError> {
        let mut cached = self.cached.lock().await;
        if let Some((at, snap)) = cached.as_ref() {
            if at.elapsed() < LIVE_CATALOG_TTL {
                return Ok(snap.clone());
            }
        }
        let (models, endpoints) =
            tokio::try_join!(store.list_models(), store.all_model_endpoints())?;
        let snap = Arc::new(LiveCatalogSnapshot { models, endpoints });
        *cached = Some((Instant::now(), snap.clone()));
        Ok(snap)
    }

    /// The energy settings' `model_accelerators_query`, read as accelerators
    /// per value of the model label: the cached result while it is younger
    /// than [`ACCELERATORS_TTL`], else a fresh read.
    pub async fn accelerators(&self, store: &Store) -> Accelerators {
        let mut cached = self.accelerators.lock().await;
        if let Some((at, series)) = cached.as_ref() {
            if at.elapsed() < ACCELERATORS_TTL {
                return series.clone();
            }
        }
        let series = read_accelerators(store).await;
        *cached = Some((Instant::now(), series.clone()));
        series
    }

    /// Drop the cached copies so the next read sees a write this replica just
    /// made.
    pub async fn invalidate(&self) {
        *self.cached.lock().await = None;
        *self.accelerators.lock().await = None;
    }
}

async fn read_accelerators(store: &Store) -> Accelerators {
    let settings = match store.get_energy_settings().await {
        Ok(settings) => settings.unwrap_or_default(),
        Err(e) => {
            tracing::warn!(error = %e, "energy settings read failed; no accelerators per model");
            return None;
        }
    };
    let (base, query) = (
        settings.prometheus_url.trim(),
        settings.model_accelerators_query.trim(),
    );
    if base.is_empty() || query.is_empty() {
        return None;
    }
    let http = match crate::ssrf::upstream_client_builder().build() {
        Ok(http) => http,
        Err(e) => {
            tracing::warn!(error = %e, "could not build the accelerators query client");
            return None;
        }
    };
    match crate::energy_probe::instant_vector(&http, base, query, settings.model_label()).await {
        Ok(series) => Some(Arc::new(series)),
        Err(e) => {
            tracing::warn!(error = %e, "accelerators query failed");
            None
        }
    }
}
