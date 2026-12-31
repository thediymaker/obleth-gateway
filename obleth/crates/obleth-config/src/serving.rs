//! Which models answer to which names, without a request at hand.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};

use crate::{ModelFamily, ModelStatus, ReasoningLevel, ResolvedModel};

/// Every name a request may use, to the models that answer it at `now`:
///
/// - a model by its name, its aliases and its variants;
/// - a retired model that redirects, by the same names, to its replacement;
/// - a family, to its members: the default level's member first, then the
///   others. Which of them runs a request depends on the request's effort.
///
/// A family member that is not registered is left out, and so is a family
/// with none that is.
pub fn models_by_name<'a>(
    models: impl IntoIterator<Item = &'a ResolvedModel>,
    families: impl IntoIterator<Item = &'a ModelFamily>,
    now: DateTime<Utc>,
) -> HashMap<&'a str, Vec<&'a ResolvedModel>> {
    let models: Vec<&ResolvedModel> = models.into_iter().collect();
    let mut own: HashMap<&str, &ResolvedModel> = HashMap::new();
    for m in &models {
        own.insert(m.model_name.as_str(), m);
        for alias in &m.aliases {
            own.insert(alias.as_str(), m);
        }
        for variant in &m.variants {
            own.insert(variant.name.as_str(), m);
        }
    }
    // One step only: a redirect never chains.
    let serving = |m: &'a ResolvedModel| -> &'a ResolvedModel {
        let l = &m.lifecycle;
        if l.status_at(now) != ModelStatus::Retired || !l.redirect {
            return m;
        }
        own.get(l.replacement.as_str()).copied().unwrap_or(m)
    };
    let mut out: HashMap<&str, Vec<&ResolvedModel>> = own
        .iter()
        .map(|(name, m)| (*name, vec![serving(m)]))
        .collect();
    for family in families {
        let mut members: Vec<&ResolvedModel> = Vec::new();
        for level in std::iter::once(family.default_level).chain(ReasoningLevel::ALL) {
            let Some(m) = own.get(family.members.get(level)) else {
                continue;
            };
            let m = serving(m);
            if members.iter().all(|k| k.model_name != m.model_name) {
                members.push(m);
            }
        }
        if !members.is_empty() {
            // A model's own name comes first, as when a request is resolved.
            out.entry(family.name.as_str()).or_insert(members);
        }
    }
    out
}

/// Every name in [`models_by_name`] that a full model may answer (`full`, by
/// the model's own name): a batch created with one of them may be waiting for
/// that model's slots.
pub fn full_names<'a>(
    models: impl IntoIterator<Item = &'a ResolvedModel>,
    families: impl IntoIterator<Item = &'a ModelFamily>,
    now: DateTime<Utc>,
    full: impl Fn(&str) -> bool,
) -> HashSet<String> {
    models_by_name(models, families, now)
        .into_iter()
        .filter(|(_, models)| models.iter().any(|m| full(&m.model_name)))
        .map(|(name, _)| name.to_string())
        .collect()
}
