//! Model manifest export and import.
//!
//! The config backup (`backup.rs`) answers "recreate this instance". This pair
//! answers the other question operators actually ask day to day: "let me read
//! and bulk-edit the model registry as a file". See
//! `obleth_config::manifest` for the format and why it differs from the backup.
//!
//! Import is a merge, never a sync: models listed in the file are created or
//! updated, and models absent from it are left alone. Nothing here deletes.

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::Json;
use obleth_config::manifest::{
    endpoint_to_manifest_entry, model_to_manifest_entry, resolve_endpoint, resolve_model,
    EndpointConfig, ModelImportEntry, ModelImportReport, ModelManifest, MODEL_MANIFEST_FORMAT,
    MODEL_MANIFEST_VERSION,
};
use obleth_config::{ModelEndpoint, ModelRoute};
use obleth_store::ModelImportWrite;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

use crate::stored_secrets::{same_server, ModelSecrets};
use crate::{sync_model_from, validate_capacity_fields, AdminError, AdminState, Result};

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub(crate) struct ExportQuery {
    /// Comma-separated model names to export. Absent or empty: every model.
    /// Names that match no model are skipped.
    #[serde(default)]
    names: Option<String>,
}

/// Every model's endpoints from one read, keyed by model id, in the store's
/// order (priority within a model).
async fn endpoints_by_model(state: &AdminState) -> Result<HashMap<uuid::Uuid, Vec<ModelEndpoint>>> {
    let mut by_model: HashMap<uuid::Uuid, Vec<ModelEndpoint>> = HashMap::new();
    for endpoint in state.store.all_model_endpoints().await? {
        by_model
            .entry(endpoint.model_id)
            .or_default()
            .push(endpoint);
    }
    Ok(by_model)
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub(crate) struct ImportQuery {
    /// Validate and report what would change without writing anything.
    #[serde(default)]
    dry_run: bool,
}

#[utoipa::path(
    get, path = "/api/v1/models/export", tag = "models",
    params(ExportQuery),
    responses((status = 200, body = ModelManifest))
)]
pub(crate) async fn export_models(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Query(query): Query<ExportQuery>,
) -> Result<Json<ModelManifest>> {
    let wanted: HashSet<&str> = query
        .names
        .as_deref()
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .collect();
    let mut models = state.store.list_models().await?;
    if !wanted.is_empty() {
        models.retain(|m| wanted.contains(m.model_name.as_str()));
    }
    // Stable order so two exports of the same registry diff cleanly in git.
    models.sort_by(|a, b| a.model_name.cmp(&b.model_name));

    // Endpoints the Slurm provisioner registered for a running job point at
    // a node and port that will not survive; the managed spec recreates them.
    let job_endpoints: std::collections::HashSet<uuid::Uuid> = state
        .store
        .all_replicas()
        .await?
        .iter()
        .filter_map(|r| r.endpoint_id)
        .collect();

    let mut endpoints_of = endpoints_by_model(&state).await?;
    let mut entries = Vec::with_capacity(models.len());
    for model in &models {
        let mut entry = model_to_manifest_entry(model);
        let mut endpoints = endpoints_of.remove(&model.id).unwrap_or_default();
        endpoints.retain(|e| !job_endpoints.contains(&e.id));
        endpoints.sort_by(|a, b| a.name.cmp(&b.name));
        // Omit the key entirely for models with no endpoints, so re-importing
        // reads as "leave endpoints alone" rather than "set them to empty".
        if !endpoints.is_empty() {
            entry.endpoints = Some(endpoints.iter().map(endpoint_to_manifest_entry).collect());
        }
        entries.push(entry);
    }

    let manifest = ModelManifest {
        format: MODEL_MANIFEST_FORMAT.to_string(),
        version: MODEL_MANIFEST_VERSION,
        exported_at: Some(chrono::Utc::now()),
        gateway_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        models: entries,
    };

    state
        .audit(
            &headers,
            "export_models",
            "gateway",
            "model_manifest",
            serde_json::json!({ "models": manifest.models.len() }),
        )
        .await?;
    Ok(Json(manifest))
}

#[utoipa::path(
    post, path = "/api/v1/models/import", tag = "models",
    params(ImportQuery),
    request_body = ModelManifest,
    responses((status = 200, body = ModelImportReport), (status = 400))
)]
pub(crate) async fn import_models(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Query(query): Query<ImportQuery>,
    Json(body): Json<ModelManifest>,
) -> Result<Json<ModelImportReport>> {
    if body.format != MODEL_MANIFEST_FORMAT {
        return Err(AdminError::BadRequest(format!(
            "not an obleth model manifest (format {:?}, expected {:?})",
            body.format, MODEL_MANIFEST_FORMAT
        )));
    }
    if body.version != MODEL_MANIFEST_VERSION {
        return Err(AdminError::BadRequest(format!(
            "unsupported manifest version {} (this gateway supports version {})",
            body.version, MODEL_MANIFEST_VERSION
        )));
    }

    let existing: HashMap<String, ModelRoute> = state
        .store
        .list_models()
        .await?
        .into_iter()
        .map(|m| (m.model_name.clone(), m))
        .collect();
    let mut endpoints_of = endpoints_by_model(&state).await?;
    let registered_servers: Vec<String> = state
        .store
        .list_mcp_servers()
        .await?
        .into_iter()
        .map(|s| s.name)
        .collect();

    // Collect every problem in one pass. Fixing a 40-model file one error per
    // round trip is exactly the experience this feature exists to avoid.
    let mut errors: Vec<String> = Vec::new();
    let mut writes: Vec<ModelImportWrite> = Vec::new();
    let mut entries: Vec<ModelImportEntry> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for entry in &body.models {
        let name = entry.model_name.trim().to_string();
        if !name.is_empty() && !seen.insert(name.clone()) {
            errors.push(format!(
                "model '{name}': listed more than once in this manifest"
            ));
            continue;
        }
        let current = existing.get(&name);

        let resolved = match resolve_model(entry, current, &registered_servers) {
            Ok(r) => r,
            Err(e) => {
                errors.push(e.to_string());
                continue;
            }
        };

        // A restored row is dispatched to without further checks, so hold it to
        // the same destination policy the create/update forms enforce. A blank
        // api_base is allowed on a model (Slurm-provisioned models have none
        // until a replica is promoted); only a non-empty URL is validated.
        let api_base = resolved.config.api_base.trim();
        if !api_base.is_empty() {
            if let Err(e) = state.ssrf.validate(api_base).await {
                errors.push(format!("model '{name}': api_base {e}"));
                continue;
            }
        }
        let verify_api_base = resolved.config.verify_api_base.trim();
        if !verify_api_base.is_empty() {
            if let Err(e) = state.ssrf.validate(verify_api_base).await {
                errors.push(format!("model '{name}': verify_api_base {e}"));
                continue;
            }
        }

        let mut changed_fields = resolved.changed_fields.clone();
        let warnings = resolved.warnings.clone();
        // The stored key and header values this entry keeps, and who gets them.
        let kept_secrets = current.map(|m| {
            let stored = endpoints_of.get(&m.id).map_or(&[][..], Vec::as_slice);
            ModelSecrets::of(m, stored)
                .kept_by(entry.api_key.as_deref(), entry.upstream_headers.as_ref())
        });
        if let Some(Err(e)) = kept_secrets
            .as_ref()
            .map(|s| s.model(api_base, verify_api_base))
        {
            errors.push(format!("model '{name}': {e}"));
            continue;
        }

        let current_endpoints: Vec<ModelEndpoint> = current
            .and_then(|m| endpoints_of.remove(&m.id))
            .unwrap_or_default();
        let endpoints = match &entry.endpoints {
            None => None,
            Some(list) => {
                let by_name: HashMap<&str, &ModelEndpoint> = current_endpoints
                    .iter()
                    .map(|e| (e.name.as_str(), e))
                    .collect();

                let mut resolved_endpoints: Vec<EndpointConfig> = Vec::with_capacity(list.len());
                let mut seen_endpoints: HashSet<String> = HashSet::new();
                let mut failed = false;
                for e in list {
                    let ep_name = e.name.trim().to_string();
                    if !ep_name.is_empty() && !seen_endpoints.insert(ep_name.clone()) {
                        errors.push(format!(
                            "model '{name}': endpoint '{ep_name}' listed more than once"
                        ));
                        failed = true;
                        continue;
                    }
                    match resolve_endpoint(e, by_name.get(ep_name.as_str()).copied(), &name) {
                        Ok(r) => {
                            if let Err(err) = state.ssrf.validate(&r.config.api_base).await {
                                errors.push(format!(
                                    "model '{name}': endpoint '{ep_name}' api_base {err}"
                                ));
                                failed = true;
                                continue;
                            }
                            let stored = by_name.get(ep_name.as_str());
                            let keeps_own_key = e.api_key.is_none()
                                && stored.is_some_and(|s| {
                                    s.api_key.as_deref().is_some_and(|k| !k.is_empty())
                                        && !same_server(&s.api_base, &r.config.api_base)
                                });
                            let refused = if keeps_own_key {
                                Some(
                                    "api_base points at another server, and the endpoint's stored \
                                     API key is only sent to the server it was entered for. Set \
                                     api_key"
                                        .to_string(),
                                )
                            } else {
                                kept_secrets.as_ref().and_then(|s| {
                                    let own_key = r.config.api_key.is_some();
                                    s.endpoint(&r.config.api_base, own_key, false).err()
                                })
                            };
                            if let Some(err) = refused {
                                errors.push(format!("model '{name}': endpoint '{ep_name}': {err}"));
                                failed = true;
                                continue;
                            }
                            if r.is_new {
                                changed_fields.push(format!("endpoints.{ep_name} (new)"));
                            } else {
                                changed_fields.extend(r.changed_fields.clone());
                            }
                            resolved_endpoints.push(r.config);
                        }
                        Err(err) => {
                            errors.push(err.to_string());
                            failed = true;
                        }
                    }
                }
                if failed {
                    continue;
                }
                Some(resolved_endpoints)
            }
        };

        // The field syntax was checked by `resolve_model`; whether this gateway
        // can read a `discovered` model's `kubernetes` source, and whether a
        // per-replica value is there when the mode needs one, are checked
        // here, like the create and update forms do. Endpoints are upserted
        // by name, so the model's endpoints after the import are the stored
        // ones with the listed ones laid over them.
        let c = &resolved.config;
        let mut endpoint_values: HashMap<&str, Option<i64>> = current_endpoints
            .iter()
            .map(|e| (e.name.as_str(), e.max_in_flight))
            .collect();
        for e in endpoints.iter().flatten() {
            endpoint_values.insert(e.name.as_str(), e.max_in_flight);
        }
        let endpoint_values: Vec<Option<i64>> = endpoint_values.into_values().collect();
        if let Err(e) = validate_capacity_fields(
            &state,
            &c.capacity_mode,
            &name,
            &c.upstream_model,
            &obleth_config::capacity::DiscoveryFields {
                source: c.capacity_source.clone(),
                namespace: c.capacity_namespace.clone(),
                service: c.capacity_service.clone(),
                per_replica_max_in_flight: c.per_replica_max_in_flight,
                headroom: c.capacity_headroom,
            },
            &endpoint_values,
        ) {
            errors.push(format!("model '{name}': {e}"));
            continue;
        }

        let action = if resolved.is_new {
            obleth_config::IMPORT_ACTION_CREATED
        } else if changed_fields.is_empty() {
            obleth_config::IMPORT_ACTION_UNCHANGED
        } else {
            obleth_config::IMPORT_ACTION_UPDATED
        };

        entries.push(ModelImportEntry {
            model_name: name.clone(),
            action: action.to_string(),
            changed_fields,
            warnings,
        });
        writes.push(ModelImportWrite {
            model_name: name,
            config: resolved.config,
            endpoints,
        });
    }

    // ---- alias and variant uniqueness, judged against the post-import state ----
    errors.extend(name_conflicts(&existing, &writes));
    errors.extend(replacement_problems(&existing, &writes, chrono::Utc::now()));
    let families: HashSet<String> = state
        .store
        .list_model_families()
        .await?
        .into_iter()
        .map(|f| f.name)
        .collect();
    errors.extend(family_conflicts(&families, &writes));

    if !errors.is_empty() {
        return Err(AdminError::BadRequest(format!(
            "manifest rejected, nothing was written ({} problem(s)):\n{}",
            errors.len(),
            errors.join("\n")
        )));
    }

    let mut report = ModelImportReport {
        dry_run: query.dry_run,
        created: entries
            .iter()
            .filter(|e| e.action == obleth_config::IMPORT_ACTION_CREATED)
            .count(),
        updated: entries
            .iter()
            .filter(|e| e.action == obleth_config::IMPORT_ACTION_UPDATED)
            .count(),
        unchanged: entries
            .iter()
            .filter(|e| e.action == obleth_config::IMPORT_ACTION_UNCHANGED)
            .count(),
        models: entries,
    };

    if query.dry_run {
        return Ok(Json(report));
    }

    // Skip rows the manifest would write identically — no pointless
    // `updated_at` churn, and no cache invalidation storm for a no-op import.
    // `writes` and the report's entries are pushed together, one per model.
    let touched: Vec<ModelImportWrite> = writes
        .into_iter()
        .zip(&report.models)
        .filter(|(_, e)| e.action != obleth_config::IMPORT_ACTION_UNCHANGED)
        .map(|(w, _)| w)
        .collect();

    let outcomes = state.store.apply_model_manifest(&touched).await?;

    // Postgres is written; now push the new state to Redis so the data plane
    // picks it up without waiting for its periodic refresh.
    for outcome in &outcomes {
        // The pre-import row, so an alias this file dropped has its resolver
        // key evicted rather than left pointing at the model forever.
        sync_model_from(
            &state,
            &outcome.model,
            existing.get(&outcome.model.model_name),
        )
        .await?;
    }

    state
        .audit(
            &headers,
            "import_models",
            "gateway",
            "model_manifest",
            serde_json::json!({
                "created": report.created,
                "updated": report.updated,
                "unchanged": report.unchanged,
                "models": report
                    .models
                    .iter()
                    .filter(|e| e.action != obleth_config::IMPORT_ACTION_UNCHANGED)
                    .map(|e| &e.model_name)
                    .collect::<Vec<_>>(),
            }),
        )
        .await?;

    report.dry_run = false;
    Ok(Json(report))
}

/// Every name in `writes` (model name, alias or variant) that a model family
/// already answers to, as one message each.
pub(crate) fn family_conflicts(
    families: &HashSet<String>,
    writes: &[ModelImportWrite],
) -> Vec<String> {
    let mut errors: Vec<String> = Vec::new();
    for w in writes {
        let names = std::iter::once(&w.model_name)
            .chain(w.config.aliases.iter())
            .chain(w.config.variants.iter().map(|v| &v.name));
        for name in names {
            if families.contains(name) {
                errors.push(format!(
                    "model '{}': '{name}' is already the name of a model family",
                    w.model_name
                ));
            }
        }
    }
    errors
}

/// Every lifecycle in `writes` whose replacement could not stand in once the
/// import is applied, as one message each. The rules are the status
/// endpoint's: the replacement is a registered model (or one this file
/// creates) of the same type, neither staged nor retired.
pub(crate) fn replacement_problems(
    existing: &HashMap<String, ModelRoute>,
    writes: &[ModelImportWrite],
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<String> {
    use obleth_config::{ModelLifecycle, ModelStatus};
    let incoming: HashMap<&str, (&str, &ModelLifecycle)> = writes
        .iter()
        .map(|w| {
            (
                w.model_name.as_str(),
                (w.config.model_type.as_str(), &w.config.lifecycle),
            )
        })
        .collect();
    let mut errors = Vec::new();
    for w in writes {
        let (model, wanted) = (&w.model_name, &w.config.lifecycle.replacement);
        if wanted.is_empty() {
            continue;
        }
        let target = incoming.get(wanted.as_str()).copied().or_else(|| {
            existing
                .get(wanted)
                .map(|m| (m.model_type.as_str(), &m.lifecycle))
        });
        let Some((model_type, lifecycle)) = target else {
            errors.push(format!(
                "model '{model}': replacement '{wanted}' is not a registered model"
            ));
            continue;
        };
        if model_type != w.config.model_type {
            errors.push(format!(
                "model '{model}': replacement '{wanted}' is a '{model_type}' model; it must be '{}' like '{model}'",
                w.config.model_type
            ));
        }
        match lifecycle.status_at(now) {
            ModelStatus::Retired => errors.push(format!(
                "model '{model}': replacement '{wanted}' is itself retired"
            )),
            ModelStatus::Staged => errors.push(format!(
                "model '{model}': replacement '{wanted}' is staged, so callers cannot find it"
            )),
            ModelStatus::Active | ModelStatus::Deprecated => {}
        }
    }
    errors.sort();
    errors
}

/// Every alias or variant in `writes` that would make a client-facing name
/// mean more than one route once the import is applied, as one message each.
///
/// A name a client can send has to identify exactly one route, so an alias
/// or a variant may not collide with any `model_name` or with another
/// model's alias or variant. The check runs on the state the file *would*
/// produce, not on today's rows: a manifest may legitimately move an alias
/// from one model to another in a single file, which a check against the
/// current rows alone would read as a collision with the row it is moving
/// off.
///
/// Names held by models this file does not touch form the fixed backdrop.
/// Conflicts already present among those rows are not this import's fault
/// and are not reported against it.
pub(crate) fn name_conflicts(
    existing: &HashMap<String, ModelRoute>,
    writes: &[ModelImportWrite],
) -> Vec<String> {
    let mut errors: Vec<String> = Vec::new();
    let touched: HashSet<&str> = writes.iter().map(|w| w.model_name.as_str()).collect();
    let mut owner: HashMap<String, String> = HashMap::new();
    for m in existing.values() {
        owner.insert(m.model_name.clone(), m.model_name.clone());
        if !touched.contains(m.model_name.as_str()) {
            for name in m.addressable_names().skip(1) {
                owner.insert(name.to_string(), m.model_name.clone());
            }
        }
    }
    for w in writes {
        owner.insert(w.model_name.clone(), w.model_name.clone());
    }
    // Sorted so a file with several conflicts reports them in a stable
    // order rather than in hash order.
    let mut incoming: Vec<&ModelImportWrite> = writes.iter().collect();
    incoming.sort_by(|a, b| a.model_name.cmp(&b.model_name));
    for w in &incoming {
        let model = &w.model_name;
        for alias in &w.config.aliases {
            if alias == obleth_config::routing::AUTO_MODEL_NAME {
                errors.push(format!(
                    "model '{model}': alias '{alias}' is reserved for automatic model selection"
                ));
                continue;
            }
            match owner.get(alias) {
                Some(other) if other == model => errors.push(format!(
                    "model '{model}': alias '{alias}' is the model's own name"
                )),
                Some(other) => errors.push(format!(
                    "model '{model}': alias '{alias}' is already taken by model '{other}'"
                )),
                None => {
                    owner.insert(alias.clone(), model.clone());
                }
            }
        }
    }
    // Variants after every alias is placed, so a variant that takes an
    // alias's name is reported whichever model the alias belongs to.
    for w in &incoming {
        let model = &w.model_name;
        for variant in &w.config.variants {
            let name = &variant.name;
            if name == obleth_config::routing::AUTO_MODEL_NAME {
                errors.push(format!(
                    "model '{model}': variant '{name}' is reserved for automatic model selection"
                ));
                continue;
            }
            match owner.get(name) {
                Some(other) if other == model && name == model => errors.push(format!(
                    "model '{model}': variant '{name}' is the model's own name"
                )),
                Some(other) if other == model => errors.push(format!(
                    "model '{model}': variant '{name}' is already one of the model's aliases"
                )),
                Some(other) => errors.push(format!(
                    "model '{model}': variant '{name}' is already taken by model '{other}'"
                )),
                None => {
                    owner.insert(name.clone(), model.clone());
                }
            }
        }
    }
    errors
}
