//! Background work waiting at the gateway, per upstream model, for
//! autoscalers.
//!
//! Background work (batch items, and requests from keys with background
//! priority) waits in the gateway until its model has a free slot, so it
//! never shows in the engines' own metrics: an autoscaler that reads only
//! the engines does not scale a model for it. Every [`REFRESH`] each replica
//! counts, across the cluster,
//!
//! - batch items ready to run that no runner has claimed (Postgres), without
//!   those of a key whose requests this replica's runner is being refused for
//!   the key's own sake (a budget, a pause): more of the model would not run
//!   them, and
//! - background requests waiting for a slot on any replica (the fairshare
//!   views; this replica's alone outside shared mode),
//!
//! adds them up per upstream model (the name the engines serve, through the
//! routes' names, aliases, variants and families) and exports the result as
//! `obleth_background_backlog{upstream_model}` on the metrics listener.
//! Both parts are cluster-wide, so every replica reports the same numbers
//! (but for the refused keys above, which each finds out for itself) and a
//! scraper may read any one of them. A claimed item is counted by
//! fairshare while it waits for its slot and by the engine once it runs, so
//! no request is counted twice.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use obleth_config::routing::Candidate;
use obleth_config::serving::models_by_name;
use obleth_config::ModelFamily;

use crate::state::AppState;

/// How often the backlog is counted again.
const REFRESH: Duration = Duration::from_secs(5);

/// How long the last batch count stands in while Postgres does not answer.
/// After that the batch part counts as nothing, so a long outage cannot
/// keep a model scaled up for work that may be gone.
const BATCH_COUNT_MAX_AGE: Duration = Duration::from_secs(60);

/// The backlog per upstream model: `batch` items per batch model name plus
/// `waiting` background requests per route name. A batch that names a family
/// counts for the member its default level picks: each line's own level is
/// not known until it runs. A retired model that redirects counts for its
/// replacement. A name nothing answers to any more (a deleted model) is left
/// out: nothing could scale for it.
fn per_upstream(
    candidates: &[Candidate],
    families: &[Arc<ModelFamily>],
    now: DateTime<Utc>,
    batch: &[(String, i64)],
    waiting: &HashMap<String, usize>,
) -> HashMap<String, i64> {
    let names = models_by_name(
        candidates.iter().map(|c| c.model.as_ref()),
        families.iter().map(|f| f.as_ref()),
        now,
    );
    let mut out: HashMap<String, i64> = HashMap::new();
    let counts = batch
        .iter()
        .map(|(name, n)| (name.as_str(), *n))
        .chain(waiting.iter().map(|(name, n)| (name.as_str(), *n as i64)));
    for (name, n) in counts {
        if let Some(model) = names.get(name).and_then(|m| m.first()) {
            *out.entry(model.upstream_model.clone()).or_default() += n;
        }
    }
    out.retain(|_, n| *n > 0);
    out
}

/// The last batch count read from Postgres, kept for [`BATCH_COUNT_MAX_AGE`].
#[derive(Default)]
struct BatchCount {
    items: Vec<(String, i64)>,
    read_at: Option<Instant>,
}

impl BatchCount {
    /// The count to use now: `read` when it answered, otherwise the last
    /// one while it is recent enough, otherwise none.
    fn update(
        &mut self,
        read: Result<Vec<(String, i64)>, obleth_store::StoreError>,
        now: Instant,
    ) -> &[(String, i64)] {
        match read {
            Ok(items) => {
                self.items = items;
                self.read_at = Some(now);
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not count the batch backlog; keeping the last count for a minute");
                if self
                    .read_at
                    .is_none_or(|at| now.duration_since(at) > BATCH_COUNT_MAX_AGE)
                {
                    self.items.clear();
                }
            }
        }
        &self.items
    }
}

/// Count the backlog every [`REFRESH`] and export it.
pub(crate) fn spawn(state: AppState) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(REFRESH);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut batch = BatchCount::default();
        loop {
            tick.tick().await;
            let items = match &state.batches {
                Some(b) => {
                    let read = b.ready_items_by_model().await;
                    batch.update(read, Instant::now())
                }
                None => &[],
            };
            let Some(waiting) = state.fairshare.background_waiting().await else {
                continue;
            };
            let candidates = state.model_registry.load();
            let backlog = per_upstream(
                &candidates,
                &state.families.all(),
                Utc::now(),
                items,
                &waiting,
            );
            state.metrics.set_background_backlog(&backlog);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use obleth_config::{FamilyMembers, ModelStatus, ModelVariant, ReasoningLevel};

    fn candidate(name: &str, upstream: &str, aliases: &[&str], variants: &[&str]) -> Candidate {
        let mut model = crate::boons::test_support::test_route();
        model.model_name = name.into();
        model.upstream_model = upstream.into();
        model.aliases = aliases.iter().map(|a| a.to_string()).collect();
        model.variants = variants
            .iter()
            .map(|v| ModelVariant {
                name: v.to_string(),
                ..Default::default()
            })
            .collect();
        Candidate {
            model: Arc::new(model),
            healthy: true,
            levels: Vec::new(),
        }
    }

    #[test]
    fn counts_by_upstream_through_every_name() {
        let candidates = vec![
            candidate("glm-5-3", "glm-5-3-mxfp4", &["glm"], &["glm-5-3-spec"]),
            candidate("qwen38-27b", "qwen38-27b", &[], &[]),
        ];
        let batch = vec![
            ("glm-5-3".to_string(), 10),
            ("glm".to_string(), 5),
            ("glm-5-3-spec".to_string(), 2),
            ("deleted-model".to_string(), 99),
        ];
        let waiting = HashMap::from([("glm-5-3".to_string(), 3), ("qwen38-27b".to_string(), 4)]);
        let backlog = per_upstream(&candidates, &[], Utc::now(), &batch, &waiting);
        assert_eq!(
            backlog,
            HashMap::from([
                ("glm-5-3-mxfp4".to_string(), 20),
                ("qwen38-27b".to_string(), 4),
            ])
        );
    }

    #[test]
    fn two_routes_on_one_upstream_add_up() {
        let candidates = vec![
            candidate("a", "engine", &[], &[]),
            candidate("b", "engine", &[], &[]),
        ];
        let batch = vec![("a".to_string(), 1), ("b".to_string(), 2)];
        let backlog = per_upstream(&candidates, &[], Utc::now(), &batch, &HashMap::new());
        assert_eq!(backlog, HashMap::from([("engine".to_string(), 3)]));
    }

    /// A batch may name a family, or a retired model that redirects: its
    /// items count for the engine that will run them.
    #[test]
    fn families_and_redirects_count_where_they_run() {
        let mut old = candidate("old", "old-engine", &["old-alias"], &[]);
        let mut gone = candidate("gone", "gone-engine", &[], &[]);
        for (c, redirect) in [(&mut old, true), (&mut gone, false)] {
            let model = Arc::make_mut(&mut c.model);
            model.lifecycle.status = ModelStatus::Retired;
            model.lifecycle.replacement = "instruct".into();
            model.lifecycle.redirect = redirect;
        }
        let candidates = vec![
            old,
            gone,
            candidate("instruct", "instruct-engine", &[], &[]),
            candidate("think", "think-engine", &[], &[]),
        ];
        let family = |name: &str, default_level, none: &str, high: &str| {
            Arc::new(ModelFamily {
                id: uuid::Uuid::new_v4(),
                name: name.into(),
                description: String::new(),
                default_level,
                members: FamilyMembers {
                    none: none.into(),
                    low: high.into(),
                    medium: high.into(),
                    high: high.into(),
                },
                created_at: Utc::now(),
                updated_at: Utc::now(),
            })
        };
        let families = [
            family("qwen", ReasoningLevel::Medium, "instruct", "think"),
            family("missing", ReasoningLevel::None, "nowhere", "nowhere"),
        ];
        let batch = vec![
            ("qwen".to_string(), 50_000),
            ("old".to_string(), 3),
            ("old-alias".to_string(), 4),
            ("gone".to_string(), 1),
            ("missing".to_string(), 9),
        ];
        let backlog = per_upstream(&candidates, &families, Utc::now(), &batch, &HashMap::new());
        assert_eq!(
            backlog,
            HashMap::from([
                ("think-engine".to_string(), 50_000),
                ("instruct-engine".to_string(), 7),
                ("gone-engine".to_string(), 1),
            ])
        );
    }

    #[test]
    fn nothing_waiting_is_left_out() {
        let candidates = vec![candidate("a", "engine", &[], &[])];
        let backlog = per_upstream(
            &candidates,
            &[],
            Utc::now(),
            &[("a".to_string(), 0)],
            &HashMap::from([("a".to_string(), 0)]),
        );
        assert!(backlog.is_empty());
    }

    #[test]
    fn a_failed_read_keeps_the_last_count_for_a_minute() {
        let fail = || Err(obleth_store::StoreError::NotFound);
        let start = Instant::now();
        let mut count = BatchCount::default();
        assert!(count.update(fail(), start).is_empty());
        let read = vec![("a".to_string(), 7)];
        assert_eq!(count.update(Ok(read.clone()), start), read.as_slice());
        let soon = start + Duration::from_secs(30);
        assert_eq!(count.update(fail(), soon), read.as_slice());
        let later = start + BATCH_COUNT_MAX_AGE + Duration::from_secs(1);
        assert!(count.update(fail(), later).is_empty());
    }
}
